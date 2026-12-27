use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

const RAW_PRICING_JSON: &str = include_str!("../../../assets/pricing.json");

def_struct! {
    plain #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct ModelPrice { f64: input_per_m, output_per_m, cache_read_per_m, cache_write_per_m; }
    plain #[derive(Debug, Clone, PartialEq)]
    pub struct PricingMatch { ModelPrice: price; String: matched_key; PricingMatchKind: kind; }
}

meta_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum PricingMatchKind (label_zh, label_en) {
        Exact => ("精确匹配", "Exact"),
        NormalizedExact => ("规格归一化匹配", "Normalized"),
        BareAlias => ("裸名别名匹配", "Bare Alias"),
        NormalizedBareAlias => ("归一化别名匹配", "Normalized Alias"),
    }
}

pub struct PricingCatalog {
    exact: HashMap<String, (String, ModelPrice)>,
    bare: HashMap<String, (String, ModelPrice)>,
}

fn provider_prefix_rank(key: &str) -> u8 {
    match key.split_once('/').map(|(p, _)| p) {
        None => 0,
        Some(
            "anthropic" | "openai" | "google" | "gemini" | "xai" | "moonshot" | "deepseek"
            | "zhipu" | "qwen" | "minimax" | "volcengine",
        ) => 1,
        Some("vertex_ai" | "bedrock" | "azure") => 2,
        Some("openrouter" | "aihubmix" | "together_ai" | "fireworks_ai") => 3,
        _ => 4,
    }
}

fn normalize_model_key(raw: &str) -> String {
    let mut s = crate::model::canonicalize_model_id(raw)
        .trim()
        .to_ascii_lowercase();
    if let Some((h, _)) = s.split_once('[') {
        s = h.trim().into();
    }
    if let Some((h, _)) = s.split_once(':').filter(|(h, _)| !h.contains('/')) {
        s = h.trim().into();
    }
    loop {
        let (h, eff) = crate::model::extract_slug_effort(&s);
        let next = eff
            .map(|_| h)
            .or_else(|| s.strip_suffix("-thinking").filter(|x| !x.is_empty()));
        match next {
            Some(t) if t != s => s = t.into(),
            _ => break s,
        }
    }
}

impl PricingCatalog {
    pub fn from_json_str(raw_json: &str) -> Self {
        let raw: BTreeMap<String, [f64; 4]> = serde_json::from_str(raw_json).unwrap_or_default();
        let (mut exact, mut bare_best) = (
            HashMap::with_capacity(raw.len()),
            HashMap::<String, (u8, String, ModelPrice)>::with_capacity(raw.len()),
        );
        for (orig, [input_per_m, output_per_m, cache_read_per_m, cache_write_per_m]) in raw {
            let p = ModelPrice {
                input_per_m,
                output_per_m,
                cache_read_per_m,
                cache_write_per_m,
            };
            let low = orig.to_ascii_lowercase();
            let (rank, tail) = (
                provider_prefix_rank(&low),
                low.rsplit_once('/')
                    .map_or_else(|| low.clone(), |(_, t)| t.into()),
            );
            exact.insert(low.clone(), (orig.clone(), p));
            if bare_best
                .get(&tail)
                .is_none_or(|(pr, pk, _)| rank < *pr || (rank == *pr && low < *pk))
            {
                bare_best.insert(tail, (rank, orig, p));
            }
        }
        Self {
            exact,
            bare: bare_best
                .into_iter()
                .map(|(k, (_, o, p))| (k, (o, p)))
                .collect(),
        }
    }

    pub fn global() -> &'static Self {
        static CATALOG: OnceLock<PricingCatalog> = OnceLock::new();
        CATALOG.get_or_init(|| Self::from_json_str(RAW_PRICING_JSON))
    }

    #[cfg(test)]
    pub(crate) fn model_count(&self) -> usize {
        self.exact.len()
    }

    pub fn lookup_with_match(&self, model: &str) -> Option<PricingMatch> {
        let m = model.trim().to_ascii_lowercase();
        if m.is_empty() {
            return None;
        }
        let hit = |map: &HashMap<String, (String, ModelPrice)>, k: &str, kind| {
            map.get(k).map(|(mk, p)| PricingMatch {
                price: *p,
                matched_key: mk.clone(),
                kind,
            })
        };
        let (norm, bare) = (
            normalize_model_key(&m),
            m.rsplit_once('/').map_or(m.as_str(), |(_, t)| t),
        );
        use PricingMatchKind::*;
        hit(&self.exact, &m, Exact)
            .or_else(|| {
                (norm != m)
                    .then(|| hit(&self.exact, &norm, NormalizedExact))
                    .flatten()
            })
            .or_else(|| hit(&self.bare, bare, BareAlias))
            .or_else(|| hit(&self.bare, &normalize_model_key(bare), NormalizedBareAlias))
    }

    pub fn estimate_microusd(
        &self,
        model: &str,
        inp: u64,
        out: u64,
        cr: u64,
        cw: u64,
    ) -> (u64, bool) {
        let Some(m) = self.lookup_with_match(model) else {
            return (0, false);
        };
        let p = m.price;
        let v = inp as f64 * p.input_per_m
            + out as f64 * p.output_per_m
            + cr as f64 * p.cache_read_per_m
            + cw as f64 * p.cache_write_per_m;
        (v.round() as u64, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pricing_catalog_precedence_normalization_and_cost_estimation() {
        use PricingMatchKind::*;
        assert!([Exact, NormalizedExact, BareAlias, NormalizedBareAlias]
            .into_iter()
            .all(|k| !k.label_zh().is_empty() && !k.label_en().is_empty()));
        let cat = PricingCatalog::from_json_str(
            r#"{"openrouter/gpt-test":[9,9,0,0],"azure/gpt-test":[5,5,0,0],"openai/gpt-test":[2,8,0.2,0],"custom_vendor/only-bare":[1,2,0,0]}"#,
        );
        assert!(cat.model_count() == 4 && cat.lookup_with_match("   ").is_none());
        let hit = |c: &PricingCatalog, q| {
            let h = c.lookup_with_match(q).expect(q);
            (h.matched_key, h.kind)
        };
        let g = PricingCatalog::global();
        assert_cases! { hit;
            &cat, "gpt-test" => ("openai/gpt-test".into(), BareAlias);
            &cat, "other/only-bare:free-high" => ("custom_vendor/only-bare".into(), NormalizedBareAlias);
            g, "claude-opus-4-6[1m]" => ("claude-opus-4-6".into(), NormalizedExact);
            g, "claude-opus-4-6:latest" => ("claude-opus-4-6".into(), NormalizedExact);
            g, "Gemini Neon (XHigh)" => ("gemini-4-neon".into(), NormalizedExact);
            g, "gpt-6.3-astra" => ("gpt-6.3-astra".into(), Exact);
        }
        assert_eq!(
            g.estimate_microusd("claude-opus-4-6", 1_000_000, 1_000_000, 0, 0),
            (30_000_000, true)
        );
        assert_eq!(
            g.estimate_microusd("claude-unknown-future-99", 100_000, 10_000, 0, 0),
            (0, false)
        );
    }
}
