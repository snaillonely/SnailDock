use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use chrono::Local;
use snaildock_domain::AgentKind;
use serde_json::Value;

use crate::hooks::{agent_storage_root, expand_tilde, find_executable};
use crate::scan::codex_recent;
use crate::telemetry::parse_live_telemetry_from_file;
use crate::{any_pat, jarr, jf64, jparse_str, jstr_any, jstr_ne, jstr_or, parse_ts_us, put};

records! {
    pub QuotaWindowSample [Debug, Clone, serde::Serialize, serde::Deserialize] {
        bucket_id, label, display_title: String; is_third_party: bool;
        used_percent: u8; resets_at_epoch: Option<i64>;
    }
}

pub(crate) fn pct_u8(v: f64) -> u8 {
    v.round().clamp(0.0, 100.0) as u8
}
pub(crate) fn simple_quota(k: AgentKind, l: &str, u: u8, r: Option<i64>) -> QuotaWindowSample {
    mk!(QuotaWindowSample => bucket_id: format!("{}-{l}", k.id()), label: l.into(), display_title: format!("{l} ({})", k.compact_name()), is_third_party: false, used_percent: u, resets_at_epoch: r)
}
pub fn estimate_context_window_capacity(model: &str, kind: AgentKind) -> u64 {
    let m = model.to_ascii_lowercase();
    match () {
        _ if any_pat(&m, "[1m]|gemini|1m") => 1_000_000,
        _ if any_pat(&m, "codex|gpt-5") => 272_000,
        _ if m.contains("deepseek") => 128_000,
        _ if kind == AgentKind::Agy => 1_000_000,
        _ if kind == AgentKind::Codex => 272_000,
        _ => 200_000,
    }
}
pub(crate) fn run_cmd_timeout(cmd: &mut Command, dur: Duration) -> std::io::Result<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut ch = cmd.spawn()?;
    std::thread::scope(|s| {
        let mut pipe = ch.stdout.take().unwrap();
        let rd = s.spawn(move || {
            let mut b = Vec::new();
            pipe.read_to_end(&mut b).map(|_| b)
        });
        let end = Instant::now() + dur;
        loop {
            match ch.try_wait() {
                Ok(Some(status)) => {
                    let stdout = rd.join().unwrap_or_else(|_| Ok(Vec::new()))?;
                    return Ok(mk!(Output => status, stdout, stderr: Vec::new()));
                }
                Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
                other => {
                    let _ = ch.kill();
                    let _ = ch.wait();
                    let _ = rd.join();
                    other?;
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
            }
        }
    })
}

pub fn probe_agent_quotas_active(
    k: AgentKind,
    _m: &str,
    acct: Option<&str>,
    proxy: Option<&str>,
) -> Vec<QuotaWindowSample> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let (root, now) = (agent_storage_root(k, &home, acct), Local::now().timestamp());
    match k {
        AgentKind::Codex => {
            let sd = root.join("sessions");
            let fs = codex_recent(&sd, Some(3), Some(12), now - 7 * 86_400);
            let norm = |mut q: QuotaWindowSample| {
                if q.resets_at_epoch.is_some_and(|r| r <= now) {
                    (q.used_percent, q.resets_at_epoch) = (0, None);
                }
                q
            };
            let grab = |t: crate::telemetry::LiveTranscriptTelemetry| {
                let it = [t.quota_5h, t.quota_7d].into_iter().flatten();
                let out: Vec<_> = it.map(&norm).collect();
                (!out.is_empty()).then_some(out)
            };
            fs.into_iter()
                .take(4)
                .filter_map(|(_, p)| parse_live_telemetry_from_file(k, &p))
                .find_map(grab)
                .unwrap_or_default()
        }
        AgentKind::Agy => {
            let Some(bin) = find_executable("agy") else {
                return Vec::new();
            };
            let mut cmd = Command::new(bin);
            cmd.args(["usage", "--json"])
                .env("AGY_CLI_DISABLE_AUTO_UPDATES", "1");
            if let Some(d) = acct.filter(|s| !s.is_empty()) {
                let exp = expand_tilde(d);
                let ek = k.config_env_var().unwrap_or("CLI_AGENTS_AGY_HOME");
                cmd.envs([(ek, &exp), ("ANTIGRAVITY_CONFIG_DIR", &exp)]);
            }
            if let Some(p) = proxy.filter(|s| !s.is_empty()) {
                cmd.envs([("HTTP_PROXY", p), ("HTTPS_PROXY", p), ("ALL_PROXY", p)]);
            }
            let out = run_cmd_timeout(&mut cmd, Duration::from_secs(8))
                .ok()
                .filter(|o| o.status.success());
            let val = out.and_then(|o| jparse_str(String::from_utf8_lossy(&o.stdout).trim()));
            val.map_or_else(Vec::new, |v| extract_agy_or_generic_quota_buckets(&v, k))
        }
        _ => Vec::new(),
    }
}

fn reset_epoch(v: &Value) -> Option<i64> {
    let ks = "reset_time resetTime resets_at reset_at";
    ks.split(' ')
        .find_map(|k| v.get(k).and_then(parse_ts_us))
        .map(|u| u / 1_000_000)
}
fn build_agy_bucket(b: &Value, gname: &str) -> Option<(u8, QuotaWindowSample)> {
    let bid = jstr_ne(b, "id")?;
    let rem = jf64(b, "remaining_fraction remainingFraction");
    let used = rem
        .map(|r| 100u8.saturating_sub(pct_u8(r.clamp(0.0, 1.0) * 100.0)))
        .or_else(|| jf64(b, "used_percent usedPercent").map(pct_u8))?;
    let reset = (used > 0 || rem.unwrap_or(1.0 - used as f64 / 100.0) < 0.9999)
        .then(|| reset_epoch(b))
        .flatten();
    let (id, g) = (bid.to_ascii_lowercase(), gname.to_ascii_lowercase());
    let w = jstr_or(b, "window").to_ascii_lowercase();
    let is_7d = any_pat(&id, "week|7d") || any_pat(&w, "week|7d");
    let win = if is_7d { "7d" } else { "5h" };
    let is_3p =
        id.starts_with("3p") || any_pat(&id, "3p-|claude|gpt") || any_pat(&g, "claude|gpt|third");
    let rank = match id.as_str() {
        "3p-5h" => 0,
        "3p-weekly" => 1,
        "gemini-5h" => 2,
        "gemini-weekly" => 3,
        _ => 4 + (u8::from(!is_3p) * 2) + u8::from(is_7d),
    };
    let title = format!("{bid} ({} {win})", if is_3p { "3P" } else { "1P" });
    Some((
        rank,
        mk!(QuotaWindowSample => bucket_id: bid.into(), label: win.into(), display_title: title, is_third_party: is_3p, used_percent: used, resets_at_epoch: reset),
    ))
}

pub fn extract_agy_or_generic_quota_buckets(root: &Value, k: AgentKind) -> Vec<QuotaWindowSample> {
    let g = root
        .pointer("/command/data/groups")
        .or_else(|| root.pointer("/data/groups"))
        .or_else(|| root.get("groups"));
    if let Some(groups) = g.and_then(Value::as_array) {
        let mut ranked: Vec<(u8, QuotaWindowSample)> = Vec::new();
        for grp in groups {
            let gn = jstr_or(grp, "name");
            for (rk, s) in jarr(grp, "buckets")
                .iter()
                .filter_map(|b| build_agy_bucket(b, gn))
            {
                if !ranked.iter().any(|(_, x)| x.bucket_id == s.bucket_id) {
                    ranked.push((rk, s));
                }
            }
        }
        if !ranked.is_empty() {
            ranked.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1.bucket_id.cmp(&b.1.bucket_id))
            });
            return ranked.into_iter().map(|(_, s)| s).collect();
        }
    }
    fn visit(n: &Value, k: AgentKind, q: &mut [Option<QuotaWindowSample>; 2]) {
        match n {
            Value::Object(map) => {
                let u = jf64(n, "used_percent usedPercent used_percentage")
                    .or_else(|| {
                        jf64(n, "remaining_fraction remainingFraction")
                            .map(|r| (1.0 - r.clamp(0.0, 1.0)) * 100.0)
                    })
                    .or_else(|| {
                        jf64(n, "remaining_percent remainingPercent")
                            .map(|r| (100.0 - r).clamp(0.0, 100.0))
                    });
                if let Some(u) = u {
                    let h = jstr_any(n, "window label name period")
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let (u, r) = (pct_u8(u), reset_epoch(n));
                    if !any_pat(&h, "7d|week") && q[0].is_none() {
                        q[0] = Some(simple_quota(k, "5h", u, r));
                    } else if q[1].is_none() {
                        q[1] = Some(simple_quota(k, "7d", u, r));
                    }
                }
                for (key, ch) in map {
                    let kl = key.to_ascii_lowercase();
                    if any_pat(&kl, "seven|7d|week") || kl == "secondary" {
                        let mut sub = [None, None];
                        visit(ch, k, &mut sub);
                        if q[1].is_none() {
                            let s = sub[1].take().or_else(|| sub[0].take());
                            put(
                                &mut q[1],
                                s.map(|s| simple_quota(k, "7d", s.used_percent, s.resets_at_epoch)),
                            );
                        }
                    } else {
                        visit(ch, k, q);
                    }
                }
            }
            Value::Array(arr) => arr.iter().for_each(|i| visit(i, k, q)),
            _ => {}
        }
    }
    let mut q = [None, None];
    visit(root, k, &mut q);
    q.into_iter().flatten().collect()
}
