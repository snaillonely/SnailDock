use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use base64::Engine as _;
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};

use crate::contract::{
    decode_hex_32, encode_hex_lower, parse_json_strict_no_duplicate_keys, parse_release_envelope,
    EnvelopeSignature, ReleaseChannel, ReleaseEnvelope, ReleaseId, ReleasePayload,
    DEV_BUNDLE_ID, ENVELOPE_FORMAT_V2, MAX_ENVELOPE_BYTES, RELEASE_SIGNING_DOMAIN_V2,
    STABLE_BUNDLE_ID,
};
use crate::errors::{ErrorStage, UpdateError, UpdateErrorCode, UpdateResult};

/// Built-in production Ed25519 release verification key (public key ONLY).
pub const DEFAULT_RELEASE_KEY_ID: &str = "release-2026";
pub const DEFAULT_RELEASE_ED25519_PUBKEY_HEX: &str =
    "37b0e0d3ba95979f66883d2881ec0af1aa544cb4942faf744ae52b8f5e5fe197";
pub const DEFAULT_GITHUB_REPO: &str = "snaillonely/SnailDock";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedPublicKey {
    pub key_id: String,
    pub public_key_hex: String,
    #[serde(skip)]
    pub public_key_bytes: [u8; 32],
}

impl TrustedPublicKey {
    pub fn new(key_id: impl Into<String>, public_key_hex: &str) -> UpdateResult<Self> {
        let key_id = key_id.into();
        if key_id.trim().is_empty() {
            return Err(UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::UntrustedKey,
                "trusted key_id must not be empty",
            ));
        }
        let bytes = decode_hex_32(public_key_hex).ok_or_else(|| {
            UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::UntrustedKey,
                format!("invalid 64-hex Ed25519 public key for key_id '{key_id}'"),
            )
        })?;
        Ok(Self {
            key_id,
            public_key_hex: encode_hex_lower(&bytes),
            public_key_bytes: bytes,
        })
    }

    pub fn from_bytes(key_id: impl Into<String>, bytes: [u8; 32]) -> Self {
        Self {
            key_id: key_id.into(),
            public_key_hex: encode_hex_lower(&bytes),
            public_key_bytes: bytes,
        }
    }
}

/// Apple code-signature & notarization enforcement policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppleSignaturePolicy {
    /// Production stable: Developer ID Application + Hardened Runtime + Apple Notarization + pinned Team ID.
    DeveloperIdNotarized,
    /// Local dev with Developer ID cert (skips Apple notarization unless `--notarize` requested).
    DeveloperIdLocal,
    /// Strictly isolated local dev ad-hoc debug profile; NEVER permitted on stable channel.
    IsolatedDevAdHoc,
}

/// Immutable trust anchor compiled into the binary (production) or bound to an isolated dev profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustRoot {
    pub channel: ReleaseChannel,
    pub bundle_id: String,
    pub trusted_keys: Vec<TrustedPublicKey>,
    pub apple_team_id: Option<String>,
    pub apple_signature_policy: AppleSignaturePolicy,
    pub github_repo: String,
}

impl TrustRoot {
    /// Production trust root (Doc 07 §0, §3.1, §11.3).
    ///
    /// - Uses compile-time `SNAILDOCK_RELEASE_ED25519_PUBKEY_HEX` (supports rotation list
    ///   `key_id=hex,key_id2=hex2` or single `hex`), falling back to built-in official key.
    /// - Pinned Apple Team ID from compile-time `SNAILDOCK_APPLE_TEAM_ID` or extracted from the
    ///   running signed bundle when already Developer ID signed.
    /// - NEVER reads runtime environment overrides or dev fallback keys.
    pub fn production(pinned_apple_team_id: Option<String>) -> UpdateResult<Self> {
        let key_spec = option_env!("SNAILDOCK_RELEASE_ED25519_PUBKEY_HEX")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(DEFAULT_RELEASE_ED25519_PUBKEY_HEX);
        let trusted_keys = parse_trusted_key_spec(key_spec)?;
        let team_id = option_env!("SNAILDOCK_APPLE_TEAM_ID")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                pinned_apple_team_id
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
        Ok(Self {
            channel: ReleaseChannel::Stable,
            bundle_id: STABLE_BUNDLE_ID.to_string(),
            trusted_keys,
            apple_team_id: team_id,
            apple_signature_policy: AppleSignaturePolicy::DeveloperIdNotarized,
            github_repo: DEFAULT_GITHUB_REPO.to_string(),
        })
    }

    /// Isolated local development trust root (Doc 07 §4.2).
    /// Strictly refuses `stable` channel or `com.isnailbook.snaildock` bundle_id.
    pub fn dev_profile(
        bundle_id: impl Into<String>,
        trusted_keys: Vec<TrustedPublicKey>,
        apple_team_id: Option<String>,
        apple_signature_policy: AppleSignaturePolicy,
    ) -> UpdateResult<Self> {
        let bundle_id = bundle_id.into();
        if bundle_id == STABLE_BUNDLE_ID {
            return Err(UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::ChannelMismatch,
                "dev profile TrustRoot must not target production stable bundle_id",
            ));
        }
        if trusted_keys.is_empty() {
            return Err(UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::UntrustedKey,
                "dev profile TrustRoot requires at least one dev Ed25519 public key",
            ));
        }
        Ok(Self {
            channel: ReleaseChannel::Dev,
            bundle_id,
            trusted_keys,
            apple_team_id,
            apple_signature_policy,
            github_repo: DEFAULT_GITHUB_REPO.to_string(),
        })
    }

    /// Custom trust root strictly for automated tests (with explicit keys & policy).
    pub fn custom_for_channel(
        channel: ReleaseChannel,
        bundle_id: impl Into<String>,
        trusted_keys: Vec<TrustedPublicKey>,
        apple_team_id: Option<String>,
        apple_signature_policy: AppleSignaturePolicy,
        github_repo: impl Into<String>,
    ) -> UpdateResult<Self> {
        if trusted_keys.is_empty() {
            return Err(UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::UntrustedKey,
                "TrustRoot requires at least one trusted public key",
            ));
        }
        if channel == ReleaseChannel::Stable
            && apple_signature_policy == AppleSignaturePolicy::IsolatedDevAdHoc
        {
            return Err(UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::InvalidCodeSignature,
                "stable channel cannot use IsolatedDevAdHoc policy",
            ));
        }
        Ok(Self {
            channel,
            bundle_id: bundle_id.into(),
            trusted_keys,
            apple_team_id,
            apple_signature_policy,
            github_repo: github_repo.into(),
        })
    }

    /// Verify a raw `snaildock-release.json` envelope end-to-end:
    /// 1. Strict JSON parse of envelope (no duplicate keys, size cap).
    /// 2. Key lookup by `signature.key_id` in pinned `trusted_keys`.
    /// 3. Domain-separated Ed25519 verification on raw payload bytes BEFORE parsing payload.
    /// 4. Strict JSON parse + schema validation of `ReleasePayload`.
    /// 5. Binding checks: `payload.key_id == signature.key_id`, `channel`, `bundle_id`, `apple_team_id`.
    pub fn verify_envelope_bytes(&self, raw_envelope: &[u8]) -> UpdateResult<VerifiedEnvelope> {
        let (envelope, raw_payload) = parse_release_envelope(raw_envelope)?;
        let key = self
            .trusted_keys
            .iter()
            .find(|k| k.key_id == envelope.signature.key_id)
            .ok_or_else(|| {
                UpdateError::new(
                    ErrorStage::Trust,
                    UpdateErrorCode::UntrustedKey,
                    format!(
                        "release signed with untrusted key_id '{}'",
                        envelope.signature.key_id
                    ),
                )
            })?;

        verify_ed25519_release_signature(
            &key.public_key_bytes,
            &raw_payload,
            &envelope.signature.value_b64,
        )?;

        let payload: ReleasePayload =
            parse_json_strict_no_duplicate_keys(&raw_payload, MAX_ENVELOPE_BYTES)?;
        if payload.key_id != envelope.signature.key_id {
            return Err(UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::InvalidSignature,
                format!(
                    "envelope signature key_id '{}' does not match signed payload key_id '{}'",
                    envelope.signature.key_id, payload.key_id
                ),
            ));
        }

        payload.validate()?;

        if payload.channel != self.channel {
            return Err(UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::ChannelMismatch,
                format!(
                    "release channel '{}' does not match trusted channel '{}'",
                    payload.channel.as_str(),
                    self.channel.as_str()
                ),
            ));
        }

        if payload.bundle_id != self.bundle_id {
            return Err(UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::InvalidEnvelope,
                format!(
                    "release bundle_id '{}' does not match trusted bundle_id '{}'",
                    payload.bundle_id, self.bundle_id
                ),
            ));
        }

        if let Some(ref expected_team) = self.apple_team_id {
            if payload.apple_team_id != *expected_team {
                return Err(UpdateError::new(
                    ErrorStage::Trust,
                    UpdateErrorCode::WrongTeam,
                    format!(
                        "release apple_team_id '{}' does not match pinned Team ID '{expected_team}'",
                        payload.apple_team_id
                    ),
                ));
            }
        }

        let release_id = ReleaseId::from_payload_bytes(&raw_payload);
        Ok(VerifiedEnvelope {
            release_id,
            envelope,
            raw_envelope: raw_envelope.to_vec(),
            raw_payload,
            payload,
        })
    }
}

/// An envelope whose Ed25519 signature, schema, channel, bundle ID, and team ID have passed `TrustRoot`.
#[derive(Debug, Clone)]
pub struct VerifiedEnvelope {
    pub release_id: ReleaseId,
    pub envelope: ReleaseEnvelope,
    pub raw_envelope: Vec<u8>,
    pub raw_payload: Vec<u8>,
    pub payload: ReleasePayload,
}

/// Monotonic build anti-downgrade & anti-equivocation check (Doc 07 §3.1).
pub fn check_high_water_monotonic(
    high_water_build: u64,
    high_water_release_id: Option<ReleaseId>,
    candidate_build: u64,
    candidate_release_id: ReleaseId,
) -> UpdateResult<()> {
    if high_water_build == 0 {
        return Ok(());
    }
    if candidate_build < high_water_build {
        return Err(UpdateError::new(
            ErrorStage::Trust,
            UpdateErrorCode::DowngradeRejected,
            format!(
                "refusing downgrade/replay: candidate build {candidate_build} < high-water build {high_water_build}"
            ),
        ));
    }
    if candidate_build == high_water_build {
        if let Some(hw_id) = high_water_release_id {
            if hw_id != candidate_release_id {
                return Err(UpdateError::new(
                    ErrorStage::Trust,
                    UpdateErrorCode::BuildEquivocation,
                    format!(
                        "refusing build reuse: build {candidate_build} already bound to {}, got {}",
                        hw_id.to_hex(),
                        candidate_release_id.to_hex()
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Build the domain-separated message signed by Ed25519: `SnailDock.Release.v2\0 || raw_payload`.
pub fn build_signing_input(raw_payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(RELEASE_SIGNING_DOMAIN_V2.len() + raw_payload.len());
    out.extend_from_slice(RELEASE_SIGNING_DOMAIN_V2);
    out.extend_from_slice(raw_payload);
    out
}

pub fn verify_ed25519_release_signature(
    public_key_32: &[u8; 32],
    raw_payload: &[u8],
    sig_b64: &str,
) -> UpdateResult<()> {
    let sig_bytes = base64::engine::general_purpose::STANDARD
        .decode(sig_b64.trim())
        .map_err(|e| {
            UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::InvalidSignature,
                format!("invalid base64 Ed25519 signature: {e}"),
            )
        })?;
    if sig_bytes.len() != 64 {
        return Err(UpdateError::new(
            ErrorStage::Trust,
            UpdateErrorCode::InvalidSignature,
            format!("Ed25519 signature must be 64 bytes, got {}", sig_bytes.len()),
        ));
    }
    let msg = build_signing_input(raw_payload);
    UnparsedPublicKey::new(&ED25519, public_key_32)
        .verify(&msg, &sig_bytes)
        .map_err(|_| {
            UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::InvalidSignature,
                "Ed25519 release envelope signature verification failed",
            )
        })
}

/// Generate a fresh Ed25519 PKCS#8 v2 keypair `(pkcs8_bytes, public_key_32)`.
pub fn generate_ed25519_keypair() -> UpdateResult<(Vec<u8>, [u8; 32])> {
    let rng = SystemRandom::new();
    let doc = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| {
        UpdateError::new(
            ErrorStage::Trust,
            UpdateErrorCode::Internal,
            "failed to generate Ed25519 PKCS#8 keypair",
        )
    })?;
    let kp = Ed25519KeyPair::from_pkcs8(doc.as_ref()).map_err(|_| {
        UpdateError::new(
            ErrorStage::Trust,
            UpdateErrorCode::Internal,
            "failed to parse generated Ed25519 PKCS#8 keypair",
        )
    })?;
    let mut pub_bytes = [0u8; 32];
    pub_bytes.copy_from_slice(kp.public_key().as_ref());
    Ok((doc.as_ref().to_vec(), pub_bytes))
}

/// Sign a validated `ReleasePayload` into a canonical `ReleaseEnvelope`.
pub fn sign_release_payload(
    pkcs8_private_key: &[u8],
    key_id: &str,
    payload: &ReleasePayload,
) -> UpdateResult<(ReleaseEnvelope, Vec<u8>)> {
    payload.validate()?;
    if payload.key_id != key_id {
        return Err(UpdateError::new(
            ErrorStage::Trust,
            UpdateErrorCode::InvalidEnvelope,
            format!(
                "payload.key_id '{}' must match signing key_id '{key_id}'",
                payload.key_id
            ),
        ));
    }
    let kp = Ed25519KeyPair::from_pkcs8(pkcs8_private_key).map_err(|_| {
        UpdateError::new(
            ErrorStage::Trust,
            UpdateErrorCode::InvalidSignature,
            "invalid Ed25519 PKCS#8 private key",
        )
    })?;
    let raw_payload = serde_json::to_vec_pretty(payload).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Trust,
            UpdateErrorCode::Internal,
            "serialize release payload",
            e,
        )
    })?;
    let msg = build_signing_input(&raw_payload);
    let sig = kp.sign(&msg);
    let envelope = ReleaseEnvelope {
        format: ENVELOPE_FORMAT_V2.to_string(),
        payload_b64: base64::engine::general_purpose::STANDARD.encode(&raw_payload),
        signature: EnvelopeSignature {
            key_id: key_id.to_string(),
            algorithm: "ed25519".to_string(),
            value_b64: base64::engine::general_purpose::STANDARD.encode(sig.as_ref()),
        },
    };
    let raw_envelope = serde_json::to_vec_pretty(&envelope).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Trust,
            UpdateErrorCode::Internal,
            "serialize release envelope",
            e,
        )
    })?;
    Ok((envelope, raw_envelope))
}

pub fn sign_release_payload_b64_key(
    pkcs8_b64: &str,
    key_id: &str,
    payload: &ReleasePayload,
) -> UpdateResult<(ReleaseEnvelope, Vec<u8>)> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(pkcs8_b64.trim())
        .map_err(|e| {
            UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::InvalidSignature,
                format!("invalid base64 PKCS#8 private key: {e}"),
            )
        })?;
    sign_release_payload(&raw, key_id, payload)
}

/// Persistent per-machine dev trust configuration stored strictly inside the isolated dev data dir
/// (e.g. `~/Library/Application Support/SnailDockDev/dev-trust/`). Never committed to git.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevTrustProfileFile {
    pub bundle_id: String,
    pub key_id: String,
    pub public_key_hex: String,
    pub apple_team_id: Option<String>,
    pub apple_signature_policy: AppleSignaturePolicy,
}

/// Initialize or load an isolated local dev trust profile & private signing key (`0600`).
pub fn init_or_load_dev_trust_profile(
    dev_data_dir: &Path,
    bundle_id: Option<&str>,
    apple_team_id: Option<String>,
    apple_signature_policy: AppleSignaturePolicy,
) -> UpdateResult<(DevTrustProfileFile, Vec<u8>)> {
    let bundle_id_override = bundle_id;
    let bundle_id = bundle_id.unwrap_or(DEV_BUNDLE_ID);
    if bundle_id == STABLE_BUNDLE_ID {
        return Err(UpdateError::new(
            ErrorStage::Trust,
            UpdateErrorCode::ChannelMismatch,
            "dev trust profile must not use stable bundle_id",
        ));
    }
    let dir = dev_data_dir.join("dev-trust");
    fs::create_dir_all(&dir).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Trust,
            UpdateErrorCode::PermissionDenied,
            format!("create dev-trust dir {}", dir.display()),
            e,
        )
    })?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    let key_path = dir.join("dev-ed25519.pkcs8");
    let prof_path = dir.join("profile.json");

    if prof_path.is_file() != key_path.is_file() {
        return Err(UpdateError::new(
            ErrorStage::Trust,
            UpdateErrorCode::InvalidSignature,
            format!(
                "incomplete pre-established dev trust profile under {} (profile={} key={}); refusing to regenerate over existing trust root",
                dir.display(),
                prof_path.is_file(),
                key_path.is_file()
            ),
        ));
    }

    if key_path.is_file() && prof_path.is_file() {
        let priv_bytes = fs::read(&key_path).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Trust,
                UpdateErrorCode::PermissionDenied,
                format!("read dev key {}", key_path.display()),
                e,
            )
        })?;
        let prof_bytes = fs::read(&prof_path).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Trust,
                UpdateErrorCode::PermissionDenied,
                format!("read dev profile {}", prof_path.display()),
                e,
            )
        })?;
        let prof: DevTrustProfileFile =
            parse_json_strict_no_duplicate_keys(&prof_bytes, 64 * 1024)?;
        if let Some(req_bid) = bundle_id_override {
            if prof.bundle_id != req_bid {
                return Err(UpdateError::new(
                    ErrorStage::Trust,
                    UpdateErrorCode::ChannelMismatch,
                    format!(
                        "pre-established dev trust bundle_id '{}' does not match requested '{req_bid}'; refusing to overwrite existing trust root",
                        prof.bundle_id
                    ),
                ));
            }
        }
        let policy_rank = |p: AppleSignaturePolicy| match p {
            AppleSignaturePolicy::IsolatedDevAdHoc => 1u8,
            AppleSignaturePolicy::DeveloperIdLocal => 2u8,
            AppleSignaturePolicy::DeveloperIdNotarized => 3u8,
        };
        if policy_rank(apple_signature_policy) < policy_rank(prof.apple_signature_policy) {
            return Err(UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::InvalidSignature,
                format!(
                    "refusing to weaken pre-established dev trust policy ({:?} -> {:?})",
                    prof.apple_signature_policy, apple_signature_policy
                ),
            ));
        }
        if let (Some(existing_team), Some(req_team)) =
            (prof.apple_team_id.as_deref(), apple_team_id.as_deref())
        {
            if existing_team != req_team {
                return Err(UpdateError::new(
                    ErrorStage::Trust,
                    UpdateErrorCode::WrongTeam,
                    format!(
                        "pre-established dev trust apple_team_id '{existing_team}' conflicts with requested '{req_team}'"
                    ),
                ));
            }
        }
        // Pre-established trust root is returned READ-ONLY without rewriting profile.json (R10)!
        return Ok((prof, priv_bytes));
    }

    let (priv_bytes, pub_bytes) = generate_ed25519_keypair()?;
    let prof = DevTrustProfileFile {
        bundle_id: bundle_id.to_string(),
        key_id: "dev-local-1".to_string(),
        public_key_hex: encode_hex_lower(&pub_bytes),
        apple_team_id,
        apple_signature_policy,
    };
    snaildock_sys::write_atomic_durable(&key_path, &priv_bytes).map_err(|e| {
        UpdateError::with_source(ErrorStage::Trust, UpdateErrorCode::PermissionDenied, "write dev key", e)
    })?;
    let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
    let prof_json = serde_json::to_vec_pretty(&prof).map_err(|e| {
        UpdateError::with_source(ErrorStage::Trust, UpdateErrorCode::Internal, "serialize dev profile", e)
    })?;
    snaildock_sys::write_atomic_durable(&prof_path, &prof_json).map_err(|e| {
        UpdateError::with_source(ErrorStage::Trust, UpdateErrorCode::PermissionDenied, "write dev profile", e)
    })?;
    Ok((prof, priv_bytes))
}

/// Load a read-only dev `TrustRoot` from `<dev_data_dir>/dev-trust/profile.json` if configured.
pub fn load_dev_trust_root(dev_data_dir: &Path) -> UpdateResult<Option<TrustRoot>> {
    let prof_path = dev_data_dir.join("dev-trust/profile.json");
    if !prof_path.is_file() {
        return Ok(None);
    }
    let raw = fs::read(&prof_path).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Trust,
            UpdateErrorCode::PermissionDenied,
            format!("read {}", prof_path.display()),
            e,
        )
    })?;
    let prof: DevTrustProfileFile = parse_json_strict_no_duplicate_keys(&raw, 64 * 1024)?;
    let key = TrustedPublicKey::new(&prof.key_id, &prof.public_key_hex)?;
    Ok(Some(TrustRoot::dev_profile(
        prof.bundle_id,
        vec![key],
        prof.apple_team_id,
        prof.apple_signature_policy,
    )?))
}

pub const LOCAL_UPGRADE_KEY_ID_PREFIX: &str = "local-";
pub const DEFAULT_LOCAL_UPGRADE_KEY_ID: &str = "local-upgrade-1";

pub fn is_local_upgrade_key_id(key_id: &str) -> bool {
    key_id.starts_with(LOCAL_UPGRADE_KEY_ID_PREFIX)
}

/// Persistent per-machine local upgrade trust profile for directly upgrading `SnailDock.app`
/// (`com.isnailbook.snaildock`) via `snaildock update import-local` / `hot_upgrade_macos.sh`.
/// Stored strictly inside `<data_dir>/local-trust/` (`0700` dir) and never accepted for remote
/// GitHub feeds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalTrustProfileFile {
    pub bundle_id: String,
    pub key_id: String,
    pub public_key_hex: String,
    pub apple_team_id: Option<String>,
    pub apple_signature_policy: AppleSignaturePolicy,
}

/// Initialize or load a per-machine local upgrade trust profile & private signing key (`0600`)
/// targeting `STABLE_BUNDLE_ID` (`SnailDock.app`), requiring real Apple Developer ID signing.
pub fn init_or_load_local_trust_profile(
    data_dir: &Path,
    apple_team_id: Option<String>,
    apple_signature_policy: AppleSignaturePolicy,
) -> UpdateResult<(LocalTrustProfileFile, Vec<u8>)> {
    if apple_signature_policy == AppleSignaturePolicy::IsolatedDevAdHoc {
        return Err(UpdateError::new(
            ErrorStage::Trust,
            UpdateErrorCode::InvalidCodeSignature,
            "local upgrade trust for SnailDock.app requires Apple Developer ID signing (ad-hoc forbidden)",
        ));
    }
    let dir = data_dir.join("local-trust");
    fs::create_dir_all(&dir).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Trust,
            UpdateErrorCode::PermissionDenied,
            format!("create local-trust dir {}", dir.display()),
            e,
        )
    })?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    let key_path = dir.join("local-ed25519.pkcs8");
    let prof_path = dir.join("profile.json");

    if prof_path.is_file() != key_path.is_file() {
        return Err(UpdateError::new(
            ErrorStage::Trust,
            UpdateErrorCode::InvalidSignature,
            format!(
                "incomplete pre-established local trust profile under {} (profile={} key={}); refusing to regenerate over existing trust root",
                dir.display(),
                prof_path.is_file(),
                key_path.is_file()
            ),
        ));
    }

    if key_path.is_file() && prof_path.is_file() {
        let priv_bytes = fs::read(&key_path).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Trust,
                UpdateErrorCode::PermissionDenied,
                format!("read local key {}", key_path.display()),
                e,
            )
        })?;
        let prof_bytes = fs::read(&prof_path).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Trust,
                UpdateErrorCode::PermissionDenied,
                format!("read local profile {}", prof_path.display()),
                e,
            )
        })?;
        let prof: LocalTrustProfileFile =
            parse_json_strict_no_duplicate_keys(&prof_bytes, 64 * 1024)?;
        if prof.bundle_id != STABLE_BUNDLE_ID {
            return Err(UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::ChannelMismatch,
                format!(
                    "pre-established local trust bundle_id '{}' != '{}'",
                    prof.bundle_id, STABLE_BUNDLE_ID
                ),
            ));
        }
        if !is_local_upgrade_key_id(&prof.key_id) {
            return Err(UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::UntrustedKey,
                format!(
                    "local trust key_id '{}' must start with '{}'",
                    prof.key_id, LOCAL_UPGRADE_KEY_ID_PREFIX
                ),
            ));
        }
        if prof.apple_signature_policy == AppleSignaturePolicy::IsolatedDevAdHoc {
            return Err(UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::InvalidCodeSignature,
                "local trust profile must not use IsolatedDevAdHoc policy",
            ));
        }
        let policy_rank = |p: AppleSignaturePolicy| match p {
            AppleSignaturePolicy::IsolatedDevAdHoc => 1u8,
            AppleSignaturePolicy::DeveloperIdLocal => 2u8,
            AppleSignaturePolicy::DeveloperIdNotarized => 3u8,
        };
        if policy_rank(apple_signature_policy) < policy_rank(prof.apple_signature_policy) {
            return Err(UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::InvalidSignature,
                format!(
                    "refusing to weaken pre-established local trust policy ({:?} -> {:?})",
                    prof.apple_signature_policy, apple_signature_policy
                ),
            ));
        }
        if let (Some(existing_team), Some(req_team)) =
            (prof.apple_team_id.as_deref(), apple_team_id.as_deref())
        {
            if existing_team != req_team {
                return Err(UpdateError::new(
                    ErrorStage::Trust,
                    UpdateErrorCode::WrongTeam,
                    format!(
                        "pre-established local trust apple_team_id '{existing_team}' conflicts with requested '{req_team}'"
                    ),
                ));
            }
        }
        return Ok((prof, priv_bytes));
    }

    let (priv_bytes, pub_bytes) = generate_ed25519_keypair()?;
    let prof = LocalTrustProfileFile {
        bundle_id: STABLE_BUNDLE_ID.to_string(),
        key_id: DEFAULT_LOCAL_UPGRADE_KEY_ID.to_string(),
        public_key_hex: encode_hex_lower(&pub_bytes),
        apple_team_id,
        apple_signature_policy,
    };
    snaildock_sys::write_atomic_durable(&key_path, &priv_bytes).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Trust,
            UpdateErrorCode::PermissionDenied,
            "write local key",
            e,
        )
    })?;
    let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
    let prof_json = serde_json::to_vec_pretty(&prof).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Trust,
            UpdateErrorCode::Internal,
            "serialize local profile",
            e,
        )
    })?;
    snaildock_sys::write_atomic_durable(&prof_path, &prof_json).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Trust,
            UpdateErrorCode::PermissionDenied,
            "write local profile",
            e,
        )
    })?;
    Ok((prof, priv_bytes))
}

/// Load the read-only local upgrade public key from `<data_dir>/local-trust/profile.json` if configured.
pub fn load_local_trust_key(
    data_dir: &Path,
) -> UpdateResult<Option<(TrustedPublicKey, LocalTrustProfileFile)>> {
    let prof_path = data_dir.join("local-trust/profile.json");
    if !prof_path.is_file() {
        return Ok(None);
    }
    let raw = fs::read(&prof_path).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Trust,
            UpdateErrorCode::PermissionDenied,
            format!("read {}", prof_path.display()),
            e,
        )
    })?;
    let prof: LocalTrustProfileFile = parse_json_strict_no_duplicate_keys(&raw, 64 * 1024)?;
    if prof.bundle_id != STABLE_BUNDLE_ID {
        return Err(UpdateError::new(
            ErrorStage::Trust,
            UpdateErrorCode::ChannelMismatch,
            format!(
                "local trust bundle_id '{}' != '{}'",
                prof.bundle_id, STABLE_BUNDLE_ID
            ),
        ));
    }
    if !is_local_upgrade_key_id(&prof.key_id) {
        return Err(UpdateError::new(
            ErrorStage::Trust,
            UpdateErrorCode::UntrustedKey,
            format!(
                "local trust key_id '{}' must start with '{}'",
                prof.key_id, LOCAL_UPGRADE_KEY_ID_PREFIX
            ),
        ));
    }
    if prof.apple_signature_policy == AppleSignaturePolicy::IsolatedDevAdHoc {
        return Err(UpdateError::new(
            ErrorStage::Trust,
            UpdateErrorCode::InvalidCodeSignature,
            "local trust profile must not use IsolatedDevAdHoc policy",
        ));
    }
    let key = TrustedPublicKey::new(&prof.key_id, &prof.public_key_hex)?;
    Ok(Some((key, prof)))
}

/// Parse either `<hex>` (defaults to `DEFAULT_RELEASE_KEY_ID`) or comma-separated `key_id=hex` pairs.
pub fn parse_trusted_key_spec(spec: &str) -> UpdateResult<Vec<TrustedPublicKey>> {
    let mut out = Vec::new();
    for raw in spec.split(',') {
        let part = raw.trim();
        if part.is_empty() {
            continue;
        }
        let (key_id, hex) = match part.split_once('=') {
            Some((id, h)) => (id.trim(), h.trim()),
            None => (DEFAULT_RELEASE_KEY_ID, part),
        };
        if is_local_upgrade_key_id(key_id) {
            return Err(UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::UntrustedKey,
                format!("official release key_id '{key_id}' must not use reserved 'local-' prefix"),
            ));
        }
        let key = TrustedPublicKey::new(key_id, hex)?;
        if !out.iter().any(|k: &TrustedPublicKey| k.key_id == key.key_id) {
            out.push(key);
        }
    }
    if out.is_empty() {
        return Err(UpdateError::new(
            ErrorStage::Trust,
            UpdateErrorCode::UntrustedKey,
            "trusted Ed25519 key specification is empty",
        ));
    }
    Ok(out)
}
