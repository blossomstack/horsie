#!/usr/bin/env bash
# Smoke test for the desktop app on Linux / Windows CI (#HorsieDev/211, #HorsieDev/213).
#
# Launches `horsie` with a throwaway data dir and a loopback listener (HORSIE_BIND), waits for
# the embedded server's /api/v1/health to report "ok" and the first frame, checks the tray
# initialised (ok or "no tray host", both pass), checks that a second launch on the same data
# dir asks the running app to show its window and exits 0 (single instance), then closes the
# app and checks it exits on its own:
#   - Linux:   without a tray, a real window close (WM_DELETE_WINDOW, as a window manager
#              sends it) must quit; with a tray, SIGTERM (main.rs routes it through quit).
#   - Windows: `taskkill /PID` without /F posts WM_CLOSE. With a tray icon that hides the window
#              (the app must keep running); a second launch then shows it again, and the tray
#              menu's Quit command (driven through the HORSIE_TEST_HOOKS file hook) quits it.
#              Without a tray, WM_CLOSE quits as before.
# Afterwards the log must have no panics, no Horsie ERRORs and no font-load failures.
#
# Usage: scripts/desktop-smoke.sh <path-to-horsie-binary>
# Linux needs a display: run under Xvfb (DISPLAY set) with a Vulkan driver (mesa lavapipe),
# and python3-xlib for scripts/x11-close-window.py.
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
  HORSIE_TEST_HOOKS=1 RUST_LOG="${RUST_LOG:-info}" "$bin" &
pid=$!
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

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
  # The app keeps running when the listener can't bind (e.g. port taken); don't wait it out.
  if grep -q "failed to start remote TCP listener" "$log" 2>/dev/null; then
    fail "listener failed to bind 127.0.0.1:$port"
  fi
  body="$(curl -fsS --max-time 5 -H "Authorization: Bearer $token" "$url" 2>/dev/null || true)"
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
code="$(curl -s --max-time 5 -o /dev/null -w '%{http_code}' "$url" || true)"
[[ "$code" == "401" ]] || fail "expected 401 without a token, got $code"

# The server answers before the GPUI window (and the SIGTERM handler) exist; quitting earlier
# would race them. The root view logs this line from its first render.
while ! grep -q "first frame rendered" "$log" 2>/dev/null; do
  alive || fail "app exited before its first frame"
  ((SECONDS < deadline)) || fail "no first frame within ${start_timeout}s"
  sleep 1
done

# The tray starts with the app (on its own thread on Linux): either a tray icon is up, or there
# is no tray host (no D-Bus session or StatusNotifierWatcher, e.g. under Xvfb) and closing the
# window quits. Both are fine; a missing line means tray init never ran or hung.
tray_re="tray init: (ok|no tray host)"
while ! grep -Eq "$tray_re" "$log" 2>/dev/null; do
  alive || fail "app exited before tray init"
  ((SECONDS < deadline)) || fail "no tray init line within ${start_timeout}s"
  sleep 1
done
tray_line="$(grep -Eo "$tray_re[^\"]*" "$log" | head -n 1)"
echo "tray: $tray_line"
tray_ok=""
if grep -q "tray init: ok" "$log"; then tray_ok=1; fi

# Waits up to $2 seconds for the app log to contain $1.
wait_for_log() {
  local pattern="$1" until=$((SECONDS + $2))
  while ! grep -q "$pattern" "$log" 2>/dev/null; do
    alive || fail "app exited while waiting for \"$pattern\""
    ((SECONDS < until)) || fail "no \"$pattern\" in the log within $2s"
    sleep 1
  done
}

# Single instance: a second launch on the same data dir must not start; it asks the running
# app to show its window and exits 0.
second_instance_shows_first() {
  local second_log="$data_dir/second.log" second_status=0
  HORSIE_DATA_DIR="$data_dir" HORSIE_LOG_FILE="$second_log" RUST_LOG=info \
    "$bin" > /dev/null || second_status=$?
  if [[ "$second_status" != "0" ]]; then
    cat "$second_log" 2>/dev/null || true
    fail "second instance exited with status $second_status"
  fi
  grep -q "another Horsie instance owns this data dir" "$second_log" \
    || fail "second instance did not defer to the running one"
  wait_for_log "show request from a second launch" 15
  echo "second launch exited 0 and the running app was asked to show its window"
}

case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*)
    winpid="$(cat "/proc/$pid/winpid" 2>/dev/null)" || fail "no Windows PID for $pid"
    echo "closing window of PID $winpid (WM_CLOSE)"
    sent=""
    for _ in 1 2 3 4 5; do
      if taskkill //PID "$winpid"; then sent=1; break; fi
      sleep 2
    done
    [[ -n "$sent" ]] || fail "taskkill could not ask PID $winpid to close"
    if [[ -n "$tray_ok" ]]; then
      # Hide-to-tray: the close request must not quit the app.
      wait_for_log "window close: hiding to the system tray" 15
      sleep 2
      alive || fail "app exited after hiding to the tray"
      echo "window hidden to the tray"
      # Getting it back: launching Horsie again shows the hidden window.
      second_instance_shows_first
      wait_for_log "window shown" 15
      # Quit through the tray menu's Quit command.
      echo "quit" > "$data_dir/horsie.tray-command"
      wait_for_log "tray: quit" 15
      echo "quit through the tray's Quit command"
    fi
    ;;
  *)
    second_instance_shows_first
    if [[ -n "$tray_ok" ]]; then
      echo "sending SIGTERM to $pid"
      kill -TERM "$pid" || fail "could not signal $pid"
    else
      # No tray: a window close from the window manager must quit the app.
      python3 "$script_dir/x11-close-window.py" "$pid" || fail "could not close the window"
    fi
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
# A clean exit can still hide a broken run: no panics, and no ERROR from Horsie's own targets
# (`horsie`, `horsie_server`, ...; third-party ERRORs such as gpui's xinput notice are ignored).
if grep -q "panicked at" "$log"; then fail "a thread panicked"; fi
# GPUI logs these (with an empty target) when a platform call re-enters it during an update,
# e.g. a Win32 ShowWindow made inside update_window; frames and input are dropped.
if grep -q "RefCell already borrowed" "$log"; then fail "re-entrant App borrow"; fi
if grep -Eq " ERROR .*\bhorsie(_[a-z]+)?(::[A-Za-z0-9_]+)*:" "$log"; then
  fail "Horsie logged an ERROR"
fi
# Every font the UI asks for must load (Linux maps .SystemUIFont to an installed family). The
# one exception is gpui-kit's deliberate probe for a family that exists nowhere.
if grep "failed to load font" "$log" | grep -vq "gpui-kit-font-that-is-not-installed"; then
  grep "failed to load font" "$log" | grep -v "gpui-kit-font-that-is-not-installed" >&2
  fail "font load errors in the log"
fi
echo "PASS: started, served /api/v1/health, rendered, $tray_line, quit cleanly, fonts loaded"
rm -rf "$data_dir"
