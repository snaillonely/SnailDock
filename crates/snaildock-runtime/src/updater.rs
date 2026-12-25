use std::cmp::Ordering;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use snaildock_domain::{
    ProxyConfig, ProxyMode, ReleaseArtifactRef, ReleaseArtifactsV2, ReleaseManifestV2, UpdateTier,
    SHELL_ABI_VERSION,
};
use snaildock_platform::verify_macos_app_bundle_signature_and_arch as verify_app_bundle;
use snaildock_sys::{
    monotonic_ms, sha256_file_hex, sign_bytes_ed25519_dev, verify_manifest_with_trusted_keys,
    ReleaseSlotStore,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zed_reqwest::blocking::{Client, Response};
use zed_reqwest::redirect::Policy;
use zed_reqwest::Proxy;

pub const DEFAULT_GITHUB_UPDATE_REPO: &str = "snaillonely/SnailDock";
const GITHUB_API_VERSION: &str = "2022-11-28";
static STAGING_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum UpdateProxy {
    #[default]
    System,
    Off,
    Custom(String),
}

impl UpdateProxy {
    pub fn from_config(cfg: &ProxyConfig) -> Self {
        match cfg.mode {
            ProxyMode::System => Self::System,
            ProxyMode::Off => Self::Off,
            ProxyMode::Custom => {
                let u = cfg.custom_url.trim();
                if u.is_empty() {
                    Self::System
                } else {
                    Self::Custom(u.to_string())
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub version: String,
    pub url: String,
    pub asset_name: Option<String>,
    pub sha256: Option<String>,
    pub notes: Option<String>,
    pub min_muxd_protocol: Option<u32>,
    pub commit_sha: Option<String>,
    pub arch: Option<String>,
    pub published_at: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AvailableHotUpdate {
    pub version: String,
    pub current_version: String,
    pub source_label: String,
    pub staging_app: Option<PathBuf>,
    pub download_url: Option<String>,
    pub download_auth_required: bool,
    pub sha256: Option<String>,
    pub notes: Option<String>,
    pub commit_sha: Option<String>,
    pub published_at: Option<String>,
    pub is_newer: bool,
    pub is_local_dev_source: bool,
    pub auto_install_eligible: bool,
    pub manifest_v2: Option<ReleaseManifestV2>,
    pub manifest_v2_raw_bytes: Option<Vec<u8>>,
    pub manifest_v2_sig: Option<String>,
    pub update_tier: Option<UpdateTier>,
}

#[derive(Debug, Clone, Deserialize)]
struct GitHubReleasePayload {
    tag_name: String,
    body: Option<String>,
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubReleaseAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct GitHubReleaseAsset {
    name: String,
    url: String,
    #[serde(default)]
    browser_download_url: String,
}

const EMBEDDED_MANIFEST_V2_PREFIX: &str = "<!-- snaildock-manifest-v2:";

fn is_supported_release_archive_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".dmg") || lower.ends_with(".zip") || lower.ends_with(".tar.gz")
}

/// Parse an Ed25519-signed `ReleaseManifestV2` embedded as an invisible HTML comment in GitHub
/// Release notes (`<!-- snaildock-manifest-v2:base64=<B64>:sig=<SIG> -->`) so GitHub Releases only
/// need to publish a single `.dmg` asset while keeping full cryptographic 3-tier hot-update verification.
fn extract_embedded_manifest_v2_from_release_body(
    body: Option<&str>,
) -> Result<(Option<(Vec<u8>, String)>, Option<String>)> {
    let Some(raw) = body else {
        return Ok((None, None));
    };
    let Some(start) = raw.find(EMBEDDED_MANIFEST_V2_PREFIX) else {
        return Ok((None, Some(raw.to_string())));
    };
    let after_prefix = &raw[start + EMBEDDED_MANIFEST_V2_PREFIX.len()..];
    let Some(end_rel) = after_prefix.find("-->") else {
        bail!("GitHub Release 说明中的 snaildock-manifest-v2 签名标记未闭合");
    };
    let inner = after_prefix[..end_rel].trim();
    let Some((b64_kv, sig_kv)) = inner.split_once(":sig=") else {
        bail!("GitHub Release 说明中的 snaildock-manifest-v2 缺少 :sig= 字段");
    };
    let Some(b64_raw) = b64_kv.trim().strip_prefix("base64=") else {
        bail!("GitHub Release 说明中的 snaildock-manifest-v2 缺少 base64= 字段");
    };
    let manifest_bytes = base64::engine::general_purpose::STANDARD
        .decode(b64_raw.trim())
        .context("解码 GitHub Release 内嵌 ReleaseManifestV2 Base64 失败")?;
    let sig_str = sig_kv.trim();
    if sig_str.is_empty() {
        bail!("GitHub Release 说明中的 snaildock-manifest-v2 签名为空");
    }
    let end_idx = start + EMBEDDED_MANIFEST_V2_PREFIX.len() + end_rel + 3;
    let mut cleaned = String::with_capacity(raw.len());
    cleaned.push_str(&raw[..start]);
    cleaned.push_str(&raw[end_idx..]);
    let trimmed_notes = cleaned.trim();
    let clean_notes = (!trimmed_notes.is_empty()).then(|| trimmed_notes.to_string());
    Ok((Some((manifest_bytes, sig_str.to_string())), clean_notes))
}

fn env_nonempty(k: &str) -> Option<String> {
    let v = std::env::var(k).ok()?;
    let t = v.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn ensure_https(url: &str, pfx: &str) -> Result<()> {
    if !url.trim().starts_with("https://") {
        bail!("{pfx}{url}");
    }
    Ok(())
}

pub fn is_dev_local_update_enabled() -> bool {
    let v = env_nonempty("SNAILDOCK_ALLOW_DEV_LOCAL_UPDATE");
    v.is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

pub fn validate_sha256_hex(raw: Option<&str>) -> Result<String> {
    let Some(t) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        bail!("更新清单缺少必需的 SHA-256 校验摘要（已拒绝未校验安装包）");
    };
    if t.len() != 64 || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!(
            "更新清单 SHA-256 格式非法（需要 64 位十六进制，实际长度 {}）",
            t.len()
        );
    }
    Ok(t.to_ascii_lowercase())
}

fn host_release_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    }
}

fn validate_manifest_arch(arch: Option<&str>) -> Result<()> {
    let Some(a) = arch.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let host = host_release_arch();
    let norm = match a.to_ascii_lowercase().as_str() {
        "aarch64" | "arm64" => "arm64",
        "x86_64" | "amd64" => "x86_64",
        "universal" | "universal2" => host,
        o => bail!("更新包目标架构不匹配：清单为 {a}，当前主机需要 {host} ({o})"),
    };
    if norm != host {
        bail!("更新包目标架构不匹配：清单为 {a}，当前主机需要 {host}");
    }
    Ok(())
}

pub fn compare_semver(a: &str, b: &str) -> Ordering {
    let parse = |s: &str| -> Vec<u64> {
        let c = s
            .trim()
            .trim_start_matches(['v', 'V'])
            .split(['-', '+'])
            .next()
            .unwrap_or("");
        c.split('.')
            .map(|p| p.trim().parse().unwrap_or(0))
            .collect()
    };
    let (va, vb) = (parse(a), parse(b));
    let at = |v: &[u64], i: usize| v.get(i).copied().unwrap_or(0);
    (0..va.len().max(vb.len()))
        .map(|i| at(&va, i).cmp(&at(&vb, i)))
        .find(|&o| o != Ordering::Equal)
        .unwrap_or(Ordering::Equal)
}

pub fn select_preferred_hot_update(
    local: Option<AvailableHotUpdate>,
    remote: Option<AvailableHotUpdate>,
) -> Option<AvailableHotUpdate> {
    match (local, remote) {
        (Some(l), Some(r)) => {
            let pick_r = (r.is_newer && !l.is_newer)
                || (l.is_newer == r.is_newer
                    && compare_semver(&r.version, &l.version) == Ordering::Greater);
            Some(if pick_r { r } else { l })
        }
        (l, r) => l.or(r),
    }
}

pub fn discover_local_staging_app(project_paths: &[String]) -> Option<AvailableHotUpdate> {
    is_dev_local_update_enabled()
        .then(|| discover_local_dev_staging_app_impl(project_paths, true))
        .flatten()
}

fn discover_local_dev_staging_app_impl(paths: &[String], sign: bool) -> Option<AvailableHotUpdate> {
    let cur_v = env!("CARGO_PKG_VERSION").to_string();
    let cur_b =
        snaildock_platform::current_app_bundle_path().and_then(|p| std::fs::canonicalize(p).ok());
    let mut cands: Vec<(PathBuf, String)> = env_nonempty("SNAILDOCK_STAGING_APP")
        .map(|p| (PathBuf::from(p), "开发路径 SNAILDOCK_STAGING_APP".into()))
        .into_iter()
        .collect();
    for p in paths {
        let app = Path::new(p).join("dist/SnailDock.app");
        cands.push((app, format!("本地开发构建 {p}/dist/SnailDock.app")));
    }
    if let Ok(cwd) = std::env::current_dir() {
        cands.push((
            cwd.join("dist/SnailDock.app"),
            "本地开发构建 dist/SnailDock.app".into(),
        ));
    }
    let mut best: Option<AvailableHotUpdate> = None;
    for (app, label) in cands.into_iter().filter(|(p, _)| p.is_dir()) {
        if cur_b
            .as_ref()
            .is_some_and(|c| std::fs::canonicalize(&app).ok().as_ref() == Some(c))
        {
            continue;
        }
        let Ok((_, ver, _)) = verify_app_bundle(&app, None, sign) else {
            continue;
        };
        let cand = AvailableHotUpdate {
            is_newer: compare_semver(&ver, &cur_v) == Ordering::Greater,
            version: ver,
            current_version: cur_v.clone(),
            source_label: label,
            staging_app: Some(app),
            notes: Some("显式开发路径本地构建（仅支持手动触发，禁止自动安装）".into()),
            is_local_dev_source: true,
            ..Default::default()
        };
        if best
            .as_ref()
            .is_none_or(|p| compare_semver(&cand.version, &p.version) == Ordering::Greater)
        {
            best = Some(cand);
        }
    }
    best
}

pub fn resolve_github_token() -> Option<String> {
    let envs = ["SNAILDOCK_GITHUB_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"];
    let bins = ["/opt/homebrew/bin/gh", "/usr/local/bin/gh", "gh"];
    envs.into_iter().find_map(env_nonempty).or_else(|| {
        bins.into_iter().find_map(|b| {
            let out = Command::new(b)
                .args(["auth", "token", "--hostname", "github.com"])
                .output()
                .ok()?;
            let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (out.status.success() && !tok.is_empty()).then_some(tok)
        })
    })
}

pub fn resolved_update_repo(custom_repo: Option<&str>) -> String {
    env_nonempty("SNAILDOCK_UPDATE_REPO").unwrap_or_else(|| {
        custom_repo
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_GITHUB_UPDATE_REPO)
            .into()
    })
}

fn http_client_with_options(
    connect_secs: u64,
    total_secs: Option<u64>,
    redir: bool,
    proxy: &UpdateProxy,
) -> Result<Client> {
    let mut b = Client::builder()
        .connect_timeout(Duration::from_secs(connect_secs))
        .tcp_keepalive(Duration::from_secs(30))
        .user_agent("SnailDock-Updater");
    if let Some(secs) = total_secs {
        b = b.timeout(Duration::from_secs(secs));
    }
    b = match proxy {
        UpdateProxy::System => b,
        UpdateProxy::Off => b.no_proxy(),
        UpdateProxy::Custom(url) => match Proxy::all(url) {
            Ok(p) => b.proxy(p),
            Err(_) => b,
        },
    };
    let b = if redir {
        b.redirect(Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                attempt.error("too many redirects")
            } else if attempt.url().scheme() != "https" {
                attempt.error("refusing non-HTTPS redirect")
            } else {
                attempt.follow()
            }
        }))
    } else {
        b.redirect(Policy::none())
    };
    b.build().context("build HTTP client")
}

fn http_client(secs: u64, redir: bool, proxy: &UpdateProxy) -> Result<Client> {
    http_client_with_options(secs.min(15), Some(secs), redir, proxy)
}

fn github_get(c: &Client, url: &str, accept: &str, tok: Option<&str>) -> Result<Response> {
    let mut r = c
        .get(url)
        .header("Accept", accept)
        .header("X-GitHub-Api-Version", GITHUB_API_VERSION);
    if let Some(t) = tok {
        r = r.bearer_auth(t);
    }
    r.send().with_context(|| format!("HTTP GET {url}"))
}

fn redirect_loc(r: &Response, err: &str) -> Result<String> {
    let loc = r
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty());
    loc.map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("{err}"))
}

fn http_get_ok_with_client(c: &Client, url: &str, ctx: &str, err: &str) -> Result<Response> {
    let r = c.get(url).send().with_context(|| ctx.to_string())?;
    if !r.status().is_success() {
        bail!("{err}: HTTP {}", r.status());
    }
    Ok(r)
}

fn http_get_ok(
    secs: u64,
    url: &str,
    ctx: &str,
    err: &str,
    proxy: &UpdateProxy,
) -> Result<Response> {
    http_get_ok_with_client(&http_client(secs, true, proxy)?, url, ctx, err)
}

fn fetch_github_api_asset_bytes_with_proxy(
    url: &str,
    tok: Option<&str>,
    proxy: &UpdateProxy,
) -> Result<Vec<u8>> {
    let r = github_get(
        &http_client(15, false, proxy)?,
        url,
        "application/octet-stream",
        tok,
    )?;
    if r.status().is_redirection() {
        let loc = redirect_loc(&r, "GitHub asset redirect missing Location")?;
        ensure_https(&loc, "GitHub asset redirect target must use HTTPS: ")?;
        let dl = http_get_ok(
            15,
            &loc,
            "download redirected GitHub asset",
            "redirected GitHub asset fetch failed",
            proxy,
        )?;
        return Ok(dl.bytes()?.to_vec());
    }
    if !r.status().is_success() {
        bail!("GitHub asset fetch failed: HTTP {}", r.status());
    }
    Ok(r.bytes()?.to_vec())
}

#[cfg(test)]
fn fetch_github_api_asset_bytes(url: &str, tok: Option<&str>) -> Result<Vec<u8>> {
    fetch_github_api_asset_bytes_with_proxy(url, tok, &UpdateProxy::System)
}

fn make_remote(
    m: UpdateManifest,
    cur: &str,
    src: String,
    dl: String,
    auth: bool,
    err: &str,
) -> Result<AvailableHotUpdate> {
    let cur_p = snaildock_terminal::MUX_PROTOCOL_VERSION;
    if let Some(min_p) = m.min_muxd_protocol.filter(|&p| p > cur_p) {
        bail!(
            "update v{} requires muxd protocol v{min_p}, current client is v{cur_p}",
            m.version
        );
    }
    validate_manifest_arch(m.arch.as_deref())?;
    let sha = validate_sha256_hex(m.sha256.as_deref())?;
    ensure_https(&dl, err)?;
    Ok(AvailableHotUpdate {
        is_newer: compare_semver(&m.version, cur) == Ordering::Greater,
        version: m.version,
        current_version: cur.into(),
        source_label: src,
        download_url: Some(dl),
        download_auth_required: auth,
        sha256: Some(sha),
        notes: m.notes,
        commit_sha: m.commit_sha,
        published_at: m.published_at,
        auto_install_eligible: true,
        ..Default::default()
    })
}

fn build_update_from_github_release(
    repo: &str,
    rel: &GitHubReleasePayload,
    manifest: Option<UpdateManifest>,
    cur: &str,
    has_tok: bool,
) -> Result<AvailableHotUpdate> {
    let Some(mut m) = manifest else {
        bail!(
            "GitHub Release {} 缺少 latest.json 校验清单（已拒绝无 SHA-256 摘要的更新包）",
            rel.tag_name
        );
    };
    let arch = host_release_arch();
    let is_arc = |a: &GitHubReleaseAsset| is_supported_release_archive_name(&a.name);
    let asset = m
        .asset_name
        .as_deref()
        .and_then(|n| rel.assets.iter().find(|a| a.name == n))
        .or_else(|| {
            rel.assets
                .iter()
                .find(|a| a.name.contains(arch) && is_arc(a))
        })
        .or_else(|| rel.assets.iter().find(|a| is_arc(a)));
    let (dl, auth) = match asset {
        Some(a) if has_tok => (a.url.clone(), true),
        Some(a) if !a.browser_download_url.is_empty() => (a.browser_download_url.clone(), false),
        _ => (m.url.clone(), false),
    };
    if m.notes.is_none() {
        m.notes = rel.body.clone();
    }
    if m.published_at.is_none() {
        m.published_at = rel.published_at.clone();
    }
    make_remote(
        m,
        cur,
        format!("GitHub {repo}"),
        dl,
        auth,
        "更新包下载地址必须使用 HTTPS：",
    )
}

fn validate_github_repo(repo: &str) -> Result<String> {
    let clean = repo.trim().trim_matches('/');
    let mut parts = clean.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        bail!("invalid GitHub repo '{clean}', expected owner/repo");
    };
    let valid_seg = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !valid_seg(owner) || !valid_seg(name) {
        bail!("invalid GitHub repo '{clean}', expected owner/repo");
    }
    Ok(format!("{owner}/{name}"))
}

pub fn fetch_github_latest_release(repo: &str) -> Result<AvailableHotUpdate> {
    fetch_github_latest_release_with_proxy(repo, &UpdateProxy::System)
}

pub fn fetch_github_latest_release_with_proxy(
    repo: &str,
    proxy: &UpdateProxy,
) -> Result<AvailableHotUpdate> {
    let repo = validate_github_repo(repo)?;
    let tok = resolve_github_token();
    let api = format!("https://api.github.com/repos/{repo}/releases/latest");
    let r = github_get(
        &http_client(12, true, proxy)?,
        &api,
        "application/vnd.github+json",
        tok.as_deref(),
    )?;
    match r.status().as_u16() {
        200..=299 => {}
        404 if tok.is_none() => bail!(
            "仓库 {repo} 未找到已发布 Release 或为私有仓库（请执行 `gh auth login` 或配置 SNAILDOCK_GITHUB_TOKEN）"
        ),
        404 => bail!("仓库 {repo} 尚无已发布的 GitHub Release（等待首次 CI 构建完成）"),
        st @ (401 | 403) => bail!(
            "GitHub 鉴权失败（HTTP {st}），请检查 `gh auth status` 或 SNAILDOCK_GITHUB_TOKEN 权限"
        ),
        st => bail!("GitHub Releases API 返回异常状态 HTTP {st}"),
    }
    let rel: GitHubReleasePayload =
        serde_json::from_slice(&r.bytes()?).context("invalid GitHub Release API JSON")?;

    // 1. Prefer Ed25519-signed `latest-v2.json` + `latest-v2.json.sig` release assets if present.
    //    If `latest-v2.json` is present, signature verification MUST succeed (NEVER silently downgrade
    //    to unsigned `latest.json` on missing/invalid signature!).
    if let Some(v2_asset) = rel.assets.iter().find(|a| a.name == "latest-v2.json") {
        let Some(sig_asset) = rel.assets.iter().find(|a| a.name == "latest-v2.json.sig") else {
            bail!(
                "GitHub Release {} 包含 latest-v2.json 但缺少 latest-v2.json.sig 签名文件（已拒绝降级）",
                rel.tag_name
            );
        };
        let v2_bytes =
            fetch_github_api_asset_bytes_with_proxy(&v2_asset.url, tok.as_deref(), proxy)?;
        let sig_bytes =
            fetch_github_api_asset_bytes_with_proxy(&sig_asset.url, tok.as_deref(), proxy)?;
        let sig_str = String::from_utf8(sig_bytes)
            .context("latest-v2.json.sig is not valid UTF-8")?;
        return build_update_from_github_release_v2(
            &repo,
            &rel,
            &v2_bytes,
            &sig_str,
            env!("CARGO_PKG_VERSION"),
            tok.is_some(),
        );
    }

    // 2. Single-DMG release format: Ed25519-signed `ReleaseManifestV2` embedded invisibly in the
    //    GitHub Release notes (`<!-- snaildock-manifest-v2:base64=<B64>:sig=<SIG> -->`).
    //    If present, Ed25519 verification MUST succeed (never silently downgraded).
    let (embedded_v2, cleaned_body) =
        extract_embedded_manifest_v2_from_release_body(rel.body.as_deref())?;
    if let Some((v2_bytes, sig_str)) = embedded_v2 {
        let mut clean_rel = rel.clone();
        clean_rel.body = cleaned_body;
        return build_update_from_github_release_v2(
            &repo,
            &clean_rel,
            &v2_bytes,
            &sig_str,
            env!("CARGO_PKG_VERSION"),
            tok.is_some(),
        );
    }

    // Legacy fallback ONLY for historical releases published before `latest-v2.json` existed.
    let mf = match rel.assets.iter().find(|a| a.name == "latest.json") {
        Some(a) => {
            let b = fetch_github_api_asset_bytes_with_proxy(&a.url, tok.as_deref(), proxy)?;
            Some(serde_json::from_slice(&b).context("invalid latest.json manifest")?)
        }
        None => None,
    };
    build_update_from_github_release(&repo, &rel, mf, env!("CARGO_PKG_VERSION"), tok.is_some())
}

fn build_update_from_github_release_v2(
    repo: &str,
    rel: &GitHubReleasePayload,
    manifest_bytes: &[u8],
    sig_b64: &str,
    cur: &str,
    has_tok: bool,
) -> Result<AvailableHotUpdate> {
    let mut upd =
        parse_release_manifest_v2_verified(manifest_bytes, sig_b64, &format!("GitHub {repo}"), cur)?;
    let arch = host_release_arch();
    let is_arc = |a: &GitHubReleaseAsset| is_supported_release_archive_name(&a.name);
    let expected_name = upd
        .manifest_v2
        .as_ref()
        .and_then(|m| m.artifacts.shell_app.as_ref())
        .and_then(|a| a.url.rsplit('/').next())
        .filter(|s| !s.is_empty());
    let asset = expected_name
        .and_then(|n| rel.assets.iter().find(|a| a.name == n))
        .or_else(|| {
            rel.assets
                .iter()
                .find(|a| a.name.contains(arch) && is_arc(a))
        })
        .or_else(|| rel.assets.iter().find(|a| is_arc(a)));
    if let Some(a) = asset {
        let (dl, auth) = if has_tok {
            (a.url.clone(), true)
        } else if !a.browser_download_url.is_empty() {
            (a.browser_download_url.clone(), false)
        } else {
            (
                upd.download_url.clone().unwrap_or_default(),
                false,
            )
        };
        if !dl.is_empty() {
            ensure_https(&dl, "更新包下载地址必须使用 HTTPS：")?;
            upd.download_url = Some(dl);
            upd.download_auth_required = auth;
        }
    }
    if upd.notes.is_none() {
        upd.notes = rel.body.clone();
    }
    if upd.published_at.is_none() {
        upd.published_at = rel.published_at.clone();
    }
    Ok(upd)
}

pub fn check_remote_hot_update(custom_repo: Option<&str>) -> Result<AvailableHotUpdate> {
    check_remote_hot_update_with_proxy(custom_repo, &UpdateProxy::System)
}

pub fn check_remote_hot_update_with_proxy(
    custom_repo: Option<&str>,
    proxy: &UpdateProxy,
) -> Result<AvailableHotUpdate> {
    if let Some(u) = env_nonempty("SNAILDOCK_UPDATE_MANIFEST_URL") {
        return fetch_remote_update_manifest_with_proxy(&u, proxy);
    }
    fetch_github_latest_release_with_proxy(&resolved_update_repo(custom_repo), proxy)
}

pub fn fetch_remote_update_manifest(manifest_url: &str) -> Result<AvailableHotUpdate> {
    fetch_remote_update_manifest_with_proxy(manifest_url, &UpdateProxy::System)
}

pub fn fetch_remote_update_manifest_with_proxy(
    manifest_url: &str,
    proxy: &UpdateProxy,
) -> Result<AvailableHotUpdate> {
    let url = manifest_url.trim();
    if url.is_empty() {
        bail!("empty update manifest URL");
    }
    ensure_https(url, "自定义更新清单地址必须使用 HTTPS：")?;
    let r = http_get_ok(
        10,
        url,
        &format!("fetch update manifest {url}"),
        "manifest fetch failed",
        proxy,
    )?;
    let bytes = r.bytes()?;
    let is_v2 = url.ends_with("latest-v2.json")
        || serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|v| v.get("schema_version")?.as_u64())
            == Some(2);
    if is_v2 {
        let sig_url = format!("{url}.sig");
        let sig_resp = http_get_ok(
            10,
            &sig_url,
            &format!("fetch update manifest signature {sig_url}"),
            "manifest signature fetch failed",
            proxy,
        )?;
        let sig_str = String::from_utf8(sig_resp.bytes()?.to_vec())
            .context("manifest signature is not valid UTF-8")?;
        return parse_release_manifest_v2_verified(
            &bytes,
            &sig_str,
            url,
            env!("CARGO_PKG_VERSION"),
        );
    }
    parse_remote_update_manifest_bytes(&bytes, url, env!("CARGO_PKG_VERSION"))
}

fn parse_remote_update_manifest_bytes(
    bytes: &[u8],
    src: &str,
    cur: &str,
) -> Result<AvailableHotUpdate> {
    let m: UpdateManifest =
        serde_json::from_slice(bytes).context("invalid update manifest JSON")?;
    let u = m.url.clone();
    make_remote(
        m,
        cur,
        src.into(),
        u,
        false,
        "自定义清单中的安装包地址必须使用 HTTPS：",
    )
}

fn cleanup_stale_update_entries(base: &Path, dl_dir: &Path, keep_archive: &Path, keep_stage: &Path) {
    let stale_cutoff = Duration::from_secs(600);
    let is_stale = |p: &Path| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age >= stale_cutoff)
    };
    if let Ok(rd) = std::fs::read_dir(dl_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p == keep_archive {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if name.ends_with(".part") {
                if is_stale(&p) {
                    let _ = std::fs::remove_file(&p);
                }
            } else if name.starts_with("SnailDock-update") {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir(base) {
        for e in rd.flatten() {
            let p = e.path();
            if p == keep_stage || !p.is_dir() {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if (name == "staging" || name.starts_with("staging-")) && is_stale(&p) {
                let _ = std::fs::remove_dir_all(&p);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateArchiveKind {
    Dmg,
    TarGz,
    Zip,
}

impl UpdateArchiveKind {
    fn from_url(u: &str) -> Self {
        let lower = u.to_ascii_lowercase();
        if lower.contains(".dmg") {
            Self::Dmg
        } else if lower.contains(".tar.gz") || lower.contains(".tgz") {
            Self::TarGz
        } else {
            Self::Zip
        }
    }

    fn ext(self) -> &'static str {
        match self {
            Self::Dmg => "dmg",
            Self::TarGz => "tar.gz",
            Self::Zip => "zip",
        }
    }

    fn detect_file(path: &Path, fallback: Self) -> Self {
        let Ok(mut f) = std::fs::File::open(path) else {
            return fallback;
        };
        let mut head = [0u8; 4];
        let n = f.read(&mut head).unwrap_or(0);
        if n >= 4 && head == [0x50, 0x4B, 0x03, 0x04] {
            return Self::Zip;
        }
        if n >= 2 && head[..2] == [0x1F, 0x8B] {
            return Self::TarGz;
        }
        if let Ok(len) = f.metadata().map(|m| m.len()) {
            if len >= 512 && f.seek(SeekFrom::End(-512)).is_ok() {
                let mut koly = [0u8; 4];
                if f.read_exact(&mut koly).is_ok() && &koly == b"koly" {
                    return Self::Dmg;
                }
            }
        }
        fallback
    }
}

fn extract_dmg_to_stage_dir(dmg_path: &Path, stage_dir: &Path) -> Result<()> {
    struct DmgMountGuard<'a>(&'a Path);
    impl Drop for DmgMountGuard<'_> {
        fn drop(&mut self) {
            let _ = Command::new("/usr/bin/hdiutil")
                .args([
                    std::ffi::OsStr::new("detach"),
                    self.0.as_os_str(),
                    std::ffi::OsStr::new("-force"),
                    std::ffi::OsStr::new("-quiet"),
                ])
                .status();
            let _ = std::fs::remove_dir_all(self.0);
        }
    }

    let mount_dir = stage_dir.join(".dmg-mount");
    std::fs::create_dir_all(&mount_dir)?;
    let _guard = DmgMountGuard(&mount_dir);
    let out = Command::new("/usr/bin/hdiutil")
        .args([
            std::ffi::OsStr::new("attach"),
            dmg_path.as_os_str(),
            std::ffi::OsStr::new("-mountpoint"),
            mount_dir.as_os_str(),
            std::ffi::OsStr::new("-nobrowse"),
            std::ffi::OsStr::new("-readonly"),
            std::ffi::OsStr::new("-noautoopen"),
            std::ffi::OsStr::new("-quiet"),
        ])
        .output()
        .context("invoke hdiutil attach on downloaded DMG")?;
    if !out.status.success() {
        bail!(
            "failed to mount downloaded update DMG: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let is_valid_app = |p: &Path| {
        p.extension().and_then(|e| e.to_str()) == Some("app")
            && p.join("Contents/MacOS/snaildock").is_file()
    };
    let direct = mount_dir.join("SnailDock.app");
    let mounted_app = if is_valid_app(&direct) {
        direct
    } else {
        std::fs::read_dir(&mount_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| !e.file_type().is_ok_and(|t| t.is_symlink()))
            .map(|e| e.path())
            .find(|p| is_valid_app(p))
            .ok_or_else(|| anyhow::anyhow!("mounted DMG did not contain a valid SnailDock.app"))?
    };

    let dst_app = stage_dir.join(
        mounted_app
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("SnailDock.app")),
    );
    let copy_ok = Command::new("/usr/bin/ditto")
        .args([mounted_app.as_os_str(), dst_app.as_os_str()])
        .status()
        .context("copy SnailDock.app out of mounted DMG")?
        .success();
    if !copy_ok {
        bail!("failed to copy SnailDock.app from mounted update DMG");
    }
    Ok(())
}

pub fn download_and_stage_remote_update_verified(
    url: &str,
    expected_sha256: Option<&str>,
    expected_version: Option<&str>,
    use_github_api_auth: bool,
) -> Result<PathBuf> {
    download_and_stage_remote_update_verified_with_options(
        url,
        expected_sha256,
        expected_version,
        use_github_api_auth,
        &UpdateProxy::System,
        |_, _| {},
    )
}

pub fn download_and_stage_remote_update_verified_with_options(
    url: &str,
    expected_sha256: Option<&str>,
    expected_version: Option<&str>,
    use_github_api_auth: bool,
    proxy: &UpdateProxy,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<PathBuf> {
    let exp = validate_sha256_hex(expected_sha256)?;
    ensure_https(url, "更新包下载地址必须使用 HTTPS：")?;
    let base = snaildock_platform::app_data_dir().join("updates");
    let seq = STAGING_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let dl_dir = base.join("download");
    let stage_dir = base.join(format!(
        "staging-{}-{}-{seq}",
        &exp[..8],
        std::process::id()
    ));
    std::fs::create_dir_all(&dl_dir)?;
    std::fs::create_dir_all(&stage_dir)?;

    let res: Result<PathBuf> = (|| {
        let url_kind = UpdateArchiveKind::from_url(url);
        let cached_arc = |k: UpdateArchiveKind| {
            dl_dir.join(format!("SnailDock-update-{}.{}", &exp[..12], k.ext()))
        };
        let legacy_arc = |k: UpdateArchiveKind| {
            dl_dir.join(format!("SnailDock-update.{}", k.ext()))
        };

        // Fast-path: reuse a verified local archive whose SHA-256 already matches `exp` so we
        // never waste bandwidth re-downloading an identical release bundle.
        let all_kinds = [
            url_kind,
            UpdateArchiveKind::Dmg,
            UpdateArchiveKind::Zip,
            UpdateArchiveKind::TarGz,
        ];
        let mut verified_cache: Option<(PathBuf, UpdateArchiveKind)> = None;
        for is_legacy in [false, true] {
            for k in all_kinds {
                let cand = if is_legacy {
                    legacy_arc(k)
                } else {
                    cached_arc(k)
                };
                if cand.is_file()
                    && sha256_file_hex(&cand).is_ok_and(|h| h.eq_ignore_ascii_case(&exp))
                {
                    let sz = std::fs::metadata(&cand).map(|m| m.len()).unwrap_or(0);
                    on_progress(sz, (sz > 0).then_some(sz));
                    verified_cache = Some((cand, k));
                    break;
                }
            }
            if verified_cache.is_some() {
                break;
            }
        }

        let (arc, kind) = if let Some((cached, k)) = verified_cache {
            (cached, k)
        } else {
            let eff = if use_github_api_auth {
                let Some(tok) = resolve_github_token() else {
                    bail!("缺少 GitHub 访问凭据，请运行 `gh auth login` 或设置 SNAILDOCK_GITHUB_TOKEN");
                };
                let r = github_get(
                    &http_client(15, false, proxy)?,
                    url,
                    "application/octet-stream",
                    Some(&tok),
                )?;
                let loc = redirect_loc(
                    &r,
                    "GitHub Release API 未返回资产重定向链接（请确认 Release 资产存在且 Token 含 repo 权限）",
                )?;
                ensure_https(&loc, "GitHub Release 重定向目标非 HTTPS：")?;
                loc
            } else {
                url.to_string()
            };

            let eff_kind = if url_kind != UpdateArchiveKind::Zip {
                url_kind
            } else {
                UpdateArchiveKind::from_url(&eff)
            };
            let final_arc = cached_arc(eff_kind);
            let part_arc = dl_dir.join(format!(
                "SnailDock-update-{}-{}-{}-{seq}.part",
                &exp[..12],
                std::process::id(),
                monotonic_ms()
            ));
            // Use 20s connect timeout + TCP keepalive + generous 10-minute total timeout for
            // release bundles so slow links finish without prematurely aborting.
            let dl_client = http_client_with_options(20, Some(600), true, proxy)?;
            let mut r = http_get_ok_with_client(
                &dl_client,
                &eff,
                &format!("download update archive from {url}"),
                &format!("failed to download update archive from {url}"),
            )?;
            let total = r.content_length();
            on_progress(0, total);
            let stream_res: Result<String> = (|| {
                let (mut f, mut h, mut buf) = (
                    std::fs::File::create(&part_arc)?,
                    Sha256::new(),
                    [0u8; 64 * 1024],
                );
                let mut downloaded = 0u64;
                loop {
                    let n = r.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    f.write_all(&buf[..n])?;
                    h.update(&buf[..n]);
                    downloaded = downloaded.saturating_add(n as u64);
                    on_progress(downloaded, total);
                }
                f.flush()?;
                Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
            })();
            let act = match stream_res {
                Ok(act) => act,
                Err(err) => {
                    let _ = std::fs::remove_file(&part_arc);
                    return Err(err);
                }
            };
            if !act.eq_ignore_ascii_case(&exp) {
                let _ = std::fs::remove_file(&part_arc);
                bail!("SHA-256 mismatch: expected {exp}, got {act}");
            }
            if let Err(err) = std::fs::rename(&part_arc, &final_arc) {
                let _ = std::fs::remove_file(&part_arc);
                return Err(err).context("commit verified update archive");
            }
            (final_arc, eff_kind)
        };

        cleanup_stale_update_entries(&base, &dl_dir, &arc, &stage_dir);

        let actual_kind = UpdateArchiveKind::detect_file(&arc, kind);
        match actual_kind {
            UpdateArchiveKind::Dmg => {
                extract_dmg_to_stage_dir(&arc, &stage_dir)?;
            }
            UpdateArchiveKind::TarGz => {
                let ok = Command::new("/usr/bin/tar")
                    .args([
                        std::ffi::OsStr::new("-xzf"),
                        arc.as_os_str(),
                        std::ffi::OsStr::new("-C"),
                        stage_dir.as_os_str(),
                    ])
                    .status()?
                    .success();
                if !ok {
                    bail!("failed to extract downloaded update tar.gz archive");
                }
            }
            UpdateArchiveKind::Zip => {
                let ok = Command::new("/usr/bin/ditto")
                    .args([
                        std::ffi::OsStr::new("-xk"),
                        arc.as_os_str(),
                        stage_dir.as_os_str(),
                    ])
                    .status()?
                    .success();
                if !ok {
                    bail!("failed to extract downloaded update zip archive");
                }
            }
        }

        let direct = stage_dir.join("SnailDock.app");
        let is_app = |p: &Path| {
            p.extension().and_then(|e| e.to_str()) == Some("app")
                && p.join("Contents/MacOS/snaildock").is_file()
        };
        let app = if direct.join("Contents/MacOS/snaildock").is_file() {
            direct
        } else {
            std::fs::read_dir(&stage_dir)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .find(|p| is_app(p))
                .ok_or_else(|| anyhow::anyhow!("extracted archive did not contain a valid .app"))?
        };
        verify_app_bundle(&app, expected_version, true)?;
        Ok(app)
    })();

    if let Err(e) = res {
        let _ = std::fs::remove_dir_all(&stage_dir);
        return Err(e);
    }
    res
}

/// Verify an Ed25519-signed `ReleaseManifestV2` (`latest-v2.json` + `latest-v2.json.sig`) and
/// convert it into an [`AvailableHotUpdate`] with graded tier classification (`WorkerAndDaemon` vs
/// `ShellRequired`) while preserving the exact publisher-signed bytes & signature.
pub fn parse_release_manifest_v2_verified(
    manifest_bytes: &[u8],
    sig_b64: &str,
    source_label: &str,
    current_version: &str,
) -> Result<AvailableHotUpdate> {
    verify_manifest_with_trusted_keys(manifest_bytes, sig_b64)?;
    let m: ReleaseManifestV2 =
        serde_json::from_slice(manifest_bytes).context("parse ReleaseManifestV2 JSON")?;
    let cur_p = snaildock_terminal::MUX_PROTOCOL_VERSION;
    if m.min_muxd_protocol > cur_p {
        bail!(
            "update v{} requires muxd protocol v{}, current client is v{cur_p}",
            m.version,
            m.min_muxd_protocol
        );
    }
    if !m.arch.trim().is_empty() {
        validate_manifest_arch(Some(&m.arch))?;
    }
    let tier = m.effective_tier_for_shell(current_version, SHELL_ABI_VERSION);
    let primary_art = m
        .artifacts
        .shell_app
        .as_ref()
        .or(m.artifacts.ui_worker.as_ref());
    let primary_sha = primary_art
        .map(|a| validate_sha256_hex(Some(a.sha256.as_str())))
        .transpose()?;
    let primary_url = primary_art.map(|a| a.url.clone());
    if let Some(ref u) = primary_url {
        ensure_https(u.as_str(), "ReleaseManifestV2 artifact URL must use HTTPS: ")?;
    }
    Ok(AvailableHotUpdate {
        is_newer: compare_semver(&m.version, current_version) == Ordering::Greater,
        version: m.version.clone(),
        current_version: current_version.to_string(),
        source_label: source_label.to_string(),
        download_url: primary_url,
        sha256: primary_sha,
        notes: m.notes.clone(),
        commit_sha: m.commit_sha.clone(),
        published_at: m.published_at.clone(),
        auto_install_eligible: true,
        manifest_v2: Some(m),
        manifest_v2_raw_bytes: Some(manifest_bytes.to_vec()),
        manifest_v2_sig: Some(sig_b64.trim().to_string()),
        update_tier: Some(tier),
        ..Default::default()
    })
}

/// Extract Tier 2 (`snaildock-ui-worker`) and Tier 3 (`snaildock-cored`, `snaildock-muxd`) helper
/// binaries and `.app` bundle from a verified staged `.app` into an immutable `ReleaseSlotStore`
/// directory (`<data_dir>/releases/<ver>-<hash12>/`).
///
/// When `signed_manifest` (`latest-v2.json` raw bytes + `.sig`) is provided, the publisher's exact
/// Ed25519 manifest, digests, `shell_abi_version`, `min_shell_version`, and `update_tier` are
/// verified directly without local re-signing. Local dev re-signing is ONLY permitted when
/// `allow_dev_resign` is true AND either `cfg!(debug_assertions)` or `SNAILDOCK_ALLOW_DEV_LOCAL_UPDATE=1`.
pub fn stage_immutable_release_slot_with_signed_manifest(
    data_dir: &Path,
    app_path: &Path,
    version: &str,
    signed_manifest: Option<(&[u8], &str)>,
    allow_dev_resign: bool,
) -> Result<(String, PathBuf, ReleaseManifestV2)> {
    let contents = app_path.join("Contents");
    let worker_src = contents.join("Helpers/snaildock-ui-worker");
    if !worker_src.is_file() {
        bail!(
            "staged app {} missing Tier 2 helper Contents/Helpers/snaildock-ui-worker",
            app_path.display()
        );
    }
    let cored_src = contents.join("Helpers/SnailDockCored.app/Contents/MacOS/snaildock-cored");
    let muxd_src = contents.join("Helpers/SnailDockMuxd.app/Contents/MacOS/snaildock-muxd");
    let shell_exe = contents.join("MacOS/snaildock");
    let store = ReleaseSlotStore::new(data_dir);

    // 1. Official publisher-signed manifest passed from remote release check.
    if let Some((manifest_bytes, sig_b64)) = signed_manifest {
        return store.stage_verified_slot_with_app(
            manifest_bytes,
            sig_b64,
            Some(worker_src.as_path()),
            cored_src.is_file().then_some(cored_src.as_path()),
            muxd_src.is_file().then_some(muxd_src.as_path()),
            shell_exe.is_file().then_some(app_path),
        );
    }

    // 2. Sibling Ed25519-signed `latest-v2.json` + `latest-v2.json.sig` next to staged `.app` (e.g. dist/).
    if let Some(parent) = app_path.parent() {
        let sib_m = parent.join("latest-v2.json");
        let sib_s = parent.join("latest-v2.json.sig");
        if sib_m.is_file() && sib_s.is_file() {
            let mbytes = std::fs::read(&sib_m)
                .with_context(|| format!("read sibling manifest {}", sib_m.display()))?;
            let sig = std::fs::read_to_string(&sib_s)
                .with_context(|| format!("read sibling signature {}", sib_s.display()))?;
            return store.stage_verified_slot_with_app(
                &mbytes,
                &sig,
                Some(worker_src.as_path()),
                cored_src.is_file().then_some(cored_src.as_path()),
                muxd_src.is_file().then_some(muxd_src.as_path()),
                shell_exe.is_file().then_some(app_path),
            );
        }
    }

    // 3. Explicit local-dev fallback ONLY when permitted (never allowed to forge publisher trust
    // for remote releases in production builds).
    if !allow_dev_resign || (!cfg!(debug_assertions) && !is_dev_local_update_enabled()) {
        bail!(
            "missing publisher-signed latest-v2.json + latest-v2.json.sig for v{version}; refusing to locally fabricate a dev Ed25519 signature"
        );
    }

    let mk_ref = |p: &Path| -> Result<ReleaseArtifactRef> {
        let sha256 = sha256_file_hex(p)?;
        let size_bytes = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        Ok(ReleaseArtifactRef {
            url: format!("file://{}", p.display()),
            sha256,
            size_bytes,
        })
    };

    let manifest = ReleaseManifestV2 {
        schema_version: 2,
        version: version.to_string(),
        shell_abi_version: SHELL_ABI_VERSION,
        min_shell_version: "0.1.0".to_string(),
        min_muxd_protocol: snaildock_terminal::MUX_PROTOCOL_VERSION,
        update_tier: UpdateTier::WorkerAndDaemon,
        arch: host_release_arch().to_string(),
        commit_sha: None,
        published_at: None,
        notes: None,
        artifacts: ReleaseArtifactsV2 {
            ui_worker: Some(mk_ref(&worker_src)?),
            cored: cored_src.is_file().then(|| mk_ref(&cored_src)).transpose()?,
            muxd: muxd_src.is_file().then(|| mk_ref(&muxd_src)).transpose()?,
            shell_app: shell_exe.is_file().then(|| mk_ref(&shell_exe)).transpose()?,
        },
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    let sig_b64 = sign_bytes_ed25519_dev(&manifest_bytes);

    store.stage_verified_slot_with_app(
        &manifest_bytes,
        &sig_b64,
        Some(worker_src.as_path()),
        cored_src.is_file().then_some(cored_src.as_path()),
        muxd_src.is_file().then_some(muxd_src.as_path()),
        shell_exe.is_file().then_some(app_path),
    )
}

pub fn stage_immutable_release_slot_from_app(
    data_dir: &Path,
    app_path: &Path,
    version: &str,
) -> Result<(String, PathBuf, ReleaseManifestV2)> {
    stage_immutable_release_slot_with_signed_manifest(data_dir, app_path, version, None, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(v: &str, is_newer: bool, local: bool) -> AvailableHotUpdate {
        AvailableHotUpdate {
            version: v.into(),
            current_version: "0.1.0".into(),
            source_label: "src".into(),
            download_url: Some("https://example.com/a.zip".into()),
            is_newer,
            is_local_dev_source: local,
            auto_install_eligible: !local,
            ..Default::default()
        }
    }

    fn with_env(pairs: &[(&str, &str)], f: impl FnOnce()) {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev: Vec<_> = pairs
            .iter()
            .map(|(k, _)| (*k, std::env::var_os(k)))
            .collect();
        unsafe {
            pairs.iter().for_each(|(k, v)| std::env::set_var(k, v));
        }
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        unsafe {
            for (k, v) in prev {
                if let Some(val) = v {
                    std::env::set_var(k, val);
                } else {
                    std::env::remove_var(k);
                }
            }
        }
        if let Err(payload) = res {
            std::panic::resume_unwind(payload);
        }
    }

    fn serve_http(resps: Vec<&str>) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let owned: Vec<String> = resps
            .into_iter()
            .map(|r| r.replace("{ADDR}", &addr.to_string()))
            .collect();
        let h = std::thread::spawn(move || {
            for r in owned {
                let (mut s, _) = l.accept().unwrap();
                let _ = s.read(&mut [0u8; 1024]);
                let _ = s.write_all(r.as_bytes());
            }
        });
        (addr, h)
    }

    #[test]
    fn semver_sha256_arch_manifest_precedence_and_fast_fail_guards() {
        for (a, b, e) in [
            ("0.1.2", "0.1.1", Ordering::Greater),
            ("v0.2.0-rc1+b2", "0.1.4", Ordering::Greater),
            ("1.0", "1.0.0", Ordering::Equal),
            ("0.1.0", "0.1.1", Ordering::Less),
        ] {
            assert_eq!(compare_semver(a, b), e);
        }
        let (su, sl) = ("A".repeat(64), "a".repeat(64));
        assert_eq!(validate_sha256_hex(Some(&su)).unwrap(), sl);
        for bad in [None, Some(""), Some("deadbeef"), Some(&"z".repeat(64))] {
            assert!(validate_sha256_hex(bad).is_err());
        }
        let arch = validate_manifest_arch;
        assert!(
            arch(None).is_ok()
                && arch(Some(host_release_arch())).is_ok()
                && arch(Some("universal2")).is_ok()
                && arch(Some("mips64")).is_err()
        );

        let (sel, s) = (select_preferred_hot_update, |v, n, l| Some(mk(v, n, l)));
        assert!(sel(None, None).is_none());
        for (l, r, e) in [
            (s("0.1.1", true, true), None, "0.1.1"),
            (None, s("0.1.2", true, false), "0.1.2"),
            (s("0.1.0", false, true), s("0.1.4", true, false), "0.1.4"),
            (s("0.1.4", true, true), s("0.1.0", false, false), "0.1.4"),
            (s("0.1.3", true, true), s("0.1.4", true, false), "0.1.4"),
        ] {
            assert_eq!(sel(l, r).unwrap().version, e);
        }
        if env_nonempty("SNAILDOCK_UPDATE_REPO").is_none() {
            assert_eq!(resolved_update_repo(Some(" custom/repo ")), "custom/repo");
            assert_eq!(resolved_update_repo(None), DEFAULT_GITHUB_UPDATE_REPO);
        }

        let (gh, dl, pm) = (
            build_update_from_github_release,
            download_and_stage_remote_update_verified,
            parse_remote_update_manifest_bytes,
        );
        let rel: GitHubReleasePayload = serde_json::from_str(r#"{"tag_name":"v0.1.4","body":"Body","published_at":"2026-12-17T10:00:00Z","assets":[{"name":"SnailDock-macos-arm64.zip","url":"https://api.github.com/assets/102","browser_download_url":"https://github.com/r/SnailDock-macos-arm64.zip"}]}"#).unwrap();
        let m = UpdateManifest {
            version: "0.1.4".into(),
            url: "https://github.com/r/fallback.zip".into(),
            asset_name: Some("SnailDock-macos-arm64.zip".into()),
            sha256: Some(sl.clone()),
            notes: None,
            min_muxd_protocol: Some(1),
            commit_sha: Some("abc".into()),
            arch: Some("universal2".into()),
            published_at: None,
        };
        let pu = gh("o/r", &rel, Some(m.clone()), "0.1.0", true).unwrap();
        assert!(pu.is_newer && pu.download_auth_required && pu.auto_install_eligible);
        assert_eq!(
            pu.download_url.as_deref(),
            Some("https://api.github.com/assets/102")
        );
        assert_eq!(pu.notes.as_deref(), Some("Body"));
        let pb = gh("o/r", &rel, Some(m.clone()), "0.1.0", false).unwrap();
        assert!(!pb.download_auth_required && pb.download_url.unwrap().contains("github.com/r/"));

        let mut unm = m.clone();
        unm.asset_name = Some("other.pkg".into());
        let er = GitHubReleasePayload {
            tag_name: "v0.1.4".into(),
            body: None,
            published_at: None,
            assets: vec![],
        };
        let fb = gh("o/r", &er, Some(unm.clone()), "0.1.0", false).unwrap();
        assert_eq!(
            fb.download_url.as_deref(),
            Some("https://github.com/r/fallback.zip")
        );
        unm.url = "http://insecure/a.zip".into();
        let mut bp = m.clone();
        bp.min_muxd_protocol = Some(snaildock_terminal::MUX_PROTOCOL_VERSION + 1);
        assert!(gh("o/r", &er, Some(unm), "0.1.0", false).is_err());
        assert!(gh("o/r", &rel, None, "0.1.0", true).is_err());
        assert!(gh("o/r", &rel, Some(bp), "0.1.0", true).is_err());

        assert!(
            pm(
                &serde_json::to_vec(&m).unwrap(),
                "https://e/l.json",
                "0.1.0"
            )
            .unwrap()
            .is_newer
        );
        for bad in [
            r#"{"version":"1.0.0","url":"http://bad"}"#,
            r#"{"version":"1.0.0","url":"https://ok/a.zip"}"#,
        ] {
            assert!(pm(bad.as_bytes(), "https://e/l.json", "0.1.0").is_err());
        }
        assert!(fetch_github_latest_release("no-slash").is_err());
        assert!(fetch_github_latest_release("owner/repo/extra").is_err());
        assert!(fetch_github_latest_release("owner/repo?foo=bar").is_err());
        assert!(fetch_github_latest_release("../evil").is_err());
        assert!(
            fetch_remote_update_manifest(" ").is_err()
                && fetch_remote_update_manifest("http://bad").is_err()
        );
        assert!(dl("https://e/a.zip", None, None, false).is_err());
        assert!(dl("http://e/a.zip", Some(&sl), None, false).is_err());

        let ev = [
            ("SNAILDOCK_GITHUB_TOKEN", "ghp_unit"),
            ("SNAILDOCK_UPDATE_MANIFEST_URL", "http://bad"),
        ];
        with_env(&ev, || {
            assert_eq!(resolve_github_token().as_deref(), Some("ghp_unit"));
            assert!(check_remote_hot_update(Some("o/r")).is_err());
        });
    }

    #[test]
    fn local_dev_staging_bundle_discovery_and_multi_candidate_ranking() {
        let tmp = std::env::temp_dir().join(format!("snaildock-dev-upd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let bid = snaildock_platform::EXPECTED_BUNDLE_IDENTIFIER;
        for (sub, ver) in [("p1", "8.0.0"), ("p2", "9.9.9")] {
            let app = tmp.join(sub).join("dist/SnailDock.app");
            std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
            let plist = format!(
                "<plist><dict><key>CFBundleIdentifier</key><string>{bid}</string><key>CFBundleShortVersionString</key><string>{ver}</string></dict></plist>"
            );
            std::fs::write(app.join("Contents/Info.plist"), plist).unwrap();
            for b in ["snaildock", "snaildock-muxd", "snaildock-hook"] {
                std::fs::write(app.join("Contents/MacOS").join(b), "#!/bin/sh\n").unwrap();
            }
        }
        let paths: Vec<String> = ["p1", "p2"]
            .iter()
            .map(|s| tmp.join(s).to_string_lossy().into())
            .collect();
        if !is_dev_local_update_enabled() {
            assert!(discover_local_staging_app(&paths).is_none());
        }
        let c = discover_local_dev_staging_app_impl(&paths, false).unwrap();
        let got = (
            c.version.as_str(),
            c.is_local_dev_source,
            c.auto_install_eligible,
        );
        assert_eq!(got, ("9.9.9", true, false));
        let _ = std::fs::remove_dir_all(&tmp);

        let fa = fetch_github_api_asset_bytes;
        let (addr, srv) = serve_http(vec![
            "HTTP/1.1 302 Found\r\nLocation: http://{ADDR}/dl\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 302 Found\r\nLocation: https://127.0.0.1:1/dead\r\nContent-Length: 0\r\n\r\n",
        ]);
        let base = format!("http://{addr}/asset");
        // Non-HTTPS redirect must be rejected by HTTPS-downgrade guard.
        assert!(fa(&base, Some("tok")).is_err());
        assert!(fa(&base, None).is_err());

        let (a2, srv2) = serve_http(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\ndirect-ok",
        ]);
        assert_eq!(
            fa(&format!("http://{a2}/direct"), Some("tok")).unwrap(),
            b"direct-ok"
        );
        assert!(fa("http://127.0.0.1:1/dead", None).is_err());
        let _ = (srv.join(), srv2.join());

        let (sha, dl) = ("a".repeat(64), download_and_stage_remote_update_verified);
        assert!(fetch_remote_update_manifest("https://127.0.0.1:1/latest.json").is_err());
        assert!(dl(
            "https://127.0.0.1:1/u.tar.gz",
            Some(&sha),
            Some("9.9.9"),
            false
        )
        .is_err());
        with_env(&[("SNAILDOCK_GITHUB_TOKEN", "ghp_mock")], || {
            assert!(dl("https://127.0.0.1:1/asset", Some(&sha), None, true).is_err());
        });

        // Verify UpdateProxy mapping from ProxyConfig modes.
        let mut pcfg = ProxyConfig::default();
        assert_eq!(UpdateProxy::from_config(&pcfg), UpdateProxy::System);
        pcfg.mode = ProxyMode::Off;
        assert_eq!(UpdateProxy::from_config(&pcfg), UpdateProxy::Off);
        pcfg.mode = ProxyMode::Custom;
        pcfg.custom_url = "  http://127.0.0.1:7890  ".into();
        assert_eq!(
            UpdateProxy::from_config(&pcfg),
            UpdateProxy::Custom("http://127.0.0.1:7890".into())
        );
        pcfg.custom_url = "   ".into();
        assert_eq!(UpdateProxy::from_config(&pcfg), UpdateProxy::System);
    }

    #[test]
    fn release_manifest_v2_verification_and_publisher_signed_slot_staging() {
        let dir = std::env::temp_dir().join(format!("snaildock-v2-stage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data_dir = dir.join("data");
        let app = dir.join("dist/SnailDock.app");
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::create_dir_all(app.join("Contents/Helpers/SnailDockCored.app/Contents/MacOS"))
            .unwrap();
        std::fs::create_dir_all(app.join("Contents/Helpers/SnailDockMuxd.app/Contents/MacOS"))
            .unwrap();
        let shell_bin = app.join("Contents/MacOS/snaildock");
        let worker_bin = app.join("Contents/Helpers/snaildock-ui-worker");
        let cored_bin = app.join("Contents/Helpers/SnailDockCored.app/Contents/MacOS/snaildock-cored");
        let muxd_bin = app.join("Contents/Helpers/SnailDockMuxd.app/Contents/MacOS/snaildock-muxd");
        std::fs::write(&shell_bin, b"shell-v099").unwrap();
        std::fs::write(&worker_bin, b"worker-v099").unwrap();
        std::fs::write(&cored_bin, b"cored-v099").unwrap();
        std::fs::write(&muxd_bin, b"muxd-v099").unwrap();

        let mk_ref = |name: &str, p: &Path| snaildock_domain::ReleaseArtifactRef {
            url: format!("https://example.invalid/{name}"),
            sha256: sha256_file_hex(p).unwrap(),
            size_bytes: std::fs::metadata(p).unwrap().len(),
        };
        let manifest = ReleaseManifestV2 {
            schema_version: 2,
            version: "0.9.9".into(),
            shell_abi_version: SHELL_ABI_VERSION + 1,
            min_shell_version: "0.1.0".into(),
            min_muxd_protocol: 1,
            update_tier: snaildock_domain::UpdateTier::ShellRequired,
            arch: host_release_arch().into(),
            commit_sha: Some("abcdef1".into()),
            published_at: Some("2026-12-23T00:00:00Z".into()),
            notes: Some("v2 signed release".into()),
            artifacts: snaildock_domain::ReleaseArtifactsV2 {
                ui_worker: Some(mk_ref("worker", &worker_bin)),
                cored: Some(mk_ref("cored", &cored_bin)),
                muxd: Some(mk_ref("muxd", &muxd_bin)),
                shell_app: Some(snaildock_domain::ReleaseArtifactRef {
                    url: "https://example.invalid/SnailDock-macos-arm64.zip".into(),
                    sha256: "a".repeat(64),
                    size_bytes: 1234,
                }),
            },
        };
        let mbytes = serde_json::to_vec_pretty(&manifest).unwrap();
        let sig = sign_bytes_ed25519_dev(&mbytes);

        // 1. Valid publisher-signed latest-v2.json parses, keeps raw bytes + sig, prefers shell_app,
        //    and preserves ShellRequired grading.
        let upd =
            parse_release_manifest_v2_verified(&mbytes, &sig, "https://example.invalid/latest-v2.json", "0.1.0")
                .unwrap();
        assert!(upd.is_newer);
        assert_eq!(upd.update_tier, Some(snaildock_domain::UpdateTier::ShellRequired));
        assert_eq!(
            upd.download_url.as_deref(),
            Some("https://example.invalid/SnailDock-macos-arm64.zip")
        );
        assert_eq!(upd.manifest_v2_raw_bytes.as_deref(), Some(mbytes.as_slice()));
        assert_eq!(upd.manifest_v2_sig.as_deref(), Some(sig.as_str()));

        // 2. Tampered latest-v2.json MUST fail signature verification (never silently accepted).
        let mut tampered = mbytes.clone();
        tampered[2] ^= 0x01;
        assert!(
            parse_release_manifest_v2_verified(&tampered, &sig, "test", "0.1.0").is_err()
        );

        // 3. Remote staging without signed manifest MUST refuse local dev re-signing (`allow_dev_resign = false`).
        assert!(stage_immutable_release_slot_with_signed_manifest(
            &data_dir, &app, "0.9.9", None, false
        )
        .is_err());

        // 4. Staging with publisher-signed manifest verifies all helper digests + copies SnailDock.app atomically.
        let (_slot, slot_dir, parsed) = stage_immutable_release_slot_with_signed_manifest(
            &data_dir,
            &app,
            "0.9.9",
            Some((&mbytes, &sig)),
            false,
        )
        .unwrap();
        assert_eq!(parsed.version, "0.9.9");
        assert!(slot_dir.join("snaildock-ui-worker").is_file());
        assert!(slot_dir.join("snaildock-cored").is_file());
        assert!(slot_dir.join("snaildock-muxd").is_file());
        assert!(slot_dir.join("SnailDock.app/Contents/MacOS/snaildock").is_file());
        ReleaseSlotStore::new(&data_dir)
            .verify_slot_integrity(&slot_dir)
            .unwrap();

        // 5. Altered helper binary inside extracted .app MUST be rejected against publisher digest!
        std::fs::write(&worker_bin, b"evil-altered-worker").unwrap();
        assert!(stage_immutable_release_slot_with_signed_manifest(
            &data_dir,
            &app,
            "0.9.9",
            Some((&mbytes, &sig)),
            false,
        )
        .is_err());

        // 6. Single-DMG release notes with embedded Ed25519-signed manifest comment parse cleanly,
        //    strip the invisible comment from user-facing notes, resolve the `.dmg` asset URL,
        //    and reject tampered signatures without downgrading.
        let mbytes_v2 = serde_json::to_vec_pretty(&manifest).unwrap();
        let sig_v2 = sign_bytes_ed25519_dev(&mbytes_v2);
        let b64_v2 = base64::engine::general_purpose::STANDARD.encode(&mbytes_v2);
        let body_with_embed = format!(
            "Release notes for v0.9.9\n\n<!-- snaildock-manifest-v2:base64={b64_v2}:sig={sig_v2} -->\n"
        );
        let (extracted, cleaned_notes) =
            extract_embedded_manifest_v2_from_release_body(Some(&body_with_embed)).unwrap();
        let (ext_bytes, ext_sig) = extracted.unwrap();
        assert_eq!(ext_bytes, mbytes_v2);
        assert_eq!(ext_sig, sig_v2);
        assert_eq!(cleaned_notes.as_deref(), Some("Release notes for v0.9.9"));

        let dmg_rel = GitHubReleasePayload {
            tag_name: "v0.9.9".into(),
            body: cleaned_notes,
            published_at: Some("2026-12-25T00:00:00Z".into()),
            assets: vec![GitHubReleaseAsset {
                name: "SnailDock-macos-arm64.dmg".into(),
                url: "https://api.github.com/assets/999".into(),
                browser_download_url: "https://github.com/r/SnailDock-macos-arm64.dmg".into(),
            }],
        };
        let mut dmg_manifest = manifest.clone();
        dmg_manifest.notes = None;
        dmg_manifest.artifacts.shell_app = Some(snaildock_domain::ReleaseArtifactRef {
            url: "https://github.com/r/SnailDock-macos-arm64.dmg".into(),
            sha256: "b".repeat(64),
            size_bytes: 5678,
        });
        let dmg_mbytes = serde_json::to_vec_pretty(&dmg_manifest).unwrap();
        let dmg_sig = sign_bytes_ed25519_dev(&dmg_mbytes);
        let dmg_upd =
            build_update_from_github_release_v2("o/r", &dmg_rel, &dmg_mbytes, &dmg_sig, "0.1.0", false)
                .unwrap();
        assert_eq!(
            dmg_upd.download_url.as_deref(),
            Some("https://github.com/r/SnailDock-macos-arm64.dmg")
        );
        assert_eq!(dmg_upd.notes.as_deref(), Some("Release notes for v0.9.9"));
        assert!(extract_embedded_manifest_v2_from_release_body(Some(
            "notes\n<!-- snaildock-manifest-v2:base64=bad!"
        ))
        .is_err());

        #[cfg(target_os = "macos")]
        {
            let dmg_src = dir.join("dmg_src");
            std::fs::create_dir_all(&dmg_src).unwrap();
            let _ = Command::new("/usr/bin/ditto")
                .args([app.as_os_str(), dmg_src.join("SnailDock.app").as_os_str()])
                .status()
                .unwrap();
            std::os::unix::fs::symlink("/Applications", dmg_src.join("Applications")).unwrap();
            let dmg_file = dir.join("SnailDock-test.dmg");
            let hdi_ok = Command::new("/usr/bin/hdiutil")
                .args([
                    std::ffi::OsStr::new("create"),
                    std::ffi::OsStr::new("-volname"),
                    std::ffi::OsStr::new("SnailDock"),
                    std::ffi::OsStr::new("-srcfolder"),
                    dmg_src.as_os_str(),
                    std::ffi::OsStr::new("-ov"),
                    std::ffi::OsStr::new("-format"),
                    std::ffi::OsStr::new("UDZO"),
                    dmg_file.as_os_str(),
                ])
                .output()
                .is_ok_and(|o| o.status.success());
            if hdi_ok {
                assert_eq!(
                    UpdateArchiveKind::detect_file(&dmg_file, UpdateArchiveKind::Zip),
                    UpdateArchiveKind::Dmg
                );
                let extract_dir = dir.join("dmg_extracted");
                std::fs::create_dir_all(&extract_dir).unwrap();
                extract_dmg_to_stage_dir(&dmg_file, &extract_dir).unwrap();
                assert!(extract_dir
                    .join("SnailDock.app/Contents/MacOS/snaildock")
                    .is_file());
                assert!(!extract_dir.join(".dmg-mount").exists());
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
