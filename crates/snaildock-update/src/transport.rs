use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use snaildock_domain::{ProxyConfig, ProxyMode};
use url::Url;
use zed_reqwest::blocking::{Client, Response};
use zed_reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_RANGE, ETAG, IF_RANGE, LOCATION, RANGE, RETRY_AFTER, USER_AGENT};
use zed_reqwest::redirect::Policy;
use zed_reqwest::Proxy;

use crate::contract::{encode_hex_lower, MAX_ARCHIVE_BYTES, MIN_EXTRA_FREE_SPACE_BYTES};
use crate::errors::{ErrorStage, UpdateError, UpdateErrorCode, UpdateResult};

pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_IDLE_READ_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_TOTAL_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub const SHORT_RETRY_DELAYS_SECS: [u64; 3] = [2, 5, 15];
pub const LONG_TERM_RETRY_DELAYS_SECS: [u64; 4] = [60, 300, 900, 3600];
const STREAM_BUF_SIZE: usize = 128 * 1024;
const MAX_REDIRECT_HOPS: usize = 5;
const GITHUB_API_HOST: &str = "api.github.com";
const SENTINEL_UNTRUSTED_RESUME_RESTART: &str = "__snaildock_untrusted_resume_restart__";

/// Sanitize a URL for safe display/logging: strips username, password, path, query parameters,
/// and fragment, returning ONLY `<scheme>://<host>[:<port>]` or `<redacted-url>` if malformed (R11).
pub fn redact_url_for_log(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "<empty-url>".into();
    }
    if let Ok(parsed) = Url::parse(trimmed) {
        if let Some(host) = parsed.host_str() {
            return match parsed.port() {
                Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                None => format!("{}://{host}", parsed.scheme()),
            };
        }
    }
    "<redacted-url>".into()
}

/// Compute short-term transient backoff (2s / 5s / 15s) with ±20% deterministic jitter, honoring
/// `Retry-After` (capped to 60s in short-retry loop; larger values bubble up to long-term scheduler; R11).
pub fn compute_short_retry_delay(
    attempt_idx: usize,
    retry_after_secs: Option<u64>,
    jitter_seed: u64,
) -> Duration {
    if let Some(ra) = retry_after_secs {
        return Duration::from_secs(ra.clamp(1, 60));
    }
    let base_secs = SHORT_RETRY_DELAYS_SECS
        .get(attempt_idx)
        .copied()
        .unwrap_or(*SHORT_RETRY_DELAYS_SECS.last().unwrap_or(&15));
    let base_ms = base_secs.saturating_mul(1000);
    // Mix seed across [-20%, +20%] of base_ms deterministically.
    let mixed = jitter_seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let pct_delta = ((mixed >> 32) % 401) as i64 - 200; // -200..=+200 permille (-20%..+20%)
    let jittered_ms = ((base_ms as i64) + ((base_ms as i64) * pct_delta) / 1000).max(100) as u64;
    Duration::from_millis(jittered_ms)
}

/// Compute long-term background retry schedule (1m / 5m / 15m / 60m), honoring larger `Retry-After`
/// up to 1 hour (Doc 07 §5.1, §5.2, R11).
pub fn compute_long_term_retry_delay_secs(
    consecutive_failures: u32,
    retry_after_secs: Option<u64>,
) -> u64 {
    let idx = (consecutive_failures.saturating_sub(1) as usize)
        .min(LONG_TERM_RETRY_DELAYS_SECS.len() - 1);
    let scheduled = LONG_TERM_RETRY_DELAYS_SECS[idx];
    match retry_after_secs {
        Some(ra) => ra.clamp(scheduled, 3600),
        None => scheduled,
    }
}

/// Cooperative cancellation token shared across download/prepare operations.
#[derive(Debug, Clone, Default)]
pub struct Cancellation {
    flag: Arc<AtomicBool>,
}

impl Cancellation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateProxy {
    #[default]
    System,
    Off,
    Custom(String),
}

impl UpdateProxy {
    /// Convert `ProxyConfig` without discarding an invalid custom proxy into `System` (R11).
    /// Call [`Self::validate`] before executing any network update check/download!
    pub fn from_config_unchecked(cfg: &ProxyConfig) -> Self {
        match cfg.mode {
            ProxyMode::System => Self::System,
            ProxyMode::Off => Self::Off,
            ProxyMode::Custom => Self::Custom(cfg.custom_url.trim().to_string()),
        }
    }

    /// Convert string mode + custom URL (from `UpdatePolicyDto`) without falling back empty/invalid
    /// `"custom"` to `System` (R11).
    pub fn from_mode_and_url(mode: &str, custom_url: &str) -> Self {
        match mode.trim().to_ascii_lowercase().as_str() {
            "off" => Self::Off,
            "custom" => Self::Custom(custom_url.trim().to_string()),
            _ => Self::System,
        }
    }

    /// Strictly validate proxy settings; never leaks raw URLs, credentials, or query parameters,
    /// and never alters system proxy configuration (R11).
    pub fn validate(&self) -> UpdateResult<()> {
        let Self::Custom(raw_val) = self else {
            return Ok(());
        };
        let raw = raw_val.trim();
        if raw.is_empty() {
            return Err(UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::ProxyInvalid,
                "custom proxy mode enabled but proxy URL is empty",
            ));
        }
        let parsed = Url::parse(raw).map_err(|_| {
            UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::ProxyInvalid,
                "invalid custom proxy URL syntax (redacted)",
            )
        })?;
        if !matches!(parsed.scheme(), "http" | "https" | "socks5" | "socks5h")
            || parsed.host_str().is_none()
        {
            return Err(UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::ProxyInvalid,
                format!(
                    "unsupported custom proxy scheme '{}' or missing host",
                    parsed.scheme()
                ),
            ));
        }
        Proxy::all(raw).map_err(|_| {
            UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::ProxyInvalid,
                "custom proxy configuration rejected by HTTP client (redacted)",
            )
        })?;
        Ok(())
    }

    pub fn from_config(cfg: &ProxyConfig) -> UpdateResult<Self> {
        let proxy = Self::from_config_unchecked(cfg);
        proxy.validate()?;
        Ok(proxy)
    }

    pub fn redacted_summary(&self) -> String {
        match self {
            Self::System => "system".into(),
            Self::Off => "off".into(),
            Self::Custom(u) => {
                if self.validate().is_ok() {
                    format!("custom({})", redact_url_for_log(u))
                } else {
                    "custom(<invalid>)".into()
                }
            }
        }
    }
}

/// Durable resume metadata persisted alongside `downloads/<archive_sha>.part`.
/// Explicitly excludes temporary CDN URLs and auth tokens (Doc 07 §5.2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadProgressMeta {
    pub archive_sha256: String,
    pub expected_size: u64,
    pub release_id: String,
    pub etag: Option<String>,
    pub downloaded_bytes: u64,
    pub updated_at_epoch: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub expected_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct HttpResponseMeta {
    pub status: u16,
    pub etag: Option<String>,
    pub location: Option<String>,
    pub content_range: Option<String>,
    pub retry_after_secs: Option<u64>,
}

#[derive(Debug)]
pub enum DownloadStreamEvent<'a> {
    Response(&'a HttpResponseMeta),
    Chunk(&'a [u8]),
}

/// Pluggable HTTP transport trait so every network & retry edge case (NET-01, NET-02) is testable.
pub trait HttpTransport: Send + Sync {
    fn get_bytes(
        &self,
        url: &str,
        accept: &str,
        bearer_token: Option<&str>,
        max_bytes: usize,
        cancel: &Cancellation,
    ) -> UpdateResult<(HttpResponseMeta, Vec<u8>)>;

    #[allow(clippy::too_many_arguments)]
    fn download_stream(
        &self,
        url: &str,
        accept: &str,
        bearer_token: Option<&str>,
        range_start: u64,
        if_range_etag: Option<&str>,
        cancel: &Cancellation,
        on_event: &mut dyn FnMut(DownloadStreamEvent<'_>) -> UpdateResult<()>,
    ) -> UpdateResult<HttpResponseMeta>;
}

pub struct ReqwestTransport {
    proxy: UpdateProxy,
    connect_timeout: Duration,
    idle_timeout: Duration,
    total_timeout: Duration,
    allow_loopback_http: bool,
}

impl ReqwestTransport {
    pub fn new(proxy: UpdateProxy) -> Self {
        Self {
            proxy,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_IDLE_READ_TIMEOUT,
            total_timeout: DEFAULT_TOTAL_DOWNLOAD_TIMEOUT,
            allow_loopback_http: false,
        }
    }

    pub fn with_timeouts(
        mut self,
        connect_timeout: Duration,
        idle_timeout: Duration,
        total_timeout: Duration,
    ) -> Self {
        self.connect_timeout = connect_timeout;
        self.idle_timeout = idle_timeout;
        self.total_timeout = total_timeout;
        self
    }

    /// Strictly for unit/integration tests targeting `http://127.0.0.1:<port>`.
    pub fn with_loopback_http_for_tests(mut self, allow: bool) -> Self {
        self.allow_loopback_http = allow;
        self
    }

    fn build_client(&self, timeout: Duration) -> UpdateResult<Client> {
        // Validate proxy upfront BEFORE constructing client or opening any network socket (0 requests on invalid proxy! R11).
        self.proxy.validate()?;
        let mut b = Client::builder()
            .connect_timeout(self.connect_timeout)
            // Note: verified against locked `zed-reqwest 0.12.15-zed`: `blocking::ClientBuilder::timeout`
            // wraps connect+headers AND each individual `Response::read(&mut buf)` call via `wait::timeout`,
            // acting as a true per-read idle stall timeout while `self.total_timeout` bounds total duration!
            .timeout(timeout)
            .redirect(Policy::none());
        match &self.proxy {
            UpdateProxy::System => {}
            UpdateProxy::Off => {
                b = b.no_proxy();
            }
            UpdateProxy::Custom(url) => {
                let p = Proxy::all(url.trim()).map_err(|_| {
                    UpdateError::new(
                        ErrorStage::Download,
                        UpdateErrorCode::ProxyInvalid,
                        "custom proxy configuration rejected by HTTP client (redacted)",
                    )
                })?;
                b = b.proxy(p);
            }
        }
        b.build().map_err(|_| {
            UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::NetworkError,
                "failed to build HTTP client",
            )
        })
    }

    fn validate_url(&self, raw: &str) -> UpdateResult<Url> {
        let parsed = Url::parse(raw).map_err(|_| {
            UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::NetworkError,
                "invalid update URL syntax (redacted)",
            )
        })?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::InvalidEnvelope,
                "URL containing userinfo credentials is forbidden",
            ));
        }
        let is_https = parsed.scheme() == "https";
        let is_loopback_test = self.allow_loopback_http
            && parsed.scheme() == "http"
            && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost"));
        if !is_https && !is_loopback_test {
            return Err(UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::InvalidEnvelope,
                format!("non-HTTPS update URL rejected: {}", parsed.scheme()),
            ));
        }
        Ok(parsed)
    }

    fn should_send_github_token(&self, url: &Url) -> bool {
        if url.scheme() == "https" && url.host_str() == Some(GITHUB_API_HOST) {
            return true;
        }
        self.allow_loopback_http
            && url.scheme() == "http"
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost"))
            && url.path().starts_with("/api/")
    }

    fn send_with_redirect_isolation(
        &self,
        initial_url: &str,
        accept: &str,
        bearer_token: Option<&str>,
        range_header: Option<&str>,
        if_range_header: Option<&str>,
        timeout: Duration,
        cancel: &Cancellation,
    ) -> UpdateResult<Response> {
        let client = self.build_client(timeout)?;
        let mut current_url = initial_url.to_string();
        for hop in 0..=MAX_REDIRECT_HOPS {
            if cancel.is_cancelled() {
                return Err(UpdateError::new(
                    ErrorStage::Download,
                    UpdateErrorCode::Cancelled,
                    "request cancelled",
                ));
            }
            let parsed = self.validate_url(&current_url)?;
            let mut req = client
                .get(parsed.as_str())
                .header(USER_AGENT, format!("SnailDock/{}", env!("CARGO_PKG_VERSION")))
                .header(ACCEPT, accept);

            // Token isolation (Doc 07 §5.1, §5.2): NEVER forward auth token to CDN / redirect target!
            if hop == 0 && self.should_send_github_token(&parsed) {
                if let Some(tok) = bearer_token.filter(|t| !t.trim().is_empty()) {
                    req = req.header(AUTHORIZATION, format!("Bearer {}", tok.trim()));
                }
                req = req.header("X-GitHub-Api-Version", "2022-11-28");
            }
            if let Some(r) = range_header {
                req = req.header(RANGE, r);
            }
            if let Some(ir) = if_range_header {
                req = req.header(IF_RANGE, ir);
            }

            let resp = req.send().map_err(classify_reqwest_error)?;
            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let loc = resp
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        UpdateError::new(
                            ErrorStage::Download,
                            UpdateErrorCode::ServerError,
                            format!("HTTP {status} redirect missing Location header"),
                        )
                    })?;
                let next = parsed.join(loc).map_err(|_| {
                    UpdateError::new(
                        ErrorStage::Download,
                        UpdateErrorCode::NetworkError,
                        "invalid redirect Location header (redacted)",
                    )
                })?;
                self.validate_url(next.as_str())?;
                current_url = next.to_string();
                continue;
            }
            return Ok(resp);
        }
        Err(UpdateError::new(
            ErrorStage::Download,
            UpdateErrorCode::NetworkError,
            format!("exceeded maximum redirect hops ({MAX_REDIRECT_HOPS})"),
        ))
    }
}

impl HttpTransport for ReqwestTransport {
    fn get_bytes(
        &self,
        url: &str,
        accept: &str,
        bearer_token: Option<&str>,
        max_bytes: usize,
        cancel: &Cancellation,
    ) -> UpdateResult<(HttpResponseMeta, Vec<u8>)> {
        let mut resp = self.send_with_redirect_isolation(
            url,
            accept,
            bearer_token,
            None,
            None,
            self.idle_timeout,
            cancel,
        )?;
        let meta = extract_response_meta(&resp);
        if !(200..300).contains(&meta.status) {
            return Err(classify_http_status(ErrorStage::Discover, &meta, url));
        }
        let mut out = Vec::new();
        let mut buf = [0u8; 32 * 1024];
        loop {
            if cancel.is_cancelled() {
                return Err(UpdateError::new(
                    ErrorStage::Discover,
                    UpdateErrorCode::Cancelled,
                    "metadata fetch cancelled",
                ));
            }
            let n = resp.read(&mut buf).map_err(|e| {
                let code = if is_io_timeout_error(&e) {
                    UpdateErrorCode::Timeout
                } else {
                    UpdateErrorCode::NetworkError
                };
                UpdateError::new(ErrorStage::Discover, code, "read HTTP response body failed")
            })?;
            if n == 0 {
                break;
            }
            if out.len().saturating_add(n) > max_bytes {
                return Err(UpdateError::new(
                    ErrorStage::Discover,
                    UpdateErrorCode::SizeLimitExceeded,
                    format!("metadata response exceeded limit of {max_bytes} bytes"),
                ));
            }
            out.extend_from_slice(&buf[..n]);
        }
        Ok((meta, out))
    }

    fn download_stream(
        &self,
        url: &str,
        accept: &str,
        bearer_token: Option<&str>,
        range_start: u64,
        if_range_etag: Option<&str>,
        cancel: &Cancellation,
        on_event: &mut dyn FnMut(DownloadStreamEvent<'_>) -> UpdateResult<()>,
    ) -> UpdateResult<HttpResponseMeta> {
        let range_hdr = (range_start > 0).then(|| format!("bytes={range_start}-"));
        let if_range = if range_start > 0 {
            if_range_etag.filter(|e| is_strong_etag(e))
        } else {
            None
        };
        let started = Instant::now();
        let mut resp = self.send_with_redirect_isolation(
            url,
            accept,
            bearer_token,
            range_hdr.as_deref(),
            if_range,
            self.idle_timeout,
            cancel,
        )?;
        let meta = extract_response_meta(&resp);
        if meta.status == 416 || meta.status == 200 || meta.status == 206 {
            on_event(DownloadStreamEvent::Response(&meta))?;
            if meta.status == 416 {
                return Ok(meta);
            }
        } else {
            return Err(classify_http_status(ErrorStage::Download, &meta, url));
        }

        let mut buf = vec![0u8; STREAM_BUF_SIZE];
        loop {
            if cancel.is_cancelled() {
                return Err(UpdateError::new(
                    ErrorStage::Download,
                    UpdateErrorCode::Cancelled,
                    "download cancelled",
                ));
            }
            if started.elapsed() > self.total_timeout {
                return Err(UpdateError::new(
                    ErrorStage::Download,
                    UpdateErrorCode::Timeout,
                    format!(
                        "download exceeded overall deadline ({:?})",
                        self.total_timeout
                    ),
                ));
            }
            let n = resp.read(&mut buf).map_err(|e| {
                let code = if is_io_timeout_error(&e) || started.elapsed() > self.total_timeout {
                    UpdateErrorCode::Timeout
                } else {
                    UpdateErrorCode::NetworkError
                };
                UpdateError::new(ErrorStage::Download, code, "streaming download read failed")
            })?;
            if started.elapsed() > self.total_timeout {
                return Err(UpdateError::new(
                    ErrorStage::Download,
                    UpdateErrorCode::Timeout,
                    format!(
                        "download exceeded overall deadline ({:?})",
                        self.total_timeout
                    ),
                ));
            }
            if n == 0 {
                break;
            }
            on_event(DownloadStreamEvent::Chunk(&buf[..n]))?;
        }
        Ok(meta)
    }
}

fn extract_response_meta(resp: &Response) -> HttpResponseMeta {
    let hdr = |name| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let retry_after_secs = hdr(RETRY_AFTER).and_then(|v| v.parse::<u64>().ok());
    HttpResponseMeta {
        status: resp.status().as_u16(),
        etag: hdr(ETAG),
        location: hdr(LOCATION),
        content_range: hdr(CONTENT_RANGE),
        retry_after_secs,
    }
}

pub fn classify_http_status(
    stage: ErrorStage,
    meta: &HttpResponseMeta,
    url: &str,
) -> UpdateError {
    let redacted_host = redact_url_for_log(url);
    let mut err = match meta.status {
        401 | 403 if meta.retry_after_secs.is_some() => UpdateError::new(
            stage,
            UpdateErrorCode::RateLimited,
            format!("HTTP {} rate limited for {redacted_host}", meta.status),
        ),
        401 | 403 => UpdateError::new(
            stage,
            UpdateErrorCode::AuthRequired,
            format!("HTTP {} authentication or permission required for {redacted_host}", meta.status),
        ),
        404 => UpdateError::new(
            stage,
            UpdateErrorCode::NotFound,
            format!("HTTP 404 release/asset not found on {redacted_host}"),
        ),
        429 => UpdateError::new(
            stage,
            UpdateErrorCode::RateLimited,
            format!("HTTP 429 too many requests on {redacted_host}"),
        ),
        500..=599 => UpdateError::new(
            stage,
            UpdateErrorCode::ServerError,
            format!("HTTP {} upstream server error on {redacted_host}", meta.status),
        ),
        other => UpdateError::new(
            stage,
            UpdateErrorCode::NetworkError,
            format!("unexpected HTTP status {other} on {redacted_host}"),
        ),
    };
    if let Some(ra) = meta.retry_after_secs {
        err = err.with_retry_after(ra.min(3600));
    }
    err
}

fn is_io_timeout_error(e: &std::io::Error) -> bool {
    if matches!(
        e.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ) {
        return true;
    }
    // `zed_reqwest::blocking::Response::read` wraps `wait::Waited::TimedOut` inside
    // `crate::error::decode(e).into_io()` (`ErrorKind::Other`). Walk the error chain!
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = cur {
        if let Some(req_err) = err.downcast_ref::<zed_reqwest::Error>() {
            if req_err.is_timeout() {
                return true;
            }
        }
        let msg = err.to_string().to_ascii_lowercase();
        if msg.contains("timed out") || msg.contains("timedout") || msg.contains("timeout") {
            return true;
        }
        cur = err.source();
    }
    false
}

/// Never attach raw `zed_reqwest::Error` (which embeds full URL + query tokens!) as error source (R11).
fn classify_reqwest_error(e: zed_reqwest::Error) -> UpdateError {
    if e.is_timeout() {
        UpdateError::new(
            ErrorStage::Download,
            UpdateErrorCode::Timeout,
            "HTTP request timed out",
        )
    } else if e.is_connect() {
        UpdateError::new(
            ErrorStage::Download,
            UpdateErrorCode::Offline,
            "network connection failed (offline or unreachable)",
        )
    } else {
        UpdateError::new(
            ErrorStage::Download,
            UpdateErrorCode::NetworkError,
            "HTTP transport error",
        )
    }
}

/// Only strong ETags (non-`W/` quoted strings) are valid validators for HTTP Range `If-Range`.
pub fn is_strong_etag(etag: &str) -> bool {
    let t = etag.trim();
    !t.is_empty() && !t.starts_with("W/") && !t.starts_with("w/") && t.starts_with('"') && t.ends_with('"')
}

/// Parse `Content-Range: bytes <start>-<end>/<total>` strictly.
pub fn parse_content_range(raw: &str) -> Option<(u64, u64, u64)> {
    let rest = raw.trim().strip_prefix("bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_s, end_s) = range_part.split_once('-')?;
    let start = start_s.trim().parse::<u64>().ok()?;
    let end = end_s.trim().parse::<u64>().ok()?;
    let total = total_part.trim().parse::<u64>().ok()?;
    (start <= end && end < total).then_some((start, end, total))
}

/// Check available free disk space on the volume containing `path` using POSIX `statvfs`.
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let probe = if path.exists() {
        path
    } else {
        path.parent()?
    };
    let cpath = CString::new(probe.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

/// Verify enough disk space exists for download + unpack + install copy + LKG + 256 MiB margin.
pub fn check_disk_space_preflight(path: &Path, archive_size: u64, bundle_bytes: u64) -> UpdateResult<()> {
    let required = archive_size
        .saturating_add(bundle_bytes.saturating_mul(2))
        .saturating_add(MIN_EXTRA_FREE_SPACE_BYTES);
    if let Some(avail) = available_disk_bytes(path) {
        if avail < required {
            return Err(UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::DiskInsufficient,
                format!(
                    "insufficient free disk space on {}: need {} MiB, have {} MiB",
                    path.display(),
                    required / (1024 * 1024),
                    avail / (1024 * 1024)
                ),
            ));
        }
    }
    Ok(())
}

/// Parse `Content-Range: bytes */<total>` returned by HTTP 416 responses (R11).
pub fn parse_unsatisfied_content_range_total(raw: &str) -> Option<u64> {
    let rest = raw.trim().strip_prefix("bytes */")?;
    rest.trim().parse::<u64>().ok()
}

/// Resumable, bounded, streaming archive downloader with strict strong ETag + `Content-Range`
/// validation, short-term exponential backoff (2s/5s/15s + jitter + `Retry-After`), and atomic
/// cache promotion (Doc 07 §5.2, R11).
///
/// Note on digest-mismatch boundary (R11): if final archive size or SHA-256 fails verification,
/// this function deletes the bad `.part`/`.meta` and returns `SizeMismatch` / `HashMismatch`
/// directly to the caller (`UpdateEngine::prepare`) so the caller re-discovers and verifies the
/// signed envelope before attempting at most ONE extra clean full download!
#[allow(clippy::too_many_arguments)]
pub fn download_verified_archive(
    transport: &dyn HttpTransport,
    url: &str,
    bearer_token: Option<&str>,
    release_id: &str,
    expected_sha256: &str,
    expected_size: u64,
    downloads_dir: &Path,
    packages_dir: &Path,
    cancel: &Cancellation,
    on_progress: impl FnMut(DownloadProgress),
) -> UpdateResult<PathBuf> {
    let default_delays = SHORT_RETRY_DELAYS_SECS.map(Duration::from_secs);
    download_verified_archive_with_retry_delays(
        transport,
        url,
        bearer_token,
        release_id,
        expected_sha256,
        expected_size,
        downloads_dir,
        packages_dir,
        &default_delays,
        cancel,
        on_progress,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn download_verified_archive_with_retry_delays(
    transport: &dyn HttpTransport,
    url: &str,
    bearer_token: Option<&str>,
    release_id: &str,
    expected_sha256: &str,
    expected_size: u64,
    downloads_dir: &Path,
    packages_dir: &Path,
    retry_delays: &[Duration],
    cancel: &Cancellation,
    mut on_progress: impl FnMut(DownloadProgress),
) -> UpdateResult<PathBuf> {
    if expected_size == 0 || expected_size > MAX_ARCHIVE_BYTES {
        return Err(UpdateError::new(
            ErrorStage::Download,
            UpdateErrorCode::SizeLimitExceeded,
            format!("expected archive size {expected_size} out of bounds"),
        ));
    }
    fs::create_dir_all(downloads_dir).map_err(io_dl_err("create downloads dir"))?;
    fs::create_dir_all(packages_dir).map_err(io_dl_err("create packages dir"))?;

    let final_pkg = packages_dir.join(format!("{expected_sha256}.dmg"));
    if final_pkg.is_file() {
        if verify_existing_file(&final_pkg, expected_sha256, expected_size)? {
            on_progress(DownloadProgress {
                downloaded_bytes: expected_size,
                expected_bytes: expected_size,
            });
            return Ok(final_pkg);
        }
        // Corrupt verified cache -> discard before re-downloading.
        let _ = fs::remove_file(&final_pkg);
    }

    let part_path = downloads_dir.join(format!("{expected_sha256}.part"));
    let meta_path = downloads_dir.join(format!("{expected_sha256}.meta"));

    let mut net_attempt = 0usize;

    loop {
        if cancel.is_cancelled() {
            return Err(UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::Cancelled,
                "download cancelled",
            ));
        }

        let res = download_attempt_once(
            transport,
            url,
            bearer_token,
            release_id,
            expected_sha256,
            expected_size,
            &part_path,
            &meta_path,
            cancel,
            &mut on_progress,
        );

        match res {
            Ok(()) => {
                // Full final size + SHA-256 verification before promoting to `packages/<sha>.dmg`!
                // On mismatch, delete bad `.part`/`.meta` and bubble up to envelope re-discovery layer (R11).
                let actual_len = fs::metadata(&part_path)
                    .map_err(io_dl_err("stat completed .part"))?
                    .len();
                if actual_len != expected_size {
                    let _ = fs::remove_file(&part_path);
                    let _ = fs::remove_file(&meta_path);
                    return Err(UpdateError::new(
                        ErrorStage::Download,
                        UpdateErrorCode::SizeMismatch,
                        format!(
                            "downloaded archive size {actual_len} != signed size {expected_size}"
                        ),
                    ));
                }
                let actual_sha = crate::contract::sha256_file_hex(&part_path)?;
                if actual_sha != expected_sha256 {
                    let _ = fs::remove_file(&part_path);
                    let _ = fs::remove_file(&meta_path);
                    return Err(UpdateError::new(
                        ErrorStage::Download,
                        UpdateErrorCode::HashMismatch,
                        format!(
                            "downloaded archive SHA-256 {actual_sha} != signed SHA-256 {expected_sha256}"
                        ),
                    ));
                }

                // Durable promote `.part` -> `packages/<sha>.dmg` + fsync parent dir.
                fs::rename(&part_path, &final_pkg).map_err(io_dl_err("promote verified package"))?;
                let _ = fs::remove_file(&meta_path);
                if let Ok(dir) = File::open(packages_dir) {
                    let _ = dir.sync_all();
                }
                return Ok(final_pkg);
            }
            Err(err) => {
                let transient = matches!(
                    err.code,
                    UpdateErrorCode::Timeout
                        | UpdateErrorCode::NetworkError
                        | UpdateErrorCode::Offline
                        | UpdateErrorCode::RateLimited
                        | UpdateErrorCode::ServerError
                );
                if transient && net_attempt < retry_delays.len() {
                    let delay = if let Some(ra) = err.retry_after_secs {
                        Duration::from_secs(ra.clamp(1, 60))
                    } else {
                        let base = retry_delays[net_attempt];
                        if base >= Duration::from_secs(1) {
                            compute_short_retry_delay(
                                net_attempt,
                                None,
                                snaildock_sys::monotonic_ms() ^ (net_attempt as u64),
                            )
                        } else {
                            base
                        }
                    };
                    net_attempt += 1;
                    sleep_cancellable(delay, cancel);
                    continue;
                }
                return Err(err);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn download_attempt_once(
    transport: &dyn HttpTransport,
    url: &str,
    bearer_token: Option<&str>,
    release_id: &str,
    expected_sha256: &str,
    expected_size: u64,
    part_path: &Path,
    meta_path: &Path,
    cancel: &Cancellation,
    on_progress: &mut dyn FnMut(DownloadProgress),
) -> UpdateResult<()> {
    // At most ONE clean restart from byte 0 when untrusted resume state (weak/missing/changed
    // ETag, invalid 206 Content-Range, or non-complete 416) is encountered (R11).
    for restart_idx in 0..=1u8 {
        let saved_meta: Option<DownloadProgressMeta> = fs::read(meta_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());

        let mut existing_len = fs::symlink_metadata(part_path)
            .ok()
            .filter(|m| m.is_file() && !m.file_type().is_symlink())
            .map(|m| m.len())
            .unwrap_or(0);

        // Only resume when `.part` has matching metadata with a valid STRONG ETag!
        let mut resume_etag = saved_meta
            .as_ref()
            .filter(|m| {
                m.archive_sha256 == expected_sha256
                    && m.expected_size == expected_size
                    && m.release_id == release_id
            })
            .and_then(|m| m.etag.clone())
            .filter(|e| is_strong_etag(e));

        if existing_len > expected_size || (existing_len > 0 && resume_etag.is_none()) {
            let _ = fs::remove_file(part_path);
            let _ = fs::remove_file(meta_path);
            existing_len = 0;
            resume_etag = None;
        }

        if existing_len == expected_size && restart_idx == 0 {
            // Note: caller STILL runs full SHA-256 verification before promoting!
            on_progress(DownloadProgress {
                downloaded_bytes: existing_len,
                expected_bytes: expected_size,
            });
            return Ok(());
        }

        let mut file = open_private_part_file(part_path, existing_len > 0)?;
        let mut current_pos = existing_len;
        let mut untrusted_resume_reason: Option<String> = None;
        let mut complete_416 = false;
        let mut observed_etag: Option<String> = resume_etag.clone();

        let stream_res = transport.download_stream(
            url,
            "application/octet-stream",
            bearer_token,
            existing_len,
            resume_etag.as_deref(),
            cancel,
            &mut |event| match event {
                DownloadStreamEvent::Response(resp) => {
                    match resp.status {
                        206 => {
                            // R11: HTTP 206 resume is ONLY accepted when we actually requested a range
                            // with a strong ETag, response provides the EXACT matching strong ETag,
                            // AND `Content-Range` matches `bytes <existing_len>-<expected_size-1>/<expected_size>`!
                            let valid_strong_match = existing_len > 0
                                && resume_etag.is_some()
                                && resp
                                    .etag
                                    .as_deref()
                                    .is_some_and(|cur| is_strong_etag(cur) && Some(cur) == resume_etag.as_deref());
                            let valid_cr = resp
                                .content_range
                                .as_deref()
                                .and_then(parse_content_range)
                                .is_some_and(|(start, end, total)| {
                                    start == existing_len
                                        && total == expected_size
                                        && end.saturating_add(1) == expected_size
                                });

                            if !valid_strong_match || !valid_cr {
                                untrusted_resume_reason = Some(format!(
                                    "rejected untrusted HTTP 206 resume (strong_etag_match={valid_strong_match}, valid_content_range={valid_cr})"
                                ));
                                return Err(UpdateError::new(
                                    ErrorStage::Download,
                                    UpdateErrorCode::ServerError,
                                    SENTINEL_UNTRUSTED_RESUME_RESTART,
                                ));
                            }
                            file.seek(SeekFrom::Start(existing_len))
                                .map_err(io_dl_err("seek .part for resume"))?;
                            current_pos = existing_len;
                            observed_etag = resp.etag.clone().filter(|e| is_strong_etag(e));
                        }
                        200 => {
                            file.set_len(0).map_err(io_dl_err("truncate .part on 200"))?;
                            file.seek(SeekFrom::Start(0))
                                .map_err(io_dl_err("rewind .part on 200"))?;
                            current_pos = 0;
                            observed_etag = resp.etag.clone().filter(|e| is_strong_etag(e));
                        }
                        416 => {
                            let cr_total = resp
                                .content_range
                                .as_deref()
                                .and_then(parse_unsatisfied_content_range_total);
                            if existing_len == expected_size && cr_total == Some(expected_size) {
                                complete_416 = true;
                            } else {
                                untrusted_resume_reason = Some(format!(
                                    "non-complete HTTP 416 (existing_len={existing_len}, expected={expected_size}, cr_total={cr_total:?})"
                                ));
                                return Err(UpdateError::new(
                                    ErrorStage::Download,
                                    UpdateErrorCode::ServerError,
                                    SENTINEL_UNTRUSTED_RESUME_RESTART,
                                ));
                            }
                        }
                        other => {
                            return Err(UpdateError::new(
                                ErrorStage::Download,
                                UpdateErrorCode::ServerError,
                                format!("unexpected download status {other}"),
                            ));
                        }
                    }
                    if !complete_416 {
                        persist_progress_meta(
                            meta_path,
                            expected_sha256,
                            expected_size,
                            release_id,
                            observed_etag.as_deref(),
                            current_pos,
                        );
                    }
                    Ok(())
                }
                DownloadStreamEvent::Chunk(chunk) => {
                    if complete_416 {
                        return Ok(());
                    }
                    let next_pos = current_pos.saturating_add(chunk.len() as u64);
                    if next_pos > expected_size {
                        return Err(UpdateError::new(
                            ErrorStage::Download,
                            UpdateErrorCode::SizeLimitExceeded,
                            format!("download stream exceeded signed archive size {expected_size}"),
                        ));
                    }
                    file.write_all(chunk).map_err(io_dl_err("write .part chunk"))?;
                    current_pos = next_pos;
                    on_progress(DownloadProgress {
                        downloaded_bytes: current_pos,
                        expected_bytes: expected_size,
                    });
                    Ok(())
                }
            },
        );

        match stream_res {
            Err(e) if e.message == SENTINEL_UNTRUSTED_RESUME_RESTART => {
                drop(file);
                let _ = fs::remove_file(part_path);
                let _ = fs::remove_file(meta_path);
                if restart_idx == 0 {
                    continue;
                }
                return Err(UpdateError::new(
                    ErrorStage::Download,
                    UpdateErrorCode::ServerError,
                    untrusted_resume_reason
                        .unwrap_or_else(|| "untrusted resume response persisted after clean restart".into()),
                ));
            }
            Err(e) => {
                // Persist partial progress if we have a strong ETag so next retry can resume!
                let _ = file.sync_all();
                if current_pos > 0 && current_pos <= expected_size && observed_etag.is_some() {
                    persist_progress_meta(
                        meta_path,
                        expected_sha256,
                        expected_size,
                        release_id,
                        observed_etag.as_deref(),
                        current_pos,
                    );
                } else if observed_etag.is_none() {
                    drop(file);
                    let _ = fs::remove_file(part_path);
                    let _ = fs::remove_file(meta_path);
                }
                return Err(e);
            }
            Ok(_meta) => {
                if complete_416 {
                    // Outer caller STILL verifies full SHA-256 of `.part` before promoting!
                    return Ok(());
                }
                file.sync_all().map_err(io_dl_err("sync .part file"))?;
                if current_pos != expected_size {
                    if current_pos > 0 && current_pos < expected_size && observed_etag.is_some() {
                        persist_progress_meta(
                            meta_path,
                            expected_sha256,
                            expected_size,
                            release_id,
                            observed_etag.as_deref(),
                            current_pos,
                        );
                    } else {
                        drop(file);
                        let _ = fs::remove_file(part_path);
                        let _ = fs::remove_file(meta_path);
                    }
                    return Err(UpdateError::new(
                        ErrorStage::Download,
                        UpdateErrorCode::NetworkError,
                        format!(
                            "incomplete HTTP response stream ({current_pos} of {expected_size} bytes)"
                        ),
                    ));
                }
                persist_progress_meta(
                    meta_path,
                    expected_sha256,
                    expected_size,
                    release_id,
                    observed_etag.as_deref(),
                    current_pos,
                );
                return Ok(());
            }
        }
    }
    Err(UpdateError::new(
        ErrorStage::Download,
        UpdateErrorCode::ServerError,
        "exhausted clean download restart budget",
    ))
}

fn open_private_part_file(path: &Path, resume: bool) -> UpdateResult<File> {
    let mut oo = OpenOptions::new();
    oo.read(true).write(true).mode(0o600);
    if resume {
        oo.custom_flags(libc::O_NOFOLLOW);
    } else {
        let _ = fs::remove_file(path);
        oo.create_new(true).custom_flags(libc::O_NOFOLLOW);
    }
    oo.open(path).map_err(io_dl_err("open private .part file"))
}

fn persist_progress_meta(
    meta_path: &Path,
    archive_sha256: &str,
    expected_size: u64,
    release_id: &str,
    etag: Option<&str>,
    downloaded_bytes: u64,
) {
    let meta = DownloadProgressMeta {
        archive_sha256: archive_sha256.to_string(),
        expected_size,
        release_id: release_id.to_string(),
        etag: etag.filter(|e| is_strong_etag(e)).map(str::to_string),
        downloaded_bytes,
        updated_at_epoch: chrono::Utc::now().timestamp(),
    };
    let _ = snaildock_sys::write_json_durable(meta_path, &meta);
}

fn verify_existing_file(path: &Path, expected_sha256: &str, expected_size: u64) -> UpdateResult<bool> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(false);
    };
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() != expected_size {
        return Ok(false);
    }
    let mut f = File::open(path).map_err(io_dl_err("open cached archive"))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUF_SIZE];
    loop {
        let n = f.read(&mut buf).map_err(io_dl_err("read cached archive"))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(encode_hex_lower(&h.finalize()) == expected_sha256)
}

fn io_dl_err(ctx: &'static str) -> impl Fn(std::io::Error) -> UpdateError {
    move |e| {
        let code = match e.raw_os_error() {
            Some(libc::ENOSPC) => UpdateErrorCode::DiskInsufficient,
            Some(libc::EACCES | libc::EPERM | libc::EROFS) => UpdateErrorCode::PermissionDenied,
            _ => UpdateErrorCode::Internal,
        };
        UpdateError::with_source(ErrorStage::Download, code, ctx, e)
    }
}

fn sleep_cancellable(dur: Duration, cancel: &Cancellation) {
    let dl = Instant::now() + dur;
    while Instant::now() < dl && !cancel.is_cancelled() {
        let rem = dl.saturating_duration_since(Instant::now());
        std::thread::sleep(rem.min(Duration::from_millis(50)));
    }
}
