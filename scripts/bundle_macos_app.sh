#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
PROFILE="debug"
BUILD_DMG="${SNAILDOCK_BUNDLE_DMG:-0}"
for arg in "$@"; do
  case "${arg}" in
    debug|release)
      PROFILE="${arg}"
      ;;
    --dmg)
      BUILD_DMG="1"
      ;;
    *)
      echo "Usage: $0 [debug|release] [--dmg]" >&2
      exit 1
      ;;
  esac
done
APP_NAME="SnailDock"
APP_BUNDLE="${ROOT_DIR}/dist/${APP_NAME}.app"
CONTENTS_DIR="${APP_BUNDLE}/Contents"
MACOS_DIR="${CONTENTS_DIR}/MacOS"
HELPERS_DIR="${CONTENTS_DIR}/Helpers"
RESOURCES_DIR="${CONTENTS_DIR}/Resources"
SIGN_ID="${APPLE_SIGN_IDENTITY:--}"

# Single-source version from root Cargo.toml ([workspace.package].version)
APP_VERSION="$("${ROOT_DIR}/scripts/bump_patch_version.sh" --print)"
if [[ ! "${APP_VERSION}" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]; then
  echo "Error: failed to parse semantic version x.y.z from ${ROOT_DIR}/Cargo.toml (got '${APP_VERSION}')" >&2
  exit 1
fi
APP_BUILD="${BASH_REMATCH[3]}"

if [[ -n "${MACOSX_DEPLOYMENT_TARGET:-}" ]]; then
  export MACOSX_DEPLOYMENT_TARGET
fi

CARGO_FLAGS=()
if [[ "${SNAILDOCK_CARGO_OFFLINE:-0}" == "1" ]]; then
  CARGO_FLAGS+=(--offline)
fi

if [[ "${PROFILE}" == "release" ]]; then
  cargo build ${CARGO_FLAGS[@]+"${CARGO_FLAGS[@]}"} --workspace --release --manifest-path "${ROOT_DIR}/Cargo.toml"
  TARGET_DIR="${ROOT_DIR}/target/release"
else
  cargo build ${CARGO_FLAGS[@]+"${CARGO_FLAGS[@]}"} --workspace --manifest-path "${ROOT_DIR}/Cargo.toml"
  TARGET_DIR="${ROOT_DIR}/target/debug"
fi

rm -rf "${APP_BUNDLE}"
mkdir -p "${MACOS_DIR}" "${HELPERS_DIR}" "${RESOURCES_DIR}"

# Tier 1 Immortal Window Shell + Hook CLI (Tier 3 daemons live exclusively in Helpers/*.app)
cp "${TARGET_DIR}/snaildock" "${MACOS_DIR}/snaildock"
cp "${TARGET_DIR}/snaildock-hook" "${MACOS_DIR}/snaildock-hook"
chmod +x \
  "${MACOS_DIR}/snaildock" \
  "${MACOS_DIR}/snaildock-hook"

# Tier 2 Baseline Stateless UI Worker (Dock-free, WindowServer-free Metal/IOSurface renderer)
cp "${TARGET_DIR}/snaildock-ui-worker" "${HELPERS_DIR}/snaildock-ui-worker"
chmod +x "${HELPERS_DIR}/snaildock-ui-worker"

# Tier 3a Embedded LSBackgroundOnly helper bundle: SnailDockMuxd.app (PTY multiplexer)
MUXD_HELPER_BUNDLE="${HELPERS_DIR}/SnailDockMuxd.app"
mkdir -p "${MUXD_HELPER_BUNDLE}/Contents/MacOS"
cp "${TARGET_DIR}/snaildock-muxd" "${MUXD_HELPER_BUNDLE}/Contents/MacOS/snaildock-muxd"
chmod +x "${MUXD_HELPER_BUNDLE}/Contents/MacOS/snaildock-muxd"
cat > "${MUXD_HELPER_BUNDLE}/Contents/Info.plist" <<MUXD_PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDisplayName</key>
    <string>SnailDockMuxd</string>
    <key>CFBundleExecutable</key>
    <string>snaildock-muxd</string>
    <key>CFBundleIdentifier</key>
    <string>com.isnailbook.snaildock.muxd</string>
    <key>CFBundleName</key>
    <string>SnailDockMuxd</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${APP_VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${APP_BUILD}</string>
    <key>LSBackgroundOnly</key>
    <true/>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
</dict>
</plist>
MUXD_PLIST

# Zero-bloat relative symlink (58 bytes) so pre-v0.1.5 clients whose bundle verifier checks
# `Contents/MacOS/snaildock-muxd` can hot-upgrade seamlessly in-app without duplicating the binary.
ln -sf "../Helpers/SnailDockMuxd.app/Contents/MacOS/snaildock-muxd" "${MACOS_DIR}/snaildock-muxd"

# Tier 3b Embedded LSBackgroundOnly helper bundle: SnailDockCored.app (Hook/CTL/Media/SQLite coordinator)
CORED_HELPER_BUNDLE="${HELPERS_DIR}/SnailDockCored.app"
mkdir -p "${CORED_HELPER_BUNDLE}/Contents/MacOS"
cp "${TARGET_DIR}/snaildock-cored" "${CORED_HELPER_BUNDLE}/Contents/MacOS/snaildock-cored"
chmod +x "${CORED_HELPER_BUNDLE}/Contents/MacOS/snaildock-cored"
cat > "${CORED_HELPER_BUNDLE}/Contents/Info.plist" <<CORED_PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDisplayName</key>
    <string>SnailDockCored</string>
    <key>CFBundleExecutable</key>
    <string>snaildock-cored</string>
    <key>CFBundleIdentifier</key>
    <string>com.isnailbook.snaildock.cored</string>
    <key>CFBundleName</key>
    <string>SnailDockCored</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${APP_VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${APP_BUILD}</string>
    <key>LSBackgroundOnly</key>
    <true/>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
</dict>
</plist>
CORED_PLIST

cp "${ROOT_DIR}/assets/AppIcon.icns" "${RESOURCES_DIR}/AppIcon.icns"

cat > "${CONTENTS_DIR}/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDisplayName</key>
    <string>SnailDock</string>
    <key>CFBundleExecutable</key>
    <string>snaildock</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIconName</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>com.isnailbook.snaildock</string>
    <key>CFBundleName</key>
    <string>SnailDock</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${APP_VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${APP_BUILD}</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSRequiresAquaSystemAppearance</key>
    <false/>
</dict>
</plist>
PLIST

# Guard against accidental duplicate multi-MB daemon regular files in Contents/MacOS/
# (`snaildock-muxd` is permitted ONLY as a relative symlink to Helpers/SnailDockMuxd.app;
# `snaildock-cored` must not exist in Contents/MacOS/ at all).
if [[ -e "${MACOS_DIR}/snaildock-cored" || -L "${MACOS_DIR}/snaildock-cored" ]]; then
  echo "Error: duplicate daemon binary found at ${MACOS_DIR}/snaildock-cored" >&2
  exit 1
fi
if [[ ! -L "${MACOS_DIR}/snaildock-muxd" || ! -f "${MACOS_DIR}/snaildock-muxd" ]]; then
  echo "Error: expected ${MACOS_DIR}/snaildock-muxd to be a valid relative symlink to Helpers/SnailDockMuxd.app" >&2
  exit 1
fi

# Sign strictly inside-out so `codesign --verify --deep --strict` passes for all 3 tiers.
codesign --force --sign "${SIGN_ID}" "${MUXD_HELPER_BUNDLE}" >/dev/null 2>&1 || true
codesign --force --sign "${SIGN_ID}" "${CORED_HELPER_BUNDLE}" >/dev/null 2>&1 || true
codesign --force --sign "${SIGN_ID}" "${HELPERS_DIR}/snaildock-ui-worker" >/dev/null 2>&1 || true
codesign --force --sign "${SIGN_ID}" "${MACOS_DIR}/snaildock-hook" >/dev/null 2>&1 || true
codesign --force --deep --sign "${SIGN_ID}" "${APP_BUNDLE}" >/dev/null 2>&1 || true

# Emit & Ed25519-sign a local ReleaseManifestV2 alongside dist/SnailDock.app for 3-tier hot-upgrade.
ARCH="$(uname -m)"
if [[ "${ARCH}" == "aarch64" || "${ARCH}" == "arm64" ]]; then
  NORM_ARCH="arm64"
else
  NORM_ARCH="x86_64"
fi
WORKER_SHA="$(shasum -a 256 "${HELPERS_DIR}/snaildock-ui-worker" | awk '{print $1}')"
WORKER_SZ="$(stat -f%z "${HELPERS_DIR}/snaildock-ui-worker")"
CORED_SHA="$(shasum -a 256 "${CORED_HELPER_BUNDLE}/Contents/MacOS/snaildock-cored" | awk '{print $1}')"
CORED_SZ="$(stat -f%z "${CORED_HELPER_BUNDLE}/Contents/MacOS/snaildock-cored")"
MUXD_SHA="$(shasum -a 256 "${MUXD_HELPER_BUNDLE}/Contents/MacOS/snaildock-muxd" | awk '{print $1}')"
MUXD_SZ="$(stat -f%z "${MUXD_HELPER_BUNDLE}/Contents/MacOS/snaildock-muxd")"
BUILT_AT="${SNAILDOCK_BUILT_AT:-$(date -u +%Y-%m-%dT%H:%M:%SZ)}"
UPDATE_TIER="${SNAILDOCK_UPDATE_TIER:-worker_and_daemon}"
ARTIFACT_URL_OVERRIDE="${SNAILDOCK_ARTIFACT_URL:-}"
COMMIT_SHA_META="${SNAILDOCK_COMMIT_SHA:-}"
RELEASE_NOTES_META="${SNAILDOCK_RELEASE_NOTES:-}"
DMG_SHA=""
DMG_SZ="0"
DMG_PATH="${ROOT_DIR}/dist/${APP_NAME}-macos-${NORM_ARCH}.dmg"

if [[ "${BUILD_DMG}" == "1" ]]; then
  DMG_STAGE="${ROOT_DIR}/dist/.dmg-staging-$$"
  rm -rf "${DMG_STAGE}" "${DMG_PATH}"
  mkdir -p "${DMG_STAGE}"
  /usr/bin/ditto "${APP_BUNDLE}" "${DMG_STAGE}/${APP_NAME}.app"
  ln -s /Applications "${DMG_STAGE}/Applications"
  /usr/bin/hdiutil create \
    -volname "${APP_NAME}" \
    -srcfolder "${DMG_STAGE}" \
    -ov \
    -format UDZO \
    "${DMG_PATH}" >/dev/null
  rm -rf "${DMG_STAGE}"
  codesign --force --sign "${SIGN_ID}" "${DMG_PATH}" >/dev/null 2>&1 || true
  DMG_SHA="$(shasum -a 256 "${DMG_PATH}" | awk '{print $1}')"
  DMG_SZ="$(stat -f%z "${DMG_PATH}")"
fi

WORKER_URL="${ARTIFACT_URL_OVERRIDE:-file://${HELPERS_DIR}/snaildock-ui-worker}"
CORED_URL="${ARTIFACT_URL_OVERRIDE:-file://${CORED_HELPER_BUNDLE}/Contents/MacOS/snaildock-cored}"
MUXD_URL="${ARTIFACT_URL_OVERRIDE:-file://${MUXD_HELPER_BUNDLE}/Contents/MacOS/snaildock-muxd}"
DMG_URL="${ARTIFACT_URL_OVERRIDE:-file://${DMG_PATH}}"

python3 - "${ROOT_DIR}/dist/latest-v2.json" \
  "${APP_VERSION}" "${UPDATE_TIER}" "${NORM_ARCH}" "${BUILT_AT}" \
  "${COMMIT_SHA_META}" "${RELEASE_NOTES_META}" \
  "${WORKER_URL}" "${WORKER_SHA}" "${WORKER_SZ}" \
  "${CORED_URL}" "${CORED_SHA}" "${CORED_SZ}" \
  "${MUXD_URL}" "${MUXD_SHA}" "${MUXD_SZ}" \
  "${BUILD_DMG}" "${DMG_URL}" "${DMG_SHA}" "${DMG_SZ}" <<'PY'
import json, sys

(
    out_path,
    version, update_tier, arch, built_at,
    commit_sha, notes,
    worker_url, worker_sha, worker_sz,
    cored_url, cored_sha, cored_sz,
    muxd_url, muxd_sha, muxd_sz,
    build_dmg, dmg_url, dmg_sha, dmg_sz,
) = sys.argv[1:]

manifest = {
    "schema_version": 2,
    "version": version,
    "shell_abi_version": 1,
    "min_shell_version": "0.1.0",
    "min_muxd_protocol": 1,
    "update_tier": update_tier,
    "arch": arch,
}
if commit_sha:
    manifest["commit_sha"] = commit_sha
manifest["published_at"] = built_at
if notes:
    manifest["notes"] = notes

artifacts = {
    "ui_worker": {"url": worker_url, "sha256": worker_sha, "size_bytes": int(worker_sz)},
    "cored": {"url": cored_url, "sha256": cored_sha, "size_bytes": int(cored_sz)},
    "muxd": {"url": muxd_url, "sha256": muxd_sha, "size_bytes": int(muxd_sz)},
}
if build_dmg == "1" and dmg_sha:
    artifacts["shell_app"] = {"url": dmg_url, "sha256": dmg_sha, "size_bytes": int(dmg_sz)}
manifest["artifacts"] = artifacts

with open(out_path, "w", encoding="utf-8") as f:
    json.dump(manifest, f, ensure_ascii=False, indent=2)
    f.write("\n")
PY

if [[ -z "${SNAILDOCK_ED25519_PRIVATE_KEY_B64:-}" && "${GITHUB_ACTIONS:-false}" != "true" ]]; then
  "${MACOS_DIR}/snaildock" --sign-manifest "${ROOT_DIR}/dist/latest-v2.json" "${ROOT_DIR}/dist/latest-v2.json.sig" --dev-key >/dev/null
  SNAILDOCK_ALLOW_DEV_LOCAL_UPDATE=1 "${MACOS_DIR}/snaildock" --verify-manifest "${ROOT_DIR}/dist/latest-v2.json" "${ROOT_DIR}/dist/latest-v2.json.sig" >/dev/null
else
  "${MACOS_DIR}/snaildock" --sign-manifest "${ROOT_DIR}/dist/latest-v2.json" "${ROOT_DIR}/dist/latest-v2.json.sig" >/dev/null
  "${MACOS_DIR}/snaildock" --verify-manifest "${ROOT_DIR}/dist/latest-v2.json" "${ROOT_DIR}/dist/latest-v2.json.sig" >/dev/null
fi

if [[ "${BUILD_DMG}" == "1" ]]; then
  echo "Packaged 3-tier ${APP_BUNDLE} + ${DMG_PATH} (v${APP_VERSION}, Build ${APP_BUILD})"
else
  echo "Packaged 3-tier ${APP_BUNDLE} (v${APP_VERSION}, Build ${APP_BUILD}) + Ed25519-signed dist/latest-v2.json"
fi
