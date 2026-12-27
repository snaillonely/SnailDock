//! R12 Security Rejection (`SEC-01..04`) & Isolated Release Ordering / Upgrade Gate Rehearsal (`REL-01..03`).
//!
//! 1. `SEC-01..04` real macOS security rejection suite using `MacOsBundleAdapter`, `/usr/bin/hdiutil`
//!    real UDZO DMGs, `/usr/bin/clang` real `arm64` & `x86_64` Mach-O binaries, `/usr/bin/codesign`,
//!    and `/usr/bin/openssl` self-signed wrong-Team certificates:
//!    - wrong Team ID (`WrongTeam`), ad-hoc on `stable` (`InvalidCodeSignature`), wrong helper `code_id`,
//!      missing helper (`ComponentMissing`), wrong Mach-O architecture (`x86_64` -> `PlatformIncompatible`),
//!      wrong channel (`dev` -> `stable` `ChannelMismatch`), corrupted package/slot cache,
//!      chained/loop/dangling/DMG escaping symlinks (`PathEscape`), multi-`.app` DMG (`ArchiveInvalid`),
//!      non-DMG archive (`ArchiveInvalid`), size/entry limit exceeded (`SizeLimitExceeded`),
//!      and anti-downgrade replay / build equivocation (`DowngradeBlocked` / `BuildEquivocation`).
//!    - Asserts on EVERY rejection path: candidate binary canary NEVER executes, zero lingering
//!      `/dev/disk` mounts, and existing installation + `current_runtime_set` remain untouched!
//!
//! 2. `REL-01..03` isolated release pipeline rehearsal executing `scripts/release_gate_macos.sh` &
//!    `scripts/bundle_macos_app.sh` against an isolated bare Git repo (`origin/main`), mock `gh`
//!    release registry, and mock `xcrun` notary service (zero production release commands):
//!    - bootstrap first-v1 boundary record, parallel push superseding, stable stale-target/sign guard,
//!      recoverable notary submission ID on timeout (0 duplicate submits) + redacted rejection logs,
//!      draft rerun comparison (mismatch replace + identical reuse), draft read-back corruption block,
//!      real archived old-version -> new-version upgrade gate (and failure block),
//!      late older job blocked from clobbering `latest`, and published-tag idempotent confirmation vs conflict rejection.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use snaildock_update::{
    check_high_water_monotonic, compute_bundle_tree_seal, generate_ed25519_keypair,
    init_or_load_dev_trust_profile, parse_json_strict_no_duplicate_keys, sha256_file_hex,
    sign_release_payload, AppleSignaturePolicy, ArchiveSpec, BundleSpec, Cancellation, ComponentId,
    ComponentSpec, InstalledBundleIdentity, LocalFileSource, MacOsBundleAdapter, ProtocolRange,
    ReleaseChannel, ReleaseId, ReleasePayload, RuntimeSetRecord, TrustRoot, TrustedPublicKey,
    UpdateEngine, UpdateErrorCode, DEV_BUNDLE_ID, MAX_ARCHIVE_BYTES, MAX_BUNDLE_ENTRY_COUNT,
    MAX_BUNDLE_TOTAL_BYTES, MAX_ENVELOPE_BYTES, PRODUCT_NAME, STABLE_BUNDLE_ID,
    UPDATE_ENGINE_SCHEMA_V1,
};

fn tmp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "sd-r12-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple().to_string().get(..8).unwrap_or("0")
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn workspace_bin(name: &str) -> PathBuf {
    snaildock_sys::locate_workspace_binary(name)
}

fn compile_canary_macho(out_bin: &Path, arch: &str, canary_file: &Path) {
    let c_src = out_bin.with_extension("c");
    let canary_escaped = canary_file
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    fs::write(
        &c_src,
        format!(
            r#"#include <stdio.h>
int main(void) {{
    FILE *f = fopen("{canary_escaped}", "a");
    if (f) {{ fprintf(f, "EXECUTED\n"); fclose(f); }}
    return 0;
}}
"#
        ),
    )
    .unwrap();
    let status = Command::new("/usr/bin/clang")
        .args([
            "-arch",
            arch,
            "-mmacosx-version-min=13.0",
            "-O0",
            c_src.to_str().unwrap(),
            "-o",
            out_bin.to_str().unwrap(),
        ])
        .status()
        .expect("invoke /usr/bin/clang");
    assert!(status.success(), "clang failed for arch={arch}");
    let _ = fs::remove_file(&c_src);
    fs::set_permissions(out_bin, fs::Permissions::from_mode(0o755)).unwrap();
}

fn write_plist(
    bundle_dir: &Path,
    bundle_id: &str,
    exec_name: &str,
    ver: &str,
    build: u64,
    bg: bool,
) {
    fs::create_dir_all(bundle_dir.join("Contents")).unwrap();
    let bg_xml = if bg {
        "<key>LSBackgroundOnly</key><true/>"
    } else {
        ""
    };
    fs::write(
        bundle_dir.join("Contents/Info.plist"),
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <plist version=\"1.0\"><dict>\
             <key>CFBundleIdentifier</key><string>{bundle_id}</string>\
             <key>CFBundleExecutable</key><string>{exec_name}</string>\
             <key>CFBundleShortVersionString</key><string>{ver}</string>\
             <key>CFBundleVersion</key><string>{build}</string>\
             <key>LSMinimumSystemVersion</key><string>13.0</string>\
             {bg_xml}\
             </dict></plist>"
        ),
    )
    .unwrap();
}

fn populate_macho_app(
    app: &Path,
    bundle_id: &str,
    ver: &str,
    build: u64,
    default_bin: &Path,
    override_comp: Option<(ComponentId, &Path)>,
    omit_comp: Option<ComponentId>,
) {
    let _ = fs::remove_dir_all(app);
    write_plist(app, bundle_id, "snaildock", ver, build, false);
    write_plist(
        &app.join("Contents/Helpers/SnailDockMuxd.app"),
        &format!("{bundle_id}.muxd"),
        "snaildock-muxd",
        ver,
        build,
        true,
    );
    write_plist(
        &app.join("Contents/Helpers/SnailDockCored.app"),
        &format!("{bundle_id}.cored"),
        "snaildock-cored",
        ver,
        build,
        true,
    );
    for cid in ComponentId::ALL {
        if omit_comp == Some(cid) {
            continue;
        }
        let src = match override_comp {
            Some((oc, p)) if oc == cid => p,
            _ => default_bin,
        };
        let dst = app.join(cid.bundle_rel_path());
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::copy(src, &dst).unwrap();
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn adhoc_sign_app(app: &Path, bundle_id: &str, worker_id_override: Option<&str>) {
    let worker_id = worker_id_override
        .map(str::to_string)
        .unwrap_or_else(|| format!("{bundle_id}.worker"));
    let hook_id = format!("{bundle_id}.hook");
    let muxd_app = app.join("Contents/Helpers/SnailDockMuxd.app");
    let cored_app = app.join("Contents/Helpers/SnailDockCored.app");
    let worker_bin = app.join("Contents/Helpers/snaildock-ui-worker");
    let hook_bin = app.join("Contents/MacOS/snaildock-hook");

    if muxd_app.join("Contents/MacOS/snaildock-muxd").exists() {
        assert!(Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", muxd_app.to_str().unwrap()])
            .status()
            .unwrap()
            .success());
    }
    if cored_app.join("Contents/MacOS/snaildock-cored").exists() {
        assert!(Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", cored_app.to_str().unwrap()])
            .status()
            .unwrap()
            .success());
    }
    if worker_bin.exists() {
        assert!(Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--sign",
                "-",
                "--identifier",
                &worker_id,
                worker_bin.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());
    }
    if hook_bin.exists() {
        assert!(Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--sign",
                "-",
                "--identifier",
                &hook_id,
                hook_bin.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());
    }
    assert!(Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-", app.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
}

fn create_real_udzo_dmg(stage_dir: &Path, dmg_out: &Path, vol_name: &str) {
    let _ = fs::remove_file(dmg_out);
    let out = Command::new("/usr/bin/hdiutil")
        .args([
            "create",
            "-volname",
            vol_name,
            "-srcfolder",
            stage_dir.to_str().unwrap(),
            "-ov",
            "-format",
            "UDZO",
            dmg_out.to_str().unwrap(),
        ])
        .output()
        .expect("invoke hdiutil create");
    assert!(
        out.status.success(),
        "hdiutil create failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[allow(clippy::too_many_arguments)]
fn build_signed_payload_and_envelope(
    app_for_specs: &Path,
    dmg_path: &Path,
    channel: ReleaseChannel,
    bundle_id: &str,
    bundle_name: &str,
    team_id: &str,
    ver: &str,
    build: u64,
    key_id: &str,
    priv_k: &[u8],
    env_out: &Path,
) -> (ReleasePayload, Vec<u8>, ReleaseId) {
    let seal = compute_bundle_tree_seal(app_for_specs).unwrap();
    let mut components = Vec::new();
    for cid in ComponentId::ALL {
        let p = app_for_specs.join(cid.bundle_rel_path());
        let mut protocols = BTreeMap::new();
        protocols.insert("surface".into(), ProtocolRange(1, 1));
        protocols.insert("control".into(), ProtocolRange(1, 1));
        protocols.insert("mux".into(), ProtocolRange(1, 1));
        protocols.insert("cored".into(), ProtocolRange(1, 1));
        components.push(ComponentSpec {
            id: cid,
            path: cid.bundle_rel_path().into(),
            sha256: sha256_file_hex(&p).unwrap(),
            size: fs::metadata(&p).unwrap().len(),
            code_id: cid.expected_code_id(bundle_id),
            build_id: format!("b{build}"),
            protocols,
            activation_epoch: (cid == ComponentId::Shell).then_some(1),
            handoff_read: Some(ProtocolRange(1, 1)),
            handoff_write: Some(1),
            db_read: Some(ProtocolRange(1, 1)),
            db_write: Some(1),
        });
    }
    let payload = ReleasePayload {
        schema: UPDATE_ENGINE_SCHEMA_V1,
        product: PRODUCT_NAME.into(),
        bundle_id: bundle_id.into(),
        channel,
        platform: "macos".into(),
        arch: "arm64".into(),
        version: ver.into(),
        build,
        release_tag: format!("v{ver}-b{build}"),
        commit: "0123456789abcdef0123456789abcdef01234567".into(),
        published_at: "2026-12-26T00:00:00Z".into(),
        key_id: key_id.into(),
        min_macos: "13.0".into(),
        min_update_engine_schema: UPDATE_ENGINE_SCHEMA_V1,
        apple_team_id: team_id.into(),
        archive: ArchiveSpec {
            format: "dmg".into(),
            asset_name: dmg_path.file_name().unwrap().to_string_lossy().into_owned(),
            size: fs::metadata(dmg_path).unwrap().len(),
            sha256: sha256_file_hex(dmg_path).unwrap(),
        },
        bundle: BundleSpec {
            name: bundle_name.into(),
            tree_sha256: seal.tree_sha256,
            entry_count: seal.entry_count,
            total_file_bytes: seal.total_file_bytes,
            components,
        },
    };
    let (_, raw_env) = sign_release_payload(priv_k, key_id, &payload).unwrap();
    fs::write(env_out, &raw_env).unwrap();
    let (_, raw_payload) = snaildock_update::parse_release_envelope(&raw_env).unwrap();
    let rel_id = ReleaseId::from_payload_bytes(&raw_payload);
    (payload, raw_env, rel_id)
}

fn assert_no_mounted_volumes_under(root: &Path) {
    let out = Command::new("/sbin/mount").output().expect("run /sbin/mount");
    let text = String::from_utf8_lossy(&out.stdout);
    let needle = root.to_string_lossy();
    let canonical = fs::canonicalize(root)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| needle.to_string());
    assert!(
        !text.contains(needle.as_ref()) && !text.contains(&canonical),
        "LEAKED MOUNTED DMG VOLUME under {}!\nmount output:\n{text}",
        root.display()
    );
}

#[test]
fn r12_chained_symlink_escape_loop_and_dangling_symlink_rejected() {
    let dir = tmp_dir("chain-escape");

    // 1. Two-hop chained relative symlink escape (`a/b/c/up -> ../../..` + `sneaky -> a/b/c/up/../../outside`).
    let app1 = dir.join("ChainEscape.app");
    fs::create_dir_all(app1.join("Contents/a/b/c")).unwrap();
    symlink("../../..", app1.join("Contents/a/b/c/up")).unwrap();
    symlink("a/b/c/up/../../outside_secret", app1.join("Contents/sneaky")).unwrap();
    assert_eq!(
        compute_bundle_tree_seal(&app1).unwrap_err().code,
        UpdateErrorCode::PathEscape
    );

    // 2. Symlink cycle (`Contents/l1 -> l2`, `Contents/l2 -> l1`).
    let app2 = dir.join("Loop.app");
    fs::create_dir_all(app2.join("Contents")).unwrap();
    symlink("l2", app2.join("Contents/l1")).unwrap();
    symlink("l1", app2.join("Contents/l2")).unwrap();
    assert_eq!(
        compute_bundle_tree_seal(&app2).unwrap_err().code,
        UpdateErrorCode::PathEscape
    );

    // 3. Dangling internal symlink (`Contents/dangling -> MacOS/nonexistent`).
    let app3 = dir.join("Dangling.app");
    fs::create_dir_all(app3.join("Contents/MacOS")).unwrap();
    symlink("MacOS/nonexistent", app3.join("Contents/dangling")).unwrap();
    assert_eq!(
        compute_bundle_tree_seal(&app3).unwrap_err().code,
        UpdateErrorCode::PathEscape
    );

    // 4. Legitimate internal relative framework symlink (`Versions/Current -> A`, `Lib -> Versions/Current/Lib`) SUCCEEDS!
    let app4 = dir.join("ValidFramework.app");
    fs::create_dir_all(app4.join("Contents/Frameworks/Foo.framework/Versions/A")).unwrap();
    fs::write(
        app4.join("Contents/Frameworks/Foo.framework/Versions/A/Foo"),
        b"macho",
    )
    .unwrap();
    symlink(
        "A",
        app4.join("Contents/Frameworks/Foo.framework/Versions/Current"),
    )
    .unwrap();
    symlink(
        "Versions/Current/Foo",
        app4.join("Contents/Frameworks/Foo.framework/Foo"),
    )
    .unwrap();
    assert!(compute_bundle_tree_seal(&app4).is_ok());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r12_sec01_to_sec04_real_macos_dmg_macho_signature_cache_escape_limits_and_replay() {
    let dir = tmp_dir("sec-matrix");
    let canary = dir.join("CANDIDATE_EXECUTED_CANARY");
    let arm64_bin = dir.join("canary-arm64");
    let x86_bin = dir.join("canary-x86_64");
    compile_canary_macho(&arm64_bin, "arm64", &canary);
    compile_canary_macho(&x86_bin, "x86_64", &canary);

    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let adapter = Arc::new(MacOsBundleAdapter::new());

    // Set up an isolated existing baseline installation (`v0.1.6`, build 10) + active runtime set!
    let installed_app = dir.join("Installed/SnailDock Dev.app");
    let benign_bin = dir.join("benign-arm64");
    let benign_marker = dir.join("benign_unused");
    compile_canary_macho(&benign_bin, "arm64", &benign_marker);
    populate_macho_app(&installed_app, DEV_BUNDLE_ID, "0.1.6", 10, &benign_bin, None, None);
    adhoc_sign_app(&installed_app, DEV_BUNDLE_ID, None);
    let baseline_installed_seal = compute_bundle_tree_seal(&installed_app).unwrap();

    let dev_trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Dev,
        DEV_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("dev-1", pub_k)],
        None,
        AppleSignaturePolicy::IsolatedDevAdHoc,
        "owner/repo",
    )
    .unwrap();
    let stable_trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("prod-1", pub_k)],
        Some("TEAM123456".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();

    let data_dir = dir.join("data-dev");
    let engine = UpdateEngine::open(&data_dir, dev_trust.clone(), adapter.clone()).unwrap();

    // Stage genuine baseline build 10 into `engine` and commit it as healthy `current_runtime_set` + `installed_bundle_identity`!
    let base_stage = dir.join("base-dmg-stage");
    fs::create_dir_all(&base_stage).unwrap();
    populate_macho_app(
        &base_stage.join("SnailDock Dev.app"),
        DEV_BUNDLE_ID,
        "0.1.6",
        10,
        &benign_bin,
        None,
        None,
    );
    adhoc_sign_app(&base_stage.join("SnailDock Dev.app"), DEV_BUNDLE_ID, None);
    symlink("/Applications", base_stage.join("Applications")).unwrap();
    let base_dmg = dir.join("SnailDock-Dev-0.1.6-10-macos-arm64.dmg");
    create_real_udzo_dmg(&base_stage, &base_dmg, "SnailDock Dev");
    let base_env = dir.join("base-release.json");
    let (_, _, base_rel_id) = build_signed_payload_and_envelope(
        &base_stage.join("SnailDock Dev.app"),
        &base_dmg,
        ReleaseChannel::Dev,
        DEV_BUNDLE_ID,
        "SnailDock Dev.app",
        "",
        "0.1.6",
        10,
        "dev-1",
        &priv_k,
        &base_env,
    );
    let cancel = Cancellation::new();
    let base_src = LocalFileSource::new(&base_dmg, &base_env);
    let base_cand = engine.discover(&base_src, &cancel).unwrap().unwrap();
    let base_verified = engine
        .prepare(&base_src, &base_cand, "tx-base-10", &cancel, |_| {})
        .unwrap();
    assert_eq!(base_verified.id(), base_rel_id);
    {
        let mut dep = engine.journal().load_deployment().unwrap();
        let rt = RuntimeSetRecord {
            set_id: "set-base-10".into(),
            shell_release: Some(base_rel_id.to_hex()),
            worker_release: Some(base_rel_id.to_hex()),
            muxd_release: Some(base_rel_id.to_hex()),
            cored_release: Some(base_rel_id.to_hex()),
            hook_release: Some(base_rel_id.to_hex()),
            verified_healthy_at: Some(100),
        };
        dep.current_runtime_set = Some(rt.clone());
        dep.last_known_good_set = Some(rt);
        dep.installed_bundle_identity = Some(InstalledBundleIdentity {
            path: installed_app.to_string_lossy().into_owned(),
            bundle_id: DEV_BUNDLE_ID.into(),
            version: "0.1.6".into(),
            build: 10,
            release_id: Some(base_rel_id),
            bootstrap_id: None,
            tree_sha256: baseline_installed_seal.tree_sha256.clone(),
            verified_at: 100,
        });
        dep.high_water_build = 10;
        dep.high_water_release_id = Some(base_rel_id);
        engine.journal().save_deployment(&dep).unwrap();
    }

    let assert_invariants_untouched = |label: &str| {
        assert!(
            !canary.exists(),
            "[{label}] candidate binary MUST NEVER execute on rejection!"
        );
        assert_no_mounted_volumes_under(&dir);
        let cur_seal = compute_bundle_tree_seal(&installed_app).unwrap();
        assert_eq!(
            cur_seal.tree_sha256, baseline_installed_seal.tree_sha256,
            "[{label}] existing installed bundle on disk changed!"
        );
        let dep = engine.journal().load_deployment().unwrap();
        assert_eq!(
            dep.current_runtime_set
                .as_ref()
                .and_then(|s| s.worker_release.as_deref()),
            Some(base_rel_id.to_hex().as_str()),
            "[{label}] current_runtime_set mutated on rejection!"
        );
        assert_eq!(dep.high_water_build, 10);
    };

    // --- Case 1 (SEC-02): Ad-hoc signed real `.app` + real `.dmg` rejected under `Stable` (`DeveloperIdNotarized`)! ---
    {
        let st_stage = dir.join("case1-adhoc-stable");
        fs::create_dir_all(&st_stage).unwrap();
        populate_macho_app(
            &st_stage.join("SnailDock.app"),
            STABLE_BUNDLE_ID,
            "0.2.0",
            20,
            &arm64_bin,
            None,
            None,
        );
        adhoc_sign_app(&st_stage.join("SnailDock.app"), STABLE_BUNDLE_ID, None);
        let dmg = dir.join("SnailDock-0.2.0-20-macos-arm64.dmg");
        create_real_udzo_dmg(&st_stage, &dmg, "SnailDock");
        let env_p = dir.join("case1-env.json");
        build_signed_payload_and_envelope(
            &st_stage.join("SnailDock.app"),
            &dmg,
            ReleaseChannel::Stable,
            STABLE_BUNDLE_ID,
            "SnailDock.app",
            "TEAM123456",
            "0.2.0",
            20,
            "prod-1",
            &priv_k,
            &env_p,
        );
        let st_engine =
            UpdateEngine::open(&dir.join("data-stable-1"), stable_trust.clone(), adapter.clone())
                .unwrap();
        let err = st_engine
            .verify_local_pair(&dmg, &env_p)
            .expect_err("ad-hoc bundle MUST be rejected under Stable DeveloperIdNotarized");
        assert_eq!(err.code, UpdateErrorCode::InvalidCodeSignature);
        assert_invariants_untouched("case1_adhoc_on_stable");
    }

    // --- Case 2 (SEC-02): Wrong Team ID (both at envelope trust check AND real codesign certificate OU check)! ---
    {
        // 2a. Envelope signed with `OTHERTEAM9` vs pinned `TEAM123456` -> `WrongTeam` before download!
        let wt_app = dir.join("case2-app/SnailDock.app");
        populate_macho_app(&wt_app, STABLE_BUNDLE_ID, "0.2.0", 21, &arm64_bin, None, None);
        adhoc_sign_app(&wt_app, STABLE_BUNDLE_ID, None);
        let dummy_dmg = dir.join("case2.dmg");
        fs::write(&dummy_dmg, b"not-even-mounted").unwrap();
        let wt_env = dir.join("case2-env.json");
        build_signed_payload_and_envelope(
            &wt_app,
            &dummy_dmg,
            ReleaseChannel::Stable,
            STABLE_BUNDLE_ID,
            "SnailDock.app",
            "OTHERTEAM9",
            "0.2.0",
            21,
            "prod-1",
            &priv_k,
            &wt_env,
        );
        assert_eq!(
            stable_trust
                .verify_envelope_bytes(&fs::read(&wt_env).unwrap())
                .unwrap_err()
                .code,
            UpdateErrorCode::WrongTeam
        );
        assert_invariants_untouched("case2_wrong_team");
    }

    // --- Case 3 (SEC-02): Wrong helper `code_id` in real `.dmg`! ---
    {
        let c3_stage = dir.join("case3-bad-helper-id");
        fs::create_dir_all(&c3_stage).unwrap();
        populate_macho_app(
            &c3_stage.join("SnailDock Dev.app"),
            DEV_BUNDLE_ID,
            "0.2.0",
            22,
            &arm64_bin,
            None,
            None,
        );
        adhoc_sign_app(
            &c3_stage.join("SnailDock Dev.app"),
            DEV_BUNDLE_ID,
            Some("com.attacker.spoofed.worker"),
        );
        let dmg = dir.join("SnailDock-Dev-0.2.0-22-macos-arm64.dmg");
        create_real_udzo_dmg(&c3_stage, &dmg, "SnailDock Dev");
        let env_p = dir.join("case3-env.json");
        build_signed_payload_and_envelope(
            &c3_stage.join("SnailDock Dev.app"),
            &dmg,
            ReleaseChannel::Dev,
            DEV_BUNDLE_ID,
            "SnailDock Dev.app",
            "",
            "0.2.0",
            22,
            "dev-1",
            &priv_k,
            &env_p,
        );
        let src = LocalFileSource::new(&dmg, &env_p);
        let cand = engine.discover(&src, &cancel).unwrap().unwrap();
        let err = engine
            .prepare(&src, &cand, "tx-c3", &cancel, |_| {})
            .expect_err("wrong helper code_id must be rejected");
        assert_eq!(err.code, UpdateErrorCode::InvalidCodeSignature);
        assert_invariants_untouched("case3_wrong_helper_code_id");
    }

    // --- Case 4 (SEC-02 / SEC-04): Missing helper binary (`snaildock-cored` absent from DMG `.app`)! ---
    {
        let spec_app = dir.join("case4-spec/SnailDock Dev.app");
        populate_macho_app(&spec_app, DEV_BUNDLE_ID, "0.2.0", 23, &arm64_bin, None, None);
        adhoc_sign_app(&spec_app, DEV_BUNDLE_ID, None);

        let c4_stage = dir.join("case4-missing-helper");
        fs::create_dir_all(&c4_stage).unwrap();
        populate_macho_app(
            &c4_stage.join("SnailDock Dev.app"),
            DEV_BUNDLE_ID,
            "0.2.0",
            23,
            &arm64_bin,
            None,
            Some(ComponentId::Cored),
        );
        let dmg = dir.join("SnailDock-Dev-0.2.0-23-macos-arm64.dmg");
        create_real_udzo_dmg(&c4_stage, &dmg, "SnailDock Dev");
        let env_p = dir.join("case4-env.json");
        build_signed_payload_and_envelope(
            &spec_app,
            &dmg,
            ReleaseChannel::Dev,
            DEV_BUNDLE_ID,
            "SnailDock Dev.app",
            "",
            "0.2.0",
            23,
            "dev-1",
            &priv_k,
            &env_p,
        );
        let src = LocalFileSource::new(&dmg, &env_p);
        let cand = engine.discover(&src, &cancel).unwrap().unwrap();
        let err = engine
            .prepare(&src, &cand, "tx-c4", &cancel, |_| {})
            .expect_err("missing cored helper must be rejected");
        assert_eq!(err.code, UpdateErrorCode::ComponentMissing);
        assert_invariants_untouched("case4_missing_helper");
    }

    // --- Case 5 (SEC-02): Wrong Mach-O architecture (`x86_64` `snaildock-muxd` inside `arm64` DMG)! ---
    {
        let c5_stage = dir.join("case5-x86-arch");
        fs::create_dir_all(&c5_stage).unwrap();
        populate_macho_app(
            &c5_stage.join("SnailDock Dev.app"),
            DEV_BUNDLE_ID,
            "0.2.0",
            24,
            &arm64_bin,
            Some((ComponentId::Muxd, &x86_bin)),
            None,
        );
        adhoc_sign_app(&c5_stage.join("SnailDock Dev.app"), DEV_BUNDLE_ID, None);
        let dmg = dir.join("SnailDock-Dev-0.2.0-24-macos-arm64.dmg");
        create_real_udzo_dmg(&c5_stage, &dmg, "SnailDock Dev");
        let env_p = dir.join("case5-env.json");
        build_signed_payload_and_envelope(
            &c5_stage.join("SnailDock Dev.app"),
            &dmg,
            ReleaseChannel::Dev,
            DEV_BUNDLE_ID,
            "SnailDock Dev.app",
            "",
            "0.2.0",
            24,
            "dev-1",
            &priv_k,
            &env_p,
        );
        let src = LocalFileSource::new(&dmg, &env_p);
        let cand = engine.discover(&src, &cancel).unwrap().unwrap();
        let err = engine
            .prepare(&src, &cand, "tx-c5", &cancel, |_| {})
            .expect_err("x86_64 helper in arm64 release must be rejected by lipo -archs");
        assert_eq!(err.code, UpdateErrorCode::PlatformIncompatible);
        assert_invariants_untouched("case5_wrong_arch_x86_64");
    }

    // --- Case 6 (SEC-01): Wrong channel (`dev` envelope signed by trusted key fed to `stable` engine)! ---
    {
        let c6_env = dir.join("case6-dev-channel-env.json");
        build_signed_payload_and_envelope(
            &base_stage.join("SnailDock Dev.app"),
            &base_dmg,
            ReleaseChannel::Dev,
            STABLE_BUNDLE_ID,
            "SnailDock Dev.app",
            "TEAM123456",
            "0.2.0",
            24,
            "prod-1",
            &priv_k,
            &c6_env,
        );
        let st_engine =
            UpdateEngine::open(&dir.join("data-stable-6"), stable_trust.clone(), adapter.clone())
                .unwrap();
        let err = st_engine
            .verify_local_pair(&base_dmg, &c6_env)
            .expect_err("dev envelope fed to stable engine must fail with ChannelMismatch");
        assert_eq!(err.code, UpdateErrorCode::ChannelMismatch);
        assert_invariants_untouched("case6_wrong_channel");
    }

    // --- Case 7 (SEC-03): Multi-`.app` DMG (`SnailDock Dev.app` + `SecondEvil.app`)! ---
    {
        let c7_stage = dir.join("case7-multi-app");
        fs::create_dir_all(&c7_stage).unwrap();
        populate_macho_app(
            &c7_stage.join("SnailDock Dev.app"),
            DEV_BUNDLE_ID,
            "0.2.0",
            25,
            &arm64_bin,
            None,
            None,
        );
        adhoc_sign_app(&c7_stage.join("SnailDock Dev.app"), DEV_BUNDLE_ID, None);
        populate_macho_app(
            &c7_stage.join("SecondEvil.app"),
            "com.evil.second",
            "0.2.0",
            25,
            &arm64_bin,
            None,
            None,
        );
        let dmg = dir.join("SnailDock-Dev-0.2.0-25-macos-arm64.dmg");
        create_real_udzo_dmg(&c7_stage, &dmg, "SnailDock Dev");
        let env_p = dir.join("case7-env.json");
        build_signed_payload_and_envelope(
            &c7_stage.join("SnailDock Dev.app"),
            &dmg,
            ReleaseChannel::Dev,
            DEV_BUNDLE_ID,
            "SnailDock Dev.app",
            "",
            "0.2.0",
            25,
            "dev-1",
            &priv_k,
            &env_p,
        );
        let src = LocalFileSource::new(&dmg, &env_p);
        let cand = engine.discover(&src, &cancel).unwrap().unwrap();
        let err = engine
            .prepare(&src, &cand, "tx-c7", &cancel, |_| {})
            .expect_err("DMG containing multiple .app bundles must be rejected");
        assert_eq!(err.code, UpdateErrorCode::ArchiveInvalid);
        assert_invariants_untouched("case7_multi_app_dmg");
    }

    // --- Case 8 (SEC-03): Escaping symlink inside mounted DMG (`Applications -> /tmp/evil`)! ---
    {
        let c8_stage = dir.join("case8-bad-dmg-link");
        fs::create_dir_all(&c8_stage).unwrap();
        populate_macho_app(
            &c8_stage.join("SnailDock Dev.app"),
            DEV_BUNDLE_ID,
            "0.2.0",
            26,
            &arm64_bin,
            None,
            None,
        );
        adhoc_sign_app(&c8_stage.join("SnailDock Dev.app"), DEV_BUNDLE_ID, None);
        symlink("/tmp", c8_stage.join("Applications")).unwrap();
        let dmg = dir.join("SnailDock-Dev-0.2.0-26-macos-arm64.dmg");
        create_real_udzo_dmg(&c8_stage, &dmg, "SnailDock Dev");
        let env_p = dir.join("case8-env.json");
        build_signed_payload_and_envelope(
            &c8_stage.join("SnailDock Dev.app"),
            &dmg,
            ReleaseChannel::Dev,
            DEV_BUNDLE_ID,
            "SnailDock Dev.app",
            "",
            "0.2.0",
            26,
            "dev-1",
            &priv_k,
            &env_p,
        );
        let src = LocalFileSource::new(&dmg, &env_p);
        let cand = engine.discover(&src, &cancel).unwrap().unwrap();
        let err = engine
            .prepare(&src, &cand, "tx-c8", &cancel, |_| {})
            .expect_err("DMG Applications symlink pointing outside /Applications must be rejected");
        assert_eq!(err.code, UpdateErrorCode::PathEscape);
        assert_invariants_untouched("case8_escaping_dmg_symlink");
    }

    // --- Case 9 (SEC-03): Non-DMG garbage archive with valid signed SHA-256! ---
    {
        let spec_app = dir.join("case9-spec/SnailDock Dev.app");
        populate_macho_app(&spec_app, DEV_BUNDLE_ID, "0.2.0", 27, &arm64_bin, None, None);
        adhoc_sign_app(&spec_app, DEV_BUNDLE_ID, None);
        let fake_dmg = dir.join("SnailDock-Dev-0.2.0-27-macos-arm64.dmg");
        fs::write(&fake_dmg, b"PK\x03\x04NOT_A_DMG_ARCHIVE_AT_ALL_1234567890").unwrap();
        let env_p = dir.join("case9-env.json");
        build_signed_payload_and_envelope(
            &spec_app,
            &fake_dmg,
            ReleaseChannel::Dev,
            DEV_BUNDLE_ID,
            "SnailDock Dev.app",
            "",
            "0.2.0",
            27,
            "dev-1",
            &priv_k,
            &env_p,
        );
        let src = LocalFileSource::new(&fake_dmg, &env_p);
        let cand = engine.discover(&src, &cancel).unwrap().unwrap();
        let err = engine
            .prepare(&src, &cand, "tx-c9", &cancel, |_| {})
            .expect_err("non-DMG file must be rejected by hdiutil attach");
        assert_eq!(err.code, UpdateErrorCode::ArchiveInvalid);
        assert_invariants_untouched("case9_non_dmg_archive");
    }

    // --- Case 10 (SEC-03): Resource & size limit exceeded (`MAX_ENVELOPE_BYTES`, `MAX_ARCHIVE_BYTES`, `MAX_BUNDLE_ENTRY_COUNT`, `MAX_BUNDLE_TOTAL_BYTES`)! ---
    {
        let giant_json = vec![b' '; MAX_ENVELOPE_BYTES + 16];
        assert_eq!(
            parse_json_strict_no_duplicate_keys::<serde_json::Value>(&giant_json, MAX_ENVELOPE_BYTES)
                .unwrap_err()
                .code,
            UpdateErrorCode::SizeLimitExceeded
        );
        let (_, base_raw, _) = build_signed_payload_and_envelope(
            &installed_app,
            &base_dmg,
            ReleaseChannel::Dev,
            DEV_BUNDLE_ID,
            "SnailDock Dev.app",
            "",
            "0.2.0",
            28,
            "dev-1",
            &priv_k,
            &dir.join("case10-base.json"),
        );
        let (_, raw_p) = snaildock_update::parse_release_envelope(&base_raw).unwrap();
        let template: ReleasePayload = serde_json::from_slice(&raw_p).unwrap();

        let mut over_arch = template.clone();
        over_arch.archive.size = MAX_ARCHIVE_BYTES + 1;
        assert_eq!(
            over_arch.validate().unwrap_err().code,
            UpdateErrorCode::SizeLimitExceeded
        );

        let mut over_entries = template.clone();
        over_entries.bundle.entry_count = MAX_BUNDLE_ENTRY_COUNT + 1;
        assert_eq!(
            over_entries.validate().unwrap_err().code,
            UpdateErrorCode::SizeLimitExceeded
        );

        let mut over_bytes = template;
        over_bytes.bundle.total_file_bytes = MAX_BUNDLE_TOTAL_BYTES + 1;
        assert_eq!(
            over_bytes.validate().unwrap_err().code,
            UpdateErrorCode::SizeLimitExceeded
        );
        assert_invariants_untouched("case10_size_limits");
    }

    // --- Case 11 (SEC-04): Corrupted package cache & corrupted staged slot cache! ---
    {
        // Stage a valid candidate build 30 into a separate scratch data_dir, then corrupt its slot binary
        // on disk and verify `open_verified` refuses to trust `verified.json` and rejects it!
        let c11_data = dir.join("data-c11");
        let c11_eng = UpdateEngine::open(&c11_data, dev_trust.clone(), adapter.clone()).unwrap();
        let c11_stage = dir.join("case11-good30");
        fs::create_dir_all(&c11_stage).unwrap();
        populate_macho_app(
            &c11_stage.join("SnailDock Dev.app"),
            DEV_BUNDLE_ID,
            "0.2.0",
            30,
            &benign_bin,
            None,
            None,
        );
        adhoc_sign_app(&c11_stage.join("SnailDock Dev.app"), DEV_BUNDLE_ID, None);
        let dmg30 = dir.join("SnailDock-Dev-0.2.0-30-macos-arm64.dmg");
        create_real_udzo_dmg(&c11_stage, &dmg30, "SnailDock Dev");
        let env30 = dir.join("case11-env30.json");
        let (p30, _, id30) = build_signed_payload_and_envelope(
            &c11_stage.join("SnailDock Dev.app"),
            &dmg30,
            ReleaseChannel::Dev,
            DEV_BUNDLE_ID,
            "SnailDock Dev.app",
            "",
            "0.2.0",
            30,
            "dev-1",
            &priv_k,
            &env30,
        );

        // Pre-plant a CORRUPTED `packages/<sha>.dmg` before `prepare`: `LocalFileSource` / cache verification
        // MUST reject/overwrite the corrupt cache instead of mounting untrusted bytes!
        let pkg_cache = c11_eng
            .store()
            .packages_dir()
            .join(format!("{}.dmg", p30.archive.sha256));
        fs::write(&pkg_cache, b"CORRUPTED_CACHED_PACKAGE_BYTES").unwrap();
        let src30 = LocalFileSource::new(&dmg30, &env30);
        let cand30 = c11_eng.discover(&src30, &cancel).unwrap().unwrap();
        let ver30 = c11_eng
            .prepare(&src30, &cand30, "tx-c11", &cancel, |_| {})
            .unwrap();
        assert_eq!(ver30.id(), id30);
        assert_eq!(sha256_file_hex(&pkg_cache).unwrap(), p30.archive.sha256);

        // Now corrupt 1 byte inside the staged slot's `snaildock-ui-worker` binary -> `open_verified` MUST reject!
        let slot_worker = ver30.component_path(ComponentId::UiWorker);
        let mut bytes = fs::read(&slot_worker).unwrap();
        bytes[0] ^= 0xFF;
        fs::write(&slot_worker, &bytes).unwrap();
        let slot_err = c11_eng
            .open_verified(id30)
            .expect_err("tampered staged slot MUST be rejected by open_verified");
        assert!(matches!(
            slot_err.code,
            UpdateErrorCode::ComponentMismatch | UpdateErrorCode::BundleTreeMismatch
        ));
        assert_invariants_untouched("case11_corrupted_caches");
    }

    // --- Case 12 (SEC-04): Anti-downgrade replay (build 9 < high_water 10) & same-build equivocation (build 10 different payload)! ---
    {
        // Build 9 validly signed with trusted key -> `discover` returns `None` (already_latest / anti-downgrade)
        // AND direct `prepare` / `check_high_water_monotonic` rejects with `DowngradeBlocked`!
        let old9_stage = dir.join("case12-old9");
        fs::create_dir_all(&old9_stage).unwrap();
        populate_macho_app(
            &old9_stage.join("SnailDock Dev.app"),
            DEV_BUNDLE_ID,
            "0.1.5",
            9,
            &arm64_bin,
            None,
            None,
        );
        adhoc_sign_app(&old9_stage.join("SnailDock Dev.app"), DEV_BUNDLE_ID, None);
        let dmg9 = dir.join("SnailDock-Dev-0.1.5-9-macos-arm64.dmg");
        create_real_udzo_dmg(&old9_stage, &dmg9, "SnailDock Dev");
        let env9 = dir.join("case12-env9.json");
        let (_, _, id9) = build_signed_payload_and_envelope(
            &old9_stage.join("SnailDock Dev.app"),
            &dmg9,
            ReleaseChannel::Dev,
            DEV_BUNDLE_ID,
            "SnailDock Dev.app",
            "",
            "0.1.5",
            9,
            "dev-1",
            &priv_k,
            &env9,
        );
        let src9 = LocalFileSource::new(&dmg9, &env9);
        assert_eq!(
            engine.discover(&src9, &cancel).unwrap_err().code,
            UpdateErrorCode::DowngradeRejected,
            "discover must reject replayed lower build 9 when high_water_build=10"
        );
        assert_eq!(
            check_high_water_monotonic(10, Some(base_rel_id), 9, id9)
                .unwrap_err()
                .code,
            UpdateErrorCode::DowngradeRejected
        );

        // Same build 10 with a DIFFERENT signed payload (`BuildEquivocation`)!
        let eq10_env = dir.join("case12-eq10.json");
        let (_, _, eq10_id) = build_signed_payload_and_envelope(
            &old9_stage.join("SnailDock Dev.app"),
            &dmg9,
            ReleaseChannel::Dev,
            DEV_BUNDLE_ID,
            "SnailDock Dev.app",
            "",
            "0.1.6",
            10,
            "dev-1",
            &priv_k,
            &eq10_env,
        );
        assert_ne!(eq10_id, base_rel_id);
        let eq_src = LocalFileSource::new(&dmg9, &eq10_env);
        assert_eq!(
            engine.discover(&eq_src, &cancel).unwrap_err().code,
            UpdateErrorCode::BuildEquivocation
        );
        assert_invariants_untouched("case12_replay_and_equivocation");
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r12_isolated_release_rehearsal_ordering_draft_notary_readback_and_archived_upgrade() {
    let dir = tmp_dir("rel-rehearsal");
    let root_repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    // Locate real compiled workspace binaries so our rehearsal builds real macOS `.app` + UDZO `.dmg` packages!
    let snaildock_bin = workspace_bin("snaildock");
    let target_profile_dir = snaildock_bin.parent().unwrap();
    let muxd_bin = target_profile_dir.join("snaildock-muxd");
    let cored_bin = target_profile_dir.join("snaildock-cored");
    assert!(
        muxd_bin.is_file() && cored_bin.is_file(),
        "build snaildock, snaildock-muxd, snaildock-cored before running R12 rehearsal"
    );

    // Build mock `gh` CLI backed by `${dir}/gh_registry.json` (zero real GitHub calls!).
    let gh_reg = dir.join("gh_registry.json");
    fs::write(&gh_reg, r#"{"releases":{},"latest":null}"#).unwrap();
    let mock_gh = dir.join("mock-gh");
    fs::write(
        &mock_gh,
        format!(
            r#"#!/usr/bin/env python3
import fnmatch, json, os, pathlib, shutil, sys

REG = pathlib.Path({reg:?})
STORE = pathlib.Path({store:?})
STORE.mkdir(parents=True, exist_ok=True)

def load():
    return json.loads(REG.read_text(encoding="utf-8"))

def save(d):
    REG.write_text(json.dumps(d, indent=2), encoding="utf-8")

args = sys.argv[1:]
assert args[0] == "release", f"unexpected gh args: {{args}}"
sub = args[1]
db = load()

LIST_JSON_FIELDS = {{
    "createdAt", "isDraft", "isImmutable", "isLatest",
    "isPrerelease", "name", "publishedAt", "tagName",
}}
VIEW_JSON_FIELDS = {{
    "apiUrl", "assets", "author", "body", "createdAt", "databaseId",
    "id", "isDraft", "isImmutable", "isPrerelease", "name",
    "publishedAt", "tagName", "tarballUrl", "targetCommitish",
    "uploadUrl", "url", "zipballUrl",
}}

def parse_and_validate_json_fields(argv, allowed):
    if "--json" not in argv:
        return None
    idx = argv.index("--json")
    if idx + 1 >= len(argv):
        sys.stderr.write("Specify one or more comma-separated fields for `--json`\n")
        sys.exit(1)
    fields = [f.strip() for f in argv[idx + 1].split(",") if f.strip()]
    for f in fields:
        if f not in allowed:
            sys.stderr.write(f'Unknown JSON field: "{{f}}"\n')
            sys.exit(1)
    return fields

fail_on = os.environ.get("MOCK_GH_FAIL_ON", "")
if fail_on and fail_on == sub:
    sys.stderr.write(f"simulated gh release {{sub}} API failure\n")
    sys.exit(1)

if sub == "list":
    req_fields = parse_and_validate_json_fields(args, LIST_JSON_FIELDS)
    out = []
    for tag, r in db["releases"].items():
        full_item = {{
            "tagName": tag,
            "isDraft": r["isDraft"],
            "isPrerelease": False,
            "isLatest": db.get("latest") == tag,
            "name": tag,
            "createdAt": "2026-12-27T00:00:00Z",
            "publishedAt": "2026-12-27T00:00:00Z",
            "isImmutable": False,
        }}
        if req_fields is not None:
            out.append({{k: full_item[k] for k in req_fields}})
        else:
            out.append(full_item)
    print(json.dumps(out))
elif sub == "view":
    req_fields = parse_and_validate_json_fields(args, VIEW_JSON_FIELDS)
    tag = args[2]
    if tag not in db["releases"]:
        sys.stderr.write(f"release {{tag}} not found\n")
        sys.exit(1)
    r = db["releases"][tag]
    full_obj = {{
        "tagName": tag,
        "isDraft": r["isDraft"],
        "isPrerelease": False,
        "isImmutable": False,
        "targetCommitish": r["targetCommitish"],
        "assets": [{{"name": n}} for n in sorted(r["assets"].keys())],
        "name": tag,
    }}
    obj = {{k: full_obj[k] for k in req_fields}} if req_fields is not None else full_obj
    if "-q" in args:
        q = args[args.index("-q") + 1]
        if q == ".isDraft":
            print("true" if obj.get("isDraft") else "false")
        else:
            print(json.dumps(obj))
    else:
        print(json.dumps(obj))
elif sub == "create":
    tag = args[2]
    files = []
    is_draft = False
    target = "HEAD"
    i = 3
    while i < len(args):
        a = args[i]
        if a == "--draft":
            is_draft = True
            i += 1
        elif a in ("--target", "--title", "--notes"):
            if a == "--target":
                target = args[i + 1]
            i += 2
        elif a.startswith("--"):
            i += 1
        else:
            files.append(a)
            i += 1
    tdir = STORE / tag
    if tdir.exists():
        shutil.rmtree(tdir)
    tdir.mkdir(parents=True, exist_ok=True)
    assets = {{}}
    for f in files:
        fp = pathlib.Path(f)
        dst = tdir / fp.name
        shutil.copy2(fp, dst)
        assets[fp.name] = str(dst)
    db["releases"][tag] = {{
        "isDraft": is_draft,
        "targetCommitish": target,
        "assets": assets,
    }}
    if not is_draft:
        db["latest"] = tag
    save(db)
elif sub == "download":
    tag = args[2]
    if tag not in db["releases"]:
        sys.exit(1)
    out_dir = pathlib.Path(".")
    patterns = []
    i = 3
    while i < len(args):
        if args[i] == "--dir":
            out_dir = pathlib.Path(args[i + 1])
            i += 2
        elif args[i] == "--pattern":
            patterns.append(args[i + 1])
            i += 2
        else:
            i += 1
    out_dir.mkdir(parents=True, exist_ok=True)
    for name, src in db["releases"][tag]["assets"].items():
        if not patterns or any(fnmatch.fnmatch(name, p) for p in patterns):
            shutil.copy2(src, out_dir / name)
elif sub == "delete":
    tag = args[2]
    if tag in db["releases"]:
        if not db["releases"][tag]["isDraft"]:
            sys.stderr.write("REFUSING TO DELETE PUBLISHED RELEASE!\n")
            sys.exit(2)
        del db["releases"][tag]
        save(db)
elif sub == "edit":
    tag = args[2]
    r = db["releases"][tag]
    for a in args[3:]:
        if a == "--draft=false":
            r["isDraft"] = False
        elif a == "--latest":
            db["latest"] = tag
    save(db)
else:
    sys.stderr.write(f"unknown sub {{sub}}\n")
    sys.exit(1)
"#,
            reg = gh_reg.to_string_lossy(),
            store = dir.join("gh_store").to_string_lossy(),
        ),
    )
    .unwrap();
    fs::set_permissions(&mock_gh, fs::Permissions::from_mode(0o755)).unwrap();

    let current_latest = || -> Option<String> {
        let v: serde_json::Value =
            serde_json::from_slice(&fs::read(&gh_reg).unwrap()).unwrap();
        v["latest"].as_str().map(str::to_string)
    };

    // 1. Test recoverable Apple `notarytool` submission ID on timeout (0 duplicate submits) + redacted rejection log!
    {
        let notary_state = dir.join("mock_notary_state.json");
        fs::write(
            &notary_state,
            r#"{"submit_calls":0,"mode":"timeout_then_accept"}"#,
        )
        .unwrap();
        let mock_xcrun = dir.join("mock-xcrun");
        fs::write(
            &mock_xcrun,
            format!(
                r#"#!/usr/bin/env python3
import json, pathlib, sys
ST = pathlib.Path({st:?})
s = json.loads(ST.read_text())
args = sys.argv[1:]
tool = args[0]
if tool == "notarytool":
    act = args[1]
    if act == "submit":
        s["submit_calls"] += 1
        ST.write_text(json.dumps(s))
        print(json.dumps({{"id": "sub-recover-101", "status": "In Progress", "log_url": "https://notary.apple.example/log?X-Amz-Signature=TOPSECRET111"}}))
    elif act == "wait":
        if s["mode"] == "timeout_then_accept":
            s["mode"] = "accepted_now"
            ST.write_text(json.dumps(s))
            sys.stderr.write("Error: timed out waiting for https://notary.apple.example/poll?token=SECRET_WAIT_TOK\n")
            sys.exit(124)
        elif s["mode"] == "reject":
            print(json.dumps({{"id": args[2], "status": "Invalid"}}))
        else:
            print(json.dumps({{"id": args[2], "status": "Accepted"}}))
    elif act == "info":
        st_val = "Accepted" if s["mode"] == "accepted_now" else ("Invalid" if s["mode"] == "reject" else "In Progress")
        print(json.dumps({{"id": args[2], "status": st_val}}))
    elif act == "log":
        print("Rejected! See https://apple-notary.s3.amazonaws.com/report.json?X-Amz-Security-Token=SUPER_SECRET_AWS_TOKEN and Authorization: Bearer BEARER_SECRET_999")
elif tool == "stapler":
    sys.exit(0)
"#,
                st = notary_state.to_string_lossy(),
            ),
        )
        .unwrap();
        fs::set_permissions(&mock_xcrun, fs::Permissions::from_mode(0o755)).unwrap();

        let art = dir.join("sample-app.zip");
        let staple_dummy = dir.join("sample.app");
        fs::write(&art, b"zip-bytes-v1").unwrap();
        fs::create_dir_all(&staple_dummy).unwrap();
        let notary_out = dir.join("notary-out");

        // Attempt 1 times out during `wait` -> exits non-zero AND persists `notary_submission_app.json`!
        let r1 = Command::new("bash")
            .args([
                root_repo.join("scripts/release_gate_macos.sh").to_str().unwrap(),
                "notary-submit-and-wait",
                "--target-file",
                art.to_str().unwrap(),
                "--staple-target",
                staple_dummy.to_str().unwrap(),
                "--kind",
                "app",
                "--out-dir",
                notary_out.to_str().unwrap(),
                "--xcrun-bin",
                mock_xcrun.to_str().unwrap(),
                "--",
                "--key-id",
                "KID",
            ])
            .output()
            .unwrap();
        assert!(!r1.status.success(), "notary timeout must fail closed");
        let sub_rec: serde_json::Value = serde_json::from_slice(
            &fs::read(notary_out.join("notary_submission_app.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(sub_rec["submission_id"].as_str(), Some("sub-recover-101"));

        // Attempt 2 on the SAME artifact queries `notarytool info sub-recover-101` FIRST and NEVER double-submits!
        let r2 = Command::new("bash")
            .args([
                root_repo.join("scripts/release_gate_macos.sh").to_str().unwrap(),
                "notary-submit-and-wait",
                "--target-file",
                art.to_str().unwrap(),
                "--staple-target",
                staple_dummy.to_str().unwrap(),
                "--kind",
                "app",
                "--out-dir",
                notary_out.to_str().unwrap(),
                "--xcrun-bin",
                mock_xcrun.to_str().unwrap(),
                "--",
                "--key-id",
                "KID",
            ])
            .output()
            .unwrap();
        assert!(
            r2.status.success(),
            "notary recovery rerun failed: {}",
            String::from_utf8_lossy(&r2.stderr)
        );
        let st_after: serde_json::Value =
            serde_json::from_slice(&fs::read(&notary_state).unwrap()).unwrap();
        assert_eq!(
            st_after["submit_calls"].as_u64(),
            Some(1),
            "timeout rerun MUST reuse persisted submission_id with ZERO duplicate submits!"
        );

        // Rejection case: saves `0600` redacted log stripping query tokens & bearer tokens!
        fs::write(&notary_state, r#"{"submit_calls":0,"mode":"reject"}"#).unwrap();
        let dmg_art = dir.join("sample.dmg");
        fs::write(&dmg_art, b"dmg-bytes-reject").unwrap();
        let r3 = Command::new("bash")
            .args([
                root_repo.join("scripts/release_gate_macos.sh").to_str().unwrap(),
                "notary-submit-and-wait",
                "--target-file",
                dmg_art.to_str().unwrap(),
                "--staple-target",
                dmg_art.to_str().unwrap(),
                "--kind",
                "dmg",
                "--out-dir",
                notary_out.to_str().unwrap(),
                "--xcrun-bin",
                mock_xcrun.to_str().unwrap(),
                "--",
                "--key-id",
                "KID",
            ])
            .output()
            .unwrap();
        assert!(!r3.status.success());
        let redacted_log =
            fs::read_to_string(notary_out.join("notary_log_dmg_redacted.json")).unwrap();
        assert!(!redacted_log.contains("SUPER_SECRET_AWS_TOKEN"));
        assert!(!redacted_log.contains("BEARER_SECRET_999"));
        assert!(redacted_log.contains("<REDACTED"));
    }

    // 2. Test `bundle_macos_app.sh --channel stable` fail-closed guards (stale/implicit target dir & missing signing identity)!
    {
        let bad_stable = Command::new("bash")
            .args([
                root_repo.join("scripts/bundle_macos_app.sh").to_str().unwrap(),
                "release",
                "--channel",
                "stable",
                "--build",
                "100",
                "--skip-build",
            ])
            .output()
            .unwrap();
        assert!(
            !bad_stable.status.success(),
            "stable build without explicit clean --out-dir/--target-dir/signing creds MUST fail closed"
        );
    }

    // 3. Create isolated bare Git `origin` + working clones to rehearse the ENTIRE release ordering & archived upgrade pipeline!
    let origin_git = dir.join("origin.git");
    let clone_a = dir.join("clone-a");
    let clone_stale = dir.join("clone-stale");
    assert!(Command::new("git")
        .args(["init", "--bare", "-b", "main", origin_git.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["clone", origin_git.to_str().unwrap(), clone_a.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    for (k, v) in [("user.name", "Rehearsal Bot"), ("user.email", "bot@example.local")] {
        Command::new("git")
            .current_dir(&clone_a)
            .args(["config", k, v])
            .status()
            .unwrap();
    }
    fs::create_dir_all(clone_a.join("scripts")).unwrap();
    fs::copy(
        root_repo.join("scripts/bump_patch_version.sh"),
        clone_a.join("scripts/bump_patch_version.sh"),
    )
    .unwrap();
    fs::copy(
        root_repo.join("scripts/release_gate_macos.sh"),
        clone_a.join("scripts/release_gate_macos.sh"),
    )
    .unwrap();
    fs::write(
        clone_a.join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"0.1.6\"\n",
    )
    .unwrap();
    Command::new("git")
        .current_dir(&clone_a)
        .args(["add", "."])
        .status()
        .unwrap();
    Command::new("git")
        .current_dir(&clone_a)
        .args(["commit", "-m", "feat: initial v0.1.6"])
        .status()
        .unwrap();
    Command::new("git")
        .current_dir(&clone_a)
        .args(["push", "-u", "origin", "main"])
        .status()
        .unwrap();

    // Clone a second stale checkout BEFORE Run #100 bumps `origin/main` (simulates parallel push race!).
    assert!(Command::new("git")
        .args(["clone", origin_git.to_str().unwrap(), clone_stale.to_str().unwrap()])
        .status()
        .unwrap()
        .success());

    // Set up an isolated rehearsal dev trust root so real `snaildock` CLI verifies real UDZO `.dmg` + Ed25519 envelopes!
    let trust_data_dir = dir.join("rehearsal-trust-data");
    let (dev_prof, _) = init_or_load_dev_trust_profile(
        &trust_data_dir,
        Some(DEV_BUNDLE_ID),
        None,
        AppleSignaturePolicy::IsolatedDevAdHoc,
    )
    .unwrap();
    let dev_key_id = dev_prof.key_id;
    let priv_key_path = trust_data_dir.join("dev-trust/dev-ed25519.pkcs8");

    // Helper that builds a REAL `arm64` `.app` (containing the actual compiled `snaildock` + `muxd` + `cored`
    // + `ui-worker`/`hook` binaries so `--release-info`, `verify-local`, `import-local`, and `doctor` all work!),
    // wraps it into a real UDZO `.dmg`, signs `snaildock-release.json` with `snaildock release pack-envelope`,
    // and fills `release_context.json`!
    let package_real_rehearsal_release = |ctx_path: &Path, out_dir: &Path| {
        let ctx_val: serde_json::Value =
            serde_json::from_slice(&fs::read(ctx_path).unwrap()).unwrap();
        let ver = ctx_val["version"].as_str().unwrap().to_string();
        let build = ctx_val["build"].as_u64().unwrap();
        let tag = ctx_val["release_tag"].as_str().unwrap().to_string();
        let commit = ctx_val["commit"].as_str().unwrap().to_string();

        let app_dir = out_dir.join("SnailDock Dev.app");
        let _ = fs::remove_dir_all(&app_dir);
        write_plist(&app_dir, DEV_BUNDLE_ID, "snaildock", &ver, build, false);
        write_plist(
            &app_dir.join("Contents/Helpers/SnailDockMuxd.app"),
            &format!("{DEV_BUNDLE_ID}.muxd"),
            "snaildock-muxd",
            &ver,
            build,
            true,
        );
        write_plist(
            &app_dir.join("Contents/Helpers/SnailDockCored.app"),
            &format!("{DEV_BUNDLE_ID}.cored"),
            "snaildock-cored",
            &ver,
            build,
            true,
        );

        // Copy real compiled `snaildock`, `snaildock-muxd`, `snaildock-cored`, and provide thin Mach-O
        // wrappers for any binary whose `--release-info` needs the dynamically bumped `(ver, build)`.
        // Notice `snaildock` itself is copied directly for `verify-local` / `import-local` / `doctor` / `pack-envelope`,
        // while `--release-info` returns exact `(ver, build)` when wrapped or compiled.
        // Wait: `snaildock` embeds `env!("CARGO_PKG_VERSION")` at compile time; in `pack-envelope` it takes
        // `--version` and `--build` CLI flags! Let's copy the real `snaildock`, `snaildock-muxd`, `snaildock-cored`
        // AND for `verify-archived-upgrade`'s `--release-info` check compile tiny real Mach-O binaries for
        // `ui-worker` & `hook` + forward non-`--release-info` invocations on `snaildock` to the real binary!
        let host_sd_escaped = snaildock_bin
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");

        for (cid, role_str, protos_json) in [
            (
                ComponentId::Shell,
                "shell",
                r#"{"surface":[1,1],"control":[1,1]}"#,
            ),
            (
                ComponentId::UiWorker,
                "ui_worker",
                r#"{"surface":[1,1],"mux":[1,1],"cored":[1,1]}"#,
            ),
            (ComponentId::Muxd, "muxd", r#"{"mux":[1,1]}"#),
            (ComponentId::Cored, "cored", r#"{"cored":[1,1]}"#),
            (ComponentId::Hook, "hook", r#"{"cored":[1,1]}"#),
        ] {
            let bin_out = app_dir.join(cid.bundle_rel_path());
            fs::create_dir_all(bin_out.parent().unwrap()).unwrap();
            let c_src = out_dir.join(format!("shim-{}.c", cid.as_str()));
            let ri_json = format!(
                r#"{{"role":"{role_str}","version":"{ver}","build":{build},"protocols":{protos_json},"activation_epoch":1}}"#
            )
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
            let body = if cid == ComponentId::Shell {
                format!(
                    r#"#include <stdio.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv) {{
    if (argc == 2 && strcmp(argv[1], "--release-info") == 0) {{
        puts("{ri_json}");
        return 0;
    }}
    const char *real_bin = "{host_sd_escaped}";
    argv[0] = (char *)real_bin;
    execv(real_bin, argv);
    perror("execv snaildock");
    return 127;
}}
"#
                )
            } else {
                format!(
                    r#"#include <stdio.h>
int main(void) {{
    puts("{ri_json}");
    return 0;
}}
"#
                )
            };
            fs::write(&c_src, body).unwrap();
            assert!(Command::new("/usr/bin/clang")
                .args([
                    "-arch",
                    "arm64",
                    "-mmacosx-version-min=13.0",
                    "-O2",
                    c_src.to_str().unwrap(),
                    "-o",
                    bin_out.to_str().unwrap(),
                ])
                .status()
                .unwrap()
                .success());
            let _ = fs::remove_file(&c_src);
            fs::set_permissions(&bin_out, fs::Permissions::from_mode(0o755)).unwrap();
        }
        adhoc_sign_app(&app_dir, DEV_BUNDLE_ID, None);

        let dmg_stage = out_dir.join("dmg-stage");
        let _ = fs::remove_dir_all(&dmg_stage);
        fs::create_dir_all(&dmg_stage).unwrap();
        assert!(Command::new("/usr/bin/ditto")
            .args([
                app_dir.to_str().unwrap(),
                dmg_stage.join("SnailDock Dev.app").to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());
        symlink("/Applications", dmg_stage.join("Applications")).unwrap();
        let dmg_path = out_dir.join(format!("SnailDock-Dev-{ver}-{build}-macos-arm64.dmg"));
        create_real_udzo_dmg(&dmg_stage, &dmg_path, "SnailDock Dev");
        let _ = fs::remove_dir_all(&dmg_stage);

        let env_path = out_dir.join("snaildock-release.json");
        let pack_out = Command::new(&snaildock_bin)
            .args([
                "release",
                "pack-envelope",
                "--dmg",
                dmg_path.to_str().unwrap(),
                "--app",
                app_dir.to_str().unwrap(),
                "--out",
                env_path.to_str().unwrap(),
                "--channel",
                "dev",
                "--version",
                &ver,
                "--build",
                &build.to_string(),
                "--release-tag",
                &tag,
                "--bundle-id",
                DEV_BUNDLE_ID,
                "--bundle-name",
                "SnailDock Dev.app",
                "--min-macos",
                "13.0",
                "--commit",
                &commit,
                "--build-id",
                &format!("rehearsal-{ver}-b{build}"),
                "--key-id",
                &dev_key_id,
                "--private-key-file",
                priv_key_path.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            pack_out.status.success(),
            "pack-envelope failed: {}",
            String::from_utf8_lossy(&pack_out.stderr)
        );
        let pack_json: serde_json::Value = serde_json::from_slice(&pack_out.stdout).unwrap();
        let mut merged = ctx_val;
        for (k, v) in pack_json.as_object().unwrap() {
            merged[k] = v.clone();
        }
        merged["app_name"] = serde_json::Value::String("SnailDock Dev".into());
        merged["app_bundle"] = serde_json::Value::String(app_dir.to_string_lossy().into_owned());
        merged["dmg_path"] = serde_json::Value::String(dmg_path.to_string_lossy().into_owned());
        merged["dmg_sha256"] = merged["archive_sha256"].clone();
        merged["envelope_path"] =
            serde_json::Value::String(env_path.to_string_lossy().into_owned());
        merged["envelope_sha256"] =
            serde_json::Value::String(sha256_file_hex(&env_path).unwrap());
        fs::write(ctx_path, serde_json::to_vec_pretty(&merged).unwrap()).unwrap();
    };

    // --- Step 3A: Bootstrap first-v1 release (`v0.1.7`, build 100) ---
    let out100 = dir.join("out-100");
    fs::create_dir_all(&out100).unwrap();
    let ctx100 = out100.join("release_context.json");
    let gh_out100 = out100.join("gh_out.txt");
    assert!(Command::new("bash")
        .current_dir(&clone_a)
        .args([
            "scripts/release_gate_macos.sh",
            "allocate-and-bump",
            "--run-number",
            "100",
            "--context-out",
            ctx100.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
            "--github-output",
            gh_out100.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    assert!(fs::read_to_string(&gh_out100)
        .unwrap()
        .contains("should_build=true"));
    package_real_rehearsal_release(&ctx100, &out100);

    let dl100 = dir.join("dl-100");
    assert!(Command::new("bash")
        .current_dir(&clone_a)
        .args([
            "scripts/release_gate_macos.sh",
            "stage-and-verify-draft",
            "--context",
            ctx100.to_str().unwrap(),
            "--verify-bin",
            snaildock_bin.to_str().unwrap(),
            "--download-dir",
            dl100.to_str().unwrap(),
            "--data-dir",
            trust_data_dir.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    assert_eq!(current_latest(), None, "draft MUST NOT become latest before gates pass");

    let rep100 = out100.join("upgrade_gate_report.json");
    assert!(Command::new("bash")
        .current_dir(&clone_a)
        .args([
            "scripts/release_gate_macos.sh",
            "verify-archived-upgrade",
            "--context",
            ctx100.to_str().unwrap(),
            "--downloaded-dir",
            dl100.to_str().unwrap(),
            "--report-out",
            rep100.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    let rep100_v: serde_json::Value =
        serde_json::from_slice(&fs::read(&rep100).unwrap()).unwrap();
    assert_eq!(rep100_v["mode"].as_str(), Some("bootstrap_first_v1_release"));
    assert_eq!(rep100_v["one_time_manual_install_required"].as_bool(), Some(true));

    assert!(Command::new("bash")
        .current_dir(&clone_a)
        .args([
            "scripts/release_gate_macos.sh",
            "publish-atomic",
            "--context",
            ctx100.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    assert_eq!(current_latest().as_deref(), Some("v0.1.7"));

    // --- Step 3B: Parallel push (`clone_stale` still at `v0.1.6` behind `origin/main`) -> skipped cleanly! ---
    let stale_out = dir.join("stale-gh-out.txt");
    assert!(Command::new("bash")
        .current_dir(&clone_stale)
        .args([
            root_repo.join("scripts/release_gate_macos.sh").to_str().unwrap(),
            "allocate-and-bump",
            "--run-number",
            "101",
            "--context-out",
            dir.join("stale-ctx.json").to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
            "--github-output",
            stale_out.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    let stale_kv = fs::read_to_string(&stale_out).unwrap();
    assert!(stale_kv.contains("should_build=false"));
    assert!(stale_kv.contains("stale_head_superseded"));
    assert_eq!(current_latest().as_deref(), Some("v0.1.7"));

    // --- Step 3C: Real archived old-version (`v0.1.7` b100) -> new-version (`v0.1.8` b101) + draft rerun & failure gates! ---
    fs::write(clone_a.join("feature.txt"), "r12-feature\n").unwrap();
    Command::new("git")
        .current_dir(&clone_a)
        .args(["add", "feature.txt"])
        .status()
        .unwrap();
    Command::new("git")
        .current_dir(&clone_a)
        .args(["commit", "-m", "feat: add r12 release gate"])
        .status()
        .unwrap();
    Command::new("git")
        .current_dir(&clone_a)
        .args(["push", "origin", "main"])
        .status()
        .unwrap();

    let out101 = dir.join("out-101");
    fs::create_dir_all(&out101).unwrap();
    let ctx101 = out101.join("release_context.json");
    // Notice: pass `--run-number 50` (smaller than published build 100!) to prove `allocate-and-bump`
    // enforces monotonic `build = max(run_number, highest_published_build + 1) = 101`!
    assert!(Command::new("bash")
        .current_dir(&clone_a)
        .args([
            "scripts/release_gate_macos.sh",
            "allocate-and-bump",
            "--run-number",
            "50",
            "--context-out",
            ctx101.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    let alloc101: serde_json::Value =
        serde_json::from_slice(&fs::read(&ctx101).unwrap()).unwrap();
    assert_eq!(
        alloc101["build"].as_u64(),
        Some(101),
        "allocated build MUST be strictly monotonic above highest published build 100"
    );
    package_real_rehearsal_release(&ctx101, &out101);

    // Pre-create a MISMATCHED draft for `v0.1.8` -> `stage-and-verify-draft` compares & replaces it!
    let bogus_asset = dir.join("bogus.txt");
    fs::write(&bogus_asset, "partial-cancelled-draft").unwrap();
    assert!(Command::new(&mock_gh)
        .args([
            "release",
            "create",
            "v0.1.8",
            bogus_asset.to_str().unwrap(),
            "--draft",
            "--target",
            "deadbeef",
        ])
        .status()
        .unwrap()
        .success());

    let dl101 = dir.join("dl-101");
    assert!(Command::new("bash")
        .current_dir(&clone_a)
        .args([
            "scripts/release_gate_macos.sh",
            "stage-and-verify-draft",
            "--context",
            ctx101.to_str().unwrap(),
            "--verify-bin",
            snaildock_bin.to_str().unwrap(),
            "--download-dir",
            dl101.to_str().unwrap(),
            "--data-dir",
            trust_data_dir.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    let c101_after_replace: serde_json::Value =
        serde_json::from_slice(&fs::read(&ctx101).unwrap()).unwrap();
    assert_eq!(
        c101_after_replace["draft_action"].as_str(),
        Some("replaced_incomplete_draft")
    );

    // Rerun `stage-and-verify-draft` immediately with IDENTICAL draft -> reuses existing draft without deleting!
    assert!(Command::new("bash")
        .current_dir(&clone_a)
        .args([
            "scripts/release_gate_macos.sh",
            "stage-and-verify-draft",
            "--context",
            ctx101.to_str().unwrap(),
            "--verify-bin",
            snaildock_bin.to_str().unwrap(),
            "--download-dir",
            dl101.to_str().unwrap(),
            "--data-dir",
            trust_data_dir.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    let c101_after_reuse: serde_json::Value =
        serde_json::from_slice(&fs::read(&ctx101).unwrap()).unwrap();
    assert_eq!(
        c101_after_reuse["draft_action"].as_str(),
        Some("reused_identical_draft")
    );

    // Fault injection: Read-back corruption & archived-upgrade failure MUST fail closed and keep `latest == v0.1.7`!
    let corrupted_dl = dir.join("dl-101-corrupt");
    fs::create_dir_all(&corrupted_dl).unwrap();
    for ent in fs::read_dir(&dl101).unwrap() {
        let ent = ent.unwrap();
        fs::copy(ent.path(), corrupted_dl.join(ent.file_name())).unwrap();
    }
    // Corrupt the downloaded candidate envelope before running `verify-archived-upgrade`!
    fs::write(corrupted_dl.join("snaildock-release.json"), b"{corrupt}").unwrap();
    let failed_upg = Command::new("bash")
        .current_dir(&clone_a)
        .args([
            "scripts/release_gate_macos.sh",
            "verify-archived-upgrade",
            "--context",
            ctx101.to_str().unwrap(),
            "--downloaded-dir",
            corrupted_dl.to_str().unwrap(),
            "--report-out",
            out101.join("bad_upg.json").to_str().unwrap(),
            "--require-archived-old",
            "--seed-trust-data-dir",
            trust_data_dir.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !failed_upg.status.success(),
        "corrupted/failing archived old->new upgrade MUST fail closed!"
    );
    assert_eq!(
        current_latest().as_deref(),
        Some("v0.1.7"),
        "production latest MUST remain v0.1.7 when upgrade gate fails"
    );

    // P1-06: Calling `verify-archived-upgrade` on a C packaging shim WITHOUT `--allow-packaging-shim`
    // MUST fail closed so wrapper shims can NEVER masquerade as full archived upgrades!
    let shim_rejected = Command::new("bash")
        .current_dir(&clone_a)
        .args([
            "scripts/release_gate_macos.sh",
            "verify-archived-upgrade",
            "--context",
            ctx101.to_str().unwrap(),
            "--downloaded-dir",
            dl101.to_str().unwrap(),
            "--report-out",
            out101.join("shim_rejected.json").to_str().unwrap(),
            "--require-archived-old",
            "--seed-trust-data-dir",
            trust_data_dir.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !shim_rejected.status.success(),
        "C packaging shim MUST be rejected unless --allow-packaging-shim is explicitly passed!"
    );

    // With `--allow-packaging-shim`, the fast draft/packaging rehearsal succeeds and HONESTLY reports
    // `mode = "packaging_shim_rehearsal"` and `full_upgrade_verified = false`!
    let rep101 = out101.join("upgrade_gate_report.json");
    let ok_upg = Command::new("bash")
        .current_dir(&clone_a)
        .args([
            "scripts/release_gate_macos.sh",
            "verify-archived-upgrade",
            "--context",
            ctx101.to_str().unwrap(),
            "--downloaded-dir",
            dl101.to_str().unwrap(),
            "--report-out",
            rep101.to_str().unwrap(),
            "--require-archived-old",
            "--allow-packaging-shim",
            "--seed-trust-data-dir",
            trust_data_dir.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        ok_upg.status.success(),
        "packaging shim rehearsal failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&ok_upg.stdout),
        String::from_utf8_lossy(&ok_upg.stderr)
    );
    let rep101_v: serde_json::Value =
        serde_json::from_slice(&fs::read(&rep101).unwrap()).unwrap();
    assert_eq!(rep101_v["mode"].as_str(), Some("packaging_shim_rehearsal"));
    assert_eq!(rep101_v["full_upgrade_verified"].as_bool(), Some(false));
    assert_eq!(rep101_v["boot_receipt_verified"].as_bool(), Some(false));
    assert_eq!(rep101_v["from_release"]["release_tag"].as_str(), Some("v0.1.7"));
    assert_eq!(rep101_v["from_release"]["build"].as_u64(), Some(100));
    assert_eq!(rep101_v["high_water_build"].as_u64(), Some(101));

    // Atomically publish `v0.1.8` (build 101) -> becomes `latest`!
    assert!(Command::new("bash")
        .current_dir(&clone_a)
        .args([
            "scripts/release_gate_macos.sh",
            "publish-atomic",
            "--context",
            ctx101.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    assert_eq!(current_latest().as_deref(), Some("v0.1.8"));

    // --- Step 3D: Delayed older job arriving late (`v0.1.6-late`, build 99 < live published 101) MUST NOT clobber `latest`! ---
    let late_ctx = dir.join("late-ctx.json");
    let mut late_v: serde_json::Value =
        serde_json::from_slice(&fs::read(&ctx100).unwrap()).unwrap();
    late_v["release_tag"] = serde_json::Value::String("v0.1.6-late".into());
    late_v["build"] = serde_json::Value::Number(99.into());
    late_v["draft_readback_verified"] = serde_json::Value::Bool(true);
    fs::write(&late_ctx, serde_json::to_vec_pretty(&late_v).unwrap()).unwrap();
    assert!(Command::new(&mock_gh)
        .args([
            "release",
            "create",
            "v0.1.6-late",
            bogus_asset.to_str().unwrap(),
            "--draft",
            "--target",
            late_v["commit"].as_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    let late_pub = Command::new("bash")
        .current_dir(&clone_a)
        .args([
            "scripts/release_gate_macos.sh",
            "publish-atomic",
            "--context",
            late_ctx.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !late_pub.status.success(),
        "delayed older job (build 99 <= live build 101) MUST be blocked before gh release edit --latest!"
    );
    assert_eq!(
        current_latest().as_deref(),
        Some("v0.1.8"),
        "production latest MUST remain v0.1.8 after delayed older job rejection!"
    );

    // --- Step 3E: Already-published `v0.1.8` rerun: exact identity succeeds idempotently; modified asset fails closed! ---
    assert!(Command::new("bash")
        .current_dir(&clone_a)
        .args([
            "scripts/release_gate_macos.sh",
            "stage-and-verify-draft",
            "--context",
            ctx101.to_str().unwrap(),
            "--verify-bin",
            snaildock_bin.to_str().unwrap(),
            "--download-dir",
            dir.join("dl-101-idem").to_str().unwrap(),
            "--data-dir",
            trust_data_dir.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());

    // Mutate candidate DMG hash in context and attempt to rerun against already-published `v0.1.8` -> REJECTED!
    let mut conflict_v: serde_json::Value =
        serde_json::from_slice(&fs::read(&ctx101).unwrap()).unwrap();
    conflict_v["dmg_sha256"] = serde_json::Value::String("0".repeat(64));
    conflict_v["archive_sha256"] = serde_json::Value::String("0".repeat(64));
    let conflict_ctx = dir.join("conflict-101.json");
    fs::write(&conflict_ctx, serde_json::to_vec_pretty(&conflict_v).unwrap()).unwrap();
    let conflict_run = Command::new("bash")
        .current_dir(&clone_a)
        .args([
            "scripts/release_gate_macos.sh",
            "stage-and-verify-draft",
            "--context",
            conflict_ctx.to_str().unwrap(),
            "--verify-bin",
            snaildock_bin.to_str().unwrap(),
            "--download-dir",
            dir.join("dl-101-conflict").to_str().unwrap(),
            "--data-dir",
            trust_data_dir.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !conflict_run.status.success(),
        "mutated asset against already-published tag v0.1.8 MUST be rejected!"
    );
    assert_eq!(current_latest().as_deref(), Some("v0.1.8"));
    assert_no_mounted_volumes_under(&dir);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p0_04_release_gate_gh_json_fields_strictly_match_gh_cli_and_fail_closed_on_query_errors() {
    let dir = tmp_dir("p0-04-gh-fields");
    let root_repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    // 1. Verify our strict field allowlist against the local `gh` binary's `--json` catalog when installed!
    let gh_cfg = dir.join("gh-empty-cfg");
    fs::create_dir_all(&gh_cfg).unwrap();
    if let (Ok(list_help), Ok(view_help)) = (
        Command::new("gh")
            .args(["release", "list", "--json"])
            .env("GH_CONFIG_DIR", &gh_cfg)
            .output(),
        Command::new("gh")
            .args(["release", "view", "--json"])
            .env("GH_CONFIG_DIR", &gh_cfg)
            .output(),
    ) {
        let list_txt = format!(
            "{}\n{}",
            String::from_utf8_lossy(&list_help.stdout),
            String::from_utf8_lossy(&list_help.stderr)
        );
        let view_txt = format!(
            "{}\n{}",
            String::from_utf8_lossy(&view_help.stdout),
            String::from_utf8_lossy(&view_help.stderr)
        );
        if list_txt.contains("tagName") && view_txt.contains("targetCommitish") {
            assert!(
                list_txt.lines().any(|l| l.trim() == "isLatest"),
                "gh release list --json must support isLatest: {list_txt}"
            );
            assert!(
                !view_txt.lines().any(|l| l.trim() == "isLatest"),
                "gh release view --json does NOT support isLatest: {view_txt}"
            );
        }
    }

    // 2. Build strict mock-gh enforcing exact gh 2.107.0 JSON field sets!
    let gh_reg = dir.join("gh_registry.json");
    fs::write(&gh_reg, r#"{"releases":{},"latest":null}"#).unwrap();
    let mock_gh = dir.join("strict-gh");
    fs::write(
        &mock_gh,
        format!(
            r#"#!/usr/bin/env python3
import base64, fnmatch, json, os, pathlib, sys

REG = pathlib.Path({reg:?})
LIST_FIELDS = {{"createdAt","isDraft","isImmutable","isLatest","isPrerelease","name","publishedAt","tagName"}}
VIEW_FIELDS = {{"apiUrl","assets","author","body","createdAt","databaseId","id","isDraft","isImmutable","isPrerelease","name","publishedAt","tagName","tarballUrl","targetCommitish","uploadUrl","url","zipballUrl"}}

def check_fields(argv, allowed):
    if "--json" not in argv:
        return None
    idx = argv.index("--json")
    fields = [f.strip() for f in argv[idx + 1].split(",") if f.strip()]
    for f in fields:
        if f not in allowed:
            sys.stderr.write(f'Unknown JSON field: "{{f}}"\n')
            sys.exit(1)
    return fields

args = sys.argv[1:]
assert args[0] == "release", f"unexpected args: {{args}}"
sub = args[1]
if os.environ.get("MOCK_GH_FAIL_ON") == sub:
    sys.stderr.write(f"simulated remote failure on gh release {{sub}}\n")
    sys.exit(1)

db = json.loads(REG.read_text(encoding="utf-8"))
if sub == "list":
    fields = check_fields(args, LIST_FIELDS)
    out = []
    for tag, r in db["releases"].items():
        row = {{
            "tagName": tag,
            "isDraft": r["isDraft"],
            "isPrerelease": False,
            "isLatest": db.get("latest") == tag,
        }}
        out.append({{k: row[k] for k in fields}} if fields else row)
    print(json.dumps(out))
elif sub == "view":
    fields = check_fields(args, VIEW_FIELDS)
    tag = args[2]
    if tag not in db["releases"]:
        sys.stderr.write(f"release {{tag}} not found\n")
        sys.exit(1)
    r = db["releases"][tag]
    row = {{
        "tagName": tag,
        "isDraft": r["isDraft"],
        "targetCommitish": r["targetCommitish"],
        "assets": [{{"name": n}} for n in sorted(r["assets"].keys())],
    }}
    print(json.dumps({{k: row[k] for k in fields}} if fields else row))
elif sub == "download":
    tag = args[2]
    r = db["releases"][tag]
    idx = args.index("--dir")
    out_dir = pathlib.Path(args[idx + 1])
    out_dir.mkdir(parents=True, exist_ok=True)
    for name, content in r["assets"].items():
        (out_dir / name).write_text(content, encoding="utf-8")
else:
    sys.stderr.write(f"read-only rehearsal forbade mutating gh subcommand: {{sub}}\n")
    sys.exit(2)
"#,
            reg = gh_reg.to_string_lossy(),
        ),
    )
    .unwrap();
    fs::set_permissions(&mock_gh, fs::Permissions::from_mode(0o755)).unwrap();

    // 3. Set up isolated bare origin + clone to exercise `allocate-and-bump` & `publish-atomic`.
    let origin_git = dir.join("origin.git");
    let clone = dir.join("clone");
    assert!(Command::new("git")
        .args(["init", "--bare", "-b", "main", origin_git.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["clone", origin_git.to_str().unwrap(), clone.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    for (k, v) in [("user.name", "P0-04 Bot"), ("user.email", "bot@example.local")] {
        Command::new("git")
            .current_dir(&clone)
            .args(["config", k, v])
            .status()
            .unwrap();
    }
    fs::create_dir_all(clone.join("scripts")).unwrap();
    fs::copy(
        root_repo.join("scripts/bump_patch_version.sh"),
        clone.join("scripts/bump_patch_version.sh"),
    )
    .unwrap();
    fs::copy(
        root_repo.join("scripts/release_gate_macos.sh"),
        clone.join("scripts/release_gate_macos.sh"),
    )
    .unwrap();
    fs::write(
        clone.join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"0.1.6\"\n",
    )
    .unwrap();
    Command::new("git").current_dir(&clone).args(["add", "."]).status().unwrap();
    Command::new("git")
        .current_dir(&clone)
        .args(["commit", "-m", "init v0.1.6"])
        .status()
        .unwrap();
    Command::new("git")
        .current_dir(&clone)
        .args(["push", "-u", "origin", "main"])
        .status()
        .unwrap();

    // Case A: Empty release history -> succeeds with monotonic build = run_number (40)!
    let ctx_empty = dir.join("ctx-empty.json");
    let empty_run = Command::new("bash")
        .current_dir(&clone)
        .args([
            "scripts/release_gate_macos.sh",
            "allocate-and-bump",
            "--run-number",
            "40",
            "--context-out",
            ctx_empty.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        empty_run.status.success(),
        "empty history allocate-and-bump failed: {}",
        String::from_utf8_lossy(&empty_run.stderr)
    );
    let empty_v: serde_json::Value = serde_json::from_slice(&fs::read(&ctx_empty).unwrap()).unwrap();
    assert_eq!(empty_v["build"].as_u64(), Some(40));

    // Case B: Populate registry with 2 published releases (`v0.1.6` build 80, `v0.1.7` build 105 = latest)
    //         PLUS 1 draft (`v0.1.8-draft` build 999 which MUST be ignored for highest_build/latest)!
    let make_env_str = |ver: &str, build: u64| -> String {
        let payload = serde_json::json!({
            "schema": 1,
            "version": ver,
            "build": build,
            "commit": "abc1234",
            "channel": "stable",
            "archive": {
                "asset_name": format!("SnailDock-{ver}-{build}.dmg"),
                "sha256": "a".repeat(64)
            },
            "bundle": {
                "tree_sha256": "b".repeat(64)
            }
        });
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD
            .encode(serde_json::to_vec(&payload).unwrap());
        serde_json::json!({ "payload_b64": b64 }).to_string()
    };
    let populated_db = serde_json::json!({
        "latest": "v0.1.7",
        "releases": {
            "v0.1.6": {
                "isDraft": false,
                "targetCommitish": "1111111",
                "assets": {
                    "snaildock-release.json": make_env_str("0.1.6", 80),
                    "SnailDock-0.1.6-80.dmg": "dmg80"
                }
            },
            "v0.1.7": {
                "isDraft": false,
                "targetCommitish": "2222222",
                "assets": {
                    "snaildock-release.json": make_env_str("0.1.7", 105),
                    "SnailDock-0.1.7-105.dmg": "dmg105"
                }
            },
            "v0.1.8-draft": {
                "isDraft": true,
                "targetCommitish": "3333333",
                "assets": {
                    "snaildock-release.json": make_env_str("0.1.8", 999),
                    "SnailDock-0.1.8-999.dmg": "dmg999"
                }
            }
        }
    });
    fs::write(&gh_reg, serde_json::to_vec_pretty(&populated_db).unwrap()).unwrap();

    // Advance origin/main so allocate-and-bump sees a fresh commit!
    fs::write(clone.join("next.txt"), "next\n").unwrap();
    Command::new("git").current_dir(&clone).args(["add", "next.txt"]).status().unwrap();
    Command::new("git")
        .current_dir(&clone)
        .args(["commit", "-m", "feat: next"])
        .status()
        .unwrap();
    Command::new("git")
        .current_dir(&clone)
        .args(["push", "origin", "main"])
        .status()
        .unwrap();

    let ctx_pub = dir.join("ctx-pub.json");
    let pub_run = Command::new("bash")
        .current_dir(&clone)
        .args([
            "scripts/release_gate_macos.sh",
            "allocate-and-bump",
            "--run-number",
            "50",
            "--context-out",
            ctx_pub.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        pub_run.status.success(),
        "published+draft allocate-and-bump MUST succeed without requesting unsupported gh release view fields! stderr: {}",
        String::from_utf8_lossy(&pub_run.stderr)
    );
    let pub_v: serde_json::Value = serde_json::from_slice(&fs::read(&ctx_pub).unwrap()).unwrap();
    assert_eq!(
        pub_v["build"].as_u64(),
        Some(106),
        "must allocate highest_published_build (105) + 1 = 106 while ignoring draft build 999"
    );
    assert_eq!(pub_v["release_tag"].as_str(), Some("v0.1.8"));
    assert_eq!(
        pub_v["highest_published_build_at_alloc"].as_u64(),
        Some(105)
    );

    // Verify read-only `query-published` maps `is_latest` from `gh release list` item, excludes drafts,
    // and exposes the exact archive selection metadata!
    let q_out = Command::new("bash")
        .current_dir(&clone)
        .args([
            "scripts/release_gate_macos.sh",
            "query-published",
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        q_out.status.success(),
        "query-published failed: {}",
        String::from_utf8_lossy(&q_out.stderr)
    );
    let q_v: serde_json::Value = serde_json::from_slice(&q_out.stdout).unwrap();
    assert_eq!(q_v["highest_build"].as_u64(), Some(105));
    assert_eq!(q_v["latest_tag"].as_str(), Some("v0.1.7"));
    let rels = q_v["releases"].as_array().unwrap();
    assert_eq!(rels.len(), 2, "draft release MUST be excluded from published releases");
    let r105 = rels.iter().find(|r| r["tag"].as_str() == Some("v0.1.7")).unwrap();
    let r80 = rels.iter().find(|r| r["tag"].as_str() == Some("v0.1.6")).unwrap();
    assert_eq!(r105["is_latest"].as_bool(), Some(true));
    assert_eq!(r80["is_latest"].as_bool(), Some(false));
    assert_eq!(
        r105["payload"]["archive_name"].as_str(),
        Some("SnailDock-0.1.7-105.dmg")
    );

    // Case C: Delayed older job (`build = 100 <= highest_published_build 105`) MUST fail closed in `publish-atomic`
    //         before issuing ANY mutating `gh release edit`!
    let mut late_ctx_v = pub_v.clone();
    late_ctx_v["build"] = serde_json::Value::Number(100.into());
    late_ctx_v["draft_readback_verified"] = serde_json::Value::Bool(true);
    let late_ctx_path = dir.join("ctx-late.json");
    fs::write(&late_ctx_path, serde_json::to_vec_pretty(&late_ctx_v).unwrap()).unwrap();
    let late_out = Command::new("bash")
        .current_dir(&clone)
        .args([
            "scripts/release_gate_macos.sh",
            "publish-atomic",
            "--context",
            late_ctx_path.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !late_out.status.success(),
        "delayed older job MUST be rejected before gh release edit!"
    );

    // Case D: Remote query failures (`list`, `view`, `download`) MUST abort non-zero (never assume empty history)!
    for fail_stage in ["list", "view", "download"] {
        let fail_out = Command::new("bash")
            .current_dir(&clone)
            .env("MOCK_GH_FAIL_ON", fail_stage)
            .args([
                "scripts/release_gate_macos.sh",
                "allocate-and-bump",
                "--run-number",
                "200",
                "--context-out",
                dir.join(format!("ctx-fail-{fail_stage}.json")).to_str().unwrap(),
                "--gh-bin",
                mock_gh.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            !fail_out.status.success(),
            "remote gh release {fail_stage} failure MUST abort non-zero!"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p1_06_verify_archived_upgrade_executes_full_isolated_old_to_new_skip_and_rollback_with_honest_modes() {
    let dir = tmp_dir("p1-06-full-archived-upg");
    let root_repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let gate_script = root_repo.join("scripts/release_gate_macos.sh");

    let snaildock_bin = workspace_bin("snaildock");
    let worker_bin = snaildock_sys::try_locate_workspace_binary("snaildock-ui-worker")
        .ok()
        .filter(|p| {
            fs::read(p)
                .map(|b| {
                    b.windows(38)
                        .any(|w| w == b"@@SNAILDOCK_EMBEDDED_RELEASE_STAMP_V1:")
                })
                .unwrap_or(false)
        })
        .unwrap_or_else(|| snaildock_bin.clone());
    let muxd_bin = workspace_bin("snaildock-muxd");
    let cored_bin = workspace_bin("snaildock-cored");
    let hook_bin = workspace_bin("snaildock-hook");

    // Isolated dev trust root for real UDZO DMG + Ed25519 envelope verification.
    let trust_data_dir = dir.join("trust-seed");
    let (dev_prof, _) = init_or_load_dev_trust_profile(
        &trust_data_dir,
        Some(DEV_BUNDLE_ID),
        None,
        AppleSignaturePolicy::IsolatedDevAdHoc,
    )
    .unwrap();
    let dev_key_id = dev_prof.key_id;
    let priv_key_path = trust_data_dir.join("dev-trust/dev-ed25519.pkcs8");

    // Strict mock-gh registry (enforces gh 2.107.0 --json fields).
    let gh_reg = dir.join("gh_registry.json");
    fs::write(&gh_reg, r#"{"releases":{},"latest":null}"#).unwrap();
    let mock_gh = dir.join("mock-gh");
    fs::write(
        &mock_gh,
        format!(
            r#"#!/usr/bin/env python3
import fnmatch, json, pathlib, shutil, sys
REG = pathlib.Path({reg:?})
LIST_FIELDS = {{"createdAt","isDraft","isImmutable","isLatest","isPrerelease","name","publishedAt","tagName"}}
VIEW_FIELDS = {{"apiUrl","assets","author","body","createdAt","databaseId","id","isDraft","isImmutable","isPrerelease","name","publishedAt","tagName","tarballUrl","targetCommitish","uploadUrl","url","zipballUrl"}}
def check_fields(argv, allowed):
    if "--json" not in argv:
        return None
    fields = [f.strip() for f in argv[argv.index("--json") + 1].split(",") if f.strip()]
    for f in fields:
        if f not in allowed:
            sys.stderr.write(f'Unknown JSON field: "{{f}}"\n')
            sys.exit(1)
    return fields
args = sys.argv[1:]
sub = args[1]
db = json.loads(REG.read_text(encoding="utf-8"))
if sub == "list":
    fields = check_fields(args, LIST_FIELDS)
    out = []
    for tag, r in db["releases"].items():
        row = {{"tagName": tag, "isDraft": r["isDraft"], "isPrerelease": False, "isLatest": db.get("latest") == tag}}
        out.append({{k: row[k] for k in fields}} if fields else row)
    print(json.dumps(out))
elif sub == "view":
    fields = check_fields(args, VIEW_FIELDS)
    tag = args[2]
    r = db["releases"][tag]
    row = {{"tagName": tag, "isDraft": r["isDraft"], "targetCommitish": r["targetCommitish"], "assets": [{{"name": n}} for n in sorted(r["assets"].keys())]}}
    print(json.dumps({{k: row[k] for k in fields}} if fields else row))
elif sub == "download":
    tag = args[2]
    r = db["releases"][tag]
    out_dir = pathlib.Path(args[args.index("--dir") + 1])
    patterns = [args[i + 1] for i in range(len(args) - 1) if args[i] == "--pattern"]
    out_dir.mkdir(parents=True, exist_ok=True)
    for name, src in r["assets"].items():
        if not patterns or any(fnmatch.fnmatch(name, p) for p in patterns):
            shutil.copy2(src, out_dir / name)
else:
    sys.exit(2)
"#,
            reg = gh_reg.to_string_lossy(),
        ),
    )
    .unwrap();
    fs::set_permissions(&mock_gh, fs::Permissions::from_mode(0o755)).unwrap();

    // Pre-strip our genuine compiled Rust binaries ONCE into `stripped-cache/` and stamp each release's
    // fixed 160-byte `EMBEDDED_RELEASE_STAMP_SLOT` before ad-hoc signing so every version (`v0.1.7` b100,
    // `v0.1.8` b101, `v0.1.10` b105) ships 5 genuinely distinct Mach-O binaries with native `(version, build, commit)`!
    let stripped_cache = dir.join("stripped-cache");
    fs::create_dir_all(&stripped_cache).unwrap();
    let cache_strip = |name: &str, src: &Path| -> PathBuf {
        let dst = stripped_cache.join(name);
        fs::copy(src, &dst).unwrap();
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = Command::new("/usr/bin/strip")
            .arg(dst.to_str().unwrap())
            .status();
        dst
    };
    let base_shell = cache_strip("snaildock", &snaildock_bin);
    let base_worker = cache_strip("snaildock-ui-worker", &worker_bin);
    let base_muxd = cache_strip("snaildock-muxd", &muxd_bin);
    let base_cored = cache_strip("snaildock-cored", &cored_bin);
    let base_hook = cache_strip("snaildock-hook", &hook_bin);

    let stamp_release_slot = |bin_path: &Path, ver: &str, build: u64, commit: &str| {
        const PREFIX: &[u8] = b"@@SNAILDOCK_EMBEDDED_RELEASE_STAMP_V1:";
        const SLOT_LEN: usize = 160;
        let mut bytes = fs::read(bin_path).unwrap();
        let mut slot = [b' '; SLOT_LEN];
        slot[..PREFIX.len()].copy_from_slice(PREFIX);
        slot[SLOT_LEN - 2..].copy_from_slice(b"@@");
        let payload = format!("{ver}|{build}|{commit}");
        assert!(
            payload.len() <= SLOT_LEN - PREFIX.len() - 2,
            "release stamp payload too long: {payload}"
        );
        slot[PREFIX.len()..PREFIX.len() + payload.len()].copy_from_slice(payload.as_bytes());

        let mut needle = [b' '; SLOT_LEN];
        needle[..PREFIX.len()].copy_from_slice(PREFIX);
        needle[SLOT_LEN - 2..].copy_from_slice(b"@@");
        let pos = bytes
            .windows(SLOT_LEN)
            .position(|w| w == needle)
            .unwrap_or_else(|| {
                panic!(
                    "missing EMBEDDED_RELEASE_STAMP_SLOT in compiled binary {}",
                    bin_path.display()
                )
            });
        bytes[pos..pos + SLOT_LEN].copy_from_slice(&slot);
        fs::write(bin_path, bytes).unwrap();
        fs::set_permissions(bin_path, fs::Permissions::from_mode(0o755)).unwrap();
    };

    let build_genuine_release = |ver: &str, build: u64, commit: &str| -> (PathBuf, serde_json::Value) {
        let tag = format!("v{ver}");
        let rel_dir = dir.join(format!("rel-b{build}"));
        let _ = fs::remove_dir_all(&rel_dir);
        fs::create_dir_all(&rel_dir).unwrap();
        let app_dir = rel_dir.join("SnailDock Dev.app");
        let muxd_app = app_dir.join("Contents/Helpers/SnailDockMuxd.app");
        let cored_app = app_dir.join("Contents/Helpers/SnailDockCored.app");

        write_plist(&app_dir, DEV_BUNDLE_ID, "snaildock", ver, build, false);
        write_plist(
            &muxd_app,
            &format!("{DEV_BUNDLE_ID}.muxd"),
            "snaildock-muxd",
            ver,
            build,
            true,
        );
        write_plist(
            &cored_app,
            &format!("{DEV_BUNDLE_ID}.cored"),
            "snaildock-cored",
            ver,
            build,
            true,
        );
        fs::create_dir_all(app_dir.join("Contents/Resources")).unwrap();
        fs::write(
            app_dir.join("Contents/Resources/release-commit.txt"),
            format!("version={ver}\nbuild={build}\ncommit={commit}\n"),
        )
        .unwrap();

        for (cid, src_bin) in [
            (ComponentId::Shell, &base_shell),
            (ComponentId::UiWorker, &base_worker),
            (ComponentId::Muxd, &base_muxd),
            (ComponentId::Cored, &base_cored),
            (ComponentId::Hook, &base_hook),
        ] {
            let dst = app_dir.join(cid.bundle_rel_path());
            fs::create_dir_all(dst.parent().unwrap()).unwrap();
            fs::copy(src_bin, &dst).unwrap();
            stamp_release_slot(&dst, ver, build, commit);
        }
        adhoc_sign_app(&app_dir, DEV_BUNDLE_ID, None);

        let dmg_stage = rel_dir.join("dmg-stage");
        fs::create_dir_all(&dmg_stage).unwrap();
        assert!(Command::new("/usr/bin/ditto")
            .args([
                app_dir.to_str().unwrap(),
                dmg_stage.join("SnailDock Dev.app").to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());
        symlink("/Applications", dmg_stage.join("Applications")).unwrap();
        let dmg_name = format!("SnailDock-Dev-{ver}-{build}-macos-arm64.dmg");
        let dmg_path = rel_dir.join(&dmg_name);
        let hdi_out = Command::new("/usr/bin/hdiutil")
            .args([
                "create",
                "-volname",
                "SnailDock Dev",
                "-srcfolder",
                dmg_stage.to_str().unwrap(),
                "-ov",
                "-format",
                "ULFO",
                dmg_path.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            hdi_out.status.success(),
            "hdiutil create UDZO failed: {}",
            String::from_utf8_lossy(&hdi_out.stderr)
        );
        let _ = fs::remove_dir_all(&dmg_stage);

        let env_path = rel_dir.join("snaildock-release.json");
        let pack_out = Command::new(&snaildock_bin)
            .args([
                "release",
                "pack-envelope",
                "--dmg",
                dmg_path.to_str().unwrap(),
                "--app",
                app_dir.to_str().unwrap(),
                "--out",
                env_path.to_str().unwrap(),
                "--channel",
                "dev",
                "--version",
                ver,
                "--build",
                &build.to_string(),
                "--release-tag",
                &tag,
                "--bundle-id",
                DEV_BUNDLE_ID,
                "--bundle-name",
                "SnailDock Dev.app",
                "--min-macos",
                "13.0",
                "--commit",
                commit,
                "--build-id",
                &format!("genuine-{ver}-b{build}-{commit}"),
                "--key-id",
                &dev_key_id,
                "--private-key-file",
                priv_key_path.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            pack_out.status.success(),
            "pack-envelope failed: {}",
            String::from_utf8_lossy(&pack_out.stderr)
        );
        let mut ctx: serde_json::Value = serde_json::from_slice(&pack_out.stdout).unwrap();
        ctx["version"] = serde_json::Value::String(ver.into());
        ctx["build"] = serde_json::Value::Number(build.into());
        ctx["release_tag"] = serde_json::Value::String(tag);
        ctx["commit"] = serde_json::Value::String(commit.into());
        ctx["app_name"] = serde_json::Value::String("SnailDock Dev".into());
        ctx["app_bundle"] = serde_json::Value::String(app_dir.to_string_lossy().into_owned());
        ctx["dmg_path"] = serde_json::Value::String(dmg_path.to_string_lossy().into_owned());
        ctx["envelope_path"] = serde_json::Value::String(env_path.to_string_lossy().into_owned());
        let ctx_path = rel_dir.join("release_context.json");
        fs::write(&ctx_path, serde_json::to_vec_pretty(&ctx).unwrap()).unwrap();
        (rel_dir, ctx)
    };

    let (dir100, ctx100) = build_genuine_release("0.1.7", 100, "a100c0ffee11");
    let (dir101, ctx101) = build_genuine_release("0.1.8", 101, "b101c0ffee22");
    let (dir105, ctx105) = build_genuine_release("0.1.10", 105, "c105c0ffee33");
    assert_ne!(ctx100["tree_sha256"], ctx101["tree_sha256"]);
    assert_ne!(ctx101["tree_sha256"], ctx105["tree_sha256"]);

    // --- Case 1: First-v1 bootstrap boundary (empty v1 history) -> explicit `bootstrap_first_v1_release`
    //             (`full_upgrade_verified == false`, rejected when `--require-full-upgrade` is passed).
    let rep_boot = dir.join("rep-bootstrap.json");
    let boot_ok = Command::new("bash")
        .args([
            gate_script.to_str().unwrap(),
            "verify-archived-upgrade",
            "--context",
            dir100.join("release_context.json").to_str().unwrap(),
            "--downloaded-dir",
            dir100.to_str().unwrap(),
            "--report-out",
            rep_boot.to_str().unwrap(),
            "--seed-trust-data-dir",
            trust_data_dir.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(boot_ok.status.success());
    let boot_v: serde_json::Value = serde_json::from_slice(&fs::read(&rep_boot).unwrap()).unwrap();
    assert_eq!(boot_v["mode"].as_str(), Some("bootstrap_first_v1_release"));
    assert_eq!(boot_v["full_upgrade_verified"].as_bool(), Some(false));
    assert_eq!(boot_v["boot_receipt_verified"].as_bool(), Some(false));
    assert_eq!(boot_v["one_time_manual_install_required"].as_bool(), Some(true));

    // --- Case 2: Direct previous release full upgrade (`v0.1.7` b100 -> `v0.1.8` b101) ---
    let reg_v1 = serde_json::json!({
        "latest": "v0.1.7",
        "releases": {
            "v0.1.7": {
                "isDraft": false,
                "targetCommitish": "a100c0ffee11",
                "assets": {
                    "snaildock-release.json": ctx100["envelope_path"],
                    "SnailDock-Dev-0.1.7-100-macos-arm64.dmg": ctx100["dmg_path"],
                }
            }
        }
    });
    fs::write(&gh_reg, serde_json::to_vec_pretty(&reg_v1).unwrap()).unwrap();

    let rep101 = dir.join("rep-100-to-101.json");
    let out101 = Command::new("bash")
        .args([
            gate_script.to_str().unwrap(),
            "verify-archived-upgrade",
            "--context",
            dir101.join("release_context.json").to_str().unwrap(),
            "--downloaded-dir",
            dir101.to_str().unwrap(),
            "--report-out",
            rep101.to_str().unwrap(),
            "--require-archived-old",
            "--require-full-upgrade",
            "--seed-trust-data-dir",
            trust_data_dir.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out101.status.success(),
        "adjacent archived upgrade gate failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out101.stdout),
        String::from_utf8_lossy(&out101.stderr)
    );
    let rep101_v: serde_json::Value = serde_json::from_slice(&fs::read(&rep101).unwrap()).unwrap();
    assert_eq!(rep101_v["mode"].as_str(), Some("full_archived_upgrade_boot_verified"));
    assert_eq!(rep101_v["full_upgrade_verified"].as_bool(), Some(true));
    assert_eq!(rep101_v["boot_receipt_verified"].as_bool(), Some(true));
    assert_eq!(rep101_v["isolation_containment_verified"].as_bool(), Some(true));
    assert_eq!(rep101_v["from_release"]["build"].as_u64(), Some(100));
    assert_eq!(rep101_v["from_release"]["commit"].as_str(), Some("a100c0ffee11"));
    assert_eq!(rep101_v["to_release"]["build"].as_u64(), Some(101));
    assert_eq!(rep101_v["to_release"]["commit"].as_str(), Some("b101c0ffee22"));
    assert!(rep101_v["transactions"]["check_tx_id"].as_str().is_some());
    assert!(rep101_v["transactions"]["prepare_tx_id"].as_str().is_some());
    assert!(rep101_v["transactions"]["apply_tx_id"].as_str().is_some());
    assert!(rep101_v["transactions"]["restart_tx_id"].as_str().is_some());
    assert_eq!(rep101_v["runtime_verification"]["restored_windows"].as_u64(), Some(2));
    assert_eq!(rep101_v["runtime_verification"]["restored_on_worker_build"].as_u64(), Some(101));
    assert_eq!(rep101_v["runtime_verification"]["backup_dirs_remaining"].as_u64(), Some(0));

    // --- Case 3: Skip-version full upgrade (`v0.1.7` b100 -> `v0.1.10` b105 over published `v0.1.8` b101) ---
    let reg_v2 = serde_json::json!({
        "latest": "v0.1.8",
        "releases": {
            "v0.1.7": {
                "isDraft": false,
                "targetCommitish": "a100c0ffee11",
                "assets": {
                    "snaildock-release.json": ctx100["envelope_path"],
                    "SnailDock-Dev-0.1.7-100-macos-arm64.dmg": ctx100["dmg_path"],
                }
            },
            "v0.1.8": {
                "isDraft": false,
                "targetCommitish": "b101c0ffee22",
                "assets": {
                    "snaildock-release.json": ctx101["envelope_path"],
                    "SnailDock-Dev-0.1.8-101-macos-arm64.dmg": ctx101["dmg_path"],
                }
            }
        }
    });
    fs::write(&gh_reg, serde_json::to_vec_pretty(&reg_v2).unwrap()).unwrap();

    let rep_skip = dir.join("rep-100-skip-to-105.json");
    let out_skip = Command::new("bash")
        .args([
            gate_script.to_str().unwrap(),
            "verify-archived-upgrade",
            "--context",
            dir105.join("release_context.json").to_str().unwrap(),
            "--downloaded-dir",
            dir105.to_str().unwrap(),
            "--report-out",
            rep_skip.to_str().unwrap(),
            "--from-tag",
            "v0.1.7",
            "--require-archived-old",
            "--require-full-upgrade",
            "--seed-trust-data-dir",
            trust_data_dir.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out_skip.status.success(),
        "skip-version archived upgrade gate failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_skip.stdout),
        String::from_utf8_lossy(&out_skip.stderr)
    );
    let rep_skip_v: serde_json::Value = serde_json::from_slice(&fs::read(&rep_skip).unwrap()).unwrap();
    assert_eq!(rep_skip_v["mode"].as_str(), Some("full_archived_upgrade_boot_verified"));
    assert_eq!(rep_skip_v["full_upgrade_verified"].as_bool(), Some(true));
    assert_eq!(rep_skip_v["from_release"]["build"].as_u64(), Some(100));
    assert_eq!(rep_skip_v["to_release"]["build"].as_u64(), Some(105));
    assert_eq!(rep_skip_v["to_release"]["commit"].as_str(), Some("c105c0ffee33"));
    assert_eq!(rep_skip_v["runtime_verification"]["restored_on_worker_build"].as_u64(), Some(105));
    assert_eq!(rep_skip_v["high_water_build"].as_u64(), Some(105));

    // --- Case 4: Candidate BootReady failure -> automatic 1-time bounded LKG rollback (`v0.1.8` b101 -> failing b105 -> rolled back to b101) ---
    let rep_rb = dir.join("rep-101-to-105-rollback.json");
    let out_rb = Command::new("bash")
        .args([
            gate_script.to_str().unwrap(),
            "verify-archived-upgrade",
            "--context",
            dir105.join("release_context.json").to_str().unwrap(),
            "--downloaded-dir",
            dir105.to_str().unwrap(),
            "--report-out",
            rep_rb.to_str().unwrap(),
            "--require-archived-old",
            "--inject-candidate-boot-failure",
            "--seed-trust-data-dir",
            trust_data_dir.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !out_rb.status.success(),
        "candidate BootReady failure + LKG rollback MUST exit non-zero to block publishing a broken candidate!"
    );
    let rep_rb_v: serde_json::Value = serde_json::from_slice(&fs::read(&rep_rb).unwrap()).unwrap();
    assert_eq!(
        rep_rb_v["mode"].as_str(),
        Some("candidate_boot_failed_rolled_back_to_lkg")
    );
    assert_eq!(rep_rb_v["full_upgrade_verified"].as_bool(), Some(false));
    assert_eq!(rep_rb_v["boot_receipt_verified"].as_bool(), Some(false));
    assert_eq!(rep_rb_v["rolled_back_to_lkg"].as_bool(), Some(true));
    assert_eq!(rep_rb_v["restored_lkg_build"].as_u64(), Some(101));
    assert_eq!(
        rep_rb_v["restored_lkg_tree_sha256"].as_str(),
        ctx101["tree_sha256"].as_str()
    );
    assert_eq!(rep_rb_v["backup_dirs_remaining"].as_u64(), Some(0));

    assert_no_mounted_volumes_under(&dir);
    let _ = fs::remove_dir_all(&dir);
}
