#!/usr/bin/env bash
set -euo pipefail
set +x
unset BASH_XTRACEFD 2>/dev/null || true

redact_home_path() {
  local p="$1"
  if [[ -n "${HOME:-}" ]]; then
    local tilde='~'
    printf '%s' "${p/#${HOME}/${tilde}}"
  else
    printf '%s' "${p}"
  fi
}

redact_home_path_shell_arg() {
  local p="$1"
  if [[ -n "${HOME:-}" && ( "${p}" == "${HOME}" || "${p}" == "${HOME}/"* ) ]]; then
    printf '%s' "\$HOME${p#${HOME}}"
  else
    printf '%s' "${p}"
  fi
}

# Local one-command build, sign, package, and unified 2-process (`App + muxd`) hot-upgrade workflow.
#
# Compiles the current workspace, packages a signed 3-component (`app / muxd / hook`) v2 bundle +
# UDZO DMG + Ed25519-signed `snaildock-release.json`, and submits the verified candidate to the
# unified update manager (`update import-local`). Never probes binary bytes or kills processes by name.
#
# Usage:
#   ./scripts/hot_upgrade_macos.sh [release|debug] [--offline] [--stage-only] \
#       [--relaunch-app] [--notarize] [--wait] [--profile <slug>]
#
# Exit codes:
#   0 = FullyApplied (or Ready when --stage-only)
#   2 = Deferred / WaitingSafe / PartialCompatible
#   1 = Build, signing, verification, install error, or RecoveryRequired (inspect `update status`/`doctor`)

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
PROFILE="release"
OFFLINE="0"
STAGE_ONLY="0"
RELAUNCH_APP="0"
NOTARIZE="0"
WAIT="0"
DEV_PROFILE_SLUG=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    release|debug) PROFILE="$1"; shift ;;
    --offline) OFFLINE="1"; shift ;;
    --stage-only) STAGE_ONLY="1"; shift ;;
    --relaunch-app) RELAUNCH_APP="1"; shift ;;
    --notarize) NOTARIZE="1"; shift ;;
    --wait) WAIT="1"; shift ;;
    --profile)
      if [[ $# -lt 2 ]]; then
        echo "Error: --profile requires a <slug> argument." >&2
        exit 1
      fi
      DEV_PROFILE_SLUG="$2"
      shift 2
      ;;
    -h|--help)
      sed -n '25,38p' "$0" >&2
      exit 0
      ;;
    *)
      echo "Error: unknown or unsupported option '$1'" >&2
      exit 1
      ;;
  esac
done

if [[ "${OFFLINE}" == "1" && "${NOTARIZE}" == "1" ]]; then
  echo "Error: --offline cannot be combined with --notarize (Apple notarization requires network)." >&2
  exit 1
fi

if [[ -n "${DEV_PROFILE_SLUG}" ]]; then
  if [[ ! "${DEV_PROFILE_SLUG}" =~ ^[a-z0-9][a-z0-9-]{0,31}$ ]]; then
    echo "Error: --profile must match ^[a-z0-9][a-z0-9-]{0,31}$" >&2
    exit 1
  fi
  ISOLATED_DEV_PROFILE="1"
  CHANNEL="dev"
  APP_NAME="SnailDock Dev ${DEV_PROFILE_SLUG}"
  BUNDLE_ID="com.isnailbook.snaildock.dev.${DEV_PROFILE_SLUG}"
  DATA_DIR="${HOME}/Library/Application Support/SnailDockDev-${DEV_PROFILE_SLUG}"
  TARGET_APP="${HOME}/Applications/${APP_NAME}.app"
  TRUST_DIR="${DATA_DIR}/dev-trust"
  TRUST_KEY_FILENAME="dev-ed25519.pkcs8"
  mkdir -p "${HOME}/Applications" "${TRUST_DIR}"
else
  ISOLATED_DEV_PROFILE="0"
  CHANNEL="stable"
  APP_NAME="SnailDock"
  BUNDLE_ID="com.isnailbook.snaildock"
  DATA_DIR="${SNAILDOCK_DATA_DIR:-${HOME}/Library/Application Support/SnailDock}"
  TARGET_APP="${SNAILDOCK_TARGET_APP:-/Applications/SnailDock.app}"
  TRUST_DIR="${DATA_DIR}/local-trust"
  TRUST_KEY_FILENAME="local-ed25519.pkcs8"
  mkdir -p "${TRUST_DIR}"
fi

LOCK_FILE="${DATA_DIR}/local-build.lock"
exec 9>"${LOCK_FILE}"
if ! python3 -c 'import fcntl, sys; fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)' 2>/dev/null; then
  echo "[hot-upgrade] Waiting for concurrent local build on target '${DEV_PROFILE_SLUG:-SnailDock}'..."
  python3 -c 'import fcntl; fcntl.flock(9, fcntl.LOCK_EX)'
fi

# Allocate monotonic local build number from `build_counter.txt`, `update-v2/state.db`, and `Info.plist`.
COUNTER_FILE="${TRUST_DIR}/build_counter.txt"
STATE_DB="${DATA_DIR}/update-v2/state.db"
NEXT_BUILD="$(python3 - "${COUNTER_FILE}" "${STATE_DB}" "${TARGET_APP}/Contents/Info.plist" <<'PY'
import os, pathlib, plistlib, sqlite3, sys, tempfile

counter_path = pathlib.Path(sys.argv[1])
state_db = pathlib.Path(sys.argv[2])
plist_path = pathlib.Path(sys.argv[3])

floor = 0
if counter_path.is_file():
    raw = counter_path.read_text(encoding="utf-8", errors="replace").strip()
    try:
        v = int(raw)
        if v > 0:
            floor = max(floor, v)
    except Exception:
        try:
            counter_path.with_suffix(".txt.corrupt").write_text(raw + "\n", encoding="utf-8")
        except Exception:
            pass

if state_db.is_file():
    try:
        conn = sqlite3.connect(f"file:{state_db}?mode=ro", uri=True)
        for q in (
            "SELECT COALESCE(MAX(high_water_build), 0) FROM deployment",
            "SELECT COALESCE(MAX(build), 0) FROM releases",
        ):
            try:
                row = conn.execute(q).fetchone()
                if row and row[0]:
                    floor = max(floor, int(row[0]))
            except Exception:
                pass
        conn.close()
    except Exception:
        pass

if plist_path.is_file():
    try:
        with plist_path.open("rb") as f:
            pl = plistlib.load(f)
        bv = int(str(pl.get("CFBundleVersion", "0")).strip())
        if bv > 0:
            floor = max(floor, bv)
    except Exception:
        pass

nxt = floor + 1
counter_path.parent.mkdir(parents=True, exist_ok=True)
fd, tmp = tempfile.mkstemp(prefix=".build_counter.", dir=str(counter_path.parent))
try:
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        f.write(f"{nxt}\n")
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, counter_path)
finally:
    if os.path.exists(tmp):
        os.unlink(tmp)
print(nxt)
PY
)"

SIGN_MODE_FLAGS=()
DETECTED_SIGN_ID="${APPLE_SIGN_IDENTITY:-}"

if [[ -z "${DETECTED_SIGN_ID}" ]]; then
  if [[ "${ISOLATED_DEV_PROFILE}" == "0" || "${OFFLINE}" != "1" ]]; then
    DETECTED_SIGN_ID="$(/usr/bin/security find-identity -v -p codesigning 2>/dev/null | awk -F'"' '/Developer ID Application:/ {print $2; exit}' || true)"
  fi
fi

if [[ "${ISOLATED_DEV_PROFILE}" == "0" ]]; then
  if [[ -z "${DETECTED_SIGN_ID}" || "${DETECTED_SIGN_ID}" == "-" ]]; then
    echo "Error: direct SnailDock.app local upgrade requires a Developer ID Application signing identity in Keychain (or pass --profile <slug> with 'debug' for an isolated ad-hoc dev app)." >&2
    exit 1
  fi
  export APPLE_SIGN_IDENTITY="${DETECTED_SIGN_ID}"
  REQ_POLICY="developer_id_local"
  if [[ "${NOTARIZE}" == "1" ]]; then
    SIGN_MODE_FLAGS+=(--notarize)
    REQ_POLICY="developer_id_notarized"
  fi
else
  DEV_TRUST_FLAGS=(--data-dir "${DATA_DIR}" --bundle-id "${BUNDLE_ID}" --target-app "${TARGET_APP}")
  if [[ -n "${DETECTED_SIGN_ID}" && "${DETECTED_SIGN_ID}" != "-" && ( "${OFFLINE}" != "1" || "${NOTARIZE}" == "1" ) ]]; then
    export APPLE_SIGN_IDENTITY="${DETECTED_SIGN_ID}"
    REQ_POLICY="developer_id_local"
    if [[ "${NOTARIZE}" == "1" ]]; then
      SIGN_MODE_FLAGS+=(--notarize)
      DEV_TRUST_FLAGS+=(--notarize)
      REQ_POLICY="developer_id_notarized"
    fi
  else
    if [[ "${NOTARIZE}" == "1" ]]; then
      echo "Error: --notarize requires a valid Developer ID Application signing identity in Keychain." >&2
      exit 1
    fi
    if [[ "${PROFILE}" != "debug" ]]; then
      echo "Error: 'release' profile requires a Developer ID Application signing identity (ad-hoc signing is restricted to isolated 'debug' dev builds)." >&2
      exit 1
    fi
    unset APPLE_SIGN_IDENTITY || true
    SIGN_MODE_FLAGS+=(--adhoc-dev)
    DEV_TRUST_FLAGS+=(--allow-adhoc-dev)
    REQ_POLICY="isolated_dev_ad_hoc"
  fi
fi

WORKTREE_TARGET="${CARGO_TARGET_DIR:-${ROOT_DIR}/target}"
APP_VERSION="$("${ROOT_DIR}/scripts/bump_patch_version.sh" --print)"
GIT_SHORT="$(git -C "${ROOT_DIR}" rev-parse --short=10 HEAD 2>/dev/null || echo 'nogit')"
COMMIT_SNAP="${GIT_SHORT}"
DIRTY_PORCELAIN="$(git -C "${ROOT_DIR}" status --porcelain 2>/dev/null || true)"
if [[ -n "${DIRTY_PORCELAIN}" ]]; then
  DIRTY_HASH="$(python3 - "${ROOT_DIR}" "${DIRTY_PORCELAIN}" <<'PY'
import hashlib, subprocess, sys
root, status = sys.argv[1], sys.argv[2]
h = hashlib.sha256()
h.update(status.encode("utf-8", errors="replace"))
diff = subprocess.run(["git", "-C", root, "diff", "HEAD"], capture_output=True).stdout
h.update(diff)
print(h.hexdigest()[:8])
PY
)"
  COMMIT_SNAP="${GIT_SHORT}-dirty-${DIRTY_HASH}"
fi
if [[ "${ISOLATED_DEV_PROFILE}" == "1" ]]; then
  LOCAL_BUILD_ID="dev-${DEV_PROFILE_SLUG}-${PROFILE}-${APP_VERSION}-b${NEXT_BUILD}-${COMMIT_SNAP}"
else
  LOCAL_BUILD_ID="local-${PROFILE}-${APP_VERSION}-b${NEXT_BUILD}-${COMMIT_SNAP}"
fi
OUT_DIR="${ROOT_DIR}/dist/builds/${LOCAL_BUILD_ID}"

CARGO_BUILD_ARGS=(build --locked --workspace --target aarch64-apple-darwin --manifest-path "${ROOT_DIR}/Cargo.toml")
if [[ "${PROFILE}" == "release" ]]; then
  CARGO_BUILD_ARGS+=(--release)
fi
if [[ "${OFFLINE}" == "1" ]]; then
  CARGO_BUILD_ARGS+=(--offline)
fi

export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-13.0}"
export SNAILDOCK_BUILD_NUMBER="${NEXT_BUILD}"
export SNAILDOCK_COMMIT_SHA="${COMMIT_SNAP}"
export CARGO_TARGET_DIR="${WORKTREE_TARGET}"

echo "[hot-upgrade] Building local ${PROFILE} binaries (version=${APP_VERSION}, build=${NEXT_BUILD}, commit=${COMMIT_SNAP}, target=$(redact_home_path "${TARGET_APP}"))..."
cargo "${CARGO_BUILD_ARGS[@]}"

BUILT_CLI="${WORKTREE_TARGET}/aarch64-apple-darwin/${PROFILE}/snaildock"
INSTALLED_CLI="${TARGET_APP}/Contents/MacOS/snaildock"
TRUSTED_CLI="${BUILT_CLI}"
LEGACY_V1_INSTALLED="0"
if [[ -x "${INSTALLED_CLI}" ]]; then
  INSTALLED_UPDATE_USAGE="$("${INSTALLED_CLI}" update 2>&1 || true)"
  if [[ "${INSTALLED_UPDATE_USAGE}" == *"|rollback|"* ]]; then
    TRUSTED_CLI="${INSTALLED_CLI}"
  else
    LEGACY_V1_INSTALLED="1"
  fi
fi

# Pre-established trust root MUST NEVER be overwritten or weakened by a candidate build (`B4`).
TRUST_PROFILE_FILE="${TRUST_DIR}/profile.json"
SIGN_KEY_FILE="${TRUST_DIR}/${TRUST_KEY_FILENAME}"
SIGN_PUB_HEX=""

if [[ -f "${TRUST_PROFILE_FILE}" || -f "${SIGN_KEY_FILE}" ]]; then
  if [[ ! -f "${TRUST_PROFILE_FILE}" || ! -f "${SIGN_KEY_FILE}" ]]; then
    ERR_CODE="ERR_LOCAL_TRUST_INCOMPLETE"
    if [[ "${ISOLATED_DEV_PROFILE}" == "1" ]]; then
      ERR_CODE="ERR_DEV_TRUST_INCOMPLETE"
    fi
    echo "Error: incomplete pre-established trust under $(redact_home_path "${TRUST_DIR}") (refusing to regenerate over existing trust root; code=${ERR_CODE})." >&2
    exit 1
  fi
  TRUST_READ_OUT="$(python3 - "${TRUST_PROFILE_FILE}" "${BUNDLE_ID}" "${REQ_POLICY}" "${TARGET_APP}" <<'PY'
import json, os, sys
prof_path, exp_bid, req_pol, exp_target = sys.argv[1:]
home = os.environ.get("HOME", "")
def redact_p(p):
    p = str(p or "")
    return ("~" + p[len(home):]) if home and p.startswith(home) else p
prof = json.load(open(prof_path, "r", encoding="utf-8"))
if prof.get("bundle_id") != exp_bid:
    sys.exit(f"Error: pre-established trust bundle_id '{prof.get('bundle_id')}' != '{exp_bid}' (code=ERR_DEV_TRUST_BUNDLE_MISMATCH)")
existing_target = prof.get("target_app")
if existing_target and existing_target != exp_target:
    sys.exit(
        f"Error: pre-established trust target_app '{redact_p(existing_target)}' != '{redact_p(exp_target)}' (code=ERR_DEV_TRUST_TARGET_MISMATCH)"
    )
rank = dict([("isolated_dev_ad_hoc", 1), ("developer_id_local", 2), ("developer_id_notarized", 3)])
cur_pol = prof.get("apple_signature_policy", "")
if rank.get(req_pol, 0) < rank.get(cur_pol, 0):
    sys.exit(f"Error: refusing to weaken pre-established trust policy '{cur_pol}' with '{req_pol}' (code=ERR_DEV_TRUST_POLICY_DOWNGRADE)")
print(f"{prof['key_id']} {prof.get('public_key_hex', '')}")
PY
)"
  SIGN_KEY_ID="${TRUST_READ_OUT%% *}"
  SIGN_PUB_HEX="${TRUST_READ_OUT#* }"
else
  if [[ "${ISOLATED_DEV_PROFILE}" == "1" ]]; then
    TRUST_JSON="$("${TRUSTED_CLI}" release init-dev-trust "${DEV_TRUST_FLAGS[@]}")"
  else
    DETECTED_TEAM_ID="${SNAILDOCK_APPLE_TEAM_ID:-}"
    if [[ -z "${DETECTED_TEAM_ID}" && -d "${TARGET_APP}" ]]; then
      DETECTED_TEAM_ID="$(/usr/bin/codesign -dvv "${TARGET_APP}" 2>&1 | awk -F= '/^TeamIdentifier=/{if ($2 != "not set") print $2; exit}' || true)"
    fi
    if [[ -z "${DETECTED_TEAM_ID}" && -n "${DETECTED_SIGN_ID}" ]]; then
      DETECTED_TEAM_ID="$(python3 - "${DETECTED_SIGN_ID}" <<'PY'
import re, sys
m = re.search(r"\(([A-Z0-9]{10})\)\s*$", sys.argv[1])
if m:
    print(m.group(1))
PY
      )"
    fi
    LOCAL_TRUST_FLAGS=(--data-dir "${DATA_DIR}" --target-app "${TARGET_APP}")
    if [[ -n "${DETECTED_TEAM_ID}" ]]; then
      LOCAL_TRUST_FLAGS+=(--team-id "${DETECTED_TEAM_ID}")
    fi
    if [[ "${NOTARIZE}" == "1" ]]; then
      LOCAL_TRUST_FLAGS+=(--notarize)
    fi
    TRUST_JSON="$("${TRUSTED_CLI}" release init-local-trust "${LOCAL_TRUST_FLAGS[@]}")"
  fi
  SIGN_KEY_FILE="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["private_key_path"])' "${TRUST_JSON}")"
  SIGN_KEY_ID="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["key_id"])' "${TRUST_JSON}")"
  SIGN_PUB_HEX="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["public_key_hex"])' "${TRUST_JSON}")"
fi

PACK_FLAGS=(
  "${PROFILE}"
  --channel "${CHANNEL}"
  --build "${NEXT_BUILD}"
  --bundle-id "${BUNDLE_ID}"
  --app-name "${APP_NAME}"
  --out-dir "${OUT_DIR}"
  --target-dir "${WORKTREE_TARGET}"
  --skip-build
  --key-id "${SIGN_KEY_ID}"
  --private-key-file "${SIGN_KEY_FILE}"
)
if [[ "${ISOLATED_DEV_PROFILE}" == "0" ]]; then
  PACK_FLAGS+=(
    --local-upgrade
    --release-tag "v${APP_VERSION}"
    --expected-pubkey-spec "${SIGN_KEY_ID}=${SIGN_PUB_HEX}"
  )
fi
if [[ "${OFFLINE}" == "1" ]]; then
  PACK_FLAGS+=(--offline)
fi
if [[ "${#SIGN_MODE_FLAGS[@]}" -gt 0 ]]; then
  PACK_FLAGS+=("${SIGN_MODE_FLAGS[@]}")
fi

echo "[hot-upgrade] Packaging & verifying immutable local candidate in $(redact_home_path "${OUT_DIR}")..."
"${ROOT_DIR}/scripts/bundle_macos_app.sh" "${PACK_FLAGS[@]}"

DMG_PATH="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["dmg_path"])' "${OUT_DIR}/release_outputs.json")"
ENVELOPE_PATH="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["envelope_path"])' "${OUT_DIR}/release_outputs.json")"

IMPORT_ARGS=(update import-local "${DMG_PATH}" "${ENVELOPE_PATH}" --data-dir "${DATA_DIR}" --json)
if [[ "${STAGE_ONLY}" == "1" ]]; then
  IMPORT_ARGS+=(--stage-only)
fi
if [[ "${RELAUNCH_APP}" == "1" ]]; then
  IMPORT_ARGS+=(--relaunch-app)
fi
if [[ "${WAIT}" == "1" ]]; then
  IMPORT_ARGS+=(--wait)
fi

if [[ "${LEGACY_V1_INSTALLED}" == "1" ]]; then
  LEGACY_STATUS_JSON="$(SNAILDOCK_DATA_DIR="${DATA_DIR}" "${INSTALLED_CLI}" update status --data-dir "${DATA_DIR}" --json 2>/dev/null || true)"
  LEGACY_LIVE="$(python3 - "${LEGACY_STATUS_JSON}" <<'PY'
import json, sys
raw = sys.argv[1].strip()
try:
    obj = json.loads(raw) if raw else {}
    print("1" if obj.get("live_probed") is True and int(obj.get("schema_version") or 1) < 2 else "0")
except Exception:
    print("0")
PY
)"
  if [[ "${LEGACY_LIVE}" == "1" ]]; then
    BUILT_CLI_HINT="$(redact_home_path_shell_arg "${BUILT_CLI}")"
    DMG_HINT="$(redact_home_path_shell_arg "${DMG_PATH}")"
    ENV_HINT="$(redact_home_path_shell_arg "${ENVELOPE_PATH}")"
    DATA_DIR_HINT="$(redact_home_path_shell_arg "${DATA_DIR}")"
    echo "[hot-upgrade] Packaged verified v2 baseline candidate (v${APP_VERSION}, build ${NEXT_BUILD}) at $(redact_home_path "${OUT_DIR}")." >&2
    echo "[hot-upgrade] Detected running pre-v2 SnailDock at $(redact_home_path "${TARGET_APP}") (speaks v1 envelope only; skipped submitting v2 envelope to avoid recording schema_unsupported in v1 ledger)." >&2
    echo "[hot-upgrade] Quit the running pre-v2 SnailDock once (Cmd+Q), then complete the one-time v2 baseline cutover without rebuilding:" >&2
    echo "  \"${BUILT_CLI_HINT}\" update import-local \"${DMG_HINT}\" \"${ENV_HINT}\" --data-dir \"${DATA_DIR_HINT}\" --wait" >&2
    exit 2
  fi
  echo "[hot-upgrade] Installed $(redact_home_path "${TARGET_APP}") is pre-v2 and offline; performing one-time v2 baseline cutover via verified local trust..."
fi

echo "[hot-upgrade] Submitting verified local candidate via trusted engine ($(redact_home_path "${TRUSTED_CLI}"))..."
set +e
SNAILDOCK_DATA_DIR="${DATA_DIR}" "${TRUSTED_CLI}" "${IMPORT_ARGS[@]}"
RC=$?
set -e

case "${RC}" in
  0)
    if [[ "${STAGE_ONLY}" == "1" ]]; then
      echo "[hot-upgrade] Staged & verified candidate (build ${NEXT_BUILD}) without activating."
    else
      echo "[hot-upgrade] Completed cleanly (v${APP_VERSION}, build ${NEXT_BUILD}, target=$(redact_home_path "${TARGET_APP}"))."
    fi
    ;;
  2)
    echo "[hot-upgrade] Candidate safely accepted and pending follow-up action (exit 2; see JSON above for tx_id/phase)."
    ;;
  *)
    CLI_HINT="$(redact_home_path_shell_arg "${TRUSTED_CLI}")"
    DATA_DIR_HINT="$(redact_home_path_shell_arg "${DATA_DIR}")"
    echo "[hot-upgrade] Failed (exit ${RC}); inspect actual state before retrying: \"${CLI_HINT}\" update status --data-dir \"${DATA_DIR_HINT}\" && \"${CLI_HINT}\" update doctor --data-dir \"${DATA_DIR_HINT}\"" >&2
    ;;
esac
exit "${RC}"
