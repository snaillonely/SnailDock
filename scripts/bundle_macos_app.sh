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
APP_VERSION="$(awk -F'"' '
  /^\[workspace\.package\]/ { in_ws=1; next }
  /^\[/ { in_ws=0 }
  in_ws && /^[[:space:]]*version[[:space:]]*=/ { print $2; exit }
' "${ROOT_DIR}/Cargo.toml")"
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

# Tier 1 Immortal Window Shell + Hook CLI + compat daemon copies
cp "${TARGET_DIR}/snaildock" "${MACOS_DIR}/snaildock"
cp "${TARGET_DIR}/snaildock-hook" "${MACOS_DIR}/snaildock-hook"
cp "${TARGET_DIR}/snaildock-muxd" "${MACOS_DIR}/snaildock-muxd"
cp "${TARGET_DIR}/snaildock-cored" "${MACOS_DIR}/snaildock-cored"
chmod +x \
  "${MACOS_DIR}/snaildock" \
  "${MACOS_DIR}/snaildock-hook" \
  "${MACOS_DIR}/snaildock-muxd" \
  "${MACOS_DIR}/snaildock-cored"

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

# Sign strictly inside-out so `codesign --verify --deep --strict` passes for all 3 tiers.
codesign --force --sign "${SIGN_ID}" "${MUXD_HELPER_BUNDLE}" >/dev/null 2>&1 || true
codesign --force --sign "${SIGN_ID}" "${CORED_HELPER_BUNDLE}" >/dev/null 2>&1 || true
codesign --force --sign "${SIGN_ID}" "${HELPERS_DIR}/snaildock-ui-worker" >/dev/null 2>&1 || true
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
BUILT_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
SHELL_APP_JSON=""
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
  SHELL_APP_JSON=",
    \"shell_app\": {
      \"url\": \"file://${DMG_PATH}\",
      \"sha256\": \"${DMG_SHA}\",
      \"size_bytes\": ${DMG_SZ}
    }"
fi

cat > "${ROOT_DIR}/dist/latest-v2.json" <<MANIFEST
{
  "schema_version": 2,
  "version": "${APP_VERSION}",
  "shell_abi_version": 1,
  "min_shell_version": "0.1.0",
  "min_muxd_protocol": 1,
  "update_tier": "worker_and_daemon",
  "arch": "${NORM_ARCH}",
  "published_at": "${BUILT_AT}",
  "artifacts": {
    "ui_worker": {
      "url": "file://${HELPERS_DIR}/snaildock-ui-worker",
      "sha256": "${WORKER_SHA}",
      "size_bytes": ${WORKER_SZ}
    },
    "cored": {
      "url": "file://${CORED_HELPER_BUNDLE}/Contents/MacOS/snaildock-cored",
      "sha256": "${CORED_SHA}",
      "size_bytes": ${CORED_SZ}
    },
    "muxd": {
      "url": "file://${MUXD_HELPER_BUNDLE}/Contents/MacOS/snaildock-muxd",
      "sha256": "${MUXD_SHA}",
      "size_bytes": ${MUXD_SZ}
    }${SHELL_APP_JSON}
  }
}
MANIFEST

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
