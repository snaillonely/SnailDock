#!/usr/bin/env python3
"""
Deterministic, zero-dependency repository secret & privacy scanner for SnailDock (Doc 10 S09/S10).

Scans both the current working tree and all reachable Git history objects/commits (`--all` or a
specified rev range) with mandatory output redaction, non-shallow repository verification,
credential-free CI enforcement, and external-only report output.
"""

from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import math
import os
import pathlib
import re
import subprocess
import sys
from typing import Any

SCANNER_VERSION = "snaildock-secret-scanner/1.0.0"

FORBIDDEN_CI_SIGNING_ENVS = (
    "SNAILDOCK_ED25519_PRIVATE_KEY_B64",
    "APPLE_CERTIFICATE_P12_BASE64",
    "APPLE_CERTIFICATE_PASSWORD",
    "APPLE_NOTARY_KEY_BASE64",
    "APPLE_NOTARY_KEY_PATH",
    "APPLE_SIGNING_KEYCHAIN_PATH",
)

ALLOWED_SYNTHETIC_USERS = {
    "",
    "...",
    "shared",
    "a",
    "alice",
    "bob",
    "demo",
    "dev",
    "example",
    "runner",
    "test",
    "u",
    "user",
    "username",
    "x",
}

SYNTHETIC_DOC_OR_TEST_MARKERS = (
    "SYNTH_",
    "TOPSECRET111",
    "SECRET_WAIT_TOK",
    "SUPER_SECRET_AWS_TOKEN",
    "BEARER_SECRET_999",
    "<REDACTED",
    "${{",
    "0123456789abcdef",
)


def shannon_entropy(s: str) -> float:
    if not s:
        return 0.0
    counts: dict[str, int] = {}
    for ch in s:
        counts[ch] = counts.get(ch, 0) + 1
    n = len(s)
    return -sum((c / n) * math.log2(c / n) for c in counts.values())


RULES: list[tuple[str, re.Pattern[str]]] = [
    (
        "PEM_PRIVATE_KEY",
        re.compile(r"-----BEGIN (?:RSA |EC |DSA |OPENSSH |ENCRYPTED )?PRIVATE KEY-----"),
    ),
    (
        "PGP_PRIVATE_KEY",
        re.compile(r"-----BEGIN PGP PRIVATE KEY BLOCK-----"),
    ),
    (
        "GITHUB_PAT_CLASSIC",
        re.compile(r"\bghp_[A-Za-z0-9]{36,}\b"),
    ),
    (
        "GITHUB_PAT_FINE_GRAINED",
        re.compile(r"\bgithub_pat_[A-Za-z0-9_]{50,}\b"),
    ),
    (
        "GITHUB_APP_OR_OAUTH_TOKEN",
        re.compile(r"\b(?:gho|ghu|ghs|ghr)_[A-Za-z0-9]{36,}\b"),
    ),
    (
        "AWS_ACCESS_KEY_ID",
        re.compile(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"),
    ),
    (
        "GOOGLE_API_KEY",
        re.compile(r"\bAIza[0-9A-Za-z\-_]{35}\b"),
    ),
    (
        "GOOGLE_OAUTH_ACCESS_TOKEN",
        re.compile(r"\bya29\.[0-9A-Za-z\-_]{24,}\b"),
    ),
    (
        "OPENAI_API_KEY",
        re.compile(r"\bsk-(?:proj-|svcacct-|live-)?[A-Za-z0-9_\-]{32,}\b"),
    ),
    (
        "ANTHROPIC_API_KEY",
        re.compile(r"\bsk-ant-(?:api\d{2}-)?[A-Za-z0-9_\-]{32,}\b"),
    ),
    (
        "XAI_API_KEY",
        re.compile(r"\bxai-[A-Za-z0-9_\-]{32,}\b"),
    ),
    (
        "SLACK_TOKEN",
        re.compile(r"\bxox[baprs]-[0-9A-Za-z\-]{20,}\b"),
    ),
    (
        "STRIPE_LIVE_SECRET",
        re.compile(r"\b(?:sk|rk)_live_[0-9A-Za-z]{24,}\b"),
    ),
    (
        "APPLE_P8_AUTHKEY_REF",
        re.compile(r"\bAuthKey_[A-Z0-9]{10}\.p8\b"),
    ),
    (
        "JWT_BEARER_TOKEN",
        re.compile(r"\beyJ[A-Za-z0-9_-]{16,}\.eyJ[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{20,}\b"),
    ),
    (
        "URL_EMBEDDED_CREDENTIALS",
        re.compile(r"https?://([^/\s\"'@:]{2,}:[^/\s\"'@]{4,})@([A-Za-z0-9.-]+)"),
    ),
    (
        "PRESIGNED_S3_SIGNATURE",
        re.compile(r"https?://[^\s\"'?]+\?[^\s\"']*X-Amz-Signature=([0-9a-fA-F]{24,})"),
    ),
    (
        "SNAILDOCK_SIGNING_SECRET_ASSIGNMENT",
        re.compile(
            r"(?:SNAILDOCK_ED25519_PRIVATE_KEY_B64|APPLE_CERTIFICATE_P12_BASE64|APPLE_NOTARY_KEY_BASE64|APPLE_CERTIFICATE_PASSWORD)"
            r"\s*[:=]\s*[\"']?([A-Za-z0-9+/=]{24,})"
        ),
    ),
    (
        "HIGH_ENTROPY_SECRET_ASSIGNMENT",
        re.compile(
            r"(?i)\b(?:api[_-]?key|client[_-]?secret|access[_-]?token|private[_-]?key|auth[_-]?token|password|passphrase)"
            r"\s*[:=]\s*[\"']([A-Za-z0-9+/=_\-]{32,})[\"']"
        ),
    ),
]

USER_DIR_RE = re.compile(r"/(?:Users|home)/([A-Za-z0-9._-]+)")
USER_SLUG_RE = re.compile(r"-(?:Users|home)-([A-Za-z0-9._]+)-")


RFC2606_EXAMPLE_DOMAINS = (
    "example.com",
    "example.org",
    "example.net",
)


def classify_verified_false_positive(
    rule_id: str,
    rel_path: str,
    line: str,
    next_line: str,
    match_obj: re.Match[str],
) -> str | None:
    if rel_path in ("scripts/scan_repo_secrets.py", ".gitleaks.toml"):
        return "scanner_self_rule_definition"
    for marker in SYNTHETIC_DOC_OR_TEST_MARKERS:
        if marker in line or marker in match_obj.group(0):
            return "synthetic_security_test_marker"
    if rule_id == "APPLE_P8_AUTHKEY_REF" and "AuthKey_SYNTH" in match_obj.group(0):
        return "synthetic_gitignore_sample"
    if (
        rule_id == "PEM_PRIVATE_KEY"
        and rel_path == "crates/snaildock-update/tests/s06_log_redaction_e2e.rs"
        and "SYNTH_PEM_BODY" in next_line
    ):
        return "synthetic_multiline_pem_redaction_fixture"
    if rule_id == "URL_EMBEDDED_CREDENTIALS":
        host = match_obj.group(2).lower()
        if (
            host in RFC2606_EXAMPLE_DOMAINS
            or host.endswith(".example")
            or host.endswith(".invalid")
            or host.endswith(".example.com")
            or host.endswith(".example.org")
            or host.endswith(".example.net")
            or host in ("localhost", "127.0.0.1")
            or "${" in match_obj.group(1)
        ):
            return "rfc2606_reserved_example_domain_security_test"
    return None


def make_redacted_finding(
    rule_id: str,
    scope: str,
    location: str,
    secret_material: str,
    severity: str = "high",
) -> dict[str, Any]:
    digest_prefix = hashlib.sha256(secret_material.encode("utf-8", "ignore")).hexdigest()[:8]
    return {
        "rule_id": rule_id,
        "severity": severity,
        "scope": scope,
        "location": location,
        "match_len": len(secret_material),
        "match_sha256_prefix8": digest_prefix,
        "redacted_preview": f"<{rule_id}:REDACTED:len={len(secret_material)}:sha256={digest_prefix}>",
    }


def scan_text_blob(
    text: str,
    rel_path: str,
    scope: str,
    loc_prefix: str,
    secret_findings: list[dict[str, Any]],
    privacy_findings: list[dict[str, Any]],
    false_positives: list[dict[str, Any]],
) -> None:
    is_vendor = rel_path.startswith("vendor/")
    lines = text.splitlines()
    for idx, line in enumerate(lines):
        line_no = idx + 1
        next_line = lines[idx + 1] if idx + 1 < len(lines) else ""
        loc = f"{loc_prefix}:{line_no}"
        for rule_id, pattern in RULES:
            for m in pattern.finditer(line):
                raw_match = m.group(1) if m.lastindex and m.lastindex >= 1 else m.group(0)
                fp_reason = classify_verified_false_positive(rule_id, rel_path, line, next_line, m)
                if fp_reason is not None:
                    fp_rec = make_redacted_finding(rule_id, scope, loc, raw_match, "false_positive")
                    fp_rec["false_positive_basis"] = fp_reason
                    false_positives.append(fp_rec)
                    continue
                if rule_id == "HIGH_ENTROPY_SECRET_ASSIGNMENT":
                    if shannon_entropy(raw_match) < 3.85:
                        continue
                if is_vendor and rule_id in ("PEM_PRIVATE_KEY", "HIGH_ENTROPY_SECRET_ASSIGNMENT"):
                    if "test" in rel_path.lower() or "fixture" in rel_path.lower():
                        fp_rec = make_redacted_finding(rule_id, scope, loc, raw_match, "false_positive")
                        fp_rec["false_positive_basis"] = "vendored_upstream_gpui_test_fixture"
                        false_positives.append(fp_rec)
                        continue
                secret_findings.append(make_redacted_finding(rule_id, scope, loc, raw_match, "high"))

        if not is_vendor and rel_path not in ("scripts/scan_repo_secrets.py", ".gitleaks.toml"):
            for rx in (USER_DIR_RE, USER_SLUG_RE):
                for m in rx.finditer(line):
                    seg = m.group(1).strip()
                    if seg.lower() in ALLOWED_SYNTHETIC_USERS:
                        continue
                    if any(mk in line or mk in seg for mk in SYNTHETIC_DOC_OR_TEST_MARKERS):
                        continue
                    privacy_findings.append(
                        make_redacted_finding(
                            "NON_GENERIC_LOCAL_USER_PATH",
                            scope,
                            loc,
                            seg,
                            "medium",
                        )
                    )


def run_git(repo: pathlib.Path, args: list[str], text: bool = True) -> Any:
    return subprocess.check_output(["git", "-C", str(repo)] + args, text=text)


def main() -> int:
    ap = argparse.ArgumentParser(description="SnailDock S09/S10 redacted secret & privacy scanner")
    ap.add_argument("--repo-root", default=None, help="Git repository root to scan")
    ap.add_argument(
        "--scope",
        choices=("working-tree", "git-history", "all"),
        default="all",
        help="Scan scope",
    )
    ap.add_argument(
        "--rev-range",
        default="all",
        help="Git revision argument for history scan ('all' for --all, or a branch/range like 'main')",
    )
    ap.add_argument(
        "--report-out",
        default=None,
        help="Path outside the repository for the redacted JSON report",
    )
    ap.add_argument(
        "--ci",
        action="store_true",
        help="Enforce credential-free CI environment & non-shallow checkout",
    )
    ap.add_argument(
        "--allow-shallow",
        action="store_true",
        help="Allow shallow clone (for isolated unit tests only)",
    )
    ap.add_argument(
        "--fail-on-history-privacy",
        action="store_true",
        help="Also exit non-zero on historical local user path residuals (S04)",
    )
    args = ap.parse_args()

    if args.ci:
        leaked_envs = [k for k in FORBIDDEN_CI_SIGNING_ENVS if os.environ.get(k)]
        if leaked_envs:
            sys.stderr.write(
                f"Error: secret scanner refuses to run with signing credentials in environment "
                f"({', '.join(leaked_envs)}; code=ERR_SCAN_ENV_NOT_CREDENTIAL_FREE).\n"
            )
            return 2

    repo_root = (
        pathlib.Path(args.repo_root).resolve()
        if args.repo_root
        else pathlib.Path(__file__).resolve().parent.parent
    )

    if args.report_out:
        rep_path = pathlib.Path(args.report_out).resolve()
        try:
            rep_path.relative_to(repo_root)
            sys.stderr.write(
                "Error: --report-out MUST be located outside the repository working tree "
                "(Doc 10 S09; code=ERR_REPORT_INSIDE_REPO).\n"
            )
            return 2
        except ValueError:
            pass
    else:
        rep_path = None

    is_shallow = run_git(repo_root, ["rev-parse", "--is-shallow-repository"]).strip() == "true"
    if is_shallow and not args.allow_shallow:
        sys.stderr.write(
            "Error: repository is a shallow clone; full history secret scan requires fetch-depth: 0 "
            "(code=ERR_SHALLOW_REPOSITORY).\n"
        )
        return 2

    head_sha = run_git(repo_root, ["rev-parse", "HEAD"]).strip()
    refs = run_git(repo_root, ["for-each-ref", "--format=%(refname)"]).splitlines()
    branches = [r for r in refs if r.startswith("refs/heads/")]
    tags = [r for r in refs if r.startswith("refs/tags/")]

    wt_secret_findings: list[dict[str, Any]] = []
    wt_privacy_findings: list[dict[str, Any]] = []
    hist_secret_findings: list[dict[str, Any]] = []
    hist_privacy_findings: list[dict[str, Any]] = []
    audited_false_positives: list[dict[str, Any]] = []

    wt_files_scanned = 0
    if args.scope in ("working-tree", "all"):
        raw_files = run_git(
            repo_root,
            ["ls-files", "-z", "--cached", "--others", "--exclude-standard"],
            text=False,
        )
        for item in raw_files.split(b"\x00"):
            if not item:
                continue
            rel = item.decode("utf-8", "replace")
            fp = repo_root / rel
            if not fp.is_file() or fp.is_symlink():
                continue
            data = fp.read_bytes()
            wt_files_scanned += 1
            if b"\x00" in data[:8192]:
                # Extract printable ASCII runs from binary files so embedded PEMs/tokens are still caught!
                ascii_runs = "\n".join(
                    m.decode("ascii", "ignore") for m in re.findall(rb"[ -~]{12,}", data)
                )
                scan_text_blob(
                    ascii_runs,
                    rel,
                    "working-tree-binary",
                    rel,
                    wt_secret_findings,
                    wt_privacy_findings,
                    audited_false_positives,
                )
            else:
                scan_text_blob(
                    data.decode("utf-8", "replace"),
                    rel,
                    "working-tree",
                    rel,
                    wt_secret_findings,
                    wt_privacy_findings,
                    audited_false_positives,
                )

    commits_scanned = 0
    blobs_scanned = 0
    if args.scope in ("git-history", "all"):
        rev_args = ["--all"] if args.rev_range in ("all", "--all") else [args.rev_range]
        commit_log = run_git(
            repo_root,
            ["log"] + rev_args + ["--format=%x1e%H%n%B"],
        )
        for entry in commit_log.split("\x1e"):
            entry = entry.strip()
            if not entry:
                continue
            lines = entry.splitlines()
            c_sha = lines[0].strip()
            msg = "\n".join(lines[1:])
            commits_scanned += 1
            scan_text_blob(
                msg,
                "<commit-message>",
                "git-commit-message",
                f"commit:{c_sha[:12]}",
                hist_secret_findings,
                hist_privacy_findings,
                audited_false_positives,
            )

        obj_lines = run_git(repo_root, ["rev-list", "--objects"] + rev_args).splitlines()
        blob_paths: dict[str, str] = {}
        for ln in obj_lines:
            parts = ln.split(" ", 1)
            if len(parts) == 2 and parts[1]:
                oid, path_hint = parts[0], parts[1]
                if oid not in blob_paths:
                    blob_paths[oid] = path_hint

        if blob_paths:
            proc = subprocess.Popen(
                ["git", "-C", str(repo_root), "cat-file", "--batch"],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
            )
            assert proc.stdin is not None and proc.stdout is not None
            oids = list(blob_paths.keys())
            payload_in = ("\n".join(oids) + "\n").encode("ascii")
            # Stream via communicate to avoid pipe deadlocks on large histories.
            raw_batch, _ = proc.communicate(payload_in)
            pos = 0
            n_len = len(raw_batch)
            while pos < n_len:
                nl = raw_batch.find(b"\n", pos)
                if nl < 0:
                    break
                header = raw_batch[pos:nl].decode("ascii", "replace").split()
                pos = nl + 1
                if len(header) < 3 or header[1] == "missing":
                    continue
                oid, obj_type, size_s = header[0], header[1], int(header[2])
                body = raw_batch[pos : pos + size_s]
                pos += size_s + 1  # trailing LF
                if obj_type != "blob":
                    continue
                blobs_scanned += 1
                rel_hint = blob_paths.get(oid, "<blob>")
                loc_p = f"blob:{oid[:12]}:{rel_hint}"
                if b"\x00" in body[:8192]:
                    ascii_runs = "\n".join(
                        m.decode("ascii", "ignore") for m in re.findall(rb"[ -~]{12,}", body)
                    )
                    scan_text_blob(
                        ascii_runs,
                        rel_hint,
                        "git-history-binary",
                        loc_p,
                        hist_secret_findings,
                        hist_privacy_findings,
                        audited_false_positives,
                    )
                else:
                    scan_text_blob(
                        body.decode("utf-8", "replace"),
                        rel_hint,
                        "git-history",
                        loc_p,
                        hist_secret_findings,
                        hist_privacy_findings,
                        audited_false_positives,
                    )

    rule_ids = [r[0] for r in RULES] + ["NON_GENERIC_LOCAL_USER_PATH"]
    blocking_count = (
        len(wt_secret_findings)
        + len(hist_secret_findings)
        + len(wt_privacy_findings)
        + (len(hist_privacy_findings) if args.fail_on_history_privacy else 0)
    )

    report = {
        "scanner": SCANNER_VERSION,
        "scanned_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "head_commit": head_sha,
        "is_shallow_repository": is_shallow,
        "scope": args.scope,
        "rev_range": args.rev_range,
        "credential_free_env_verified": not any(os.environ.get(k) for k in FORBIDDEN_CI_SIGNING_ENVS),
        "redaction_enabled": True,
        "inventory": {
            "total_refs": len(refs),
            "branch_refs": len(branches),
            "tag_refs": len(tags),
            "working_tree_files_scanned": wt_files_scanned,
            "commits_scanned": commits_scanned,
            "historical_blobs_scanned": blobs_scanned,
            "rules_count": len(rule_ids),
            "rules": rule_ids,
        },
        "summary": {
            "working_tree_secret_hits": len(wt_secret_findings),
            "historical_secret_hits": len(hist_secret_findings),
            "working_tree_privacy_path_hits": len(wt_privacy_findings),
            "historical_privacy_path_residuals_s04": len(hist_privacy_findings),
            "audited_false_positive_hits": len(audited_false_positives),
            "blocking_violations": blocking_count,
        },
        "findings": {
            "working_tree_secrets": wt_secret_findings,
            "historical_secrets": hist_secret_findings,
            "working_tree_privacy_paths": wt_privacy_findings,
            "audited_false_positives": audited_false_positives,
            "historical_privacy_paths_s04_summary": {
                "count": len(hist_privacy_findings),
                "unique_files": sorted(
                    {f["location"].split(":", 2)[2].rsplit(":", 1)[0] for f in hist_privacy_findings if f["location"].startswith("blob:")}
                ),
                "note": "Historical test-file local user directory occurrences prior to S03 commit; tracked under S04 owner history-disclosure decision.",
            },
        },
    }

    if rep_path is not None:
        rep_path.parent.mkdir(parents=True, exist_ok=True)
        with open(rep_path, "w", encoding="utf-8") as f:
            json.dump(report, f, indent=2)
            f.write("\n")
        os.chmod(rep_path, 0o600)

    print(
        json.dumps(
            {
                "scanner": SCANNER_VERSION,
                "head_commit": head_sha[:12],
                "is_shallow": is_shallow,
                "working_tree_files_scanned": wt_files_scanned,
                "commits_scanned": commits_scanned,
                "historical_blobs_scanned": blobs_scanned,
                "rules_count": len(rule_ids),
                "working_tree_secret_hits": len(wt_secret_findings),
                "historical_secret_hits": len(hist_secret_findings),
                "working_tree_privacy_path_hits": len(wt_privacy_findings),
                "historical_privacy_path_residuals_s04": len(hist_privacy_findings),
                "audited_false_positive_hits": len(audited_false_positives),
                "blocking_violations": blocking_count,
            }
        )
    )

    return 1 if blocking_count > 0 else 0


if __name__ == "__main__":
    sys.exit(main())
