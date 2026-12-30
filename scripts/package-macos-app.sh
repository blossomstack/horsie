#!/usr/bin/env bash
set -euo pipefail

# Assemble a macOS .app bundle for Horsie from a compiled binary and AppIcon.icns.
# Supports optional code signing (ad-hoc by default) and archiving (.tar.gz / .zip).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

APP_NAME="Horsie"
BUNDLE_ID="com.blossomstack.horsie"
BINARY_PATH="${REPO_ROOT}/target/release/horsie"
ICON_PATH="${REPO_ROOT}/crates/app/assets/AppIcon.icns"
OUT_DIR="${REPO_ROOT}/target/bundle"
VERSION=""
SIGN_IDENTITY="${APPLE_SIGN_IDENTITY:--}"
SKIP_SIGN=0
SKIP_TARBALL=0
ARCHIVE_PATH=""
MIN_MACOS_VERSION="13.0"

usage() {
  cat <<EOF
Usage: $(basename "$0") [OPTIONS]

Options:
  --binary PATH         Path to compiled horsie binary (default: target/release/horsie)
  --icon PATH           Path to AppIcon.icns (default: crates/app/assets/AppIcon.icns)
  --out-dir DIR         Output directory for <AppName>.app (default: target/bundle)
  --version VERSION     Bundle version string (default: [workspace.package].version in Cargo.toml)
  --bundle-id ID        CFBundleIdentifier (default: com.blossomstack.horsie)
  --app-name NAME       Display/bundle name without .app (default: Horsie)
  --min-macos VER       LSMinimumSystemVersion (default: 13.0)
  --sign-identity ID    codesign identity (default: \$APPLE_SIGN_IDENTITY or "-" for ad-hoc)
  --skip-sign           Do not run codesign
  --skip-tarball        Do not create an archive (produce .app bundle only)
  --archive PATH        Optional output archive path (.tar.gz, .tgz, or .zip)
  -h, --help            Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --binary)
      BINARY_PATH="$2"
      shift 2
      ;;
    --icon)
      ICON_PATH="$2"
      shift 2
      ;;
    --out-dir)
      OUT_DIR="$2"
      shift 2
      ;;
    --version)
      VERSION="$2"
      shift 2
      ;;
    --bundle-id)
      BUNDLE_ID="$2"
      shift 2
      ;;
    --app-name)
      APP_NAME="$2"
      shift 2
      ;;
    --min-macos)
      MIN_MACOS_VERSION="$2"
      shift 2
      ;;
    --sign-identity)
      SIGN_IDENTITY="$2"
      shift 2
      ;;
    --skip-sign)
      SKIP_SIGN=1
      shift
      ;;
    --skip-tarball)
      SKIP_TARBALL=1
      shift
      ;;
    --archive)
      ARCHIVE_PATH="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

if [[ -z "${VERSION}" ]]; then
  VERSION="$(
    awk '
      /^\[workspace\.package\]/ { in_section = 1; next }
      /^\[/ { in_section = 0 }
      in_section && $1 == "version" {
        gsub(/"/, "", $3)
        print $3
        exit
      }
    ' "${REPO_ROOT}/Cargo.toml"
  )"
fi
VERSION="${VERSION#v}"

if [[ -z "${VERSION}" ]]; then
  echo "error: could not determine version; pass --version" >&2
  exit 1
fi

if [[ ! -f "${BINARY_PATH}" ]]; then
  echo "error: binary not found: ${BINARY_PATH}" >&2
  exit 1
fi

if [[ ! -f "${ICON_PATH}" ]]; then
  echo "error: icon not found: ${ICON_PATH}" >&2
  exit 1
fi

EXECUTABLE_NAME="$(basename "${BINARY_PATH}")"
APP_DIR="${OUT_DIR}/${APP_NAME}.app"
CONTENTS_DIR="${APP_DIR}/Contents"
MACOS_DIR="${CONTENTS_DIR}/MacOS"
RESOURCES_DIR="${CONTENTS_DIR}/Resources"

rm -rf "${APP_DIR}"
mkdir -p "${MACOS_DIR}" "${RESOURCES_DIR}"

cp "${BINARY_PATH}" "${MACOS_DIR}/${EXECUTABLE_NAME}"
chmod 0755 "${MACOS_DIR}/${EXECUTABLE_NAME}"

cp "${ICON_PATH}" "${RESOURCES_DIR}/AppIcon.icns"
printf 'APPL????' > "${CONTENTS_DIR}/PkgInfo"

cat > "${CONTENTS_DIR}/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>${APP_NAME}</string>
    <key>CFBundleExecutable</key>
    <string>${EXECUTABLE_NAME}</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>${BUNDLE_ID}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>${APP_NAME}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>LSMinimumSystemVersion</key>
    <string>${MIN_MACOS_VERSION}</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
</dict>
</plist>
EOF

if [[ "${SKIP_SIGN}" -eq 0 ]]; then
  if command -v codesign >/dev/null 2>&1; then
    if [[ "${SIGN_IDENTITY}" == "-" ]]; then
      echo "Ad-hoc signing ${APP_DIR}"
      codesign --force --deep --sign - "${APP_DIR}"
    else
      echo "Signing ${APP_DIR} with provided identity"
      codesign --force --deep --options runtime --timestamp --sign "${SIGN_IDENTITY}" "${APP_DIR}"
    fi
    codesign --verify --deep --strict "${APP_DIR}"
  else
    echo "warning: codesign not available; leaving ${APP_DIR} unsigned" >&2
  fi
fi

echo "Assembled ${APP_DIR} (version ${VERSION})"

if [[ -n "${ARCHIVE_PATH}" && "${SKIP_TARBALL}" -eq 0 ]]; then
  mkdir -p "$(dirname "${ARCHIVE_PATH}")"
  rm -f "${ARCHIVE_PATH}"
  case "${ARCHIVE_PATH}" in
    *.tar.gz|*.tgz)
      COPYFILE_DISABLE=1 tar -C "${OUT_DIR}" -czf "${ARCHIVE_PATH}" "${APP_NAME}.app"
      ;;
    *.zip)
      if command -v ditto >/dev/null 2>&1; then
        ditto -c -k --keepParent "${APP_DIR}" "${ARCHIVE_PATH}"
      else
        (cd "${OUT_DIR}" && zip -r -y "${ARCHIVE_PATH}" "${APP_NAME}.app")
      fi
      ;;
    *)
      echo "error: unsupported archive format (expected .tar.gz, .tgz, or .zip): ${ARCHIVE_PATH}" >&2
      exit 1
      ;;
  esac
  echo "Created archive ${ARCHIVE_PATH}"
fi
