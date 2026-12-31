#!/usr/bin/env bash
set -euo pipefail

# Build the Web UI bundle (web/dist) that horsie-server embeds via rust-embed.
# Release builds bake web/dist into the binary at compile time, so run this before
# `cargo build --release` of horsie-server or horsie-app.
#
# Usage: scripts/build-web.sh [--if-available]
#   --if-available   Warn and exit 0 instead of failing when npm is missing or the build fails
#                    (for debug builds, which read web/dist from disk and work without it).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WEB_DIR="$(cd "${SCRIPT_DIR}/../web" && pwd)"

IF_AVAILABLE=0
case "${1:-}" in
    --if-available) IF_AVAILABLE=1 ;;
    -h|--help)
        sed -n '4,10p' "$0" | sed 's/^# \{0,1\}//'
        exit 0
        ;;
    "") ;;
    *)
        echo "Unknown option: $1" >&2
        exit 2
        ;;
esac

fail() {
    if [ "$IF_AVAILABLE" -eq 1 ]; then
        echo "[build-web] warning: $1; continuing without a fresh Web UI build" >&2
        exit 0
    fi
    echo "Error: $1" >&2
    exit 1
}

command -v npm >/dev/null 2>&1 || fail "npm not found (install Node.js, see web/.nvmrc)"

cd "$WEB_DIR"
# `npm ci` wipes node_modules (and would break a running `npm run dev`): only reinstall when
# the lockfile changed since the last install.
if [ ! -f node_modules/.package-lock.json ] || [ package-lock.json -nt node_modules/.package-lock.json ]; then
    echo "[build-web] npm ci in $WEB_DIR"
    npm ci --no-audit --no-fund || fail "npm ci failed"
fi
echo "[build-web] npm run build in $WEB_DIR"
npm run build || fail "npm run build failed"
[ -f dist/index.html ] || fail "web/dist/index.html missing after the build"
