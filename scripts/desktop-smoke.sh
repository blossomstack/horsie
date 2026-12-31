#!/usr/bin/env bash
# Smoke test for the desktop app on Linux / Windows CI (#HorsieDev/211).
#
# Launches `horsie` with a throwaway data dir and a loopback listener (HORSIE_BIND), waits for
# the embedded server's /api/v1/health to report "ok", then asks the app to quit and checks it
# exits on its own:
#   - Linux:   SIGTERM (main.rs routes it through the normal quit path).
#   - Windows: `taskkill /PID` without /F posts WM_CLOSE; GPUI quits when the last window closes.
#
# Usage: scripts/desktop-smoke.sh <path-to-horsie-binary>
# Linux needs a display: run under Xvfb (DISPLAY set) with a Vulkan driver (mesa lavapipe).
set -euo pipefail

bin="${1:?usage: desktop-smoke.sh <horsie binary>}"
port="${HORSIE_SMOKE_PORT:-47421}"
token="smoke-$RANDOM$RANDOM"
start_timeout="${HORSIE_SMOKE_START_TIMEOUT:-120}"
stop_timeout="${HORSIE_SMOKE_STOP_TIMEOUT:-60}"

data_dir="$(mktemp -d)"
log="$data_dir/horsie.log"
# The app reuses `server.local_token` from app-settings.json as the listener's bearer token.
printf '{"server":{"local_token":"%s"}}\n' "$token" > "$data_dir/app-settings.json"

"$bin" --version

echo "data dir: $data_dir"
HORSIE_DATA_DIR="$data_dir" HORSIE_BIND="127.0.0.1:$port" HORSIE_LOG_FILE="$log" \
  RUST_LOG="${RUST_LOG:-info}" "$bin" &
pid=$!

dump_log() {
  echo "----- horsie log -----"
  cat "$log" 2>/dev/null || true
  echo "----------------------"
}

alive() { kill -0 "$pid" 2>/dev/null; }

fail() {
  echo "FAIL: $*" >&2
  dump_log
  if alive; then kill -9 "$pid" 2>/dev/null || true; fi
  exit 1
}

url="http://127.0.0.1:$port/api/v1/health"
deadline=$((SECONDS + start_timeout))
body=""
while :; do
  alive || fail "app exited before the server was healthy"
  body="$(curl -fsS -H "Authorization: Bearer $token" "$url" 2>/dev/null || true)"
  if printf '%s' "$body" | grep -q '"status"[[:space:]]*:[[:space:]]*"ok"'; then
    break
  fi
  ((SECONDS < deadline)) || fail "no healthy /api/v1/health within ${start_timeout}s"
  sleep 1
done
echo "health: $body"

# computer_control is macOS-only, so it must not be offered here.
printf '%s' "$body" | grep -q '"computerControl"[[:space:]]*:[[:space:]]*false' \
  || fail "computerControl should be false off macOS"

# Unauthenticated requests must still be refused on the listener.
code="$(curl -s -o /dev/null -w '%{http_code}' "$url" || true)"
[[ "$code" == "401" ]] || fail "expected 401 without a token, got $code"

case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*)
    winpid="$(cat "/proc/$pid/winpid")"
    echo "closing window of PID $winpid (WM_CLOSE)"
    taskkill //PID "$winpid"
    ;;
  *)
    echo "sending SIGTERM to $pid"
    kill -TERM "$pid"
    ;;
esac

deadline=$((SECONDS + stop_timeout))
while alive; do
  ((SECONDS < deadline)) || fail "app still running ${stop_timeout}s after the quit request"
  sleep 1
done
status=0
wait "$pid" || status=$?
dump_log
[[ "$status" == "0" ]] || fail "app exited with status $status"
echo "PASS: started, served /api/v1/health, quit cleanly"
rm -rf "$data_dir"
