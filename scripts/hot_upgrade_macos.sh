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
# By default, upgrades `/Applications/SnailDock.app` (`com.isnailbook.snaildock`) directly in place
# through the exact same background warmup & dual-window overlap relay as an online GitHub upgrade
# (preserving windows, drafts, and live muxd PTY terminals while keeping the old window interactive
# during build/verify/disk-sync/warmup). Everyday upgrades do NOT require `--relaunch-app` or
# `--restart-shell`; pass `--relaunch-app` when explicitly verifying a build/signature-only candidate,
# or `--profile <slug>` when an isolated `SnailDock Dev <slug>` side-by-side instance is desired.
#
# Usage:
#   ./scripts/hot_upgrade_macos.sh [release|debug] [--offline] [--stage-only] \
#       [--relaunch-app] [--restart-shell] [--notarize] [--wait] [--profile <slug>]
#
# Exit codes:
#   0 = FullyApplied (or Verified when --stage-only)
#   2 = Pending / WaitingSafe / CommittedHandoff / PartialCompatible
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
    --relaunch-app|--restart-shell) RELAUNCH_APP="1"; shift ;;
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
    --force-fullscreen|--skip-signature|--target)
      echo "Error: legacy option '$1' is not supported by the unified Rust update engine (Doc 07 §4.2.2)." >&2
      exit 1
      ;;
    -h|--help)
      sed -n '16,30p' "$0" >&2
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

# Exclusive per-target build/apply lock (allows parallel different worktrees/profiles safely).
LOCK_FILE="${DATA_DIR}/local-build.lock"
exec 9>"${LOCK_FILE}"
if ! python3 -c 'import fcntl, sys; fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)' 2>/dev/null; then
  echo "[hot-upgrade] Waiting for concurrent local build on target '${DEV_PROFILE_SLUG:-SnailDock}'..."
  python3 -c 'import fcntl; fcntl.flock(9, fcntl.LOCK_EX)'
fi

# Allocate monotonic local build number resilient to corrupted counter files (Doc 07 §4.2, R10):
# takes max(build_counter.txt, state.db high_water_build / releases.build, installed Info.plist build) + 1
# and writes atomically so a corrupted counter file NEVER rolls build numbers backwards!
COUNTER_FILE="${TRUST_DIR}/build_counter.txt"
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

# Resolve signing mode:
# - Direct `SnailDock.app` (`stable`) local upgrade ALWAYS requires a valid Developer ID Application
#   identity so bundle signature, Team ID, and macOS TCC permissions match online releases.
# - Isolated `--profile <slug>` dev builds allow ad-hoc signing strictly on `debug`.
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
      echo "Error: 'release' profile requires a Developer ID Application signing identity (ad-hoc signing is restricted to isolated 'debug' dev builds per Doc 07 §4.2)." >&2
      exit 1
    fi
    unset APPLE_SIGN_IDENTITY || true
    SIGN_MODE_FLAGS+=(--adhoc-dev)
    DEV_TRUST_FLAGS+=(--allow-adhoc-dev)
    REQ_POLICY="isolated_dev_ad_hoc"
  fi
fi

# Worktree-isolated Cargo target dir & dirty-tree-bound immutable output dir.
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

# Check whether an already-installed `${TARGET_APP}/Contents/MacOS/snaildock` supports the unified v1
# update engine + local trust commands WITHOUT executing the binary (avoids launching legacy pre-v1 GUIs).
INSTALLED_CLI_SUPPORTS_V1="0"
INSTALLED_CLI_SUPPORTS_LOCAL_TRUST="0"
INSTALLED_CLI_SUPPORTS_RELAUNCH_FLAG="0"
if [[ -x "${TARGET_APP}/Contents/MacOS/snaildock" ]]; then
  INSTALLED_CAPS="$(python3 - "${TARGET_APP}/Contents/MacOS/snaildock" <<'PY'
import sys
data = open(sys.argv[1], "rb").read()
v1 = "1" if b"update_import_local" in data else "0"
lt = "1" if b"init-local-trust" in data else "0"
ra = "1" if b"--relaunch-app" in data else "0"
print(f"{v1} {lt} {ra}")
PY
)"
  read -r INSTALLED_CLI_SUPPORTS_V1 INSTALLED_CLI_SUPPORTS_LOCAL_TRUST INSTALLED_CLI_SUPPORTS_RELAUNCH_FLAG <<<"${INSTALLED_CAPS}"
fi

# Pre-established trust root MUST NOT be overwritten or mutated by a newly compiled candidate CLI!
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
  BOOTSTRAP_TRUST_CLI="${BUILT_CLI}"
  if [[ "${ISOLATED_DEV_PROFILE}" == "1" ]]; then
    if [[ "${INSTALLED_CLI_SUPPORTS_V1}" == "1" ]]; then
      BOOTSTRAP_TRUST_CLI="${TARGET_APP}/Contents/MacOS/snaildock"
    fi
    TRUST_JSON="$("${BOOTSTRAP_TRUST_CLI}" release init-dev-trust "${DEV_TRUST_FLAGS[@]}")"
  else
    if [[ "${INSTALLED_CLI_SUPPORTS_LOCAL_TRUST}" == "1" ]]; then
      BOOTSTRAP_TRUST_CLI="${TARGET_APP}/Contents/MacOS/snaildock"
    fi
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
    TRUST_JSON="$("${BOOTSTRAP_TRUST_CLI}" release init-local-trust "${LOCAL_TRUST_FLAGS[@]}")"
  fi
  SIGN_KEY_FILE="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["private_key_path"])' "${TRUST_JSON}")"
  SIGN_KEY_ID="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["key_id"])' "${TRUST_JSON}")"
  SIGN_PUB_HEX="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["public_key_hex"])' "${TRUST_JSON}")"
fi

# Package signed .app + UDZO DMG + signed snaildock-release.json via the unified packager.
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

# Prefer already-installed trusted App CLI when it already supports the 2-process 3-component engine
# (`INSTALLED_CLI_SUPPORTS_RELAUNCH_FLAG == "1"`); during the one-time migration from a legacy
# 4-process build (`ui_worker` + `cored`), use `${BUILT_CLI}` against the pre-established trust root.
TRUSTED_CLI="${BUILT_CLI}"
if [[ "${INSTALLED_CLI_SUPPORTS_V1}" == "1" && "${INSTALLED_CLI_SUPPORTS_RELAUNCH_FLAG}" == "1" ]]; then
  if [[ "${ISOLATED_DEV_PROFILE}" == "1" || "${INSTALLED_CLI_SUPPORTS_LOCAL_TRUST}" == "1" ]]; then
    TRUSTED_CLI="${TARGET_APP}/Contents/MacOS/snaildock"
  fi
fi

# One-time migration bridge when upgrading from a pre-2-process 4-process installation (`ui_worker` /
# `cored` present on disk or in live `runtime_components`): gracefully retire legacy Shell / ui-worker /
# cored processes while keeping `snaildock-muxd` and ALL live PTY / Agent sessions running untouched,
# then bootstrap-install and launch the unified 2-process `App` bundle cleanly!
IS_LEGACY_4PROC="0"
if [[ "${INSTALLED_CLI_SUPPORTS_V1}" == "1" && "${INSTALLED_CLI_SUPPORTS_RELAUNCH_FLAG}" == "0" && -d "${TARGET_APP}" ]]; then
  IS_LEGACY_4PROC="1"
fi
if [[ "${IS_LEGACY_4PROC}" == "0" && -S "${DATA_DIR}/snaildock-shell-ctl-v1.sock" ]]; then
  LIVE_STATUS_JSON="$(SNAILDOCK_DATA_DIR="${DATA_DIR}" "${TRUSTED_CLI}" update status --data-dir "${DATA_DIR}" --json 2>/dev/null || true)"
  if [[ -n "${LIVE_STATUS_JSON}" ]]; then
    IS_LEGACY_4PROC="$(python3 - "${LIVE_STATUS_JSON}" <<'PY' 2>/dev/null || echo "0"
import json, sys
snap = json.loads(sys.argv[1])
roles = {c.get("role", "") for c in (snap.get("runtime_components") or [])}
print("1" if ("ui_worker" in roles or "cored" in roles) else "0")
PY
    )"
  fi
fi

if [[ "${IS_LEGACY_4PROC}" == "1" ]]; then
  TRUSTED_CLI="${BUILT_CLI}"
  if [[ "${STAGE_ONLY}" == "1" ]]; then
    IMPORT_ARGS=(update import-local "${DMG_PATH}" "${ENVELOPE_PATH}" --data-dir "${DATA_DIR}" --shell-ctl-socket "${DATA_DIR}/update/.legacy-4proc-stage.sock" --stage-only --json)
  else
    echo "[hot-upgrade] One-time 4-process -> 2-process migration: retiring legacy Shell/ui-worker/cored while keeping snaildock-muxd and all live terminal/Agent tasks running..."
    LEGACY_PIDS="$(python3 - "${TARGET_APP}" "${DATA_DIR}" <<'PY'
import os, subprocess, sys
target_app = os.path.realpath(sys.argv[1])
data_dir = os.path.realpath(sys.argv[2])
out = subprocess.check_output(["/bin/ps", "-axo", "pid=,command="], encoding="utf-8", errors="replace")
pids = []
for line in out.splitlines():
    parts = line.strip().split(None, 1)
    if len(parts) != 2:
        continue
    pid_s, cmd = parts
    if "snaildock-muxd" in cmd or "SnailDockMuxd.app" in cmd:
        continue
    if (
        cmd.startswith(target_app + "/Contents/MacOS/snaildock")
        or (target_app + "/Contents/Helpers/SnailDockCored.app") in cmd
        or ("snaildock-ui-worker" in cmd and (target_app in cmd or data_dir in cmd))
        or ("snaildock-cored" in cmd and (target_app in cmd or data_dir in cmd))
    ):
        pids.append(pid_s)
print(" ".join(pids))
PY
    )"
    if [[ -n "${LEGACY_PIDS}" ]]; then
      # shellcheck disable=SC2086
      kill -TERM ${LEGACY_PIDS} 2>/dev/null || true
      for _ in $(seq 1 60); do
        STILL_ALIVE="0"
        for p in ${LEGACY_PIDS}; do
          if kill -0 "${p}" 2>/dev/null; then
            STILL_ALIVE="1"
            break
          fi
        done
        [[ "${STILL_ALIVE}" == "0" ]] && break
        sleep 0.1
      done
    fi
    rm -f "${DATA_DIR}/snaildock-shell-ctl-v1.sock" "${DATA_DIR}/snaildock-cored-v1.sock" 2>/dev/null || true
    IMPORT_ARGS=(update import-local "${DMG_PATH}" "${ENVELOPE_PATH}" --data-dir "${DATA_DIR}" --json)
    if [[ "${WAIT}" == "1" ]]; then
      IMPORT_ARGS+=(--wait)
    fi
  fi
else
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
fi

# One-time seamless bridge when upgrading an already-running pre-v1 SnailDock (<= v0.1.6, which lacks
# `UpdateImportLocal` on `snaildock-shell-ctl-v1.sock`):
LEGACY_BRIDGE_NOTICE="0"
if [[ "${INSTALLED_CLI_SUPPORTS_V1}" == "0" && -d "${TARGET_APP}" ]]; then
  LEGACY_SHELL_PID="$(python3 - "${TARGET_APP}/Contents/MacOS/snaildock" <<'PY'
import os, subprocess, sys
target_exe = os.path.realpath(sys.argv[1])
out = subprocess.check_output(["/bin/ps", "-axo", "pid=,command="], text=True)
for line in out.splitlines():
    parts = line.strip().split(None, 1)
    if len(parts) != 2:
        continue
    pid_s, cmd = parts
    if cmd == target_exe or cmd.startswith(target_exe + " "):
        print(pid_s)
        break
PY
  )"
  if [[ "${STAGE_ONLY}" == "1" ]]; then
    IMPORT_ARGS+=(--shell-ctl-socket "${DATA_DIR}/update/.legacy-stage-only.sock")
  elif [[ -n "${LEGACY_SHELL_PID}" ]]; then
    if [[ "${RELAUNCH_APP}" == "1" ]]; then
      echo "[hot-upgrade] Stopping pre-v1 SnailDock Shell (pid=${LEGACY_SHELL_PID}; live muxd terminal sessions preserved)..."
      kill -TERM "${LEGACY_SHELL_PID}" 2>/dev/null || true
      for _ in $(seq 1 100); do
        kill -0 "${LEGACY_SHELL_PID}" 2>/dev/null || break
        sleep 0.1
      done
      rm -f "${DATA_DIR}/snaildock-shell-ctl-v1.sock" 2>/dev/null || true
    else
      # Replace `/Applications/SnailDock.app` atomically on disk while keeping the open pre-v1 window alive!
      IMPORT_ARGS+=(--shell-ctl-socket "${DATA_DIR}/update/.legacy-sync-disk.sock" --no-launch)
      LEGACY_BRIDGE_NOTICE="1"
    fi
  else
    rm -f "${DATA_DIR}/snaildock-shell-ctl-v1.sock" 2>/dev/null || true
  fi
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
    if [[ "${LEGACY_BRIDGE_NOTICE}" == "1" ]]; then
      echo "[hot-upgrade] Upgraded $(redact_home_path "${TARGET_APP}") on disk to v${APP_VERSION} (build ${NEXT_BUILD}). Restart SnailDock (or run './scripts/hot_upgrade_macos.sh --relaunch-app --wait') once to enter the unified 2-process App."
    else
      echo "[hot-upgrade] Candidate safely accepted and pending follow-up action (exit 2; see JSON above for tx_id/phase)."
    fi
    ;;
  *)
    CLI_HINT="$(redact_home_path_shell_arg "${TRUSTED_CLI}")"
    DATA_DIR_HINT="$(redact_home_path_shell_arg "${DATA_DIR}")"
    echo "[hot-upgrade] Failed (exit ${RC}); inspect actual state before retrying: \"${CLI_HINT}\" update status --data-dir \"${DATA_DIR_HINT}\" && \"${CLI_HINT}\" update doctor --data-dir \"${DATA_DIR_HINT}\"" >&2
    ;;
esac
exit "${RC}"
