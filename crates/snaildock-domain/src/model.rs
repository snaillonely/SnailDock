//! Canonical model ID vs. UI display-name separation and normalization.

type EffortTier = (&'static str, &'static str, &'static str);
pub(crate) const EFFORT_TIERS: [EffortTier; 6] = [
    ("xhigh", "XHigh", "XHIGH"),
    ("high", "High", "HIGH"),
    ("medium", "Medium", "MEDIUM"),
    ("low", "Low", "LOW"),
    ("minimal", "Minimal", "LOW"),
    ("max", "Max", "XHIGH"),
];
const GEMINI4_CODENAMES: [&str; 5] = ["argon", "carbon", "helium", "hydrogen", "neon"];
const FIRST_PARTY_PREFIXES: [&str; 5] = ["anthropic/", "google/", "gemini/", "openai/", "xai/"];

pub fn looks_like_model_display_name(raw: &str) -> bool {
    let s = raw.trim();
    !s.is_empty() && (s.contains(' ') || s.contains('('))
}

fn is_claude_tier(s: &str) -> bool {
    matches!(s, "opus" | "sonnet" | "haiku")
}

fn starts_digit(s: &str) -> bool {
    s.as_bytes().first().is_some_and(u8::is_ascii_digit)
}

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_date8(s: &str) -> bool {
    s.len() == 8 && s.starts_with("20") && all_digits(s)
}

fn alnum_lower(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn strip_date8(s: &str) -> Option<&str> {
    (s.len() > 8)
        .then(|| s.split_at(s.len() - 8))
        .and_then(|(h, t)| is_date8(t).then_some(h))
}

fn clean_opt(o: Option<&str>) -> Option<&str> {
    o.map(str::trim).filter(|s| !s.is_empty())
}

fn title_case(w: &str) -> String {
    let mut c = w.chars();
    c.next().map_or_else(String::new, |f| {
        format!(
            "{}{}",
            f.to_ascii_uppercase(),
            c.as_str().to_ascii_lowercase()
        )
    })
}

pub fn split_model_display_and_effort(raw: &str) -> (String, Option<String>) {
    let t = raw.trim();
    let (b, tier) = match extract_paren_effort(t) {
        (b, Some(x)) => (b, Some(x)),
        _ => extract_slug_effort(t),
    };
    (b.into(), tier.map(|(_, _, badge)| badge.into()))
}

fn extract_paren_effort(s: &str) -> (&str, Option<EffortTier>) {
    let t = s.trim();
    t.strip_suffix(')')
        .and_then(|x| x.rsplit_once('('))
        .and_then(|(h, inner)| {
            let (h, low) = (h.trim_end(), inner.trim().to_ascii_lowercase());
            (!h.is_empty())
                .then(|| EFFORT_TIERS.into_iter().find(|(slug, _, _)| *slug == low))
                .flatten()
                .map(|tier| (h, Some(tier)))
        })
        .unwrap_or((t, None))
}

pub(crate) fn extract_slug_effort(s: &str) -> (&str, Option<EffortTier>) {
    let (t, low) = (s.trim(), s.trim().to_ascii_lowercase());
    EFFORT_TIERS
        .into_iter()
        .find_map(|tier| {
            low.strip_suffix(tier.0)
                .and_then(|h| h.strip_suffix('-'))
                .filter(|h| !h.is_empty())
                .map(|h| (&t[..h.len()], Some(tier)))
        })
        .unwrap_or((t, None))
}

fn strip_1m(s: &str) -> (&str, bool) {
    let (t, low) = (s.trim(), s.trim().to_ascii_lowercase());
    ["(1m context)", "(1m)", "[1m]"]
        .into_iter()
        .find_map(|suf| {
            (low.ends_with(suf) && t.len() > suf.len())
                .then(|| t[..t.len() - suf.len()].trim_end())
                .filter(|h| !h.is_empty())
                .map(|h| (h, true))
        })
        .unwrap_or((t, false))
}

fn gemini_codename_eq(a: &str, b: &str) -> bool {
    match (a.strip_prefix("gemini"), b.strip_prefix("gemini")) {
        (Some(ra), Some(rb)) => {
            let ba = ra.as_bytes();
            ba.len() >= 2
                && ba[0].is_ascii_digit()
                && ba[1].is_ascii_lowercase()
                && rb.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                && &ra[1..] == rb
        }
        _ => false,
    }
}

pub fn canonicalize_model_id(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() || !looks_like_model_display_name(t) {
        return t.into();
    }
    let (a, m1) = strip_1m(t);
    let (b, effort) = extract_paren_effort(a);
    let (base, m2) = strip_1m(b);
    let toks: Vec<String> = base
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    let refs: Vec<&str> = toks.iter().map(String::as_str).collect();
    let join_r = |p: String, r: &[&str]| {
        if r.is_empty() {
            p
        } else {
            format!("{p}-{}", r.join("-"))
        }
    };
    let mut out = match refs.as_slice() {
        ["gemini", c] if GEMINI4_CODENAMES.contains(c) => format!("gemini-4-{c}"),
        ["gemini", "4", c] if c.bytes().all(|x| x.is_ascii_alphabetic()) => format!("gemini-4-{c}"),
        [f @ ("gemini" | "grok"), v, r @ ..] if starts_digit(v) => join_r(format!("{f}-{v}"), r),
        ["claude", tier, v] | [tier, v] if is_claude_tier(tier) && starts_digit(v) => {
            let n = v.trim().replace('.', "-");
            if v.starts_with('3') {
                format!("claude-{n}-{tier}")
            } else {
                format!("claude-{tier}-{n}")
            }
        }
        ["claude", v, tier] if starts_digit(v) && is_claude_tier(tier) => {
            format!("claude-{}-{tier}", v.replace('.', "-"))
        }
        [first, r @ ..] if first.starts_with("gpt-") => join_r((*first).into(), r),
        _ => return t.into(),
    };
    if let Some((slug, _, _)) = effort {
        out.push('-');
        out.push_str(slug);
    }
    if m1 || m2 {
        out.push_str("[1m]");
    }
    out
}

pub fn same_canonical_model_id(a: &str, b: &str) -> bool {
    let (na, nb) = (
        alnum_lower(&canonicalize_model_id(a)),
        alnum_lower(&canonicalize_model_id(b)),
    );
    !na.is_empty()
        && !nb.is_empty()
        && (na == nb
            || gemini_codename_eq(&na, &nb)
            || gemini_codename_eq(&nb, &na)
            || matches!((strip_date8(&na), strip_date8(&nb)), (Some(ba), None) if ba == nb)
            || matches!((strip_date8(&na), strip_date8(&nb)), (None, Some(bb)) if na == bb))
}

pub fn resolve_model_id_and_display(
    raw_id: Option<&str>,
    raw_display: Option<&str>,
) -> (Option<String>, Option<String>) {
    let (id_in, disp_in) = (clean_opt(raw_id), clean_opt(raw_display));
    let mut disp = disp_in.map(str::to_string);
    let cid = match (id_in, disp_in) {
        (Some(raw), _) => {
            if looks_like_model_display_name(raw) && disp.is_none() {
                disp = Some(raw.into());
            }
            Some(canonicalize_model_id(raw))
        }
        (None, Some(d)) => Some(canonicalize_model_id(d)),
        (None, None) => None,
    };
    (cid, disp)
}

fn format_known_model_slug(model_id: &str) -> Option<String> {
    let t = model_id.trim();
    if t.is_empty() || looks_like_model_display_name(t) {
        return None;
    }
    let low = t.to_ascii_lowercase();
    let (no1m, has_1m) = low
        .strip_suffix("[1m]")
        .filter(|h| !h.is_empty())
        .map_or((low.as_str(), false), |h| (h, true));
    let slug = FIRST_PARTY_PREFIXES
        .into_iter()
        .find_map(|p| no1m.strip_prefix(p).filter(|s| !s.is_empty()))
        .unwrap_or(no1m);
    let (dated, effort) = extract_slug_effort(slug);
    let base = dated
        .rsplit_once('-')
        .and_then(|(h, d)| (!h.is_empty() && is_date8(d)).then_some(h))
        .unwrap_or(dated);
    let parts: Vec<&str> = base.split('-').filter(|s| !s.is_empty()).collect();
    let mut out = match parts.as_slice() {
        ["gemini", "4", c] if GEMINI4_CODENAMES.contains(c) => format!("Gemini {}", title_case(c)),
        [f @ ("gemini" | "gpt" | "grok"), v, r @ ..] if starts_digit(v) => {
            let pfx = match *f {
                "gemini" => "Gemini ",
                "gpt" => "GPT-",
                _ => "Grok ",
            };
            if r.is_empty() {
                format!("{pfx}{v}")
            } else {
                format!(
                    "{pfx}{v} {}",
                    r.iter()
                        .map(|w| title_case(w))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            }
        }
        ["claude", tier, maj] if is_claude_tier(tier) && starts_digit(maj) => {
            format!("Claude {} {maj}", title_case(tier))
        }
        ["claude", tier, maj, min]
            if is_claude_tier(tier) && all_digits(maj) && all_digits(min) =>
        {
            format!("Claude {} {maj}.{min}", title_case(tier))
        }
        ["claude", maj, min, tier]
            if all_digits(maj) && all_digits(min) && is_claude_tier(tier) =>
        {
            format!("Claude {maj}.{min} {}", title_case(tier))
        }
        ["claude", v, tier] if starts_digit(v) && is_claude_tier(tier) => {
            format!("Claude {v} {}", title_case(tier))
        }
        ["codebuddy", "code"] => "CodeBuddy".into(),
        _ => return None,
    };
    if has_1m {
        out.push_str(" (1M)");
    }
    if let Some((_, lbl, _)) = effort {
        out.push_str(&format!(" ({lbl})"));
    }
    Some(out)
}

pub fn format_model_display_name(model_id: &str, explicit_display_name: Option<&str>) -> String {
    let id = model_id.trim();
    if id.is_empty() {
        return explicit_display_name.unwrap_or("").trim().into();
    }
    let known = format_known_model_slug(id);
    if let Some(d) = clean_opt(explicit_display_name) {
        if same_canonical_model_id(id, d) || known.is_none() {
            return d.into();
        }
    }
    known.unwrap_or_else(|| id.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_canonicalization_matching_formatting_and_resolution() {
        assert_cases! { canonicalize_model_id;
            "Gemini Neon (XHigh)" => "gemini-4-neon-xhigh"; "Gemini 4 Neon (XHigh)" => "gemini-4-neon-xhigh";
            "Gemini Carbon (High)" => "gemini-4-carbon-high"; "Gemini 2.5 Pro" => "gemini-2.5-pro";
            "Gemini 3" => "gemini-3"; "Claude Opus 4.6" => "claude-opus-4-6";
            "Claude Opus 3.5" => "claude-3-5-opus"; "Opus 4.6 (1M context)" => "claude-opus-4-6[1m]";
            "Sonnet 3.5" => "claude-3-5-sonnet"; "Claude 3.7 Sonnet" => "claude-3-7-sonnet";
            "GPT-5.4 (High)" => "gpt-5.4-high"; "GPT-5.3 Codex" => "gpt-5.3-codex";
            "Grok 4" => "grok-4"; "Grok 4 Fast" => "grok-4-fast"; "Unknown Vendor Model" => "Unknown Vendor Model";
        }
        assert_cases! { same_canonical_model_id;
            "gemini-4-neon-xhigh", "Gemini Neon (XHigh)" => true;
            "gemini-4-krypton-xhigh", "Gemini Krypton (XHigh)" => true;
            "Gemini Krypton (XHigh)", "gemini-4-krypton-xhigh" => true;
            "claude-sonnet-4-5-20250929", "Sonnet 4.5" => true;
            "Sonnet 4.5", "claude-sonnet-4-5-20250929" => true;
            "gemini-4-neon-high", "Gemini Neon (XHigh)" => false; "gemini-3-pro", "gemini-2-pro" => false;
            "claude-sonnet-4-5-20250929", "claude-sonnet-4-5-20251001" => false; "", "gpt-5.4" => false;
        }
        assert_cases! { format_model_display_name;
            "", Some("Fallback") => "Fallback"; "gemini-4-neon-xhigh", None => "Gemini Neon (XHigh)";
            "gemini-4-carbon-high", Some("Gemini Neon (XHigh)") => "Gemini Carbon (High)";
            "google/gemini-2.5-pro", None => "Gemini 2.5 Pro"; "gemini-3", None => "Gemini 3";
            "anthropic/claude-opus-4-6[1m]", None => "Claude Opus 4.6 (1M)";
            "claude-opus-4-6", Some("Opus 4.6") => "Opus 4.6"; "claude-opus-4", None => "Claude Opus 4";
            "claude-3-7-sonnet-20250219", None => "Claude 3.7 Sonnet"; "claude-3.5-sonnet", None => "Claude 3.5 Sonnet";
            "openai/gpt-5.3-codex-high", None => "GPT-5.3 Codex (High)"; "gpt-5.4", None => "GPT-5.4";
            "xai/grok-4-fast", None => "Grok 4 Fast"; "grok-4", None => "Grok 4";
            "codebuddy-code", None => "CodeBuddy"; "o4-mini", None => "o4-mini";
        }
        let s = |x: &str| Some(x.to_string());
        assert_cases! { resolve_model_id_and_display;
            Some("Gemini Neon (XHigh)"), None => (s("gemini-4-neon-xhigh"), s("Gemini Neon (XHigh)"));
            None, Some("Opus 4.6") => (s("claude-opus-4-6"), s("Opus 4.6"));
            None, None => (None, None);
        }
        assert_cases! { split_model_display_and_effort;
            "Gemini Neon (XHigh)" => ("Gemini Neon".into(), s("XHIGH"));
            "gemini-4-neon-xhigh" => ("gemini-4-neon".into(), s("XHIGH"));
            "Orchestrator (Neon)" => ("Orchestrator (Neon)".into(), None);
        }
    }
}
