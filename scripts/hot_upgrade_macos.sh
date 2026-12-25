#!/usr/bin/env bash
set -euo pipefail

# Seamless 3-Tier Hot-Upgrade for SnailDock on macOS (`docs/design/01-seamless-hot-update-redesign.md`):
# - Default (Tier 1 Shell unified control service — 0ms window disruption, 0 fullscreen Space switches):
#   1. Builds fresh 3-tier dist/SnailDock.app + Ed25519-signed dist/latest-v2.json + latest-v2.json.sig.
#   2. Atomically stages an immutable release slot into `<data_dir>/releases/<ver>-<hash12>/`
#      (including `manifest.json`, `manifest.sig`, helper binaries, and `SnailDock.app`).
#   3. Submits the slot to the running Tier 1 Shell (`snaildock --submit-upgrade <slot_dir>`),
#      which verifies Ed25519 + SHA-256, live-upgrades `muxd` + `cored`, warms up Shadow UI Worker,
#      executes 1-VSync cutover + probation, commits, and atomically syncs the `.app` bundle.
# - Explicit offline mode (`--offline-install` / `--shell-upgrade`):
#   Replaces `/Applications/SnailDock.app` atomically via `snaildock --install-bundle-offline`
#   (no dual-GUI overlap).
#
# Usage:
#   ./scripts/hot_upgrade_macos.sh [release|debug] [--target /Applications/SnailDock.app] \
#       [--force-fullscreen] [--stage-only] [--offline-install|--shell-upgrade] [--no-relaunch]

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
PROFILE="release"
TARGET_APP="/Applications/SnailDock.app"
OFFLINE_INSTALL="false"
STAGE_ONLY="false"
FORCE_FULLSCREEN_FLAG=""
RELAUNCH_FLAG="--relaunch"

while [[ $# -gt 0 ]]; do
  case "$1" in
    release|debug)
      PROFILE="$1"
      shift
      ;;
    --target)
      TARGET_APP="$2"
      shift 2
      ;;
    --offline-install|--shell-upgrade)
      OFFLINE_INSTALL="true"
      shift
      ;;
    --stage-only)
      STAGE_ONLY="true"
      shift
      ;;
    --force-fullscreen)
      FORCE_FULLSCREEN_FLAG="--force-fullscreen"
      shift
      ;;
    --no-relaunch)
      RELAUNCH_FLAG=""
      shift
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

echo "[hot-upgrade] Building 3-tier SnailDock.app (${PROFILE})..."
"${ROOT_DIR}/scripts/bundle_macos_app.sh" "${PROFILE}"

STAGING_APP="${ROOT_DIR}/dist/SnailDock.app"
DATA_DIR="${SNAILDOCK_DATA_DIR:-${HOME}/Library/Application Support/SnailDock}"
RELEASES_DIR="${DATA_DIR}/releases"
mkdir -p "${RELEASES_DIR}"

MANIFEST_JSON="${ROOT_DIR}/dist/latest-v2.json"
MANIFEST_SIG="${ROOT_DIR}/dist/latest-v2.json.sig"
if [[ -z "${SNAILDOCK_ED25519_PRIVATE_KEY_B64:-}" ]]; then
  SNAILDOCK_ALLOW_DEV_LOCAL_UPDATE=1 "${STAGING_APP}/Contents/MacOS/snaildock" --verify-manifest "${MANIFEST_JSON}" "${MANIFEST_SIG}"
else
  "${STAGING_APP}/Contents/MacOS/snaildock" --verify-manifest "${MANIFEST_JSON}" "${MANIFEST_SIG}"
fi

APP_VERSION="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["version"])' "${MANIFEST_JSON}")"
HASH12="$(shasum -a 256 "${MANIFEST_JSON}" | awk '{print substr($1,1,12)}')"
SLOT_NAME="${APP_VERSION}-${HASH12}"
SLOT_DIR="${RELEASES_DIR}/${SLOT_NAME}"
TMP_SLOT_DIR="${RELEASES_DIR}/.staging-${SLOT_NAME}-$$"

rm -rf "${TMP_SLOT_DIR}"
mkdir -p "${TMP_SLOT_DIR}"
cp "${STAGING_APP}/Contents/Helpers/snaildock-ui-worker" "${TMP_SLOT_DIR}/snaildock-ui-worker"
cp "${STAGING_APP}/Contents/Helpers/SnailDockCored.app/Contents/MacOS/snaildock-cored" "${TMP_SLOT_DIR}/snaildock-cored"
cp "${STAGING_APP}/Contents/Helpers/SnailDockMuxd.app/Contents/MacOS/snaildock-muxd" "${TMP_SLOT_DIR}/snaildock-muxd"
cp "${MANIFEST_JSON}" "${TMP_SLOT_DIR}/manifest.json"
cp "${MANIFEST_SIG}" "${TMP_SLOT_DIR}/manifest.sig"
chmod +x "${TMP_SLOT_DIR}/snaildock-ui-worker" "${TMP_SLOT_DIR}/snaildock-cored" "${TMP_SLOT_DIR}/snaildock-muxd"
/usr/bin/ditto "${STAGING_APP}" "${TMP_SLOT_DIR}/SnailDock.app"

rm -rf "${SLOT_DIR}"
mv "${TMP_SLOT_DIR}" "${SLOT_DIR}"
echo "[hot-upgrade] Atomically staged verified immutable release slot: ${SLOT_DIR}"

if [[ "${OFFLINE_INSTALL}" == "true" ]]; then
  TMP_INSTALLER="/tmp/snaildock-offline-installer-$$"
  cp "${STAGING_APP}/Contents/MacOS/snaildock" "${TMP_INSTALLER}"
  chmod +x "${TMP_INSTALLER}"
  trap 'rm -f "${TMP_INSTALLER}"' EXIT
  "${TMP_INSTALLER}" --install-bundle-offline \
    --wait-pid 0 \
    --staging-app "${STAGING_APP}" \
    --target-app "${TARGET_APP}" \
    --expected-version "${APP_VERSION}" \
    ${RELAUNCH_FLAG}
  echo "[hot-upgrade] Bundle updated cleanly at ${TARGET_APP}."
elif [[ "${STAGE_ONLY}" == "true" ]]; then
  echo "[hot-upgrade] Slot staged (--stage-only); submit later via: snaildock --submit-upgrade '${SLOT_DIR}'"
else
  echo "[hot-upgrade] Submitting verified slot ${SLOT_NAME} to running Tier 1 Shell..."
  "${STAGING_APP}/Contents/MacOS/snaildock" --submit-upgrade "${SLOT_DIR}" ${FORCE_FULLSCREEN_FLAG}
  echo "[hot-upgrade] Tier 1 Shell committed v${APP_VERSION} seamlessly."
fi
