use std::collections::HashSet;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use chrono::Local;
use snaildock_domain::{AccountAuthState, AgentAccount, AgentKind};
use serde_json::{json, Value};

use crate::{any_pat, between, has_word, jparse_str, jstr, read_dir_entries, trim_ne};

records! {
    pub AgentConnectionStatus [Debug, Clone] {
        kind: AgentKind; installed, hook_connected: bool; binary_path: Option<PathBuf>;
        version: Option<String>; config_path: PathBuf; backup_paths: Vec<PathBuf>;
    }
    pub DiscoveredAccountDir [Debug, Clone] {
        agent_kind: AgentKind; config_dir, suggested_label, suggested_alias: String;
        auth_state: AccountAuthState;
    }
}

const HOOK_EVENTS: &str = "SessionStart UserPromptSubmit PreToolUse PostToolUse PermissionRequest Notification Stop SubagentStop";
const ORIG_HEX_MARKER: &str = "#snaildock-orig-hex:";
const HOOK_TAG: &str = "snaildock-hook";
const CL_CRED: &str = ".credentials.json|credentials.json|.claude.json";
const CB_CRED: &str = ".credentials.json|credentials.json|auth.json|models.json";

fn storage_spec(k: AgentKind) -> (&'static str, &'static str, &'static str) {
    use AgentKind::*;
    match k {
        Claude => (".claude", CL_CRED, "projects"),
        Codex => (".codex", "auth.json", "sessions"),
        CodeBuddy => (".codebuddy", CB_CRED, "projects"),
        Grok => (".grok", "credentials.json|auth.json", ""),
        Agy => (".gemini/antigravity-cli", "oauth_creds.json", "brain"),
        Shell => ("", "", ""),
    }
}
fn config_filename(k: AgentKind) -> &'static str {
    match k {
        AgentKind::Codex => "config.toml",
        AgentKind::Shell => ".zshrc",
        _ => "settings.json",
    }
}
pub(crate) fn agent_storage_root(k: AgentKind, home: &Path, acct: Option<&str>) -> PathBuf {
    acct.map(expand_tilde).unwrap_or_else(|| {
        let rel = storage_spec(k).0;
        if rel.is_empty() {
            home.into()
        } else {
            home.join(rel)
        }
    })
}
fn read_toml(p: &Path) -> Option<toml_edit::DocumentMut> {
    fs::read_to_string(p).ok()?.parse().ok()
}
fn cmd_obj(cmd: String) -> Value {
    json!({ "type": "command", "command": cmd })
}

pub fn expand_tilde(p: &str) -> PathBuf {
    match (p.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(p),
    }
}
pub fn augmented_path_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(h) = dirs::home_dir() {
        out.extend([".npm-global/bin", ".local/bin", ".cargo/bin", ".bun/bin"].map(|r| h.join(r)));
    }
    out.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from));
    if let Ok(path) = std::env::var("PATH") {
        for p in path.split(':').filter(|s| !s.is_empty()).map(PathBuf::from) {
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}
pub fn find_executable(bin: &str) -> Option<PathBuf> {
    let dirs = augmented_path_dirs();
    dirs.into_iter().map(|d| d.join(bin)).find(|c| c.is_file())
}
pub fn default_agent_config_path(kind: AgentKind) -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
    agent_storage_root(kind, &home, None).join(config_filename(kind))
}
pub fn list_agent_config_backups(cfg: &Path) -> Vec<PathBuf> {
    let (Some(par), Some(name)) = (cfg.parent(), cfg.file_name()) else {
        return Vec::new();
    };
    let pfx = format!("{}.bak", name.to_string_lossy());
    let it = read_dir_entries(par).filter(|e| e.file_name().to_string_lossy().starts_with(&pfx));
    let mut out: Vec<_> = it.map(|e| e.path()).collect();
    out.sort_by(|a, b| b.cmp(a));
    out
}
pub fn probe_all_agents() -> Vec<AgentConnectionStatus> {
    AgentKind::AI_AGENTS.into_iter().map(probe_agent).collect()
}
pub fn probe_agent(kind: AgentKind) -> AgentConnectionStatus {
    let binary_path = find_executable(kind.executable());
    let config_path = default_agent_config_path(kind);
    let hook_connected = fs::read_to_string(&config_path)
        .is_ok_and(|s| any_pat(&s, "SNAILDOCK_HOOK_BIN|snaildock-hook"));
    let backup_paths = list_agent_config_backups(&config_path);
    mk!(AgentConnectionStatus => kind, installed: binary_path.is_some(), binary_path, version: None, config_path, hook_connected, backup_paths)
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn connect_agent_l3_hook(
    kind: AgentKind,
    cfg: &Path,
    hb: &Path,
) -> anyhow::Result<Option<PathBuf>> {
    if let Some(p) = cfg.parent() {
        fs::create_dir_all(p)?;
    }
    let backup = if cfg.exists() {
        let nm = cfg
            .file_name()
            .map_or("config".into(), |s| s.to_string_lossy());
        let ts = Local::now().format("%Y%m%d-%H%M%S");
        let bak = cfg.with_file_name(format!("{nm}.bak-{ts}"));
        fs::copy(cfg, &bak)?;
        Some(bak)
    } else {
        None
    };
    let hbq = sh_quote(&hb.to_string_lossy());
    match kind {
        AgentKind::Codex => {
            let cur = fs::read_to_string(cfg).unwrap_or_default();
            if !cur.contains(HOOK_TAG) {
                let sh_cmd = format!(
                    "if [ -n \"$SNAILDOCK_SURFACE_ID\" ] && [ -x {hbq} ]; then {hbq} \"$0\"; fi"
                );
                if let Ok(mut doc) = cur.parse::<toml_edit::DocumentMut>() {
                    let mut arr = toml_edit::Array::new();
                    arr.push("/bin/sh");
                    arr.push("-c");
                    arr.push(sh_cmd.as_str());
                    doc["notify"] = toml_edit::value(arr);
                    let rendered = doc.to_string();
                    let body = if rendered.contains("Managed by SnailDock L3 Hook") {
                        rendered
                    } else {
                        format!("# Managed by SnailDock L3 Hook\n{rendered}")
                    };
                    fs::write(cfg, body)?;
                } else {
                    let lit = toml_edit::Value::from(sh_cmd).to_string();
                    let n = format!(
                        "# Managed by SnailDock L3 Hook\nnotify = [\"/bin/sh\", \"-c\", {lit}]\n"
                    );
                    fs::write(cfg, format!("{n}{cur}"))?;
                }
            }
        }
        AgentKind::Shell => {}
        _ => {
            let cmd =
                format!("if [ -n \"$SNAILDOCK_SURFACE_ID\" ] && [ -x {hbq} ]; then {hbq}; fi");
            let raw = fs::read_to_string(cfg).ok();
            let val = raw.as_deref().and_then(jparse_str).filter(Value::is_object);
            let mut root = val.unwrap_or_else(|| json!({}));
            let obj = root.as_object_mut().unwrap();
            if !obj.get("hooks").is_some_and(Value::is_object) {
                obj.insert("hooks".into(), json!({}));
            }
            let hobj = obj.get_mut("hooks").unwrap().as_object_mut().unwrap();
            let entry = json!({ "matcher": "", "hooks": [cmd_obj(cmd)] });
            for ev in HOOK_EVENTS.split(' ') {
                if let Some(v) = hobj.entry(ev).or_insert_with(|| json!([])).as_array_mut() {
                    if !v.iter().any(|it| it.to_string().contains(HOOK_TAG)) {
                        v.push(entry.clone());
                    }
                }
            }
            if matches!(kind, AgentKind::Claude | AgentKind::Agy) {
                let sl = obj.get("statusLine");
                let cur = sl
                    .and_then(|s| jstr(s, "command").or_else(|| s.as_str()))
                    .map(str::to_string);
                if cur.as_deref().is_none_or(|c| !c.contains(ORIG_HEX_MARKER)) {
                    let w = wrap_snaildock_statusline_command(cur.as_deref(), hb);
                    obj.insert("statusLine".into(), cmd_obj(w));
                }
            }
            fs::write(cfg, serde_json::to_vec_pretty(&root)?)?;
        }
    }
    Ok(backup)
}

pub fn wrap_snaildock_statusline_command(existing_cmd: Option<&str>, hook_bin: &Path) -> String {
    let hbq = sh_quote(&hook_bin.to_string_lossy());
    let orig = existing_cmd
        .and_then(trim_ne)
        .filter(|s| !s.contains(ORIG_HEX_MARKER));
    let Some(orig) = orig else {
        return format!(
            "_snaildock_sl=$(cat); if [ -n \"$SNAILDOCK_SURFACE_ID\" ] && [ -x {hbq} ]; then printf '%s' \"$_snaildock_sl\" | {hbq} StatusLine >/dev/null 2>&1; fi {ORIG_HEX_MARKER}none#"
        );
    };
    let hex: String = orig.bytes().map(|b| format!("{b:02x}")).collect();
    let sq = sh_quote(orig);
    format!(
        "_snaildock_sl=$(cat); if [ -n \"$SNAILDOCK_SURFACE_ID\" ] && [ -x {hbq} ]; then printf '%s' \"$_snaildock_sl\" | {hbq} StatusLine >/dev/null 2>&1 & fi; printf '%s' \"$_snaildock_sl\" | /bin/sh -c {sq} {ORIG_HEX_MARKER}{hex}#"
    )
}

pub fn unwrap_snaildock_statusline_command(cmd: &str) -> Option<String> {
    let hex = between(cmd, ORIG_HEX_MARKER, "#")?;
    if hex == "none" || hex.is_empty() || hex.len() % 2 != 0 {
        return None;
    }
    let hex_b = |i| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    let b: Option<Vec<_>> = (0..hex.len()).step_by(2).map(hex_b).collect();
    String::from_utf8(b?).ok()
}

pub fn are_codex_hooks_trusted(proj: &Path, cfg: &Path) -> bool {
    let doc = read_toml(cfg);
    let projs = doc
        .as_ref()
        .and_then(|d| d.get("projects")?.as_table_like());
    let Some(projs) = projs else {
        return false;
    };
    let p = proj.to_string_lossy();
    let trusted = projs.iter().any(|(k, v)| {
        v.as_table_like()
            .and_then(|t| t.get("trust_level")?.as_str())
            == Some("trusted")
            && (p.as_ref() == k || p.starts_with(&format!("{}/", k.trim_end_matches('/'))))
    });
    trusted
}

pub fn disconnect_agent_l3_hook(kind: AgentKind, cfg: &Path) -> anyhow::Result<bool> {
    if !cfg.exists() {
        return Ok(false);
    }
    let raw = fs::read_to_string(cfg)?;
    if kind == AgentKind::Codex {
        let body = if let Ok(mut doc) = raw.parse::<toml_edit::DocumentMut>() {
            let has = doc
                .get("notify")
                .is_some_and(|v| v.to_string().contains(HOOK_TAG));
            if has {
                doc.remove("notify");
            }
            doc.to_string()
        } else {
            raw
        };
        let keep = |l: &&str| !any_pat(l, "Managed by SnailDock L3 Hook|snaildock-hook");
        let mut out: Vec<_> = body.lines().filter(keep).collect();
        out.push("");
        fs::write(cfg, out.join("\n"))?;
    } else if let Some(mut root) = jparse_str(&raw) {
        if let Some(hooks) = root.get_mut("hooks").and_then(Value::as_object_mut) {
            for arr in hooks.values_mut().filter_map(Value::as_array_mut) {
                arr.retain(|it| !it.to_string().contains(HOOK_TAG));
            }
        }
        let sl = root.get("statusLine").and_then(|s| jstr(s, "command"));
        let rest = sl
            .filter(|c| c.contains(ORIG_HEX_MARKER))
            .map(unwrap_snaildock_statusline_command);
        if let (Some(orig), Some(obj)) = (rest, root.as_object_mut()) {
            match orig {
                Some(c) => obj.insert("statusLine".into(), cmd_obj(c)),
                None => obj.remove("statusLine"),
            };
        }
        fs::write(cfg, serde_json::to_vec_pretty(&root)?)?;
    }
    Ok(true)
}

pub fn validate_account_alias(
    alias: &str,
    existing: &[AgentAccount],
    edit: Option<&str>,
) -> Result<(), &'static str> {
    const RESERVED: &str = "claude codex codebuddy grok agy snaildock sh zsh bash fish git sudo rm cp mv ls cat python python3 node npm cargo";
    let t = alias.trim();
    let ok_ch = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
    let dup =
        |a: &AgentAccount| edit != Some(a.id.as_str()) && a.command_alias.as_deref() == Some(t);
    match () {
        _ if t.is_empty() => Err("accounts.aliasError.empty"),
        _ if t.len() > 32 => Err("accounts.aliasError.tooLong"),
        _ if !t.bytes().all(ok_ch) => Err("accounts.aliasError.invalidChars"),
        _ if has_word(RESERVED, &t.to_ascii_lowercase()) => Err("accounts.aliasError.reserved"),
        _ if existing.iter().any(dup) => Err("accounts.aliasError.duplicate"),
        _ => Ok(()),
    }
}

pub fn provision_isolated_account(
    acc: &AgentAccount,
    hook_bin: &Path,
) -> anyhow::Result<Vec<String>> {
    let (mut notes, exp, k) = (Vec::new(), expand_tilde(&acc.config_dir), acc.agent_kind);
    fs::create_dir_all(&exp)?;
    let cfg = exp.join(config_filename(k));
    if k == AgentKind::Codex {
        let mut doc = read_toml(&cfg).unwrap_or_default();
        if !doc.contains_key("cli_auth_credentials_store") {
            if cfg.exists() {
                let _ = fs::copy(&cfg, exp.join("config.toml.bak"));
            }
            doc["cli_auth_credentials_store"] = toml_edit::value("file");
            fs::write(&cfg, doc.to_string())?;
            notes.push("cli_auth_credentials_store = \"file\"".into());
        }
        let _ = connect_agent_l3_hook(AgentKind::Codex, &cfg, hook_bin);
    } else if k != AgentKind::Shell && connect_agent_l3_hook(k, &cfg, hook_bin).is_ok() {
        notes.push("L3 Hook".into());
    }
    let raw_a = acc
        .command_alias
        .as_deref()
        .filter(|_| acc.expose_externally);
    let alias = raw_a.and_then(trim_ne);
    if let (Some(alias), Some(home)) = (alias, dirs::home_dir()) {
        if validate_account_alias(alias, &[], None).is_ok() {
            let bin_d = home.join(".local/bin");
            let _ = fs::create_dir_all(&bin_d);
            let shim = bin_d.join(alias);
            let owned = !shim.exists()
                || fs::read_to_string(&shim).is_ok_and(|c| c.contains("Managed by SnailDock"));
            if owned {
                let key = k.config_env_var().unwrap_or("SNAILDOCK_CONFIG_DIR");
                let ed = sh_quote(&exp.to_string_lossy());
                let id = sh_quote(&acc.id);
                let exe = sh_quote(k.executable());
                let sh = format!(
                    "#!/bin/sh\n# Managed by SnailDock (account-shim)\nexport {key}={ed}\nexport SNAILDOCK_AGENT_ACCOUNT_ID={id}\nexec {exe} \"$@\"\n"
                );
                fs::write(&shim, sh)?;
                #[cfg(unix)]
                let _ = fs::set_permissions(&shim, fs::Permissions::from_mode(0o755));
                notes.push(format!("alias `{alias}`"));
            }
        }
    }
    Ok(notes)
}

pub fn probe_account_auth_state(kind: AgentKind, config_dir: &str) -> AccountAuthState {
    use AccountAuthState::*;
    let dir = expand_tilde(config_dir);
    if !dir.is_dir() {
        return NeedsLogin;
    }
    if kind == AgentKind::Shell {
        return Authorized;
    }
    let (_, files, dirs) = storage_spec(kind);
    let has_f = |r: &str| {
        !r.is_empty() && fs::metadata(dir.join(r)).is_ok_and(|m| m.is_file() && m.len() > 16)
    };
    let has_d = |r: &str| !r.is_empty() && dir.join(r).is_dir();
    let tok =
        || fs::read_to_string(dir.join("settings.json")).is_ok_and(|s| any_pat(&s, "apiKey|token"));
    let ok = files.split('|').any(has_f) || dirs.split('|').any(has_d);
    if ok || (kind == AgentKind::Grok && tok()) {
        Authorized
    } else if read_dir_entries(&dir).next().is_some() {
        Initialized
    } else {
        NeedsLogin
    }
}

pub fn discover_existing_account_dirs(configured: &[AgentAccount]) -> Vec<DiscoveredAccountDir> {
    use AgentKind::*;
    const PFX: &[(&str, AgentKind)] = &[
        (".claude", Claude),
        (".codex", Codex),
        (".codebuddy", CodeBuddy),
        (".grok", Grok),
    ];
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let ex: HashSet<_> = configured
        .iter()
        .map(|a| expand_tilde(&a.config_dir))
        .collect();
    let mut found: Vec<_> = read_dir_entries(&home).filter_map(|e| {
        let p = e.path();
        if !p.is_dir() || ex.contains(&p) { return None; }
        let name = p.file_name()?.to_str()?;
        let (k, suf) = PFX.iter().find_map(|&(px, k)| {
            let s = name.strip_prefix(px)?.strip_prefix(['-', '_'])?;
            (!(s.is_empty() || (k == CodeBuddy && s == "code"))).then_some((k, s))
        })?;
        let tilde = format!("~/{name}");
        let clean: String = suf.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).take(20).collect();
        let cand = format!("{}-{clean}", k.id());
        let alias = validate_account_alias(&cand, configured, None).ok().map_or_else(String::new, |()| cand);
        let auth_state = probe_account_auth_state(k, &tilde);
        let lbl = format!("{} ({suf})", k.short_name());
        Some(mk!(DiscoveredAccountDir => agent_kind: k, auth_state, config_dir: tilde, suggested_label: lbl, suggested_alias: alias))
    }).collect();
    found.sort_by(|a, b| a.config_dir.cmp(&b.config_dir));
    found
}
