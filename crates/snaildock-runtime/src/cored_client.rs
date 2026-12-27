use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use snaildock_domain::{
    CoredCtlIdentityRecord, CoredPendingCtlDelivery, CoredRequest, CoredResponse,
    CoredSequencedHook, CtlResponse, OrchestrationStoreFile, Settings, WorktreeStoreFile,
};
use parking_lot::RwLock;

struct Tier2WorkerRuntimeState {
    cored: Option<Arc<CoredClient>>,
    shadow_readonly: AtomicBool,
    last_hook_seq: AtomicU64,
}

fn tier2_state() -> &'static RwLock<Tier2WorkerRuntimeState> {
    static STATE: OnceLock<RwLock<Tier2WorkerRuntimeState>> = OnceLock::new();
    STATE.get_or_init(|| {
        RwLock::new(Tier2WorkerRuntimeState {
            cored: None,
            shadow_readonly: AtomicBool::new(false),
            last_hook_seq: AtomicU64::new(0),
        })
    })
}

/// Configure Tier 2 UI Worker mode (connecting persistence, Hook, CTL, and MediaServer through
/// Tier 3b `snaildock-cored`, and enforcing strict read-only fencing while in `Shadow` / `Standby`).
pub fn configure_tier2_worker_mode(
    cored_socket: Option<PathBuf>,
    is_shadow: bool,
    generation_id: u64,
) {
    let client = cored_socket.map(|p| {
        let c = Arc::new(CoredClient::new(p));
        c.set_generation_id(generation_id);
        c
    });
    let mut g = tier2_state().write();
    g.cored = client;
    g.shadow_readonly.store(is_shadow, Ordering::Release);
}

/// Promote a Tier 2 Shadow or Standby worker to Active with the authoritative Fencing Token
/// (`generation_id`) claimed from `snaildock-cored`.
pub fn promote_tier2_worker_generation(generation_id: u64) {
    let g = tier2_state().read();
    if let Some(ref c) = g.cored {
        c.set_generation_id(generation_id);
    } else {
        snaildock_platform::set_media_proxy_generation_id(generation_id);
    }
    g.shadow_readonly.store(false, Ordering::Release);
}

/// Place a Tier 2 worker into read-only Standby during hot-swap probation (zero disk/PTY writes).
pub fn enter_tier2_standby_mode() {
    tier2_state().read().shadow_readonly.store(true, Ordering::Release);
}

/// Return true if this worker is currently in read-only Shadow or Standby mode and must NOT
/// mutate SQLite/JSON storage, PTY input, or CTL/Hook state.
pub fn is_tier2_shadow_readonly() -> bool {
    tier2_state().read().shadow_readonly.load(Ordering::Acquire)
}

/// Return the active Tier 3b `CoredClient` if running in Tier 2 Worker mode (or if
/// `SNAILDOCK_CORED_SOCK` is configured).
pub fn active_cored_client() -> Option<Arc<CoredClient>> {
    if let Some(c) = tier2_state().read().cored.clone() {
        return Some(c);
    }
    if std::env::var_os("SNAILDOCK_CORED_SOCK").is_some() {
        if let Some(c) = CoredClient::from_env_if_available() {
            let arc = Arc::new(c);
            tier2_state().write().cored = Some(Arc::clone(&arc));
            return Some(arc);
        }
    }
    None
}

/// Drain newly arrived sequenced hook events from Tier 3b `snaildock-cored`.
pub fn drain_cored_hooks_since_last() -> Vec<snaildock_domain::HookEnvelope> {
    if is_tier2_shadow_readonly() {
        return Vec::new();
    }
    let Some(cored) = active_cored_client() else {
        return Vec::new();
    };
    let since = tier2_state().read().last_hook_seq.load(Ordering::Acquire);
    match cored.drain_hooks(since) {
        Ok((latest, hooks)) => {
            tier2_state()
                .read()
                .last_hook_seq
                .store(latest, Ordering::Release);
            hooks.into_iter().map(|h| h.envelope).collect()
        }
        Err(_) => Vec::new(),
    }
}

/// Detailed liveness & version snapshot returned by [`CoredClient::ping_detailed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoredPingDetails {
    pub protocol_version: u32,
    pub daemon_version: String,
    pub daemon_pid: u32,
    pub active_generation: u64,
    pub active_worker_pid: u32,
    pub media_port: u16,
    pub hook_seq: u64,
    pub last_tx_id: Option<String>,
    pub db_schema_version: u32,
}

/// Typed client for Tier 3b `snaildock-cored` with strict Fencing Token (`generation_id`) tracking.
#[derive(Debug)]
pub struct CoredClient {
    socket_path: PathBuf,
    generation_id: AtomicU64,
}

impl CoredClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            generation_id: AtomicU64::new(0),
        }
    }

    pub fn from_env_if_available() -> Option<Self> {
        let p = snaildock_platform::cored_socket_path();
        if UnixStream::connect(&p).is_ok() {
            Some(Self::new(p))
        } else {
            None
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn generation_id(&self) -> u64 {
        self.generation_id.load(Ordering::Acquire)
    }

    pub fn set_generation_id(&self, generation_id: u64) {
        self.generation_id.store(generation_id, Ordering::Release);
        snaildock_platform::set_media_proxy_generation_id(generation_id);
    }

    pub fn call(&self, req: &CoredRequest) -> Result<CoredResponse> {
        let mut s = UnixStream::connect(&self.socket_path)
            .with_context(|| format!("connect snaildock-cored at {}", self.socket_path.display()))?;
        let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
        let mut bytes = serde_json::to_vec(req)?;
        bytes.push(b'\n');
        s.write_all(&bytes)?;
        s.flush()?;
        let mut line = String::new();
        let n = BufReader::new(s).read_line(&mut line)?;
        if n == 0 {
            bail!("snaildock-cored closed connection without reply");
        }
        serde_json::from_str(line.trim()).context("decode CoredResponse")
    }

    pub fn ping(&self) -> Result<(u32, u64, u16, u64)> {
        let d = self.ping_detailed()?;
        Ok((d.daemon_pid, d.active_generation, d.media_port, d.hook_seq))
    }

    pub fn ping_detailed(&self) -> Result<CoredPingDetails> {
        match self.call(&CoredRequest::Ping)? {
            CoredResponse::Pong {
                protocol_version,
                daemon_version,
                daemon_pid,
                active_generation,
                active_worker_pid,
                media_port,
                hook_seq,
                last_tx_id,
                db_schema_version,
                ..
            } => Ok(CoredPingDetails {
                protocol_version,
                daemon_version,
                daemon_pid,
                active_generation,
                active_worker_pid,
                media_port,
                hook_seq,
                last_tx_id,
                db_schema_version,
            }),
            CoredResponse::Error { code, message } => bail!("cored ping error [{code}]: {message}"),
            other => bail!("unexpected cored ping response: {other:?}"),
        }
    }

    pub fn claim_side_effect_op(&self, op_id: &str) -> Result<bool> {
        match self.call(&CoredRequest::ClaimSideEffectOp {
            generation_id: self.generation_id(),
            op_id: op_id.to_string(),
        })? {
            CoredResponse::SideEffectOpClaimed { newly_claimed, .. } => Ok(newly_claimed),
            CoredResponse::Error { code, message } => {
                bail!("cored claim_side_effect_op error [{code}]: {message}")
            }
            other => bail!("unexpected claim_side_effect_op response: {other:?}"),
        }
    }

    pub fn query_side_effect_op(&self, op_id: &str) -> Result<bool> {
        match self.call(&CoredRequest::QuerySideEffectOp {
            op_id: op_id.to_string(),
        })? {
            CoredResponse::SideEffectOpStatus { committed, .. } => Ok(committed),
            CoredResponse::Error { code, message } => {
                bail!("cored query_side_effect_op error [{code}]: {message}")
            }
            other => bail!("unexpected query_side_effect_op response: {other:?}"),
        }
    }

    pub fn claim_active_generation(&self, worker_pid: u32) -> Result<u64> {
        self.claim_active_generation_cas(worker_pid, None, None)
    }

    /// Atomic CAS writer generation promotion (Doc 07 §9.1 step 7, §9.3).
    pub fn claim_active_generation_cas(
        &self,
        worker_pid: u32,
        expected_generation: Option<u64>,
        tx_id: Option<&str>,
    ) -> Result<u64> {
        match self.call(&CoredRequest::ClaimActiveGeneration {
            worker_pid,
            expected_generation,
            tx_id: tx_id.map(str::to_string),
        })? {
            CoredResponse::GenerationClaimed { generation_id, .. } => {
                self.set_generation_id(generation_id);
                Ok(generation_id)
            }
            CoredResponse::Error { code, message } => {
                bail!("cored claim_active_generation error [{code}]: {message}")
            }
            other => bail!("unexpected claim_active_generation response: {other:?}"),
        }
    }

    pub fn persist_workspace(&self, workspace_json: String) -> Result<()> {
        expect_ack(self.call(&CoredRequest::PersistWorkspace {
            generation_id: self.generation_id(),
            workspace_json,
        })?)
    }

    pub fn save_settings(&self, settings: Settings) -> Result<()> {
        expect_ack(self.call(&CoredRequest::SaveSettings {
            generation_id: self.generation_id(),
            settings: Box::new(settings),
        })?)
    }

    pub fn publish_orchestration(&self, store: OrchestrationStoreFile) -> Result<()> {
        expect_ack(self.call(&CoredRequest::PublishOrchestration {
            generation_id: self.generation_id(),
            store,
        })?)
    }

    pub fn save_worktree_store(&self, store: WorktreeStoreFile) -> Result<()> {
        expect_ack(self.call(&CoredRequest::SaveWorktreeStore {
            generation_id: self.generation_id(),
            store,
        })?)
    }

    pub fn register_ctl_identity(
        &self,
        token_hash: String,
        identity: CoredCtlIdentityRecord,
    ) -> Result<()> {
        expect_ack(self.call(&CoredRequest::RegisterCtlIdentity {
            generation_id: self.generation_id(),
            token_hash,
            identity,
        })?)
    }

    pub fn drain_hooks(&self, since_seq: u64) -> Result<(u64, Vec<CoredSequencedHook>)> {
        match self.call(&CoredRequest::DrainHooks { since_seq })? {
            CoredResponse::HooksDrained { latest_seq, hooks } => Ok((latest_seq, hooks)),
            CoredResponse::Error { code, message } => bail!("cored drain_hooks [{code}]: {message}"),
            other => bail!("unexpected drain_hooks response: {other:?}"),
        }
    }

    pub fn poll_ctl_requests(&self) -> Result<Vec<CoredPendingCtlDelivery>> {
        match self.call(&CoredRequest::PollCtlRequests {
            generation_id: self.generation_id(),
        })? {
            CoredResponse::CtlPolled { deliveries } => Ok(deliveries),
            CoredResponse::Error { code, message } => bail!("cored poll_ctl [{code}]: {message}"),
            other => bail!("unexpected poll_ctl response: {other:?}"),
        }
    }

    pub fn reply_ctl_request(&self, delivery_id: u64, response: CtlResponse) -> Result<()> {
        expect_ack(self.call(&CoredRequest::ReplyCtlRequest {
            generation_id: self.generation_id(),
            delivery_id,
            response,
        })?)
    }

    pub fn blue_green_upgrade(
        &self,
        binary_path: &Path,
        expected_version: Option<&str>,
    ) -> Result<(u32, u32, u16)> {
        self.blue_green_upgrade_with_tx(binary_path, expected_version, None, None)
    }

    pub fn blue_green_upgrade_with_tx(
        &self,
        binary_path: &Path,
        expected_version: Option<&str>,
        tx_id: Option<&str>,
        expected_generation: Option<u64>,
    ) -> Result<(u32, u32, u16)> {
        match self.call(&CoredRequest::BlueGreenUpgrade {
            binary_path: binary_path.to_string_lossy().into_owned(),
            expected_version: expected_version.map(str::to_string),
            tx_id: tx_id.map(str::to_string),
            expected_generation,
        })? {
            CoredResponse::UpgradeCommitted {
                old_pid,
                new_pid,
                media_port,
                ..
            } => Ok((old_pid, new_pid, media_port)),
            CoredResponse::Error { code, message } => {
                bail!("cored blue_green_upgrade [{code}]: {message}")
            }
            other => bail!("unexpected blue_green_upgrade response: {other:?}"),
        }
    }

    pub fn shutdown(&self) -> Result<()> {
        expect_ack(self.call(&CoredRequest::Shutdown)?)
    }
}

fn expect_ack(resp: CoredResponse) -> Result<()> {
    match resp {
        CoredResponse::Ack => Ok(()),
        CoredResponse::Error { code, message } => bail!("cored error [{code}]: {message}"),
        other => bail!("unexpected cored response: {other:?}"),
    }
}
