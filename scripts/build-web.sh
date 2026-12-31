#!/usr/bin/env bash
set -euo pipefail

# Build the Web UI bundle (web/dist) that horsie-server embeds via rust-embed.
# Release builds bake web/dist into the binary at compile time, so run this before
# `cargo build --release` of horsie-server or horsie-app.
#
# Usage: scripts/build-web.sh [--if-available]
#   --if-available   Warn and exit 0 instead of failing when npm is missing or the build fails
#                    (for debug builds, which read web/dist from disk and work without it).
#
# npm is looked up on PATH, then in ~/.nvm/versions/node/v<web/.nvmrc>/bin, then via nvm.sh
# (Horsie sessions and launchd jobs often have no Node on PATH). If npm still isn't found but
# web/dist is already built, that bundle is used with a warning.
#
# Note: Vite empties web/dist before writing the new bundle, and debug builds of horsie-server /
# horsie-app read web/dist from disk at runtime, so a running debug instance briefly serves
# missing assets (or the "not built" page) while this runs. Reload the browser afterwards.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WEB_DIR="$(cd "${SCRIPT_DIR}/../web" && pwd)"

IF_AVAILABLE=0
case "${1:-}" in
    --if-available) IF_AVAILABLE=1 ;;
    -h|--help)
        sed -n '4,18p' "$0" | sed 's/^# \{0,1\}//'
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

find_npm() {
    command -v npm >/dev/null 2>&1 && return 0
    local version nvm_dir
    version="$(tr -d '[:space:]' < "$WEB_DIR/.nvmrc" 2>/dev/null || true)"
    version="${version#v}"
    nvm_dir="${NVM_DIR:-$HOME/.nvm}"
    if [ -n "$version" ] && [ -x "$nvm_dir/versions/node/v$version/bin/npm" ]; then
        export PATH="$nvm_dir/versions/node/v$version/bin:$PATH"
        return 0
    fi
    if [ -s "$nvm_dir/nvm.sh" ]; then
        # nvm.sh isn't `set -u` clean.
        set +u
        # shellcheck disable=SC1091
        . "$nvm_dir/nvm.sh" >/dev/null 2>&1 || true
        if [ -n "$version" ]; then
            nvm use --silent "$version" >/dev/null 2>&1 || nvm use --silent default >/dev/null 2>&1 || true
        else
            nvm use --silent default >/dev/null 2>&1 || true
        fi
        set -u
        command -v npm >/dev/null 2>&1 && return 0
    fi
    return 1
}

cd "$WEB_DIR"
if ! find_npm; then
    if [ -f dist/index.html ]; then
        echo "[build-web] warning: npm not found (see web/.nvmrc); using the existing web/dist, which may be stale" >&2
        exit 0
    fi
    fail "npm not found and web/dist isn't built (install Node.js $(cat .nvmrc 2>/dev/null), e.g. with nvm)"
fi
echo "[build-web] using npm $(npm --version) / node $(node --version)"

# `npm ci` wipes node_modules (and would break a running `npm run dev`): only reinstall when
# the lockfile changed since the last install.
if [ ! -f node_modules/.package-lock.json ] || [ package-lock.json -nt node_modules/.package-lock.json ]; then
    echo "[build-web] npm ci in $WEB_DIR"
    npm ci --no-audit --no-fund || fail "npm ci failed"
fi
echo "[build-web] npm run build in $WEB_DIR"
npm run build || fail "npm run build failed"
[ -f dist/index.html ] || fail "web/dist/index.html missing after the build"
