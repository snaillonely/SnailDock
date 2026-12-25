use std::collections::HashMap;
use std::sync::OnceLock;

use snaildock_domain::AgentKind;
use parking_lot::Mutex;
use snaildock_terminal::PtyTerminal;

#[derive(Clone, Default)]
pub(crate) struct PtyScreenSignals {
    pub waiting_approval: Option<String>,
    pub subagent_count: usize,
    pub background_task_count: usize,
    pub actively_working: bool,
}

const YES_PROCEED: &str = "1. yes, proceed|yes, proceed (|yes, and don't ask again|1. yes, run command|yes, run command|yes, and always allow|1. yes, allow|1. yes, approve";
const ESC_ALLOW: &str = "(esc)|esc to cancel|allow once|allow always|always allow|persist to settings.json|no, cancel|tab amend|ctrl+r review|don't ask again";
const APPR_IN: &str = "do you want to proceed?|do you want to make this edit|do you want to create |do you want to run |allow execution of |allow this action|approve this command";
const APPR_PFX: &str =
    "requesting permission for:|run this tool?|edit this file?|write this file?|delete this file?";
const SUB_PHRASES: &str = " local agent| agent running| agents running| subagent running| subagents running| running agent| running subagent";
const BG_PHRASES: &str = " background task| background shell| background terminal running| background terminals running| bash running| bashes running| running task";
const BG_DONE: &str =
    " done| finished| completed| failed| exited| stopped| killed| canceled| cancelled| daemon";
const LIVE_CUES: &str = "working|thinking|running|compacting|booting|waiting|searching|reading|editing|generating|generation|writing|analyzing|executing|checking|building|testing|step |steps |s •|s ·";

fn any_in(s: &str, p: &str) -> bool {
    p.split('|').any(|x| s.contains(x))
}
fn any_pfx(s: &str, p: &str) -> bool {
    p.split('|').any(|x| s.starts_with(x))
}
fn is_bullet(c: char) -> bool {
    "●•◦◐◓◑◒✻✽✶✢⟳".contains(c) || ('\u{2800}'..='\u{28FF}').contains(&c)
}
fn strip_bullet(s: &str) -> Option<&str> {
    let mut cs = s.chars();
    is_bullet(cs.next()?).then(|| cs.as_str().trim_start())
}

pub(crate) fn inspect_pty_screen_signals_cached(
    session_id: &str,
    eff_kind: AgentKind,
    pty: &PtyTerminal,
) -> PtyScreenSignals {
    type PtySignalCache = HashMap<(String, AgentKind), ((usize, u64), PtyScreenSignals)>;
    static CACHE: OnceLock<Mutex<PtySignalCache>> = OnceLock::new();
    let (ver, key) = (
        (std::ptr::from_ref(pty) as usize, pty.version()),
        (session_id.to_string(), eff_kind),
    );
    let cache = CACHE.get_or_init(Default::default);
    if let Some((_, sig)) = cache.lock().get(&key).filter(|(v, _)| *v == ver) {
        return sig.clone();
    }
    let ls = pty.recent_screen_plain_lines_shared(28);
    let wa = detect_pty_waiting_approval(eff_kind, &ls);
    let sub = detect_pty_active_subagent_count(eff_kind, &ls);
    let bg = detect_pty_active_bg_task_count(eff_kind, &ls);
    let work = wa.is_none() && (sub > 0 || bg > 0 || detect_working_cue_only(eff_kind, &ls));
    let sig = PtyScreenSignals {
        waiting_approval: wa,
        subagent_count: sub,
        background_task_count: bg,
        actively_working: work,
    };
    let mut g = cache.lock();
    if g.len() > 128 && !g.contains_key(&key) {
        g.clear();
    }
    g.insert(key, (ver, sig.clone()));
    sig
}

fn is_approval_choice(after: &str) -> bool {
    let t = after.trim_start();
    let b = t.as_bytes();
    if b.first().is_some_and(u8::is_ascii_digit) {
        let i = b
            .iter()
            .position(|c| !c.is_ascii_digit())
            .unwrap_or(b.len());
        if matches!(b.get(i), Some(b'.' | b')')) {
            return true;
        }
    }
    let lc = t.to_ascii_lowercase();
    let pfx = "yes,|yes |no,|no |allow |allow,|approve |deny |reject |[y/n]|(y/n)";
    "yes|no|allow|approve|deny|reject"
        .split('|')
        .any(|e| lc == e)
        || any_pfx(&lc, pfx)
}

pub fn detect_pty_waiting_approval(kind: AgentKind, screen_lines: &[String]) -> Option<String> {
    if kind == AgentKind::Shell || screen_lines.is_empty() {
        return None;
    }
    let [cue, shell, yes, codex, conf, sel, num, c2, esc] = [1u16, 2, 4, 8, 16, 32, 64, 128, 256];
    let rules = [
        (codex | cue, "no, and tell codex what to do differently"),
        (yes | cue, YES_PROCEED),
        (esc | cue, ESC_ALLOW),
    ];
    let (mut f, mut hr, mut hdr) = (0u16, 0usize, None::<&'static str>);
    for raw in screen_lines.iter().rev() {
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        if t.chars().all(|c| "─━═╭╮╰╯┌┐└┘├┤┬┴┼".contains(c))
            && t.chars().filter(|&c| "─━═".contains(c)).count() >= 16
        {
            hr += 1;
            if f & cue == 0 && hr >= 2 {
                break;
            }
            continue;
        }
        let inner = t.trim_matches(['│', '┃', '║']).trim();
        if inner.is_empty() {
            continue;
        }
        let lc = inner.to_ascii_lowercase();
        if lc.contains("esc to interrupt") {
            return None;
        }
        let pr = inner.starts_with(['›', '>', '❯']);
        if pr || inner.starts_with(['▸', '●']) {
            let pat = if pr { "›>❯" } else { "▸●" };
            let after = inner.trim_start_matches(|c| pat.contains(c)).trim_start();
            let ch = is_approval_choice(after);
            let is_n = after.as_bytes().first().is_some_and(u8::is_ascii_digit);
            if pr && !ch && f & cue == 0 {
                break;
            } else if ch && (pr || is_n) {
                f |= cue | if is_n { num } else { 0 };
            }
        }
        let nc = inner
            .trim_start_matches(['›', '>', '❯', '▸', '●'])
            .trim_start();
        if inner.starts_with("$ ")
            || lc == "run this command?"
            || lc.starts_with("requesting permission for:")
            || lc.contains("yes, run command")
        {
            f |= shell;
        }
        if any_pfx(nc, "2. |2) ") {
            f |= c2;
        }
        for (bit, p) in rules {
            if any_in(&lc, p) {
                f |= bit;
            }
        }
        if lc.contains("press enter to confirm or esc to cancel")
            || (lc.contains("navigate") && any_in(&lc, "tab amend|ctrl+r review"))
        {
            f |= conf | cue;
        }
        if any_in(&lc, "enter to select|enter to submit|enter to confirm")
            && any_in(&lc, "esc to cancel|to navigate|tab to add notes")
        {
            f |= sel | cue;
        }
        if lc.contains("would you like to run the following command?")
            || lc.starts_with("run this command?")
        {
            hdr = Some("shell");
        } else if lc.contains("would you like to make the following edits?") {
            hdr = Some("apply_patch");
        } else if (lc.starts_with("would you like to ") && lc.ends_with('?'))
            || lc == "allow this tool?"
            || any_in(&lc, APPR_IN)
            || any_pfx(&lc, APPR_PFX)
        {
            hdr.get_or_insert("approval");
        }
    }
    let def = if f & shell != 0 { "shell" } else { "approval" };
    match (hdr, f) {
        (Some(t), f) if f & (cue | num) != 0 => Some(t),
        (_, f) if f & (codex | conf) != 0 || (f & yes != 0 && f & (c2 | esc) != 0) => Some(def),
        (_, f) if f & sel != 0 => Some("input"),
        (_, f) if f & (num | c2 | esc) == (num | c2 | esc) => Some(def),
        _ => None,
    }
    .map(str::to_string)
}

fn pty_lines_below_prompt(ls: &[String]) -> (Vec<&str>, bool) {
    let (mut below, mut saw) = (Vec::new(), false);
    for raw in ls.iter().rev() {
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        let lead = t.trim_start_matches(['│', '┃', '║']).trim_start();
        if lead.starts_with(['>', '›', '❯', '$', '%']) {
            saw = true;
            break;
        }
        below.push(t);
    }
    if !saw {
        below.truncate(8);
    }
    below.reverse();
    (below, saw)
}

fn max_count_before<'a>(lc: &str, phrases: impl Iterator<Item = &'a str>) -> usize {
    let mut best = 0;
    for ph in phrases {
        let mut pos = 0;
        while let Some(rel) = lc[pos..].find(ph) {
            let hit = pos + rel;
            let bef = lc[..hit].trim_end();
            let ns = bef
                .rfind(|c: char| !c.is_ascii_digit())
                .map_or(0, |i| i + 1);
            let ok = bef[..ns]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '-');
            if ok {
                let n = bef[ns..]
                    .parse::<usize>()
                    .ok()
                    .filter(|n| (1..=999).contains(n));
                if let Some(n) = n {
                    best = best.max(n);
                }
            }
            pos = hit + ph.len();
        }
    }
    best
}

#[cfg(test)]
pub(crate) fn extract_positive_count_before_phrases(lc: &str, phrases: &[&str]) -> usize {
    max_count_before(lc, phrases.iter().copied())
}

fn has_bg_done(s: &str) -> bool {
    BG_DONE.split('|').any(|p| s.ends_with(p))
}

fn is_live_bg_entry(t: &str) -> bool {
    let Some(r) = strip_bullet(t).filter(|r| !any_pfx(r, "Agent(|Subagent(")) else {
        return false;
    };
    let Some((clk, body)) = r.strip_prefix('[').and_then(|s| s.split_once(']')) else {
        return false;
    };
    let body = body.trim_start();
    let ok_clk = (4..=8).contains(&clk.len())
        && clk.contains(':')
        && clk.bytes().all(|b| b.is_ascii_digit() || b == b':');
    if body.is_empty() || !ok_clk {
        return false;
    }
    let lc = body.to_ascii_lowercase();
    let cl = lc.trim_end_matches(['…', '.', ' ']);
    !has_bg_done(cl)
        && (cl == "running"
            || cl.ends_with(" running")
            || any_in(cl, " running (| running ·| running •"))
}

pub fn detect_pty_active_subagent_count(kind: AgentKind, screen_lines: &[String]) -> usize {
    if kind == AgentKind::Shell || screen_lines.is_empty() {
        return 0;
    }
    let (below, saw) = pty_lines_below_prompt(screen_lines);
    let (mut bullets, mut footer) = (0, 0);
    for l in below {
        if strip_bullet(l).is_some_and(|r| any_pfx(r, "Agent(|Subagent(") && r.contains(')')) {
            bullets += 1;
        }
        if saw {
            footer = footer.max(max_count_before(
                &l.to_ascii_lowercase(),
                SUB_PHRASES.split('|'),
            ));
        }
    }
    if bullets > 0 {
        bullets
    } else {
        footer
    }
}

pub fn detect_pty_active_bg_task_count(kind: AgentKind, screen_lines: &[String]) -> usize {
    if kind == AgentKind::Shell || screen_lines.is_empty() {
        return 0;
    }
    let (below, saw) = pty_lines_below_prompt(screen_lines);
    let (mut entries, mut footer) = (Vec::<String>::new(), 0);
    for l in below {
        if l.chars().all(|c| "─━═╌┄╭╮╰╯┌┐└┘ ".contains(c)) {
            continue;
        }
        let lc = l.to_ascii_lowercase();
        if saw {
            footer = footer.max(max_count_before(&lc, BG_PHRASES.split('|')));
        }
        if l.chars().next().is_some_and(is_bullet) {
            entries.push(l.to_string());
        } else if let Some(cur) = entries.last_mut() {
            let done = has_bg_done(cur.to_ascii_lowercase().trim_end_matches(['…', '.', ' ']));
            if !any_in(&lc, "auto mode|shift+tab|ctrl+c| · | • ") && !is_live_bg_entry(cur) && !done
            {
                let (lw, fw) = (
                    cur.split_whitespace().last().unwrap_or(""),
                    l.split_whitespace().next().unwrap_or(""),
                );
                if lw.is_empty()
                    || fw.is_empty()
                    || !format!("{lw}{fw}").eq_ignore_ascii_case("running")
                {
                    cur.push(' ');
                }
                cur.push_str(l);
            }
        }
    }
    let bullets = entries.iter().filter(|e| is_live_bg_entry(e)).count();
    if bullets > 0 {
        bullets
    } else {
        footer
    }
}

fn is_braille_spinner(c: char) -> bool {
    ('\u{2801}'..='\u{28FF}').contains(&c)
}

fn is_checklist_or_rule_line(raw: &str, t: &str, lc: &str) -> bool {
    if t.chars().all(|c| "─━═╌┄╭╮╰╯┌┐└┘├┤┬┴┼ ".contains(c)) {
        return true;
    }
    if any_pfx(
        lc,
        "○ thought for |▸ thought for |● ran |● explored |● edited ",
    ) {
        return false;
    }
    raw.starts_with("    ")
        || t.chars()
            .next()
            .is_some_and(|c| "└├│✓✔●○◦▸▾⋮".contains(c))
}

fn is_live_braille_status(t: &str) -> bool {
    let Some(first) = t.chars().next().filter(|&c| is_braille_spinner(c)) else {
        return false;
    };
    let rest = t[first.len_utf8()..]
        .trim_start_matches(is_braille_spinner)
        .trim_start();
    if rest.is_empty() {
        return false;
    }
    let rlc = rest.to_ascii_lowercase();
    let has_steps = rlc.split_once(" steps").is_some_and(|(lhs, _)| {
        lhs.split_once('/').is_some_and(|(a, b)| {
            !a.is_empty()
                && !b.is_empty()
                && a.bytes().all(|x| x.is_ascii_digit())
                && b.bytes().all(|x| x.is_ascii_digit())
        })
    });
    has_steps || rest.contains("...") || rest.contains('…') || any_in(&rlc, LIVE_CUES)
}

fn detect_working_cue_only(kind: AgentKind, ls: &[String]) -> bool {
    let (mut saw_prompt, mut past_prior_prompt, mut prose_above_prompt) = (false, false, 0usize);
    for raw in ls.iter().rev() {
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        let inner = t.trim_start_matches(['│', '┃', '║']).trim_start();
        if inner.starts_with(['›', '>', '❯', '$', '%']) {
            if !saw_prompt {
                saw_prompt = true;
            } else {
                past_prior_prompt = true;
            }
            continue;
        }
        let lc = t.to_ascii_lowercase();
        let intr = lc.contains("esc to interrupt")
            && (any_in(&lc, LIVE_CUES) || t.contains(['…', '•', '◦', '·']));
        let cb = t
            .chars()
            .next()
            .is_some_and(|c| c == '•' || c == '◦' || is_braille_spinner(c));
        let codex_cb =
            kind == AgentKind::Codex && cb && any_in(&lc, "working (|thinking (|compacting (");
        let braille_live =
            !past_prior_prompt && prose_above_prompt <= 2 && is_live_braille_status(t);
        if intr || codex_cb || braille_live {
            return true;
        }
        if saw_prompt && !is_checklist_or_rule_line(raw, t, &lc) {
            prose_above_prompt += 1;
        }
    }
    false
}

pub fn detect_pty_active_working_signal(kind: AgentKind, screen_lines: &[String]) -> bool {
    kind != AgentKind::Shell
        && (detect_pty_active_subagent_count(kind, screen_lines) > 0
            || detect_pty_active_bg_task_count(kind, screen_lines) > 0
            || detect_working_cue_only(kind, screen_lines))
}
