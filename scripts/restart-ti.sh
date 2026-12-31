#!/usr/bin/env bash
set -euo pipefail

# Graceful self-restart helper for Horsie.
# Runs pre-flight test/build gates, detects the target Horsie instance without
# touching isolated --data-dir test instances, and spawns a detached helper
# that waits for a clean shutdown before launching the new binary.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

PROFILE="release"
BINARY=""
DATA_DIR="${HORSIE_DATA_DIR:-${TI_DATA_DIR:-$HOME/.horsie}}"
WINDOW_TITLE=""
TARGET_PID=""
TIMEOUT=60
SIGNAL_DELAY=3
FORCE=0
SKIP_TESTS=0
SKIP_BUILD=0
DRY_RUN=0

usage() {
    cat <<'EOF'
Usage: scripts/restart-ti.sh [OPTIONS]

Safely test, build, gracefully stop, and relaunch Horsie.

Options:
  --profile <release|debug>   Cargo build profile (default: release)
  --binary <path>             Use an explicit horsie binary (implies --skip-build)
  --data-dir <path>           Target Horsie data dir (default: $HORSIE_DATA_DIR, $TI_DATA_DIR, or ~/.horsie)
  --window-title <title>      Optional window title to pass to the relaunched instance
  --pid <pid>                 Explicit PID of the Horsie instance to restart
  --timeout <secs>            Max seconds to wait for graceful exit (default: 60)
  --signal-delay <secs>       Seconds before SIGTERM fallback for legacy binaries (default: 3)
  --force                     Allow SIGKILL if graceful shutdown times out (default: off)
  --skip-tests                Skip `cargo test --workspace` pre-flight gate
  --skip-build                Skip `cargo build` and use existing target/<profile>/horsie
  --dry-run                   Print the planned steps and exit 0 without making changes
  -h, --help                  Show this help message

Graceful Shutdown Behavior:
  - When the target instance recorded `<data-dir>/ti.pid`, the detached helper
    writes `<data-dir>/ti.shutdown` so Ti Agent waits for any active turns to
    finish before calling `cx.quit()` and flushing SQLite state.
  - For legacy binaries without `ti.pid`, the helper writes `ti.shutdown`,
    waits `--signal-delay` seconds, then sends SIGTERM.
  - SIGKILL is never sent unless `--force` is explicitly provided.
EOF
}

expand_path() {
    local raw="$1"
    case "$raw" in
        "~")
            printf '%s\n' "$HOME"
            ;;
        "~/"*)
            printf '%s/%s\n' "$HOME" "${raw#\~/}"
            ;;
        /*)
            printf '%s\n' "$raw"
            ;;
        *)
            printf '%s/%s\n' "$(pwd)" "$raw"
            ;;
    esac
}

normalize_path() {
    local p
    p="$(expand_path "$1")"
    while [ "$p" != "/" ] && [ "${p%/}" != "$p" ]; do
        p="${p%/}"
    done
    printf '%s\n' "$p"
}

is_positive_int() {
    case "$1" in
        ''|*[!0-9]*) return 1 ;;
        0) return 1 ;;
        *) return 0 ;;
    esac
}

is_non_negative_int() {
    case "$1" in
        ''|*[!0-9]*) return 1 ;;
        *) return 0 ;;
    esac
}

is_ti_pid() {
    local pid="$1"
    if ! kill -0 "$pid" 2>/dev/null; then
        return 1
    fi
    local comm
    comm="$(ps -p "$pid" -o comm= 2>/dev/null | awk '{print $1}' || true)"
    local base
    base="$(basename -- "$comm")"
    [ -n "$comm" ] && { [ "$base" = "horsie" ] || [ "$base" = "ti" ]; }
}

# Parse CLI flags
while [ $# -gt 0 ]; do
    case "$1" in
        --profile)
            [ $# -ge 2 ] || { echo "Error: --profile requires a value" >&2; exit 2; }
            PROFILE="$2"
            shift 2
            ;;
        --profile=*)
            PROFILE="${1#--profile=}"
            shift
            ;;
        --binary)
            [ $# -ge 2 ] || { echo "Error: --binary requires a value" >&2; exit 2; }
            BINARY="$2"
            SKIP_BUILD=1
            shift 2
            ;;
        --binary=*)
            BINARY="${1#--binary=}"
            SKIP_BUILD=1
            shift
            ;;
        --data-dir)
            [ $# -ge 2 ] || { echo "Error: --data-dir requires a value" >&2; exit 2; }
            DATA_DIR="$2"
            shift 2
            ;;
        --data-dir=*)
            DATA_DIR="${1#--data-dir=}"
            shift
            ;;
        --window-title)
            [ $# -ge 2 ] || { echo "Error: --window-title requires a value" >&2; exit 2; }
            WINDOW_TITLE="$2"
            shift 2
            ;;
        --window-title=*)
            WINDOW_TITLE="${1#--window-title=}"
            shift
            ;;
        --pid)
            [ $# -ge 2 ] || { echo "Error: --pid requires a value" >&2; exit 2; }
            TARGET_PID="$2"
            shift 2
            ;;
        --pid=*)
            TARGET_PID="${1#--pid=}"
            shift
            ;;
        --timeout)
            [ $# -ge 2 ] || { echo "Error: --timeout requires a value" >&2; exit 2; }
            TIMEOUT="$2"
            shift 2
            ;;
        --timeout=*)
            TIMEOUT="${1#--timeout=}"
            shift
            ;;
        --signal-delay)
            [ $# -ge 2 ] || { echo "Error: --signal-delay requires a value" >&2; exit 2; }
            SIGNAL_DELAY="$2"
            shift 2
            ;;
        --signal-delay=*)
            SIGNAL_DELAY="${1#--signal-delay=}"
            shift
            ;;
        --force)
            FORCE=1
            shift
            ;;
        --skip-tests)
            SKIP_TESTS=1
            shift
            ;;
        --skip-build)
            SKIP_BUILD=1
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Error: unknown option '$1'" >&2
            echo "Run '$0 --help' for usage." >&2
            exit 2
            ;;
    esac
done

case "$PROFILE" in
    release|debug) ;;
    *)
        echo "Error: --profile must be 'release' or 'debug' (got '$PROFILE')" >&2
        exit 2
        ;;
esac

if ! is_positive_int "$TIMEOUT"; then
    echo "Error: --timeout must be a positive integer (got '$TIMEOUT')" >&2
    exit 2
fi

if ! is_non_negative_int "$SIGNAL_DELAY"; then
    echo "Error: --signal-delay must be a non-negative integer (got '$SIGNAL_DELAY')" >&2
    exit 2
fi

DATA_DIR="$(normalize_path "$DATA_DIR")"
DEFAULT_DATA_DIR="$(normalize_path "$HOME/.horsie")"

if [ -z "$BINARY" ]; then
    TARGET_DIR="$(normalize_path "${CARGO_TARGET_DIR:-$REPO_ROOT/target}")"
    BINARY="$TARGET_DIR/$PROFILE/horsie"
else
    BINARY="$(normalize_path "$BINARY")"
fi

# Detect target Ti Agent process without touching isolated --data-dir test instances.
PID_SOURCE="none"
PID_FILE="$DATA_DIR/ti.pid"

if [ -n "$TARGET_PID" ]; then
    if ! is_positive_int "$TARGET_PID"; then
        echo "Error: --pid must be a positive integer (got '$TARGET_PID')" >&2
        exit 2
    fi
    if kill -0 "$TARGET_PID" 2>/dev/null; then
        if [ -f "$PID_FILE" ] && [ "$(tr -d '[:space:]' < "$PID_FILE" 2>/dev/null || true)" = "$TARGET_PID" ]; then
            PID_SOURCE="pid_file"
        else
            PID_SOURCE="explicit_pid"
        fi
    else
        echo "Warning: specified --pid $TARGET_PID is not running; will launch a fresh instance." >&2
        TARGET_PID=""
        PID_SOURCE="none"
    fi
elif [ -f "$PID_FILE" ]; then
    CANDIDATE_PID="$(tr -d '[:space:]' < "$PID_FILE" 2>/dev/null || true)"
    if is_positive_int "$CANDIDATE_PID" && is_ti_pid "$CANDIDATE_PID"; then
        TARGET_PID="$CANDIDATE_PID"
        PID_SOURCE="pid_file"
    fi
fi

if [ -z "$TARGET_PID" ] && [ "$PID_SOURCE" = "none" ]; then
    MATCHING_PIDS=()
    while IFS= read -r line; do
        case "$line" in
            *ti*) ;;
            *) continue ;;
        esac
        pid="$(printf '%s\n' "$line" | awk '{print $1}')"
        args="$(printf '%s\n' "$line" | sed -E 's/^[[:space:]]*[0-9]+[[:space:]]+//')"
        exe="$(printf '%s\n' "$args" | awk '{print $1}')"
        [ -n "$exe" ] && [ "$(basename -- "$exe")" = "ti" ] || continue

        # Extract --data-dir if present on the command line
        proc_data_dir=""
        case " $args " in
            *" --data-dir="*)
                proc_data_dir="$(printf '%s\n' "$args" | sed -nE 's/.*--data-dir=([^[:space:]]+).*/\1/p')"
                ;;
            *" --data-dir "*)
                proc_data_dir="$(printf '%s\n' "$args" | sed -nE 's/.*--data-dir[[:space:]]+([^[:space:]]+).*/\1/p')"
                ;;
        esac

        if [ -n "$proc_data_dir" ]; then
            proc_data_dir="$(normalize_path "$proc_data_dir")"
            if [ "$proc_data_dir" = "$DATA_DIR" ]; then
                MATCHING_PIDS+=("$pid")
            fi
        else
            # Process launched without --data-dir uses the default ~/.ti data dir
            if [ "$DATA_DIR" = "$DEFAULT_DATA_DIR" ]; then
                MATCHING_PIDS+=("$pid")
            fi
        fi
    done < <(ps -axo pid=,args= 2>/dev/null || true)

    if [ "${#MATCHING_PIDS[@]}" -eq 1 ]; then
        TARGET_PID="${MATCHING_PIDS[0]}"
        PID_SOURCE="process_scan"
    elif [ "${#MATCHING_PIDS[@]}" -gt 1 ]; then
        echo "Error: multiple matching Ti Agent processes found for data dir '$DATA_DIR': ${MATCHING_PIDS[*]}" >&2
        echo "Please re-run with --pid <pid> to select the exact instance." >&2
        exit 1
    fi
fi

TIMESTAMP="$(date '+%Y%m%d-%H%M%S')"
LOG_DIR="$DATA_DIR/logs"
APP_LOG="$LOG_DIR/ti-$TIMESTAMP.log"
HELPER_LOG="$LOG_DIR/restart-helper-$TIMESTAMP.log"

LAUNCH_CMD_DISPLAY="\"$BINARY\" --data-dir \"$DATA_DIR\""
if [ -n "$WINDOW_TITLE" ]; then
    LAUNCH_CMD_DISPLAY="$LAUNCH_CMD_DISPLAY --window-title \"$WINDOW_TITLE\""
fi

if [ "$DRY_RUN" -eq 1 ]; then
    echo "=== Horsie Graceful Restart (dry-run) ==="
    echo "Repo root:      $REPO_ROOT"
    echo "Profile:        $PROFILE"
    if [ "$SKIP_TESTS" -eq 1 ]; then
        echo "Pre-flight test: SKIPPED (--skip-tests)"
    else
        echo "Pre-flight test: cargo test --workspace"
    fi
    if [ "$SKIP_BUILD" -eq 1 ]; then
        echo "Build step:     SKIPPED (--skip-build or --binary)"
    elif [ "$PROFILE" = "release" ]; then
        echo "Build step:     scripts/build-web.sh && cargo build --release -p horsie-app"
    else
        echo "Build step:     scripts/build-web.sh --if-available && cargo build -p horsie-app"
    fi
    echo "Binary path:    $BINARY"
    echo "Data dir:       $DATA_DIR"
    if [ -n "$WINDOW_TITLE" ]; then
        echo "Window title:   $WINDOW_TITLE"
    fi
    if [ -n "$TARGET_PID" ]; then
        echo "Target PID:     $TARGET_PID (source: $PID_SOURCE)"
        if [ "$PID_SOURCE" = "pid_file" ]; then
            echo "Shutdown mode:  idle-aware via $DATA_DIR/ti.shutdown (timeout: ${TIMEOUT}s, force: $FORCE)"
        else
            echo "Shutdown mode:  $DATA_DIR/ti.shutdown + SIGTERM after ${SIGNAL_DELAY}s (timeout: ${TIMEOUT}s, force: $FORCE)"
        fi
    else
        echo "Target PID:     none (fresh launch)"
    fi
    echo "App log:        $APP_LOG"
    echo "Helper log:     $HELPER_LOG"
    echo "Launch command: $LAUNCH_CMD_DISPLAY"
    exit 0
fi

# Step 0: Web UI (release binaries embed web/dist). Runs before the slow cargo gates so a
# missing Node or a broken web build fails in seconds, not after the test run.
if [ "$SKIP_BUILD" -eq 0 ]; then
    if [ "$PROFILE" = "release" ]; then
        "$REPO_ROOT/scripts/build-web.sh"
    else
        "$REPO_ROOT/scripts/build-web.sh" --if-available
    fi
fi

# Step 1: Pre-flight test gate
if [ "$SKIP_TESTS" -eq 0 ]; then
    echo "[restart-ti] Running pre-flight tests: cargo test --workspace"
    (cd "$REPO_ROOT" && cargo test --workspace)
fi

# Step 2: Build gate
if [ "$SKIP_BUILD" -eq 0 ]; then
    if [ "$PROFILE" = "release" ]; then
        echo "[restart-ti] Building release binary: cargo build --release -p horsie-app"
        (cd "$REPO_ROOT" && cargo build --release -p horsie-app)
    else
        echo "[restart-ti] Building debug binary: cargo build -p horsie-app"
        (cd "$REPO_ROOT" && cargo build -p horsie-app)
    fi
fi

# Step 3: Verify built binary
if [ ! -f "$BINARY" ] || [ ! -x "$BINARY" ]; then
    echo "Error: Horsie binary not found or not executable at: $BINARY" >&2
    exit 1
fi

mkdir -p "$LOG_DIR"

# Step 4: Spawn detached handoff helper so it survives the old Horsie instance exiting.
echo "[restart-ti] Spawning detached restart helper (log: $HELPER_LOG)"
if [ -n "$TARGET_PID" ]; then
    echo "[restart-ti] Target PID: $TARGET_PID (source: $PID_SOURCE, timeout: ${TIMEOUT}s)"
else
    echo "[restart-ti] No running Horsie instance detected for $DATA_DIR; launching fresh instance."
fi

TI_RESTART_BINARY="$BINARY" \
TI_RESTART_DATA_DIR="$DATA_DIR" \
TI_RESTART_WINDOW_TITLE="$WINDOW_TITLE" \
TI_RESTART_TARGET_PID="$TARGET_PID" \
TI_RESTART_PID_SOURCE="$PID_SOURCE" \
TI_RESTART_TIMEOUT="$TIMEOUT" \
TI_RESTART_SIGNAL_DELAY="$SIGNAL_DELAY" \
TI_RESTART_FORCE="$FORCE" \
TI_RESTART_APP_LOG="$APP_LOG" \
nohup bash -c '
set -euo pipefail

log() {
    printf "[%s] %s\n" "$(date "+%Y-%m-%d %H:%M:%S")" "$*"
}

shutdown_file="$TI_RESTART_DATA_DIR/ti.shutdown"

if [ -n "$TI_RESTART_TARGET_PID" ] && kill -0 "$TI_RESTART_TARGET_PID" 2>/dev/null; then
    log "Requesting graceful shutdown for PID $TI_RESTART_TARGET_PID (source: $TI_RESTART_PID_SOURCE)"
    printf "%s\n" "$TI_RESTART_TARGET_PID" > "$shutdown_file"

    max_ticks=$((TI_RESTART_TIMEOUT * 2))
    signal_ticks=$((TI_RESTART_SIGNAL_DELAY * 2))
    sigterm_sent=0
    tick=0

    while kill -0 "$TI_RESTART_TARGET_PID" 2>/dev/null; do
        if [ "$TI_RESTART_PID_SOURCE" != "pid_file" ] && [ "$sigterm_sent" -eq 0 ] && [ "$tick" -ge "$signal_ticks" ]; then
            log "Legacy/external PID $TI_RESTART_TARGET_PID still running after ${TI_RESTART_SIGNAL_DELAY}s; sending SIGTERM"
            kill -TERM "$TI_RESTART_TARGET_PID" 2>/dev/null || true
            sigterm_sent=1
        fi
        if [ "$tick" -ge "$max_ticks" ]; then
            break
        fi
        sleep 0.5
        tick=$((tick + 1))
    done

    if kill -0 "$TI_RESTART_TARGET_PID" 2>/dev/null; then
        rm -f "$shutdown_file"
        if [ "$TI_RESTART_FORCE" -eq 1 ]; then
            log "Graceful shutdown timed out after ${TI_RESTART_TIMEOUT}s; --force enabled, sending SIGKILL to PID $TI_RESTART_TARGET_PID"
            kill -KILL "$TI_RESTART_TARGET_PID" 2>/dev/null || true
            for _ in 1 2 3 4 5 6 7 8 9 10; do
                kill -0 "$TI_RESTART_TARGET_PID" 2>/dev/null || break
                sleep 0.5
            done
        else
            log "ERROR: PID $TI_RESTART_TARGET_PID did not exit within ${TI_RESTART_TIMEOUT}s (active turn may still be running). Aborting restart without SIGKILL."
            exit 1
        fi
    else
        log "Old Horsie PID $TI_RESTART_TARGET_PID exited cleanly."
    fi
fi

rm -f "$shutdown_file"

log "Launching new Horsie binary: $TI_RESTART_BINARY (data_dir=$TI_RESTART_DATA_DIR)"
if [ -n "$TI_RESTART_WINDOW_TITLE" ]; then
    nohup "$TI_RESTART_BINARY" \
        --data-dir "$TI_RESTART_DATA_DIR" \
        --window-title "$TI_RESTART_WINDOW_TITLE" \
        </dev/null >>"$TI_RESTART_APP_LOG" 2>&1 &
else
    nohup "$TI_RESTART_BINARY" \
        --data-dir "$TI_RESTART_DATA_DIR" \
        </dev/null >>"$TI_RESTART_APP_LOG" 2>&1 &
fi
new_pid=$!
log "Launched new Horsie instance with PID $new_pid (app log: $TI_RESTART_APP_LOG)"
' </dev/null >>"$HELPER_LOG" 2>&1 &

HELPER_PID=$!
disown "$HELPER_PID" 2>/dev/null || true

echo "[restart-ti] Detached helper started (PID: $HELPER_PID)."
echo "[restart-ti] App log will be written to: $APP_LOG"
