use std::collections::HashMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

const RAW_I18N_JSON: &str = include_str!("../../../assets/i18n.json");

meta_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
    pub enum Language [ALL] (code, display_name) {
        #[default] #[serde(rename = "zh-Hans")] ZhHans => ("zh-Hans", "简体中文"),
        #[serde(rename = "en")] En => ("en", "English"),
    }
}

pub struct I18n {
    tables: HashMap<String, HashMap<String, String>>,
}

impl I18n {
    pub fn global() -> &'static Self {
        static INSTANCE: OnceLock<I18n> = OnceLock::new();
        INSTANCE.get_or_init(|| Self {
            tables: serde_json::from_str(RAW_I18N_JSON).unwrap_or_default(),
        })
    }

    pub fn get<'a>(&'a self, lang: Language, key: &'a str) -> &'a str {
        let g = |c| self.tables.get(c).and_then(|t| t.get(key));
        g(lang.code())
            .or_else(|| g("en"))
            .map(String::as_str)
            .unwrap_or(key)
    }

    pub fn format_template(tpl: impl AsRef<str>, args: &[&str]) -> String {
        format_str(tpl.as_ref(), args)
    }

    pub fn format(&self, lang: Language, key: &str, args: &[&str]) -> String {
        format_str(self.get(lang, key), args)
    }
}

fn format_str(tpl: &str, args: &[&str]) -> String {
    let extra: usize = args.iter().map(|a| a.len()).sum();
    let mut out = String::with_capacity(tpl.len() + extra);
    let mut seq_idx = 0usize;
    let mut rest = tpl;
    while let Some(pos) = rest.find(['{', '}']) {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        if rest.starts_with("{{") {
            out.push('{');
            rest = &rest[2..];
        } else if rest.starts_with("}}") {
            out.push('}');
            rest = &rest[2..];
        } else if rest.starts_with("{}") {
            if let Some(arg) = args.get(seq_idx) {
                out.push_str(arg);
                seq_idx += 1;
            } else {
                out.push_str("{}");
            }
            rest = &rest[2..];
        } else if rest.starts_with('{') {
            if let Some(end) = rest[1..].find('}') {
                let inner = &rest[1..1 + end];
                if !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit()) {
                    if let Some(arg) = inner.parse::<usize>().ok().and_then(|i| args.get(i)) {
                        out.push_str(arg);
                    } else {
                        out.push_str(&rest[..2 + end]);
                    }
                    rest = &rest[2 + end..];
                    continue;
                }
            }
            out.push('{');
            rest = &rest[1..];
        } else {
            out.push('}');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[derive(Debug, PartialEq, Eq)]
    enum TemplateSig {
        Plain,
        Sequential(usize),
        Positional(usize),
    }

    fn validate_template_contract(key: &str, lang: &str, tpl: &str) -> TemplateSig {
        let mut seq = 0usize;
        let mut pos_set = BTreeSet::new();
        let mut rest = tpl;
        while let Some(p) = rest.find(['{', '}']) {
            rest = &rest[p..];
            if rest.starts_with("{{") || rest.starts_with("}}") {
                rest = &rest[2..];
            } else if rest.starts_with("{}") {
                seq += 1;
                rest = &rest[2..];
            } else if rest.starts_with('{') {
                let end = rest[1..]
                    .find('}')
                    .unwrap_or_else(|| panic!("unclosed '{{' in [{lang}] {key}: {tpl:?}"));
                let inner = &rest[1..1 + end];
                assert!(
                    !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit()),
                    "invalid placeholder '{{{inner}}}' in [{lang}] {key}: {tpl:?}"
                );
                pos_set.insert(inner.parse::<usize>().unwrap());
                rest = &rest[2 + end..];
            } else {
                panic!("unescaped '}}' in [{lang}] {key}: {tpl:?}");
            }
        }
        assert!(
            !(seq > 0 && !pos_set.is_empty()),
            "mixed sequential and positional placeholders in [{lang}] {key}: {tpl:?}"
        );
        if !pos_set.is_empty() {
            let expected: BTreeSet<usize> = (0..pos_set.len()).collect();
            assert_eq!(
                pos_set, expected,
                "positional placeholders must be 0-indexed contiguous 0..n in [{lang}] {key}: {tpl:?}"
            );
            TemplateSig::Positional(pos_set.len())
        } else if seq > 0 {
            TemplateSig::Sequential(seq)
        } else {
            TemplateSig::Plain
        }
    }

    #[test]
    fn i18n_languages_serde_fallbacks_and_template_formatting() {
        use Language::*;
        assert_eq!(
            (
                Language::default(),
                ZhHans.display_name(),
                En.display_name()
            ),
            (ZhHans, "简体中文", "English")
        );
        let g = I18n::global();
        let en_table = &g.tables["en"];
        let zh_table = &g.tables["zh-Hans"];
        let en_keys: BTreeSet<&String> = en_table.keys().collect();
        let zh_keys: BTreeSet<&String> = zh_table.keys().collect();
        assert_eq!(en_keys, zh_keys, "en and zh-Hans i18n key sets must match");
        for k in en_keys {
            let en_sig = validate_template_contract(k, "en", &en_table[k]);
            let zh_sig = validate_template_contract(k, "zh-Hans", &zh_table[k]);
            assert_eq!(
                en_sig, zh_sig,
                "placeholder signature mismatch for key `{k}`"
            );
        }
        assert_eq!(g.get(ZhHans, "missing.key.xyz"), "missing.key.xyz");
        assert_eq!(
            g.format(En, "onboarding.s2.launchCta", &["SnailDock", "Claude"]),
            "Start Claude in SnailDock"
        );
        assert_eq!(
            g.format(ZhHans, "onboarding.s2.launchCta", &["SnailDock", "Claude"]),
            "在 SnailDock 中启动 Claude"
        );
        let c = I18n {
            tables: HashMap::from([(
                "en".into(),
                HashMap::from([
                    ("pos".into(), "{1} -> {0} (100%)".into()),
                    ("seq".into(), "{}:{}/{}".into()),
                    ("esc".into(), "JSON {{{}}}: {{ok={}}}".into()),
                ]),
            )]),
        };
        assert_eq!(c.get(ZhHans, "pos"), "{1} -> {0} (100%)");
        assert_eq!(c.format(ZhHans, "pos", &["B", "A"]), "A -> B (100%)");
        assert_eq!(c.format(En, "seq", &["ok", "3", "5"]), "ok:3/5");
        assert_eq!(
            c.format(En, "esc", &["id", "true"]),
            "JSON {id}: {ok=true}"
        );
        // Single-pass guarantee: placeholders or escaped braces inside arguments must never be re-parsed.
        let hostile = "{1} {} {{raw}}";
        assert_eq!(
            I18n::format_template("{0} -> {1}", &[hostile, "SAFE"]),
            format!("{hostile} -> SAFE")
        );
        assert_eq!(
            I18n::format_template("{} -> {}", &[hostile, "SAFE"]),
            format!("{hostile} -> SAFE")
        );
        // Graceful preservation when fewer arguments are supplied.
        assert_eq!(I18n::format_template("{0}:{1}", &["only"]), "only:{1}");
        assert_eq!(I18n::format_template("{}:{}", &["only"]), "only:{}");
        assert_cases! { |raw| serde_json::from_str::<Language>(raw).unwrap();
            "\"zh-Hans\"" => ZhHans; "\"en\"" => En;
        }
        assert!(serde_json::from_str::<Language>("\"unknown\"").is_err());
        assert_eq!(serde_json::to_string(&ZhHans).unwrap(), "\"zh-Hans\"");
        assert_eq!(serde_json::to_string(&En).unwrap(), "\"en\"");
    }
}
