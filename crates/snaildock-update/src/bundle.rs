use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use snaildock_domain::ComponentReleaseInfo;

use crate::contract::{
    compute_bundle_tree_seal, sha256_file_hex, BundleTreeSeal, ComponentId, ReleasePayload,
};
use crate::errors::{ErrorStage, UpdateError, UpdateErrorCode, UpdateResult};
use crate::trust::{AppleSignaturePolicy, TrustRoot};

const SUBPROCESS_TIMEOUT_SECS: u64 = 120;

/// Diagnostic verification report saved as `verified.json` (human-readable diagnostic cache ONLY,
/// NEVER treated as a source of trust — Doc 07 §6).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleVerificationReport {
    pub verified_at_epoch: i64,
    pub bundle_id: String,
    pub version: String,
    pub build: u64,
    pub team_id: Option<String>,
    pub signature_policy: AppleSignaturePolicy,
    pub notarization_status: String,
    pub tree_seal: BundleTreeSeal,
}

/// Pluggable OS bundle extraction & Apple signature verification adapter (Doc 07 §2.1, §5.3).
/// Production always uses `MacOsBundleAdapter`; unit tests can inject deterministic doubles.
pub trait BundleAdapter: Send + Sync {
    /// Mount verified DMG read-only, validate top-level contents (ONLY expected `.app` + optional
    /// standard `/Applications` symlink), copy `.app` into `dest_app_dir`, and detach cleanly.
    fn extract_app_from_dmg(
        &self,
        verified_dmg: &Path,
        expected_app_name: &str,
        dest_app_dir: &Path,
    ) -> UpdateResult<()>;

    /// Verify Apple code signature, Team ID, Hardened Runtime, notarization/assessment policy,
    /// Info.plist metadata, Mach-O architectures, all 5 component digests, and deterministic tree seal.
    fn verify_staged_bundle(
        &self,
        app_bundle: &Path,
        payload: &ReleasePayload,
        trust: &TrustRoot,
    ) -> UpdateResult<BundleVerificationReport>;

    /// Verify an existing installed `.app` bundle on disk for `BootstrapAnchor` import or target check.
    fn inspect_installed_bundle(
        &self,
        app_bundle: &Path,
        trust: &TrustRoot,
    ) -> UpdateResult<InstalledBundleCheck>;

    /// Copy a verified `.app` bundle preserving macOS signatures, symlinks, and metadata.
    fn copy_verified_bundle(&self, src_app: &Path, dst_app: &Path) -> UpdateResult<()>;

    /// Run isolated `--release-info` self-check AFTER signature verification (with isolated temp data dir).
    fn probe_component_release_info(
        &self,
        binary_path: &Path,
        isolated_data_dir: &Path,
    ) -> UpdateResult<ComponentReleaseInfo>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledBundleCheck {
    pub bundle_id: String,
    pub version: String,
    pub build: u64,
    pub team_id: Option<String>,
    pub tree_seal: BundleTreeSeal,
}

/// Production macOS bundle adapter invoking fixed absolute Apple system binaries (`/usr/bin/hdiutil`,
/// `/usr/bin/ditto`, `/usr/bin/codesign`, `/usr/sbin/spctl`, `/usr/bin/lipo`) with explicit argv
/// (never shell string interpolation) and bounded timeouts (Doc 07 §5.3).
#[derive(Debug, Default)]
pub struct MacOsBundleAdapter;

impl MacOsBundleAdapter {
    pub fn new() -> Self {
        Self
    }
}

struct MountedDmgGuard {
    dev_node: Option<String>,
    mount_point: PathBuf,
}

impl Drop for MountedDmgGuard {
    fn drop(&mut self) {
        if let Some(ref dev) = self.dev_node {
            // Only detach OUR OWN parsed `/dev/disk...` device node from `hdiutil attach -plist`
            // (never an unknown path). Retry cleanly on transient Spotlight/fseventsd EBUSY.
            let mut detached = false;
            for attempt in 0..3 {
                if let Ok(out) =
                    run_tool_bounded("/usr/bin/hdiutil", &["detach", "-quiet", dev], Duration::from_secs(15))
                {
                    if out.status.success() {
                        detached = true;
                        break;
                    }
                }
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(120));
                }
            }
            if !detached {
                let _ = run_tool_bounded(
                    "/usr/bin/hdiutil",
                    &["detach", "-force", "-quiet", dev],
                    Duration::from_secs(15),
                );
            }
        }
        let _ = fs::remove_dir(&self.mount_point);
    }
}

impl BundleAdapter for MacOsBundleAdapter {
    fn extract_app_from_dmg(
        &self,
        verified_dmg: &Path,
        expected_app_name: &str,
        dest_app_dir: &Path,
    ) -> UpdateResult<()> {
        if !cfg!(target_os = "macos") {
            return Err(UpdateError::new(
                ErrorStage::Extract,
                UpdateErrorCode::PlatformIncompatible,
                "DMG extraction is only supported on macOS",
            ));
        }

        let parent = dest_app_dir.parent().ok_or_else(|| {
            UpdateError::new(
                ErrorStage::Extract,
                UpdateErrorCode::BundleLayoutInvalid,
                "dest_app_dir missing parent directory",
            )
        })?;
        fs::create_dir_all(parent).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Extract,
                UpdateErrorCode::PermissionDenied,
                "create extract parent dir",
                e,
            )
        })?;

        let mount_point = parent.join(format!(".dmg-mount-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&mount_point).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Extract,
                UpdateErrorCode::PermissionDenied,
                "create private DMG mountpoint",
                e,
            )
        })?;

        let dmg_str = verified_dmg.to_string_lossy().into_owned();
        let mp_str = mount_point.to_string_lossy().into_owned();
        let out = run_tool_bounded(
            "/usr/bin/hdiutil",
            &[
                "attach",
                "-readonly",
                "-nobrowse",
                "-noautoopen",
                "-plist",
                "-mountpoint",
                &mp_str,
                &dmg_str,
            ],
            Duration::from_secs(SUBPROCESS_TIMEOUT_SECS),
        )
        .map_err(|e| {
            let _ = fs::remove_dir(&mount_point);
            UpdateError::with_source(
                ErrorStage::Extract,
                UpdateErrorCode::ArchiveInvalid,
                format!("hdiutil attach failed for {}", verified_dmg.display()),
                e,
            )
        })?;

        let stdout = String::from_utf8_lossy(&out.stdout);
        let dev_node = parse_hdiutil_plist_dev_node(&stdout, &mp_str);
        let _guard = MountedDmgGuard {
            dev_node: dev_node.clone(),
            mount_point: mount_point.clone(),
        };

        if !out.status.success() || dev_node.is_none() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(UpdateError::new(
                ErrorStage::Extract,
                UpdateErrorCode::ArchiveInvalid,
                format!(
                    "hdiutil attach did not yield a valid mounted volume (status={}): {}",
                    out.status,
                    stderr.trim()
                ),
            ));
        }

        // Strict top-level DMG layout validation (Doc 07 §5.3 / SEC-03):
        // Allow ONLY the single expected `.app` directory, optional standard `/Applications` symlink,
        // and benign macOS volume metadata (`.fseventsd`, `.DS_Store`, `.Trashes`, `.VolumeIcon.icns`, `.background`).
        let mut found_expected_app = false;
        let rd = fs::read_dir(&mount_point).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Extract,
                UpdateErrorCode::ArchiveInvalid,
                "read mounted DMG root",
                e,
            )
        })?;
        for entry in rd {
            let entry = entry.map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Extract,
                    UpdateErrorCode::ArchiveInvalid,
                    "iterate mounted DMG root",
                    e,
                )
            })?;
            let name_os = entry.file_name();
            let name = name_os.to_string_lossy();
            let meta = fs::symlink_metadata(entry.path()).map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Extract,
                    UpdateErrorCode::ArchiveInvalid,
                    format!("lstat mounted entry '{name}'"),
                    e,
                )
            })?;
            if name == expected_app_name {
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    return Err(UpdateError::new(
                        ErrorStage::Extract,
                        UpdateErrorCode::BundleLayoutInvalid,
                        format!("DMG entry '{expected_app_name}' is not a regular .app directory"),
                    ));
                }
                found_expected_app = true;
            } else if name == "Applications" {
                if !meta.file_type().is_symlink() {
                    return Err(UpdateError::new(
                        ErrorStage::Extract,
                        UpdateErrorCode::ArchiveInvalid,
                        "DMG 'Applications' entry must be a symlink to /Applications",
                    ));
                }
                let target = fs::read_link(entry.path()).map_err(|e| {
                    UpdateError::with_source(
                        ErrorStage::Extract,
                        UpdateErrorCode::ArchiveInvalid,
                        "read Applications symlink",
                        e,
                    )
                })?;
                if target != Path::new("/Applications") {
                    return Err(UpdateError::new(
                        ErrorStage::Extract,
                        UpdateErrorCode::PathEscape,
                        format!(
                            "DMG Applications symlink points to '{}' instead of '/Applications'",
                            target.display()
                        ),
                    ));
                }
            } else if matches!(
                name.as_ref(),
                ".fseventsd" | ".DS_Store" | ".Trashes" | ".VolumeIcon.icns" | ".background"
            ) {
                continue;
            } else {
                return Err(UpdateError::new(
                    ErrorStage::Extract,
                    UpdateErrorCode::ArchiveInvalid,
                    format!("unexpected top-level entry '{name}' inside DMG"),
                ));
            }
        }

        if !found_expected_app {
            return Err(UpdateError::new(
                ErrorStage::Extract,
                UpdateErrorCode::BundleLayoutInvalid,
                format!("DMG missing expected '{expected_app_name}' bundle"),
            ));
        }

        let src_app = mount_point.join(expected_app_name);
        // Validate the bundle tree inside the read-only mount BEFORE copying out so malicious
        // symlinks/devices/overflows never reach the private staging directory.
        let _pre_seal = compute_bundle_tree_seal(&src_app)?;

        self.copy_verified_bundle(&src_app, dest_app_dir)
    }

    fn verify_staged_bundle(
        &self,
        app_bundle: &Path,
        payload: &ReleasePayload,
        trust: &TrustRoot,
    ) -> UpdateResult<BundleVerificationReport> {
        verify_bundle_structure_and_components(app_bundle, payload)?;
        let tree_seal = compute_bundle_tree_seal(app_bundle)?;
        if tree_seal.tree_sha256 != payload.bundle.tree_sha256 {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::BundleTreeMismatch,
                format!(
                    "bundle tree_sha256 mismatch: expected {}, got {}",
                    payload.bundle.tree_sha256, tree_seal.tree_sha256
                ),
            ));
        }
        if tree_seal.entry_count != payload.bundle.entry_count
            || tree_seal.total_file_bytes != payload.bundle.total_file_bytes
        {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::BundleTreeMismatch,
                format!(
                    "bundle tree stats mismatch: expected ({} entries, {} bytes), got ({}, {})",
                    payload.bundle.entry_count,
                    payload.bundle.total_file_bytes,
                    tree_seal.entry_count,
                    tree_seal.total_file_bytes
                ),
            ));
        }

        let effective_policy = effective_apple_signature_policy(trust, payload);
        let (team_id, notarization_status) =
            verify_macos_codesign_and_arch(app_bundle, payload, trust)?;

        Ok(BundleVerificationReport {
            verified_at_epoch: chrono::Utc::now().timestamp(),
            bundle_id: payload.bundle_id.clone(),
            version: payload.version.clone(),
            build: payload.build,
            team_id,
            signature_policy: effective_policy,
            notarization_status,
            tree_seal,
        })
    }

    fn inspect_installed_bundle(
        &self,
        app_bundle: &Path,
        trust: &TrustRoot,
    ) -> UpdateResult<InstalledBundleCheck> {
        let plist = read_bundle_plist_meta(app_bundle)?;
        if plist.bundle_id != trust.bundle_id {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::BundleLayoutInvalid,
                format!(
                    "installed bundle_id '{}' != expected '{}'",
                    plist.bundle_id, trust.bundle_id
                ),
            ));
        }
        for comp_id in ComponentId::REQUIRED_TWO_PROCESS {
            let p = app_bundle.join(comp_id.bundle_rel_path());
            let meta = fs::symlink_metadata(&p).map_err(|_| {
                UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::ComponentMissing,
                    format!("installed bundle missing {}", comp_id.bundle_rel_path()),
                )
            })?;
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err(UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::ComponentMissing,
                    format!(
                        "installed component {} is not a regular file",
                        comp_id.bundle_rel_path()
                    ),
                ));
            }
        }
        let tree_seal = compute_bundle_tree_seal(app_bundle)?;
        let team_id = verify_installed_bundle_apple_signature(app_bundle, trust)?;
        Ok(InstalledBundleCheck {
            bundle_id: plist.bundle_id,
            version: plist.short_version,
            build: plist.build_number,
            team_id,
            tree_seal,
        })
    }

    fn copy_verified_bundle(&self, src_app: &Path, dst_app: &Path) -> UpdateResult<()> {
        if dst_app.exists() {
            let _ = fs::remove_dir_all(dst_app);
        }
        #[cfg(target_os = "macos")]
        {
            let src_s = src_app.to_string_lossy().into_owned();
            let dst_s = dst_app.to_string_lossy().into_owned();
            let out = run_tool_bounded(
                "/usr/bin/ditto",
                &["--noqtn", &src_s, &dst_s],
                Duration::from_secs(SUBPROCESS_TIMEOUT_SECS),
            )
            .map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Stage,
                    UpdateErrorCode::DiskInstallFailed,
                    format!("ditto {} -> {}", src_app.display(), dst_app.display()),
                    e,
                )
            })?;
            if !out.status.success() {
                return Err(UpdateError::new(
                    ErrorStage::Stage,
                    UpdateErrorCode::DiskInstallFailed,
                    format!(
                        "ditto failed ({}): {}",
                        out.status,
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                ));
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            copy_dir_recursive_no_follow(src_app, dst_app)
        }
    }

    fn probe_component_release_info(
        &self,
        binary_path: &Path,
        isolated_data_dir: &Path,
    ) -> UpdateResult<ComponentReleaseInfo> {
        let mut cmd = Command::new(binary_path);
        cmd.arg("--release-info")
            .env("SNAILDOCK_DATA_DIR", isolated_data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = run_command_bounded(cmd, Duration::from_secs(10)).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Verify,
                UpdateErrorCode::ComponentMismatch,
                format!("run --release-info on {}", binary_path.display()),
                e,
            )
        })?;
        if !out.status.success() {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::ComponentMismatch,
                format!(
                    "--release-info failed on {} ({}): {}",
                    binary_path.display(),
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ));
        }
        serde_json::from_slice(&out.stdout).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Verify,
                UpdateErrorCode::ComponentMismatch,
                format!("parse --release-info JSON from {}", binary_path.display()),
                e,
            )
        })
    }
}

#[derive(Debug, Clone)]
pub struct PlistMeta {
    pub bundle_id: String,
    pub executable: String,
    pub short_version: String,
    pub build_number: u64,
    pub min_system_version: Option<String>,
    pub ls_background_only: bool,
}

pub fn read_bundle_plist_meta(bundle_dir: &Path) -> UpdateResult<PlistMeta> {
    let plist_path = bundle_dir.join("Contents/Info.plist");
    let raw = fs::read_to_string(&plist_path).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Verify,
            UpdateErrorCode::BundleLayoutInvalid,
            format!("read Info.plist at {}", plist_path.display()),
            e,
        )
    })?;
    let get_str = |key: &str| -> Option<String> {
        raw.split_once(&format!("<key>{key}</key>"))?
            .1
            .split_once("<string>")?
            .1
            .split_once("</string>")
            .map(|(v, _)| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let has_bool_true = |key: &str| -> bool {
        raw.split_once(&format!("<key>{key}</key>"))
            .and_then(|(_, rest)| rest.trim_start().strip_prefix("<true/>"))
            .is_some()
    };

    let bundle_id = get_str("CFBundleIdentifier").ok_or_else(|| {
        UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::BundleLayoutInvalid,
            format!("Info.plist missing CFBundleIdentifier in {}", bundle_dir.display()),
        )
    })?;
    let executable = get_str("CFBundleExecutable").ok_or_else(|| {
        UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::BundleLayoutInvalid,
            format!("Info.plist missing CFBundleExecutable in {}", bundle_dir.display()),
        )
    })?;
    let short_version = get_str("CFBundleShortVersionString").ok_or_else(|| {
        UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::BundleLayoutInvalid,
            format!(
                "Info.plist missing CFBundleShortVersionString in {}",
                bundle_dir.display()
            ),
        )
    })?;
    let build_str = get_str("CFBundleVersion").ok_or_else(|| {
        UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::BundleLayoutInvalid,
            format!("Info.plist missing CFBundleVersion in {}", bundle_dir.display()),
        )
    })?;
    let build_number = build_str.parse::<u64>().map_err(|_| {
        UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::BundleLayoutInvalid,
            format!("Info.plist CFBundleVersion '{build_str}' is not a positive integer"),
        )
    })?;
    if build_number == 0 {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::BundleLayoutInvalid,
            "Info.plist CFBundleVersion must be > 0",
        ));
    }

    Ok(PlistMeta {
        bundle_id,
        executable,
        short_version,
        build_number,
        min_system_version: get_str("LSMinimumSystemVersion"),
        ls_background_only: has_bool_true("LSBackgroundOnly"),
    })
}

/// Pure structural + Info.plist + 5-component SHA-256 & size validation against signed `ReleasePayload`.
pub fn verify_bundle_structure_and_components(
    app_bundle: &Path,
    payload: &ReleasePayload,
) -> UpdateResult<()> {
    let main_plist = read_bundle_plist_meta(app_bundle)?;
    if main_plist.bundle_id != payload.bundle_id {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::BundleLayoutInvalid,
            format!(
                "main Info.plist CFBundleIdentifier '{}' != signed '{}'",
                main_plist.bundle_id, payload.bundle_id
            ),
        ));
    }
    if main_plist.executable != "snaildock" {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::BundleLayoutInvalid,
            format!("unexpected CFBundleExecutable '{}'", main_plist.executable),
        ));
    }
    if main_plist.short_version != payload.version || main_plist.build_number != payload.build {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::BundleLayoutInvalid,
            format!(
                "main Info.plist version/build ({}/{}) != signed ({}/{})",
                main_plist.short_version, main_plist.build_number, payload.version, payload.build
            ),
        ));
    }

    // Verify nested LSBackgroundOnly helper plist (`SnailDockMuxd.app`, plus `SnailDockCored.app`
    // only when verifying a legacy 5-component payload).
    let mut helper_checks = vec![("Contents/Helpers/SnailDockMuxd.app", "snaildock-muxd", "muxd")];
    if payload.component(ComponentId::Cored).is_some() {
        helper_checks.push(("Contents/Helpers/SnailDockCored.app", "snaildock-cored", "cored"));
    }
    for (helper_rel, expected_exec, suffix) in helper_checks {
        let helper_dir = app_bundle.join(helper_rel);
        let hp = read_bundle_plist_meta(&helper_dir)?;
        let expected_id = format!("{}.{suffix}", payload.bundle_id);
        if hp.bundle_id != expected_id
            || hp.executable != expected_exec
            || !hp.ls_background_only
            || hp.short_version != payload.version
            || hp.build_number != payload.build
        {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::BundleLayoutInvalid,
                format!(
                    "helper bundle '{helper_rel}' Info.plist mismatch (id='{}', exec='{}', bg={}, ver={}/{})",
                    hp.bundle_id, hp.executable, hp.ls_background_only, hp.short_version, hp.build_number
                ),
            ));
        }
    }

    // Reject obsolete pre-v0.1.5 flat daemon copies/symlinks under Contents/MacOS/.
    for forbidden in ["Contents/MacOS/snaildock-muxd", "Contents/MacOS/snaildock-cored"] {
        if fs::symlink_metadata(app_bundle.join(forbidden)).is_ok() {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::BundleLayoutInvalid,
                format!("disallowed legacy flat daemon entry '{forbidden}' in bundle"),
            ));
        }
    }

    // 1. Verify all 5 required components exist as regular files (not symlinks) FIRST so a missing
    //    helper always deterministically reports `ComponentMissing` (even if container signing
    //    also altered `Contents/MacOS/snaildock`'s embedded CodeDirectory bytes).
    for comp in &payload.bundle.components {
        let path = app_bundle.join(&comp.path);
        let meta = fs::symlink_metadata(&path).map_err(|_| {
            UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::ComponentMissing,
                format!("missing required component '{}'", comp.path),
            )
        })?;
        if !meta.is_file() || meta.file_type().is_symlink() {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::ComponentMissing,
                format!("component '{}' must be a regular executable file", comp.path),
            ));
        }
    }

    // 2. Verify exact byte size & SHA-256 of all 5 components against signed `ReleasePayload`.
    for comp in &payload.bundle.components {
        let path = app_bundle.join(&comp.path);
        let meta = fs::symlink_metadata(&path).map_err(|_| {
            UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::ComponentMissing,
                format!("missing required component '{}'", comp.path),
            )
        })?;
        if meta.len() != comp.size {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::ComponentMismatch,
                format!(
                    "component '{}' size {} != signed {}",
                    comp.id.as_str(),
                    meta.len(),
                    comp.size
                ),
            ));
        }
        let actual_sha = sha256_file_hex(&path)?;
        if actual_sha != comp.sha256 {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::ComponentMismatch,
                format!(
                    "component '{}' SHA-256 {} != signed {}",
                    comp.id.as_str(),
                    actual_sha,
                    comp.sha256
                ),
            ));
        }
    }

    Ok(())
}

fn effective_apple_signature_policy(
    trust: &TrustRoot,
    payload: &ReleasePayload,
) -> AppleSignaturePolicy {
    if trust.apple_signature_policy == AppleSignaturePolicy::DeveloperIdNotarized
        && crate::trust::is_local_upgrade_key_id(&payload.key_id)
    {
        AppleSignaturePolicy::DeveloperIdLocal
    } else {
        trust.apple_signature_policy
    }
}

#[cfg(target_os = "macos")]
fn verify_macos_codesign_and_arch(
    app_bundle: &Path,
    payload: &ReleasePayload,
    trust: &TrustRoot,
) -> UpdateResult<(Option<String>, String)> {
    // 1. Verify CPU architecture of every required Mach-O binary via `/usr/bin/lipo -archs`.
    for comp in &payload.bundle.components {
        let bin = app_bundle.join(&comp.path);
        let bin_s = bin.to_string_lossy().into_owned();
        let out = run_tool_bounded("/usr/bin/lipo", &["-archs", &bin_s], Duration::from_secs(15))
            .map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Verify,
                    UpdateErrorCode::PlatformIncompatible,
                    format!("lipo -archs failed on {}", comp.path),
                    e,
                )
            })?;
        if !out.status.success() {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::PlatformIncompatible,
                format!("component '{}' is not a valid Mach-O binary", comp.path),
            ));
        }
        let archs = String::from_utf8_lossy(&out.stdout);
        if !archs.split_whitespace().any(|a| a == payload.arch) {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::PlatformIncompatible,
                format!(
                    "component '{}' archs [{}] do not include required '{}'",
                    comp.id.as_str(),
                    archs.trim(),
                    payload.arch
                ),
            ));
        }
    }

    // 2. Verify deep strict code signature on the whole `.app` container.
    let app_s = app_bundle.to_string_lossy().into_owned();
    let cs = run_tool_bounded(
        "/usr/bin/codesign",
        &["--verify", "--deep", "--strict", "--verbose=2", &app_s],
        Duration::from_secs(30),
    )
    .map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidCodeSignature,
            "codesign --verify execution failed",
            e,
        )
    })?;
    if !cs.status.success() {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidCodeSignature,
            format!(
                "codesign --verify --deep --strict failed: {}",
                String::from_utf8_lossy(&cs.stderr).trim()
            ),
        ));
    }

    let effective_policy = effective_apple_signature_policy(trust, payload);
    match effective_policy {
        AppleSignaturePolicy::DeveloperIdNotarized | AppleSignaturePolicy::DeveloperIdLocal => {
            let expected_team = trust
                .apple_team_id
                .as_deref()
                .filter(|t| !t.is_empty())
                .unwrap_or(payload.apple_team_id.as_str());
            if expected_team.is_empty() {
                return Err(UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::WrongTeam,
                    "Developer ID signature policy requires a non-empty Apple Team ID",
                ));
            }
            let require_timestamp =
                effective_policy == AppleSignaturePolicy::DeveloperIdNotarized;
            // Enforce Apple Developer ID Application anchor + pinned Team ID + exact Code ID on
            // the main bundle AND every declared component via designated requirement (`-R`).
            let main_req = format!(
                "anchor apple generic and identifier \"{}\" and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[subject.OU] = \"{}\"",
                payload.bundle_id, expected_team
            );
            verify_codesign_requirement(
                app_bundle,
                &payload.bundle_id,
                expected_team,
                &main_req,
                true,
                require_timestamp,
            )?;
            for comp in &payload.bundle.components {
                let comp_path = match comp.id {
                    ComponentId::Muxd => app_bundle.join("Contents/Helpers/SnailDockMuxd.app"),
                    ComponentId::Cored => app_bundle.join("Contents/Helpers/SnailDockCored.app"),
                    _ => app_bundle.join(&comp.path),
                };
                let comp_req = format!(
                    "anchor apple generic and identifier \"{}\" and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[subject.OU] = \"{}\"",
                    comp.code_id, expected_team
                );
                verify_codesign_requirement(
                    &comp_path,
                    &comp.code_id,
                    expected_team,
                    &comp_req,
                    true,
                    require_timestamp,
                )?;
            }

            let notarization_status =
                if effective_policy == AppleSignaturePolicy::DeveloperIdNotarized {
                    verify_macos_notarization_assessment(app_bundle)?
                } else {
                    "dev_local_notarization_not_required".to_string()
                };
            Ok((Some(expected_team.to_string()), notarization_status))
        }
        AppleSignaturePolicy::IsolatedDevAdHoc => {
            // Dev-only ad-hoc profile: verify BOTH main bundle AND every declared component's
            // codesign identifier matches its declared `code_id` (R12 SEC-02)!
            let (id, team) = read_codesign_id_and_team(app_bundle)?;
            if id.as_deref() != Some(payload.bundle_id.as_str()) {
                return Err(UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::InvalidCodeSignature,
                    format!(
                        "dev ad-hoc bundle code_id {id:?} != expected '{}'",
                        payload.bundle_id
                    ),
                ));
            }
            for comp in &payload.bundle.components {
                let comp_target = match comp.id {
                    ComponentId::Muxd => app_bundle.join("Contents/Helpers/SnailDockMuxd.app"),
                    ComponentId::Cored => app_bundle.join("Contents/Helpers/SnailDockCored.app"),
                    _ => app_bundle.join(&comp.path),
                };
                let (comp_id, _) = read_codesign_id_and_team(&comp_target)?;
                if comp_id.as_deref() != Some(comp.code_id.as_str()) {
                    return Err(UpdateError::new(
                        ErrorStage::Verify,
                        UpdateErrorCode::InvalidCodeSignature,
                        format!(
                            "dev ad-hoc component '{}' code_id {comp_id:?} != expected '{}'",
                            comp.id.as_str(),
                            comp.code_id
                        ),
                    ));
                }
            }
            Ok((team, "isolated_dev_adhoc".to_string()))
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn verify_macos_codesign_and_arch(
    _app_bundle: &Path,
    payload: &ReleasePayload,
    trust: &TrustRoot,
) -> UpdateResult<(Option<String>, String)> {
    Ok((
        trust
            .apple_team_id
            .clone()
            .or_else(|| Some(payload.apple_team_id.clone())),
        "non_macos_host".into(),
    ))
}

#[cfg(target_os = "macos")]
fn verify_installed_bundle_apple_signature(
    app_bundle: &Path,
    trust: &TrustRoot,
) -> UpdateResult<Option<String>> {
    let app_s = app_bundle.to_string_lossy().into_owned();
    let cs = run_tool_bounded(
        "/usr/bin/codesign",
        &["--verify", "--deep", "--strict", &app_s],
        Duration::from_secs(30),
    )
    .map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidCodeSignature,
            "codesign verify installed bundle",
            e,
        )
    })?;
    if !cs.status.success() {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidCodeSignature,
            format!(
                "installed bundle failed codesign --verify: {}",
                String::from_utf8_lossy(&cs.stderr).trim()
            ),
        ));
    }
    let (code_id, team_id) = read_codesign_id_and_team(app_bundle)?;
    if code_id.as_deref() != Some(trust.bundle_id.as_str()) {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidCodeSignature,
            format!(
                "installed bundle code_id {code_id:?} != expected '{}'",
                trust.bundle_id
            ),
        ));
    }
    if matches!(
        trust.apple_signature_policy,
        AppleSignaturePolicy::DeveloperIdNotarized | AppleSignaturePolicy::DeveloperIdLocal
    ) {
        let Some(ref tid) = team_id else {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::WrongTeam,
                "installed bundle lacks Developer ID TeamIdentifier (ad-hoc rejected)",
            ));
        };
        if let Some(ref pinned) = trust.apple_team_id {
            if tid != pinned {
                return Err(UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::WrongTeam,
                    format!("installed bundle TeamIdentifier '{tid}' != pinned '{pinned}'"),
                ));
            }
        }
    }
    Ok(team_id)
}

#[cfg(not(target_os = "macos"))]
fn verify_installed_bundle_apple_signature(
    _app_bundle: &Path,
    trust: &TrustRoot,
) -> UpdateResult<Option<String>> {
    Ok(trust.apple_team_id.clone())
}

#[cfg(target_os = "macos")]
fn format_inline_codesign_requirement(requirement: &str) -> String {
    if requirement.starts_with('=') {
        requirement.to_string()
    } else {
        format!("={requirement}")
    }
}

#[cfg(target_os = "macos")]
fn verify_codesign_requirement(
    target: &Path,
    expected_code_id: &str,
    expected_team: &str,
    requirement: &str,
    require_hardened_runtime: bool,
    require_secure_timestamp: bool,
) -> UpdateResult<()> {
    let target_s = target.to_string_lossy().into_owned();
    let dv = run_tool_bounded("/usr/bin/codesign", &["-dvv", &target_s], Duration::from_secs(15))
        .map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Verify,
                UpdateErrorCode::InvalidCodeSignature,
                format!("codesign -dvv failed for {}", target.display()),
                e,
            )
        })?;
    if !dv.status.success() {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidCodeSignature,
            format!(
                "codesign -dvv failed for {}: {}",
                target.display(),
                String::from_utf8_lossy(&dv.stderr).trim()
            ),
        ));
    }
    let dv_stderr = String::from_utf8_lossy(&dv.stderr);
    validate_codesign_dvv_metadata(
        target,
        &dv_stderr,
        expected_code_id,
        expected_team,
        require_hardened_runtime,
        require_secure_timestamp,
    )?;

    let inline_req = format_inline_codesign_requirement(requirement);
    let out = run_tool_bounded(
        "/usr/bin/codesign",
        &["--verify", "--strict", "-R", &inline_req, &target_s],
        Duration::from_secs(20),
    )
    .map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidCodeSignature,
            format!("codesign requirement check failed for {}", target.display()),
            e,
        )
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidCodeSignature,
            format!(
                "codesign Developer ID requirement failed for {}: {}",
                target.display(),
                stderr.trim()
            ),
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn verify_macos_notarization_assessment(app_bundle: &Path) -> UpdateResult<String> {
    let app_s = app_bundle.to_string_lossy().into_owned();
    // 1. Check stapled notarization ticket first (offline-capable verification per Doc 07 §5.3).
    let staple = run_tool_bounded(
        "/usr/bin/xcrun",
        &["stapler", "validate", &app_s],
        Duration::from_secs(20),
    );
    let stapled_ok = staple.as_ref().is_ok_and(|o| o.status.success());

    // 2. System Gatekeeper / SecAssessment evaluation via `/usr/sbin/spctl`.
    let spctl = run_tool_bounded(
        "/usr/sbin/spctl",
        &["--assess", "--type", "execute", "-vv", &app_s],
        Duration::from_secs(20),
    )
    .map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Verify,
            UpdateErrorCode::NotarizationUnavailable,
            "failed to invoke spctl assessment",
            e,
        )
    })?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&spctl.stdout),
        String::from_utf8_lossy(&spctl.stderr)
    );
    if spctl.status.success() {
        return Ok(if stapled_ok {
            "accepted_notarized_stapled".into()
        } else {
            "accepted_notarized".into()
        });
    }
    if combined.to_ascii_lowercase().contains("network")
        || combined.to_ascii_lowercase().contains("offline")
        || combined.to_ascii_lowercase().contains("timed out")
    {
        if stapled_ok {
            return Ok("accepted_stapled_offline".into());
        }
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::NotarizationUnavailable,
            format!(
                "Apple notarization service unreachable and no valid stapled ticket: {}",
                combined.trim()
            ),
        ));
    }
    Err(UpdateError::new(
        ErrorStage::Verify,
        UpdateErrorCode::NotarizationRejected,
        format!("macOS Gatekeeper/notarization rejected bundle: {}", combined.trim()),
    ))
}

#[cfg(target_os = "macos")]
pub fn read_codesign_id_and_team(target: &Path) -> UpdateResult<(Option<String>, Option<String>)> {
    let target_s = target.to_string_lossy().into_owned();
    let out = run_tool_bounded("/usr/bin/codesign", &["-dvv", &target_s], Duration::from_secs(15))
        .map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Verify,
                UpdateErrorCode::InvalidCodeSignature,
                format!("codesign -dvv {}", target.display()),
                e,
            )
        })?;
    if !out.status.success() {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidCodeSignature,
            format!(
                "codesign -dvv failed for {}: {}",
                target.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Ok(snaildock_sys::parse_codesign_identity(&stderr))
}

/// Parse the attached `/dev/disk...` device node corresponding to `mount_point` from `hdiutil attach -plist` output.
pub fn parse_hdiutil_plist_dev_node(plist_xml: &str, mount_point: &str) -> Option<String> {
    // Each `<dict>...</dict>` under `system-entities` has `<key>dev-entry</key><string>/dev/diskXsY</string>`
    // and optionally `<key>mount-point</key><string>...</string>`.
    let mut fallback_dev = None;
    for chunk in plist_xml.split("<dict>").skip(1) {
        let body = chunk.split("</dict>").next().unwrap_or(chunk);
        let dev = extract_plist_string(body, "dev-entry");
        let mp = extract_plist_string(body, "mount-point");
        if let Some(ref d) = dev {
            if mp.as_deref() == Some(mount_point) {
                return Some(d.clone());
            }
            if fallback_dev.is_none() && d.starts_with("/dev/disk") {
                fallback_dev = Some(d.clone());
            }
        }
    }
    fallback_dev
}

fn extract_plist_string(xml: &str, key: &str) -> Option<String> {
    xml.split_once(&format!("<key>{key}</key>"))?
        .1
        .split_once("<string>")?
        .1
        .split_once("</string>")
        .map(|(v, _)| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn run_tool_bounded(bin: &str, args: &[&str], timeout: Duration) -> anyhow::Result<Output> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    run_command_bounded(cmd, timeout)
}

fn run_command_bounded(mut cmd: Command, timeout: Duration) -> anyhow::Result<Output> {
    let mut child = cmd.spawn()?;
    let dl = Instant::now() + timeout;
    loop {
        if child.try_wait()?.is_some() {
            return Ok(child.wait_with_output()?);
        }
        if Instant::now() >= dl {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("subprocess timed out after {:?}", timeout);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(not(target_os = "macos"))]
fn copy_dir_recursive_no_follow(src: &Path, dst: &Path) -> UpdateResult<()> {
    use std::os::unix::fs::symlink;
    fs::create_dir_all(dst).map_err(|e| {
        UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "mkdir", e)
    })?;
    for entry in fs::read_dir(src).map_err(|e| {
        UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "readdir", e)
    })? {
        let entry = entry.map_err(|e| {
            UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "entry", e)
        })?;
        let p = entry.path();
        let out = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&p).map_err(|e| {
            UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "lstat", e)
        })?;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&p).map_err(|e| {
                UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "readlink", e)
            })?;
            symlink(target, &out).map_err(|e| {
                UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "symlink", e)
            })?;
        } else if meta.is_dir() {
            copy_dir_recursive_no_follow(&p, &out)?;
        } else {
            fs::copy(&p, &out).map_err(|e| {
                UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "copy", e)
            })?;
            let _ = fs::set_permissions(&out, meta.permissions());
        }
    }
    Ok(())
}

pub fn validate_codesign_dvv_metadata(
    target: &Path,
    dv_stderr: &str,
    expected_code_id: &str,
    expected_team: &str,
    require_hardened_runtime: bool,
    require_secure_timestamp: bool,
) -> UpdateResult<()> {
    let (actual_id, actual_team) = snaildock_sys::parse_codesign_identity(dv_stderr);
    if actual_id.as_deref() != Some(expected_code_id) {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidCodeSignature,
            format!(
                "code signature identifier {:?} != expected '{}' for {}",
                actual_id,
                expected_code_id,
                target.display()
            ),
        ));
    }
    let Some(ref team) = actual_team else {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidCodeSignature,
            format!(
                "ad-hoc signature rejected by Developer ID policy for {}",
                target.display()
            ),
        ));
    };
    if team != expected_team {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::WrongTeam,
            format!(
                "code signature TeamIdentifier '{team}' != expected '{expected_team}' for {}",
                target.display()
            ),
        ));
    }
    if require_hardened_runtime
        && !dv_stderr.contains("flags=0x10000(runtime)")
        && !dv_stderr.contains("(runtime)")
    {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidCodeSignature,
            format!("binary {} is missing Hardened Runtime flag", target.display()),
        ));
    }
    if require_secure_timestamp && !dv_stderr.lines().any(|l| l.starts_with("Timestamp=")) {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidCodeSignature,
            format!(
                "binary {} is missing Apple secure timestamp",
                target.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r12_codesign_dvv_metadata_classifies_wrong_team_adhoc_runtime_and_timestamp() {
        let p = Path::new("/tmp/SnailDock.app");
        let good = "Executable=/tmp/SnailDock.app/Contents/MacOS/snaildock\n\
                    Identifier=com.isnailbook.snaildock\n\
                    CodeDirectory v=20500 size=900 flags=0x10000(runtime) hashes=20+7 location=embedded\n\
                    Authority=Developer ID Application: Example Corp (TEAM123456)\n\
                    Timestamp=26 Dec 2026 at 12:00:00\n\
                    TeamIdentifier=TEAM123456\n";
        assert!(validate_codesign_dvv_metadata(
            p,
            good,
            "com.isnailbook.snaildock",
            "TEAM123456",
            true,
            true
        )
        .is_ok());

        // Valid envelope expecting TEAM123456, but binary signed by WRONGTEAM9 -> WrongTeam!
        let wrong_team = good.replace("TEAM123456", "WRONGTEAM9");
        assert_eq!(
            validate_codesign_dvv_metadata(
                p,
                &wrong_team,
                "com.isnailbook.snaildock",
                "TEAM123456",
                true,
                true
            )
            .unwrap_err()
            .code,
            UpdateErrorCode::WrongTeam
        );

        // Ad-hoc (`TeamIdentifier=not set`) -> InvalidCodeSignature!
        let adhoc = "Identifier=com.isnailbook.snaildock\n\
                     CodeDirectory v=20400 size=500 flags=0x2(adhoc)\n\
                     Signature=adhoc\n\
                     TeamIdentifier=not set\n";
        assert_eq!(
            validate_codesign_dvv_metadata(
                p,
                adhoc,
                "com.isnailbook.snaildock",
                "TEAM123456",
                true,
                true
            )
            .unwrap_err()
            .code,
            UpdateErrorCode::InvalidCodeSignature
        );

        // Missing Hardened Runtime -> InvalidCodeSignature!
        let no_rt = good.replace("flags=0x10000(runtime)", "flags=0x0(none)");
        assert_eq!(
            validate_codesign_dvv_metadata(
                p,
                &no_rt,
                "com.isnailbook.snaildock",
                "TEAM123456",
                true,
                true
            )
            .unwrap_err()
            .code,
            UpdateErrorCode::InvalidCodeSignature
        );

        // Missing secure Timestamp -> InvalidCodeSignature!
        let no_ts = good.replace("Timestamp=26 Dec 2026 at 12:00:00\n", "");
        assert_eq!(
            validate_codesign_dvv_metadata(
                p,
                &no_ts,
                "com.isnailbook.snaildock",
                "TEAM123456",
                true,
                true
            )
            .unwrap_err()
            .code,
            UpdateErrorCode::InvalidCodeSignature
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn verify_codesign_requirement_prefixes_inline_requirement_with_equals() {
        let dir = std::env::temp_dir().join(format!(
            "snaildock-codesign-req-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("tiny-req-check");
        fs::copy("/bin/echo", &bin).unwrap();
        let sign = std::process::Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--sign",
                "-",
                "--identifier",
                "com.isnailbook.snaildock.dev.reqtest",
            ])
            .arg(&bin)
            .output()
            .unwrap();
        assert!(
            sign.status.success(),
            "ad-hoc codesign failed: {}",
            String::from_utf8_lossy(&sign.stderr)
        );

        // Inline requirement without leading `=` must be auto-prefixed with `=` so `codesign -R`
        // evaluates it as requirement text instead of treating it as a file path on disk.
        let inline_req = "identifier \"com.isnailbook.snaildock.dev.reqtest\"";
        let prefixed = format_inline_codesign_requirement(inline_req);
        assert_eq!(
            prefixed,
            "=identifier \"com.isnailbook.snaildock.dev.reqtest\""
        );
        assert_eq!(
            format_inline_codesign_requirement(&prefixed),
            prefixed
        );
        let bin_s = bin.to_string_lossy().into_owned();
        let ok_out = run_tool_bounded(
            "/usr/bin/codesign",
            &["--verify", "--strict", "-R", &prefixed, &bin_s],
            Duration::from_secs(10),
        )
        .unwrap();
        assert!(
            ok_out.status.success(),
            "codesign -R '=...' failed: {}",
            String::from_utf8_lossy(&ok_out.stderr)
        );

        let mismatch_out = run_tool_bounded(
            "/usr/bin/codesign",
            &[
                "--verify",
                "--strict",
                "-R",
                "=identifier \"com.isnailbook.snaildock.dev.wrong\"",
                &bin_s,
            ],
            Duration::from_secs(10),
        )
        .unwrap();
        assert!(
            !mismatch_out.status.success(),
            "mismatched identifier requirement must fail verification"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
