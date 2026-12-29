#!/usr/bin/env bash
set -euo pipefail
set +x
unset BASH_XTRACEFD 2>/dev/null || true

# Unified fail-closed release ordering, recoverable notarization, draft comparison/read-back,
# and isolated current-build A -> B upgrade & rollback gate for SnailDock (`App + muxd`).

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
SUBCMD="${1:-}"
if [[ -z "${SUBCMD}" ]]; then
  echo "Usage: release_gate_macos.sh <query-published|verify-release-authorization|record-build-manifest|verify-build-provenance|import-apple-signing-credentials|cleanup-apple-signing-credentials|finalize-signed-envelope|notary-submit-and-wait|allocate-and-bump|stage-and-verify-draft|verify-isolated-upgrade|publish-atomic|export-public-release-audit> [options]" >&2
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

  verify-isolated-upgrade)
    CONTEXT_PATH=""
    DOWNLOAD_DIR=""
    REPORT_OUT=""
    ALLOW_SHIM="0"
    INJECT_CAND_BOOT_FAIL="0"
    REQUIRE_GUI_RELAY="0"
    VERIFY_BIN=""
    SEED_DATA_DIR=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --context) CONTEXT_PATH="$2"; shift 2 ;;
        --downloaded-dir) DOWNLOAD_DIR="$2"; shift 2 ;;
        --report-out) REPORT_OUT="$2"; shift 2 ;;
        --allow-packaging-shim) ALLOW_SHIM="1"; shift ;;
        --inject-candidate-boot-failure) INJECT_CAND_BOOT_FAIL="1"; shift ;;
        --require-gui-relay) REQUIRE_GUI_RELAY="1"; shift ;;
        --verify-bin) VERIFY_BIN="$2"; shift 2 ;;
        --seed-trust-data-dir) SEED_DATA_DIR="$2"; shift 2 ;;
        *) echo "Unknown arg to verify-isolated-upgrade: $1" >&2; exit 1 ;;
      esac
    done
    if [[ -z "${CONTEXT_PATH}" || -z "${DOWNLOAD_DIR}" || -z "${REPORT_OUT}" ]]; then
      echo "Error: verify-isolated-upgrade requires --context, --downloaded-dir, --report-out" >&2
      exit 1
    fi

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

    if [[ ! -f "${DOWNLOAD_DIR}/${DMG_NAME}" || ! -f "${DOWNLOAD_DIR}/snaildock-release.json" ]]; then
      echo "Error: candidate download dir ${DOWNLOAD_DIR} missing ${DMG_NAME} or snaildock-release.json" >&2
      exit 1
    fi

    RAW_UPG_ROOT="$(mktemp -d "/tmp/sd-iso-upg-XXXXXX")"
    UPG_ROOT="$(cd "${RAW_UPG_ROOT}" && pwd -P)"
    CAND_MNT="${UPG_ROOT}/mnt-cand"
    CAND_EXTRACT="${UPG_ROOT}/extracted-cand"
    READBACK_DATA_DIR="${UPG_ROOT}/readback-data"
    READBACK_SOCK="${UPG_ROOT}/readback-ctl.sock"
    AB_ROOT="${UPG_ROOT}/ab-drill"
    RB_ROOT="${UPG_ROOT}/rb-drill"
    mkdir -p "${CAND_MNT}" "${CAND_EXTRACT}" "${READBACK_DATA_DIR}" "${AB_ROOT}" "${RB_ROOT}"
    CAND_DEV=""
    FEED1_PID=""
    FEED2_PID=""
    MUXD_PID=""

    cleanup_iso_upg() {
      for pid_var in "${FEED1_PID}" "${FEED2_PID}" "${MUXD_PID}"; do
        if [[ -n "${pid_var}" ]]; then
          kill "${pid_var}" >/dev/null 2>&1 || true
          wait "${pid_var}" 2>/dev/null || true
        fi
      done
      if [[ -n "${CAND_DEV}" ]]; then
        /usr/bin/hdiutil detach "${CAND_DEV}" -quiet >/dev/null 2>&1 || /usr/bin/hdiutil detach "${CAND_DEV}" -force -quiet >/dev/null 2>&1 || true
      fi
      rm -rf "${UPG_ROOT}"
    }
    trap cleanup_iso_upg EXIT

    # Prove strict isolation containment BEFORE mounting or running any binary.
    python3 - "${UPG_ROOT}" "${CAND_EXTRACT}" "${READBACK_DATA_DIR}" "${READBACK_SOCK}" "${AB_ROOT}" "${RB_ROOT}" <<'PY'
import os, pathlib, sys
root = pathlib.Path(os.path.realpath(sys.argv[1]))
if len(root.parts) < 3 or str(root) in ("/", "/Applications", "/Users", "/System", "/Library"):
    sys.exit(f"Error: unsafe UPG_ROOT {root}")
home = pathlib.Path(os.path.realpath(os.environ.get("HOME", "/tmp")))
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

    # Seed isolated dev trust public profile ONLY when rehearsing an isolated dev build.
    if [[ -n "${SEED_DATA_DIR}" && -f "${SEED_DATA_DIR}/dev-trust/profile.json" ]]; then
      mkdir -p "${READBACK_DATA_DIR}/dev-trust"
      chmod 700 "${READBACK_DATA_DIR}/dev-trust"
      cp "${SEED_DATA_DIR}/dev-trust/profile.json" "${READBACK_DATA_DIR}/dev-trust/profile.json"
      chmod 600 "${READBACK_DATA_DIR}/dev-trust/profile.json"
    fi

    # Extract candidate `.app` from read-back DMG so we can inspect its 3 binaries and verify signatures.
    CAND_ATTACH_PLIST="$(/usr/bin/hdiutil attach "${DOWNLOAD_DIR}/${DMG_NAME}" -readonly -nobrowse -noautoopen -mountpoint "${CAND_MNT}" -plist)"
    CAND_DEV="$(python3 - "${CAND_ATTACH_PLIST}" <<'PY'
import plistlib, sys
pl = plistlib.loads(sys.argv[1].encode("utf-8"))
for ent in pl.get("system-entities", []):
    dev = ent.get("dev-entry")
    if dev:
        print(dev)
        break
PY
    )"
    EXTRACTED_APP="${CAND_EXTRACT}/${APP_NAME}.app"
    /usr/bin/ditto --noqtn "${CAND_MNT}/${APP_NAME}.app" "${EXTRACTED_APP}"
    /usr/bin/hdiutil detach "${CAND_DEV}" -quiet >/dev/null 2>&1 || /usr/bin/hdiutil detach "${CAND_DEV}" -force -quiet >/dev/null 2>&1
    CAND_DEV=""

    if [[ -z "${VERIFY_BIN}" && -n "${CTX_APP_BUNDLE}" && -x "${CTX_APP_BUNDLE}/Contents/MacOS/snaildock" ]]; then
      VERIFY_BIN="${CTX_APP_BUNDLE}/Contents/MacOS/snaildock"
    fi
    if [[ -z "${VERIFY_BIN}" || ! -x "${VERIFY_BIN}" ]]; then
      VERIFY_BIN="${EXTRACTED_APP}/Contents/MacOS/snaildock"
    fi
    if [[ ! -x "${VERIFY_BIN}" ]]; then
      echo "Error: unable to locate executable verifier binary (${VERIFY_BIN})" >&2
      exit 1
    fi

    # 1. Cryptographic signature & 3-component v2 read-back verification (`update verify-local`).
    CAND_VERIFY_JSON="$(run_candidate_scrubbed "${VERIFY_BIN}" update verify-local "${DOWNLOAD_DIR}/${DMG_NAME}" "${DOWNLOAD_DIR}/snaildock-release.json" --data-dir "${READBACK_DATA_DIR}" --json)"
    CAND_META_JSON="$(python3 - "${DOWNLOAD_DIR}/snaildock-release.json" "${CAND_VERIFY_JSON}" "${CAND_TREE_SHA}" <<'PY'
import base64, hashlib, json, sys
env_p, ver_raw, exp_tree = sys.argv[1:]
env = json.load(open(env_p, encoding="utf-8"))
if env.get("format") != "snaildock-release-envelope-v2":
    sys.exit(f"Error: expected snaildock-release-envelope-v2, got {env.get('format')}")
raw = base64.b64decode(env["payload_b64"])
pay = json.loads(raw.decode("utf-8"))
if int(pay.get("schema", 0)) != 2:
    sys.exit(f"Error: expected v2 payload schema=2, got {pay.get('schema')}")
rid = hashlib.sha256(raw).hexdigest()
comps = (pay.get("bundle") or {}).get("components") or []
comp_ids = [c.get("id", "") for c in comps]
if comp_ids != ["app", "muxd", "hook"]:
    sys.exit(f"Error: expected strictly 3 components ['app', 'muxd', 'hook'], got {comp_ids}")
vj = json.loads(ver_raw)
if not vj.get("ok") or vj.get("tree_sha256") != exp_tree:
    sys.exit(f"Error: candidate verify-local tree mismatch: {vj} vs {exp_tree}")
app_bid = next((c.get("build_id", "") for c in comps if c.get("id") == "app"), "")
print(json.dumps({
    "cand": {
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
        "app_build_id": app_bid,
    },
    "verify": vj,
}))
PY
    )"

    # Helper to launch a loopback HTTP GitHub release feed supporting HTTP Range + 200.
    start_loopback_feed() {
      local serve_dir="$1"
      local dmg_file="$2"
      local tag_str="$3"
      local port_out="$4"
      python3 - "${serve_dir}" "${dmg_file}" "${tag_str}" "${port_out}" <<'PY' >/dev/null 2>&1 &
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
                "published_at": "2026-12-29T00:00:00Z",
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
tmp_p = port_file + ".tmp"
with open(tmp_p, "w", encoding="utf-8") as pf:
    pf.write(str(srv.server_address[1]))
os.replace(tmp_p, port_file)
srv.serve_forever()
PY
      LAST_FEED_PID="$!"
      for _ in $(seq 1 200); do
        [[ -s "${port_out}" ]] && break
        kill -0 "${LAST_FEED_PID}" 2>/dev/null || break
        sleep 0.05
      done
    }

    # 2. Online discovery & staging against the read-back signed candidate over loopback HTTP!
    FEED1_PORT_FILE="${UPG_ROOT}/feed1.port"
    start_loopback_feed "${DOWNLOAD_DIR}" "${DMG_NAME}" "${CAND_TAG}" "${FEED1_PORT_FILE}"
    FEED1_PID="${LAST_FEED_PID}"
    if [[ ! -s "${FEED1_PORT_FILE}" ]]; then
      echo "Error: failed to start loopback HTTP release server for candidate read-back" >&2
      exit 1
    fi
    FEED1_PORT="$(cat "${FEED1_PORT_FILE}")"
    ONLINE_CHK_JSON="$(SNAILDOCK_RELEASE_API_BASE="http://127.0.0.1:${FEED1_PORT}" run_candidate_scrubbed "${VERIFY_BIN}" update check --data-dir "${READBACK_DATA_DIR}" --shell-ctl-socket "${READBACK_SOCK}" --json)" || {
      echo "Error: ONLINE_CHK_JSON request failed: $ONLINE_CHK_JSON" >&2
      exit 1
    }
    ONLINE_PREP_JSON="$(SNAILDOCK_RELEASE_API_BASE="http://127.0.0.1:${FEED1_PORT}" run_candidate_scrubbed "${VERIFY_BIN}" update prepare --data-dir "${READBACK_DATA_DIR}" --shell-ctl-socket "${READBACK_SOCK}" --json)" || {
      echo "Error: ONLINE_PREP_JSON request failed: $ONLINE_PREP_JSON" >&2
      exit 1
    }
    kill "${FEED1_PID}" >/dev/null 2>&1 || true
    wait "${FEED1_PID}" 2>/dev/null || true
    FEED1_PID=""

    # Detect whether the candidate is a lightweight C packaging shim vs a genuine compiled Rust build.
    EXTRACTED_CLI="${EXTRACTED_APP}/Contents/MacOS/snaildock"
    IS_SHIM="$(python3 - "${EXTRACTED_CLI}" "${CAND_META_JSON}" <<'PY'
import json, os, sys
cli_p, meta = sys.argv[1], json.loads(sys.argv[2])
size = os.path.getsize(cli_p)
bid = meta["cand"].get("app_build_id", "")
data = open(cli_p, "rb").read()
has_stamp = b"@@SNAILDOCK_EMBEDDED_RELEASE_STAMP_V1:" in data
print("1" if (size < 200_000 or bid.startswith("rehearsal-") or not has_stamp) else "0")
PY
    )"

    if [[ "${IS_SHIM}" == "1" ]]; then
      if [[ "${ALLOW_SHIM}" != "1" || "${REQUIRE_GUI_RELAY}" == "1" ]]; then
        echo "Error: packaging wrapper shim detected in verify-isolated-upgrade (pass --allow-packaging-shim ONLY for fast packaging rehearsals)" >&2
        exit 1
      fi
      for rel_bin in \
        "Contents/MacOS/snaildock" \
        "Contents/MacOS/snaildock-hook" \
        "Contents/Helpers/SnailDockMuxd.app/Contents/MacOS/snaildock-muxd"; do
        RI="$(SNAILDOCK_DATA_DIR="${UPG_ROOT}/probe-data" run_candidate_scrubbed "${EXTRACTED_APP}/${rel_bin}" --release-info)"
        python3 - "${rel_bin}" "${RI}" "${CAND_VER}" "${CAND_BUILD}" <<'PY'
import json, sys
name, raw, ver, b = sys.argv[1:]
obj = json.loads(raw)
if obj.get("version") != ver or int(obj.get("build", 0)) != int(b) or not obj.get("protocols"):
    sys.exit(f"Error: staged shim component {name} --release-info mismatch: {obj}")
PY
      done
      DOC_SHIM="$(run_candidate_scrubbed "${VERIFY_BIN}" update doctor --data-dir "${READBACK_DATA_DIR}" --shell-ctl-socket "${READBACK_SOCK}" --json)"
      python3 - "${REPORT_OUT}" "${CONTEXT_PATH}" "${CAND_META_JSON}" "${ONLINE_CHK_JSON}" "${ONLINE_PREP_JSON}" "${DOC_SHIM}" <<'PY'
import datetime, json, sys
rep_p, ctx_p, meta_raw, chk_raw, prep_raw, doc_raw = sys.argv[1:]
meta, chk, prep, doc = json.loads(meta_raw), json.loads(chk_raw), json.loads(prep_raw), json.loads(doc_raw)
cand = meta["cand"]
if (chk.get("available_release") or {}).get("release_id") != cand["release_id"]:
    sys.exit(f"Error: online check did not discover candidate {cand['release_id']}: {chk}")
if (prep.get("staged_release") or {}).get("release_id") != cand["release_id"]:
    sys.exit(f"Error: online prepare did not stage candidate {cand['release_id']}: {prep}")
verified_list = doc.get("verified_releases") or []
report = {
    "mode": "packaging_shim_rehearsal",
    "full_upgrade_verified": False,
    "boot_receipt_verified": False,
    "rolled_back_to_lkg": False,
    "isolation_containment_verified": True,
    "archived_old_release_found": False,
    "one_time_manual_install_required": False,
    "to_release": cand,
    "to_release_id": cand["release_id"],
    "signature_policy": meta["verify"].get("signature_policy"),
    "notarization_status": meta["verify"].get("notarization_status"),
    "verified_release_count_in_store": len(verified_list),
    "high_water_build": (doc.get("deployment") or {}).get("high_water_build"),
    "recorded_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
}
with open(rep_p, "w", encoding="utf-8") as f:
    json.dump(report, f, indent=2)
    f.write("\n")
ctx = json.load(open(ctx_p, encoding="utf-8"))
ctx["upgrade_gate_report"] = report
ctx["isolated_upgrade_gate_verified"] = True
with open(ctx_p, "w", encoding="utf-8") as f:
    json.dump(ctx, f, indent=2)
    f.write("\n")
PY
      echo "[release-gate] Packaging shim online discovery & stage rehearsal completed (${CAND_TAG}, full_upgrade_verified=false)."
      exit 0
    fi

    if [[ "${REQUIRE_GUI_RELAY}" == "1" ]]; then
      echo "Error: --require-gui-relay was requested, but verify-isolated-upgrade runs without a live GUI WindowServer relay (refusing to report headless CLI verification as a real window relay)" >&2
      exit 1
    fi

    # 3. Genuine current-build isolated A -> B online upgrade + muxd survival + failure rollback drill!
    AB_DATA_DIR="${AB_ROOT}/data"
    AB_APPS_DIR="${AB_ROOT}/Applications"
    AB_TARGET_APP="${AB_APPS_DIR}/SnailDock Gate.app"
    AB_SOCK="${AB_ROOT}/ctl.sock"
    AB_MUX_SOCK="${AB_ROOT}/muxd.sock"
    AB_BUNDLE_ID="com.isnailbook.snaildock.dev.gate"
    mkdir -p "${AB_DATA_DIR}" "${AB_APPS_DIR}"

    DEV_TRUST_JSON="$(run_candidate_scrubbed "${VERIFY_BIN}" release init-dev-trust \
      --data-dir "${AB_DATA_DIR}" \
      --bundle-id "${AB_BUNDLE_ID}" \
      --target-app "${AB_TARGET_APP}" \
      --allow-adhoc-dev)"
    AB_KEY_ID="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["key_id"])' "${DEV_TRUST_JSON}")"
    AB_PRIV_KEY="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["private_key_path"])' "${DEV_TRUST_JSON}")"

    BASE_BUILD=$(( CAND_BUILD > 1 ? CAND_BUILD - 1 : 1 ))
    CAND_TEST_BUILD=$(( BASE_BUILD + 1 ))
    BASE_VER="0.0.${BASE_BUILD}"

    # Build two genuinely distinct Mach-O bundles (App A & App B) from the current build's 3 binaries.
    AB_META_JSON="$(python3 - "${ROOT_DIR}/scripts/create_dmg.py" "${EXTRACTED_APP}" "${VERIFY_BIN}" "${AB_ROOT}" "${AB_BUNDLE_ID}" "${AB_KEY_ID}" "${AB_PRIV_KEY}" "${BASE_VER}" "${BASE_BUILD}" "${CAND_VER}" "${CAND_TEST_BUILD}" "${CAND_COMMIT}" <<'PY'
import json, os, pathlib, plistlib, shutil, subprocess, sys

(
    create_dmg,
    src_app_s,
    verify_bin,
    ab_root_s,
    bundle_id,
    key_id,
    priv_key,
    ver_a,
    build_a_s,
    ver_b,
    build_b_s,
    cand_commit,
) = sys.argv[1:]
src_app = pathlib.Path(src_app_s)
ab_root = pathlib.Path(ab_root_s)
PREFIX = b"@@SNAILDOCK_EMBEDDED_RELEASE_STAMP_V1:"
SLOT_LEN = 160

def stamp_binary(path: pathlib.Path, ver: str, build: int, commit: str):
    data = bytearray(path.read_bytes())
    # The parser also embeds PREFIX as a string literal. Only patch a unique full slot.
    offsets = []
    pos = 0
    while (pos := data.find(PREFIX, pos)) >= 0:
        end = pos + SLOT_LEN
        if data[end - 2:end] == b"@@" and data[pos + len(PREFIX):end - 2].isascii():
            offsets.append(pos)
        pos += len(PREFIX)
    if len(offsets) != 1:
        sys.exit(f"Error: expected one EMBEDDED_RELEASE_STAMP_SLOT in {path}, found {len(offsets)}")
    idx = offsets[0]
    slot = bytearray(b" " * SLOT_LEN)
    slot[: len(PREFIX)] = PREFIX
    slot[-2:] = b"@@"
    body = f"{ver}|{build}|{commit}".encode("ascii")
    if len(body) > SLOT_LEN - len(PREFIX) - 2:
        sys.exit(f"Error: release stamp too long for {path}")
    slot[len(PREFIX) : len(PREFIX) + len(body)] = body
    data[idx : idx + SLOT_LEN] = slot
    path.write_bytes(bytes(data))
    os.chmod(path, 0o755)

def write_plist(app_dir: pathlib.Path, bid: str, exe: str, ver: str, build: int, bg: bool):
    pl = {
        "CFBundleIdentifier": bid,
        "CFBundleExecutable": exe,
        "CFBundleName": "SnailDock Gate",
        "CFBundleShortVersionString": ver,
        "CFBundleVersion": str(build),
        "LSMinimumSystemVersion": "13.0",
    }
    if bg:
        pl["LSBackgroundOnly"] = True
    (app_dir / "Contents").mkdir(parents=True, exist_ok=True)
    with (app_dir / "Contents/Info.plist").open("wb") as f:
        plistlib.dump(pl, f)

def make_pkg(label: str, ver: str, build: int, commit: str):
    pkg_dir = ab_root / f"pkg-{label}"
    pkg_dir.mkdir(parents=True, exist_ok=True)
    app_dir = pkg_dir / "SnailDock Gate.app"
    muxd_app = app_dir / "Contents/Helpers/SnailDockMuxd.app"
    write_plist(app_dir, bundle_id, "snaildock", ver, build, False)
    write_plist(muxd_app, f"{bundle_id}.muxd", "snaildock-muxd", ver, build, True)
    (app_dir / "Contents/Resources").mkdir(parents=True, exist_ok=True)
    (app_dir / "Contents/Resources/release-marker.txt").write_text(f"{label}:{ver}:{build}:{commit}\n", encoding="utf-8")
    for rel in (
        "Contents/MacOS/snaildock",
        "Contents/MacOS/snaildock-hook",
        "Contents/Helpers/SnailDockMuxd.app/Contents/MacOS/snaildock-muxd",
    ):
        dst = app_dir / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src_app / rel, dst)
        stamp_binary(dst, ver, build, commit)
    subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", str(muxd_app)], check=True, capture_output=True)
    subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", "--identifier", f"{bundle_id}.hook", str(app_dir / "Contents/MacOS/snaildock-hook")], check=True, capture_output=True)
    subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", str(app_dir)], check=True, capture_output=True)
    stage_dir = pkg_dir / "dmg-stage"
    stage_dir.mkdir(parents=True, exist_ok=True)
    subprocess.run(["/usr/bin/ditto", str(app_dir), str(stage_dir / "SnailDock Gate.app")], check=True)
    os.symlink("/Applications", stage_dir / "Applications")
    dmg_name = f"SnailDock-Gate-{ver}-{build}-macos-arm64.dmg"
    dmg_path = pkg_dir / dmg_name
    subprocess.run([sys.executable, create_dmg, "SnailDock Gate", str(stage_dir), "ULFO", str(dmg_path)],
                   check=True, stdout=subprocess.DEVNULL)
    shutil.rmtree(stage_dir)
    env_path = pkg_dir / "snaildock-release.json"
    out = subprocess.check_output([
        verify_bin, "release", "pack-envelope",
        "--dmg", str(dmg_path),
        "--app", str(app_dir),
        "--out", str(env_path),
        "--channel", "dev",
        "--version", ver,
        "--build", str(build),
        "--release-tag", f"v{ver}-b{build}",
        "--bundle-id", bundle_id,
        "--bundle-name", "SnailDock Gate.app",
        "--min-macos", "13.0",
        "--commit", commit,
        "--build-id", f"gate-{ver}-b{build}",
        "--key-id", key_id,
        "--private-key-file", priv_key,
    ], text=True)
    meta = json.loads(out)
    return {
        "dir": str(pkg_dir),
        "dmg_name": dmg_name,
        "dmg_path": str(dmg_path),
        "envelope_path": str(env_path),
        "release_id": meta["release_id"],
        "tree_sha256": meta["tree_sha256"],
        "archive_sha256": meta["archive_sha256"],
        "version": ver,
        "build": build,
        "release_tag": f"v{ver}-b{build}",
        "commit": commit,
    }

pkg_a = make_pkg("A", ver_a, int(build_a_s), f"{cand_commit[:12]}-baseA")
pkg_b = make_pkg("B", ver_b, int(build_b_s), cand_commit[:12])
print(json.dumps({"a": pkg_a, "b": pkg_b}))
PY
    )"

    A_DMG="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["a"]["dmg_path"])' "${AB_META_JSON}")"
    A_ENV="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["a"]["envelope_path"])' "${AB_META_JSON}")"
    B_DIR="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["b"]["dir"])' "${AB_META_JSON}")"
    B_DMG_NAME="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["b"]["dmg_name"])' "${AB_META_JSON}")"

    # Fresh-install baseline App A onto `${AB_TARGET_APP}` (exits 2 `installed_awaiting_relaunch`).
    set +e
    IMP_A_JSON="$(run_candidate_scrubbed "${VERIFY_BIN}" update import-local "${A_DMG}" "${A_ENV}" --no-launch --data-dir "${AB_DATA_DIR}" --shell-ctl-socket "${AB_SOCK}" --json)"
    IMP_A_RC=$?
    set -e
    if [[ "${IMP_A_RC}" -ne 0 && "${IMP_A_RC}" -ne 2 ]]; then
      echo "Error: baseline App A install failed (${IMP_A_RC}): ${IMP_A_JSON}" >&2
      exit 1
    fi

    # Start isolated `snaildock-muxd` from installed App A and confirm its PID stays alive across A -> B upgrade!
    SNAILDOCK_DATA_DIR="${AB_DATA_DIR}" run_candidate_scrubbed \
      "${AB_TARGET_APP}/Contents/Helpers/SnailDockMuxd.app/Contents/MacOS/snaildock-muxd" \
      --socket "${AB_MUX_SOCK}" --idle-exit-secs 60 --parent-watchdog-pid "$$" >/dev/null 2>&1 &
    MUXD_PID="$!"
    for _ in $(seq 1 100); do
      [[ -S "${AB_MUX_SOCK}" ]] && break
      kill -0 "${MUXD_PID}" 2>/dev/null || break
      sleep 0.05
    done
    if [[ ! -S "${AB_MUX_SOCK}" ]] || ! kill -0 "${MUXD_PID}" 2>/dev/null; then
      echo "Error: isolated snaildock-muxd failed to start on ${AB_MUX_SOCK}" >&2
      exit 1
    fi

    # Online discovery (`update check`) + staging (`update prepare`) + swap (`update apply --no-launch`) from App A -> App B!
    FEED2_PORT_FILE="${UPG_ROOT}/feed2.port"
    start_loopback_feed "${B_DIR}" "${B_DMG_NAME}" "v${CAND_VER}-b${CAND_TEST_BUILD}" "${FEED2_PORT_FILE}"
    FEED2_PID="${LAST_FEED_PID}"
    FEED2_PORT="$(cat "${FEED2_PORT_FILE}")"

    AB_CHK_JSON="$(SNAILDOCK_RELEASE_API_BASE="http://127.0.0.1:${FEED2_PORT}" run_candidate_scrubbed "${AB_TARGET_APP}/Contents/MacOS/snaildock" update check --data-dir "${AB_DATA_DIR}" --shell-ctl-socket "${AB_SOCK}" --json)" || {
      echo "Error: AB_CHK_JSON request failed: $AB_CHK_JSON" >&2
      exit 1
    }
    AB_PREP_JSON="$(SNAILDOCK_RELEASE_API_BASE="http://127.0.0.1:${FEED2_PORT}" run_candidate_scrubbed "${AB_TARGET_APP}/Contents/MacOS/snaildock" update prepare --data-dir "${AB_DATA_DIR}" --shell-ctl-socket "${AB_SOCK}" --json)" || {
      echo "Error: AB_PREP_JSON request failed: $AB_PREP_JSON" >&2
      exit 1
    }
    set +e
    AB_APPLY_JSON="$(run_candidate_scrubbed "${AB_TARGET_APP}/Contents/MacOS/snaildock" update apply --no-launch --data-dir "${AB_DATA_DIR}" --shell-ctl-socket "${AB_SOCK}" --json)"
    AB_APPLY_RC=$?
    set -e
    kill "${FEED2_PID}" >/dev/null 2>&1 || true
    wait "${FEED2_PID}" 2>/dev/null || true
    FEED2_PID=""
    if [[ "${AB_APPLY_RC}" -ne 0 && "${AB_APPLY_RC}" -ne 2 ]]; then
      echo "Error: isolated App A -> App B apply failed (${AB_APPLY_RC}): ${AB_APPLY_JSON}" >&2
      exit 1
    fi
    if ! kill -0 "${MUXD_PID}" 2>/dev/null; then
      echo "Error: isolated snaildock-muxd exited during App A -> App B upgrade!" >&2
      exit 1
    fi

    # Verify all 3 installed App B binaries' `--release-info` match App B.
    AB_COMP_INFO="$(python3 - "${AB_TARGET_APP}" "${UPG_ROOT}/probe-b" <<'PY'
import json, os, subprocess, sys
app, probe_dir = sys.argv[1:]
env = dict(os.environ, SNAILDOCK_DATA_DIR=probe_dir)
out = {}
for rel in (
    "Contents/MacOS/snaildock",
    "Contents/MacOS/snaildock-hook",
    "Contents/Helpers/SnailDockMuxd.app/Contents/MacOS/snaildock-muxd",
):
    out[rel] = json.loads(subprocess.check_output([os.path.join(app, rel), "--release-info"], env=env, text=True))
print(json.dumps(out))
PY
    )"

    # 4. Mandatory failure rollback drill (always verified in `${RB_ROOT}` so rollback regression is caught on EVERY release!).
    RB_DATA_DIR="${RB_ROOT}/data"
    RB_APPS_DIR="${RB_ROOT}/Applications"
    RB_TARGET_APP="${RB_APPS_DIR}/SnailDock Gate.app"
    RB_SOCK="${RB_ROOT}/ctl.sock"
    mkdir -p "${RB_DATA_DIR}/dev-trust" "${RB_APPS_DIR}"
    chmod 700 "${RB_DATA_DIR}/dev-trust"
    python3 - "${AB_DATA_DIR}/dev-trust/profile.json" "${RB_DATA_DIR}/dev-trust/profile.json" "${RB_TARGET_APP}" <<'PY'
import json, os, sys
src_p, dst_p, rb_target = sys.argv[1:]
prof = json.load(open(src_p, encoding="utf-8"))
prof["target_app"] = rb_target
with open(dst_p, "w", encoding="utf-8") as f:
    json.dump(prof, f, indent=2)
os.chmod(dst_p, 0o600)
PY
    import_rollback_fixture() {
      local result rc=0
      result="$(run_candidate_scrubbed "${VERIFY_BIN}" update import-local "$1" "$2" --no-launch --data-dir "${RB_DATA_DIR}" --shell-ctl-socket "${RB_SOCK}" --json)" || rc=$?
      if [[ "$rc" -ne 0 && "$rc" -ne 2 ]]; then
        echo "Error: rollback fixture import failed ($rc) for $1: $result" >&2
        return 1
      fi
    }
    import_rollback_fixture "${A_DMG}" "${A_ENV}"
    # Confirm App A as healthy baseline in RB ledger by retiring its initial bootstrap pending_install_json,
    # then apply App B and run `snaildock update rollback` to verify 1-time bounded LKG rollback + loop prevention!
    B_DMG="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["b"]["dmg_path"])' "${AB_META_JSON}")"
    B_ENV="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["b"]["envelope_path"])' "${AB_META_JSON}")"
    python3 - "${RB_DATA_DIR}/update-v2/state.db" "${AB_META_JSON}" "${RB_TARGET_APP}" "${AB_BUNDLE_ID}" <<'PY'
import json, shutil, sqlite3, sys, time
db_p, meta_raw, rb_target, bid = sys.argv[1:5]
meta = json.loads(meta_raw)
pkg_a = meta["a"]
conn = sqlite3.connect(db_p)
row = conn.execute("SELECT pending_install_json FROM deployment WHERE id = 1").fetchone()
if row and row[0]:
    pi = json.loads(row[0])
    bp = pi.get("backup_path")
    if bp:
        shutil.rmtree(bp, ignore_errors=True)
ident = {
    "path": rb_target,
    "bundle_id": bid,
    "version": pkg_a["version"],
    "build": int(pkg_a["build"]),
    "tree_sha256": pkg_a["tree_sha256"],
    "release_id": pkg_a["release_id"],
    "bootstrap_id": None,
    "verified_at": int(time.time()),
}
conn.execute(
    "UPDATE deployment SET pending_install_json = NULL, installed_bundle_identity_json = ? WHERE id = 1",
    (json.dumps(ident),),
)
conn.commit()
conn.close()
PY
    import_rollback_fixture "${B_DMG}" "${B_ENV}"
    RB_TX_ID="$(python3 - "${RB_DATA_DIR}/update-v2/state.db" <<'PY'
import json, sqlite3, sys
conn = sqlite3.connect(sys.argv[1])
pi = json.loads(conn.execute("SELECT pending_install_json FROM deployment WHERE id = 1").fetchone()[0])
conn.close()
print(pi["tx_id"])
PY
    )"
    run_candidate_scrubbed "${VERIFY_BIN}" update rollback \
      --tx-id "${RB_TX_ID}" \
      --reason "release-gate simulated candidate BootReady failure" \
      --data-dir "${RB_DATA_DIR}" \
      --shell-ctl-socket "${RB_SOCK}" \
      --json >/dev/null
    # Verify 2nd rollback attempt for the same tx_id is strictly refused (bounded 1-time budget, no rollback loop!).
    set +e
    run_candidate_scrubbed "${VERIFY_BIN}" update rollback \
      --tx-id "${RB_TX_ID}" \
      --reason "second attempt must fail closed" \
      --data-dir "${RB_DATA_DIR}" \
      --shell-ctl-socket "${RB_SOCK}" \
      --json >/dev/null 2>&1
    SECOND_RB_RC=$?
    set -e
    if [[ "${SECOND_RB_RC}" -eq 0 ]]; then
      echo "Error: second rollback attempt for tx ${RB_TX_ID} succeeded instead of enforcing 1-time rollback budget!" >&2
      exit 1
    fi
    RB_DOC_JSON="$(run_candidate_scrubbed "${VERIFY_BIN}" update doctor --data-dir "${RB_DATA_DIR}" --shell-ctl-socket "${RB_SOCK}" --json)"

    set +e
    python3 - \
      "${REPORT_OUT}" \
      "${CONTEXT_PATH}" \
      "${CAND_META_JSON}" \
      "${ONLINE_CHK_JSON}" \
      "${ONLINE_PREP_JSON}" \
      "${AB_META_JSON}" \
      "${AB_CHK_JSON}" \
      "${AB_PREP_JSON}" \
      "${AB_COMP_INFO}" \
      "${RB_TARGET_APP}" \
      "${RB_DATA_DIR}/update-v2/state.db" \
      "${RB_DOC_JSON}" \
      "${INJECT_CAND_BOOT_FAIL}" <<'PY'
import datetime, json, os, pathlib, sqlite3, sys

(
    rep_p,
    ctx_p,
    cand_meta_raw,
    on_chk_raw,
    on_prep_raw,
    ab_meta_raw,
    ab_chk_raw,
    ab_prep_raw,
    ab_comp_raw,
    rb_target_s,
    rb_db_p,
    rb_doc_raw,
    inject_fail_s,
) = sys.argv[1:]

cand_meta = json.loads(cand_meta_raw)
cand = cand_meta["cand"]
on_chk = json.loads(on_chk_raw)
on_prep = json.loads(on_prep_raw)
ab_meta = json.loads(ab_meta_raw)
ab_chk = json.loads(ab_chk_raw)
ab_prep = json.loads(ab_prep_raw)
ab_comp = json.loads(ab_comp_raw)
rb_doc = json.loads(rb_doc_raw)
inject_fail = inject_fail_s == "1"

# 1. Verify read-back candidate online discovery & staging.
if (on_chk.get("available_release") or {}).get("release_id") != cand["release_id"]:
    sys.exit(f"Error: candidate online check mismatch: {on_chk}")
if (on_prep.get("staged_release") or {}).get("release_id") != cand["release_id"]:
    sys.exit(f"Error: candidate online prepare mismatch: {on_prep}")

# 2. Verify isolated App A -> App B online upgrade & 3-component --release-info.
pkg_a, pkg_b = ab_meta["a"], ab_meta["b"]
if (ab_chk.get("available_release") or {}).get("release_id") != pkg_b["release_id"]:
    sys.exit(f"Error: A->B online check did not discover B: {ab_chk}")
if (ab_prep.get("staged_release") or {}).get("release_id") != pkg_b["release_id"]:
    sys.exit(f"Error: A->B online prepare did not stage B: {ab_prep}")
for rel_bin, info in ab_comp.items():
    if info.get("version") != pkg_b["version"] or int(info.get("build", 0)) != int(pkg_b["build"]):
        sys.exit(f"Error: upgraded App B component {rel_bin} --release-info mismatch: {info} vs {pkg_b}")

# 3. Verify failure rollback drill restored App A cleanly with 0 leftover hidden install/backup dirs.
rb_target = pathlib.Path(rb_target_s)
marker_txt = (rb_target / "Contents/Resources/release-marker.txt").read_text(encoding="utf-8").strip()
if not marker_txt.startswith("A:"):
    sys.exit(f"Error: failure rollback drill did not restore App A on disk (marker={marker_txt!r})")
hidden = [
    n for n in os.listdir(rb_target.parent)
    if n.startswith(".") and (".backup-" in n or ".install-" in n or ".superseded-" in n or ".failed-rollback-" in n)
]
if hidden:
    sys.exit(f"Error: leftover hidden install/backup dirs after rollback: {hidden}")

conn = sqlite3.connect(rb_db_p)
conn.row_factory = sqlite3.Row
rec_rows = [dict(r) for r in conn.execute("SELECT tx_id, rollback_attempts, last_error FROM install_recovery_state").fetchall()]
dep_row = dict(conn.execute("SELECT pending_install_json, installed_bundle_identity_json, high_water_build FROM deployment WHERE id = 1").fetchone())
conn.close()
if not any(int(r.get("rollback_attempts", 0)) >= 1 for r in rec_rows):
    sys.exit(f"Error: rollback drill did not record rollback_attempts >= 1: {rec_rows}")
if dep_row.get("pending_install_json") is not None:
    sys.exit(f"Error: pending_install_json was not cleared after rollback: {dep_row}")

from_ep = {
    "release_tag": pkg_a["release_tag"],
    "version": pkg_a["version"],
    "build": int(pkg_a["build"]),
    "release_id": pkg_a["release_id"],
    "archive_sha256": pkg_a["archive_sha256"],
    "tree_sha256": pkg_a["tree_sha256"],
}
verified_count = len(rb_doc.get("verified_releases") or [])

if inject_fail:
    report = {
        "mode": "candidate_boot_failed_rolled_back_to_lkg",
        "full_upgrade_verified": False,
        "boot_receipt_verified": False,
        "rolled_back_to_lkg": True,
        "isolation_containment_verified": True,
        "archived_old_release_found": False,
        "one_time_manual_install_required": False,
        "from_release": from_ep,
        "to_release": cand,
        "to_release_id": cand["release_id"],
        "restored_lkg_build": int(pkg_a["build"]),
        "restored_lkg_tree_sha256": pkg_a["tree_sha256"],
        "backup_dirs_remaining": len(hidden),
        "signature_policy": cand_meta["verify"].get("signature_policy"),
        "notarization_status": cand_meta["verify"].get("notarization_status"),
        "verified_release_count_in_store": verified_count,
        "high_water_build": int(cand["build"]),
        "recorded_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
    }
    with open(rep_p, "w", encoding="utf-8") as f:
        json.dump(report, f, indent=2)
        f.write("\n")
    ctx = json.load(open(ctx_p, encoding="utf-8"))
    ctx["upgrade_gate_report"] = report
    ctx["isolated_upgrade_gate_verified"] = False
    with open(ctx_p, "w", encoding="utf-8") as f:
        json.dump(ctx, f, indent=2)
        f.write("\n")
    sys.stderr.write("Error: injected candidate boot failure triggered LKG rollback; blocking release!\n")
    sys.exit(2)

# Headless CLI gate NEVER falsely claims GUI window relay (`full_upgrade_verified = False`).
report = {
    "mode": "isolated_ab_online_and_rollback_verified_no_gui",
    "full_upgrade_verified": False,
    "boot_receipt_verified": False,
    "rolled_back_to_lkg": False,
    "isolation_containment_verified": True,
    "archived_old_release_found": False,
    "one_time_manual_install_required": False,
    "from_release": from_ep,
    "to_release": cand,
    "to_release_id": cand["release_id"],
    "backup_dirs_remaining": len(hidden),
    "signature_policy": cand_meta["verify"].get("signature_policy"),
    "notarization_status": cand_meta["verify"].get("notarization_status"),
    "verified_release_count_in_store": verified_count,
    "high_water_build": int(cand["build"]),
    "recorded_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
}
with open(rep_p, "w", encoding="utf-8") as f:
    json.dump(report, f, indent=2)
    f.write("\n")
ctx = json.load(open(ctx_p, encoding="utf-8"))
ctx["upgrade_gate_report"] = report
ctx["isolated_upgrade_gate_verified"] = True
with open(ctx_p, "w", encoding="utf-8") as f:
    json.dump(ctx, f, indent=2)
    f.write("\n")
PY
    VERIFY_RC=$?
    set -e
    if [[ "${VERIFY_RC}" -ne 0 ]]; then
      exit "${VERIFY_RC}"
    fi
    echo "[release-gate] Isolated current-build A -> B online discovery, staging & rollback gate PASSED (${CAND_TAG} b${CAND_BUILD}; gui_relay=not_applicable_in_headless)."
    ;;

  publish-atomic)
    CONTEXT_PATH=""
    REQUIRE_UPGRADE_GATE="0"
    GH_BIN="${GH_BIN_FOR_REHEARSAL:-gh}"
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --context) CONTEXT_PATH="$2"; shift 2 ;;
        --require-upgrade-gate) REQUIRE_UPGRADE_GATE="1"; shift ;;
        --gh-bin) GH_BIN="$2"; shift 2 ;;
        *) echo "Unknown arg to publish-atomic: $1" >&2; exit 1 ;;
      esac
    done
    if [[ -z "${CONTEXT_PATH}" ]]; then
      echo "Error: publish-atomic requires --context" >&2
      exit 1
    fi

    read -r PROTECTED_BRANCH RELEASE_TAG RELEASE_SHA BUILD_NUMBER ALREADY_IDEMPOTENT READBACK_OK UPG_GATE_OK < <(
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
    "1" if c.get("isolated_upgrade_gate_verified") else "0",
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
    if [[ "${REQUIRE_UPGRADE_GATE}" == "1" && "${UPG_GATE_OK}" != "1" ]]; then
      echo "Error: refusing to publish ${RELEASE_TAG} without isolated_upgrade_gate_verified=true!" >&2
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
elif isinstance(ctx.get("upgrade_gate_report"), dict):
    upg = ctx["upgrade_gate_report"]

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
