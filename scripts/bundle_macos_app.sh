#!/usr/bin/env bash
set -euo pipefail
set +x
unset BASH_XTRACEFD 2>/dev/null || true

# Unified fail-closed macOS packager for SnailDock (Doc 07 §4.1 & §4.2).
# Shared by GitHub Actions `stable` releases AND local `dev` builds.

redact_home_path() {
  local p="$1"
  if [[ -n "${HOME:-}" ]]; then
    local tilde='~'
    printf '%s' "${p/#${HOME}/${tilde}}"
  else
    printf '%s' "${p}"
  fi
}

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
PROFILE="release"
CHANNEL="dev"
BUILD_NUMBER=""
BUNDLE_ID=""
APP_NAME=""
RELEASE_TAG=""
OUT_DIR=""
TARGET_DIR_OVERRIDE=""
OFFLINE="0"
NOTARIZE="0"
ADHOC_DEV="0"
SKIP_BUILD="0"
LOCAL_UPGRADE="0"
DEFER_ENVELOPE_SIGNING="0"
EXPECTED_BUILD_MANIFEST=""
EXPECTED_PUBKEY_SPEC=""
KEY_ID=""
PRIVATE_KEY_FILE=""
PRIVATE_KEY_ENV=""
APPLE_TEAM_OVERRIDE="${SNAILDOCK_APPLE_TEAM_ID:-}"

run_scrubbed_no_secrets() {
  local -a unset_args=(
    -u SNAILDOCK_ED25519_PRIVATE_KEY_B64
    -u APPLE_CERTIFICATE_P12_BASE64
    -u APPLE_CERTIFICATE_PASSWORD
    -u APPLE_SIGN_IDENTITY
    -u APPLE_SIGNING_KEYCHAIN_PATH
    -u APPLE_NOTARY_KEY_BASE64
    -u APPLE_NOTARY_KEY_PATH
    -u APPLE_NOTARY_KEY_ID
    -u APPLE_NOTARY_ISSUER_ID
    -u APPLE_NOTARY_KEYCHAIN_PROFILE
    -u GH_TOKEN
    -u GITHUB_TOKEN
  )
  if [[ -n "${PRIVATE_KEY_ENV}" ]]; then
    unset_args+=(-u "${PRIVATE_KEY_ENV}")
  fi
  env "${unset_args[@]}" "$@"
}

usage() {
  cat >&2 <<'EOF'
Usage: bundle_macos_app.sh [release|debug] [options]
  --channel <stable|dev>              Release channel (default: dev)
  --build <N>                         Monotonic positive integer build number
  --bundle-id <id>                    Override CFBundleIdentifier
  --app-name <name>                   Override .app display/bundle name (without .app)
  --release-tag <tag>                 Release tag bound into signed envelope
  --out-dir <dir>                     Isolated output directory (default: dist/builds/<id>)
  --target-dir <dir>                  Custom Cargo target dir
  --offline                           Pass --offline to cargo (incompatible with --notarize)
  --notarize                          Require Apple Developer ID + Hardened Runtime + Notarization (.app & .dmg)
  --adhoc-dev                         Isolated local dev ad-hoc signing (FORBIDDEN on stable or with --notarize)
  --local-upgrade                     Local Developer ID direct upgrade for SnailDock.app (allows local git tree & target dir)
  --skip-build                        Skip cargo build (expect binaries already present in target dir)
  --expected-build-manifest <path>    Verify source commit & binary SHA-256 digests before Apple signing (S01)
  --expected-pubkey-spec <spec>       Explicit Ed25519 key_id=pubkey_hex spec passed to sign_release_envelope.py
  --defer-envelope-signing            Produce verified unsigned_release_payload.json without Ed25519 key (S01)
  --key-id <id>                       Ed25519 signing key_id
  --private-key-file <path>           Raw PKCS#8 Ed25519 private key file
  --private-key-env <ENV_VAR>         Base64 PKCS#8 Ed25519 private key env var
EOF
  exit 1
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    release|debug) PROFILE="$1"; shift ;;
    --channel) CHANNEL="$2"; shift 2 ;;
    --build) BUILD_NUMBER="$2"; shift 2 ;;
    --bundle-id) BUNDLE_ID="$2"; shift 2 ;;
    --app-name) APP_NAME="$2"; shift 2 ;;
    --release-tag) RELEASE_TAG="$2"; shift 2 ;;
    --out-dir) OUT_DIR="$2"; shift 2 ;;
    --target-dir) TARGET_DIR_OVERRIDE="$2"; shift 2 ;;
    --offline) OFFLINE="1"; shift ;;
    --notarize) NOTARIZE="1"; shift ;;
    --adhoc-dev) ADHOC_DEV="1"; shift ;;
    --local-upgrade) LOCAL_UPGRADE="1"; shift ;;
    --skip-build) SKIP_BUILD="1"; shift ;;
    --expected-build-manifest) EXPECTED_BUILD_MANIFEST="$2"; shift 2 ;;
    --expected-pubkey-spec) EXPECTED_PUBKEY_SPEC="$2"; shift 2 ;;
    --defer-envelope-signing) DEFER_ENVELOPE_SIGNING="1"; shift ;;
    --key-id) KEY_ID="$2"; shift 2 ;;
    --private-key-file) PRIVATE_KEY_FILE="$2"; shift 2 ;;
    --private-key-env) PRIVATE_KEY_ENV="$2"; shift 2 ;;
    -h|--help) usage ;;
    *) echo "Unknown argument: $1" >&2; usage ;;
  esac
done

if [[ "${CHANNEL}" != "stable" && "${CHANNEL}" != "dev" ]]; then
  echo "Error: --channel must be 'stable' or 'dev' (got '${CHANNEL}')" >&2
  exit 1
fi

if [[ "${OFFLINE}" == "1" && "${NOTARIZE}" == "1" ]]; then
  echo "Error: --offline and --notarize are incompatible (Apple notarization requires network access)." >&2
  exit 1
fi

if [[ "${DEFER_ENVELOPE_SIGNING}" == "1" ]]; then
  if [[ -n "${PRIVATE_KEY_FILE}" || -n "${PRIVATE_KEY_ENV}" || -n "${SNAILDOCK_ED25519_PRIVATE_KEY_B64:-}" ]]; then
    echo "Error: --defer-envelope-signing forbids passing Ed25519 private keys or SNAILDOCK_ED25519_PRIVATE_KEY_B64 in the Apple signing environment (S01)." >&2
    exit 1
  fi
fi

if [[ "${CHANNEL}" == "stable" ]]; then
  if [[ "${LOCAL_UPGRADE}" != "1" ]]; then
    NOTARIZE="1"
  fi
  if [[ "${ADHOC_DEV}" == "1" ]]; then
    echo "Error: --adhoc-dev is strictly forbidden on stable channel." >&2
    exit 1
  fi
  if [[ "${SKIP_BUILD}" != "1" ]]; then
    echo "Error: --channel stable forbids running 'cargo build' inside the signing packager (S01); build in a credential-free step first and pass --skip-build." >&2
    exit 1
  fi
  BUNDLE_ID="${BUNDLE_ID:-com.isnailbook.snaildock}"
  APP_NAME="${APP_NAME:-SnailDock}"
  KEY_ID="${KEY_ID:-release-2026}"
  if [[ "${DEFER_ENVELOPE_SIGNING}" != "1" && -z "${PRIVATE_KEY_FILE}" && -z "${PRIVATE_KEY_ENV}" ]]; then
    PRIVATE_KEY_ENV="SNAILDOCK_ED25519_PRIVATE_KEY_B64"
  fi
else
  if [[ "${NOTARIZE}" == "1" && "${ADHOC_DEV}" == "1" ]]; then
    echo "Error: --notarize and --adhoc-dev are incompatible." >&2
    exit 1
  fi
  if [[ "${ADHOC_DEV}" == "1" && "${PROFILE}" != "debug" ]]; then
    echo "Error: --adhoc-dev is restricted to isolated debug dev builds (Doc 07 §4.2)." >&2
    exit 1
  fi
  BUNDLE_ID="${BUNDLE_ID:-com.isnailbook.snaildock.dev}"
  APP_NAME="${APP_NAME:-SnailDock Dev}"
  KEY_ID="${KEY_ID:-dev-local-1}"
fi

if [[ "${CHANNEL}" == "dev" && "${BUNDLE_ID}" == "com.isnailbook.snaildock" ]]; then
  echo "Error: dev channel must not use production bundle_id 'com.isnailbook.snaildock'." >&2
  exit 1
fi

APP_VERSION="$("${ROOT_DIR}/scripts/bump_patch_version.sh" --print)"
if [[ ! "${APP_VERSION}" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]; then
  echo "Error: invalid semver '${APP_VERSION}' in Cargo.toml" >&2
  exit 1
fi
if [[ -z "${BUILD_NUMBER}" ]]; then
  BUILD_NUMBER="${BASH_REMATCH[3]}"
  if [[ "${BUILD_NUMBER}" -le 0 ]]; then
    BUILD_NUMBER="1"
  fi
fi
if [[ ! "${BUILD_NUMBER}" =~ ^[1-9][0-9]*$ ]]; then
  echo "Error: --build must be a positive integer (got '${BUILD_NUMBER}')" >&2
  exit 1
fi

GIT_HEAD_FULL="$(git -C "${ROOT_DIR}" rev-parse HEAD 2>/dev/null || echo 'nogit')"
GIT_HEAD="$(git -C "${ROOT_DIR}" rev-parse --short=12 HEAD 2>/dev/null || echo 'nogit')"
GIT_DIRTY="0"
if [[ -n "$(git -C "${ROOT_DIR}" status --porcelain 2>/dev/null || true)" ]]; then
  GIT_DIRTY="1"
fi
if [[ "${CHANNEL}" == "stable" && "${LOCAL_UPGRADE}" != "1" && "${GIT_DIRTY}" == "1" ]]; then
  echo "Error: refusing to package stable release from a dirty git working tree." >&2
  exit 1
fi
COMMIT_SNAP="${GIT_HEAD}"
if [[ "${CHANNEL}" == "stable" && "${LOCAL_UPGRADE}" != "1" && "${GIT_HEAD_FULL}" != "nogit" ]]; then
  COMMIT_SNAP="${GIT_HEAD_FULL}"
elif [[ "${GIT_DIRTY}" == "1" ]]; then
  COMMIT_SNAP="${GIT_HEAD}-dirty"
fi

RELEASE_TAG="${RELEASE_TAG:-$( [[ "${CHANNEL}" == "stable" ]] && echo "v${APP_VERSION}" || echo "dev-${APP_VERSION}-b${BUILD_NUMBER}" )}"
BUILD_ID="${CHANNEL}-${APP_VERSION}-b${BUILD_NUMBER}-${GIT_HEAD}$( [[ "${GIT_DIRTY}" == "1" ]] && echo "-dirty" || true )"
if [[ "${CHANNEL}" == "stable" ]]; then
  if [[ -z "${OUT_DIR}" || "${OUT_DIR}" != /* ]]; then
    echo "Error: --channel stable requires an explicit absolute --out-dir (refusing implicit dist/ reuse)." >&2
    exit 1
  fi
fi
OUT_DIR="${OUT_DIR:-${ROOT_DIR}/dist/builds/${BUILD_ID}}"
mkdir -p "${OUT_DIR}"
if [[ "${CHANNEL}" == "stable" ]]; then
  for stale_art in "${OUT_DIR}/${APP_NAME}.app" "${OUT_DIR}/snaildock-release.json" "${OUT_DIR}/release_outputs.json"; do
    if [[ -e "${stale_art}" ]]; then
      echo "Error: stale artifact '${stale_art}' already exists in --out-dir; stable builds require a clean job staging directory." >&2
      exit 1
    fi
  done
  if compgen -G "${OUT_DIR}/*.dmg" >/dev/null; then
    echo "Error: stale .dmg already exists in ${OUT_DIR}; stable builds require a clean job staging directory." >&2
    exit 1
  fi
fi

SIGN_ID="${APPLE_SIGN_IDENTITY:-}"
if [[ "${ADHOC_DEV}" == "1" ]]; then
  SIGN_ID="-"
else
  if [[ -z "${SIGN_ID}" || "${SIGN_ID}" == "-" ]]; then
    echo "Error: APPLE_SIGN_IDENTITY is required (ad-hoc signing is forbidden without explicit dev --adhoc-dev)." >&2
    exit 1
  fi
fi

# Validate notary credentials upfront before spending time building if notarization is required.
NOTARY_AUTH_ARGS=()
if [[ "${NOTARIZE}" == "1" ]]; then
  if [[ -n "${APPLE_NOTARY_KEY_PATH:-}" || -n "${APPLE_NOTARY_KEY_ID:-}" || -n "${APPLE_NOTARY_ISSUER_ID:-}" ]]; then
    if [[ -z "${APPLE_NOTARY_KEY_PATH:-}" || -z "${APPLE_NOTARY_KEY_ID:-}" || -z "${APPLE_NOTARY_ISSUER_ID:-}" ]]; then
      echo "Error: incomplete Apple notary API key settings (set APPLE_NOTARY_KEY_PATH, APPLE_NOTARY_KEY_ID, APPLE_NOTARY_ISSUER_ID)." >&2
      exit 1
    fi
    if [[ ! -f "${APPLE_NOTARY_KEY_PATH}" ]]; then
      echo "Error: APPLE_NOTARY_KEY_PATH does not exist or is unreadable (code=ERR_NOTARY_KEY_PATH_MISSING)." >&2
      exit 1
    fi
    NOTARY_AUTH_ARGS=(--key "${APPLE_NOTARY_KEY_PATH}" --key-id "${APPLE_NOTARY_KEY_ID}" --issuer "${APPLE_NOTARY_ISSUER_ID}")
  elif [[ -n "${APPLE_NOTARY_KEYCHAIN_PROFILE:-}" ]]; then
    NOTARY_AUTH_ARGS=(--keychain-profile "${APPLE_NOTARY_KEYCHAIN_PROFILE}")
  else
    echo "Error: notarization is required for this build, but no Apple notary credentials were provided." >&2
    exit 1
  fi
fi

# Resolve human-readable Developer ID identity (including non-ASCII CNs) to its 40-hex SHA-1
# WITHOUT leaking raw keychain lists, certificate subject CNs, or SHA-1 fingerprints to logs (Doc 10 S06).
CODESIGN_ID="${SIGN_ID}"
SECURITY_BIN="${SNAILDOCK_SECURITY_BIN:-/usr/bin/security}"
if [[ "${SIGN_ID}" != "-" && ! "${SIGN_ID}" =~ ^[0-9A-Fa-f]{40}$ ]]; then
  CODESIGN_ID="$(python3 - "${SIGN_ID}" "${SECURITY_BIN}" <<'PY'
import os, re, subprocess, sys, unicodedata

target = unicodedata.normalize("NFC", os.fsencode(sys.argv[1]).decode("utf-8", errors="replace").strip())
sec_bin = sys.argv[2]
proc = subprocess.run([sec_bin, "find-identity", "-v", "-p", "codesigning"], capture_output=True)
raw = proc.stdout.decode("utf-8", errors="replace")
pattern = re.compile(r'^\s*\d+\)\s+([0-9A-Fa-f]{40})\s+"(.*)"\s*$')

total_valid = 0
exact, partial = [], []
for line in raw.splitlines():
    m = pattern.match(line)
    if not m:
        continue
    total_valid += 1
    sha1, name = m.group(1), unicodedata.normalize("NFC", m.group(2))
    if name == target:
        exact.append((sha1, name))
    elif target in name:
        partial.append((sha1, name))

matches = exact if exact else partial
if len(matches) == 1:
    print(matches[0][0])
elif len(matches) > 1:
    sys.stderr.write(
        f"Error: ambiguous APPLE_SIGN_IDENTITY matched {len(matches)} codesigning identities in keychain "
        f"(expected=1, total_valid={total_valid}, code=ERR_CODESIGN_IDENTITY_AMBIGUOUS).\n"
    )
    sys.exit(2)
else:
    sys.stderr.write(
        f"Error: no valid codesigning identity matched APPLE_SIGN_IDENTITY "
        f"(matched=0, total_valid={total_valid}, security_rc={proc.returncode}, code=ERR_CODESIGN_IDENTITY_NOT_FOUND).\n"
    )
    sys.exit(1)
PY
)"
  echo "[packager] Resolved APPLE_SIGN_IDENTITY (status=ok, matched=1, code=CODESIGN_IDENTITY_RESOLVED)."
fi

# Record / merge authoritative single release_context.json before compilation (R12).
python3 - "${OUT_DIR}/release_context.json" \
  "${CHANNEL}" "${PROFILE}" "${APP_VERSION}" "${BUILD_NUMBER}" "${RELEASE_TAG}" \
  "${BUNDLE_ID}" "${APP_NAME}" "${COMMIT_SNAP}" "${GIT_DIRTY}" "${BUILD_ID}" \
  "${NOTARIZE}" "${ADHOC_DEV}" <<'PY'
import json, os, sys
(
    out_path, channel, profile, version, build, tag,
    bundle_id, app_name, commit, dirty, build_id, notarize, adhoc
) = sys.argv[1:]
ctx = {}
if os.path.isfile(out_path):
    ctx = json.load(open(out_path, encoding="utf-8"))
    for k, exp in [
        ("channel", channel),
        ("version", version),
        ("build", int(build)),
        ("release_tag", tag),
        ("commit", commit),
    ]:
        if k in ctx and ctx[k] != exp:
            sys.exit(
                f"Error: existing release_context.json {k}='{ctx[k]}' != '{exp}'; refusing stale directory reuse."
            )
ctx.update({
    "channel": channel,
    "profile": profile,
    "version": version,
    "build": int(build),
    "release_tag": tag,
    "bundle_id": bundle_id,
    "app_name": app_name,
    "commit": commit,
    "dirty": dirty == "1",
    "build_id": build_id,
    "notarize": notarize == "1",
    "adhoc_dev": adhoc == "1",
    "arch": "arm64",
    "min_macos": "13.0",
})
with open(out_path, "w", encoding="utf-8") as f:
    json.dump(ctx, f, indent=2)
    f.write("\n")
PY

export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-13.0}"
export SNAILDOCK_BUILD_NUMBER="${BUILD_NUMBER}"
export SNAILDOCK_COMMIT_SHA="${COMMIT_SNAP}"

CARGO_TARGET_ROOT="${TARGET_DIR_OVERRIDE:-${CARGO_TARGET_DIR:-}}"
if [[ "${CHANNEL}" == "stable" && "${LOCAL_UPGRADE}" != "1" ]]; then
  if [[ -z "${CARGO_TARGET_ROOT}" || "${CARGO_TARGET_ROOT}" != /* ]]; then
    echo "Error: --channel stable requires an explicit absolute --target-dir or CARGO_TARGET_DIR (refusing implicit ${ROOT_DIR}/target)." >&2
    exit 1
  fi
  REAL_ROOT_TARGET="$(python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "${ROOT_DIR}/target")"
  REAL_JOB_TARGET="$(python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "${CARGO_TARGET_ROOT}")"
  if [[ "${REAL_JOB_TARGET}" == "${REAL_ROOT_TARGET}" ]]; then
    echo "Error: --channel stable forbids reusing repository ${ROOT_DIR}/target; allocate a job-isolated target dir." >&2
    exit 1
  fi
else
  CARGO_TARGET_ROOT="${CARGO_TARGET_ROOT:-${ROOT_DIR}/target}"
fi
export CARGO_TARGET_DIR="${CARGO_TARGET_ROOT}"

RUSTC_VER="$(rustc -Vv | tr '\n' ';' | sed 's/;*$//')"
CARGO_VER="$(cargo -V)"
python3 - "${OUT_DIR}/release_context.json" "${CARGO_TARGET_ROOT}" "${OUT_DIR}" "${RUSTC_VER}" "${CARGO_VER}" <<'PY'
import json, sys
p, target_dir, out_dir, rustc_v, cargo_v = sys.argv[1:]
ctx = json.load(open(p, encoding="utf-8"))
ctx["cargo_target_dir"] = target_dir
ctx["out_dir"] = out_dir
ctx["rustc_version"] = rustc_v
ctx["cargo_version"] = cargo_v
with open(p, "w", encoding="utf-8") as f:
    json.dump(ctx, f, indent=2)
    f.write("\n")
PY

CARGO_ARGS=(build --locked --workspace --target aarch64-apple-darwin --manifest-path "${ROOT_DIR}/Cargo.toml")
if [[ "${PROFILE}" == "release" ]]; then
  CARGO_ARGS+=(--release)
fi
if [[ "${OFFLINE}" == "1" ]]; then
  CARGO_ARGS+=(--offline)
fi

if [[ "${SKIP_BUILD}" != "1" ]]; then
  echo "[packager] Building workspace in scrubbed secret-free environment (${PROFILE}, arm64, build=${BUILD_NUMBER}, commit=${COMMIT_SNAP})..."
  run_scrubbed_no_secrets cargo "${CARGO_ARGS[@]}"
fi

BIN_DIR="${CARGO_TARGET_ROOT}/aarch64-apple-darwin/${PROFILE}"
for bin_name in snaildock snaildock-ui-worker snaildock-muxd snaildock-cored snaildock-hook; do
  if [[ ! -x "${BIN_DIR}/${bin_name}" ]]; then
    echo "Error: expected compiled binary missing at ${BIN_DIR}/${bin_name}" >&2
    exit 1
  fi
done

if [[ -n "${EXPECTED_BUILD_MANIFEST}" ]]; then
  bash "${ROOT_DIR}/scripts/release_gate_macos.sh" verify-build-provenance \
    --context "${OUT_DIR}/release_context.json" \
    --manifest "${EXPECTED_BUILD_MANIFEST}" \
    --bin-dir "${BIN_DIR}" \
    --expected-commit "${COMMIT_SNAP}"
fi

# Confirm embedded --release-info matches release_context before assembling/signing (Doc 07 §4.2.2).
# Candidate binaries are probed under `env -i` so zero signing/CI variables can ever be inherited (S01).
PRE_PROBE_DATA="$(mktemp -d "${TMPDIR:-/tmp}/snaildock-pre-probe-XXXXXX")"
for bin_name in snaildock snaildock-ui-worker snaildock-muxd snaildock-cored snaildock-hook; do
  RI="$(env -i PATH="/usr/bin:/bin:/usr/sbin:/sbin" TMPDIR="${TMPDIR:-/tmp}" SNAILDOCK_DATA_DIR="${PRE_PROBE_DATA}" "${BIN_DIR}/${bin_name}" --release-info)"
  python3 - "${bin_name}" "${RI}" "${APP_VERSION}" "${BUILD_NUMBER}" <<'PY'
import json, sys
name, raw, exp_ver, exp_build = sys.argv[1:]
obj = json.loads(raw)
if obj.get("version") != exp_ver:
    sys.exit(f"Error: {name} --release-info version '{obj.get('version')}' != '{exp_ver}'")
if int(obj.get("build", 0)) != int(exp_build):
    sys.exit(f"Error: {name} --release-info build '{obj.get('build')}' != '{exp_build}'")
PY
done
rm -rf "${PRE_PROBE_DATA}"

APP_BUNDLE="${OUT_DIR}/${APP_NAME}.app"
CONTENTS_DIR="${APP_BUNDLE}/Contents"
MACOS_DIR="${CONTENTS_DIR}/MacOS"
HELPERS_DIR="${CONTENTS_DIR}/Helpers"
RESOURCES_DIR="${CONTENTS_DIR}/Resources"

rm -rf "${APP_BUNDLE}"
mkdir -p "${MACOS_DIR}" "${HELPERS_DIR}" "${RESOURCES_DIR}"

# Tier 1 Shell + Hook CLI
cp "${BIN_DIR}/snaildock" "${MACOS_DIR}/snaildock"
cp "${BIN_DIR}/snaildock-hook" "${MACOS_DIR}/snaildock-hook"
chmod 755 "${MACOS_DIR}/snaildock" "${MACOS_DIR}/snaildock-hook"

# Tier 2 Stateless UI Worker
cp "${BIN_DIR}/snaildock-ui-worker" "${HELPERS_DIR}/snaildock-ui-worker"
chmod 755 "${HELPERS_DIR}/snaildock-ui-worker"

# Tier 3a Embedded LSBackgroundOnly Helper: SnailDockMuxd.app
MUXD_HELPER_BUNDLE="${HELPERS_DIR}/SnailDockMuxd.app"
mkdir -p "${MUXD_HELPER_BUNDLE}/Contents/MacOS"
cp "${BIN_DIR}/snaildock-muxd" "${MUXD_HELPER_BUNDLE}/Contents/MacOS/snaildock-muxd"
chmod 755 "${MUXD_HELPER_BUNDLE}/Contents/MacOS/snaildock-muxd"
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
    <string>${BUNDLE_ID}.muxd</string>
    <key>CFBundleName</key>
    <string>SnailDockMuxd</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${APP_VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${BUILD_NUMBER}</string>
    <key>LSBackgroundOnly</key>
    <true/>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
</dict>
</plist>
MUXD_PLIST

# Tier 3b Embedded LSBackgroundOnly Helper: SnailDockCored.app
CORED_HELPER_BUNDLE="${HELPERS_DIR}/SnailDockCored.app"
mkdir -p "${CORED_HELPER_BUNDLE}/Contents/MacOS"
cp "${BIN_DIR}/snaildock-cored" "${CORED_HELPER_BUNDLE}/Contents/MacOS/snaildock-cored"
chmod 755 "${CORED_HELPER_BUNDLE}/Contents/MacOS/snaildock-cored"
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
    <string>${BUNDLE_ID}.cored</string>
    <key>CFBundleName</key>
    <string>SnailDockCored</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${APP_VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${BUILD_NUMBER}</string>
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
    <string>${APP_NAME}</string>
    <key>CFBundleExecutable</key>
    <string>snaildock</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIconName</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>${BUNDLE_ID}</string>
    <key>CFBundleName</key>
    <string>${APP_NAME}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${APP_VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${BUILD_NUMBER}</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSRequiresAquaSystemAppearance</key>
    <false/>
    <key>NSAppleEventsUsageDescription</key>
    <string>SnailDock needs permission to send Apple Events for macOS notifications and desktop automation.</string>
</dict>
</plist>
PLIST

# Strictly forbid legacy duplicate daemon files or symlinks under Contents/MacOS/ (Doc 07 §4.1).
for forbidden in snaildock-muxd snaildock-cored; do
  if [[ -e "${MACOS_DIR}/${forbidden}" || -L "${MACOS_DIR}/${forbidden}" ]]; then
    echo "Error: forbidden legacy entry ${MACOS_DIR}/${forbidden}" >&2
    exit 1
  fi
done

# Strip stray extended attributes before signing.
/usr/bin/xattr -cr "${APP_BUNDLE}" 2>/dev/null || true

ENTITLEMENTS_PLIST="${ROOT_DIR}/scripts/entitlements.plist"
if [[ ! -f "${ENTITLEMENTS_PLIST}" ]]; then
  echo "Error: missing entitlements file ${ENTITLEMENTS_PLIST}" >&2
  exit 1
fi

ACTUAL_TEAM_ID=""
CODESIGN_TS_FLAG="--timestamp"
REQUIRE_CODESIGN_TIMESTAMP="1"
if [[ "${LOCAL_UPGRADE}" == "1" && "${OFFLINE}" == "1" ]]; then
  CODESIGN_TS_FLAG="--timestamp=none"
  REQUIRE_CODESIGN_TIMESTAMP="0"
fi
if [[ "${CODESIGN_ID}" != "-" ]]; then
  CODESIGN_FLAGS=(--force --options runtime "${CODESIGN_TS_FLAG}" --sign "${CODESIGN_ID}")
  /usr/bin/codesign "${CODESIGN_FLAGS[@]}" "${MUXD_HELPER_BUNDLE}"
  /usr/bin/codesign "${CODESIGN_FLAGS[@]}" "${CORED_HELPER_BUNDLE}"
  /usr/bin/codesign "${CODESIGN_FLAGS[@]}" --identifier "${BUNDLE_ID}.worker" "${HELPERS_DIR}/snaildock-ui-worker"
  /usr/bin/codesign "${CODESIGN_FLAGS[@]}" --identifier "${BUNDLE_ID}.hook" "${MACOS_DIR}/snaildock-hook"
  /usr/bin/codesign "${CODESIGN_FLAGS[@]}" --entitlements "${ENTITLEMENTS_PLIST}" "${APP_BUNDLE}"
  /usr/bin/codesign --verify --deep --strict "${APP_BUNDLE}"

  ACTUAL_TEAM_ID="$(/usr/bin/codesign -dvv "${APP_BUNDLE}" 2>&1 | awk -F= '/^TeamIdentifier=/{print $2; exit}')"
  if [[ -z "${ACTUAL_TEAM_ID}" || "${ACTUAL_TEAM_ID}" == "not set" ]]; then
    echo "Error: failed to read TeamIdentifier from signed app bundle (code=ERR_APPLE_TEAM_ID_MISSING)." >&2
    exit 1
  fi
  if [[ -n "${APPLE_TEAM_OVERRIDE}" && "${ACTUAL_TEAM_ID}" != "${APPLE_TEAM_OVERRIDE}" ]]; then
    echo "Error: signed bundle TeamIdentifier did not match expected SNAILDOCK_APPLE_TEAM_ID (code=ERR_APPLE_TEAM_ID_MISMATCH)." >&2
    exit 1
  fi
else
  # Strictly isolated local dev ad-hoc signing (never silent || true).
  /usr/bin/codesign --force --sign "-" "${MUXD_HELPER_BUNDLE}"
  /usr/bin/codesign --force --sign "-" "${CORED_HELPER_BUNDLE}"
  /usr/bin/codesign --force --sign "-" --identifier "${BUNDLE_ID}.worker" "${HELPERS_DIR}/snaildock-ui-worker"
  /usr/bin/codesign --force --sign "-" --identifier "${BUNDLE_ID}.hook" "${MACOS_DIR}/snaildock-hook"
  /usr/bin/codesign --force --sign "-" --entitlements "${ENTITLEMENTS_PLIST}" "${APP_BUNDLE}"
  /usr/bin/codesign --verify --deep --strict "${APP_BUNDLE}"
fi

submit_and_staple() {
  local target_file="$1"
  local staple_target="$2"
  local kind="$3"
  bash "${ROOT_DIR}/scripts/release_gate_macos.sh" notary-submit-and-wait \
    --target-file "${target_file}" \
    --staple-target "${staple_target}" \
    --kind "${kind}" \
    --out-dir "${OUT_DIR}" \
    --xcrun-bin /usr/bin/xcrun \
    -- "${NOTARY_AUTH_ARGS[@]}"
}

# Notarize & staple the `.app` BEFORE wrapping it into the DMG (Doc 07 §4.1)!
if [[ "${NOTARIZE}" == "1" ]]; then
  APP_ZIP="${OUT_DIR}/.notarize-app-$$.zip"
  rm -f "${APP_ZIP}"
  /usr/bin/ditto -c -k --keepParent "${APP_BUNDLE}" "${APP_ZIP}"
  submit_and_staple "${APP_ZIP}" "${APP_BUNDLE}" "app"
  rm -f "${APP_ZIP}"
fi

# Package clean UDZO DMG containing ONLY `${APP_NAME}.app` and `/Applications` symlink.
DMG_PREFIX="$(echo "${APP_NAME}" | tr ' ' '-')"
DMG_NAME="${DMG_PREFIX}-${APP_VERSION}-${BUILD_NUMBER}-macos-arm64.dmg"
DMG_PATH="${OUT_DIR}/${DMG_NAME}"
DMG_STAGE="${OUT_DIR}/.dmg-stage-$$"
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

if [[ "${CODESIGN_ID}" != "-" ]]; then
  /usr/bin/codesign --force "${CODESIGN_TS_FLAG}" --sign "${CODESIGN_ID}" "${DMG_PATH}"
  /usr/bin/codesign --verify "${DMG_PATH}"
  DMG_CS_INFO="$(/usr/bin/codesign -dvv "${DMG_PATH}" 2>&1)"
  if [[ "${REQUIRE_CODESIGN_TIMESTAMP}" == "1" ]] && ! grep -q '^Timestamp=' <<<"${DMG_CS_INFO}"; then
    echo "Error: signed DMG is missing Apple secure timestamp (code=ERR_DMG_TIMESTAMP_MISSING)." >&2
    exit 1
  fi
  if [[ "${NOTARIZE}" == "1" ]]; then
    submit_and_staple "${DMG_PATH}" "${DMG_PATH}" "dmg"
    /usr/bin/xcrun stapler validate "${DMG_PATH}" >/dev/null
  fi
else
  /usr/bin/codesign --force --sign "-" "${DMG_PATH}"
fi

# Post-package read-only DMG mount & full verification of tree, helpers, arch, Bundle ID,
# Team ID, Hardened Runtime, timestamp, protocols, and --release-info (Doc 07 §4.1 / REL-03 / R12).
VERIFY_MNT="$(mktemp -d "${TMPDIR:-/tmp}/snaildock-verify-mnt-XXXXXX")"
VERIFY_COPY="$(mktemp -d "${TMPDIR:-/tmp}/snaildock-verify-copy-XXXXXX")"
VERIFY_PROBE_DATA="$(mktemp -d "${TMPDIR:-/tmp}/snaildock-verify-probe-XXXXXX")"
ATTACHED_DEV=""
cleanup_verify() {
  if [[ -n "${ATTACHED_DEV}" ]]; then
    /usr/bin/hdiutil detach "${ATTACHED_DEV}" -quiet >/dev/null 2>&1 || /usr/bin/hdiutil detach "${ATTACHED_DEV}" -force -quiet >/dev/null 2>&1 || true
  fi
  rm -rf "${VERIFY_MNT}" "${VERIFY_COPY}" "${VERIFY_PROBE_DATA}"
}
trap cleanup_verify EXIT

ATTACH_PLIST="$(/usr/bin/hdiutil attach "${DMG_PATH}" -readonly -nobrowse -noautoopen -mountpoint "${VERIFY_MNT}" -plist)"
ATTACHED_DEV="$(python3 - "${ATTACH_PLIST}" <<'PY'
import plistlib, sys
pl = plistlib.loads(sys.argv[1].encode("utf-8"))
for ent in pl.get("system-entities", []):
    dev = ent.get("dev-entry")
    if dev:
        print(dev)
        break
PY
)"
if [[ -z "${ATTACHED_DEV}" ]]; then
  echo "Error: failed to parse mounted device node from hdiutil attach -plist" >&2
  exit 1
fi

# Strict top-level DMG layout assertion (ONLY `<AppName>.app` + `/Applications` symlink + volume metadata).
python3 - "${VERIFY_MNT}" "${APP_NAME}.app" <<'PY'
import os, sys
mnt, app_name = sys.argv[1], sys.argv[2]
allowed_meta = {".fseventsd", ".DS_Store", ".Trashes", ".VolumeIcon.icns", ".background"}
entries = os.listdir(mnt)
found_app = False
for name in entries:
    full = os.path.join(mnt, name)
    if name == app_name:
        if os.path.islink(full) or not os.path.isdir(full):
            sys.exit(f"Error: DMG entry {name} must be a real directory")
        found_app = True
    elif name == "Applications":
        if not os.path.islink(full) or os.readlink(full) != "/Applications":
            sys.exit(f"Error: DMG Applications symlink invalid: {full}")
    elif name in allowed_meta:
        continue
    else:
        sys.exit(f"Error: unexpected top-level entry '{name}' inside DMG")
if not found_app:
    sys.exit(f"Error: DMG missing expected '{app_name}'")
PY

MOUNTED_COPY_APP="${VERIFY_COPY}/${APP_NAME}.app"
/usr/bin/ditto --noqtn "${VERIFY_MNT}/${APP_NAME}.app" "${MOUNTED_COPY_APP}"
/usr/bin/codesign --verify --deep --strict "${MOUNTED_COPY_APP}"

if [[ "${CODESIGN_ID}" != "-" ]]; then
  for check_pair in \
    "${MOUNTED_COPY_APP}|${BUNDLE_ID}" \
    "${MOUNTED_COPY_APP}/Contents/Helpers/SnailDockMuxd.app|${BUNDLE_ID}.muxd" \
    "${MOUNTED_COPY_APP}/Contents/Helpers/SnailDockCored.app|${BUNDLE_ID}.cored" \
    "${MOUNTED_COPY_APP}/Contents/Helpers/snaildock-ui-worker|${BUNDLE_ID}.worker" \
    "${MOUNTED_COPY_APP}/Contents/MacOS/snaildock-hook|${BUNDLE_ID}.hook"; do
    IFS='|' read -r target_p exp_id <<< "${check_pair}"
    CS_DV="$(/usr/bin/codesign -dvv "${target_p}" 2>&1)"
    GOT_ID="$(awk -F= '/^Identifier=/{print $2; exit}' <<<"${CS_DV}")"
    GOT_TEAM="$(awk -F= '/^TeamIdentifier=/{print $2; exit}' <<<"${CS_DV}")"
    if [[ "${GOT_ID}" != "${exp_id}" ]]; then
      echo "Error: mounted copy Identifier='${GOT_ID}' != '${exp_id}' (code=ERR_CODESIGN_IDENTIFIER_MISMATCH)" >&2
      exit 1
    fi
    if [[ "${GOT_TEAM}" != "${ACTUAL_TEAM_ID}" ]]; then
      echo "Error: mounted copy TeamIdentifier mismatch (code=ERR_APPLE_TEAM_ID_MISMATCH)" >&2
      exit 1
    fi
    if ! grep -q '(runtime)' <<<"${CS_DV}"; then
      echo "Error: mounted copy missing Hardened Runtime flag (code=ERR_HARDENED_RUNTIME_MISSING)" >&2
      exit 1
    fi
    if [[ "${REQUIRE_CODESIGN_TIMESTAMP}" == "1" ]] && ! grep -q '^Timestamp=' <<<"${CS_DV}"; then
      echo "Error: mounted copy missing Apple secure timestamp (code=ERR_CODESIGN_TIMESTAMP_MISSING)" >&2
      exit 1
    fi
  done
fi

if [[ "${NOTARIZE}" == "1" ]]; then
  /usr/bin/xcrun stapler validate "${MOUNTED_COPY_APP}" >/dev/null
  if ! /usr/sbin/spctl --assess --type execute "${MOUNTED_COPY_APP}" >/dev/null 2>&1; then
    echo "Error: Gatekeeper spctl assessment rejected mounted app bundle (code=ERR_SPCTL_ASSESS_FAILED)." >&2
    exit 1
  fi
  echo "[packager] Stapler & Gatekeeper spctl assessment passed (status=accepted)."
fi

# Re-verify Mach-O arm64 architecture, helper Info.plists, absence of flat daemons, and --release-info protocols!
for forbidden in snaildock-muxd snaildock-cored; do
  if [[ -e "${MOUNTED_COPY_APP}/Contents/MacOS/${forbidden}" || -L "${MOUNTED_COPY_APP}/Contents/MacOS/${forbidden}" ]]; then
    echo "Error: mounted copy contains forbidden flat daemon ${forbidden}" >&2
    exit 1
  fi
done

for rel_bin in \
  "Contents/MacOS/snaildock" \
  "Contents/MacOS/snaildock-hook" \
  "Contents/Helpers/snaildock-ui-worker" \
  "Contents/Helpers/SnailDockMuxd.app/Contents/MacOS/snaildock-muxd" \
  "Contents/Helpers/SnailDockCored.app/Contents/MacOS/snaildock-cored"; do
  BIN_P="${MOUNTED_COPY_APP}/${rel_bin}"
  if [[ ! -x "${BIN_P}" || -L "${BIN_P}" ]]; then
    echo "Error: mounted copy missing executable regular file ${rel_bin}" >&2
    exit 1
  fi
  ARCHS="$(/usr/bin/lipo -archs "${BIN_P}")"
  if ! grep -qw "arm64" <<<"${ARCHS}"; then
    echo "Error: mounted copy ${rel_bin} architectures '${ARCHS}' missing arm64" >&2
    exit 1
  fi
  RI="$(env -i PATH="/usr/bin:/bin:/usr/sbin:/sbin" TMPDIR="${TMPDIR:-/tmp}" SNAILDOCK_DATA_DIR="${VERIFY_PROBE_DATA}" "${BIN_P}" --release-info)"
  python3 - "${rel_bin}" "${RI}" "${APP_VERSION}" "${BUILD_NUMBER}" <<'PY'
import json, sys
name, raw, exp_ver, exp_build = sys.argv[1:]
obj = json.loads(raw)
if obj.get("version") != exp_ver or int(obj.get("build", 0)) != int(exp_build):
    sys.exit(f"Error: mounted copy {name} --release-info version/build mismatch: {obj}")
if not obj.get("protocols"):
    sys.exit(f"Error: mounted copy {name} --release-info missing protocols: {obj}")
PY
done

# Generate canonical unsigned `ReleasePayload` from the final DMG + mounted-and-copied `.app`
# WITHOUT exposing any Ed25519 private key to compiled candidate binaries (Doc 10 S01)!
UNSIGNED_PAYLOAD_PATH="${OUT_DIR}/unsigned_release_payload.json"
ENVELOPE_PATH="${OUT_DIR}/snaildock-release.json"
UNSIGNED_PACK_ARGS=(
  release pack-envelope
  --dmg "${DMG_PATH}"
  --app "${MOUNTED_COPY_APP}"
  --unsigned-payload-out "${UNSIGNED_PAYLOAD_PATH}"
  --channel "${CHANNEL}"
  --version "${APP_VERSION}"
  --build "${BUILD_NUMBER}"
  --release-tag "${RELEASE_TAG}"
  --bundle-id "${BUNDLE_ID}"
  --bundle-name "${APP_NAME}.app"
  --min-macos "13.0"
  --commit "${COMMIT_SNAP}"
  --build-id "${BUILD_ID}"
  --key-id "${KEY_ID}"
)
if [[ -n "${ACTUAL_TEAM_ID}" ]]; then
  UNSIGNED_PACK_ARGS+=(--team-id "${ACTUAL_TEAM_ID}")
fi

UNSIGNED_JSON="$(run_scrubbed_no_secrets "${MOUNTED_COPY_APP}/Contents/MacOS/snaildock" "${UNSIGNED_PACK_ARGS[@]}")"

# Confirm pre-DMG `${APP_BUNDLE}` and mounted-copy `${MOUNTED_COPY_APP}` have identical deterministic tree seal!
ORIG_CHECK_PAYLOAD="${VERIFY_COPY}/orig-unsigned-payload.json"
ORIG_PACK_ARGS=("${UNSIGNED_PACK_ARGS[@]}")
for i in "${!ORIG_PACK_ARGS[@]}"; do
  if [[ "${ORIG_PACK_ARGS[$i]}" == "--app" ]]; then
    ORIG_PACK_ARGS[$((i + 1))]="${APP_BUNDLE}"
  elif [[ "${ORIG_PACK_ARGS[$i]}" == "--unsigned-payload-out" ]]; then
    ORIG_PACK_ARGS[$((i + 1))]="${ORIG_CHECK_PAYLOAD}"
  fi
done
ORIG_PACK_JSON="$(run_scrubbed_no_secrets "${MACOS_DIR}/snaildock" "${ORIG_PACK_ARGS[@]}")"
python3 - "${UNSIGNED_JSON}" "${ORIG_PACK_JSON}" <<'PY'
import json, sys
mounted_p = json.loads(sys.argv[1])
orig_p = json.loads(sys.argv[2])
if mounted_p.get("tree_sha256") != orig_p.get("tree_sha256"):
    sys.exit(
        f"Error: DMG round-trip tree_sha256 mismatch ({mounted_p.get('tree_sha256')} != {orig_p.get('tree_sha256')})"
    )
PY

if [[ "${DEFER_ENVELOPE_SIGNING}" == "1" ]]; then
  PACK_JSON="${UNSIGNED_JSON}"
else
  SIGNER_ARGS=(
    --unsigned-payload "${UNSIGNED_PAYLOAD_PATH}"
    --dmg "${DMG_PATH}"
    --out "${ENVELOPE_PATH}"
    --key-id "${KEY_ID}"
    --release-context "${OUT_DIR}/release_context.json"
  )
  if [[ -n "${EXPECTED_PUBKEY_SPEC}" ]]; then
    SIGNER_ARGS+=(--expected-pubkey-spec "${EXPECTED_PUBKEY_SPEC}")
  fi
  if [[ -n "${PRIVATE_KEY_FILE}" ]]; then
    SIGNER_ARGS+=(--private-key-file "${PRIVATE_KEY_FILE}")
  elif [[ -n "${PRIVATE_KEY_ENV}" ]]; then
    SIGNER_ARGS+=(--private-key-env "${PRIVATE_KEY_ENV}")
  else
    echo "Error: envelope signing requires --private-key-file, --private-key-env, or --defer-envelope-signing" >&2
    exit 1
  fi
  PACK_JSON="$(python3 "${ROOT_DIR}/scripts/sign_release_envelope.py" "${SIGNER_ARGS[@]}")"
fi
echo "${PACK_JSON}"

cleanup_verify
trap - EXIT

python3 - "${OUT_DIR}/release_outputs.json" "${OUT_DIR}/release_context.json" \
  "${APP_BUNDLE}" "${DMG_PATH}" "${UNSIGNED_PAYLOAD_PATH}" "${ENVELOPE_PATH}" \
  "${DEFER_ENVELOPE_SIGNING}" "${ACTUAL_TEAM_ID}" "${PACK_JSON}" <<'PY'
import hashlib, json, os, sys
(
    out_path, ctx_path, app_bundle, dmg_path, unsigned_path, env_path,
    deferred, team_id, pack_raw
) = sys.argv[1:]
pack = json.loads(pack_raw)

def sha256_f(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for ch in iter(lambda: f.read(65536), b""):
            h.update(ch)
    return h.hexdigest()

pack["app_bundle"] = app_bundle
pack["dmg_path"] = dmg_path
pack["dmg_sha256"] = pack.get("archive_sha256") or sha256_f(dmg_path)
pack["unsigned_payload_path"] = unsigned_path
pack["unsigned_payload_sha256"] = sha256_f(unsigned_path)
if deferred == "1":
    pack["envelope_signed"] = False
    pack["envelope_path"] = None
    pack["envelope_sha256"] = None
else:
    pack["envelope_signed"] = True
    pack["envelope_path"] = env_path
    pack["envelope_sha256"] = sha256_f(env_path)
if team_id:
    pack["apple_team_id"] = team_id

with open(out_path, "w", encoding="utf-8") as f:
    json.dump(pack, f, indent=2)
    f.write("\n")

ctx = json.load(open(ctx_path, encoding="utf-8"))
ctx.update(pack)
notary_records = {}
for kind in ("app", "dmg"):
    np = os.path.join(os.path.dirname(ctx_path), f"notary_submission_{kind}.json")
    if os.path.isfile(np):
        notary_records[kind] = json.load(open(np, encoding="utf-8"))
if notary_records:
    ctx["notary_submissions"] = notary_records
with open(ctx_path, "w", encoding="utf-8") as f:
    json.dump(ctx, f, indent=2)
    f.write("\n")
PY

echo "[packager] Ready: $(redact_home_path "${DMG_PATH}")"
if [[ "${DEFER_ENVELOPE_SIGNING}" == "1" ]]; then
  echo "[packager] Unsigned Payload (ready for isolated Ed25519 signing): $(redact_home_path "${UNSIGNED_PAYLOAD_PATH}")"
else
  echo "[packager] Envelope: $(redact_home_path "${ENVELOPE_PATH}")"
fi
