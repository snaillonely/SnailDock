#!/usr/bin/env python3
"""Synchronize assets/pricing.json from LiteLLM + models.dev + local overrides.

Merge precedence (later layers win):
  0. Existing assets/pricing.json (preserves historical/deprecated models so old
     usage-index.db records never regress to Unpriced; disable with --prune-removed)
  1. LiteLLM model_prices_and_context_window.json (broadest provider & cache-write coverage)
  2. models.dev /api.json (fast-moving first-party coding models; preserves LiteLLM's
     non-zero cache_read/cache_write when input/output match and models.dev omits cache fields)
  3. assets/pricing.overrides.json (manual vendor corrections & internal/custom models)

Format of assets/pricing.json:
  Sorted JSON object mapping model key -> [input, output, cache_read, cache_write]
  in USD per 1M tokens (one compact line per model for clean Git diffs).
"""

from __future__ import annotations

import argparse
import json
import math
import sys
import urllib.request
from pathlib import Path
from typing import Any

LITELLM_URL = (
    "https://raw.githubusercontent.com/BerriAI/litellm/main/"
    "model_prices_and_context_window.json"
)
MODELS_DEV_URL = "https://models.dev/api.json"

MIN_EXPECTED_KEYS = 1500
MAX_REASONABLE_PRICE_PER_M = 10_000.0
REQUIRED_SMOKE_KEYS = (
    "claude-opus-4-6",
    "claude-sonnet-4-6",
    "gpt-5.4",
    "gpt-6.3-astra",
    "gemini-4-neon",
)

# Curated LiteLLM prefix allowlist (keeps high-signal providers/gateways and skips noisy resellers).
LITELLM_ALLOWED_PREFIXES: frozenset[str] = frozenset(
    {
        "aihubmix",
        "anthropic",
        "azure",
        "azure_ai",
        "baseten",
        "bedrock",
        "cerebras",
        "cloudflare",
        "dashscope",
        "databricks",
        "deepinfra",
        "deepseek",
        "fireworks_ai",
        "gemini",
        "github_copilot",
        "gmi",
        "google",
        "groq",
        "minimax",
        "mistral",
        "moonshot",
        "nebius",
        "novita",
        "ollama",
        "openai",
        "opencode",
        "openrouter",
        "perplexity",
        "qwen",
        "qwen_ai_platform",
        "qwencloud",
        "replicate",
        "sambanova",
        "snowflake",
        "tencent",
        "together_ai",
        "vercel_ai_gateway",
        "vertex_ai",
        "volcengine",
        "wandb",
        "watsonx",
        "xai",
        "zai",
        "zhipu",
    }
)

# models.dev provider_id -> (canonical_prefix, also_emit_bare_key), ordered by precedence
# so official first-party providers claim bare names before any partner/reseller entry.
MODELS_DEV_PROVIDERS: tuple[tuple[str, str, bool], ...] = (
    ("anthropic", "anthropic", True),
    ("openai", "openai", True),
    ("google", "gemini", True),
    ("xai", "xai", True),
    ("deepseek", "deepseek", True),
    ("moonshotai", "moonshot", True),
    ("zhipuai", "zhipu", True),
    ("zai", "zai", True),
    ("alibaba", "qwen", True),
    ("minimax", "minimax", True),
    ("volcengine", "volcengine", True),
    ("google-vertex", "vertex_ai", False),
    ("amazon-bedrock", "bedrock", False),
    ("azure", "azure", False),
    ("openrouter", "openrouter", False),
    ("aihubmix", "aihubmix", False),
    ("togetherai", "together_ai", False),
    ("fireworks-ai", "fireworks_ai", False),
)

PriceQuad = list[int | float]


def clean_num(val: Any) -> int | float:
    if not isinstance(val, (int, float)) or isinstance(val, bool):
        return 0
    f = float(val)
    if not math.isfinite(f) or f <= 0.0:
        return 0
    r = round(f, 6)
    if r == 0.0:
        return 0
    if r.is_integer():
        return int(r)
    return r


def validate_quad(key: str, quad: Any) -> PriceQuad:
    if not isinstance(quad, list) or len(quad) != 4:
        raise ValueError(f"Invalid price tuple for '{key}': expected 4 numbers, got {quad!r}")
    out: PriceQuad = []
    for idx, v in enumerate(quad):
        if not isinstance(v, (int, float)) or isinstance(v, bool):
            raise ValueError(f"Non-numeric price at index {idx} for '{key}': {v!r}")
        f = float(v)
        if not math.isfinite(f) or f < 0.0 or f > MAX_REASONABLE_PRICE_PER_M:
            raise ValueError(
                f"Out-of-range price at index {idx} for '{key}': {f} "
                f"(expected 0..={MAX_REASONABLE_PRICE_PER_M})"
            )
        out.append(clean_num(f))
    return out


def fetch_json(url: str, local_file: Path | None, timeout: int = 30) -> Any:
    if local_file is not None:
        return json.loads(local_file.read_text(encoding="utf-8"))
    req = urllib.request.Request(
        url,
        headers={
            "User-Agent": "SnailDock-PricingSync/1.0 (+https://github.com/snaillonely/SnailDock)",
            "Accept": "application/json",
        },
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8"))


def parse_litellm(data: dict[str, Any]) -> dict[str, PriceQuad]:
    out: dict[str, PriceQuad] = {}
    if not isinstance(data, dict):
        raise ValueError("LiteLLM payload must be a JSON object")

    for raw_key, entry in data.items():
        if raw_key == "sample_spec" or not isinstance(entry, dict):
            continue
        key = raw_key.strip().lower()
        if not key:
            continue
        if "/" in key:
            prefix = key.split("/", 1)[0]
            if prefix not in LITELLM_ALLOWED_PREFIXES:
                continue

        mode = entry.get("mode")
        if mode not in (None, "chat", "responses", "completion"):
            continue

        inp_raw = entry.get("input_cost_per_token")
        out_raw = entry.get("output_cost_per_token")
        if not isinstance(inp_raw, (int, float)) or not isinstance(out_raw, (int, float)):
            continue
        if inp_raw < 0 or out_raw < 0 or (inp_raw == 0 and out_raw == 0):
            continue

        cr_raw = entry.get("cache_read_input_token_cost", 0) or 0
        cw_raw = entry.get("cache_creation_input_token_cost", 0) or 0
        try:
            quad = validate_quad(
                key,
                [
                    float(inp_raw) * 1_000_000.0,
                    float(out_raw) * 1_000_000.0,
                    float(cr_raw) * 1_000_000.0,
                    float(cw_raw) * 1_000_000.0,
                ],
            )
        except ValueError:
            continue
        out[key] = quad
    return out


def is_models_dev_text_model(model: dict[str, Any]) -> bool:
    mtype = model.get("type")
    if mtype is not None and mtype not in ("text", "chat"):
        return False
    modalities = model.get("modalities")
    if isinstance(modalities, dict):
        outputs = modalities.get("output")
        if isinstance(outputs, list) and outputs and "text" not in outputs:
            return False
    return True


def parse_models_dev(data: dict[str, Any]) -> dict[str, PriceQuad]:
    out: dict[str, PriceQuad] = {}
    if not isinstance(data, dict):
        raise ValueError("models.dev payload must be a JSON object")

    for pid, canon_prefix, emit_bare in MODELS_DEV_PROVIDERS:
        pval = data.get(pid)
        if not isinstance(pval, dict):
            continue
        models = pval.get("models")
        if not isinstance(models, dict):
            continue

        for raw_mid, mval in models.items():
            if not isinstance(mval, dict) or not is_models_dev_text_model(mval):
                continue
            cost = mval.get("cost")
            if not isinstance(cost, dict):
                continue
            inp = cost.get("input")
            outp = cost.get("output")
            if not isinstance(inp, (int, float)) or not isinstance(outp, (int, float)):
                continue
            if inp < 0 or outp < 0 or (inp == 0 and outp == 0):
                continue

            mid = raw_mid.strip().lower()
            if not mid:
                continue
            cr = cost.get("cache_read", 0) or 0
            cw = cost.get("cache_write", 0) or 0
            try:
                quad = validate_quad(mid, [inp, outp, cr, cw])
            except ValueError:
                continue

            # Avoid doubling prefix when mid already includes provider prefix (e.g. openrouter).
            prefixed_key = mid if mid.startswith(f"{canon_prefix}/") else f"{canon_prefix}/{mid}"
            out[prefixed_key] = quad
            if emit_bare and "/" not in mid:
                out.setdefault(mid, quad)
    return out


def merge_preserving_cache(base: PriceQuad | None, incoming: PriceQuad) -> PriceQuad:
    """When input/output match, keep known non-zero cache_read/cache_write if incoming omits them."""
    if base is None:
        return list(incoming)
    merged = list(incoming)
    if base[0] == incoming[0] and base[1] == incoming[1]:
        if merged[2] == 0 and base[2] > 0:
            merged[2] = base[2]
        if merged[3] == 0 and base[3] > 0:
            merged[3] = base[3]
    return merged


def format_compact_pricing_json(catalog: dict[str, PriceQuad]) -> str:
    lines = ["{"]
    keys = sorted(catalog.keys())
    last_idx = len(keys) - 1
    for i, k in enumerate(keys):
        comma = "," if i < last_idx else ""
        k_json = json.dumps(k, ensure_ascii=False)
        v_json = json.dumps(catalog[k], separators=(", ", ": "))
        lines.append(f"  {k_json}: {v_json}{comma}")
    lines.append("}")
    return "\n".join(lines) + "\n"


def build_summary_markdown(
    old_map: dict[str, PriceQuad],
    new_map: dict[str, PriceQuad],
    ll_count: int,
    md_count: int,
    ov_count: int,
) -> str:
    added = sorted(k for k in new_map if k not in old_map)
    removed = sorted(k for k in old_map if k not in new_map)
    updated = sorted(k for k in new_map if k in old_map and new_map[k] != old_map[k])

    # Ignore pure float-noise normalization when reporting material price changes.
    material_updated = [
        k
        for k in updated
        if any(abs(float(new_map[k][i]) - float(old_map[k][i])) > 1e-6 for i in range(4))
    ]
    float_cleaned = len(updated) - len(material_updated)

    lines = [
        "### Pricing Sync Summary",
        "",
        f"- **Total keys**: `{len(old_map)}` -> `{len(new_map)}`",
        f"- **Sources**: LiteLLM (`{ll_count}` chat models), models.dev (`{md_count}` curated models), overrides (`{ov_count}` keys)",
        f"- **Added**: `{len(added)}` | **Price updated**: `{len(material_updated)}` | **Float-cleaned**: `{float_cleaned}` | **Removed**: `{len(removed)}`",
    ]
    if material_updated:
        lines.extend(["", "#### Sample Price Updates (up to 25)", "", "| Model | Old `[in, out, cr, cw]` | New `[in, out, cr, cw]` |", "|---|---|---|"])
        for k in material_updated[:25]:
            lines.append(f"| `{k}` | `{old_map[k]}` | `{new_map[k]}` |")
    if added:
        bare_added = [k for k in added if "/" not in k]
        show_added = (bare_added + [k for k in added if "/" in k])[:25]
        lines.extend(["", "#### Sample Added Models (up to 25)", "", "| Model | Price `[in, out, cr, cw]` ($/1M) |", "|---|---|"])
        for k in show_added:
            lines.append(f"| `{k}` | `{new_map[k]}` |")
    return "\n".join(lines) + "\n"


def main() -> int:
    repo_root = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(description="Sync assets/pricing.json from LiteLLM + models.dev + overrides.")
    parser.add_argument("--pricing", type=Path, default=repo_root / "assets/pricing.json")
    parser.add_argument("--overrides", type=Path, default=repo_root / "assets/pricing.overrides.json")
    parser.add_argument("--litellm-file", type=Path, default=None, help="Read LiteLLM JSON from local file instead of HTTP")
    parser.add_argument("--models-dev-file", type=Path, default=None, help="Read models.dev JSON from local file instead of HTTP")
    parser.add_argument("--skip-litellm", action="store_true", help="Skip fetching LiteLLM upstream")
    parser.add_argument("--skip-models-dev", action="store_true", help="Skip fetching models.dev upstream")
    parser.add_argument("--prune-removed", action="store_true", help="Drop historical keys no longer in upstream or overrides")
    parser.add_argument("--dry-run", action="store_true", help="Compute and print summary without writing pricing.json")
    parser.add_argument("--check", action="store_true", help="Exit 1 if pricing.json differs from generated output")
    parser.add_argument("--summary-file", type=Path, default=None, help="Write Markdown diff summary to a file")
    args = parser.parse_args()

    existing_raw: dict[str, PriceQuad] = {}
    existing_uncleaned: dict[str, list[Any]] = {}
    if args.pricing.exists():
        loaded = json.loads(args.pricing.read_text(encoding="utf-8"))
        for k, v in loaded.items():
            lk = k.strip().lower()
            existing_uncleaned[lk] = list(v) if isinstance(v, list) else v
            existing_raw[lk] = validate_quad(lk, v)

    overrides_data: dict[str, Any] = {}
    if args.overrides.exists():
        overrides_data = json.loads(args.overrides.read_text(encoding="utf-8"))
    override_entries: dict[str, PriceQuad] = {
        k.strip().lower(): validate_quad(k, v)
        for k, v in overrides_data.get("overrides", {}).items()
    }
    remove_keys: set[str] = {rk.strip().lower() for rk in overrides_data.get("remove", [])}

    merged: dict[str, PriceQuad] = {}

    def put(key: str, quad: PriceQuad, preserve_cache: bool = False) -> None:
        lk = key.strip().lower()
        prev_val = merged.get(lk)
        merged[lk] = merge_preserving_cache(prev_val, quad) if preserve_cache else list(quad)

    # Layer 0: Preserve existing historical catalog unless --prune-removed is requested.
    if not args.prune_removed:
        for k, v in existing_raw.items():
            put(k, v, preserve_cache=False)

    # Layer 1: LiteLLM upstream.
    ll_entries: dict[str, PriceQuad] = {}
    if not args.skip_litellm:
        ll_json = fetch_json(LITELLM_URL, args.litellm_file)
        ll_entries = parse_litellm(ll_json)
        for k, v in ll_entries.items():
            put(k, v, preserve_cache=True)

    # Layer 2: models.dev upstream.
    md_entries: dict[str, PriceQuad] = {}
    if not args.skip_models_dev:
        md_json = fetch_json(MODELS_DEV_URL, args.models_dev_file)
        md_entries = parse_models_dev(md_json)
        for k, v in md_entries.items():
            put(k, v, preserve_cache=True)

    # Layer 3: Local overrides (always highest precedence).
    for k, v in override_entries.items():
        put(k, v, preserve_cache=False)
    for rk in remove_keys:
        merged.pop(rk, None)

    # Sanity guards so truncated/corrupt upstream data can never damage assets/pricing.json.
    if len(merged) < MIN_EXPECTED_KEYS:
        raise RuntimeError(
            f"Sanity check failed: generated catalog has only {len(merged)} keys "
            f"(minimum required: {MIN_EXPECTED_KEYS})"
        )
    for req_k in REQUIRED_SMOKE_KEYS:
        if req_k.lower() not in merged:
            raise RuntimeError(f"Sanity check failed: required model '{req_k}' missing from catalog")

    rendered = format_compact_pricing_json(merged)
    summary = build_summary_markdown(existing_uncleaned, merged, len(ll_entries), len(md_entries), len(override_entries))
    print(summary)

    if args.summary_file is not None:
        args.summary_file.parent.mkdir(parents=True, exist_ok=True)
        args.summary_file.write_text(summary, encoding="utf-8")

    current_text = args.pricing.read_text(encoding="utf-8") if args.pricing.exists() else ""
    changed = current_text != rendered

    if args.check:
        if changed:
            print("assets/pricing.json is out of date. Run: python3 scripts/sync_pricing.py", file=sys.stderr)
            return 1
        print("assets/pricing.json is up to date.")
        return 0

    if args.dry_run:
        print(f"Dry run complete (changed={changed}).")
        return 0

    if changed:
        args.pricing.write_text(rendered, encoding="utf-8")
        print(f"Updated {args.pricing} ({len(merged)} keys).")
    else:
        print(f"No changes needed for {args.pricing} ({len(merged)} keys).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
