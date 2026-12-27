#!/usr/bin/env bash
set -euo pipefail
set +x
unset BASH_XTRACEFD 2>/dev/null || true

redact_home_path() {
  local p="$1"
  if [[ -n "${HOME:-}" ]]; then
    printf '%s' "${p/#${HOME}/\~}"
  else
    printf '%s' "${p}"
  fi
}

# Local P0 one-command dev build, sign, package, and unified update workflow (Doc 07 §4.2).
#
# Uses an isolated SnailDock Dev profile so personal `/Applications/SnailDock.app` (stable)
# and its production data/Agent sessions are NEVER modified implicitly.
#
# Usage:
#   ./scripts/hot_upgrade_macos.sh [release|debug] [--offline] [--stage-only] \
#       [--restart-shell] [--notarize] [--wait] [--profile <slug>]
#
# Exit codes (Doc 07 §4.2.2):
#   0 = FullyApplied (or Verified when --stage-only)
#   2 = Pending / WaitingSafe / RuntimeCommittedBundlePending / AwaitingShellRestart / PartialCompatible
#   1 = Build, signing, verification, install error, or RecoveryRequired (inspect `update status`/`doctor`)

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
PROFILE="release"
OFFLINE="0"
STAGE_ONLY="0"
RESTART_SHELL="0"
NOTARIZE="0"
WAIT="0"
DEV_PROFILE_SLUG=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    release|debug) PROFILE="$1"; shift ;;
    --offline) OFFLINE="1"; shift ;;
    --stage-only) STAGE_ONLY="1"; shift ;;
    --restart-shell) RESTART_SHELL="1"; shift ;;
    --notarize) NOTARIZE="1"; shift ;;
    --wait) WAIT="1"; shift ;;
    --profile) DEV_PROFILE_SLUG="$2"; shift 2 ;;
    --force-fullscreen|--skip-signature|--target)
      echo "Error: legacy option '$1' is not supported by the unified Rust update engine (Doc 07 §4.2.2)." >&2
      exit 1
      ;;
    -h|--help)
      sed -n '3,16p' "$0" >&2
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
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
  APP_NAME="SnailDock Dev ${DEV_PROFILE_SLUG}"
  BUNDLE_ID="com.isnailbook.snaildock.dev.${DEV_PROFILE_SLUG}"
  DATA_DIR="${HOME}/Library/Application Support/SnailDockDev-${DEV_PROFILE_SLUG}"
else
  APP_NAME="SnailDock Dev"
  BUNDLE_ID="com.isnailbook.snaildock.dev"
  DATA_DIR="${HOME}/Library/Application Support/SnailDockDev"
fi

TARGET_APP="${HOME}/Applications/${APP_NAME}.app"
mkdir -p "${HOME}/Applications" "${DATA_DIR}/dev-trust"

# Exclusive per-profile build/apply lock (allows parallel different worktrees/profiles safely).
LOCK_FILE="${DATA_DIR}/dev-build.lock"
exec 9>"${LOCK_FILE}"
if ! python3 -c 'import fcntl, sys; fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)' 2>/dev/null; then
  echo "[hot-upgrade] Waiting for concurrent local build on profile '${DEV_PROFILE_SLUG:-default}'..."
  python3 -c 'import fcntl; fcntl.flock(9, fcntl.LOCK_EX)'
fi

# Allocate monotonic local dev build number resilient to corrupted counter files (Doc 07 §4.2, R10):
# takes max(build_counter.txt, state.db high_water_build / releases.build, installed Info.plist build) + 1
# and writes atomically so a corrupted counter file NEVER rolls build numbers backwards!
COUNTER_FILE="${DATA_DIR}/dev-trust/build_counter.txt"
STATE_DB="${DATA_DIR}/update/state.db"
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
        # Preserve corrupt file for diagnostics rather than silently resetting to 0!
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

# Resolve signing mode per Doc 07 §4.2 & R10:
# - Prefer Developer ID Application in Keychain.
# - Ad-hoc signing is strictly restricted to isolated `debug` dev builds; `release` without
#   Developer ID (or `--notarize` without Developer ID) MUST fail closed!
SIGN_MODE_FLAGS=()
DEV_TRUST_FLAGS=(--data-dir "${DATA_DIR}" --bundle-id "${BUNDLE_ID}" --target-app "${TARGET_APP}")
DETECTED_SIGN_ID="${APPLE_SIGN_IDENTITY:-}"

if [[ -z "${DETECTED_SIGN_ID}" && "${OFFLINE}" != "1" ]]; then
  DETECTED_SIGN_ID="$(/usr/bin/security find-identity -v -p codesigning 2>/dev/null | awk -F'"' '/Developer ID Application:/ {print $2; exit}' || true)"
fi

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
    echo "Error: 'release' profile requires a Developer ID Application signing identity (ad-hoc signing is restricted to isolated 'debug' dev builds per Doc 07 §4.2)." >&2
    exit 1
  fi
  unset APPLE_SIGN_IDENTITY || true
  SIGN_MODE_FLAGS+=(--adhoc-dev)
  DEV_TRUST_FLAGS+=(--allow-adhoc-dev)
  REQ_POLICY="isolated_dev_ad_hoc"
fi

# Worktree-isolated Cargo target dir & dirty-tree-bound immutable output dir (Doc 07 §4.2, R10).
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
LOCAL_BUILD_ID="dev-${DEV_PROFILE_SLUG:-default}-${PROFILE}-${APP_VERSION}-b${NEXT_BUILD}-${COMMIT_SNAP}"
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

echo "[hot-upgrade] Building local ${PROFILE} binaries (version=${APP_VERSION}, dev-build=${NEXT_BUILD}, commit=${COMMIT_SNAP}, profile=${DEV_PROFILE_SLUG:-default})..."
cargo "${CARGO_BUILD_ARGS[@]}"

BUILT_CLI="${WORKTREE_TARGET}/aarch64-apple-darwin/${PROFILE}/snaildock"

# Pre-established dev trust root MUST NOT be overwritten or mutated by a newly compiled candidate CLI (R10)!
# Read existing trust profile read-only when present; only run `init-dev-trust` on true first-time bootstrap.
TRUST_PROFILE_FILE="${DATA_DIR}/dev-trust/profile.json"
DEV_KEY_FILE="${DATA_DIR}/dev-trust/dev-ed25519.pkcs8"
if [[ -f "${TRUST_PROFILE_FILE}" || -f "${DEV_KEY_FILE}" ]]; then
  if [[ ! -f "${TRUST_PROFILE_FILE}" || ! -f "${DEV_KEY_FILE}" ]]; then
    echo "Error: incomplete pre-established dev trust under $(redact_home_path "${DATA_DIR}/dev-trust") (refusing to regenerate over existing trust root; code=ERR_DEV_TRUST_INCOMPLETE)." >&2
    exit 1
  fi
  DEV_KEY_ID="$(python3 - "${TRUST_PROFILE_FILE}" "${BUNDLE_ID}" "${REQ_POLICY}" "${TARGET_APP}" <<'PY'
import json, os, sys
prof_path, exp_bid, req_pol, exp_target = sys.argv[1:]
home = os.environ.get("HOME", "")
def redact_p(p):
    p = str(p or "")
    return ("~" + p[len(home):]) if home and p.startswith(home) else p
prof = json.load(open(prof_path, "r", encoding="utf-8"))
if prof.get("bundle_id") != exp_bid:
    sys.exit(f"Error: pre-established dev trust bundle_id '{prof.get('bundle_id')}' != '{exp_bid}' (code=ERR_DEV_TRUST_BUNDLE_MISMATCH)")
existing_target = prof.get("target_app")
if existing_target and existing_target != exp_target:
    sys.exit(
        f"Error: pre-established dev trust target_app '{redact_p(existing_target)}' != '{redact_p(exp_target)}' (code=ERR_DEV_TRUST_TARGET_MISMATCH)"
    )
rank = {"isolated_dev_ad_hoc": 1, "developer_id_local": 2, "developer_id_notarized": 3}
cur_pol = prof.get("apple_signature_policy", "")
if rank.get(req_pol, 0) < rank.get(cur_pol, 0):
    sys.exit(f"Error: refusing to weaken pre-established dev trust policy '{cur_pol}' with '{req_pol}' (code=ERR_DEV_TRUST_POLICY_DOWNGRADE)")
print(prof["key_id"])
PY
)"
else
  BOOTSTRAP_TRUST_CLI="${BUILT_CLI}"
  if [[ -x "${TARGET_APP}/Contents/MacOS/snaildock" ]]; then
    BOOTSTRAP_TRUST_CLI="${TARGET_APP}/Contents/MacOS/snaildock"
  fi
  TRUST_JSON="$("${BOOTSTRAP_TRUST_CLI}" release init-dev-trust "${DEV_TRUST_FLAGS[@]}")"
  DEV_KEY_FILE="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["private_key_path"])' "${TRUST_JSON}")"
  DEV_KEY_ID="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["key_id"])' "${TRUST_JSON}")"
fi

# Package signed .app + UDZO DMG + signed snaildock-release.json via the unified packager.
PACK_FLAGS=(
  "${PROFILE}"
  --channel dev
  --build "${NEXT_BUILD}"
  --bundle-id "${BUNDLE_ID}"
  --app-name "${APP_NAME}"
  --out-dir "${OUT_DIR}"
  --target-dir "${WORKTREE_TARGET}"
  --skip-build
  --key-id "${DEV_KEY_ID}"
  --private-key-file "${DEV_KEY_FILE}"
)
if [[ "${OFFLINE}" == "1" ]]; then
  PACK_FLAGS+=(--offline)
fi
PACK_FLAGS+=("${SIGN_MODE_FLAGS[@]}")

echo "[hot-upgrade] Packaging & verifying immutable local candidate in $(redact_home_path "${OUT_DIR}")..."
"${ROOT_DIR}/scripts/bundle_macos_app.sh" "${PACK_FLAGS[@]}"

DMG_PATH="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["dmg_path"])' "${OUT_DIR}/release_outputs.json")"
ENVELOPE_PATH="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["envelope_path"])' "${OUT_DIR}/release_outputs.json")"

# Prefer already-installed trusted Dev Shell CLI when present; bootstrap with freshly built CLI otherwise.
TRUSTED_CLI="${BUILT_CLI}"
if [[ -x "${TARGET_APP}/Contents/MacOS/snaildock" ]]; then
  TRUSTED_CLI="${TARGET_APP}/Contents/MacOS/snaildock"
fi

IMPORT_ARGS=(update import-local "${DMG_PATH}" "${ENVELOPE_PATH}" --data-dir "${DATA_DIR}" --json)
if [[ "${STAGE_ONLY}" == "1" ]]; then
  IMPORT_ARGS+=(--stage-only)
fi
if [[ "${RESTART_SHELL}" == "1" ]]; then
  IMPORT_ARGS+=(--restart-shell)
fi
if [[ "${WAIT}" == "1" ]]; then
  IMPORT_ARGS+=(--wait)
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
      echo "[hot-upgrade] Completed cleanly (v${APP_VERSION}, dev build ${NEXT_BUILD}, target=$(redact_home_path "${TARGET_APP}"))."
    fi
    ;;
  2)
    echo "[hot-upgrade] Candidate safely accepted and pending follow-up action (exit 2; see JSON above for tx_id/phase)."
    ;;
  *)
    echo "[hot-upgrade] Failed (exit ${RC}); inspect actual state before retrying: $(redact_home_path "${TRUSTED_CLI}") update status --data-dir \"$(redact_home_path "${DATA_DIR}")\" && $(redact_home_path "${TRUSTED_CLI}") update doctor --data-dir \"$(redact_home_path "${DATA_DIR}")\"" >&2
    ;;
esac
exit "${RC}"
