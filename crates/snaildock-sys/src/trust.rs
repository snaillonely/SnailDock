use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use base64::Engine as _;
use snaildock_domain::{ReleaseManifestV2, UpdateTier, UpgradeTransactionRecord};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{write_atomic_durable, write_json_durable};

/// Official SnailDock GitHub Release Ed25519 public key (`snaillonely/SnailDock`).
/// Public verification key ONLY — private signing key resides exclusively in GitHub Actions Secrets.
pub const DEFAULT_RELEASE_ED25519_PUBKEY_HEX: &str =
    "37b0e0d3ba95979f66883d2881ec0af1aa544cb4942faf744ae52b8f5e5fe197";

/// Deterministic dev Ed25519 seed used ONLY in debug builds or when
/// `SNAILDOCK_ALLOW_DEV_LOCAL_UPDATE=1` is explicitly enabled. Production CI injects a secret key
/// via `SNAILDOCK_ED25519_PRIVATE_KEY_B64` matching `DEFAULT_RELEASE_ED25519_PUBKEY_HEX` (or
/// compile-time override `SNAILDOCK_RELEASE_ED25519_PUBKEY_HEX`).
const DEV_FALLBACK_SEED: [u8; 32] = [
    0x3e, 0x0a, 0x8a, 0x45, 0x19, 0xc2, 0x6b, 0xf2, 0x88, 0xd7, 0xa7, 0xcb, 0xc8, 0xe4, 0x4c, 0xb9,
    0x2a, 0x21, 0xf0, 0xf1, 0x8b, 0x91, 0xf8, 0x0d, 0xb4, 0x92, 0xfc, 0x8d, 0x64, 0x30, 0xce, 0xb6,
];

pub fn dev_ed25519_keypair() -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&DEV_FALLBACK_SEED).expect("valid fixed dev Ed25519 seed")
}

pub fn generate_ed25519_keypair_pkcs8() -> Result<(Vec<u8>, [u8; 32])> {
    let rng = SystemRandom::new();
    let doc = Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(|_| anyhow::anyhow!("failed to generate Ed25519 PKCS#8 keypair"))?;
    let kp = Ed25519KeyPair::from_pkcs8(doc.as_ref())
        .map_err(|_| anyhow::anyhow!("failed to parse generated Ed25519 PKCS#8 keypair"))?;
    let mut pub_bytes = [0u8; 32];
    pub_bytes.copy_from_slice(kp.public_key().as_ref());
    Ok((doc.as_ref().to_vec(), pub_bytes))
}

pub fn generate_ed25519_keypair_pkcs8_b64_and_hex() -> Result<(String, String)> {
    let (pkcs8, pub_bytes) = generate_ed25519_keypair_pkcs8()?;
    let priv_b64 = base64::engine::general_purpose::STANDARD.encode(&pkcs8);
    let pub_hex = encode_hex(&pub_bytes);
    Ok((priv_b64, pub_hex))
}

pub fn sign_bytes_ed25519_pkcs8(pkcs8_private_key: &[u8], payload: &[u8]) -> Result<String> {
    let kp = Ed25519KeyPair::from_pkcs8(pkcs8_private_key)
        .map_err(|_| anyhow::anyhow!("invalid Ed25519 PKCS#8 private key"))?;
    let sig = kp.sign(payload);
    Ok(base64::engine::general_purpose::STANDARD.encode(sig.as_ref()))
}

pub fn sign_bytes_ed25519_pkcs8_b64(pkcs8_b64: &str, payload: &[u8]) -> Result<String> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(pkcs8_b64.trim())
        .context("invalid base64 Ed25519 PKCS#8 private key")?;
    sign_bytes_ed25519_pkcs8(&raw, payload)
}

pub fn sign_bytes_ed25519_dev(payload: &[u8]) -> String {
    let kp = dev_ed25519_keypair();
    let sig = kp.sign(payload);
    base64::engine::general_purpose::STANDARD.encode(sig.as_ref())
}

pub fn verify_bytes_ed25519(public_key_32: &[u8; 32], payload: &[u8], sig_b64: &str) -> Result<()> {
    let sig = base64::engine::general_purpose::STANDARD
        .decode(sig_b64.trim())
        .context("invalid base64 Ed25519 signature")?;
    ensure!(sig.len() == 64, "Ed25519 signature must be 64 bytes");
    let key = UnparsedPublicKey::new(&ED25519, public_key_32);
    key.verify(payload, &sig)
        .map_err(|_| anyhow::anyhow!("Ed25519 manifest signature verification failed"))
}

pub fn decode_hex_32(hex: &str) -> Result<[u8; 32]> {
    let t = hex.trim();
    ensure!(t.len() == 64, "expected 64-char hex Ed25519 public key");
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&t[i * 2..i * 2 + 2], 16)
            .context("invalid hex in Ed25519 public key")?;
    }
    Ok(out)
}

/// Parse one or more comma-separated 64-char hex Ed25519 public keys (supporting seamless key
/// rotation where both old and new release public keys are trusted during transition releases).
pub fn decode_hex_32_list(spec: &str) -> Result<Vec<[u8; 32]>> {
    let mut keys = Vec::new();
    for raw in spec.split(',') {
        let part = raw.trim();
        if part.is_empty() {
            continue;
        }
        let pk = decode_hex_32(part)?;
        if !keys.contains(&pk) {
            keys.push(pk);
        }
    }
    ensure!(
        !keys.is_empty(),
        "expected at least one 64-char hex Ed25519 public key"
    );
    Ok(keys)
}

pub fn encode_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

pub fn is_dev_update_override_enabled() -> bool {
    std::env::var("SNAILDOCK_ALLOW_DEV_LOCAL_UPDATE")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Resolve trusted Ed25519 publisher public key(s) with strict release-build enforcement.
///
/// Order of precedence:
/// 1. Runtime override `SNAILDOCK_TRUSTED_ED25519_PUBKEY_HEX` (single or comma-separated 64-char
///    hex keys; invalid hex fails immediately).
/// 2. Compile-time release key(s) `SNAILDOCK_RELEASE_ED25519_PUBKEY_HEX` (injected by CI; supports
///    comma-separated keys for seamless publisher key rotation), falling back to the built-in
///    official repository public key [`DEFAULT_RELEASE_ED25519_PUBKEY_HEX`].
/// 3. Built-in dev public key is appended ONLY when `allow_dev_fallback` is true (debug builds or
///    explicit `SNAILDOCK_ALLOW_DEV_LOCAL_UPDATE=1`). Release builds never trust the dev seed.
pub fn resolve_trusted_ed25519_pubkeys_from_sources(
    runtime_env: Option<&str>,
    compiled_or_default: Option<&str>,
    allow_dev_fallback: bool,
) -> Result<Vec<[u8; 32]>> {
    if let Some(env_hex) = runtime_env {
        let trimmed = env_hex.trim();
        if !trimmed.is_empty() {
            return decode_hex_32_list(trimmed)
                .context("invalid SNAILDOCK_TRUSTED_ED25519_PUBKEY_HEX");
        }
    }
    let mut keys = Vec::new();
    if let Some(compiled) = compiled_or_default {
        let trimmed = compiled.trim();
        if !trimmed.is_empty() {
            keys = decode_hex_32_list(trimmed)
                .context("invalid compiled SNAILDOCK_RELEASE_ED25519_PUBKEY_HEX")?;
        }
    }
    if allow_dev_fallback {
        let kp = dev_ed25519_keypair();
        let mut pk = [0u8; 32];
        pk.copy_from_slice(kp.public_key().as_ref());
        if !keys.contains(&pk) {
            keys.push(pk);
        }
    }
    if keys.is_empty() {
        bail!(
            "no trusted release Ed25519 public key configured (set SNAILDOCK_RELEASE_ED25519_PUBKEY_HEX at build time or SNAILDOCK_TRUSTED_ED25519_PUBKEY_HEX; refusing dev fallback key)"
        );
    }
    Ok(keys)
}

pub fn resolve_trusted_ed25519_pubkeys_with_policy(
    allow_dev_fallback: bool,
) -> Result<Vec<[u8; 32]>> {
    let runtime_env = std::env::var("SNAILDOCK_TRUSTED_ED25519_PUBKEY_HEX").ok();
    let compiled = option_env!("SNAILDOCK_RELEASE_ED25519_PUBKEY_HEX")
        .filter(|s| !s.trim().is_empty())
        .or(Some(DEFAULT_RELEASE_ED25519_PUBKEY_HEX));
    resolve_trusted_ed25519_pubkeys_from_sources(
        runtime_env.as_deref(),
        compiled,
        allow_dev_fallback,
    )
}

pub fn resolve_trusted_ed25519_pubkeys_checked() -> Result<Vec<[u8; 32]>> {
    let allow_dev = cfg!(debug_assertions) || is_dev_update_override_enabled();
    resolve_trusted_ed25519_pubkeys_with_policy(allow_dev)
}

/// Resolve the active trusted Ed25519 publisher public key(s) for manifest verification.
pub fn resolve_trusted_ed25519_pubkeys() -> Vec<[u8; 32]> {
    resolve_trusted_ed25519_pubkeys_checked().unwrap_or_default()
}

pub fn verify_manifest_with_policy(
    payload: &[u8],
    sig_b64: &str,
    allow_dev_fallback: bool,
) -> Result<()> {
    let keys = resolve_trusted_ed25519_pubkeys_with_policy(allow_dev_fallback)?;
    for pk in &keys {
        if verify_bytes_ed25519(pk, payload, sig_b64).is_ok() {
            return Ok(());
        }
    }
    bail!(
        "Ed25519 signature rejected by all {} trusted publisher key(s)",
        keys.len()
    )
}

pub fn verify_manifest_with_trusted_keys(payload: &[u8], sig_b64: &str) -> Result<()> {
    let allow_dev = cfg!(debug_assertions) || is_dev_update_override_enabled();
    verify_manifest_with_policy(payload, sig_b64, allow_dev)
}

pub fn sha256_file_hex(path: &Path) -> Result<String> {
    let mut f = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(format!("{:x}", h.finalize()))
}

pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<()> {
    let exp = expected_hex.trim().to_ascii_lowercase();
    ensure!(
        exp.len() == 64 && exp.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid expected sha256 hex"
    );
    let actual = sha256_file_hex(path)?;
    ensure!(
        actual == exp,
        "SHA-256 mismatch for {}: expected {exp}, got {actual}",
        path.display()
    );
    Ok(())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ActiveReleaseState {
    pub active_slot: Option<String>,
    pub active_version: Option<String>,
    pub last_known_good_slot: Option<String>,
    pub last_known_good_version: Option<String>,
    pub updated_at_epoch: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BlacklistedVersionsFile {
    pub versions: HashMap<String, String>,
}

/// Durable outcome of Tier 1 `ShellOrchestrator::execute_hot_upgrade`, written to
/// `<data_dir>/releases/last_upgrade_result.json` so Tier 2 UI Workers can observe failures,
/// rollbacks, or deferred shell upgrades without breaking `HostSurfaceProtocol v1` wire compat.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct HotUpgradeResultRecord {
    #[serde(default)]
    pub tx_id: Option<String>,
    #[serde(default)]
    pub operation: Option<String>,
    pub version: String,
    pub status: String,
    pub reason: Option<String>,
    #[serde(default)]
    pub shell_bundle_updated: bool,
    #[serde(default)]
    pub shell_relaunch_recommended: bool,
    pub updated_at_epoch: i64,
    pub updated_at_mono_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PendingShellBundleSwap {
    pub tx_id: String,
    pub version: String,
    pub slot_name: String,
    pub staging_app: PathBuf,
    pub target_app: PathBuf,
    pub shell_required: bool,
    pub created_at_epoch: i64,
}

/// One-shot handoff state persisted immediately before a Tier 1 Shell restart so the replacement
/// `.app` preserves window placement, native fullscreen deferral, and silent background launch.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ShellRelaunchState {
    pub silent: bool,
    pub target_version: Option<String>,
    pub created_at_epoch: i64,
    /// AppKit screen-space frame `[x, y, width, height]` of the non-fullscreen primary window.
    pub frame: Option<[f64; 4]>,
    /// Stable macOS `CGDisplay` UUID of the monitor hosting the primary window before relaunch.
    pub display_uuid: Option<String>,
    pub was_fullscreen: bool,
    pub was_borderless_fullscreen: bool,
    pub was_minimized: bool,
}

/// Circuit-breaker record ensuring at most one silent background shell auto-relaunch per
/// `(from_shell_version -> target_shell_version)` transition.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ShellAutoRelaunchAttempt {
    pub from_shell_version: String,
    pub target_shell_version: String,
    pub attempted_at_epoch: i64,
}

/// Manages immutable content-addressed hot-update release slots under `<data_dir>/releases/`.
///
/// Running binaries are NEVER overwritten in place (preventing Apple Silicon AMFI `CS_KILL`).
#[derive(Debug, Clone)]
pub struct ReleaseSlotStore {
    root_dir: PathBuf,
}

impl ReleaseSlotStore {
    pub fn new(data_dir: &Path) -> Self {
        let root_dir = data_dir.join("releases");
        let _ = fs::create_dir_all(&root_dir);
        Self { root_dir }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    fn active_file(&self) -> PathBuf {
        self.root_dir.join("active_release.json")
    }

    fn blacklist_file(&self) -> PathBuf {
        self.root_dir.join("blacklisted_versions.json")
    }

    fn last_upgrade_result_file(&self) -> PathBuf {
        self.root_dir.join("last_upgrade_result.json")
    }

    fn transactions_dir(&self) -> PathBuf {
        self.root_dir.join("transactions")
    }

    fn transaction_file(&self, tx_id: &str) -> PathBuf {
        let safe: String = tx_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .take(80)
            .collect();
        let name = if safe.is_empty() {
            "tx".to_string()
        } else {
            safe
        };
        self.transactions_dir().join(format!("{name}.json"))
    }

    fn latest_transaction_file(&self) -> PathBuf {
        self.root_dir.join("latest_transaction.json")
    }

    fn pending_shell_swap_file(&self) -> PathBuf {
        self.root_dir.join("pending_shell_swap.json")
    }

    fn shell_relaunch_state_file(&self) -> PathBuf {
        self.root_dir.join("shell_relaunch_state.json")
    }

    fn shell_auto_relaunch_attempt_file(&self) -> PathBuf {
        self.root_dir.join("shell_auto_relaunch_attempt.json")
    }

    pub fn save_transaction(&self, tx: &UpgradeTransactionRecord) -> Result<()> {
        let _ = fs::create_dir_all(self.transactions_dir());
        write_json_durable(&self.transaction_file(&tx.tx_id), tx)?;
        write_json_durable(&self.latest_transaction_file(), tx)
    }

    pub fn load_transaction(&self, tx_id: &str) -> Option<UpgradeTransactionRecord> {
        fs::read(self.transaction_file(tx_id))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
    }

    pub fn load_latest_transaction(&self) -> Option<UpgradeTransactionRecord> {
        fs::read(self.latest_transaction_file())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
    }

    pub fn save_pending_shell_swap(&self, pending: &PendingShellBundleSwap) -> Result<()> {
        write_json_durable(&self.pending_shell_swap_file(), pending)
    }

    pub fn load_pending_shell_swap(&self) -> Option<PendingShellBundleSwap> {
        fs::read(self.pending_shell_swap_file())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
    }

    pub fn clear_pending_shell_swap(&self) {
        let _ = fs::remove_file(self.pending_shell_swap_file());
    }

    pub fn save_shell_relaunch_state(&self, state: &ShellRelaunchState) -> Result<()> {
        write_json_durable(&self.shell_relaunch_state_file(), state)
    }

    /// Consume the one-shot shell relaunch state if present and younger than `max_age_secs`.
    pub fn take_fresh_shell_relaunch_state(&self, max_age_secs: i64) -> Option<ShellRelaunchState> {
        let path = self.shell_relaunch_state_file();
        let raw = fs::read(&path).ok()?;
        let _ = fs::remove_file(&path);
        let parsed: ShellRelaunchState = serde_json::from_slice(&raw).ok()?;
        let now_epoch = chrono::Utc::now().timestamp();
        let age = now_epoch.saturating_sub(parsed.created_at_epoch);
        (age >= -5 && age <= max_age_secs.max(1)).then_some(parsed)
    }

    pub fn load_shell_auto_relaunch_attempt(&self) -> Option<ShellAutoRelaunchAttempt> {
        fs::read(self.shell_auto_relaunch_attempt_file())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
    }

    pub fn record_shell_auto_relaunch_attempt(
        &self,
        from_shell_version: &str,
        target_shell_version: &str,
    ) -> Result<()> {
        let rec = ShellAutoRelaunchAttempt {
            from_shell_version: from_shell_version.to_string(),
            target_shell_version: target_shell_version.to_string(),
            attempted_at_epoch: chrono::Utc::now().timestamp(),
        };
        write_json_durable(&self.shell_auto_relaunch_attempt_file(), &rec)
    }

    pub fn has_attempted_shell_auto_relaunch(
        &self,
        from_shell_version: &str,
        target_shell_version: &str,
    ) -> bool {
        self.load_shell_auto_relaunch_attempt().is_some_and(|rec| {
            rec.from_shell_version == from_shell_version
                && rec.target_shell_version == target_shell_version
        })
    }

    pub fn clear_shell_auto_relaunch_attempt(&self) {
        let _ = fs::remove_file(self.shell_auto_relaunch_attempt_file());
    }

    pub fn load_hot_upgrade_result(&self) -> Option<HotUpgradeResultRecord> {
        fs::read(&self.last_upgrade_result_file())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
    }

    pub fn record_hot_upgrade_result(
        &self,
        version: &str,
        status: &str,
        reason: Option<String>,
    ) -> Result<()> {
        self.record_hot_upgrade_result_with_shell(version, status, reason, false, false)
    }

    pub fn record_hot_upgrade_result_with_shell(
        &self,
        version: &str,
        status: &str,
        reason: Option<String>,
        shell_bundle_updated: bool,
        shell_relaunch_recommended: bool,
    ) -> Result<()> {
        self.record_hot_upgrade_result_full(
            None,
            None,
            version,
            status,
            reason,
            shell_bundle_updated,
            shell_relaunch_recommended,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_hot_upgrade_result_full(
        &self,
        tx_id: Option<String>,
        operation: Option<String>,
        version: &str,
        status: &str,
        reason: Option<String>,
        shell_bundle_updated: bool,
        shell_relaunch_recommended: bool,
    ) -> Result<()> {
        let rec = HotUpgradeResultRecord {
            tx_id,
            operation,
            version: version.to_string(),
            status: status.to_string(),
            reason,
            shell_bundle_updated,
            shell_relaunch_recommended,
            updated_at_epoch: chrono::Utc::now().timestamp(),
            updated_at_mono_ms: crate::monotonic_ms(),
        };
        write_json_durable(&self.last_upgrade_result_file(), &rec)
    }

    pub fn load_active_state(&self) -> ActiveReleaseState {
        fs::read(&self.active_file())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn load_blacklist(&self) -> BlacklistedVersionsFile {
        fs::read(&self.blacklist_file())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn is_blacklisted(&self, version: &str) -> bool {
        self.load_blacklist().versions.contains_key(version)
    }

    pub fn blacklist_reason(&self, version: &str) -> Option<String> {
        self.load_blacklist().versions.remove(version)
    }

    pub fn blacklist_version(&self, version: &str, reason: &str) -> Result<()> {
        let mut bl = self.load_blacklist();
        bl.versions.insert(version.to_string(), reason.to_string());
        write_json_durable(&self.blacklist_file(), &bl)
    }

    /// Verify an immutable release slot on disk: Ed25519 manifest signature + SHA-256 digests of
    /// every staged helper binary against `manifest.artifacts` (rejecting missing, altered, or
    /// unlisted binaries).
    pub fn verify_slot_integrity(&self, slot_dir: &Path) -> Result<(ReleaseManifestV2, String)> {
        let manifest_path = slot_dir.join("manifest.json");
        let sig_path = slot_dir.join("manifest.sig");
        let manifest_bytes = fs::read(&manifest_path)
            .with_context(|| format!("read slot manifest {}", manifest_path.display()))?;
        let sig_str = fs::read_to_string(&sig_path)
            .with_context(|| format!("read slot signature {}", sig_path.display()))?;
        verify_manifest_with_trusted_keys(&manifest_bytes, &sig_str)?;
        let manifest: ReleaseManifestV2 =
            serde_json::from_slice(&manifest_bytes).context("parse slot ReleaseManifestV2")?;
        ensure!(
            !manifest.version.trim().is_empty(),
            "slot ReleaseManifestV2 missing version"
        );

        let verify_bin = |bin_name: &str,
                          art: Option<&snaildock_domain::ReleaseArtifactRef>,
                          required_when_present_in_manifest: bool|
         -> Result<()> {
            let bin_path = slot_dir.join(bin_name);
            match (bin_path.is_file(), art) {
                (true, Some(a)) => {
                    verify_file_sha256(&bin_path, &a.sha256).with_context(|| {
                        format!("verify {bin_name} digest in {}", slot_dir.display())
                    })?;
                }
                (true, None) => {
                    bail!(
                        "slot {} contains unsigned/unlisted binary {bin_name}",
                        slot_dir.display()
                    );
                }
                (false, Some(_)) if required_when_present_in_manifest => {
                    bail!(
                        "slot {} missing required binary {bin_name} declared in manifest",
                        slot_dir.display()
                    );
                }
                (false, _) => {}
            }
            Ok(())
        };

        let is_shell_only = manifest.update_tier == UpdateTier::ShellRequired
            && slot_dir.join("SnailDock.app").is_dir();
        verify_bin(
            "snaildock-ui-worker",
            manifest.artifacts.ui_worker.as_ref(),
            !is_shell_only,
        )?;
        verify_bin("snaildock-cored", manifest.artifacts.cored.as_ref(), false)?;
        verify_bin("snaildock-muxd", manifest.artifacts.muxd.as_ref(), false)?;

        Ok((manifest, sig_str))
    }

    /// Stage verified binaries into a brand-new immutable directory `releases/<ver>-<hash12>/`.
    pub fn stage_verified_slot(
        &self,
        manifest_bytes: &[u8],
        manifest_sig_b64: &str,
        ui_worker_src: Option<&Path>,
        cored_src: Option<&Path>,
        muxd_src: Option<&Path>,
    ) -> Result<(String, PathBuf, ReleaseManifestV2)> {
        self.stage_verified_slot_with_app(
            manifest_bytes,
            manifest_sig_b64,
            ui_worker_src,
            cored_src,
            muxd_src,
            None,
        )
    }

    /// Stage verified binaries and optional `.app` bundle atomically into
    /// `releases/<ver>-<hash12>/`, verifying Ed25519 signature and SHA-256 digests BEFORE
    /// publishing the slot directory via atomic rename.
    pub fn stage_verified_slot_with_app(
        &self,
        manifest_bytes: &[u8],
        manifest_sig_b64: &str,
        ui_worker_src: Option<&Path>,
        cored_src: Option<&Path>,
        muxd_src: Option<&Path>,
        app_bundle_src: Option<&Path>,
    ) -> Result<(String, PathBuf, ReleaseManifestV2)> {
        verify_manifest_with_trusted_keys(manifest_bytes, manifest_sig_b64)?;
        let manifest: ReleaseManifestV2 =
            serde_json::from_slice(manifest_bytes).context("parse ReleaseManifestV2")?;
        ensure!(
            !manifest.version.trim().is_empty(),
            "ReleaseManifestV2 missing version"
        );
        ensure!(
            !self.is_blacklisted(&manifest.version),
            "version {} is blacklisted due to prior crash during probation",
            manifest.version
        );

        let mut h = Sha256::new();
        h.update(manifest_bytes);
        let digest = format!("{:x}", h.finalize());
        let slot_name = format!("{}-{}", manifest.version, &digest[..12]);
        let slot_dir = self.root_dir.join(&slot_name);
        let tmp_dir = self
            .root_dir
            .join(format!(".staging-{slot_name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir)?;

        let stage_res: Result<()> = (|| {
            let copy_checked = |src: &Path,
                                dst_name: &str,
                                art: Option<&snaildock_domain::ReleaseArtifactRef>|
             -> Result<()> {
                let art = art.ok_or_else(|| {
                    anyhow::anyhow!("manifest missing artifact SHA-256 digest for {dst_name}")
                })?;
                verify_file_sha256(src, &art.sha256)?;
                let dst = tmp_dir.join(dst_name);
                fs::copy(src, &dst)
                    .with_context(|| format!("copy {} -> {}", src.display(), dst.display()))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&dst, fs::Permissions::from_mode(0o755))?;
                }
                Ok(())
            };

            if let Some(src) = ui_worker_src {
                copy_checked(
                    src,
                    "snaildock-ui-worker",
                    manifest.artifacts.ui_worker.as_ref(),
                )?;
            }
            if let Some(src) = cored_src {
                copy_checked(src, "snaildock-cored", manifest.artifacts.cored.as_ref())?;
            }
            if let Some(src) = muxd_src {
                copy_checked(src, "snaildock-muxd", manifest.artifacts.muxd.as_ref())?;
            }
            if let Some(app_src) = app_bundle_src {
                ensure!(
                    app_src.is_dir(),
                    "staged app bundle {} does not exist",
                    app_src.display()
                );
                let dst_app = tmp_dir.join("SnailDock.app");
                copy_app_bundle_dir(app_src, &dst_app)?;
            }

            write_atomic_durable(&tmp_dir.join("manifest.json"), manifest_bytes)?;
            write_atomic_durable(&tmp_dir.join("manifest.sig"), manifest_sig_b64.as_bytes())?;

            if slot_dir.exists() {
                let existing_ok = self.verify_slot_integrity(&slot_dir).is_ok()
                    && (app_bundle_src.is_none() || slot_dir.join("SnailDock.app").is_dir());
                if existing_ok {
                    let _ = fs::remove_dir_all(&tmp_dir);
                } else {
                    let _ = fs::remove_dir_all(&slot_dir);
                    fs::rename(&tmp_dir, &slot_dir)?;
                }
            } else {
                fs::rename(&tmp_dir, &slot_dir)?;
            }
            Ok(())
        })();
        if let Err(err) = stage_res {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(err);
        }
        Ok((slot_name, slot_dir, manifest))
    }

    pub fn commit_active_slot(&self, slot_name: &str, version: &str) -> Result<()> {
        let mut st = self.load_active_state();
        if st.active_slot.as_deref() != Some(slot_name) {
            st.last_known_good_slot = st.active_slot.take();
            st.last_known_good_version = st.active_version.take();
        }
        st.active_slot = Some(slot_name.to_string());
        st.active_version = Some(version.to_string());
        st.updated_at_epoch = chrono::Utc::now().timestamp();
        write_json_durable(&self.active_file(), &st)?;
        self.gc_old_slots(&st);
        Ok(())
    }

    pub fn resolve_binary(&self, bin_name: &str, bundled_fallback: &Path) -> PathBuf {
        self.resolve_binary_for_shell(bin_name, bundled_fallback, None)
            .0
    }

    /// Resolve the best non-blacklisted release-slot binary, preferring the bundled `.app` helper
    /// whenever the installed Tier 1 Shell is strictly newer than the cached hot-update slot
    /// (e.g. after manually installing or restarting into a newly swapped `.app` bundle).
    pub fn resolve_binary_for_shell(
        &self,
        bin_name: &str,
        bundled_fallback: &Path,
        shell_version: Option<&str>,
    ) -> (PathBuf, String) {
        fn parse_ver(v: &str) -> (u64, u64, u64) {
            let core = v.trim().trim_start_matches(['v', 'V']);
            let core = core.split(['-', '+']).next().unwrap_or(core);
            let mut it = core.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
            (
                it.next().unwrap_or(0),
                it.next().unwrap_or(0),
                it.next().unwrap_or(0),
            )
        }
        let st = self.load_active_state();
        let bl = self.load_blacklist();
        let shell_tuple = shell_version.map(parse_ver);
        for (slot_opt, ver_opt) in [
            (st.active_slot.as_deref(), st.active_version.as_deref()),
            (
                st.last_known_good_slot.as_deref(),
                st.last_known_good_version.as_deref(),
            ),
        ] {
            if let Some(slot) = slot_opt {
                if ver_opt.is_some_and(|v| bl.versions.contains_key(v)) {
                    continue;
                }
                if let (Some(sv), Some(slot_v)) = (shell_tuple, ver_opt) {
                    // Installed .app bundle is strictly newer than this cached slot -> prefer bundled helper!
                    if parse_ver(slot_v) < sv {
                        continue;
                    }
                }
                let cand = self.root_dir.join(slot).join(bin_name);
                if cand.is_file() {
                    let ver = ver_opt
                        .or(shell_version)
                        .unwrap_or("0.0.0")
                        .to_string();
                    return (cand, ver);
                }
            }
        }
        (
            bundled_fallback.to_path_buf(),
            shell_version.unwrap_or("0.0.0").to_string(),
        )
    }

    fn gc_old_slots(&self, keep: &ActiveReleaseState) {
        let pending_slot = self.load_pending_shell_swap().map(|p| p.slot_name);
        let Ok(rd) = fs::read_dir(&self.root_dir) else {
            return;
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !entry.path().is_dir() || name.starts_with('.') || name == "transactions" {
                continue;
            }
            if keep.active_slot.as_deref() == Some(name.as_str())
                || keep.last_known_good_slot.as_deref() == Some(name.as_str())
                || pending_slot.as_deref() == Some(name.as_str())
            {
                continue;
            }
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn copy_app_bundle_dir(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("/usr/bin/ditto")
            .arg(src)
            .arg(dst)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .with_context(|| format!("ditto {} -> {}", src.display(), dst.display()))?;
        ensure!(
            status.success(),
            "ditto failed copying {} -> {} ({status})",
            src.display(),
            dst.display()
        );
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        fn copy_rec(s: &Path, d: &Path) -> Result<()> {
            fs::create_dir_all(d)?;
            for entry in fs::read_dir(s)? {
                let entry = entry?;
                let sp = entry.path();
                let dp = d.join(entry.file_name());
                if sp.is_dir() {
                    copy_rec(&sp, &dp)?;
                } else {
                    fs::copy(&sp, &dp)?;
                }
            }
            Ok(())
        }
        copy_rec(src, dst)
    }
}

/// Frame helper for writing a length-prefixed binary `HostSurfaceProtocol v1` message (`HSP1`).
pub fn write_surface_frame<W: Write, T: Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    let payload = postcard::to_allocvec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let mut hdr = [0u8; 8];
    hdr[..4].copy_from_slice(b"HSP1");
    hdr[4..8].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    w.write_all(&hdr)?;
    w.write_all(&payload)?;
    w.flush()
}

/// Frame helper for reading a length-prefixed binary `HostSurfaceProtocol v1` message (`HSP1`).
pub fn read_surface_frame<R: Read, T: for<'de> Deserialize<'de>>(
    r: &mut R,
    max_bytes: usize,
) -> io::Result<Option<T>> {
    let mut hdr = [0u8; 8];
    let mut got = 0usize;
    while got < hdr.len() {
        match r.read(&mut hdr[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated HSP1 header",
                ));
            }
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    if &hdr[..4] != b"HSP1" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid HSP1 frame magic",
        ));
    }
    let len = u32::from_be_bytes(hdr[4..8].try_into().unwrap()) as usize;
    if len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("HSP1 frame {len} exceeds cap {max_bytes}"),
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    let msg = postcard::from_bytes(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(Some(msg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use snaildock_domain::{ReleaseArtifactRef, ReleaseArtifactsV2};
    use std::sync::Mutex;

    static TRUST_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn ed25519_sign_verify_tamper_rejection_and_immutable_slots() {
        let _env_guard = TRUST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (pkcs8, pubkey) = generate_ed25519_keypair_pkcs8().unwrap();
        let msg = b"{\"version\":\"0.2.0\"}";
        let sig = sign_bytes_ed25519_pkcs8(&pkcs8, msg).unwrap();
        verify_bytes_ed25519(&pubkey, msg, &sig).unwrap();
        assert!(verify_bytes_ed25519(&pubkey, b"{\"version\":\"0.2.1\"}", &sig).is_err());

        // Test immutable release slots + SHA-256 + blacklist + GC
        let dir = std::env::temp_dir().join(format!("snaildock-slots-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = ReleaseSlotStore::new(&dir);

        let fake_worker = dir.join("worker.bin");
        fs::write(&fake_worker, b"fake-worker-binary-v2").unwrap();
        let sha = sha256_file_hex(&fake_worker).unwrap();

        let manifest = ReleaseManifestV2 {
            version: "0.2.0".into(),
            artifacts: ReleaseArtifactsV2 {
                ui_worker: Some(ReleaseArtifactRef {
                    url: "https://example.com/worker".into(),
                    sha256: sha,
                    size_bytes: 21,
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let mbytes = serde_json::to_vec(&manifest).unwrap();
        let msig = sign_bytes_ed25519_dev(&mbytes);

        // Tampered manifest must be rejected by Ed25519 before staging!
        let mut bad = mbytes.clone();
        bad[0] ^= 0x01;
        assert!(store
            .stage_verified_slot(&bad, &msig, Some(&fake_worker), None, None)
            .is_err());

        let (slot, slot_dir, parsed) = store
            .stage_verified_slot(&mbytes, &msig, Some(&fake_worker), None, None)
            .unwrap();
        assert_eq!(parsed.version, "0.2.0");
        assert!(slot_dir.join("snaildock-ui-worker").is_file());

        store.commit_active_slot(&slot, "0.2.0").unwrap();
        let fb = dir.join("bundled-worker");
        assert_eq!(
            store.resolve_binary("snaildock-ui-worker", &fb),
            slot_dir.join("snaildock-ui-worker")
        );
        // Newer installed shell (0.3.0) must prefer bundled helper over older slot (0.2.0),
        // while older installed shell (0.1.9) must still prefer newer slot (0.2.0).
        assert_eq!(
            store.resolve_binary_for_shell("snaildock-ui-worker", &fb, Some("0.3.0")),
            (fb.clone(), "0.3.0".to_string())
        );
        assert_eq!(
            store.resolve_binary_for_shell("snaildock-ui-worker", &fb, Some("0.1.9")),
            (slot_dir.join("snaildock-ui-worker"), "0.2.0".to_string())
        );

        // Blacklisting 0.2.0 immediately falls back to bundled worker!
        store.blacklist_version("0.2.0", "panic on frame 5").unwrap();
        assert!(store.is_blacklisted("0.2.0"));
        assert_eq!(
            store.blacklist_reason("0.2.0").as_deref(),
            Some("panic on frame 5")
        );
        assert_eq!(store.resolve_binary("snaildock-ui-worker", &fb), fb);

        // Durable hot-upgrade result recording & loading.
        store
            .record_hot_upgrade_result("0.2.0", "rolled_back", Some("probe fail".into()))
            .unwrap();
        let rec = store.load_hot_upgrade_result().unwrap();
        assert_eq!(rec.version, "0.2.0");
        assert_eq!(rec.status, "rolled_back");
        assert_eq!(rec.reason.as_deref(), Some("probe fail"));

        // Failed staging must clean up its `.staging-*` temporary directory instead of leaking it.
        let missing_bin = dir.join("does-not-exist-worker");
        let manifest_fail = ReleaseManifestV2 {
            version: "0.2.1".into(),
            artifacts: ReleaseArtifactsV2 {
                ui_worker: Some(ReleaseArtifactRef {
                    url: "https://example.com/worker2".into(),
                    sha256: "b".repeat(64),
                    size_bytes: 10,
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let fail_bytes = serde_json::to_vec(&manifest_fail).unwrap();
        let fail_sig = sign_bytes_ed25519_dev(&fail_bytes);
        assert!(store
            .stage_verified_slot(&fail_bytes, &fail_sig, Some(&missing_bin), None, None)
            .is_err());
        let leaked: Vec<_> = fs::read_dir(store.root_dir())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".staging-"))
            .collect();
        assert!(
            leaked.is_empty(),
            "failed stage_verified_slot must clean up .staging-* dirs, found {leaked:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn release_trust_policy_rejects_dev_fallback_and_verifies_slot_integrity() {
        let _env_guard = TRUST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("snaildock-trust-pol-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let (prod_pkcs8, prod_pub) = generate_ed25519_keypair_pkcs8().unwrap();
        let prod_pub_hex: String = prod_pub.iter().map(|b| format!("{b:02x}")).collect();
        let worker_bin = dir.join("worker.bin");
        fs::write(&worker_bin, b"signed-worker-payload").unwrap();
        let sha = sha256_file_hex(&worker_bin).unwrap();

        let manifest = ReleaseManifestV2 {
            version: "0.3.0".into(),
            shell_abi_version: snaildock_domain::SHELL_ABI_VERSION + 1,
            update_tier: snaildock_domain::UpdateTier::ShellRequired,
            artifacts: ReleaseArtifactsV2 {
                ui_worker: Some(ReleaseArtifactRef {
                    url: "https://example.invalid/worker".into(),
                    sha256: sha,
                    size_bytes: 21,
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let mbytes = serde_json::to_vec(&manifest).unwrap();
        let dev_sig = sign_bytes_ed25519_dev(&mbytes);
        let prod_sig = sign_bytes_ed25519_pkcs8(&prod_pkcs8, &mbytes).unwrap();

        // Save/restore trust env vars safely within this test.
        let prev_pk = std::env::var_os("SNAILDOCK_TRUSTED_ED25519_PUBKEY_HEX");
        let prev_dev = std::env::var_os("SNAILDOCK_ALLOW_DEV_LOCAL_UPDATE");
        unsafe {
            std::env::remove_var("SNAILDOCK_TRUSTED_ED25519_PUBKEY_HEX");
            std::env::remove_var("SNAILDOCK_ALLOW_DEV_LOCAL_UPDATE");
        }

        // Strict release policy (`allow_dev_fallback = false`) MUST reject when no release key is
        // configured, and MUST trust the built-in official release public key while still rejecting
        // dev-signed manifests.
        assert!(resolve_trusted_ed25519_pubkeys_from_sources(None, None, false).is_err());
        assert_eq!(
            resolve_trusted_ed25519_pubkeys_with_policy(false).unwrap().len(),
            1
        );
        assert!(verify_manifest_with_policy(&mbytes, &dev_sig, false).is_err());

        // Malformed configured pubkey hex MUST be rejected (never silently fallback to dev key).
        unsafe { std::env::set_var("SNAILDOCK_TRUSTED_ED25519_PUBKEY_HEX", "not-valid-hex") };
        assert!(resolve_trusted_ed25519_pubkeys_with_policy(true).is_err());
        assert!(verify_manifest_with_policy(&mbytes, &dev_sig, true).is_err());

        // Configured production pubkey verifies production signature and rejects dev signature!
        unsafe { std::env::set_var("SNAILDOCK_TRUSTED_ED25519_PUBKEY_HEX", &prod_pub_hex) };
        verify_manifest_with_policy(&mbytes, &prod_sig, false).unwrap();
        assert!(verify_manifest_with_policy(&mbytes, &dev_sig, false).is_err());

        // Comma-separated multi-pubkey rotation trusts BOTH old & new keys, rejects third/dev keys,
        // and rejects any malformed key in the list.
        let (rot_pkcs8_b64, rot_pub_hex) = generate_ed25519_keypair_pkcs8_b64_and_hex().unwrap();
        let rot_sig = sign_bytes_ed25519_pkcs8_b64(&rot_pkcs8_b64, &mbytes).unwrap();
        let (rogue_pkcs8_b64, _) = generate_ed25519_keypair_pkcs8_b64_and_hex().unwrap();
        let rogue_sig = sign_bytes_ed25519_pkcs8_b64(&rogue_pkcs8_b64, &mbytes).unwrap();
        unsafe {
            std::env::set_var(
                "SNAILDOCK_TRUSTED_ED25519_PUBKEY_HEX",
                format!("{prod_pub_hex}, {rot_pub_hex}"),
            );
        }
        assert_eq!(resolve_trusted_ed25519_pubkeys_with_policy(false).unwrap().len(), 2);
        verify_manifest_with_policy(&mbytes, &prod_sig, false).unwrap();
        verify_manifest_with_policy(&mbytes, &rot_sig, false).unwrap();
        assert!(verify_manifest_with_policy(&mbytes, &dev_sig, false).is_err());
        assert!(verify_manifest_with_policy(&mbytes, &rogue_sig, false).is_err());

        unsafe {
            std::env::set_var(
                "SNAILDOCK_TRUSTED_ED25519_PUBKEY_HEX",
                format!("{prod_pub_hex},not-hex"),
            );
        }
        assert!(resolve_trusted_ed25519_pubkeys_with_policy(false).is_err());
        unsafe { std::env::set_var("SNAILDOCK_TRUSTED_ED25519_PUBKEY_HEX", " , ") };
        assert!(resolve_trusted_ed25519_pubkeys_with_policy(false).is_err());

        // Restore env before testing slot staging & integrity (dev key active in debug tests).
        unsafe {
            match prev_pk {
                Some(v) => std::env::set_var("SNAILDOCK_TRUSTED_ED25519_PUBKEY_HEX", v),
                None => std::env::remove_var("SNAILDOCK_TRUSTED_ED25519_PUBKEY_HEX"),
            }
            match prev_dev {
                Some(v) => std::env::set_var("SNAILDOCK_ALLOW_DEV_LOCAL_UPDATE", v),
                None => std::env::remove_var("SNAILDOCK_ALLOW_DEV_LOCAL_UPDATE"),
            }
        }

        // Stage a ShellRequired slot (with bumped shell_abi_version) + atomic SnailDock.app copy.
        let store = ReleaseSlotStore::new(&dir);
        let src_app = dir.join("src/SnailDock.app");
        fs::create_dir_all(src_app.join("Contents/MacOS")).unwrap();
        fs::write(src_app.join("Contents/MacOS/snaildock"), b"shell-v030").unwrap();
        let (slot_name, slot_dir, parsed) = store
            .stage_verified_slot_with_app(
                &mbytes,
                &dev_sig,
                Some(&worker_bin),
                None,
                None,
                Some(&src_app),
            )
            .unwrap();
        assert_eq!(parsed.update_tier, snaildock_domain::UpdateTier::ShellRequired);
        assert!(slot_dir.join("SnailDock.app/Contents/MacOS/snaildock").is_file());
        store.verify_slot_integrity(&slot_dir).unwrap();

        // Corrupting a binary in the slot fails verify_slot_integrity, and re-staging replaces it.
        fs::write(slot_dir.join("snaildock-ui-worker"), b"tampered-binary").unwrap();
        assert!(store.verify_slot_integrity(&slot_dir).is_err());
        let (slot_name2, slot_dir2, _) = store
            .stage_verified_slot_with_app(
                &mbytes,
                &dev_sig,
                Some(&worker_bin),
                None,
                None,
                Some(&src_app),
            )
            .unwrap();
        assert_eq!(slot_name2, slot_name);
        store.verify_slot_integrity(&slot_dir2).unwrap();

        // Unlisted extra binary in slot must be rejected by verify_slot_integrity.
        fs::write(slot_dir2.join("snaildock-muxd"), b"unlisted-muxd").unwrap();
        assert!(store.verify_slot_integrity(&slot_dir2).is_err());
        let _ = fs::remove_file(slot_dir2.join("snaildock-muxd"));
        store.verify_slot_integrity(&slot_dir2).unwrap();

        // GC must NEVER delete `releases/transactions/` or a slot referenced by PendingShellBundleSwap!
        let tx = snaildock_domain::UpgradeTransactionRecord {
            tx_id: "tx-gc-guard".into(),
            operation: snaildock_domain::UpgradeOperation::UpgradeVersion,
            state: snaildock_domain::UpgradeTxState::CommittedBundleSyncPending,
            to_version: "0.3.0".into(),
            source_slot: Some(slot_name.clone()),
            ..Default::default()
        };
        store.save_transaction(&tx).unwrap();
        store
            .save_pending_shell_swap(&PendingShellBundleSwap {
                tx_id: "tx-gc-guard".into(),
                version: "0.3.0".into(),
                slot_name: slot_name.clone(),
                staging_app: slot_dir2.join("SnailDock.app"),
                target_app: dir.join("Applications/SnailDock.app"),
                shell_required: true,
                created_at_epoch: 1,
            })
            .unwrap();
        // Commit two newer slots so GC runs; pending swap slot & transactions dir must survive.
        store.commit_active_slot("slot-other-1", "0.3.1").unwrap();
        store.commit_active_slot("slot-other-2", "0.3.2").unwrap();
        assert!(store.load_transaction("tx-gc-guard").is_some());
        assert!(slot_dir2.is_dir(), "pending shell swap slot must survive GC");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_relaunch_state_is_one_shot_and_auto_attempt_guards_against_loops() {
        let dir = std::env::temp_dir().join(format!(
            "snaildock-silent-relaunch-test-{}-{}",
            std::process::id(),
            crate::monotonic_ms()
        ));
        let store = ReleaseSlotStore::new(&dir);
        let now_epoch = chrono::Utc::now().timestamp();

        // Fresh state is consumed exactly once.
        let state = ShellRelaunchState {
            silent: true,
            target_version: Some("0.1.2".into()),
            created_at_epoch: now_epoch,
            frame: Some([120.0, 80.0, 1440.0, 900.0]),
            display_uuid: Some("82611ced-97b2-48a6-b868-df84da6086d6".into()),
            was_fullscreen: true,
            was_borderless_fullscreen: false,
            was_minimized: false,
        };
        store.save_shell_relaunch_state(&state).unwrap();
        let taken = store.take_fresh_shell_relaunch_state(60).unwrap();
        assert_eq!(taken, state);
        assert!(store.take_fresh_shell_relaunch_state(60).is_none());

        // Stale state (> max_age_secs) is ignored and deleted.
        let stale = ShellRelaunchState {
            created_at_epoch: now_epoch - 300,
            ..state.clone()
        };
        store.save_shell_relaunch_state(&stale).unwrap();
        assert!(store.take_fresh_shell_relaunch_state(60).is_none());

        // Auto-relaunch circuit breaker allows at most one attempt per (from -> target) pair.
        assert!(!store.has_attempted_shell_auto_relaunch("0.1.0", "0.1.1"));
        store
            .record_shell_auto_relaunch_attempt("0.1.0", "0.1.1")
            .unwrap();
        assert!(store.has_attempted_shell_auto_relaunch("0.1.0", "0.1.1"));
        assert!(!store.has_attempted_shell_auto_relaunch("0.1.0", "0.1.2"));
        store.clear_shell_auto_relaunch_attempt();
        assert!(!store.has_attempted_shell_auto_relaunch("0.1.0", "0.1.1"));

        let _ = fs::remove_dir_all(&dir);
    }
}
