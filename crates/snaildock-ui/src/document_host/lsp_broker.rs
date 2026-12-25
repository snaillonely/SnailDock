//! Bounded, trust-gated LSP Broker managing language server processes and falling back cleanly
//! to Tree-sitter structural candidates (`SyntaxCandidate`) when untrusted or unavailable.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use snaildock_code::{
    find_syntax_candidates, AnalysisSnapshot, LanguageId, LspClient, NavigationTarget,
    SemanticStatus, ServerKey,
};
use snaildock_document::{CancellationToken, PositionEncoding, SourceSnapshot, TrustScope};
use parking_lot::Mutex;

const MAX_ACTIVE_LSP_SERVERS: usize = 4;
const LSP_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

fn current_env_fingerprint() -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for var in ["PATH", "RUSTUP_TOOLCHAIN", "VIRTUAL_ENV", "CONDA_PREFIX", "GOROOT"] {
        if let Some(val) = std::env::var_os(var) {
            for b in val.to_string_lossy().as_bytes() {
                h ^= *b as u64;
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
    }
    h
}

fn build_server_key(
    snapshot: &SourceSnapshot,
    canonical_root: PathBuf,
    language: &LanguageId,
    binary_path: PathBuf,
) -> ServerKey {
    ServerKey {
        canonical_root,
        worktree: snapshot.scope.worktree.clone(),
        language: language.clone(),
        server_binary: binary_path,
        env_fingerprint: current_env_fingerprint(),
    }
}

struct ManagedLspServer {
    child: Child,
    client: LspClient<ChildStdout, ChildStdin>,
    last_used: Instant,
}

impl Drop for ManagedLspServer {
    fn drop(&mut self) {
        let _ = self.client.shutdown();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct LspBroker {
    servers: Mutex<HashMap<ServerKey, ManagedLspServer>>,
}

impl Default for LspBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl LspBroker {
    pub fn global() -> &'static Arc<Self> {
        static BROKER: OnceLock<Arc<LspBroker>> = OnceLock::new();
        BROKER.get_or_init(|| Arc::new(Self::new()))
    }

    pub fn new() -> Self {
        Self {
            servers: Mutex::new(HashMap::new()),
        }
    }

    /// Resolve an absolute binary path for a supported LSP server without invoking any shell.
    pub fn discover_server_binary(
        language: &LanguageId,
    ) -> Option<(PathBuf, &'static [&'static str], &'static str)> {
        let candidates: &[(&str, &[&str])] = match language {
            LanguageId::Rust => &[("rust-analyzer", &[])],
            LanguageId::C | LanguageId::Cpp => &[("clangd", &["--background-index=false"])],
            LanguageId::Python => &[
                ("basedpyright-langserver", &["--stdio"]),
                ("pyright-langserver", &["--stdio"]),
            ],
            LanguageId::Go => &[("gopls", &["serve"])],
            LanguageId::JavaScript
            | LanguageId::Jsx
            | LanguageId::TypeScript
            | LanguageId::Tsx => &[("typescript-language-server", &["--stdio"])],
            _ => return None,
        };

        let mut search_dirs: Vec<PathBuf> = Vec::new();
        if let Some(home) = dirs::home_dir() {
            search_dirs.push(home.join(".cargo/bin"));
            search_dirs.push(home.join(".local/bin"));
        }
        if let Some(path_var) = std::env::var_os("PATH") {
            search_dirs.extend(std::env::split_paths(&path_var));
        }
        search_dirs.push(PathBuf::from("/opt/homebrew/bin"));
        search_dirs.push(PathBuf::from("/usr/local/bin"));
        search_dirs.push(PathBuf::from("/usr/bin"));

        for &(bin_name, args) in candidates {
            for dir in &search_dirs {
                let full = dir.join(bin_name);
                if is_executable_file(&full) {
                    return Some((full, args, bin_name));
                }
            }
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn active_server_count(&self) -> usize {
        self.servers.lock().len()
    }

    pub fn evict_idle(&self) {
        let now = Instant::now();
        let mut g = self.servers.lock();
        g.retain(|_, srv| now.duration_since(srv.last_used) < LSP_IDLE_TIMEOUT);
    }

    pub fn shutdown_all(&self) {
        self.servers.lock().clear();
    }

    /// Compute status pill for a document without spawning any server eagerly.
    pub fn status_for_scope(
        &self,
        scope_trust: TrustScope,
        language: &LanguageId,
    ) -> SemanticStatus {
        if scope_trust != TrustScope::Trusted || snaildock_runtime::is_tier2_shadow_readonly() {
            return SemanticStatus::UntrustedWorkspace;
        }
        if let Some((_, _, name)) = Self::discover_server_binary(language) {
            SemanticStatus::Ready {
                server_name: name.to_string(),
            }
        } else {
            SemanticStatus::NotConfigured
        }
    }

    /// Notify any running LSP server for `(scope, language)` that `file_path` was saved.
    pub fn did_save(&self, snapshot: &SourceSnapshot, _file_path: &Path, language: &LanguageId) {
        self.evict_idle();
        if snapshot.scope.trust != TrustScope::Trusted || snaildock_runtime::is_tier2_shadow_readonly() {
            return;
        }
        let Some(root_dir) = snapshot.scope.root_path() else {
            return;
        };
        let Some((binary_path, _, _)) = Self::discover_server_binary(language) else {
            return;
        };
        let canonical_root =
            std::fs::canonicalize(root_dir).unwrap_or_else(|_| root_dir.to_path_buf());
        let key = build_server_key(snapshot, canonical_root, language, binary_path);
        let mut g = self.servers.lock();
        if let Some(srv) = g.get_mut(&key) {
            srv.last_used = Instant::now();
            if srv.client.notify_saved(snapshot.id).is_err() {
                g.remove(&key);
            }
        }
    }

    /// Notify any running LSP server for `(scope, language)` that `file_path` was closed.
    pub fn did_close(&self, snapshot: &SourceSnapshot, _file_path: &Path, language: &LanguageId) {
        self.evict_idle();
        let Some(root_dir) = snapshot.scope.root_path() else {
            return;
        };
        let Some((binary_path, _, _)) = Self::discover_server_binary(language) else {
            return;
        };
        let canonical_root =
            std::fs::canonicalize(root_dir).unwrap_or_else(|_| root_dir.to_path_buf());
        let key = build_server_key(snapshot, canonical_root, language, binary_path);
        let mut g = self.servers.lock();
        if let Some(srv) = g.get_mut(&key) {
            srv.last_used = Instant::now();
            if srv.client.release_view(snapshot.id).is_err() {
                g.remove(&key);
            }
        }
    }

    /// Return the negotiated LSP `PositionEncoding` for a running server (defaults to UTF-16).
    pub fn negotiated_position_encoding(
        &self,
        snapshot: &SourceSnapshot,
        language: &LanguageId,
    ) -> PositionEncoding {
        let Some(root_dir) = snapshot.scope.root_path() else {
            return PositionEncoding::Utf16;
        };
        let Some((binary_path, _, _)) = Self::discover_server_binary(language) else {
            return PositionEncoding::Utf16;
        };
        let canonical_root =
            std::fs::canonicalize(root_dir).unwrap_or_else(|_| root_dir.to_path_buf());
        let key = build_server_key(snapshot, canonical_root, language, binary_path);
        self.servers
            .lock()
            .get(&key)
            .map(|srv| srv.client.position_encoding)
            .unwrap_or(PositionEncoding::Utf16)
    }

    /// Go-to-definition: prefers live LSP when workspace is trusted and server is available.
    /// When LSP is connected and returns an explicit empty result, returns empty targets instead
    /// of silently jumping to a misleading same-name syntax candidate (Doc 06 §4.2).
    /// Transparently falls back to Tree-sitter `SyntaxCandidate` only when untrusted, unconfigured,
    /// or the LSP process fails.
    pub fn goto_definition(
        &self,
        snapshot: &SourceSnapshot,
        file_path: &Path,
        language: &LanguageId,
        analysis: &AnalysisSnapshot,
        byte_offset: usize,
        cancel: &CancellationToken,
    ) -> (Vec<NavigationTarget>, SemanticStatus) {
        self.evict_idle();
        if cancel.is_cancelled() {
            return (Vec::new(), SemanticStatus::Disabled);
        }

        let syntax_fallback = || find_syntax_candidates(snapshot, analysis, file_path, byte_offset);

        // Security gate (Doc 05 §10 / Doc 06 §4.2): NEVER spawn LSP for untrusted or shadow worker!
        if snapshot.scope.trust != TrustScope::Trusted
            || snaildock_runtime::is_tier2_shadow_readonly()
        {
            return (syntax_fallback(), SemanticStatus::UntrustedWorkspace);
        }

        let Some(root_dir) = snapshot.scope.root_path() else {
            return (syntax_fallback(), SemanticStatus::NotConfigured);
        };
        let Some((binary_path, args, name)) = Self::discover_server_binary(language) else {
            return (syntax_fallback(), SemanticStatus::NotConfigured);
        };

        let canonical_root =
            std::fs::canonicalize(root_dir).unwrap_or_else(|_| root_dir.to_path_buf());
        let key = build_server_key(snapshot, canonical_root.clone(), language, binary_path);

        let lsp_result = self.query_lsp_definition(
            key,
            args,
            &canonical_root,
            file_path,
            snapshot,
            language,
            byte_offset,
        );

        match lsp_result {
            Ok((targets, srv_name)) => (
                targets,
                SemanticStatus::Ready {
                    server_name: if srv_name.is_empty() {
                        name.to_string()
                    } else {
                        srv_name
                    },
                },
            ),
            Err(err) => (syntax_fallback(), SemanticStatus::Failed(err)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn query_lsp_definition(
        &self,
        key: ServerKey,
        args: &[&str],
        root: &Path,
        file_path: &Path,
        snapshot: &SourceSnapshot,
        language: &LanguageId,
        byte_offset: usize,
    ) -> Result<(Vec<NavigationTarget>, String), String> {
        let mut guard = self.servers.lock();
        if !guard.contains_key(&key) {
            if guard.len() >= MAX_ACTIVE_LSP_SERVERS {
                if let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.last_used)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest_key);
                }
            }
            let mut cmd = Command::new(&key.server_binary);
            cmd.args(args)
                .current_dir(root)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut child = cmd.spawn().map_err(|e| format!("spawn lsp failed: {e}"))?;
            let stdin = child.stdin.take().ok_or("missing lsp stdin")?;
            let stdout = child.stdout.take().ok_or("missing lsp stdout")?;
            let mut client = LspClient::new(stdout, stdin);
            if let Err(e) = client.initialize(root) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.to_string());
            }
            guard.insert(
                key.clone(),
                ManagedLspServer {
                    child,
                    client,
                    last_used: Instant::now(),
                },
            );
        }

        let res = {
            let srv = guard.get_mut(&key).ok_or("missing server entry")?;
            srv.last_used = Instant::now();
            srv.client
                .goto_definition(snapshot, file_path, language, byte_offset)
                .map(|targets| (targets, srv.client.server_name.clone()))
                .map_err(|e| e.to_string())
        };
        if res.is_err() {
            // Evict dead/wedged server so next invocation respawns cleanly.
            guard.remove(&key);
        }
        res
    }
}

pub fn semantic_status_short_label(status: &SemanticStatus) -> String {
    match status {
        SemanticStatus::Ready { server_name } => format!("LSP:{server_name}"),
        SemanticStatus::Starting => "LSP启动中".into(),
        SemanticStatus::UntrustedWorkspace => "未信任·仅语法".into(),
        SemanticStatus::NotConfigured => "语法候选".into(),
        SemanticStatus::Disabled => "已禁用".into(),
        SemanticStatus::Failed(_) => "语法回退".into(),
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}
