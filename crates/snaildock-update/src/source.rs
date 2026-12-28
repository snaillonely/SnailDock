use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::contract::{
    encode_hex_lower, parse_json_strict_no_duplicate_keys, ReleaseChannel, ReleaseId,
    ReleasePayload, MAX_ENVELOPE_BYTES, RELEASE_ENVELOPE_ASSET_NAME,
};
use crate::errors::{ErrorStage, UpdateError, UpdateErrorCode, UpdateResult};
use crate::transport::{
    download_verified_archive, Cancellation, DownloadProgress, HttpTransport,
};
use crate::trust::{TrustRoot, VerifiedEnvelope};

/// Where a candidate archive will be fetched from once its envelope is verified.
#[derive(Debug, Clone)]
pub enum CandidateArchiveLocation {
    GitHubApiAsset {
        api_asset_url: String,
        asset_name: String,
        requires_auth_header_on_api: bool,
    },
    LocalFile {
        dmg_path: PathBuf,
    },
}

/// A cryptographically verified release candidate ready to be downloaded/copied & staged.
#[derive(Debug, Clone)]
pub struct ReleaseCandidate {
    pub release_id: ReleaseId,
    pub verified_envelope: VerifiedEnvelope,
    pub archive_location: CandidateArchiveLocation,
    pub source_label: String,
}

impl ReleaseCandidate {
    pub fn payload(&self) -> &ReleasePayload {
        &self.verified_envelope.payload
    }
}

/// Abstraction over release candidate discovery + archive materialization.
/// Both GitHub Releases and local dev builds implement this exact trait (Doc 07 §4.2, §5.1).
pub trait ReleaseSource: Send + Sync {
    fn label(&self) -> &str;

    fn discover(
        &self,
        trust: &TrustRoot,
        cancel: &Cancellation,
    ) -> UpdateResult<Option<ReleaseCandidate>>;

    #[allow(clippy::too_many_arguments)]
    fn fetch_archive(
        &self,
        candidate: &ReleaseCandidate,
        downloads_dir: &Path,
        packages_dir: &Path,
        cancel: &Cancellation,
        on_progress: &mut dyn FnMut(DownloadProgress),
    ) -> UpdateResult<PathBuf>;
}

/// Credential provider for optional GitHub API authentication (never exposed in logs/IPC/URL).
pub trait TokenProvider: Send + Sync {
    fn github_token(&self) -> Option<String>;
}

/// Default token provider: checks Keychain (`security find-generic-password`) or explicit env/gh CLI
/// with bounded timeout (Doc 07 §5.1). Public repositories require no token at all.
#[derive(Debug, Default)]
pub struct SystemGitHubTokenProvider {
    pub allow_gh_cli: bool,
}

impl TokenProvider for SystemGitHubTokenProvider {
    fn github_token(&self) -> Option<String> {
        for var in ["SNAILDOCK_GITHUB_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"] {
            if let Ok(v) = std::env::var(var) {
                let t = v.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
        #[cfg(target_os = "macos")]
        {
            if let Some(tok) = read_keychain_github_token() {
                return Some(tok);
            }
        }
        if self.allow_gh_cli {
            if let Some(tok) = run_gh_auth_token_bounded(Duration::from_secs(2)) {
                return Some(tok);
            }
        }
        None
    }
}

#[cfg(target_os = "macos")]
fn read_keychain_github_token() -> Option<String> {
    let out = Command::new("/usr/bin/security")
        .args([
            "find-generic-password",
            "-s",
            "com.isnailbook.snaildock.github-token",
            "-w",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn run_gh_auth_token_bounded(timeout: Duration) -> Option<String> {
    let mut child = Command::new("gh")
        .args(["auth", "token"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let dl = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut buf = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    let _ = stdout.read_to_string(&mut buf);
                }
                let tok = buf.trim().to_string();
                return (!tok.is_empty()).then_some(tok);
            }
            Ok(None) if Instant::now() < dl => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct GitHubApiRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GitHubApiAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubApiAsset {
    name: String,
    url: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    size: u64,
}

/// Official GitHub Releases transport source (Doc 07 §3.1, §5.1).
/// Strictly fetches the single `snaildock-release.json` envelope asset for the latest published tag,
/// verifies Ed25519 signature BEFORE trusting any filename/size/URL, and binds the DMG download to
/// the exact signed `archive.asset_name` on that exact release tag.
pub struct GitHubReleaseSource {
    repo: String,
    api_base: String,
    transport: Arc<dyn HttpTransport>,
    tokens: Arc<dyn TokenProvider>,
}

impl GitHubReleaseSource {
    pub fn new(
        repo: impl Into<String>,
        transport: Arc<dyn HttpTransport>,
        tokens: Arc<dyn TokenProvider>,
    ) -> UpdateResult<Self> {
        let repo = repo.into();
        validate_github_repo_slug(&repo)?;
        Ok(Self {
            repo,
            api_base: "https://api.github.com".to_string(),
            transport,
            tokens,
        })
    }

    pub fn with_api_base_for_tests(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = api_base.into().trim_end_matches('/').to_string();
        self
    }
}

pub fn validate_github_repo_slug(repo: &str) -> UpdateResult<()> {
    let Some((owner, name)) = repo.split_once('/') else {
        return Err(UpdateError::new(
            ErrorStage::Discover,
            UpdateErrorCode::InvalidEnvelope,
            format!("invalid GitHub repository slug '{repo}'"),
        ));
    };
    let valid_part = |s: &str| {
        !s.is_empty()
            && s.len() <= 100
            && s != "."
            && s != ".."
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if !valid_part(owner) || !valid_part(name) || name.contains('/') {
        return Err(UpdateError::new(
            ErrorStage::Discover,
            UpdateErrorCode::InvalidEnvelope,
            format!("invalid GitHub repository slug '{repo}'"),
        ));
    }
    Ok(())
}

impl ReleaseSource for GitHubReleaseSource {
    fn label(&self) -> &str {
        "github_release"
    }

    fn discover(
        &self,
        trust: &TrustRoot,
        cancel: &Cancellation,
    ) -> UpdateResult<Option<ReleaseCandidate>> {
        let token = self.tokens.github_token();
        let release_url = format!("{}/repos/{}/releases/latest", self.api_base, self.repo);
        let (_meta, body) = match self.transport.get_bytes(
            &release_url,
            "application/vnd.github+json",
            token.as_deref(),
            MAX_ENVELOPE_BYTES,
            cancel,
        ) {
            Ok(v) => v,
            Err(e) if e.code == UpdateErrorCode::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };

        let gh: GitHubApiRelease = parse_json_strict_no_duplicate_keys(&body, MAX_ENVELOPE_BYTES)?;
        if gh.draft {
            return Err(UpdateError::new(
                ErrorStage::Discover,
                UpdateErrorCode::InvalidEnvelope,
                "refusing unpublished draft GitHub release",
            ));
        }
        if trust.channel == ReleaseChannel::Stable && gh.prerelease {
            return Ok(None);
        }

        // Locate the single unique `snaildock-release.json` asset; never guess filenames or read notes.
        let env_assets: Vec<&GitHubApiAsset> = gh
            .assets
            .iter()
            .filter(|a| a.name == RELEASE_ENVELOPE_ASSET_NAME)
            .collect();
        if env_assets.is_empty() {
            return Err(UpdateError::new(
                ErrorStage::Discover,
                UpdateErrorCode::InvalidEnvelope,
                format!(
                    "release '{}' missing required '{RELEASE_ENVELOPE_ASSET_NAME}' envelope asset",
                    gh.tag_name
                ),
            ));
        }
        if env_assets.len() > 1 {
            return Err(UpdateError::new(
                ErrorStage::Discover,
                UpdateErrorCode::InvalidEnvelope,
                format!(
                    "release '{}' has duplicate '{RELEASE_ENVELOPE_ASSET_NAME}' assets",
                    gh.tag_name
                ),
            ));
        }
        let env_asset = env_assets[0];
        if !env_asset.state.is_empty() && env_asset.state != "uploaded" {
            return Err(UpdateError::new(
                ErrorStage::Discover,
                UpdateErrorCode::ServerError,
                format!(
                    "release envelope asset is not finished uploading (state='{}')",
                    env_asset.state
                ),
            ));
        }

        let (_env_meta, env_bytes) = self.transport.get_bytes(
            &env_asset.url,
            "application/octet-stream",
            token.as_deref(),
            MAX_ENVELOPE_BYTES,
            cancel,
        )?;

        // Verify Ed25519 signature & full payload contract BEFORE binding the DMG asset!
        let verified = trust.verify_envelope_bytes(&env_bytes)?;
        if crate::trust::is_local_upgrade_key_id(&verified.envelope.signature.key_id) {
            return Err(UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::UntrustedKey,
                format!(
                    "local-only upgrade key '{}' is forbidden for remote GitHub releases",
                    verified.envelope.signature.key_id
                ),
            ));
        }
        if verified.payload.release_tag != gh.tag_name {
            return Err(UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::InvalidEnvelope,
                format!(
                    "signed release_tag '{}' does not match GitHub release tag '{}'",
                    verified.payload.release_tag, gh.tag_name
                ),
            ));
        }

        // Bind exact signed archive asset_name inside this exact release tag.
        let expected_dmg_name = &verified.payload.archive.asset_name;
        let dmg_assets: Vec<&GitHubApiAsset> = gh
            .assets
            .iter()
            .filter(|a| &a.name == expected_dmg_name)
            .collect();
        if dmg_assets.len() != 1 {
            return Err(UpdateError::new(
                ErrorStage::Discover,
                UpdateErrorCode::ArchiveInvalid,
                format!(
                    "release '{}' expected exactly 1 archive asset '{expected_dmg_name}', found {}",
                    gh.tag_name,
                    dmg_assets.len()
                ),
            ));
        }
        let dmg_asset = dmg_assets[0];
        if !dmg_asset.state.is_empty() && dmg_asset.state != "uploaded" {
            return Err(UpdateError::new(
                ErrorStage::Discover,
                UpdateErrorCode::ServerError,
                format!(
                    "archive asset '{expected_dmg_name}' is not finished uploading (state='{}')",
                    dmg_asset.state
                ),
            ));
        }
        if dmg_asset.size > 0 && dmg_asset.size != verified.payload.archive.size {
            return Err(UpdateError::new(
                ErrorStage::Discover,
                UpdateErrorCode::SizeMismatch,
                format!(
                    "GitHub asset size {} != signed archive size {}",
                    dmg_asset.size, verified.payload.archive.size
                ),
            ));
        }

        Ok(Some(ReleaseCandidate {
            release_id: verified.release_id,
            verified_envelope: verified,
            archive_location: CandidateArchiveLocation::GitHubApiAsset {
                api_asset_url: dmg_asset.url.clone(),
                asset_name: dmg_asset.name.clone(),
                requires_auth_header_on_api: token.is_some(),
            },
            source_label: format!("github:{}", self.repo),
        }))
    }

    fn fetch_archive(
        &self,
        candidate: &ReleaseCandidate,
        downloads_dir: &Path,
        packages_dir: &Path,
        cancel: &Cancellation,
        on_progress: &mut dyn FnMut(DownloadProgress),
    ) -> UpdateResult<PathBuf> {
        let CandidateArchiveLocation::GitHubApiAsset {
            ref api_asset_url, ..
        } = candidate.archive_location
        else {
            return Err(UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::Internal,
                "GitHubReleaseSource received non-GitHub candidate",
            ));
        };
        let token = self.tokens.github_token();
        download_verified_archive(
            self.transport.as_ref(),
            api_asset_url,
            token.as_deref(),
            &candidate.release_id.to_hex(),
            &candidate.payload().archive.sha256,
            candidate.payload().archive.size,
            downloads_dir,
            packages_dir,
            cancel,
            on_progress,
        )
    }
}

/// Local DMG + Release Envelope source used by `snaildock update import-local` and
/// `./scripts/hot_upgrade_macos.sh` (Doc 07 §4.2.2).
/// Copies the read-only local DMG into private controlled `packages/<sha>.dmg` while verifying
/// exact size and SHA-256 against the Ed25519-signed envelope.
pub struct LocalFileSource {
    dmg_path: PathBuf,
    envelope_path: PathBuf,
}

impl LocalFileSource {
    pub fn new(dmg_path: impl Into<PathBuf>, envelope_path: impl Into<PathBuf>) -> Self {
        Self {
            dmg_path: dmg_path.into(),
            envelope_path: envelope_path.into(),
        }
    }
}

impl ReleaseSource for LocalFileSource {
    fn label(&self) -> &str {
        "local_file"
    }

    fn discover(
        &self,
        trust: &TrustRoot,
        _cancel: &Cancellation,
    ) -> UpdateResult<Option<ReleaseCandidate>> {
        let env_meta = fs::symlink_metadata(&self.envelope_path).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Discover,
                UpdateErrorCode::NotFound,
                format!("stat envelope {}", self.envelope_path.display()),
                e,
            )
        })?;
        if !env_meta.is_file() || env_meta.file_type().is_symlink() {
            return Err(UpdateError::new(
                ErrorStage::Discover,
                UpdateErrorCode::InvalidEnvelope,
                format!(
                    "envelope path {} must be a regular file",
                    self.envelope_path.display()
                ),
            ));
        }
        if env_meta.len() > MAX_ENVELOPE_BYTES as u64 {
            return Err(UpdateError::new(
                ErrorStage::Discover,
                UpdateErrorCode::SizeLimitExceeded,
                "local envelope exceeds 1 MiB limit",
            ));
        }
        let raw_envelope = fs::read(&self.envelope_path).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Discover,
                UpdateErrorCode::PermissionDenied,
                format!("read envelope {}", self.envelope_path.display()),
                e,
            )
        })?;
        let verified = trust.verify_envelope_bytes(&raw_envelope)?;

        let dmg_meta = fs::symlink_metadata(&self.dmg_path).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Discover,
                UpdateErrorCode::NotFound,
                format!("stat DMG {}", self.dmg_path.display()),
                e,
            )
        })?;
        if !dmg_meta.is_file() || dmg_meta.file_type().is_symlink() {
            return Err(UpdateError::new(
                ErrorStage::Discover,
                UpdateErrorCode::ArchiveInvalid,
                format!("DMG path {} must be a regular file", self.dmg_path.display()),
            ));
        }
        if dmg_meta.len() != verified.payload.archive.size {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::SizeMismatch,
                format!(
                    "local DMG size {} != signed archive size {}",
                    dmg_meta.len(),
                    verified.payload.archive.size
                ),
            ));
        }

        Ok(Some(ReleaseCandidate {
            release_id: verified.release_id,
            verified_envelope: verified,
            archive_location: CandidateArchiveLocation::LocalFile {
                dmg_path: self.dmg_path.clone(),
            },
            source_label: format!("local:{}", self.dmg_path.display()),
        }))
    }

    fn fetch_archive(
        &self,
        candidate: &ReleaseCandidate,
        downloads_dir: &Path,
        packages_dir: &Path,
        cancel: &Cancellation,
        on_progress: &mut dyn FnMut(DownloadProgress),
    ) -> UpdateResult<PathBuf> {
        let CandidateArchiveLocation::LocalFile { ref dmg_path } = candidate.archive_location
        else {
            return Err(UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::Internal,
                "LocalFileSource received non-local candidate",
            ));
        };
        let expected_sha = &candidate.payload().archive.sha256;
        let expected_size = candidate.payload().archive.size;
        fs::create_dir_all(downloads_dir).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Download,
                UpdateErrorCode::PermissionDenied,
                "create downloads dir",
                e,
            )
        })?;
        fs::create_dir_all(packages_dir).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Download,
                UpdateErrorCode::PermissionDenied,
                "create packages dir",
                e,
            )
        })?;

        let final_pkg = packages_dir.join(format!("{expected_sha}.dmg"));
        let tmp_copy = downloads_dir.join(format!(
            "{expected_sha}.local-import-{}.part",
            uuid::Uuid::new_v4()
        ));

        let mut src = fs::File::open(dmg_path).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Download,
                UpdateErrorCode::PermissionDenied,
                format!("open local DMG {}", dmg_path.display()),
                e,
            )
        })?;
        let mut dst = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_copy)
            .map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Download,
                    UpdateErrorCode::PermissionDenied,
                    "create private local import cache file",
                    e,
                )
            })?;

        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 128 * 1024];
        let mut copied = 0u64;
        let copy_res: UpdateResult<()> = (|| {
            loop {
                if cancel.is_cancelled() {
                    return Err(UpdateError::new(
                        ErrorStage::Download,
                        UpdateErrorCode::Cancelled,
                        "local import cancelled",
                    ));
                }
                let n = src.read(&mut buf).map_err(|e| {
                    UpdateError::with_source(
                        ErrorStage::Download,
                        UpdateErrorCode::ArchiveInvalid,
                        "read local DMG",
                        e,
                    )
                })?;
                if n == 0 {
                    break;
                }
                copied = copied.saturating_add(n as u64);
                if copied > expected_size {
                    return Err(UpdateError::new(
                        ErrorStage::Verify,
                        UpdateErrorCode::SizeMismatch,
                        format!("local DMG grew beyond signed size {expected_size}"),
                    ));
                }
                hasher.update(&buf[..n]);
                dst.write_all(&buf[..n]).map_err(|e| {
                    UpdateError::with_source(
                        ErrorStage::Download,
                        UpdateErrorCode::DiskInsufficient,
                        "write private package cache",
                        e,
                    )
                })?;
                on_progress(DownloadProgress {
                    downloaded_bytes: copied,
                    expected_bytes: expected_size,
                });
            }
            dst.sync_all().map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Download,
                    UpdateErrorCode::DiskInsufficient,
                    "sync private package cache",
                    e,
                )
            })?;
            Ok(())
        })();

        if let Err(err) = copy_res {
            let _ = fs::remove_file(&tmp_copy);
            return Err(err);
        }
        drop(dst);

        if copied != expected_size {
            let _ = fs::remove_file(&tmp_copy);
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::SizeMismatch,
                format!("local DMG size {copied} != signed size {expected_size}"),
            ));
        }
        let actual_sha = encode_hex_lower(&hasher.finalize());
        if actual_sha != *expected_sha {
            let _ = fs::remove_file(&tmp_copy);
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::HashMismatch,
                format!("local DMG SHA-256 {actual_sha} != signed SHA-256 {expected_sha}"),
            ));
        }

        fs::rename(&tmp_copy, &final_pkg).map_err(|e| {
            let _ = fs::remove_file(&tmp_copy);
            UpdateError::with_source(
                ErrorStage::Download,
                UpdateErrorCode::PermissionDenied,
                "promote verified local DMG to packages cache",
                e,
            )
        })?;
        if let Ok(dir) = fs::File::open(packages_dir) {
            let _ = dir.sync_all();
        }
        Ok(final_pkg)
    }
}
