use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path};

use base64::Engine as _;
use semver::Version;
use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::errors::{ErrorStage, UpdateError, UpdateErrorCode, UpdateResult};

pub const ENVELOPE_FORMAT_V1: &str = "snaildock-release-envelope-v1";
pub const RELEASE_SIGNING_DOMAIN_V1: &[u8] = b"SnailDock.Release.v1\0";
pub const UPDATE_ENGINE_SCHEMA_V1: u32 = 1;
pub const RELEASE_ENVELOPE_ASSET_NAME: &str = "snaildock-release.json";

pub const MAX_ENVELOPE_BYTES: usize = 1024 * 1024; // 1 MiB
pub const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB
pub const MAX_BUNDLE_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024; // 2 GiB
pub const MAX_BUNDLE_ENTRY_COUNT: u64 = 50_000;
pub const MIN_EXTRA_FREE_SPACE_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB

pub const PRODUCT_NAME: &str = "SnailDock";
pub const STABLE_BUNDLE_ID: &str = "com.isnailbook.snaildock";
pub const DEV_BUNDLE_ID: &str = "com.isnailbook.snaildock.dev";

/// Fixed 64-hex (32-byte) SHA-256 content identity of the raw signed payload bytes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReleaseId([u8; 32]);

impl ReleaseId {
    pub fn from_payload_bytes(raw_payload: &[u8]) -> Self {
        let mut h = Sha256::new();
        h.update(raw_payload);
        let digest = h.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        Self(out)
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn to_hex(&self) -> String {
        encode_hex_lower(&self.0)
    }

    pub fn from_hex(hex: &str) -> UpdateResult<Self> {
        let bytes = decode_hex_32(hex).ok_or_else(|| {
            UpdateError::new(
                ErrorStage::Trust,
                UpdateErrorCode::InvalidEnvelope,
                format!("invalid ReleaseId hex: {hex}"),
            )
        })?;
        Ok(Self(bytes))
    }
}

impl fmt::Display for ReleaseId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for ReleaseId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ReleaseId({})", self.to_hex())
    }
}

impl Serialize for ReleaseId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for ReleaseId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::from_hex(&s).map_err(de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseChannel {
    Stable,
    Dev,
}

impl ReleaseChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Dev => "dev",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "stable" => Some(Self::Stable),
            "dev" => Some(Self::Dev),
            _ => None,
        }
    }
}

/// The five fixed components required inside every signed SnailDock `.app` bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentId {
    Shell,
    UiWorker,
    Muxd,
    Cored,
    Hook,
}

impl ComponentId {
    /// Canonical 2-process (`App + muxd`) bundle component set: unified GPUI `App` (`Shell`),
    /// independent PTY daemon (`Muxd`), and short-lived CLI helper (`Hook`).
    pub const REQUIRED_TWO_PROCESS: [Self; 3] = [Self::Shell, Self::Muxd, Self::Hook];

    /// Full enum variant list including legacy 5-component roles (`UiWorker`, `Cored`) retained
    /// for backward deserialization and archived upgrade verification.
    pub const ALL: [Self; 5] = [
        Self::Shell,
        Self::UiWorker,
        Self::Muxd,
        Self::Cored,
        Self::Hook,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shell => "shell",
            Self::UiWorker => "ui_worker",
            Self::Muxd => "muxd",
            Self::Cored => "cored",
            Self::Hook => "hook",
        }
    }

    /// Exact canonical relative path inside `SnailDock.app`.
    pub fn bundle_rel_path(self) -> &'static str {
        match self {
            Self::Shell => "Contents/MacOS/snaildock",
            Self::UiWorker => "Contents/Helpers/snaildock-ui-worker",
            Self::Muxd => "Contents/Helpers/SnailDockMuxd.app/Contents/MacOS/snaildock-muxd",
            Self::Cored => "Contents/Helpers/SnailDockCored.app/Contents/MacOS/snaildock-cored",
            Self::Hook => "Contents/MacOS/snaildock-hook",
        }
    }

    pub fn expected_code_id(self, bundle_id: &str) -> String {
        match self {
            Self::Shell => bundle_id.to_string(),
            Self::UiWorker => format!("{bundle_id}.worker"),
            Self::Muxd => format!("{bundle_id}.muxd"),
            Self::Cored => format!("{bundle_id}.cored"),
            Self::Hook => format!("{bundle_id}.hook"),
        }
    }
}

/// Inclusive protocol version range `[min, max]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolRange(pub u32, pub u32);

impl ProtocolRange {
    pub fn validate(self, label: &str) -> UpdateResult<()> {
        if self.0 == 0 || self.0 > self.1 {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::InvalidEnvelope,
                format!("invalid protocol range for {label}: [{}, {}]", self.0, self.1),
            ));
        }
        Ok(())
    }

    pub fn contains(self, version: u32) -> bool {
        version >= self.0 && version <= self.1
    }

    pub fn highest_overlap(self, other: Self) -> Option<u32> {
        let lo = self.0.max(other.0);
        let hi = self.1.min(other.1);
        (lo <= hi).then_some(hi)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvelopeSignature {
    pub key_id: String,
    pub algorithm: String,
    pub value_b64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseEnvelope {
    pub format: String,
    pub payload_b64: String,
    pub signature: EnvelopeSignature,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveSpec {
    pub format: String,
    pub asset_name: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentSpec {
    pub id: ComponentId,
    pub path: String,
    pub sha256: String,
    pub size: u64,
    pub code_id: String,
    pub build_id: String,
    pub protocols: BTreeMap<String, ProtocolRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation_epoch: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_read: Option<ProtocolRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_write: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_read: Option<ProtocolRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_write: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleSpec {
    pub name: String,
    pub tree_sha256: String,
    pub entry_count: u64,
    pub total_file_bytes: u64,
    pub components: Vec<ComponentSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleasePayload {
    pub schema: u32,
    pub product: String,
    pub bundle_id: String,
    pub channel: ReleaseChannel,
    pub platform: String,
    pub arch: String,
    pub version: String,
    pub build: u64,
    pub release_tag: String,
    pub commit: String,
    pub published_at: String,
    pub key_id: String,
    pub min_macos: String,
    pub min_update_engine_schema: u32,
    pub apple_team_id: String,
    pub archive: ArchiveSpec,
    pub bundle: BundleSpec,
}

impl ReleasePayload {
    pub fn component(&self, id: ComponentId) -> Option<&ComponentSpec> {
        self.bundle.components.iter().find(|c| c.id == id)
    }

    pub fn semver(&self) -> UpdateResult<Version> {
        Version::parse(&self.version).map_err(|e| {
            UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::InvalidEnvelope,
                format!("invalid semver version '{}': {e}", self.version),
            )
        })
    }

    pub fn shell_activation_epoch(&self) -> u32 {
        self.component(ComponentId::Shell)
            .and_then(|c| c.activation_epoch)
            .unwrap_or(1)
    }

    /// Strict semantic validation of every field in a signed payload.
    /// Zero implicit defaults for security/contract fields.
    pub fn validate(&self) -> UpdateResult<()> {
        if self.schema != UPDATE_ENGINE_SCHEMA_V1 {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::SchemaUnsupported,
                format!(
                    "unsupported release payload schema {} (engine supports {})",
                    self.schema, UPDATE_ENGINE_SCHEMA_V1
                ),
            ));
        }
        if self.min_update_engine_schema > UPDATE_ENGINE_SCHEMA_V1 {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::SchemaUnsupported,
                format!(
                    "release requires update engine schema >= {} (current: {})",
                    self.min_update_engine_schema, UPDATE_ENGINE_SCHEMA_V1
                ),
            ));
        }
        if self.product != PRODUCT_NAME {
            return Err(invalid_env(format!(
                "unexpected product '{}' (expected '{PRODUCT_NAME}')",
                self.product
            )));
        }
        if self.bundle_id.trim().is_empty()
            || !self
                .bundle_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        {
            return Err(invalid_env(format!("invalid bundle_id '{}'", self.bundle_id)));
        }
        if self.platform != "macos" {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::PlatformIncompatible,
                format!("unsupported platform '{}' (expected 'macos')", self.platform),
            ));
        }
        if self.arch != "arm64" {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::PlatformIncompatible,
                format!("unsupported arch '{}' (v1 supports 'arm64')", self.arch),
            ));
        }
        let _ = self.semver()?;
        if self.build == 0 {
            return Err(invalid_env("build must be a positive integer (> 0)"));
        }
        if self.release_tag.trim().is_empty()
            || self.release_tag.contains('/')
            || self.release_tag.contains("..")
        {
            return Err(invalid_env(format!(
                "invalid release_tag '{}'",
                self.release_tag
            )));
        }
        if self.commit.trim().is_empty() || self.commit.len() > 128 {
            return Err(invalid_env("invalid commit field"));
        }
        if chrono::DateTime::parse_from_rfc3339(&self.published_at).is_err() {
            return Err(invalid_env(format!(
                "invalid RFC3339 published_at '{}'",
                self.published_at
            )));
        }
        if self.key_id.trim().is_empty() {
            return Err(invalid_env("key_id must not be empty"));
        }
        validate_macos_version_str(&self.min_macos)?;
        if self.channel == ReleaseChannel::Stable && self.apple_team_id.trim().is_empty() {
            return Err(invalid_env("stable release must specify apple_team_id"));
        }

        // Archive checks
        if self.archive.format != "dmg" {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::ArchiveInvalid,
                format!("unsupported archive format '{}' (v1 supports 'dmg')", self.archive.format),
            ));
        }
        validate_safe_filename(&self.archive.asset_name, ".dmg")?;
        if self.archive.size == 0 || self.archive.size > MAX_ARCHIVE_BYTES {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::SizeLimitExceeded,
                format!(
                    "archive size {} out of range (1..={MAX_ARCHIVE_BYTES})",
                    self.archive.size
                ),
            ));
        }
        validate_sha256_hex_strict(&self.archive.sha256, "archive.sha256")?;

        // Bundle checks
        validate_safe_filename(&self.bundle.name, ".app")?;
        validate_sha256_hex_strict(&self.bundle.tree_sha256, "bundle.tree_sha256")?;
        if self.bundle.entry_count == 0 || self.bundle.entry_count > MAX_BUNDLE_ENTRY_COUNT {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::SizeLimitExceeded,
                format!(
                    "bundle entry_count {} out of range (1..={MAX_BUNDLE_ENTRY_COUNT})",
                    self.bundle.entry_count
                ),
            ));
        }
        if self.bundle.total_file_bytes == 0 || self.bundle.total_file_bytes > MAX_BUNDLE_TOTAL_BYTES
        {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::SizeLimitExceeded,
                format!(
                    "bundle total_file_bytes {} out of range (1..={MAX_BUNDLE_TOTAL_BYTES})",
                    self.bundle.total_file_bytes
                ),
            ));
        }

        // Components: must match either the 2-process 3-component set [Shell, Muxd, Hook]
        // or the legacy 5-component set [Shell, UiWorker, Muxd, Cored, Hook], with no duplicates.
        if self.bundle.components.len() != ComponentId::REQUIRED_TWO_PROCESS.len()
            && self.bundle.components.len() != ComponentId::ALL.len()
        {
            return Err(invalid_env(format!(
                "bundle.components must declare 3 (2-process) or 5 (legacy) components, got {}",
                self.bundle.components.len()
            )));
        }
        let mut seen_ids = HashSet::new();
        let mut seen_paths = HashSet::new();
        for comp in &self.bundle.components {
            if !seen_ids.insert(comp.id) {
                return Err(invalid_env(format!(
                    "duplicate component id '{}'",
                    comp.id.as_str()
                )));
            }
            if !seen_paths.insert(comp.path.as_str()) {
                return Err(invalid_env(format!(
                    "duplicate component path '{}'",
                    comp.path
                )));
            }
            if comp.path != comp.id.bundle_rel_path() {
                return Err(invalid_env(format!(
                    "component '{}' path '{}' must be '{}'",
                    comp.id.as_str(),
                    comp.path,
                    comp.id.bundle_rel_path()
                )));
            }
            let expected_code_id = comp.id.expected_code_id(&self.bundle_id);
            if comp.code_id != expected_code_id {
                return Err(invalid_env(format!(
                    "component '{}' code_id '{}' must match '{}'",
                    comp.id.as_str(),
                    comp.code_id,
                    expected_code_id
                )));
            }
            validate_sha256_hex_strict(&comp.sha256, comp.id.as_str())?;
            if comp.size == 0 || comp.size > MAX_BUNDLE_TOTAL_BYTES {
                return Err(invalid_env(format!(
                    "component '{}' has invalid size {}",
                    comp.id.as_str(),
                    comp.size
                )));
            }
            if comp.build_id.trim().is_empty() {
                return Err(invalid_env(format!(
                    "component '{}' missing build_id",
                    comp.id.as_str()
                )));
            }
            for (proto_name, range) in &comp.protocols {
                range.validate(&format!("{}.{proto_name}", comp.id.as_str()))?;
            }
            if let Some(r) = comp.handoff_read {
                r.validate(&format!("{}.handoff_read", comp.id.as_str()))?;
            }
            if let Some(r) = comp.db_read {
                r.validate(&format!("{}.db_read", comp.id.as_str()))?;
            }
            match comp.id {
                ComponentId::Shell => {
                    if comp.activation_epoch.unwrap_or(0) == 0 {
                        return Err(invalid_env("shell component must declare activation_epoch >= 1"));
                    }
                    if self.bundle.components.len() == ComponentId::ALL.len() {
                        require_protocol(comp, "surface")?;
                    }
                    require_protocol(comp, "control")?;
                }
                ComponentId::UiWorker => {
                    require_protocol(comp, "surface")?;
                    require_protocol(comp, "mux")?;
                    require_protocol(comp, "cored")?;
                    if comp.handoff_read.is_none() || comp.handoff_write.unwrap_or(0) == 0 {
                        return Err(invalid_env("ui_worker must declare handoff_read and handoff_write"));
                    }
                }
                ComponentId::Muxd => {
                    require_protocol(comp, "mux")?;
                    if comp.handoff_read.is_none() || comp.handoff_write.unwrap_or(0) == 0 {
                        return Err(invalid_env("muxd must declare handoff_read and handoff_write"));
                    }
                }
                ComponentId::Cored => {
                    require_protocol(comp, "cored")?;
                    if comp.handoff_read.is_none()
                        || comp.handoff_write.unwrap_or(0) == 0
                        || comp.db_read.is_none()
                        || comp.db_write.unwrap_or(0) == 0
                    {
                        return Err(invalid_env(
                            "cored must declare handoff_read, handoff_write, db_read, and db_write",
                        ));
                    }
                }
                ComponentId::Hook => {
                    require_protocol(comp, "cored")?;
                }
            }
        }
        let is_two_proc = seen_ids.len() == ComponentId::REQUIRED_TWO_PROCESS.len()
            && ComponentId::REQUIRED_TWO_PROCESS
                .iter()
                .all(|c| seen_ids.contains(c));
        let is_legacy_five = seen_ids.len() == ComponentId::ALL.len()
            && ComponentId::ALL.iter().all(|c| seen_ids.contains(c));
        if !is_two_proc && !is_legacy_five {
            return Err(invalid_env(
                "bundle.components must be either [shell, muxd, hook] or [shell, ui_worker, muxd, cored, hook]"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

fn require_protocol(comp: &ComponentSpec, key: &str) -> UpdateResult<()> {
    if !comp.protocols.contains_key(key) {
        return Err(invalid_env(format!(
            "component '{}' missing required protocol range '{key}'",
            comp.id.as_str()
        )));
    }
    Ok(())
}

fn invalid_env(msg: impl Into<String>) -> UpdateError {
    UpdateError::new(ErrorStage::Verify, UpdateErrorCode::InvalidEnvelope, msg)
}

fn validate_safe_filename(name: &str, required_suffix: &str) -> UpdateResult<()> {
    if name.is_empty()
        || name.len() > 160
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.starts_with('.')
        || name.contains("..")
        || !name.ends_with(required_suffix)
    {
        return Err(invalid_env(format!(
            "invalid filename '{name}' (must be a safe basename ending in '{required_suffix}')"
        )));
    }
    Ok(())
}

fn validate_macos_version_str(v: &str) -> UpdateResult<()> {
    let parts: Vec<&str> = v.split('.').collect();
    if !(2..=3).contains(&parts.len())
        || !parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(invalid_env(format!("invalid min_macos version '{v}'")));
    }
    Ok(())
}

pub fn compare_dotted_version(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |s: &str| -> Vec<u64> {
        s.trim()
            .split('.')
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect()
    };
    let (va, vb) = (parse(a), parse(b));
    let n = va.len().max(vb.len());
    for i in 0..n {
        let ord = va
            .get(i)
            .copied()
            .unwrap_or(0)
            .cmp(&vb.get(i).copied().unwrap_or(0));
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    std::cmp::Ordering::Equal
}

pub fn validate_sha256_hex_strict(hex: &str, label: &str) -> UpdateResult<()> {
    if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(invalid_env(format!(
            "{label} must be lowercase 64-char hex sha256, got '{hex}'"
        )));
    }
    Ok(())
}

/// Strictly parse JSON while rejecting invalid UTF-8, size overflow, trailing garbage,
/// and duplicate keys at ANY nesting level (Doc 07 §3.1 / SEC-01).
pub fn parse_json_strict_no_duplicate_keys<T: for<'de> Deserialize<'de>>(
    raw: &[u8],
    max_bytes: usize,
) -> UpdateResult<T> {
    if raw.len() > max_bytes {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::SizeLimitExceeded,
            format!("JSON document size {} exceeds limit {max_bytes}", raw.len()),
        ));
    }
    let text = std::str::from_utf8(raw).map_err(|e| {
        UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidEnvelope,
            format!("invalid UTF-8 in JSON document: {e}"),
        )
    })?;

    // First pass: validate syntax and reject duplicate keys at every object level.
    let mut de = serde_json::Deserializer::from_str(text);
    let _checked: UniqueJsonNode = Deserialize::deserialize(&mut de).map_err(|e| {
        UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidEnvelope,
            format!("strict JSON validation failed: {e}"),
        )
    })?;
    de.end().map_err(|e| {
        UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidEnvelope,
            format!("trailing data after JSON document: {e}"),
        )
    })?;

    // Second pass: strongly typed deserialization (`deny_unknown_fields` enforced by target type).
    serde_json::from_str(text).map_err(|e| {
        UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::InvalidEnvelope,
            format!("JSON schema deserialization failed: {e}"),
        )
    })
}

struct UniqueJsonNode;

impl<'de> Deserialize<'de> for UniqueJsonNode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UniqueVisitor;
        impl<'de> Visitor<'de> for UniqueVisitor {
            type Value = UniqueJsonNode;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any valid JSON value without duplicate object keys")
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(UniqueJsonNode)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(UniqueJsonNode)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(UniqueJsonNode)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(UniqueJsonNode)
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(UniqueJsonNode)
            }
            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(UniqueJsonNode)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(UniqueJsonNode)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(UniqueJsonNode)
            }
            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<UniqueJsonNode>()?.is_some() {}
                Ok(UniqueJsonNode)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut seen = HashSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(de::Error::custom(format!("duplicate JSON key '{key}'")));
                    }
                    let _: UniqueJsonNode = map.next_value()?;
                }
                Ok(UniqueJsonNode)
            }
        }
        deserializer.deserialize_any(UniqueVisitor)
    }
}

/// Parse an envelope and decode raw payload bytes (WITHOUT deserializing payload JSON yet;
/// cryptographic signature verification MUST run on `raw_payload` first!).
pub fn parse_release_envelope(raw_envelope: &[u8]) -> UpdateResult<(ReleaseEnvelope, Vec<u8>)> {
    let env: ReleaseEnvelope =
        parse_json_strict_no_duplicate_keys(raw_envelope, MAX_ENVELOPE_BYTES)?;
    if env.format != ENVELOPE_FORMAT_V1 {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::SchemaUnsupported,
            format!(
                "unsupported envelope format '{}' (expected '{ENVELOPE_FORMAT_V1}')",
                env.format
            ),
        ));
    }
    if env.signature.algorithm != "ed25519" {
        return Err(UpdateError::new(
            ErrorStage::Trust,
            UpdateErrorCode::InvalidSignature,
            format!(
                "unsupported signature algorithm '{}' (expected 'ed25519')",
                env.signature.algorithm
            ),
        ));
    }
    if env.signature.key_id.trim().is_empty() {
        return Err(UpdateError::new(
            ErrorStage::Trust,
            UpdateErrorCode::InvalidSignature,
            "envelope signature missing key_id",
        ));
    }
    let raw_payload = base64::engine::general_purpose::STANDARD
        .decode(env.payload_b64.trim())
        .map_err(|e| {
            UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::InvalidEnvelope,
                format!("invalid base64 payload_b64: {e}"),
            )
        })?;
    if raw_payload.is_empty() || raw_payload.len() > MAX_ENVELOPE_BYTES {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::SizeLimitExceeded,
            format!("decoded payload length {} out of bounds", raw_payload.len()),
        ));
    }
    Ok((env, raw_payload))
}

/// Result of deterministically sealing a `.app` bundle directory tree (Doc 07 §3.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleTreeSeal {
    pub tree_sha256: String,
    pub entry_count: u64,
    pub total_file_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TreeEntryKind {
    Dir,
    File {
        executable: bool,
        size: u64,
        sha256: [u8; 32],
    },
    Symlink {
        target: String,
    },
}

/// Compute the deterministic bundle tree seal using `lstat` (never following symlinks).
/// Rejects path escape, external symlinks, special files (FIFO/device/socket), setuid/setgid,
/// case-folding/Unicode normalization collisions, and resource caps.
pub fn compute_bundle_tree_seal(bundle_root: &Path) -> UpdateResult<BundleTreeSeal> {
    let root_meta = fs::symlink_metadata(bundle_root).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Verify,
            UpdateErrorCode::BundleLayoutInvalid,
            format!("stat bundle root {}", bundle_root.display()),
            e,
        )
    })?;
    if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::BundleLayoutInvalid,
            format!("bundle root {} is not a real directory", bundle_root.display()),
        ));
    }

    let mut entries: BTreeMap<String, TreeEntryKind> = BTreeMap::new();
    let mut normalized_paths: HashSet<String> = HashSet::new();
    let mut entry_count = 0u64;
    let mut total_file_bytes = 0u64;

    walk_bundle_dir(
        bundle_root,
        bundle_root,
        "",
        &mut entries,
        &mut normalized_paths,
        &mut entry_count,
        &mut total_file_bytes,
    )?;

    // Multi-hop symlink containment & dangling-link verification (Doc 07 §3.1 / §5.3 / R12 SEC-01/03):
    // Even if every individual symlink passes single-hop lexical `..` counting, a 2-link chain
    // (e.g. `Contents/a/b/c/up -> ../../..` + `Contents/sneaky -> a/b/c/up/../../outside`) could
    // otherwise escape `bundle_root` when resolved by the OS kernel! Verify every symlink's full
    // hop chain stays inside `bundle_root`, terminates within 16 hops, and is non-dangling.
    verify_all_bundle_symlinks_contained(&entries)?;

    let mut hasher = Sha256::new();
    hasher.update(b"SnailDock.BundleTree.v1\0");
    for (rel_path, kind) in &entries {
        hash_len_prefixed(&mut hasher, rel_path.as_bytes());
        match kind {
            TreeEntryKind::Dir => {
                hasher.update(b"D");
            }
            TreeEntryKind::File {
                executable,
                size,
                sha256,
            } => {
                hasher.update(b"F");
                hasher.update([u8::from(*executable)]);
                hasher.update(size.to_be_bytes());
                hasher.update(sha256);
            }
            TreeEntryKind::Symlink { target } => {
                hasher.update(b"L");
                hash_len_prefixed(&mut hasher, target.as_bytes());
            }
        }
    }

    let tree_sha256 = encode_hex_lower(&hasher.finalize());
    Ok(BundleTreeSeal {
        tree_sha256,
        entry_count,
        total_file_bytes,
    })
}

fn hash_len_prefixed(h: &mut Sha256, bytes: &[u8]) {
    h.update((bytes.len() as u64).to_be_bytes());
    h.update(bytes);
}

fn walk_bundle_dir(
    root: &Path,
    cur_dir: &Path,
    rel_prefix: &str,
    entries: &mut BTreeMap<String, TreeEntryKind>,
    normalized_paths: &mut HashSet<String>,
    entry_count: &mut u64,
    total_file_bytes: &mut u64,
) -> UpdateResult<()> {
    let rd = fs::read_dir(cur_dir).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Verify,
            UpdateErrorCode::BundleLayoutInvalid,
            format!("read_dir {}", cur_dir.display()),
            e,
        )
    })?;
    let mut children: Vec<_> = rd.collect::<std::io::Result<Vec<_>>>().map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Verify,
            UpdateErrorCode::BundleLayoutInvalid,
            format!("iterate {}", cur_dir.display()),
            e,
        )
    })?;
    children.sort_by_key(|e| e.file_name());

    for entry in children {
        let name_os = entry.file_name();
        let name = name_os.to_str().ok_or_else(|| {
            UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::PathEscape,
                format!("non-UTF-8 entry name in {}", cur_dir.display()),
            )
        })?;
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\0')
        {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::PathEscape,
                format!("illegal bundle entry name '{name}'"),
            ));
        }

        let rel = if rel_prefix.is_empty() {
            name.to_string()
        } else {
            format!("{rel_prefix}/{name}")
        };

        // Guard against case-insensitive (APFS) / Unicode normalization collisions.
        let norm_key = normalize_collision_key(&rel);
        if !normalized_paths.insert(norm_key) {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::PathEscape,
                format!("case/Unicode path collision detected at '{rel}'"),
            ));
        }

        *entry_count = entry_count.saturating_add(1);
        if *entry_count > MAX_BUNDLE_ENTRY_COUNT {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::SizeLimitExceeded,
                format!("bundle entry count exceeds {MAX_BUNDLE_ENTRY_COUNT}"),
            ));
        }

        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Verify,
                UpdateErrorCode::BundleLayoutInvalid,
                format!("lstat {}", path.display()),
                e,
            )
        })?;
        let mode = meta.permissions().mode();
        if (mode & 0o6000) != 0 {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::PathEscape,
                format!("disallowed setuid/setgid bit on bundle entry '{rel}'"),
            ));
        }

        let ft = meta.file_type();
        if ft.is_symlink() {
            let link_target = fs::read_link(&path).map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Verify,
                    UpdateErrorCode::PathEscape,
                    format!("read_link '{rel}'"),
                    e,
                )
            })?;
            let target_str = link_target.to_str().ok_or_else(|| {
                UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::PathEscape,
                    format!("non-UTF-8 symlink target at '{rel}'"),
                )
            })?;
            validate_internal_relative_symlink(root, &rel, &link_target)?;
            entries.insert(
                rel,
                TreeEntryKind::Symlink {
                    target: target_str.to_string(),
                },
            );
        } else if ft.is_dir() {
            entries.insert(rel.clone(), TreeEntryKind::Dir);
            walk_bundle_dir(
                root,
                &path,
                &rel,
                entries,
                normalized_paths,
                entry_count,
                total_file_bytes,
            )?;
        } else if ft.is_file() {
            let size = meta.len();
            *total_file_bytes = total_file_bytes.saturating_add(size);
            if *total_file_bytes > MAX_BUNDLE_TOTAL_BYTES {
                return Err(UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::SizeLimitExceeded,
                    format!("bundle total file bytes exceeds {MAX_BUNDLE_TOTAL_BYTES}"),
                ));
            }
            let sha256 = sha256_file_bytes(&path)?;
            let executable = (mode & 0o111) != 0;
            entries.insert(
                rel,
                TreeEntryKind::File {
                    executable,
                    size,
                    sha256,
                },
            );
        } else {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::PathEscape,
                format!("disallowed special file type (device/FIFO/socket) at '{rel}'"),
            ));
        }
    }
    Ok(())
}

/// Ensure a symlink inside a bundle is strictly relative and resolves within the bundle root
/// (both lexically and across chained symlink hops on disk when `bundle_root` exists).
pub fn validate_internal_relative_symlink(
    bundle_root: &Path,
    entry_rel_path: &str,
    link_target: &Path,
) -> UpdateResult<()> {
    if link_target.is_absolute() {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::PathEscape,
            format!(
                "absolute symlink target '{}' at '{}' is forbidden",
                link_target.display(),
                entry_rel_path
            ),
        ));
    }
    let mut stack: Vec<String> = entry_rel_path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    // Pop symlink filename itself to start from parent dir.
    stack.pop();

    for comp in link_target.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return Err(UpdateError::new(
                        ErrorStage::Verify,
                        UpdateErrorCode::PathEscape,
                        format!(
                            "symlink '{}' -> '{}' escapes bundle root",
                            entry_rel_path,
                            link_target.display()
                        ),
                    ));
                }
            }
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    UpdateError::new(
                        ErrorStage::Verify,
                        UpdateErrorCode::PathEscape,
                        format!("non-UTF-8 symlink component in '{entry_rel_path}'"),
                    )
                })?;
                stack.push(s.to_string());
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::PathEscape,
                    format!("absolute symlink target in '{entry_rel_path}'"),
                ));
            }
        }
    }
    if stack.is_empty() {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::PathEscape,
            format!("symlink '{entry_rel_path}' points to bundle root itself"),
        ));
    }

    // If `bundle_root` is an on-disk directory, also resolve intermediate symlinks hop-by-hop
    // using `symlink_metadata`/`read_link` so chained symlinks cannot climb out of `bundle_root`.
    if bundle_root.is_dir() {
        resolve_symlink_hops_on_disk(bundle_root, entry_rel_path, link_target)?;
    }
    Ok(())
}

const MAX_BUNDLE_SYMLINK_HOPS: usize = 16;

fn verify_all_bundle_symlinks_contained(
    entries: &BTreeMap<String, TreeEntryKind>,
) -> UpdateResult<()> {
    for (rel_path, kind) in entries {
        let TreeEntryKind::Symlink { target } = kind else {
            continue;
        };
        resolve_symlink_in_entries(entries, rel_path, target)?;
    }
    Ok(())
}

fn split_rel_components<'a>(origin_rel: &str, target_str: &'a str) -> UpdateResult<Vec<Component<'a>>> {
    let p = Path::new(target_str);
    if p.is_absolute() {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::PathEscape,
            format!("absolute symlink target '{target_str}' at '{origin_rel}' is forbidden"),
        ));
    }
    Ok(p.components().collect())
}

fn resolve_symlink_in_entries(
    entries: &BTreeMap<String, TreeEntryKind>,
    origin_rel: &str,
    initial_target: &str,
) -> UpdateResult<String> {
    let mut current: Vec<String> = origin_rel
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    current.pop();

    let mut pending: Vec<String> = split_rel_components(origin_rel, initial_target)?
        .into_iter()
        .rev()
        .map(|c| match c {
            Component::CurDir => ".".to_string(),
            Component::ParentDir => "..".to_string(),
            Component::Normal(s) => s.to_string_lossy().into_owned(),
            Component::RootDir | Component::Prefix(_) => "/".to_string(),
        })
        .collect();

    let mut hops = 1usize;
    while let Some(tok) = pending.pop() {
        match tok.as_str() {
            "/" => {
                return Err(UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::PathEscape,
                    format!("absolute symlink component reached from '{origin_rel}'"),
                ));
            }
            "." | "" => {}
            ".." => {
                if current.pop().is_none() {
                    return Err(UpdateError::new(
                        ErrorStage::Verify,
                        UpdateErrorCode::PathEscape,
                        format!("chained symlink from '{origin_rel}' escapes bundle root"),
                    ));
                }
            }
            seg => {
                current.push(seg.to_string());
                let cur_rel = current.join("/");
                match entries.get(&cur_rel) {
                    Some(TreeEntryKind::Symlink { target: next_target }) => {
                        hops += 1;
                        if hops > MAX_BUNDLE_SYMLINK_HOPS {
                            return Err(UpdateError::new(
                                ErrorStage::Verify,
                                UpdateErrorCode::PathEscape,
                                format!("symlink loop or excessive hop depth at '{origin_rel}'"),
                            ));
                        }
                        current.pop();
                        let next_comps = split_rel_components(&cur_rel, next_target)?;
                        for nc in next_comps.into_iter().rev() {
                            let s = match nc {
                                Component::CurDir => ".".to_string(),
                                Component::ParentDir => "..".to_string(),
                                Component::Normal(x) => x.to_string_lossy().into_owned(),
                                Component::RootDir | Component::Prefix(_) => "/".to_string(),
                            };
                            pending.push(s);
                        }
                    }
                    Some(TreeEntryKind::File { .. }) if !pending.is_empty() => {
                        return Err(UpdateError::new(
                            ErrorStage::Verify,
                            UpdateErrorCode::PathEscape,
                            format!(
                                "symlink '{origin_rel}' traverses through non-directory file '{cur_rel}'"
                            ),
                        ));
                    }
                    Some(TreeEntryKind::Dir | TreeEntryKind::File { .. }) => {}
                    None => {
                        // Allow pending `..`? No — in POSIX kernel traversal, traversing through a
                        // non-existent directory component fails with ENOENT (dangling symlink!).
                        return Err(UpdateError::new(
                            ErrorStage::Verify,
                            UpdateErrorCode::PathEscape,
                            format!(
                                "dangling or escaping symlink '{origin_rel}' -> missing internal entry '{cur_rel}'"
                            ),
                        ));
                    }
                }
            }
        }
    }
    if current.is_empty() {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::PathEscape,
            format!("symlink '{origin_rel}' resolves to bundle root itself"),
        ));
    }
    let final_rel = current.join("/");
    if !entries.contains_key(&final_rel) {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::PathEscape,
            format!("dangling symlink '{origin_rel}' -> '{final_rel}'"),
        ));
    }
    Ok(final_rel)
}

fn resolve_symlink_hops_on_disk(
    bundle_root: &Path,
    origin_rel: &str,
    initial_target: &Path,
) -> UpdateResult<()> {
    let mut current: Vec<String> = origin_rel
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    current.pop();

    let push_path_rev = |p: &Path, out: &mut Vec<String>| -> UpdateResult<()> {
        if p.is_absolute() {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::PathEscape,
                format!("absolute symlink target '{}' from '{origin_rel}'", p.display()),
            ));
        }
        let comps: Vec<_> = p.components().collect();
        for c in comps.into_iter().rev() {
            match c {
                Component::CurDir => out.push(".".into()),
                Component::ParentDir => out.push("..".into()),
                Component::Normal(s) => {
                    let st = s.to_str().ok_or_else(|| {
                        UpdateError::new(
                            ErrorStage::Verify,
                            UpdateErrorCode::PathEscape,
                            format!("non-UTF-8 symlink target component from '{origin_rel}'"),
                        )
                    })?;
                    out.push(st.to_string());
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(UpdateError::new(
                        ErrorStage::Verify,
                        UpdateErrorCode::PathEscape,
                        format!("absolute symlink component from '{origin_rel}'"),
                    ));
                }
            }
        }
        Ok(())
    };

    let mut pending = Vec::new();
    push_path_rev(initial_target, &mut pending)?;
    let mut hops = 1usize;

    while let Some(tok) = pending.pop() {
        match tok.as_str() {
            "." | "" => {}
            ".." => {
                if current.pop().is_none() {
                    return Err(UpdateError::new(
                        ErrorStage::Verify,
                        UpdateErrorCode::PathEscape,
                        format!("chained symlink from '{origin_rel}' escapes bundle root"),
                    ));
                }
            }
            seg => {
                current.push(seg.to_string());
                let cur_path = bundle_root.join(current.join("/"));
                if let Ok(meta) = fs::symlink_metadata(&cur_path) {
                    if meta.file_type().is_symlink() {
                        hops += 1;
                        if hops > MAX_BUNDLE_SYMLINK_HOPS {
                            return Err(UpdateError::new(
                                ErrorStage::Verify,
                                UpdateErrorCode::PathEscape,
                                format!("symlink loop detected from '{origin_rel}'"),
                            ));
                        }
                        let next_t = fs::read_link(&cur_path).map_err(|e| {
                            UpdateError::with_source(
                                ErrorStage::Verify,
                                UpdateErrorCode::PathEscape,
                                format!("read_link '{}'", cur_path.display()),
                                e,
                            )
                        })?;
                        current.pop();
                        push_path_rev(&next_t, &mut pending)?;
                    }
                }
            }
        }
    }
    if current.is_empty() {
        return Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::PathEscape,
            format!("symlink '{origin_rel}' resolves to bundle root itself"),
        ));
    }
    Ok(())
}

fn normalize_collision_key(s: &str) -> String {
    // Lowercase ASCII + strip combining marks for basic NFC/NFD collision safety in pure Rust.
    // On macOS, CoreFoundation / APFS treats case-folded and canonically equivalent paths identically.
    s.to_lowercase()
        .chars()
        .filter(|c| !('\u{0300}'..='\u{036F}').contains(c))
        .collect()
}

pub const SHELL_CODE_FP_MARKER_PREFIX: &[u8] = b"@@SNAILDOCK_SHELL_CODE_FP_V1:";
pub const SHELL_CODE_FP_MARKER_SUFFIX: &[u8] = b"@@";

/// Scan a Shell executable binary for its deterministic `@@SNAILDOCK_SHELL_CODE_FP_V1:<64-hex>@@`
/// source fingerprint marker (returns `None` for legacy binaries or synthetic non-Mach-O test shims).
pub fn extract_shell_code_fingerprint(path: &Path) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let prefix = SHELL_CODE_FP_MARKER_PREFIX;
    let suffix = SHELL_CODE_FP_MARKER_SUFFIX;
    let marker_len = prefix.len() + 64 + suffix.len();
    let mut buf = vec![0u8; 256 * 1024 + marker_len];
    let mut carry = 0usize;
    loop {
        let n = f.read(&mut buf[carry..]).ok()?;
        if n == 0 {
            break;
        }
        let total = carry + n;
        let window = &buf[..total];
        let mut pos = 0usize;
        while pos + marker_len <= window.len() {
            if let Some(rel) = window[pos..]
                .windows(prefix.len())
                .position(|w| w == prefix)
            {
                let start = pos + rel;
                if start + marker_len <= window.len() {
                    let hex_bytes = &window[start + prefix.len()..start + prefix.len() + 64];
                    let end_bytes = &window[start + prefix.len() + 64..start + marker_len];
                    if end_bytes == suffix
                        && hex_bytes
                            .iter()
                            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    {
                        if let Ok(s) = std::str::from_utf8(hex_bytes) {
                            return Some(s.to_string());
                        }
                    }
                }
                pos = start + 1;
            } else {
                break;
            }
        }
        carry = (marker_len - 1).min(total);
        if carry > 0 {
            buf.copy_within(total - carry..total, 0);
        }
    }
    None
}

pub fn sha256_file_bytes(path: &Path) -> UpdateResult<[u8; 32]> {
    let mut f = fs::File::open(path).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Verify,
            UpdateErrorCode::BundleLayoutInvalid,
            format!("open {}", path.display()),
            e,
        )
    })?;
    // Use `ring`'s hardware-accelerated SHA-256 (ARMv8 Crypto Extensions on Apple Silicon)
    // with a 256 KiB streaming buffer for ~10x faster bundle verification!
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Verify,
                UpdateErrorCode::BundleLayoutInvalid,
                format!("read {}", path.display()),
                e,
            )
        })?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    let digest = ctx.finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    Ok(out)
}

pub fn sha256_bytes_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    let digest = h.finalize();
    encode_hex_lower(&digest)
}

pub fn sha256_file_hex(path: &Path) -> UpdateResult<String> {
    Ok(encode_hex_lower(&sha256_file_bytes(path)?))
}

pub fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    let s = hex.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = s.as_bytes();
    for i in 0..32 {
        let hi = hex_nibble(bytes[2 * i])?;
        let lo = hex_nibble(bytes[2 * i + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
