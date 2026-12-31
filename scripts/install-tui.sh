#!/bin/sh
set -eu

VERSION="${HORSIE_TUI_VERSION:-${TI_TUI_VERSION:-tui-latest}}"
INSTALL_DIR="${HORSIE_TUI_INSTALL_DIR:-${TI_TUI_INSTALL_DIR:-${HOME}/.local/bin}}"
REPO="${HORSIE_TUI_REPO:-${TI_TUI_REPO:-blossomstack/horsie}}"
BASE_URL="${HORSIE_TUI_BASE_URL:-${TI_TUI_BASE_URL:-}}"

usage() {
  cat <<EOF
Install horsie-tui (and horsie-ctl when bundled) from GitHub Releases.

Usage:
  install-tui.sh [--version <tag>] [--dir <path>]

Options:
  --version <tag>  Release tag to install (env: HORSIE_TUI_VERSION, default: tui-latest)
  --dir <path>     Installation directory (env: HORSIE_TUI_INSTALL_DIR, default: ~/.local/bin)
  -h, --help       Show this help message

Environment variables:
  HORSIE_TUI_VERSION      Release tag (default: tui-latest)
  HORSIE_TUI_INSTALL_DIR  Destination directory (default: \$HOME/.local/bin)
  HORSIE_TUI_REPO         GitHub repository (default: blossomstack/horsie)
  HORSIE_TUI_BASE_URL     Override download base URL (for mirrors or local testing)
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version)
      if [ "$#" -lt 2 ]; then
        echo "error: --version requires a value" >&2
        exit 1
      fi
      VERSION="$2"
      shift 2
      ;;
    --version=*)
      VERSION="${1#--version=}"
      shift
      ;;
    --dir)
      if [ "$#" -lt 2 ]; then
        echo "error: --dir requires a value" >&2
        exit 1
      fi
      INSTALL_DIR="$2"
      shift 2
      ;;
    --dir=*)
      INSTALL_DIR="${1#--dir=}"
      shift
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

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "error: required command not found: $1" >&2
    exit 1
  fi
}

need_cmd curl
need_cmd tar
need_cmd mktemp
need_cmd mv
need_cmd uname

detect_os() {
  os="$(uname -s)"
  case "$os" in
    Darwin) printf '%s\n' "darwin" ;;
    Linux) printf '%s\n' "linux" ;;
    *)
      echo "error: unsupported OS: $os" >&2
      exit 1
      ;;
  esac
}

detect_arch() {
  arch="$(uname -m)"
  case "$arch" in
    arm64|aarch64) printf '%s\n' "arm64" ;;
    x86_64|amd64) printf '%s\n' "x86_64" ;;
    *)
      echo "error: unsupported architecture: $arch" >&2
      exit 1
      ;;
  esac
}

sha256_file() {
  file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print $1}'
  else
    echo "error: neither sha256sum nor shasum is available" >&2
    exit 1
  fi
}

OS="$(detect_os)"
ARCH="$(detect_arch)"
ASSET="horsie-tui-${OS}-${ARCH}.tar.gz"

if [ -z "$BASE_URL" ]; then
  BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
fi
BASE_URL="${BASE_URL%/}"

TMPDIR_WORK="$(mktemp -d)"
cleanup() {
  rm -rf "$TMPDIR_WORK"
}
trap cleanup EXIT INT TERM

ARCHIVE_PATH="${TMPDIR_WORK}/${ASSET}"
SUMS_PATH="${TMPDIR_WORK}/SHA256SUMS"
EXTRACT_DIR="${TMPDIR_WORK}/extract"

echo "Downloading ${ASSET} (${VERSION})..."
curl -fsSL "${BASE_URL}/${ASSET}" -o "$ARCHIVE_PATH"
curl -fsSL "${BASE_URL}/SHA256SUMS" -o "$SUMS_PATH"

EXPECTED_SHA="$(awk -v asset="$ASSET" '($2 == asset || $2 == "*" asset) { print $1; exit }' "$SUMS_PATH")"
if [ -z "$EXPECTED_SHA" ]; then
  echo "error: checksum entry for ${ASSET} not found in SHA256SUMS" >&2
  exit 1
fi

ACTUAL_SHA="$(sha256_file "$ARCHIVE_PATH")"
if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
  echo "error: checksum mismatch for ${ASSET}" >&2
  echo "  expected: ${EXPECTED_SHA}" >&2
  echo "  actual:   ${ACTUAL_SHA}" >&2
  exit 1
fi

mkdir -p "$EXTRACT_DIR"
tar -xzf "$ARCHIVE_PATH" -C "$EXTRACT_DIR"

if [ ! -f "${EXTRACT_DIR}/horsie-tui" ]; then
  echo "error: expected binary 'horsie-tui' not found in ${ASSET}" >&2
  exit 1
fi

mkdir -p "$INSTALL_DIR"

INSTALLED=""
for bin in horsie-tui horsie-ctl; do
  if [ -f "${EXTRACT_DIR}/${bin}" ]; then
    stage_path="${INSTALL_DIR}/.${bin}.tmp.$$"
    cp "${EXTRACT_DIR}/${bin}" "$stage_path"
    chmod 755 "$stage_path"
    # mv -f atomically replaces both regular files and existing symlinks.
    mv -f "$stage_path" "${INSTALL_DIR}/${bin}"
    INSTALLED="${INSTALLED} ${bin}"
  fi
done

echo "Installed${INSTALLED} (${VERSION}) to ${INSTALL_DIR}"

case ":${PATH:-}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    echo ""
    echo "Note: ${INSTALL_DIR} is not in your PATH."
    echo "Add this to your shell profile:"
    echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac
