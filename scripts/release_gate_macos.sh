#!/usr/bin/env bash
set -euo pipefail
set +x
unset BASH_XTRACEFD 2>/dev/null || true

# Unified fail-closed release ordering, recoverable notarization, draft comparison/read-back,
# and archived old-version -> new-version upgrade gate for SnailDock (Doc 07 §4.1, §13.1 REL-01..03; Doc 08 R12).

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
SUBCMD="${1:-}"
if [[ -z "${SUBCMD}" ]]; then
  echo "Usage: release_gate_macos.sh <query-published|verify-release-authorization|record-build-manifest|verify-build-provenance|import-apple-signing-credentials|cleanup-apple-signing-credentials|finalize-signed-envelope|notary-submit-and-wait|allocate-and-bump|stage-and-verify-draft|verify-archived-upgrade|publish-atomic|export-public-release-audit> [options]" >&2
  exit 1
fi
shift

run_candidate_scrubbed() {
  env \
    -u SNAILDOCK_ED25519_PRIVATE_KEY_B64 \
    -u APPLE_CERTIFICATE_P12_BASE64 \
    -u APPLE_CERTIFICATE_PASSWORD \
    -u APPLE_SIGN_IDENTITY \
    -u APPLE_SIGNING_KEYCHAIN_PATH \
    -u APPLE_NOTARY_KEY_BASE64 \
    -u APPLE_NOTARY_KEY_PATH \
    -u APPLE_NOTARY_KEY_ID \
    -u APPLE_NOTARY_ISSUER_ID \
    -u APPLE_NOTARY_KEYCHAIN_PROFILE \
    -u GH_TOKEN \
    -u GITHUB_TOKEN \
    "$@"
}

sha256_file() {
  python3 - "$1" <<'PY'
import hashlib, sys
h = hashlib.sha256()
with open(sys.argv[1], "rb") as f:
    for chunk in iter(lambda: f.read(65536), b""):
        h.update(chunk)
print(h.hexdigest())
PY
}

redact_sensitive_text() {
  python3 -c '
import re, sys
text = sys.stdin.read()
# 1. Multi-line PEM / PKCS#8 private key blocks.
text = re.sub(
    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
    "<REDACTED_PRIVATE_KEY_BLOCK>",
    text,
)
# 2. Strip URL userinfo & query strings (presigned S3/Apple notary log URLs, tokens, credentials).
text = re.sub(r"(https?://)([^/\s\"'\''@]+@)", r"\1<REDACTED_AUTH>@", text)
text = re.sub(r"(https?://[^\s\"'\''?]+)\?[^\s\"'\'']+", r"\1?<REDACTED_QUERY>", text)
# 3. Redact Apple / Developer ID certificate subject CNs & Team IDs in signing/notary diagnostics.
text = re.sub(
    r"((?:Developer ID (?:Application|Installer)|Apple (?:Distribution|Development)|3rd Party Mac Developer [^\":\r\n]*|Mac Developer)\s*:\s*)([^\"\r\n]+)",
    r"\1<REDACTED_IDENTITY>",
    text,
)
# 4. Redact full HTTP authentication & cookie headers (including AWS4-HMAC-SHA256, Bearer, Basic, Token).
text = re.sub(
    r"(?im)^(\s*(?:proxy-)?authorization\s*[:=]\s*)(.+)$",
    r"\1<REDACTED_HEADER>",
    text,
)
text = re.sub(
    r"(?i)((?:proxy-)?authorization\s*[:=]\s*(?:bearer|token|basic|aws4-hmac-sha256)\s+)([^\r\n\"'\''}]+)",
    r"\1<REDACTED>",
    text,
)
text = re.sub(
    r"(?i)(\b(?:set-cookie|cookie|x-api-key|x-auth-token)\s*[:=]\s*)([^\r\n\"'\''}]+)",
    r"\1<REDACTED>",
    text,
)
# 5. Redact sensitive JSON / key-value fields & standalone Bearer/Basic tokens.
text = re.sub(
    r"(?i)(\"(?:x-amz-signature|x-amz-security-token|x-amz-credential|access_token|refresh_token|id_token|client_secret|private_key|passphrase|password|secret|token|api[_-]?key|authorization)\"\s*:\s*\")([^\"]+)(\")",
    r"\1<REDACTED>\3",
    text,
)
text = re.sub(
    r"(?i)\b(authorization|bearer|basic|token|password|passphrase|secret|api[_-]?key|x-amz-signature|x-amz-security-token|x-amz-credential|credential|signature)([\s:=\"]+)([^\s\"'\'',}&]+)",
    r"\1\2<REDACTED>",
    text,
)
# 6. Redact email addresses in external tool outputs.
text = re.sub(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}", "<REDACTED_EMAIL>", text)
# 7. Redact non-generic personal local home directories in external tool outputs.
allowed_users = {
    "shared", "dev", "demo", "runner", "test", "alice", "bob", "user", "username", "example", "x", "u",
    "<redacted_user>",
}
def _redact_user_dir(m):
    prefix, seg = m.group(1), m.group(2)
    if seg.lower() in allowed_users:
        return m.group(0)
    return f"{prefix}<REDACTED_USER>"
text = re.sub(r"(/(?:Users|home)/)([^/\s\"'\'':;,)}]+)", _redact_user_dir, text)
sys.stdout.write(text)
'
}

sanitize_commit_subject_text() {
  local raw_subj="${1:-}"
  local fallback_sha="${2:-unknown}"
  printf '%s' "${raw_subj}" | redact_sensitive_text | python3 -c '
import re, sys
fallback_sha = sys.argv[1]
s = sys.stdin.read()
# Strip any remaining host absolute filesystem paths or Windows drive paths in commit subjects.
s = re.sub(
    r"(?<![A-Za-z0-9_:])/(?:private/|var/|tmp/|opt/|etc/|Volumes/|Applications/|Library/|Users/|home/)[^\s\"'\''`,;)\]]*",
    "<REDACTED_PATH>",
    s,
)
s = re.sub(r"\b[A-Za-z]:\\[^\s\"'\''`,;)\]]+", "<REDACTED_PATH>", s)
# Remove control characters and collapse multi-line / repeated whitespace.
s = re.sub(r"[\x00-\x1f\x7f]+", " ", s)
s = re.sub(r"\s+", " ", s).strip()
# Neutralize raw HTML tags while keeping `<REDACTED_*>` placeholders intact.
s = re.sub(r"<(?!REDACTED_[A-Z_]+>)([^>]{1,80})>", r"[\1]", s)
if len(s) > 120:
    s = s[:117].rstrip() + "..."
if not s:
    s = f"Release commit {fallback_sha[:12]}"
sys.stdout.write(s)
' "${fallback_sha}"
}

# Query all published (non-draft) releases via `gh` and output JSON:
# {"highest_build": int, "latest_tag": str|null, "releases": [...]}
query_published_releases_json() {
  local gh_bin="$1"
  local tmp_q
  tmp_q="$(mktemp -d "${TMPDIR:-/tmp}/sd-rel-query-XXXXXX")"
  python3 - "${gh_bin}" "${tmp_q}" <<'PY'
import base64, json, os, pathlib, shutil, subprocess, sys

gh_bin, tmp_dir = sys.argv[1], pathlib.Path(sys.argv[2])
try:
    proc = subprocess.run(
        [gh_bin, "release", "list", "--limit", "100", "--json", "tagName,isDraft,isPrerelease,isLatest"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        sys.stderr.write(f"Error: gh release list failed: {proc.stderr}\n")
        sys.exit(1)
    items = json.loads(proc.stdout or "[]")
    published = []
    highest_build = 0
    latest_tag = None
    for item in items:
        if item.get("isDraft"):
            continue
        tag = item["tagName"]
        if item.get("isLatest"):
            latest_tag = tag
        view = subprocess.run(
            [gh_bin, "release", "view", tag, "--json", "tagName,targetCommitish,assets,isDraft"],
            capture_output=True,
            text=True,
            check=False,
        )
        if view.returncode != 0:
            sys.stderr.write(f"Error: gh release view {tag} failed: {view.stderr}\n")
            sys.exit(1)
        vobj = json.loads(view.stdout)
        assets = [a.get("name", "") for a in vobj.get("assets", [])]
        has_v1_env = "snaildock-release.json" in assets
        dmg_assets = [a for a in assets if a.endswith(".dmg")]
        build_num = 0
        payload_meta = None
        if has_v1_env:
            dl_sub = tmp_dir / tag
            dl_sub.mkdir(parents=True, exist_ok=True)
            dl = subprocess.run(
                [gh_bin, "release", "download", tag, "--pattern", "snaildock-release.json", "--dir", str(dl_sub)],
                capture_output=True,
                text=True,
                check=False,
            )
            env_file = dl_sub / "snaildock-release.json"
            if dl.returncode != 0 or not env_file.is_file():
                sys.stderr.write(f"Error: failed to inspect snaildock-release.json on published tag {tag}: {dl.stderr}\n")
                sys.exit(1)
            env_json = json.loads(env_file.read_text(encoding="utf-8"))
            raw_payload = base64.b64decode(env_json["payload_b64"])
            payload = json.loads(raw_payload.decode("utf-8"))
            build_num = int(payload.get("build", 0))
            payload_meta = {
                "schema": payload.get("schema"),
                "version": payload.get("version"),
                "build": build_num,
                "commit": payload.get("commit"),
                "channel": payload.get("channel"),
                "archive_name": payload.get("archive", {}).get("asset_name"),
                "archive_sha256": payload.get("archive", {}).get("sha256"),
                "tree_sha256": payload.get("bundle", {}).get("tree_sha256"),
            }
        if build_num > highest_build:
            highest_build = build_num
        published.append({
            "tag": tag,
            "target_commitish": vobj.get("targetCommitish"),
            "is_latest": bool(item.get("isLatest")),
            "has_v1_envelope": has_v1_env,
            "dmg_assets": dmg_assets,
            "build": build_num,
            "payload": payload_meta,
        })
    print(json.dumps({
        "highest_build": highest_build,
        "latest_tag": latest_tag,
        "releases": published,
    }))
finally:
    shutil.rmtree(tmp_dir, ignore_errors=True)
PY
}

case "${SUBCMD}" in
  query-published)
    GH_BIN="${GH_BIN_FOR_REHEARSAL:-gh}"
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --gh-bin) GH_BIN="$2"; shift 2 ;;
        *) echo "Unknown arg to query-published: $1" >&2; exit 1 ;;
      esac
    done
    query_published_releases_json "${GH_BIN}"
    ;;

  verify-release-authorization)
    EXPECTED_REPO="snaillonely/SnailDock"
    ACTUAL_REPO=""
    HEAD_REPO=""
    EVENT_NAME=""
    GIT_REF=""
    ACTOR=""
    PROTECTED_BRANCH="main"
    EXPECTED_COMMIT=""
    REQUIRE_ENV_APPROVAL="0"
    ENV_APPROVED="${RELEASE_ENVIRONMENT_APPROVED:-}"
    VERIFY_ORIGIN_ANCESTRY="0"
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --expected-repo) EXPECTED_REPO="$2"; shift 2 ;;
        --actual-repo) ACTUAL_REPO="$2"; shift 2 ;;
        --head-repo) HEAD_REPO="$2"; shift 2 ;;
        --event-name) EVENT_NAME="$2"; shift 2 ;;
        --ref) GIT_REF="$2"; shift 2 ;;
        --actor) ACTOR="$2"; shift 2 ;;
        --protected-branch) PROTECTED_BRANCH="$2"; shift 2 ;;
        --expected-commit) EXPECTED_COMMIT="$2"; shift 2 ;;
        --require-environment-approval) REQUIRE_ENV_APPROVAL="1"; shift ;;
        --environment-approved) ENV_APPROVED="$2"; shift 2 ;;
        --verify-origin-ancestry) VERIFY_ORIGIN_ANCESTRY="1"; shift ;;
        *) echo "Unknown arg to verify-release-authorization: $1" >&2; exit 1 ;;
      esac
    done

    if [[ -z "${ACTUAL_REPO}" || -z "${EVENT_NAME}" || -z "${GIT_REF}" ]]; then
      echo "Error: verify-release-authorization requires --actual-repo, --event-name, and --ref (code=ERR_AUTHZ_MISSING_ARGS)." >&2
      exit 1
    fi
    if [[ "${ACTUAL_REPO}" != "${EXPECTED_REPO}" ]]; then
      echo "Error: release workflow forbidden for repository '${ACTUAL_REPO}' (expected '${EXPECTED_REPO}', code=ERR_AUTHZ_FORK_OR_REPO)." >&2
      exit 1
    fi
    if [[ -n "${HEAD_REPO}" && "${HEAD_REPO}" != "${EXPECTED_REPO}" ]]; then
      echo "Error: cross-repository/fork head '${HEAD_REPO}' is forbidden from accessing release workflow (code=ERR_AUTHZ_FORK_HEAD)." >&2
      exit 1
    fi
    case "${EVENT_NAME}" in
      push|workflow_dispatch) ;;
      *)
        echo "Error: event '${EVENT_NAME}' is forbidden for formal release (only push or workflow_dispatch on protected branch allowed, code=ERR_AUTHZ_EVENT)." >&2
        exit 1
        ;;
    esac
    if [[ "${EVENT_NAME}" == "push" && "${ACTOR}" == "github-actions[bot]" ]]; then
      echo "Error: automated bot push cannot trigger release pipeline (code=ERR_AUTHZ_BOT_ACTOR)." >&2
      exit 1
    fi
    EXPECTED_FULL_REF="refs/heads/${PROTECTED_BRANCH}"
    if [[ "${GIT_REF}" != "${EXPECTED_FULL_REF}" ]]; then
      echo "Error: release ref '${GIT_REF}' is not permitted (must be '${EXPECTED_FULL_REF}', code=ERR_AUTHZ_REF)." >&2
      exit 1
    fi
    if [[ "${REQUIRE_ENV_APPROVAL}" == "1" && "${ENV_APPROVED}" != "true" ]]; then
      echo "Error: protected release environment approval has not been granted (code=ERR_AUTHZ_ENV_UNAPPROVED)." >&2
      exit 1
    fi

    CHECKED_OUT_SHA="$(git rev-parse HEAD)"
    if [[ -n "${EXPECTED_COMMIT}" && "${CHECKED_OUT_SHA}" != "${EXPECTED_COMMIT}" ]]; then
      echo "Error: checked-out commit '${CHECKED_OUT_SHA}' != authorized release commit '${EXPECTED_COMMIT}' (code=ERR_AUTHZ_COMMIT_MISMATCH)." >&2
      exit 1
    fi
    if [[ "${VERIFY_ORIGIN_ANCESTRY}" == "1" ]]; then
      git fetch origin "${PROTECTED_BRANCH}" --quiet
      if ! git merge-base --is-ancestor "${CHECKED_OUT_SHA}" "origin/${PROTECTED_BRANCH}"; then
        echo "Error: checked-out commit '${CHECKED_OUT_SHA}' is not reachable from origin/${PROTECTED_BRANCH} (code=ERR_AUTHZ_NOT_ON_PROTECTED_BRANCH)." >&2
        exit 1
      fi
    fi
    echo "[release-gate] Release authorization verified (repo=${ACTUAL_REPO}, event=${EVENT_NAME}, ref=${GIT_REF}, commit=${CHECKED_OUT_SHA:0:12})."
    ;;

  record-build-manifest)
    CONTEXT_PATH=""
    BIN_DIR=""
    MANIFEST_OUT=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --context) CONTEXT_PATH="$2"; shift 2 ;;
        --bin-dir) BIN_DIR="$2"; shift 2 ;;
        --out) MANIFEST_OUT="$2"; shift 2 ;;
        *) echo "Unknown arg to record-build-manifest: $1" >&2; exit 1 ;;
      esac
    done
    if [[ -z "${CONTEXT_PATH}" || -z "${BIN_DIR}" || -z "${MANIFEST_OUT}" ]]; then
      echo "Error: record-build-manifest requires --context, --bin-dir, --out" >&2
      exit 1
    fi
    for forbidden_secret in \
      SNAILDOCK_ED25519_PRIVATE_KEY_B64 \
      APPLE_CERTIFICATE_P12_BASE64 \
      APPLE_CERTIFICATE_PASSWORD \
      APPLE_NOTARY_KEY_BASE64 \
      APPLE_NOTARY_KEY_PATH \
      APPLE_SIGNING_KEYCHAIN_PATH; do
      if [[ -n "${!forbidden_secret:-}" ]]; then
        echo "Error: record-build-manifest detected forbidden credential '${forbidden_secret}' in build environment (S01 violation)." >&2
        exit 1
      fi
    done
    RUSTC_V="$(rustc -Vv | tr '\n' ';' | sed 's/;*$//')"
    CARGO_V="$(cargo -V)"
    python3 - "${CONTEXT_PATH}" "${BIN_DIR}" "${MANIFEST_OUT}" "${RUSTC_V}" "${CARGO_V}" <<'PY'
import datetime, hashlib, json, os, pathlib, sys
ctx_p, bin_dir_s, out_p, rustc_v, cargo_v = sys.argv[1:]
ctx = json.load(open(ctx_p, encoding="utf-8"))
bin_dir = pathlib.Path(bin_dir_s)
required_bins = [
    "snaildock",
    "snaildock-muxd",
    "snaildock-hook",
]
binaries = {}
for name in required_bins:
    bp = bin_dir / name
    if not bp.is_file() or bp.is_symlink() or not os.access(bp, os.X_OK):
        sys.exit(f"Error: missing executable regular file {bp}")
    h = hashlib.sha256()
    with bp.open("rb") as f:
        for ch in iter(lambda: f.read(65536), b""):
            h.update(ch)
    binaries[name] = {
        "sha256": h.hexdigest(),
        "size": bp.stat().st_size,
    }
manifest = {
    "schema": 1,
    "channel": ctx.get("channel", "stable"),
    "version": ctx["version"],
    "build": int(ctx["build"]),
    "release_tag": ctx["release_tag"],
    "commit": ctx["commit"],
    "rustc_version": rustc_v,
    "cargo_version": cargo_v,
    "signing_credentials_present": False,
    "binaries": binaries,
    "recorded_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
}
pathlib.Path(out_p).parent.mkdir(parents=True, exist_ok=True)
tmp = out_p + ".tmp"
with open(tmp, "w", encoding="utf-8") as f:
    json.dump(manifest, f, indent=2)
    f.write("\n")
os.replace(tmp, out_p)
PY
    ;;

  verify-build-provenance)
    CONTEXT_PATH=""
    MANIFEST_PATH=""
    BIN_DIR=""
    EXPECTED_COMMIT=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --context) CONTEXT_PATH="$2"; shift 2 ;;
        --manifest) MANIFEST_PATH="$2"; shift 2 ;;
        --bin-dir) BIN_DIR="$2"; shift 2 ;;
        --expected-commit) EXPECTED_COMMIT="$2"; shift 2 ;;
        *) echo "Unknown arg to verify-build-provenance: $1" >&2; exit 1 ;;
      esac
    done
    if [[ -z "${CONTEXT_PATH}" || -z "${MANIFEST_PATH}" || -z "${BIN_DIR}" ]]; then
      echo "Error: verify-build-provenance requires --context, --manifest, --bin-dir" >&2
      exit 1
    fi
    HEAD_SHA="$(git -C "${ROOT_DIR}" rev-parse HEAD 2>/dev/null || echo 'nogit')"
    python3 - "${CONTEXT_PATH}" "${MANIFEST_PATH}" "${BIN_DIR}" "${EXPECTED_COMMIT}" "${HEAD_SHA}" <<'PY'
import hashlib, json, os, pathlib, sys
ctx_p, man_p, bin_dir_s, exp_commit, head_sha = sys.argv[1:]
if not os.path.isfile(ctx_p):
    sys.exit(f"Error: release_context missing: {ctx_p}")
if not os.path.isfile(man_p):
    sys.exit(f"Error: build_manifest missing: {man_p}")
ctx = json.load(open(ctx_p, encoding="utf-8"))
man = json.load(open(man_p, encoding="utf-8"))
if man.get("schema") != 1 or man.get("signing_credentials_present") is not False:
    sys.exit("Error: build_manifest failed credential-free provenance check")
for field in ("channel", "version", "build", "release_tag", "commit"):
    if field in ctx and man.get(field) != ctx[field]:
        sys.exit(f"Error: build_manifest.{field} ('{man.get(field)}') != release_context.{field} ('{ctx[field]}')")
if exp_commit and man.get("commit") != exp_commit:
    sys.exit(f"Error: build_manifest.commit ('{man.get('commit')}') != expected commit ('{exp_commit}')")
if exp_commit and head_sha != "nogit" and not exp_commit.endswith("-dirty") and not head_sha.startswith(exp_commit) and not exp_commit.startswith(head_sha):
    sys.exit(f"Error: checked-out git HEAD ('{head_sha}') != expected build commit ('{exp_commit}')")
required_bins = [
    "snaildock",
    "snaildock-muxd",
    "snaildock-hook",
]
rec_bins = man.get("binaries") or {}
bin_dir = pathlib.Path(bin_dir_s)
for name in required_bins:
    if name not in rec_bins:
        sys.exit(f"Error: build_manifest missing binary entry '{name}'")
    bp = bin_dir / name
    if not bp.is_file() or bp.is_symlink() or not os.access(bp, os.X_OK):
        sys.exit(f"Error: binary missing or not executable: {bp}")
    h = hashlib.sha256()
    with bp.open("rb") as f:
        for ch in iter(lambda: f.read(65536), b""):
            h.update(ch)
    got_sha = h.hexdigest()
    got_size = bp.stat().st_size
    if got_sha != rec_bins[name].get("sha256") or got_size != int(rec_bins[name].get("size", -1)):
        sys.exit(
            f"Error: binary digest mismatch for '{name}': got ({got_sha}, {got_size}) != manifest ({rec_bins[name].get('sha256')}, {rec_bins[name].get('size')})"
        )
print(f"[release-gate] Verified build provenance & 3 binary SHA-256 digests for commit {man.get('commit')} (build {man.get('build')}).")
PY
    ;;

  import-apple-signing-credentials)
    TEMP_DIR=""
    GITHUB_ENV_OUT=""
    SECURITY_BIN="/usr/bin/security"
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --temp-dir) TEMP_DIR="$2"; shift 2 ;;
        --github-env) GITHUB_ENV_OUT="$2"; shift 2 ;;
        --security-bin) SECURITY_BIN="$2"; shift 2 ;;
        *) echo "Unknown arg to import-apple-signing-credentials: $1" >&2; exit 1 ;;
      esac
    done
    if [[ -z "${TEMP_DIR}" ]]; then
      echo "Error: import-apple-signing-credentials requires --temp-dir" >&2
      exit 1
    fi
    if [[ -n "${SNAILDOCK_ED25519_PRIVATE_KEY_B64:-}" ]]; then
      echo "Error: SNAILDOCK_ED25519_PRIVATE_KEY_B64 must NOT be injected into Apple certificate import step (S01)." >&2
      exit 1
    fi
    for req in \
      APPLE_CERTIFICATE_P12_BASE64 \
      APPLE_CERTIFICATE_PASSWORD \
      APPLE_SIGN_IDENTITY \
      APPLE_NOTARY_KEY_BASE64 \
      APPLE_NOTARY_KEY_ID \
      APPLE_NOTARY_ISSUER_ID; do
      if [[ -z "${!req:-}" ]]; then
        echo "Error: required production Apple signing secret '${req}' is missing (fail-closed; no ad-hoc fallback)." >&2
        exit 1
      fi
    done

    mkdir -p "${TEMP_DIR}"
    chmod 700 "${TEMP_DIR}"
    KEYCHAIN_PATH="${TEMP_DIR}/snaildock-signing.keychain-db"
    PREV_KC_FILE="${TEMP_DIR}/snaildock-prev-keychains.txt"
    CERT_PATH="${TEMP_DIR}/apple-cert.p12"
    NOTARY_KEY_PATH="${TEMP_DIR}/apple-notary-key.p8"
    IMPORT_COMMITTED="0"

    cleanup_partial_import() {
      rm -f "${CERT_PATH}"
      if [[ "${IMPORT_COMMITTED}" != "1" ]]; then
        bash "${ROOT_DIR}/scripts/release_gate_macos.sh" cleanup-apple-signing-credentials \
          --temp-dir "${TEMP_DIR}" \
          --security-bin "${SECURITY_BIN}" >/dev/null 2>&1 || true
      fi
    }
    abort_on_signal() {
      trap - EXIT INT TERM
      cleanup_partial_import
      exit 143
    }
    trap cleanup_partial_import EXIT
    trap abort_on_signal INT TERM

    rm -f "${KEYCHAIN_PATH}" "${CERT_PATH}" "${NOTARY_KEY_PATH}"
    EXISTING_KEYCHAINS=()
    while IFS= read -r kc; do
      kc="${kc#\"}"
      kc="${kc%\"}"
      if [[ -n "${kc}" && "${kc}" != "${KEYCHAIN_PATH}" ]]; then
        EXISTING_KEYCHAINS+=("${kc}")
      fi
    done < <("${SECURITY_BIN}" list-keychains -d user | sed 's/^[[:space:]]*//')
    : > "${PREV_KC_FILE}"
    chmod 600 "${PREV_KC_FILE}"
    for kc in ${EXISTING_KEYCHAINS[@]+"${EXISTING_KEYCHAINS[@]}"}; do
      printf '%s\n' "${kc}" >> "${PREV_KC_FILE}"
    done

    KEYCHAIN_PASSWORD="$(uuidgen)"
    printf '%s' "${APPLE_CERTIFICATE_P12_BASE64}" | tr -d '\r\n ' | base64 --decode > "${CERT_PATH}"
    chmod 600 "${CERT_PATH}"

    run_security_redacted() {
      local err_code="$1"
      shift
      local out=""
      set +e
      out="$("$@" 2>&1)"
      local rc=$?
      set -e
      if [[ "${rc}" -ne 0 ]]; then
        if [[ -n "${out}" ]]; then
          printf '%s\n' "${out}" | redact_sensitive_text >&2
        fi
        echo "Error: Apple keychain operation failed (rc=${rc}, code=${err_code})." >&2
        exit 1
      fi
    }

    run_security_redacted ERR_KEYCHAIN_CREATE_FAILED "${SECURITY_BIN}" create-keychain -p "${KEYCHAIN_PASSWORD}" "${KEYCHAIN_PATH}"
    run_security_redacted ERR_KEYCHAIN_SETTINGS_FAILED "${SECURITY_BIN}" set-keychain-settings -lut 21600 "${KEYCHAIN_PATH}"
    run_security_redacted ERR_KEYCHAIN_UNLOCK_FAILED "${SECURITY_BIN}" unlock-keychain -p "${KEYCHAIN_PASSWORD}" "${KEYCHAIN_PATH}"

    run_security_redacted ERR_KEYCHAIN_IMPORT_FAILED "${SECURITY_BIN}" import "${CERT_PATH}" \
      -P "${APPLE_CERTIFICATE_PASSWORD}" \
      -A \
      -t cert \
      -f pkcs12 \
      -k "${KEYCHAIN_PATH}"
    rm -f "${CERT_PATH}"

    run_security_redacted ERR_KEYCHAIN_PARTITION_FAILED "${SECURITY_BIN}" set-key-partition-list \
      -S apple-tool:,apple:,codesign: \
      -s \
      -k "${KEYCHAIN_PASSWORD}" \
      "${KEYCHAIN_PATH}"

    ID_OUT="$("${SECURITY_BIN}" find-identity -v -p codesigning "${KEYCHAIN_PATH}" 2>&1)"
    VALID_COUNT="$(python3 - "${ID_OUT}" <<'PY'
import re, sys
cnt = sum(1 for ln in sys.argv[1].splitlines() if re.match(r'^\s*\d+\)\s+[0-9A-Fa-f]{40}\s+".*"\s*$', ln))
print(cnt)
PY
    )"
    if [[ "${VALID_COUNT}" -lt 1 ]]; then
      echo "Error: imported temporary keychain contains 0 valid codesigning identities (code=ERR_NO_CODESIGN_IDENTITY)." >&2
      exit 1
    fi

    # Register temporary keychain in user search list ONLY after import & identity count succeed!
    "${SECURITY_BIN}" list-keychains -d user -s "${KEYCHAIN_PATH}" ${EXISTING_KEYCHAINS[@]+"${EXISTING_KEYCHAINS[@]}"}
    "${SECURITY_BIN}" default-keychain -d user -s "${KEYCHAIN_PATH}"

    printf '%s' "${APPLE_NOTARY_KEY_BASE64}" | tr -d '\r\n ' | base64 --decode > "${NOTARY_KEY_PATH}"
    chmod 600 "${NOTARY_KEY_PATH}"

    if [[ -n "${GITHUB_ENV_OUT}" ]]; then
      echo "APPLE_SIGNING_KEYCHAIN_PATH=${KEYCHAIN_PATH}" >> "${GITHUB_ENV_OUT}"
      echo "APPLE_NOTARY_KEY_PATH=${NOTARY_KEY_PATH}" >> "${GITHUB_ENV_OUT}"
    fi
    IMPORT_COMMITTED="1"
    echo "[release-gate] Imported temporary Apple signing keychain (valid_identities=${VALID_COUNT}) and notary key."
    ;;

  cleanup-apple-signing-credentials)
    TEMP_DIR=""
    SECURITY_BIN="/usr/bin/security"
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --temp-dir) TEMP_DIR="$2"; shift 2 ;;
        --security-bin) SECURITY_BIN="$2"; shift 2 ;;
        *) echo "Unknown arg to cleanup-apple-signing-credentials: $1" >&2; exit 1 ;;
      esac
    done
    if [[ -z "${TEMP_DIR}" ]]; then
      echo "Error: cleanup-apple-signing-credentials requires --temp-dir" >&2
      exit 1
    fi
    KEYCHAIN_PATH="${APPLE_SIGNING_KEYCHAIN_PATH:-${TEMP_DIR}/snaildock-signing.keychain-db}"
    PREV_KC_FILE="${TEMP_DIR}/snaildock-prev-keychains.txt"
    RESTORE_KCS=()
    if [[ -f "${PREV_KC_FILE}" ]]; then
      while IFS= read -r kc; do
        if [[ -n "${kc}" && "${kc}" != "${KEYCHAIN_PATH}" ]]; then
          RESTORE_KCS+=("${kc}")
        fi
      done < "${PREV_KC_FILE}"
    else
      while IFS= read -r kc; do
        kc="${kc#\"}"
        kc="${kc%\"}"
        if [[ -n "${kc}" && "${kc}" != "${KEYCHAIN_PATH}" ]]; then
          RESTORE_KCS+=("${kc}")
        fi
      done < <("${SECURITY_BIN}" list-keychains -d user 2>/dev/null | sed 's/^[[:space:]]*//' || true)
    fi
    if [[ "${#RESTORE_KCS[@]}" -gt 0 ]]; then
      "${SECURITY_BIN}" list-keychains -d user -s "${RESTORE_KCS[@]}" >/dev/null 2>&1 || true
      "${SECURITY_BIN}" default-keychain -d user -s "${RESTORE_KCS[0]}" >/dev/null 2>&1 || true
    fi
    if [[ -f "${KEYCHAIN_PATH}" ]]; then
      "${SECURITY_BIN}" delete-keychain "${KEYCHAIN_PATH}" >/dev/null 2>&1 || rm -f "${KEYCHAIN_PATH}"
    fi
    rm -f \
      "${KEYCHAIN_PATH}" \
      "${TEMP_DIR}/snaildock-signing.keychain-db" \
      "${TEMP_DIR}/apple-cert.p12" \
      "${TEMP_DIR}/apple-notary-key.p8" \
      "${PREV_KC_FILE}" \
      "${APPLE_NOTARY_KEY_PATH:-}" 2>/dev/null || true
    ;;

  finalize-signed-envelope)
    CONTEXT_PATH=""
    OUTPUTS_PATH=""
    ENVELOPE_PATH=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --context) CONTEXT_PATH="$2"; shift 2 ;;
        --outputs) OUTPUTS_PATH="$2"; shift 2 ;;
        --envelope) ENVELOPE_PATH="$2"; shift 2 ;;
        *) echo "Unknown arg to finalize-signed-envelope: $1" >&2; exit 1 ;;
      esac
    done
    if [[ -z "${CONTEXT_PATH}" || -z "${ENVELOPE_PATH}" ]]; then
      echo "Error: finalize-signed-envelope requires --context and --envelope" >&2
      exit 1
    fi
    python3 - "${CONTEXT_PATH}" "${OUTPUTS_PATH}" "${ENVELOPE_PATH}" <<'PY'
import base64, hashlib, json, os, sys
ctx_p, out_p, env_p = sys.argv[1:]
if not os.path.isfile(env_p):
    sys.exit(f"Error: signed envelope missing: {env_p}")
raw_env = open(env_p, "rb").read()
env_sha = hashlib.sha256(raw_env).hexdigest()
env_obj = json.loads(raw_env.decode("utf-8"))
raw_pay = base64.b64decode(env_obj["payload_b64"])
rel_id = hashlib.sha256(raw_pay).hexdigest()
for p in (out_p, ctx_p):
    if not p or not os.path.isfile(p):
        continue
    obj = json.load(open(p, encoding="utf-8"))
    obj["envelope_signed"] = True
    obj["envelope_path"] = env_p
    obj["envelope_sha256"] = env_sha
    obj["release_id"] = rel_id
    tmp = p + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(obj, f, indent=2)
        f.write("\n")
    os.replace(tmp, p)
PY
    ;;

  notary-submit-and-wait)
    TARGET_FILE=""
    STAPLE_TARGET=""
    KIND=""
    OUT_DIR=""
    XCRUN_BIN="/usr/bin/xcrun"
    WAIT_TIMEOUT="${NOTARY_WAIT_TIMEOUT:-45m}"
    AUTH_ARGS=()
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --target-file) TARGET_FILE="$2"; shift 2 ;;
        --staple-target) STAPLE_TARGET="$2"; shift 2 ;;
        --kind) KIND="$2"; shift 2 ;;
        --out-dir) OUT_DIR="$2"; shift 2 ;;
        --xcrun-bin) XCRUN_BIN="$2"; shift 2 ;;
        --wait-timeout) WAIT_TIMEOUT="$2"; shift 2 ;;
        --) shift; AUTH_ARGS=("$@"); break ;;
        *) echo "Unknown arg to notary-submit-and-wait: $1" >&2; exit 1 ;;
      esac
    done
    if [[ -z "${TARGET_FILE}" || -z "${STAPLE_TARGET}" || -z "${KIND}" || -z "${OUT_DIR}" ]]; then
      echo "Error: notary-submit-and-wait requires --target-file, --staple-target, --kind, --out-dir" >&2
      exit 1
    fi
    mkdir -p "${OUT_DIR}"
    ART_SHA="$(sha256_file "${TARGET_FILE}")"
    STATE_FILE="${OUT_DIR}/notary_submission_${KIND}.json"
    LOG_FILE="${OUT_DIR}/notary_log_${KIND}_redacted.json"

    save_notary_state() {
      local sub_id="$1"
      local st="$2"
      python3 - "${STATE_FILE}" "${KIND}" "${ART_SHA}" "${sub_id}" "${st}" <<'PY'
import datetime, json, os, sys
path, kind, sha, sub_id, st = sys.argv[1:]
obj = {
    "kind": kind,
    "artifact_sha256": sha,
    "submission_id": sub_id,
    "status": st,
    "updated_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
}
tmp = path + ".tmp"
with open(tmp, "w", encoding="utf-8") as f:
    json.dump(obj, f, indent=2)
    f.write("\n")
os.chmod(tmp, 0o600)
os.replace(tmp, path)
PY
    }

    emit_notary_step_summary() {
      local stage="$1"
      local outcome="$2"
      local code="$3"
      if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
        printf -- '- `[notary]` kind=`%s` stage=`%s` outcome=`%s` code=`%s`\n' \
          "${KIND}" "${stage}" "${outcome}" "${code}" >> "${GITHUB_STEP_SUMMARY}"
      fi
    }

    parse_notary_json_field() {
      local raw_text="$1"
      local field_name="$2"
      python3 - "${raw_text}" "${field_name}" <<'PY'
import json, sys
raw, field = sys.argv[1], sys.argv[2]
decoder = json.JSONDecoder()
obj = None
for idx, ch in enumerate(raw):
    if ch == "{":
        try:
            cand, _ = decoder.raw_decode(raw[idx:])
            if isinstance(cand, dict):
                obj = cand
                break
        except Exception:
            continue
if obj is None:
    sys.exit(1)
val = obj.get(field, "")
print("" if val is None else str(val))
PY
    }

    SUBMISSION_ID=""
    STATUS=""

    # R12: On timeout or rerun, check existing recoverable submission ID FIRST instead of double-submitting!
    if [[ -f "${STATE_FILE}" ]]; then
      read -r PREV_SHA PREV_ID < <(python3 - "${STATE_FILE}" <<'PY'
import json, sys
obj = json.load(open(sys.argv[1], encoding="utf-8"))
print(obj.get("artifact_sha256", ""), obj.get("submission_id", ""))
PY
      )
      if [[ "${PREV_SHA}" == "${ART_SHA}" && -n "${PREV_ID}" ]]; then
        echo "[notary] Found existing submission for kind=${KIND} (sha256=${ART_SHA}); querying status before resubmitting..."
        SUBMISSION_ID="${PREV_ID}"
        set +e
        INFO_RAW="$("${XCRUN_BIN}" notarytool info "${SUBMISSION_ID}" ${AUTH_ARGS[@]+"${AUTH_ARGS[@]}"} --output-format json 2>&1)"
        INFO_RC=$?
        set -e
        if [[ "${INFO_RC}" -eq 0 ]]; then
          STATUS="$(parse_notary_json_field "${INFO_RAW}" "status" 2>/dev/null || true)"
          if [[ -n "${STATUS}" ]]; then
            save_notary_state "${SUBMISSION_ID}" "${STATUS}"
          fi
        elif [[ -n "${INFO_RAW}" ]]; then
          printf '%s\n' "${INFO_RAW}" | redact_sensitive_text >&2
        fi
      fi
    fi

    if [[ -z "${SUBMISSION_ID}" ]]; then
      echo "[notary] Submitting ${KIND} (${ART_SHA}) with --no-wait to persist recoverable submission..."
      set +e
      SUBMIT_RAW="$("${XCRUN_BIN}" notarytool submit "${TARGET_FILE}" ${AUTH_ARGS[@]+"${AUTH_ARGS[@]}"} --no-wait --output-format json 2>&1)"
      SUBMIT_RC=$?
      set -e
      if [[ -n "${SUBMIT_RAW}" ]]; then
        printf '%s\n' "${SUBMIT_RAW}" | redact_sensitive_text
      fi
      if [[ "${SUBMIT_RC}" -ne 0 ]]; then
        emit_notary_step_summary "submit" "failed" "ERR_NOTARY_SUBMIT_FAILED"
        echo "Error: notarytool submit failed for kind=${KIND} (rc=${SUBMIT_RC}, code=ERR_NOTARY_SUBMIT_FAILED)." >&2
        exit 1
      fi
      set +e
      SUBMISSION_ID="$(parse_notary_json_field "${SUBMIT_RAW}" "id" 2>/dev/null)"
      PARSE_ID_RC=$?
      STATUS="$(parse_notary_json_field "${SUBMIT_RAW}" "status" 2>/dev/null)"
      set -e
      if [[ "${PARSE_ID_RC}" -ne 0 || -z "${SUBMISSION_ID}" ]]; then
        emit_notary_step_summary "submit" "bad_json" "ERR_NOTARY_SUBMIT_BAD_JSON"
        echo "Error: notarytool submit returned malformed JSON or missing submission ID for kind=${KIND} (code=ERR_NOTARY_SUBMIT_BAD_JSON)." >&2
        exit 1
      fi
      STATUS="${STATUS:-In Progress}"
      save_notary_state "${SUBMISSION_ID}" "${STATUS}"
    fi

    if [[ "${STATUS}" == "In Progress" || -z "${STATUS}" ]]; then
      echo "[notary] Waiting on notarization for kind=${KIND} (timeout=${WAIT_TIMEOUT})..."
      set +e
      WAIT_RAW="$("${XCRUN_BIN}" notarytool wait "${SUBMISSION_ID}" ${AUTH_ARGS[@]+"${AUTH_ARGS[@]}"} --timeout "${WAIT_TIMEOUT}" --output-format json 2>&1)"
      WAIT_RC=$?
      set -e
      if [[ -n "${WAIT_RAW}" ]]; then
        printf '%s\n' "${WAIT_RAW}" | redact_sensitive_text
      fi
      if [[ "${WAIT_RC}" -ne 0 ]]; then
        # Query latest status before exiting so retry can resume cleanly without resubmitting.
        INFO_AFTER="$("${XCRUN_BIN}" notarytool info "${SUBMISSION_ID}" ${AUTH_ARGS[@]+"${AUTH_ARGS[@]}"} --output-format json 2>&1 || true)"
        CUR_ST="$(parse_notary_json_field "${INFO_AFTER}" "status" 2>/dev/null || echo "TimeoutInProgress")"
        CUR_ST="${CUR_ST:-TimeoutInProgress}"
        save_notary_state "${SUBMISSION_ID}" "${CUR_ST}"
        emit_notary_step_summary "wait" "timeout_or_failed" "ERR_NOTARY_WAIT_TIMEOUT_OR_FAILED"
        echo "Error: notarization wait timed out or failed for kind=${KIND} (rc=${WAIT_RC}, status=${CUR_ST}, code=ERR_NOTARY_WAIT_TIMEOUT_OR_FAILED)." >&2
        exit 1
      fi
      set +e
      STATUS="$(parse_notary_json_field "${WAIT_RAW}" "status" 2>/dev/null)"
      PARSE_WAIT_RC=$?
      set -e
      if [[ "${PARSE_WAIT_RC}" -ne 0 || -z "${STATUS}" ]]; then
        save_notary_state "${SUBMISSION_ID}" "MalformedWaitResponse"
        emit_notary_step_summary "wait" "bad_json" "ERR_NOTARY_WAIT_BAD_JSON"
        echo "Error: notarytool wait returned malformed JSON or empty status for kind=${KIND} (code=ERR_NOTARY_WAIT_BAD_JSON)." >&2
        exit 1
      fi
      save_notary_state "${SUBMISSION_ID}" "${STATUS}"
    fi

    if [[ "${STATUS}" != "Accepted" ]]; then
      emit_notary_step_summary "evaluate" "rejected_${STATUS}" "ERR_NOTARY_REJECTED"
      echo "Error: Apple notarization rejected kind=${KIND} (status='${STATUS}', code=ERR_NOTARY_REJECTED)." >&2
      RAW_LOG="$("${XCRUN_BIN}" notarytool log "${SUBMISSION_ID}" ${AUTH_ARGS[@]+"${AUTH_ARGS[@]}"} 2>&1 || true)"
      printf '%s\n' "${RAW_LOG}" | redact_sensitive_text > "${LOG_FILE}"
      chmod 600 "${LOG_FILE}"
      cat "${LOG_FILE}" >&2
      exit 1
    fi

    for st_act in staple validate; do
      set +e
      ST_OUT="$("${XCRUN_BIN}" stapler "${st_act}" "${STAPLE_TARGET}" 2>&1)"
      ST_RC=$?
      set -e
      if [[ "${ST_RC}" -ne 0 ]]; then
        if [[ -n "${ST_OUT}" ]]; then
          printf '%s\n' "${ST_OUT}" | redact_sensitive_text >&2
        fi
        emit_notary_step_summary "stapler_${st_act}" "failed" "ERR_NOTARY_STAPLE_FAILED"
        echo "Error: stapler ${st_act} failed for kind=${KIND} (rc=${ST_RC}, code=ERR_NOTARY_STAPLE_FAILED)." >&2
        exit 1
      fi
    done
    emit_notary_step_summary "complete" "accepted_and_stapled" "NOTARY_ACCEPTED"
    ;;

  allocate-and-bump)
    PROTECTED_BRANCH="main"
    EVENT_NAME="push"
    BEFORE_SHA=""
    INPUT_BUMP_VERSION="true"
    RUN_NUMBER="1"
    CONTEXT_OUT=""
    GH_BIN="${GH_BIN_FOR_REHEARSAL:-gh}"
    GITHUB_OUTPUT_FILE="${GITHUB_OUTPUT:-}"
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --protected-branch) PROTECTED_BRANCH="$2"; shift 2 ;;
        --event-name) EVENT_NAME="$2"; shift 2 ;;
        --before-sha) BEFORE_SHA="$2"; shift 2 ;;
        --bump-version) INPUT_BUMP_VERSION="$2"; shift 2 ;;
        --run-number) RUN_NUMBER="$2"; shift 2 ;;
        --context-out) CONTEXT_OUT="$2"; shift 2 ;;
        --gh-bin) GH_BIN="$2"; shift 2 ;;
        --github-output) GITHUB_OUTPUT_FILE="$2"; shift 2 ;;
        *) echo "Unknown arg to allocate-and-bump: $1" >&2; exit 1 ;;
      esac
    done
    if [[ -z "${CONTEXT_OUT}" ]]; then
      echo "Error: allocate-and-bump requires --context-out" >&2
      exit 1
    fi

    emit_out() {
      if [[ -n "${GITHUB_OUTPUT_FILE}" ]]; then
        echo "$1=$2" >> "${GITHUB_OUTPUT_FILE}"
      fi
    }

    CUR_BRANCH="$(git rev-parse --abbrev-ref HEAD)"
    if [[ "${CUR_BRANCH}" != "${PROTECTED_BRANCH}" ]]; then
      echo "Error: release allocation is restricted to protected branch '${PROTECTED_BRANCH}' (current='${CUR_BRANCH}')." >&2
      exit 1
    fi

    ORIG_SHA="$(git rev-parse HEAD)"
    ORIG_COMMIT_MSG="$(git log -1 --pretty=%s)"

    git fetch origin "${PROTECTED_BRANCH}" --tags
    REMOTE_SHA="$(git rev-parse "origin/${PROTECTED_BRANCH}")"
    if [[ "${REMOTE_SHA}" != "${ORIG_SHA}" ]]; then
      echo "origin/${PROTECTED_BRANCH} moved ahead (${ORIG_SHA} -> ${REMOTE_SHA}); skipping superseded run."
      emit_out "should_build" "false"
      emit_out "skip_reason" "stale_head_superseded"
      exit 0
    fi

    PUB_JSON="$(query_published_releases_json "${GH_BIN}")"
    HIGHEST_PUB_BUILD="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["highest_build"])' "${PUB_JSON}")"

    SHOULD_BUMP="true"
    if [[ "${EVENT_NAME}" == "workflow_dispatch" && "${INPUT_BUMP_VERSION}" == "false" ]]; then
      SHOULD_BUMP="false"
    elif [[ "${EVENT_NAME}" == "push" && -n "${BEFORE_SHA}" && ! "${BEFORE_SHA}" =~ ^0+$ ]]; then
      PREV_VER="$(git show "${BEFORE_SHA}:Cargo.toml" 2>/dev/null | bash "${ROOT_DIR}/scripts/bump_patch_version.sh" --print - || true)"
      CURR_VER="$(bash "${ROOT_DIR}/scripts/bump_patch_version.sh" --print || true)"
      if [[ -n "${PREV_VER}" && -n "${CURR_VER}" && "${PREV_VER}" != "${CURR_VER}" ]]; then
        SHOULD_BUMP="false"
      fi
    fi

    if [[ "${SHOULD_BUMP}" == "false" ]]; then
      CAND_VER="$(bash "${ROOT_DIR}/scripts/bump_patch_version.sh" --print)"
      CAND_TAG="v${CAND_VER}"
      # Check if CAND_TAG is ALREADY published: allow ONLY idempotent confirmation of exact same commit!
      EXISTING_CHECK="$(python3 - "${PUB_JSON}" "${CAND_TAG}" "${ORIG_SHA}" <<'PY'
import json, sys
pub, tag, sha = json.loads(sys.argv[1]), sys.argv[2], sys.argv[3]
for r in pub["releases"]:
    if r["tag"] == tag:
        p = r.get("payload") or {}
        if p.get("commit") == sha or r.get("target_commitish") == sha:
            print("IDEMPOTENT")
        else:
            print("CONFLICT")
        sys.exit(0)
print("NONE")
PY
      )"
      if [[ "${EXISTING_CHECK}" == "IDEMPOTENT" ]]; then
        echo "Release ${CAND_TAG} at ${ORIG_SHA} is already published; idempotent confirmation succeeded without modifying assets."
        emit_out "should_build" "false"
        emit_out "skip_reason" "already_published_idempotent"
        exit 0
      elif [[ "${EXISTING_CHECK}" == "CONFLICT" ]]; then
        echo "Error: published tag '${CAND_TAG}' already exists for a different commit; refusing to overwrite immutable release." >&2
        exit 1
      fi
    fi

    if [[ "${SHOULD_BUMP}" == "true" ]]; then
      BUMP_MSG="$(bash "${ROOT_DIR}/scripts/bump_patch_version.sh")"
      echo "Auto-bumped version: ${BUMP_MSG}"
      APP_VERSION="$(bash "${ROOT_DIR}/scripts/bump_patch_version.sh" --print)"
      RELEASE_TAG="v${APP_VERSION}"

      # Verify new tag does not already exist in remote git tags or published releases!
      if [[ -n "$(git ls-remote --tags origin "refs/tags/${RELEASE_TAG}")" ]]; then
        echo "Error: git tag '${RELEASE_TAG}' already exists on origin; refusing duplicate tag." >&2
        exit 1
      fi
      DUP_PUB="$(python3 - "${PUB_JSON}" "${RELEASE_TAG}" <<'PY'
import json, sys
pub, tag = json.loads(sys.argv[1]), sys.argv[2]
print("YES" if any(r["tag"] == tag for r in pub["releases"]) else "NO")
PY
      )"
      if [[ "${DUP_PUB}" == "YES" ]]; then
        echo "Error: published release '${RELEASE_TAG}' already exists; refusing duplicate tag." >&2
        exit 1
      fi

      git config user.name "${GIT_AUTHOR_NAME:-github-actions[bot]}"
      git config user.email "${GIT_AUTHOR_EMAIL:-41898282+github-actions[bot]@users.noreply.github.com}"
      git add Cargo.toml
      if [[ -f Cargo.lock ]] && git ls-files --error-unmatch Cargo.lock >/dev/null 2>&1; then
        git add Cargo.lock
      fi
      git commit -m "chore(release): bump version to v${APP_VERSION} [skip ci]"

      if ! git push origin "HEAD:${PROTECTED_BRANCH}"; then
        git fetch origin "${PROTECTED_BRANCH}"
        NEW_REMOTE_SHA="$(git rev-parse "origin/${PROTECTED_BRANCH}")"
        if [[ "${NEW_REMOTE_SHA}" != "${ORIG_SHA}" ]]; then
          echo "Concurrent push landed on origin/${PROTECTED_BRANCH} (${NEW_REMOTE_SHA}); skipping superseded run."
          git reset --hard "${ORIG_SHA}" >/dev/null 2>&1 || true
          emit_out "should_build" "false"
          emit_out "skip_reason" "push_race_superseded"
          exit 0
        fi
        echo "Error: failed to push bumped commit to origin/${PROTECTED_BRANCH}." >&2
        exit 1
      fi
    else
      APP_VERSION="$(bash "${ROOT_DIR}/scripts/bump_patch_version.sh" --print)"
      RELEASE_TAG="v${APP_VERSION}"
      if [[ -n "$(git ls-remote --tags origin "refs/tags/${RELEASE_TAG}")" ]]; then
        TAG_SHA="$(git rev-list -n 1 "${RELEASE_TAG}" 2>/dev/null || true)"
        if [[ -n "${TAG_SHA}" && "${TAG_SHA}" != "${ORIG_SHA}" ]]; then
          echo "Error: existing git tag '${RELEASE_TAG}' points to ${TAG_SHA} != ${ORIG_SHA}." >&2
          exit 1
        fi
      fi
    fi

    RELEASE_SHA="$(git rev-parse HEAD)"
    SHORT_SHA="$(git rev-parse --short=12 HEAD)"
    SANITIZED_COMMIT_MSG="$(sanitize_commit_subject_text "${ORIG_COMMIT_MSG}" "${SHORT_SHA}")"
    BUILD_NUMBER="$(python3 -c 'import sys; r, h = int(sys.argv[1]), int(sys.argv[2]); print(max(r, h + 1))' "${RUN_NUMBER}" "${HIGHEST_PUB_BUILD}")"

    mkdir -p "$(dirname "${CONTEXT_OUT}")"
    python3 - "${CONTEXT_OUT}" "${PROTECTED_BRANCH}" "${APP_VERSION}" "${BUILD_NUMBER}" "${RELEASE_TAG}" "${RELEASE_SHA}" "${SHORT_SHA}" "${HIGHEST_PUB_BUILD}" "${SANITIZED_COMMIT_MSG}" <<'PY'
import datetime, json, sys
out, branch, ver, build, tag, sha, short_sha, highest_prev, msg = sys.argv[1:]
ctx = {
    "schema": 1,
    "channel": "stable",
    "protected_branch": branch,
    "version": ver,
    "build": int(build),
    "release_tag": tag,
    "commit": sha,
    "short_commit": short_sha,
    "highest_published_build_at_alloc": int(highest_prev),
    "source_commit_subject": msg,
    "allocated_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
}
with open(out, "w", encoding="utf-8") as f:
    json.dump(ctx, f, indent=2)
    f.write("\n")
PY
    emit_out "should_build" "true"
    emit_out "version" "${APP_VERSION}"
    emit_out "build_number" "${BUILD_NUMBER}"
    emit_out "tag" "${RELEASE_TAG}"
    emit_out "release_sha" "${RELEASE_SHA}"
    emit_out "short_sha" "${SHORT_SHA}"
    ;;

  stage-and-verify-draft)
    CONTEXT_PATH=""
    VERIFY_BIN=""
    DOWNLOAD_DIR=""
    DATA_DIR_ARG=()
    GH_BIN="${GH_BIN_FOR_REHEARSAL:-gh}"
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --context) CONTEXT_PATH="$2"; shift 2 ;;
        --verify-bin) VERIFY_BIN="$2"; shift 2 ;;
        --download-dir) DOWNLOAD_DIR="$2"; shift 2 ;;
        --data-dir) DATA_DIR_ARG=(--data-dir "$2"); shift 2 ;;
        --gh-bin) GH_BIN="$2"; shift 2 ;;
        *) echo "Unknown arg to stage-and-verify-draft: $1" >&2; exit 1 ;;
      esac
    done
    if [[ -z "${CONTEXT_PATH}" || -z "${VERIFY_BIN}" || -z "${DOWNLOAD_DIR}" ]]; then
      echo "Error: stage-and-verify-draft requires --context, --verify-bin, --download-dir" >&2
      exit 1
    fi

    read -r RELEASE_TAG APP_VERSION BUILD_NUMBER RELEASE_SHA SHORT_SHA DMG_PATH ENVELOPE_PATH DMG_SHA ENV_SHA < <(
      python3 - "${CONTEXT_PATH}" <<'PY'
import json, sys
c = json.load(open(sys.argv[1], encoding="utf-8"))
dmg_sha = c.get("dmg_sha256") or c["archive_sha256"]
print(
    c["release_tag"], c["version"], c["build"], c["commit"], c.get("short_commit", c["commit"][:12]),
    c["dmg_path"], c["envelope_path"], dmg_sha, c["envelope_sha256"]
)
PY
    )
    DMG_NAME="$(basename "${DMG_PATH}")"

    # Inspect whether a release (published or draft) already exists for RELEASE_TAG!
    EXISTING_STATE="none"
    if VIEW_JSON="$("${GH_BIN}" release view "${RELEASE_TAG}" --json isDraft,targetCommitish,assets 2>/dev/null)"; then
      IS_DRAFT="$(python3 -c 'import json,sys; print("true" if json.loads(sys.argv[1]).get("isDraft") else "false")' "${VIEW_JSON}")"
      if [[ "${IS_DRAFT}" == "false" ]]; then
        EXISTING_STATE="published"
      else
        EXISTING_STATE="draft"
      fi
    fi

    COMPARE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/sd-draft-cmp-XXXXXX")"
    cleanup_cmp() { rm -rf "${COMPARE_DIR}"; }
    trap cleanup_cmp EXIT

    if [[ "${EXISTING_STATE}" == "published" ]]; then
      # Already published: ONLY allow idempotent confirmation if commit + both assets match 100%!
      "${GH_BIN}" release download "${RELEASE_TAG}" --dir "${COMPARE_DIR}"
      if [[ ! -f "${COMPARE_DIR}/${DMG_NAME}" || ! -f "${COMPARE_DIR}/snaildock-release.json" ]]; then
        echo "Error: published release '${RELEASE_TAG}' is missing expected assets; refusing mutation." >&2
        exit 1
      fi
      PUB_DMG_SHA="$(sha256_file "${COMPARE_DIR}/${DMG_NAME}")"
      PUB_ENV_SHA="$(sha256_file "${COMPARE_DIR}/snaildock-release.json")"
      PUB_TARGET="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1]).get("targetCommitish", ""))' "${VIEW_JSON}")"
      if [[ "${PUB_TARGET}" == "${RELEASE_SHA}" && "${PUB_DMG_SHA}" == "${DMG_SHA}" && "${PUB_ENV_SHA}" == "${ENV_SHA}" ]]; then
        echo "[release-gate] Published release ${RELEASE_TAG} matches exact commit & asset SHA-256; idempotent confirmation succeeded."
        rm -rf "${DOWNLOAD_DIR}"
        mkdir -p "${DOWNLOAD_DIR}"
        cp "${COMPARE_DIR}/${DMG_NAME}" "${DOWNLOAD_DIR}/${DMG_NAME}"
        cp "${COMPARE_DIR}/snaildock-release.json" "${DOWNLOAD_DIR}/snaildock-release.json"
        run_candidate_scrubbed "${VERIFY_BIN}" update verify-local "${DOWNLOAD_DIR}/${DMG_NAME}" "${DOWNLOAD_DIR}/snaildock-release.json" ${DATA_DIR_ARG[@]+"${DATA_DIR_ARG[@]}"} --json
        python3 - "${CONTEXT_PATH}" <<'PY'
import json, sys
p = sys.argv[1]
c = json.load(open(p, encoding="utf-8"))
c["already_published_idempotent"] = True
with open(p, "w", encoding="utf-8") as f:
    json.dump(c, f, indent=2)
    f.write("\n")
PY
        exit 0
      fi
      echo "Error: published release '${RELEASE_TAG}' differs from candidate (target=${PUB_TARGET} vs ${RELEASE_SHA}, dmg=${PUB_DMG_SHA} vs ${DMG_SHA}, env=${PUB_ENV_SHA} vs ${ENV_SHA}); refusing to clobber immutable release!" >&2
      exit 1
    fi

    REUSE_EXISTING_DRAFT="0"
    if [[ "${EXISTING_STATE}" == "draft" ]]; then
      # R12: Compare existing draft identity & assets BEFORE mutating!
      DRAFT_TARGET="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1]).get("targetCommitish", ""))' "${VIEW_JSON}")"
      "${GH_BIN}" release download "${RELEASE_TAG}" --dir "${COMPARE_DIR}" >/dev/null 2>&1 || true
      if [[ -f "${COMPARE_DIR}/${DMG_NAME}" && -f "${COMPARE_DIR}/snaildock-release.json" ]]; then
        EX_DMG_SHA="$(sha256_file "${COMPARE_DIR}/${DMG_NAME}")"
        EX_ENV_SHA="$(sha256_file "${COMPARE_DIR}/snaildock-release.json")"
        if [[ "${DRAFT_TARGET}" == "${RELEASE_SHA}" && "${EX_DMG_SHA}" == "${DMG_SHA}" && "${EX_ENV_SHA}" == "${ENV_SHA}" ]]; then
          echo "[release-gate] Existing draft ${RELEASE_TAG} matches exact target SHA and asset digests; reusing without delete."
          REUSE_EXISTING_DRAFT="1"
          DRAFT_ACTION="reused_identical_draft"
        else
          echo "[release-gate] Existing draft ${RELEASE_TAG} differed (target=${DRAFT_TARGET} vs ${RELEASE_SHA}, dmg=${EX_DMG_SHA} vs ${DMG_SHA}, env=${EX_ENV_SHA} vs ${ENV_SHA}); replacing unpublished draft."
          "${GH_BIN}" release delete "${RELEASE_TAG}" --yes
          DRAFT_ACTION="replaced_mismatched_draft"
        fi
      else
        echo "[release-gate] Existing draft ${RELEASE_TAG} had incomplete assets; replacing unpublished draft."
        "${GH_BIN}" release delete "${RELEASE_TAG}" --yes
        DRAFT_ACTION="replaced_incomplete_draft"
      fi
    else
      DRAFT_ACTION="created_fresh_draft"
    fi

    if [[ "${REUSE_EXISTING_DRAFT}" == "0" ]]; then
      RAW_COMMIT_SUBJ="$(python3 -c 'import json,sys; c=json.load(open(sys.argv[1], encoding="utf-8")); print(c.get("commit_subject") or c.get("source_commit_subject") or "")' "${CONTEXT_PATH}")"
      COMMIT_SUBJ="$(sanitize_commit_subject_text "${RAW_COMMIT_SUBJ}" "${SHORT_SHA}")"
      NOTES="$(printf 'Automated signed & notarized macOS (Apple Silicon) release for **v%s** (build `%s`, commit `%s`).\n\n- Commit: %s\n- Install by opening `%s` and dragging `SnailDock.app` into `Applications`, or upgrade seamlessly via SnailDock unified update engine.\n- Signed release envelope: `snaildock-release.json`\n' "${APP_VERSION}" "${BUILD_NUMBER}" "${SHORT_SHA}" "${COMMIT_SUBJ}" "${DMG_NAME}")"
      "${GH_BIN}" release create "${RELEASE_TAG}" \
        "${DMG_PATH}" \
        "${ENVELOPE_PATH}" \
        --draft \
        --target "${RELEASE_SHA}" \
        --title "SnailDock v${APP_VERSION}" \
        --notes "${NOTES}"
    fi

    # Mandatory read-back of BOTH actual uploaded draft assets + cryptographic & bundle verification!
    rm -rf "${DOWNLOAD_DIR}"
    mkdir -p "${DOWNLOAD_DIR}"
    "${GH_BIN}" release download "${RELEASE_TAG}" --dir "${DOWNLOAD_DIR}"
    if [[ ! -f "${DOWNLOAD_DIR}/${DMG_NAME}" || ! -f "${DOWNLOAD_DIR}/snaildock-release.json" ]]; then
      echo "Error: draft read-back missing expected assets in ${DOWNLOAD_DIR}" >&2
      exit 1
    fi
    RB_DMG_SHA="$(sha256_file "${DOWNLOAD_DIR}/${DMG_NAME}")"
    RB_ENV_SHA="$(sha256_file "${DOWNLOAD_DIR}/snaildock-release.json")"
    if [[ "${RB_DMG_SHA}" != "${DMG_SHA}" || "${RB_ENV_SHA}" != "${ENV_SHA}" ]]; then
      echo "Error: draft read-back digest mismatch (dmg=${RB_DMG_SHA} vs ${DMG_SHA}, env=${RB_ENV_SHA} vs ${ENV_SHA})!" >&2
      exit 1
    fi
    run_candidate_scrubbed "${VERIFY_BIN}" update verify-local \
      "${DOWNLOAD_DIR}/${DMG_NAME}" \
      "${DOWNLOAD_DIR}/snaildock-release.json" \
      ${DATA_DIR_ARG[@]+"${DATA_DIR_ARG[@]}"} \
      --json

    python3 - "${CONTEXT_PATH}" "${DRAFT_ACTION}" "${RB_DMG_SHA}" "${RB_ENV_SHA}" <<'PY'
import json, sys
p, action, dmg_sha, env_sha = sys.argv[1:]
c = json.load(open(p, encoding="utf-8"))
c["draft_action"] = action
c["draft_readback_verified"] = True
c["draft_readback_dmg_sha256"] = dmg_sha
c["draft_readback_envelope_sha256"] = env_sha
with open(p, "w", encoding="utf-8") as f:
    json.dump(c, f, indent=2)
    f.write("\n")
PY
    ;;

  verify-archived-upgrade)
    CONTEXT_PATH=""
    DOWNLOAD_DIR=""
    REPORT_OUT=""
    REQUIRE_ARCHIVED="0"
    REQUIRE_FULL_UPGRADE="0"
    ALLOW_SHIM="0"
    INJECT_CAND_BOOT_FAIL="0"
    FROM_TAG=""
    VERIFY_BIN=""
    SEED_DATA_DIR=""
    GH_BIN="${GH_BIN_FOR_REHEARSAL:-gh}"
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --context) CONTEXT_PATH="$2"; shift 2 ;;
        --downloaded-dir) DOWNLOAD_DIR="$2"; shift 2 ;;
        --report-out) REPORT_OUT="$2"; shift 2 ;;
        --require-archived-old) REQUIRE_ARCHIVED="1"; shift ;;
        --require-full-upgrade) REQUIRE_FULL_UPGRADE="1"; shift ;;
        --allow-packaging-shim) ALLOW_SHIM="1"; shift ;;
        --inject-candidate-boot-failure) INJECT_CAND_BOOT_FAIL="1"; shift ;;
        --from-tag) FROM_TAG="$2"; shift 2 ;;
        --verify-bin) VERIFY_BIN="$2"; shift 2 ;;
        --seed-trust-data-dir) SEED_DATA_DIR="$2"; shift 2 ;;
        --gh-bin) GH_BIN="$2"; shift 2 ;;
        *) echo "Unknown arg to verify-archived-upgrade: $1" >&2; exit 1 ;;
      esac
    done
    if [[ -z "${CONTEXT_PATH}" || -z "${DOWNLOAD_DIR}" || -z "${REPORT_OUT}" ]]; then
      echo "Error: verify-archived-upgrade requires --context, --downloaded-dir, --report-out" >&2
      exit 1
    fi

    PUB_JSON="$(query_published_releases_json "${GH_BIN}")"
    IFS=$'\t' read -r CAND_BUILD CAND_VER CAND_TAG CAND_COMMIT CAND_TREE_SHA DMG_NAME APP_NAME CTX_APP_BUNDLE < <(
      python3 - "${CONTEXT_PATH}" <<'PY'
import json, os, sys
c = json.load(open(sys.argv[1], encoding="utf-8"))
print("\t".join([
    str(c["build"]),
    c["version"],
    c["release_tag"],
    c.get("commit", "unknown"),
    c["tree_sha256"],
    os.path.basename(c["dmg_path"]),
    c.get("app_name", "SnailDock"),
    c.get("app_bundle", ""),
]))
PY
    )

    ARCHIVED_INFO="$(python3 - "${PUB_JSON}" "${CAND_BUILD}" "${FROM_TAG}" <<'PY'
import json, sys
pub, cand_build, wanted_tag = json.loads(sys.argv[1]), int(sys.argv[2]), sys.argv[3].strip()
compat = [
    r for r in pub["releases"]
    if r.get("has_v1_envelope")
    and (r.get("payload") or {}).get("schema") == 1
    and 0 < int(r.get("build", 0)) < cand_build
]
if wanted_tag:
    compat = [r for r in compat if r.get("tag") == wanted_tag]
    if not compat:
        sys.exit(f"Error: requested --from-tag '{wanted_tag}' is not a compatible published v1 release (< build {cand_build})")
compat.sort(key=lambda r: int(r["build"]), reverse=True)
if not compat:
    print("NONE")
else:
    top = compat[0]
    p = top["payload"]
    print(f"{top['tag']}\t{top['build']}\t{p['version']}\t{p['archive_name']}\t{p['archive_sha256']}\t{p['tree_sha256']}")
PY
    )"

    if [[ "${ARCHIVED_INFO}" == "NONE" ]]; then
      if [[ "${REQUIRE_ARCHIVED}" == "1" || "${REQUIRE_FULL_UPGRADE}" == "1" ]]; then
        echo "Error: --require-archived-old/--require-full-upgrade was set, but no compatible archived v1 release was found!" >&2
        exit 1
      fi
      # Explicit first-v1-protocol bootstrap boundary (Doc 07 §14.2 & Doc 08 R12 & Doc 09 P1-06):
      # NEVER fake an upgrade test by modifying version strings or counting bootstrap as full upgrade!
      python3 - "${REPORT_OUT}" "${CONTEXT_PATH}" "${CAND_TAG}" "${CAND_VER}" "${CAND_BUILD}" "${CAND_COMMIT}" "${CAND_TREE_SHA}" <<'PY'
import datetime, json, sys
rep_path, ctx_path, c_tag, c_ver, c_b, c_commit, c_tree = sys.argv[1:]
report = {
    "mode": "bootstrap_first_v1_release",
    "full_upgrade_verified": False,
    "boot_receipt_verified": False,
    "archived_old_release_found": False,
    "one_time_manual_install_required": True,
    "manual_install_reason": "No prior published release ships unified schema-v1 snaildock-release.json.",
    "to_release": {
        "tag": c_tag,
        "version": c_ver,
        "build": int(c_b),
        "commit": c_commit,
        "tree_sha256": c_tree,
    },
    "unverifiable_scope": [
        "Pre-v1 legacy releases use retired V2 manifest/layout without snaildock-release.json or SQLite ReleaseStore.",
        "Users on legacy V2 perform a one-time manual DMG drag-to-Applications upgrade; existing ~/Library/Application Support/SnailDock user data is preserved in place.",
    ],
    "recorded_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
}
with open(rep_path, "w", encoding="utf-8") as f:
    json.dump(report, f, indent=2)
    f.write("\n")
ctx = json.load(open(ctx_path, encoding="utf-8"))
ctx["archived_upgrade_gate"] = report
with open(ctx_path, "w", encoding="utf-8") as f:
    json.dump(ctx, f, indent=2)
    f.write("\n")
PY
      echo "[release-gate] Recorded explicit first-v1 bootstrap boundary in ${REPORT_OUT}."
      exit 0
    fi

    IFS=$'\t' read -r OLD_TAG OLD_BUILD OLD_VER OLD_DMG_NAME OLD_DMG_SHA OLD_TREE_SHA <<< "${ARCHIVED_INFO}"
    echo "[release-gate] Executing isolated archived upgrade gate: ${OLD_TAG} (v${OLD_VER}, build ${OLD_BUILD}) -> ${CAND_TAG} (v${CAND_VER}, build ${CAND_BUILD})..."

    RAW_UPG_ROOT="$(mktemp -d "/tmp/sd-r12-upg-XXXXXX")"
    UPG_ROOT="$(cd "${RAW_UPG_ROOT}" && pwd -P)"
    OLD_MNT="${UPG_ROOT}/mnt-old"
    CAND_VERIFY_MNT="${UPG_ROOT}/mnt-cand-verify"
    OLD_DL="${UPG_ROOT}/old-dl"
    APPS_DIR="${UPG_ROOT}/Applications"
    DATA_DIR="${UPG_ROOT}/data"
    SOCK_PATH="${UPG_ROOT}/shell-ctl.sock"
    MUX_SOCK="${UPG_ROOT}/muxd.sock"
    CORED_SOCK="${UPG_ROOT}/cored.sock"
    HANDOFF_FILE="${UPG_ROOT}/handoff-state.json"
    HOST_META_FILE="${UPG_ROOT}/shell-host.json"
    STOP_FILE="${UPG_ROOT}/stop.flag"
    FEED_PORT_FILE="${UPG_ROOT}/feed-port.txt"
    mkdir -p "${OLD_MNT}" "${CAND_VERIFY_MNT}" "${OLD_DL}" "${APPS_DIR}" "${DATA_DIR}"
    OLD_DEV=""
    CAND_VERIFY_DEV=""
    FEED_PID=""
    HOST_LAUNCH_PID=""

    stop_isolated_runtime() {
      touch "${STOP_FILE}" >/dev/null 2>&1 || true
      if [[ -n "${FEED_PID}" ]]; then
        kill "${FEED_PID}" >/dev/null 2>&1 || true
        wait "${FEED_PID}" 2>/dev/null || true
        FEED_PID=""
      fi
      # Wait briefly for isolated Shell host to observe STOP_FILE and shut down worker cleanly.
      if [[ -f "${HOST_META_FILE}" ]]; then
        local hpid
        hpid="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("pid",0))' "${HOST_META_FILE}" 2>/dev/null || echo 0)"
        if [[ "${hpid}" -gt 1 ]]; then
          for _ in $(seq 1 30); do
            kill -0 "${hpid}" 2>/dev/null || break
            sleep 0.05
          done
          kill "${hpid}" >/dev/null 2>&1 || true
        fi
      fi
      if [[ -n "${HOST_LAUNCH_PID}" ]]; then
        kill "${HOST_LAUNCH_PID}" >/dev/null 2>&1 || true
        wait "${HOST_LAUNCH_PID}" 2>/dev/null || true
        HOST_LAUNCH_PID=""
      fi
      # Terminate only isolated muxd/cored daemons whose command line references `${UPG_ROOT}`.
      python3 - "${UPG_ROOT}" <<'PY' >/dev/null 2>&1 || true
import os, signal, subprocess, sys
root = os.path.realpath(sys.argv[1])
out = subprocess.check_output(["/bin/ps", "-axo", "pid=,command="], text=True)
for line in out.splitlines():
    parts = line.strip().split(None, 1)
    if len(parts) != 2:
        continue
    pid, cmd = int(parts[0]), parts[1]
    if pid != os.getpid() and root in cmd and any(k in cmd for k in ("snaildock-muxd", "snaildock-cored", "_isolated-shell-host")):
        try:
            os.kill(pid, signal.SIGTERM)
        except OSError:
            pass
PY
      sleep 0.1
    }

    cleanup_upg() {
      stop_isolated_runtime
      if [[ -n "${OLD_DEV}" ]]; then
        /usr/bin/hdiutil detach "${OLD_DEV}" -quiet >/dev/null 2>&1 || /usr/bin/hdiutil detach "${OLD_DEV}" -force -quiet >/dev/null 2>&1 || true
      fi
      if [[ -n "${CAND_VERIFY_DEV}" ]]; then
        /usr/bin/hdiutil detach "${CAND_VERIFY_DEV}" -quiet >/dev/null 2>&1 || /usr/bin/hdiutil detach "${CAND_VERIFY_DEV}" -force -quiet >/dev/null 2>&1 || true
      fi
      rm -rf "${UPG_ROOT}"
    }
    trap cleanup_upg EXIT

    TARGET_APP="${APPS_DIR}/${APP_NAME}.app"
    # Prove strict isolation containment BEFORE touching any archive or launching any binary (`P1-06`).
    python3 - "${UPG_ROOT}" "${TARGET_APP}" "${DATA_DIR}" "${SOCK_PATH}" "${MUX_SOCK}" "${CORED_SOCK}" "${HANDOFF_FILE}" <<'PY'
import os, pathlib, sys
root = pathlib.Path(os.path.realpath(sys.argv[1]))
if len(root.parts) < 4 or str(root) in ("/", "/Applications", "/Users", "/System", "/Library"):
    sys.exit(f"Error: unsafe UPG_ROOT {root}")
home = pathlib.Path(os.path.realpath(os.environ.get("HOME", "/Users")))
for protected in (pathlib.Path("/Applications"), home / "Applications", home / "Library"):
    try:
        protected.relative_to(root)
        sys.exit(f"Error: UPG_ROOT {root} overlaps protected path {protected}")
    except ValueError:
        pass
for raw in sys.argv[2:]:
    p = pathlib.Path(raw)
    chk = pathlib.Path(os.path.realpath(p if p.exists() else p.parent))
    try:
        chk.relative_to(root)
    except ValueError:
        sys.exit(f"Error: path {raw} ({chk}) escapes UPG_ROOT {root}")
PY

    "${GH_BIN}" release download "${OLD_TAG}" --dir "${OLD_DL}"
    if [[ ! -f "${OLD_DL}/${OLD_DMG_NAME}" || ! -f "${OLD_DL}/snaildock-release.json" ]]; then
      echo "Error: archived release ${OLD_TAG} missing DMG or snaildock-release.json" >&2
      exit 1
    fi
    if [[ ! -f "${DOWNLOAD_DIR}/${DMG_NAME}" || ! -f "${DOWNLOAD_DIR}/snaildock-release.json" ]]; then
      echo "Error: candidate download dir ${DOWNLOAD_DIR} missing ${DMG_NAME} or snaildock-release.json" >&2
      exit 1
    fi
    ACTUAL_OLD_SHA="$(sha256_file "${OLD_DL}/${OLD_DMG_NAME}")"
    if [[ "${ACTUAL_OLD_SHA}" != "${OLD_DMG_SHA}" ]]; then
      echo "Error: archived release ${OLD_TAG} DMG SHA-256 mismatch (${ACTUAL_OLD_SHA} != ${OLD_DMG_SHA})" >&2
      exit 1
    fi

    # Seed isolated dev trust root (read-only public key profile ONLY) if rehearsing in dev mode.
    if [[ -n "${SEED_DATA_DIR}" && -f "${SEED_DATA_DIR}/dev-trust/profile.json" ]]; then
      mkdir -p "${DATA_DIR}/dev-trust"
      chmod 700 "${DATA_DIR}/dev-trust"
      cp "${SEED_DATA_DIR}/dev-trust/profile.json" "${DATA_DIR}/dev-trust/profile.json"
      chmod 600 "${DATA_DIR}/dev-trust/profile.json"
    fi

    # Resolve a trusted verifier binary so we verify the archived old DMG + envelope BEFORE ever
    # executing a single instruction from `OLD_CLI` (`P1-06`).
    if [[ -z "${VERIFY_BIN}" && -n "${CTX_APP_BUNDLE}" && -x "${CTX_APP_BUNDLE}/Contents/MacOS/snaildock" ]]; then
      VERIFY_BIN="${CTX_APP_BUNDLE}/Contents/MacOS/snaildock"
    fi
    if [[ -z "${VERIFY_BIN}" || ! -x "${VERIFY_BIN}" ]]; then
      CAND_ATTACH_PLIST="$(/usr/bin/hdiutil attach "${DOWNLOAD_DIR}/${DMG_NAME}" -readonly -nobrowse -noautoopen -mountpoint "${CAND_VERIFY_MNT}" -plist)"
      CAND_VERIFY_DEV="$(python3 - "${CAND_ATTACH_PLIST}" <<'PY'
import plistlib, sys
pl = plistlib.loads(sys.argv[1].encode("utf-8"))
for ent in pl.get("system-entities", []):
    dev = ent.get("dev-entry")
    if dev:
        print(dev)
        break
PY
      )"
      VERIFY_BIN="${CAND_VERIFY_MNT}/${APP_NAME}.app/Contents/MacOS/snaildock"
    fi
    if [[ ! -x "${VERIFY_BIN}" ]]; then
      echo "Error: unable to locate trusted verifier binary (${VERIFY_BIN})" >&2
      exit 1
    fi

    OLD_VERIFY_JSON="$(run_candidate_scrubbed "${VERIFY_BIN}" update verify-local "${OLD_DL}/${OLD_DMG_NAME}" "${OLD_DL}/snaildock-release.json" --data-dir "${DATA_DIR}" --json)"
    CAND_VERIFY_JSON="$(run_candidate_scrubbed "${VERIFY_BIN}" update verify-local "${DOWNLOAD_DIR}/${DMG_NAME}" "${DOWNLOAD_DIR}/snaildock-release.json" --data-dir "${DATA_DIR}" --json)"
    if [[ -n "${CAND_VERIFY_DEV}" ]]; then
      /usr/bin/hdiutil detach "${CAND_VERIFY_DEV}" -quiet >/dev/null 2>&1 || /usr/bin/hdiutil detach "${CAND_VERIFY_DEV}" -force -quiet >/dev/null 2>&1
      CAND_VERIFY_DEV=""
    fi

    # Extract full envelope provenance (`release_id`, `commit`, `build_id`, `archive_sha256`, `tree_sha256`).
    ENV_META_JSON="$(python3 - "${OLD_DL}/snaildock-release.json" "${DOWNLOAD_DIR}/snaildock-release.json" "${OLD_VERIFY_JSON}" "${CAND_VERIFY_JSON}" "${OLD_TREE_SHA}" "${CAND_TREE_SHA}" <<'PY'
import base64, hashlib, json, sys
old_env_p, cand_env_p, old_v_raw, cand_v_raw, exp_old_tree, exp_cand_tree = sys.argv[1:]
def parse_env(path):
    env = json.load(open(path, encoding="utf-8"))
    raw = base64.b64decode(env["payload_b64"])
    pay = json.loads(raw.decode("utf-8"))
    rid = hashlib.sha256(raw).hexdigest()
    comps = (pay.get("bundle") or {}).get("components") or []
    shell_bid = next((c.get("build_id", "") for c in comps if c.get("id") == "shell"), "")
    return {
        "release_id": rid,
        "version": pay["version"],
        "build": int(pay["build"]),
        "release_tag": pay.get("release_tag", f"v{pay['version']}"),
        "commit": pay.get("commit", "unknown"),
        "channel": pay.get("channel", "stable"),
        "bundle_id": pay.get("bundle_id", ""),
        "archive_name": pay["archive"]["asset_name"],
        "archive_sha256": pay["archive"]["sha256"],
        "tree_sha256": pay["bundle"]["tree_sha256"],
        "shell_build_id": shell_bid,
        "component_ids": [c.get("id", "") for c in comps],
    }
old_m = parse_env(old_env_p)
cand_m = parse_env(cand_env_p)
old_v = json.loads(old_v_raw)
cand_v = json.loads(cand_v_raw)
if not old_v.get("ok") or old_v.get("tree_sha256") != exp_old_tree:
    sys.exit(f"Error: archived old verify-local tree mismatch: {old_v} vs {exp_old_tree}")
if not cand_v.get("ok") or cand_v.get("tree_sha256") != exp_cand_tree:
    sys.exit(f"Error: candidate verify-local tree mismatch: {cand_v} vs {exp_cand_tree}")
print(json.dumps({
    "old": old_m,
    "cand": cand_m,
    "old_verify": old_v,
    "cand_verify": cand_v,
}))
PY
    )"

    # Mount the cryptographically verified archived old DMG read-only and install into isolated `${APPS_DIR}`!
    ATTACH_PLIST="$(/usr/bin/hdiutil attach "${OLD_DL}/${OLD_DMG_NAME}" -readonly -nobrowse -noautoopen -mountpoint "${OLD_MNT}" -plist)"
    OLD_DEV="$(python3 - "${ATTACH_PLIST}" <<'PY'
import plistlib, sys
pl = plistlib.loads(sys.argv[1].encode("utf-8"))
for ent in pl.get("system-entities", []):
    dev = ent.get("dev-entry")
    if dev:
        print(dev)
        break
PY
    )"
    /usr/bin/ditto --noqtn "${OLD_MNT}/${APP_NAME}.app" "${TARGET_APP}"
    /usr/bin/hdiutil detach "${OLD_DEV}" -quiet >/dev/null 2>&1 || /usr/bin/hdiutil detach "${OLD_DEV}" -force -quiet >/dev/null 2>&1
    OLD_DEV=""

    OLD_CLI="${TARGET_APP}/Contents/MacOS/snaildock"
    # Detect whether either archive is a lightweight C packaging shim vs a genuine full Rust build!
    IS_SHIM="$(python3 - "${OLD_CLI}" "${ENV_META_JSON}" <<'PY'
import json, os, sys
cli_path, meta = sys.argv[1], json.loads(sys.argv[2])
size = os.path.getsize(cli_path)
old_bid = meta["old"].get("shell_build_id", "")
cand_bid = meta["cand"].get("shell_build_id", "")
data = open(cli_path, "rb").read()
has_stamp_slot = b"@@SNAILDOCK_EMBEDDED_RELEASE_STAMP_V1:" in data
if size < 200_000 or old_bid.startswith("rehearsal-") or cand_bid.startswith("rehearsal-") or not has_stamp_slot:
    print("1")
else:
    print("0")
PY
    )"

    if [[ "${IS_SHIM}" == "1" ]]; then
      if [[ "${ALLOW_SHIM}" != "1" || "${REQUIRE_FULL_UPGRADE}" == "1" ]]; then
        echo "Error: packaging wrapper shim detected in verify-archived-upgrade (pass --allow-packaging-shim ONLY for fast packaging rehearsals; shim runs NEVER count as full upgrade!)" >&2
        exit 1
      fi
      # Fast packaging-shim rehearsal path: run stage-only + component `--release-info` + `doctor`,
      # and explicitly label `"mode": "packaging_shim_rehearsal"`, `"full_upgrade_verified": false`!
      "${OLD_CLI}" update verify-local "${OLD_DL}/${OLD_DMG_NAME}" "${OLD_DL}/snaildock-release.json" --data-dir "${DATA_DIR}" --json >/dev/null
      "${OLD_CLI}" update verify-local "${DOWNLOAD_DIR}/${DMG_NAME}" "${DOWNLOAD_DIR}/snaildock-release.json" --data-dir "${DATA_DIR}" --json >/dev/null
      "${OLD_CLI}" update import-local "${OLD_DL}/${OLD_DMG_NAME}" "${OLD_DL}/snaildock-release.json" \
        --stage-only --data-dir "${DATA_DIR}" --shell-ctl-socket "${SOCK_PATH}" --json >/dev/null
      IMP_OUT="$("${OLD_CLI}" update import-local "${DOWNLOAD_DIR}/${DMG_NAME}" "${DOWNLOAD_DIR}/snaildock-release.json" \
        --stage-only --data-dir "${DATA_DIR}" --shell-ctl-socket "${SOCK_PATH}" --json)"
      CAND_REL_ID="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["staged_release"]["release_id"])' "${IMP_OUT}")"
      STAGED_CAND_APP="${DATA_DIR}/update/releases/${CAND_REL_ID}/${APP_NAME}.app"
      for rel_bin in \
        "Contents/MacOS/snaildock" \
        "Contents/MacOS/snaildock-hook" \
        "Contents/Helpers/SnailDockMuxd.app/Contents/MacOS/snaildock-muxd"; do
        RI="$(SNAILDOCK_DATA_DIR="${UPG_ROOT}/probe-data" "${STAGED_CAND_APP}/${rel_bin}" --release-info)"
        python3 - "${rel_bin}" "${RI}" "${CAND_VER}" "${CAND_BUILD}" <<'PY'
import json, sys
name, raw, ver, b = sys.argv[1:]
obj = json.loads(raw)
if obj.get("version") != ver or int(obj.get("build", 0)) != int(b):
    sys.exit(f"Error: staged shim component {name} --release-info mismatch: {obj}")
if not obj.get("protocols"):
    sys.exit(f"Error: staged shim component {name} reported empty protocols")
PY
      done
      DOCTOR_OUT="$("${STAGED_CAND_APP}/Contents/MacOS/snaildock" update doctor --data-dir "${DATA_DIR}" --shell-ctl-socket "${SOCK_PATH}" --json)"
      python3 - "${REPORT_OUT}" "${CONTEXT_PATH}" "${ENV_META_JSON}" "${DOCTOR_OUT}" <<'PY'
import datetime, json, sys
rep_path, ctx_path, meta_raw, doc_raw = sys.argv[1:]
meta, doc = json.loads(meta_raw), json.loads(doc_raw)
verified_list = doc.get("verified_releases") or []
if len(verified_list) < 2:
    sys.exit(f"Error: expected >=2 verified releases in shim rehearsal store, got {doc}")
report = {
    "mode": "packaging_shim_rehearsal",
    "full_upgrade_verified": False,
    "boot_receipt_verified": False,
    "archived_old_release_found": True,
    "from_release": meta["old"],
    "to_release": meta["cand"],
    "to_release_id": meta["cand"]["release_id"],
    "signature_policy": meta["cand_verify"].get("signature_policy"),
    "verified_release_count_in_store": len(verified_list),
    "high_water_build": doc.get("deployment", {}).get("high_water_build"),
    "note": "Packaging wrapper shim verified draft/archive staging only; NOT counted as full archived upgrade.",
    "recorded_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
}
with open(rep_path, "w", encoding="utf-8") as f:
    json.dump(report, f, indent=2)
    f.write("\n")
ctx = json.load(open(ctx_path, encoding="utf-8"))
ctx["archived_upgrade_gate"] = report
with open(ctx_path, "w", encoding="utf-8") as f:
    json.dump(ctx, f, indent=2)
    f.write("\n")
PY
      echo "[release-gate] Packaging shim stage rehearsal completed (${OLD_TAG} -> ${CAND_TAG}, full_upgrade_verified=false)."
      exit 0
    fi

    # Check whether the genuine archived old binary includes `_isolated-shell-host`.
    set +e
    HOST_PROBE_ERR="$("${OLD_CLI}" update _isolated-shell-host 2>&1)"
    set -e
    if [[ "${HOST_PROBE_ERR}" != *"_isolated-shell-host requires"* ]]; then
      if [[ "${REQUIRE_FULL_UPGRADE}" == "1" ]]; then
        echo "Error: archived old release ${OLD_TAG} lacks _isolated-shell-host and --require-full-upgrade was set!" >&2
        exit 1
      fi
      "${OLD_CLI}" update import-local "${OLD_DL}/${OLD_DMG_NAME}" "${OLD_DL}/snaildock-release.json" \
        --stage-only --data-dir "${DATA_DIR}" --shell-ctl-socket "${SOCK_PATH}" --json >/dev/null
      IMP_OUT="$("${OLD_CLI}" update import-local "${DOWNLOAD_DIR}/${DMG_NAME}" "${DOWNLOAD_DIR}/snaildock-release.json" \
        --stage-only --data-dir "${DATA_DIR}" --shell-ctl-socket "${SOCK_PATH}" --json)"
      DOCTOR_OUT="$("${OLD_CLI}" update doctor --data-dir "${DATA_DIR}" --shell-ctl-socket "${SOCK_PATH}" --json)"
      python3 - "${REPORT_OUT}" "${CONTEXT_PATH}" "${ENV_META_JSON}" "${DOCTOR_OUT}" <<'PY'
import datetime, json, sys
rep_path, ctx_path, meta_raw, doc_raw = sys.argv[1:]
meta, doc = json.loads(meta_raw), json.loads(doc_raw)
verified_list = doc.get("verified_releases") or []
report = {
    "mode": "archived_stage_only_verified",
    "full_upgrade_verified": False,
    "boot_receipt_verified": False,
    "archived_old_release_found": True,
    "from_release": meta["old"],
    "to_release": meta["cand"],
    "to_release_id": meta["cand"]["release_id"],
    "signature_policy": meta["cand_verify"].get("signature_policy"),
    "verified_release_count_in_store": len(verified_list),
    "high_water_build": doc.get("deployment", {}).get("high_water_build"),
    "note": "Archived binary predates _isolated-shell-host; verified local stage compatibility only (full_upgrade_verified=false).",
    "recorded_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
}
with open(rep_path, "w", encoding="utf-8") as f:
    json.dump(report, f, indent=2)
    f.write("\n")
ctx = json.load(open(ctx_path, encoding="utf-8"))
ctx["archived_upgrade_gate"] = report
with open(ctx_path, "w", encoding="utf-8") as f:
    json.dump(ctx, f, indent=2)
    f.write("\n")
PY
      echo "[release-gate] Archived stage-only verification recorded (${OLD_TAG} -> ${CAND_TAG}, full_upgrade_verified=false)."
      exit 0
    fi

    # --- Full Isolated Old-Version -> New-Version Runtime + Disk + Restart + BootReady Gate (`P1-06`) ---
    # 1. Seed a 2-window workspace + dirty Document Workbench V2 handoff envelope in `${HANDOFF_FILE}`!
    #    (When `${OLD_CLI}` boots from `${TARGET_APP}`, it imports `${TARGET_APP}` as its verified
    #    `BootstrapAnchor` LKG baseline, matching a real user's DMG-installed SnailDock.app!)
    SEED_DIGEST="$(python3 - "${HANDOFF_FILE}" <<'PY'
import hashlib, json, sys
win_payload = list(json.dumps([
    {"window_id": 1, "route": "workspace", "active_project_path": "/isolated/proj-alpha", "worktree_path": "/isolated/proj-alpha/wt-1", "is_focused": True, "matrix_scope": "project", "matrix_active_slot": 0, "sidebar_collapsed": False},
    {"window_id": 2, "route": "document", "active_project_path": "/isolated/proj-beta", "worktree_path": "/isolated/proj-beta/wt-2", "is_focused": False, "matrix_scope": "global", "matrix_active_slot": 1, "sidebar_collapsed": True},
]).encode("utf-8"))
doc_text = "# P1-06 Unsaved Long Draft\n" + ("Line with deterministic upgrade verification content.\n" * 64)
doc_digest = hashlib.sha256(doc_text.encode("utf-8")).hexdigest()
doc_payload = list(json.dumps({
    "schema_version": 2,
    "sessions": [{
        "window_id": 2,
        "canonical_path": "/isolated/proj-beta/wt-2/ARCHITECTURE.md",
        "revision": 7,
        "base_disk_size": 128,
        "base_disk_digest_hex": "a" * 64,
        "draft_digest_hex": doc_digest,
        "encoding_newline": "utf8_lf",
        "has_trailing_newline": True,
        "unsaved_content": doc_text,
        "is_dirty": True,
    }],
    "views": [{
        "window_id": 2,
        "canonical_path": "/isolated/proj-beta/wt-2/ARCHITECTURE.md",
        "view_mode": "split",
        "cursor_byte": 96,
        "selection_anchor_byte": 28,
        "scroll_anchor_byte": 64,
        "scroll_y": 144.5,
        "wrap": True,
    }],
}).encode("utf-8"))
envelope = {
    "schema_version": 1,
    "captured_at_mono_ms": 123456,
    "sections": [
        {"tag": 1, "payload": win_payload},
        {"tag": 8, "payload": doc_payload},
    ],
}
raw = json.dumps(envelope).encode("utf-8")
open(sys.argv[1], "wb").write(raw)
print(doc_digest)
PY
    )"

    # 2. Launch loopback HTTP release feed serving the verified candidate DMG + envelope (`Range` + `200` supported).
    python3 - "${DOWNLOAD_DIR}" "${DMG_NAME}" "${CAND_TAG}" "${FEED_PORT_FILE}" <<'PY' >/dev/null 2>&1 &
import http.server, json, os, socketserver, sys
dl_dir, dmg_name, cand_tag, port_file = sys.argv[1:]
dmg_path = os.path.join(dl_dir, dmg_name)
env_path = os.path.join(dl_dir, "snaildock-release.json")

class FeedHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass
    def do_GET(self):
        host = f"http://127.0.0.1:{self.server.server_address[1]}"
        if self.path.endswith("/releases/latest"):
            body = json.dumps({
                "tag_name": cand_tag,
                "draft": False,
                "prerelease": False,
                "published_at": "2026-12-27T00:00:00Z",
                "assets": [
                    {
                        "name": "snaildock-release.json",
                        "state": "uploaded",
                        "size": os.path.getsize(env_path),
                        "url": f"{host}/assets/snaildock-release.json",
                        "browser_download_url": f"{host}/assets/snaildock-release.json",
                    },
                    {
                        "name": dmg_name,
                        "state": "uploaded",
                        "size": os.path.getsize(dmg_path),
                        "url": f"{host}/assets/{dmg_name}",
                        "browser_download_url": f"{host}/assets/{dmg_name}",
                    },
                ],
            }).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        target = env_path if self.path == "/assets/snaildock-release.json" else (dmg_path if self.path == f"/assets/{dmg_name}" else None)
        if not target:
            self.send_response(404)
            self.end_headers()
            return
        total = os.path.getsize(target)
        rng = self.headers.get("Range", "")
        if rng.startswith("bytes="):
            start_s, end_s = rng[6:].split("-", 1)
            start = int(start_s) if start_s else 0
            end = int(end_s) if end_s else total - 1
            end = min(end, total - 1)
            length = max(0, end - start + 1)
            self.send_response(206)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Range", f"bytes {start}-{end}/{total}")
            self.send_header("Content-Length", str(length))
            self.end_headers()
            with open(target, "rb") as f:
                f.seek(start)
                self.wfile.write(f.read(length))
        else:
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(total))
            self.end_headers()
            with open(target, "rb") as f:
                while chunk := f.read(262144):
                    self.wfile.write(chunk)

class ThreadedServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        self.server_name = "127.0.0.1"
        self.server_port = self.server_address[1]

srv = ThreadedServer(("127.0.0.1", 0), FeedHandler)
tmp_port_file = port_file + ".tmp"
with open(tmp_port_file, "w", encoding="utf-8") as pf:
    pf.write(str(srv.server_address[1]))
os.replace(tmp_port_file, port_file)
srv.serve_forever()
PY
    FEED_PID="$!"
    for _ in $(seq 1 300); do
      [[ -s "${FEED_PORT_FILE}" ]] && break
      if ! kill -0 "${FEED_PID}" 2>/dev/null; then
        break
      fi
      sleep 0.05
    done
    FEED_PORT=""
    if [[ -s "${FEED_PORT_FILE}" ]]; then
      FEED_PORT="$(cat "${FEED_PORT_FILE}")"
    fi
    if [[ -z "${FEED_PORT}" ]]; then
      echo "Error: failed to start local loopback release feed server" >&2
      exit 1
    fi

    # 3. Boot the archived OLD Shell inside `UPG_ROOT`!
    HOST_CMD=(
      "${OLD_CLI}" update _isolated-shell-host
      --isolation-root "${UPG_ROOT}"
      --app-bundle "${TARGET_APP}"
      --data-dir "${DATA_DIR}"
      --shell-ctl-socket "${SOCK_PATH}"
      --mux-socket "${MUX_SOCK}"
      --cored-socket "${CORED_SOCK}"
      --release-api-base "http://127.0.0.1:${FEED_PORT}"
      --handoff-state-file "${HANDOFF_FILE}"
      --pid-file "${HOST_META_FILE}"
      --stop-file "${STOP_FILE}"
    )
    if [[ "${INJECT_CAND_BOOT_FAIL}" == "1" ]]; then
      HOST_CMD+=(--inject-fail-boot-build "${CAND_BUILD}")
    fi
    SNAILDOCK_DATA_DIR="${DATA_DIR}" SNAILDOCK_ISOLATION_ROOT="${UPG_ROOT}" \
      "${HOST_CMD[@]}" >"${UPG_ROOT}/initial-host.log" 2>&1 &
    HOST_LAUNCH_PID="$!"

    OLD_STATUS_JSON=""
    for _ in $(seq 1 400); do
      if [[ -S "${SOCK_PATH}" && -s "${HOST_META_FILE}" ]]; then
        if OLD_STATUS_JSON="$("${OLD_CLI}" update status --data-dir "${DATA_DIR}" --shell-ctl-socket "${SOCK_PATH}" --json 2>/dev/null)"; then
          break
        fi
      fi
      if ! kill -0 "${HOST_LAUNCH_PID}" 2>/dev/null; then
        break
      fi
      sleep 0.1
    done
    if [[ -z "${OLD_STATUS_JSON}" ]]; then
      echo "Error: archived old Shell host failed to become ready on ${SOCK_PATH}:" >&2
      cat "${UPG_ROOT}/initial-host.log" >&2 || true
      cat "${DATA_DIR}/logs/isolated-shell-host.log" >&2 || true
      cat "${DATA_DIR}/logs/ui-worker.log" >&2 || true
      exit 1
    fi
    cp "${HOST_META_FILE}" "${UPG_ROOT}/shell-host-before.json"

    # 4. Drive the archived old Shell's real update commands (`check` -> `prepare` -> `apply` -> `restart-shell`)!
    set +e
    CHECK_JSON="$("${OLD_CLI}" update check --data-dir "${DATA_DIR}" --shell-ctl-socket "${SOCK_PATH}" --json)"
    CHECK_RC=$?
    set -e
    if [[ "${CHECK_RC}" -ne 0 ]]; then
      echo "Error: archived old Shell 'update check' failed (${CHECK_RC}): ${CHECK_JSON}" >&2
      exit 1
    fi
    set +e
    PREP_JSON="$("${OLD_CLI}" update prepare --wait --wait-timeout-secs 90 --data-dir "${DATA_DIR}" --shell-ctl-socket "${SOCK_PATH}" --json)"
    PREP_RC=$?
    set -e
    if [[ "${PREP_RC}" -ne 0 ]]; then
      echo "Error: archived old Shell 'update prepare' failed (${PREP_RC}): ${PREP_JSON}" >&2
      exit 1
    fi

    set +e
    APPLY_JSON="$("${OLD_CLI}" update apply --wait --wait-timeout-secs 90 --data-dir "${DATA_DIR}" --shell-ctl-socket "${SOCK_PATH}" --json)"
    APPLY_RC=$?
    set -e
    if [[ "${APPLY_RC}" -ne 0 && "${APPLY_RC}" -ne 2 ]]; then
      echo "Error: archived old Shell 'update apply' failed (${APPLY_RC}): ${APPLY_JSON}" >&2
      exit 1
    fi
    APPLY_PHASE="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1]).get("phase",""))' "${APPLY_JSON}")"

    RESTART_JSON="{}"
    RESTART_RC=0
    NEED_HOST_RESTART="0"
    if [[ "${APPLY_PHASE}" == "awaiting_shell_restart" ]]; then
      NEED_HOST_RESTART="1"
    elif [[ -f "${HOST_META_FILE}" ]]; then
      CUR_BUILD_NOW="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("build",0))' "${HOST_META_FILE}" 2>/dev/null || echo 0)"
      if [[ "${CUR_BUILD_NOW}" != "${CAND_BUILD}" ]]; then
        NEED_HOST_RESTART="1"
      fi
    fi
    if [[ "${NEED_HOST_RESTART}" == "1" ]]; then
      set +e
      RESTART_JSON="$("${OLD_CLI}" update restart-shell --wait --wait-timeout-secs 60 --data-dir "${DATA_DIR}" --shell-ctl-socket "${SOCK_PATH}" --json)"
      RESTART_RC=$?
      set -e
    fi

    # Wait for post-restart Shell host (`CAND_BUILD` on success, or rolled-back `OLD_BUILD` on boot failure) to settle.
    POST_STATUS_JSON=""
    OLD_HOST_PID="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["pid"])' "${UPG_ROOT}/shell-host-before.json")"
    for _ in $(seq 1 450); do
      if [[ -S "${SOCK_PATH}" && -s "${HOST_META_FILE}" ]]; then
        CUR_HOST_PID="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("pid",0))' "${HOST_META_FILE}" 2>/dev/null || echo 0)"
        if [[ "${NEED_HOST_RESTART}" != "1" || "${CUR_HOST_PID}" != "${OLD_HOST_PID}" ]]; then
          if POST_STATUS_JSON="$("${TARGET_APP}/Contents/MacOS/snaildock" update status --data-dir "${DATA_DIR}" --shell-ctl-socket "${SOCK_PATH}" --json 2>/dev/null)"; then
            break
          fi
        fi
      fi
      sleep 0.1
    done
    if [[ -z "${POST_STATUS_JSON}" ]]; then
      echo "Error: post-upgrade Shell host did not come online on ${SOCK_PATH}" >&2
      cat "${DATA_DIR}/logs/isolated-shell-host.log" >&2 || true
      exit 1
    fi
    POST_DOCTOR_JSON="$("${TARGET_APP}/Contents/MacOS/snaildock" update doctor --data-dir "${DATA_DIR}" --shell-ctl-socket "${SOCK_PATH}" --json)"

    # Verify installed `${TARGET_APP}` component `--release-info` outputs after disk swap / rollback.
    COMP_INFO_FILE="${UPG_ROOT}/installed-components-info.json"
    python3 - "${TARGET_APP}" "${UPG_ROOT}/probe-data" "${COMP_INFO_FILE}" <<'PY'
import json, os, subprocess, sys
app, probe_data, out_file = sys.argv[1:]
env = dict(os.environ, SNAILDOCK_DATA_DIR=probe_data)
env.pop("SNAILDOCK_ISOLATED_HEADLESS_WORKER", None)
bins = [
    "Contents/MacOS/snaildock",
    "Contents/MacOS/snaildock-hook",
    "Contents/Helpers/SnailDockMuxd.app/Contents/MacOS/snaildock-muxd",
]
for opt_rel in (
    "Contents/Helpers/snaildock-ui-worker",
    "Contents/Helpers/SnailDockCored.app/Contents/MacOS/snaildock-cored",
):
    if os.path.isfile(os.path.join(app, opt_rel)):
        bins.append(opt_rel)
res = {}
for rel in bins:
    raw = subprocess.check_output([os.path.join(app, rel), "--release-info"], env=env, text=True)
    res[rel] = json.loads(raw)
open(out_file, "w", encoding="utf-8").write(json.dumps(res))
PY

    set +e
    python3 - \
      "${REPORT_OUT}" \
      "${CONTEXT_PATH}" \
      "${UPG_ROOT}" \
      "${TARGET_APP}" \
      "${DATA_DIR}" \
      "${ENV_META_JSON}" \
      "${OLD_STATUS_JSON}" \
      "${CHECK_JSON}" \
      "${PREP_JSON}" \
      "${APPLY_JSON}" \
      "${RESTART_JSON}" \
      "${RESTART_RC}" \
      "${POST_STATUS_JSON}" \
      "${POST_DOCTOR_JSON}" \
      "${UPG_ROOT}/shell-host-before.json" \
      "${HOST_META_FILE}" \
      "${HANDOFF_FILE}" \
      "${SEED_DIGEST}" \
      "${COMP_INFO_FILE}" <<'PY'
import datetime, json, os, pathlib, sqlite3, sys

(
    rep_path,
    ctx_path,
    upg_root,
    target_app,
    data_dir,
    meta_raw,
    old_status_raw,
    check_raw,
    prep_raw,
    apply_raw,
    restart_raw,
    restart_rc_s,
    post_status_raw,
    post_doc_raw,
    host_before_p,
    host_after_p,
    handoff_p,
    expected_doc_digest,
    comp_info_p,
) = sys.argv[1:]

restart_rc = int(restart_rc_s)
real_root = pathlib.Path(os.path.realpath(upg_root))
real_target = pathlib.Path(os.path.realpath(target_app))
real_data = pathlib.Path(os.path.realpath(data_dir))
real_target.relative_to(real_root)
real_data.relative_to(real_root)

meta = json.loads(meta_raw)
old_m, cand_m = meta["old"], meta["cand"]
old_status = json.loads(old_status_raw)
check_j = json.loads(check_raw)
prep_j = json.loads(prep_raw)
apply_j = json.loads(apply_raw)
restart_j = json.loads(restart_raw) if restart_raw.strip() else {}
post_status = json.loads(post_status_raw)
post_doc = json.loads(post_doc_raw)
host_before = json.loads(open(host_before_p, encoding="utf-8").read())
host_after = json.loads(open(host_after_p, encoding="utf-8").read())
comp_infos = json.loads(open(comp_info_p, encoding="utf-8").read())

before_exe = pathlib.Path(os.path.realpath(host_before["exe"]))
after_exe = pathlib.Path(os.path.realpath(host_after["exe"]))
before_exe.relative_to(real_target)
after_exe.relative_to(real_target)

apps_parent = real_target.parent
hidden_siblings = sorted(
    n for n in os.listdir(apps_parent)
    if n.startswith(".") and (".backup-" in n or ".install-" in n or ".superseded-" in n or ".failed-rollback-" in n)
)

db = sqlite3.connect(os.path.join(data_dir, "update/state.db"))
db.row_factory = sqlite3.Row
dep = dict(db.execute("SELECT * FROM deployment WHERE id = 1").fetchone())
attempts = [dict(r) for r in db.execute("SELECT tx_id, operation, phase, status, error_code, error_context FROM attempts ORDER BY created_at ASC, rowid ASC").fetchall()]
receipts = [dict(r) for r in db.execute("SELECT tx_id, release_id, tree_sha256, bundle_path, shell_pid, verified_at FROM boot_receipts ORDER BY verified_at ASC").fetchall()]
rec_states = [dict(r) for r in db.execute("SELECT tx_id, rollback_attempts, relaunch_attempts, last_error FROM install_recovery_state").fetchall()]

inst_ident = json.loads(dep["installed_bundle_identity_json"]) if dep.get("installed_bundle_identity_json") else {}
cur_set = json.loads(dep["current_runtime_set_json"]) if dep.get("current_runtime_set_json") else {}
lkg_set = json.loads(dep["last_known_good_set_json"]) if dep.get("last_known_good_set_json") else {}

check_tx = check_j.get("tx_id")
prep_tx = prep_j.get("tx_id")
apply_tx = apply_j.get("tx_id")
restart_tx = restart_j.get("tx_id")
cand_rid = cand_m["release_id"]
old_rid = old_m["release_id"]

cand_receipts = [
    r for r in receipts
    if r["release_id"] == cand_rid
    and r["tree_sha256"] == cand_m["tree_sha256"]
    and os.path.realpath(r["bundle_path"]) == str(real_target)
]
rolled_back = any(int(r["rollback_attempts"]) >= 1 for r in rec_states) and inst_ident.get("tree_sha256") == old_m["tree_sha256"]

def write_both(rep_obj):
    with open(rep_path, "w", encoding="utf-8") as f:
        json.dump(rep_obj, f, indent=2)
        f.write("\n")
    ctx = json.load(open(ctx_path, encoding="utf-8"))
    ctx["archived_upgrade_gate"] = rep_obj
    with open(ctx_path, "w", encoding="utf-8") as f:
        json.dump(ctx, f, indent=2)
        f.write("\n")

tx_summary = {
    "check_tx_id": check_tx,
    "prepare_tx_id": prep_tx,
    "apply_tx_id": apply_tx,
    "restart_tx_id": restart_tx,
    "boot_receipt_tx_ids": [r["tx_id"] for r in cand_receipts],
}

if rolled_back and not cand_receipts:
    if int(host_after.get("build", 0)) != int(old_m["build"]):
        sys.exit(f"Error: rollback restored tree {old_m['tree_sha256']} but running host build is {host_after}")
    if hidden_siblings:
        sys.exit(f"Error: leftover install/backup artifacts after LKG rollback: {hidden_siblings}")
    report = {
        "mode": "candidate_boot_failed_rolled_back_to_lkg",
        "full_upgrade_verified": False,
        "boot_receipt_verified": False,
        "rolled_back_to_lkg": True,
        "isolation_containment_verified": True,
        "archived_old_release_found": True,
        "from_release": old_m,
        "to_release": cand_m,
        "to_release_id": cand_rid,
        "restored_lkg_build": int(host_after["build"]),
        "restored_lkg_tree_sha256": inst_ident.get("tree_sha256"),
        "transactions": tx_summary,
        "rollback_records": rec_states,
        "backup_dirs_remaining": len(hidden_siblings),
        "signature_policy": meta["cand_verify"].get("signature_policy"),
        "recorded_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
    }
    write_both(report)
    sys.stderr.write(f"Error: candidate {cand_m['release_tag']} (build {cand_m['build']}) failed BootReady and rolled back to LKG {old_m['release_tag']} (build {old_m['build']}); blocking release!\n")
    sys.exit(2)

# Strict assertions for `full_archived_upgrade_boot_verified`!
if restart_rc != 0:
    sys.exit(f"Error: restart-shell exited non-zero ({restart_rc}): {restart_j}")
if (check_j.get("available_release") or {}).get("release_id") != cand_rid:
    sys.exit(f"Error: old Shell check did not discover candidate {cand_rid}: {check_j}")
if (prep_j.get("staged_release") or {}).get("release_id") != cand_rid:
    sys.exit(f"Error: old Shell prepare did not stage candidate {cand_rid}: {prep_j}")
if not cand_receipts or apply_tx not in [r["tx_id"] for r in cand_receipts]:
    sys.exit(f"Error: missing verified BootReceipt for apply_tx={apply_tx} / cand={cand_rid}; receipts={receipts}")
if restart_tx and restart_tx not in [r["tx_id"] for r in cand_receipts]:
    sys.exit(f"Error: missing verified BootReceipt for linked restart_tx={restart_tx}; receipts={receipts}")
if dep.get("pending_install_json") is not None:
    sys.exit(f"Error: pending_install_json did not converge to NULL after BootReady")
if hidden_siblings:
    sys.exit(f"Error: backup/staging sibling dirs remained after BootReady: {hidden_siblings}")
if inst_ident.get("tree_sha256") != cand_m["tree_sha256"] or inst_ident.get("release_id") != cand_rid:
    sys.exit(f"Error: installed_bundle_identity mismatch: {inst_ident} vs expected {cand_m}")
cand_comp_ids = set(cand_m.get("component_ids") or ["shell", "muxd", "hook"])
expected_role_keys = ["shell_release", "muxd_release", "hook_release"]
if "ui_worker" in cand_comp_ids:
    expected_role_keys.append("worker_release")
if "cored" in cand_comp_ids:
    expected_role_keys.append("cored_release")
for role_key in expected_role_keys:
    if cur_set.get(role_key) != cand_rid:
        sys.exit(f"Error: current_runtime_set[{role_key}] != {cand_rid}: {cur_set}")
    if lkg_set.get(role_key) != cand_rid:
        sys.exit(f"Error: last_known_good_set[{role_key}] != {cand_rid}: {lkg_set}")
if int(host_before.get("build", 0)) != int(old_m["build"]) or int(host_after.get("build", 0)) != int(cand_m["build"]):
    sys.exit(f"Error: host build transition mismatch: before={host_before} after={host_after}")
if not host_after.get("boot_ready_confirmed") or not host_after.get("window_and_drafts_restored"):
    sys.exit(f"Error: upgraded Shell host did not confirm boot_ready + window/draft restore: {host_after}")

for rel_bin, info in comp_infos.items():
    if info.get("version") != cand_m["version"] or int(info.get("build", 0)) != int(cand_m["build"]):
        sys.exit(f"Error: installed component {rel_bin} --release-info mismatch: {info} vs {cand_m}")
    if not info.get("protocols"):
        sys.exit(f"Error: installed component {rel_bin} reported empty protocols: {info}")

def role_map(st):
    return {c["role"]: c for c in (st.get("runtime_components") or [])}
before_roles = role_map(old_status)
after_roles = role_map(post_status)
old_mux = before_roles.get("muxd") or {}
new_mux = after_roles.get("muxd") or {}
old_cored = before_roles.get("cored") or {}
new_cored = after_roles.get("cored") or {}
if not old_mux.get("pid") or old_mux.get("pid") != new_mux.get("pid"):
    sys.exit(f"Error: isolated muxd PID was not preserved across upgrade: before={old_mux} after={new_mux}")
if "ui_worker" in cand_comp_ids:
    if int(new_mux.get("exec_generation", 0)) <= int(old_mux.get("exec_generation", 0)):
        sys.exit(f"Error: isolated muxd exec_generation did not advance: before={old_mux} after={new_mux}")
else:
    if int(new_mux.get("exec_generation", 0)) < int(old_mux.get("exec_generation", 0)):
        sys.exit(f"Error: isolated muxd exec_generation regressed: before={old_mux} after={new_mux}")
if "cored" in after_roles and "cored" in before_roles:
    if int(new_cored.get("writer_epoch", 0)) <= int(old_cored.get("writer_epoch", 0)):
        sys.exit(f"Error: isolated cored writer_epoch did not advance: before={old_cored} after={new_cored}")

restored_marker = pathlib.Path(handoff_p).with_suffix(".restored.json")
if not restored_marker.is_file():
    sys.exit(f"Error: missing restored handoff proof at {restored_marker}")
restored = json.loads(restored_marker.read_text(encoding="utf-8"))
if int(restored.get("worker_build", 0)) != int(cand_m["build"]) or restored.get("worker_version") != cand_m["version"]:
    sys.exit(f"Error: handoff was not restored by candidate UI Worker build {cand_m['build']}: {restored}")
secs = {int(s["tag"]): bytes(s["payload"]).decode("utf-8") for s in (restored.get("envelope") or {}).get("sections", [])}
wins_restored = json.loads(secs.get(1, "[]"))
docs_restored = json.loads(secs.get(8, "{}"))
if len(wins_restored) != 2 or (docs_restored.get("sessions") or [{}])[0].get("draft_digest_hex") != expected_doc_digest:
    sys.exit(f"Error: 2-window layout or dirty long document draft digest mismatch after upgrade: wins={len(wins_restored)}")

verified_list = post_doc.get("verified_releases") or []
has_baseline_anchor = bool((post_doc.get("deployment") or {}).get("bootstrap_anchor")) or len(verified_list) >= 2
if len(verified_list) < 1 or not has_baseline_anchor:
    sys.exit(f"Error: expected verified candidate release + baseline provenance in store, got {post_doc}")

report = {
    "mode": "full_archived_upgrade_boot_verified",
    "full_upgrade_verified": True,
    "boot_receipt_verified": True,
    "isolation_containment_verified": True,
    "archived_old_release_found": True,
    "from_release": old_m,
    "to_release": cand_m,
    "to_release_id": cand_rid,
    "transactions": tx_summary,
    "runtime_verification": {
        "old_shell_pid": host_before["pid"],
        "new_shell_pid": host_after["pid"],
        "muxd_pid_preserved": new_mux["pid"],
        "muxd_exec_generation_before": old_mux.get("exec_generation"),
        "muxd_exec_generation_after": new_mux.get("exec_generation"),
        "cored_writer_epoch_before": old_cored.get("writer_epoch"),
        "cored_writer_epoch_after": new_cored.get("writer_epoch"),
        "restored_windows": len(wins_restored),
        "restored_dirty_draft_sha256": expected_doc_digest,
        "restored_on_worker_build": int(restored["worker_build"]),
        "backup_dirs_remaining": len(hidden_siblings),
    },
    "signature_policy": meta["cand_verify"].get("signature_policy"),
    "notarization_status": meta["cand_verify"].get("notarization_status"),
    "verified_release_count_in_store": len(verified_list),
    "high_water_build": post_doc.get("deployment", {}).get("high_water_build"),
    "recorded_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
}
write_both(report)
PY
    VERIFY_RC=$?
    set -e
    if [[ "${VERIFY_RC}" -ne 0 ]]; then
      exit "${VERIFY_RC}"
    fi
    echo "[release-gate] Full isolated archived upgrade + BootReady gate PASSED (${OLD_TAG} b${OLD_BUILD} -> ${CAND_TAG} b${CAND_BUILD})."
    ;;

  publish-atomic)
    CONTEXT_PATH=""
    GH_BIN="${GH_BIN_FOR_REHEARSAL:-gh}"
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --context) CONTEXT_PATH="$2"; shift 2 ;;
        --gh-bin) GH_BIN="$2"; shift 2 ;;
        *) echo "Unknown arg to publish-atomic: $1" >&2; exit 1 ;;
      esac
    done
    if [[ -z "${CONTEXT_PATH}" ]]; then
      echo "Error: publish-atomic requires --context" >&2
      exit 1
    fi

    read -r PROTECTED_BRANCH RELEASE_TAG RELEASE_SHA BUILD_NUMBER ALREADY_IDEMPOTENT READBACK_OK < <(
      python3 - "${CONTEXT_PATH}" <<'PY'
import json, sys
c = json.load(open(sys.argv[1], encoding="utf-8"))
print(
    c.get("protected_branch", "main"),
    c["release_tag"],
    c["commit"],
    c["build"],
    "1" if c.get("already_published_idempotent") else "0",
    "1" if c.get("draft_readback_verified") else "0",
)
PY
    )

    if [[ "${ALREADY_IDEMPOTENT}" == "1" ]]; then
      echo "[release-gate] ${RELEASE_TAG} already published and idempotently confirmed; skipping edit."
      exit 0
    fi
    if [[ "${READBACK_OK}" != "1" ]]; then
      echo "Error: refusing to publish ${RELEASE_TAG} without draft_readback_verified=true!" >&2
      exit 1
    fi

    # Pre-publish re-check of protected branch, exact bumped SHA ancestry, tag state, and highest published build!
    git fetch origin "${PROTECTED_BRANCH}" --tags
    if ! git merge-base --is-ancestor "${RELEASE_SHA}" "origin/${PROTECTED_BRANCH}"; then
      echo "Error: release commit ${RELEASE_SHA} is NOT an ancestor of origin/${PROTECTED_BRANCH}; refusing to publish!" >&2
      exit 1
    fi

    PUB_JSON="$(query_published_releases_json "${GH_BIN}")"
    LIVE_HIGHEST_BUILD="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["highest_build"])' "${PUB_JSON}")"
    if [[ "${BUILD_NUMBER}" -le "${LIVE_HIGHEST_BUILD}" ]]; then
      echo "Error: delayed/stale release job detected (candidate build ${BUILD_NUMBER} <= live published build ${LIVE_HIGHEST_BUILD}); refusing to overwrite latest!" >&2
      exit 1
    fi

    # Confirm draft still targets exact RELEASE_SHA and is still a draft before flipping `--draft=false --latest`.
    VIEW_JSON="$("${GH_BIN}" release view "${RELEASE_TAG}" --json isDraft,targetCommitish)"
    python3 - "${VIEW_JSON}" "${RELEASE_SHA}" "${RELEASE_TAG}" <<'PY'
import json, sys
v, exp_sha, tag = json.loads(sys.argv[1]), sys.argv[2], sys.argv[3]
if not v.get("isDraft"):
    sys.exit(f"Error: expected {tag} to be a draft prior to atomic publish, got isDraft=false")
if v.get("targetCommitish") != exp_sha:
    sys.exit(f"Error: draft {tag} targetCommitish '{v.get('targetCommitish')}' != '{exp_sha}'")
PY

    "${GH_BIN}" release edit "${RELEASE_TAG}" --draft=false --latest
    echo "[release-gate] Published ${RELEASE_TAG} (build ${BUILD_NUMBER}, commit ${RELEASE_SHA}) as latest."
    ;;

  export-public-release-audit)
    CONTEXT_PATH=""
    UPGRADE_REPORT_PATH=""
    NOTARY_DIR=""
    EXPORT_MODE="public-audit"
    OUTCOME_HINT="auto"
    OUT_DIR=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --context) CONTEXT_PATH="$2"; shift 2 ;;
        --upgrade-report) UPGRADE_REPORT_PATH="$2"; shift 2 ;;
        --notary-dir) NOTARY_DIR="$2"; shift 2 ;;
        --mode) EXPORT_MODE="$2"; shift 2 ;;
        --outcome) OUTCOME_HINT="$2"; shift 2 ;;
        --out-dir) OUT_DIR="$2"; shift 2 ;;
        *) echo "Unknown arg to export-public-release-audit: $1" >&2; exit 1 ;;
      esac
    done
    if [[ -z "${OUT_DIR}" ]]; then
      echo "Error: export-public-release-audit requires --out-dir" >&2
      exit 1
    fi
    if [[ "${EXPORT_MODE}" != "handoff" && "${EXPORT_MODE}" != "public-audit" ]]; then
      echo "Error: --mode must be 'handoff' or 'public-audit' (got '${EXPORT_MODE}')" >&2
      exit 1
    fi
    RAW_SUBJ=""
    SHORT_FALLBACK="unknown"
    if [[ -n "${CONTEXT_PATH}" && -f "${CONTEXT_PATH}" ]]; then
      RAW_SUBJ="$(python3 -c 'import json,sys; c=json.load(open(sys.argv[1], encoding="utf-8")); print(c.get("commit_subject") or c.get("source_commit_subject") or "")' "${CONTEXT_PATH}" 2>/dev/null || true)"
      SHORT_FALLBACK="$(python3 -c 'import json,sys; c=json.load(open(sys.argv[1], encoding="utf-8")); print(c.get("short_commit") or str(c.get("commit","unknown"))[:12])' "${CONTEXT_PATH}" 2>/dev/null || echo "unknown")"
    fi
    CLEAN_SUBJ="$(sanitize_commit_subject_text "${RAW_SUBJ}" "${SHORT_FALLBACK}")"

    mkdir -p "${OUT_DIR}"
    python3 - "${CONTEXT_PATH}" "${UPGRADE_REPORT_PATH}" "${NOTARY_DIR}" "${EXPORT_MODE}" "${OUTCOME_HINT}" "${CLEAN_SUBJ}" "${OUT_DIR}" <<'PY'
import datetime, json, os, pathlib, re, sys

ctx_p, upg_p, notary_dir, mode, outcome_hint, clean_subj, out_dir_s = sys.argv[1:]
out_dir = pathlib.Path(out_dir_s)

ctx = {}
if ctx_p and os.path.isfile(ctx_p):
    ctx = json.load(open(ctx_p, encoding="utf-8"))

upg = None
if upg_p and os.path.isfile(upg_p):
    upg = json.load(open(upg_p, encoding="utf-8"))
elif isinstance(ctx.get("archived_upgrade_gate"), dict):
    upg = ctx["archived_upgrade_gate"]

# Collect strictly whitelisted notarization status summary (NEVER expose raw submission_id or notary logs).
notary_statuses = {}
if isinstance(ctx.get("notary_submissions"), dict):
    for k in ("app", "dmg"):
        rec = ctx["notary_submissions"].get(k)
        if isinstance(rec, dict) and rec.get("status"):
            notary_statuses[k] = str(rec["status"])
elif isinstance(ctx.get("notarization"), dict):
    for k in ("app", "dmg"):
        st = ctx["notarization"].get(f"{k}_status")
        if st:
            notary_statuses[k] = str(st)

if notary_dir and os.path.isdir(notary_dir):
    for k in ("app", "dmg"):
        np = os.path.join(notary_dir, f"notary_submission_{k}.json")
        if os.path.isfile(np):
            try:
                rec = json.load(open(np, encoding="utf-8"))
                if rec.get("status"):
                    notary_statuses[k] = str(rec["status"])
            except Exception:
                notary_statuses[k] = "UnreadableState"

archive_name = ctx.get("archive_name") or ""
if not archive_name and ctx.get("dmg_path"):
    archive_name = os.path.basename(str(ctx["dmg_path"]))

archive_sha = ctx.get("archive_sha256") or ctx.get("dmg_sha256") or None
commit_full = str(ctx.get("commit") or "")
short_commit = str(ctx.get("short_commit") or (commit_full[:12] if commit_full else ""))

def whitelist_release_endpoint(ep):
    if not isinstance(ep, dict):
        return None
    tag = ep.get("release_tag") or ep.get("tag")
    out = {}
    if tag is not None:
        out["release_tag"] = str(tag)
    if ep.get("version") is not None:
        out["version"] = str(ep["version"])
    if ep.get("build") is not None:
        out["build"] = int(ep["build"])
    if ep.get("release_id") is not None:
        out["release_id"] = str(ep["release_id"])
    if ep.get("archive_sha256") is not None:
        out["archive_sha256"] = str(ep["archive_sha256"])
    if ep.get("tree_sha256") is not None:
        out["tree_sha256"] = str(ep["tree_sha256"])
    return out

upg_summary = None
if isinstance(upg, dict):
    upg_summary = {
        "mode": str(upg.get("mode", "unknown")),
        "full_upgrade_verified": bool(upg.get("full_upgrade_verified", False)),
        "boot_receipt_verified": bool(upg.get("boot_receipt_verified", False)),
        "rolled_back_to_lkg": bool(upg.get("rolled_back_to_lkg", False)),
        "isolation_containment_verified": bool(upg.get("isolation_containment_verified", False)),
        "archived_old_release_found": bool(upg.get("archived_old_release_found", False)),
        "one_time_manual_install_required": bool(upg.get("one_time_manual_install_required", False)),
        "signature_policy": upg.get("signature_policy"),
        "notarization_status": upg.get("notarization_status"),
        "verified_release_count_in_store": (
            int(upg["verified_release_count_in_store"])
            if upg.get("verified_release_count_in_store") is not None
            else None
        ),
        "high_water_build": (
            int(upg["high_water_build"])
            if upg.get("high_water_build") is not None
            else None
        ),
        "from_release": whitelist_release_endpoint(upg.get("from_release")),
        "to_release": whitelist_release_endpoint(upg.get("to_release")),
    }

if outcome_hint in ("succeeded", "failed"):
    outcome = outcome_hint
else:
    if mode == "handoff":
        outcome = "succeeded" if bool(ctx.get("envelope_signed")) else "failed"
    else:
        upg_failed = isinstance(upg, dict) and bool(upg.get("rolled_back_to_lkg"))
        draft_ok = bool(ctx.get("draft_readback_verified")) or bool(ctx.get("already_published_idempotent"))
        outcome = "succeeded" if (bool(ctx.get("envelope_signed")) and draft_ok and not upg_failed) else "failed"

doc = {
    "schema": 1,
    "audit_kind": "release_handoff_v1" if mode == "handoff" else "public_release_audit_v1",
    "outcome": outcome,
    "channel": str(ctx.get("channel") or "stable"),
    "protected_branch": str(ctx.get("protected_branch") or "main"),
    "version": str(ctx.get("version") or ""),
    "build": int(ctx["build"]) if ctx.get("build") is not None else 0,
    "release_tag": str(ctx.get("release_tag") or ""),
    "commit": commit_full,
    "short_commit": short_commit,
    "commit_subject": clean_subj,
    "bundle_id": str(ctx.get("bundle_id") or "com.isnailbook.snaildock"),
    "arch": str(ctx.get("arch") or "arm64"),
    "min_macos": str(ctx.get("min_macos") or "13.0"),
    "archive_name": archive_name,
    "archive_size": int(ctx["archive_size"]) if ctx.get("archive_size") is not None else None,
    "archive_sha256": archive_sha,
    "envelope_signed": bool(ctx.get("envelope_signed", False)),
    "envelope_sha256": ctx.get("envelope_sha256"),
    "release_id": ctx.get("release_id"),
    "tree_sha256": ctx.get("tree_sha256"),
    "draft_action": ctx.get("draft_action"),
    "draft_readback_verified": bool(ctx.get("draft_readback_verified", False)),
    "already_published_idempotent": bool(ctx.get("already_published_idempotent", False)),
    "notarization": {
        "required": bool(ctx.get("notarize", ctx.get("channel") == "stable")),
        "app_status": notary_statuses.get("app", "NotRecorded"),
        "dmg_status": notary_statuses.get("dmg", "NotRecorded"),
    },
    "upgrade_gate": upg_summary,
    "exported_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
}

# Fail-closed post-export whitelist & sensitive-pattern self-audit (Doc 10 S07).
ALLOWED_TOP_KEYS = {
    "schema", "audit_kind", "outcome", "channel", "protected_branch",
    "version", "build", "release_tag", "commit", "short_commit", "commit_subject",
    "bundle_id", "arch", "min_macos", "archive_name", "archive_size", "archive_sha256",
    "envelope_signed", "envelope_sha256", "release_id", "tree_sha256",
    "draft_action", "draft_readback_verified", "already_published_idempotent",
    "notarization", "upgrade_gate", "exported_at",
}
ALLOWED_NOTARY_KEYS = {"required", "app_status", "dmg_status"}
ALLOWED_UPG_KEYS = {
    "mode", "full_upgrade_verified", "boot_receipt_verified", "rolled_back_to_lkg",
    "isolation_containment_verified", "archived_old_release_found",
    "one_time_manual_install_required", "signature_policy", "notarization_status",
    "verified_release_count_in_store", "high_water_build", "from_release", "to_release",
}
ALLOWED_EP_KEYS = {"release_tag", "version", "build", "release_id", "archive_sha256", "tree_sha256"}

if set(doc.keys()) != ALLOWED_TOP_KEYS:
    sys.exit(f"Error: public audit top-level key whitelist violation: {set(doc.keys()) ^ ALLOWED_TOP_KEYS}")
if set(doc["notarization"].keys()) != ALLOWED_NOTARY_KEYS:
    sys.exit("Error: public audit notarization key whitelist violation")
if doc["upgrade_gate"] is not None:
    if set(doc["upgrade_gate"].keys()) != ALLOWED_UPG_KEYS:
        sys.exit("Error: public audit upgrade_gate key whitelist violation")
    for ep_k in ("from_release", "to_release"):
        ep_v = doc["upgrade_gate"][ep_k]
        if ep_v is not None and not set(ep_v.keys()).issubset(ALLOWED_EP_KEYS):
            sys.exit(f"Error: public audit {ep_k} key whitelist violation")

def audit_no_sensitive_strings(node, path="root"):
    if isinstance(node, dict):
        for k, v in node.items():
            audit_no_sensitive_strings(v, f"{path}.{k}")
    elif isinstance(node, list):
        for idx, v in enumerate(node):
            audit_no_sensitive_strings(v, f"{path}[{idx}]")
    elif isinstance(node, str):
        if re.search(r"/(?:Users|home|private/var|var/folders|tmp|Volumes)/", node):
            sys.exit(f"Error: S07 public export {path} leaked host filesystem path")
        if re.search(r"(?:Developer ID (?:Application|Installer)|Apple (?:Distribution|Development))\s*:", node):
            sys.exit(f"Error: S07 public export {path} leaked certificate identity CN")
        if re.search(r"https?://[^\s?]+\?(?!<REDACTED_QUERY>)[^\s]+", node):
            sys.exit(f"Error: S07 public export {path} leaked URL query string")
        if re.search(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}", node):
            sys.exit(f"Error: S07 public export {path} leaked email address")

audit_no_sensitive_strings(doc)

out_name = "public_release_handoff.json" if mode == "handoff" else "public_release_audit.json"
out_file = out_dir / out_name
tmp = str(out_file) + ".tmp"
with open(tmp, "w", encoding="utf-8") as f:
    json.dump(doc, f, indent=2)
    f.write("\n")
os.replace(tmp, out_file)
print(f"[release-gate] Exported whitelisted {out_name} (outcome={outcome}, mode={mode}).")
PY
    ;;

  *)
    echo "Unknown subcommand: ${SUBCMD}" >&2
    exit 1
    ;;
esac
