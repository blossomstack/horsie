#!/usr/bin/env bash
set -euo pipefail

# Isolated Horsie test-instance lifecycle helper.
# Makes spinning up, inspecting, stopping, and cleaning up an isolated Horsie
# instance (--data-dir /tmp/horsie-test --window-title "Horsie [TEST]")
# effortless and leak-free during self-development and UI verification.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

ACTION=""
PROFILE="debug"
BUILD=0
BINARY=""
DATA_DIR="/tmp/horsie-test"
WINDOW_TITLE="Horsie [TEST]"
TIMEOUT=15
FORCE=0
CLEAN=0
DRY_RUN=0

usage() {
    cat <<'EOF'
Usage: scripts/test-instance.sh <start|stop|status|clean> [OPTIONS]

Manage an isolated Horsie test instance for visual & interactive verification.

Commands:
  start                       Launch an isolated test instance
  stop                        Gracefully stop the test instance for --data-dir
  status                      Check whether the test instance is running
  clean                       Stop the test instance (if running) and delete --data-dir

Options:
  --build                     Run `cargo build` for horsie-app before starting
  --profile <debug|release>   Cargo profile to build/launch (default: debug)
  --binary <path>             Use an explicit horsie binary path
  --data-dir <path>           Isolated test data directory (default: /tmp/horsie-test)
  --title <title>             Window title for the test instance (default: "Horsie [TEST]")
  --window-title <title>      Alias for --title
  --timeout <secs>            Graceful stop timeout in seconds (default: 15)
  --force                     Allow SIGKILL if graceful stop times out
  --clean                     With `stop`, also remove --data-dir after stopping
  --dry-run                   Print planned actions and exit 0 without making changes
  -h, --help                  Show this help message

Safety:
  Refuses to run against the live Horsie or legacy Ti Agent data directories (~/.horsie, ~/.ti), $HOME, or /.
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

assert_safe_test_data_dir() {
    local dir="$1"
    local live_dir legacy_live_dir home_dir
    live_dir="$(normalize_path "$HOME/.horsie")"
    legacy_live_dir="$(normalize_path "$HOME/.ti")"
    home_dir="$(normalize_path "$HOME")"

    if [ -z "$dir" ] || [ "$dir" = "/" ] || [ "$dir" = "$home_dir" ] || [ "$dir" = "$live_dir" ] || [ "$dir" = "$legacy_live_dir" ]; then
        echo "Error: refusing to operate on unsafe/live data dir: '$dir'" >&2
        echo "Please pass an isolated test directory (e.g. --data-dir /tmp/horsie-test)." >&2
        exit 1
    fi
}

find_instance_pid() {
    local dir="$1"
    local pid_file="$dir/ti.pid"
    if [ -f "$pid_file" ]; then
        local candidate
        candidate="$(tr -d '[:space:]' < "$pid_file" 2>/dev/null || true)"
        if is_positive_int "$candidate" && is_ti_pid "$candidate"; then
            printf '%s\n' "$candidate"
            return 0
        fi
    fi

    # Fallback: scan process list for ti launched with matching --data-dir
    local line pid args exe proc_data_dir
    while IFS= read -r line; do
        case "$line" in
            *ti*) ;;
            *) continue ;;
        esac
        pid="$(printf '%s\n' "$line" | awk '{print $1}')"
        args="$(printf '%s\n' "$line" | sed -E 's/^[[:space:]]*[0-9]+[[:space:]]+//')"
        exe="$(printf '%s\n' "$args" | awk '{print $1}')"
        [ -n "$exe" ] && [ "$(basename -- "$exe")" = "ti" ] || continue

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
            if [ "$proc_data_dir" = "$dir" ]; then
                printf '%s\n' "$pid"
                return 0
            fi
        fi
    done < <(ps -axo pid=,args= 2>/dev/null || true)

    return 1
}

# Parse command and options
while [ $# -gt 0 ]; do
    case "$1" in
        start|stop|status|clean)
            if [ -n "$ACTION" ]; then
                echo "Error: multiple commands specified ('$ACTION' and '$1')" >&2
                exit 2
            fi
            ACTION="$1"
            shift
            ;;
        --build)
            BUILD=1
            shift
            ;;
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
            shift 2
            ;;
        --binary=*)
            BINARY="${1#--binary=}"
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
        --title|--window-title)
            [ $# -ge 2 ] || { echo "Error: $1 requires a value" >&2; exit 2; }
            WINDOW_TITLE="$2"
            shift 2
            ;;
        --title=*)
            WINDOW_TITLE="${1#--title=}"
            shift
            ;;
        --window-title=*)
            WINDOW_TITLE="${1#--window-title=}"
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
        --force)
            FORCE=1
            shift
            ;;
        --clean)
            CLEAN=1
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
            echo "Error: unknown argument '$1'" >&2
            echo "Run '$0 --help' for usage." >&2
            exit 2
            ;;
    esac
done

if [ -z "$ACTION" ]; then
    usage >&2
    exit 2
fi

case "$PROFILE" in
    debug|release) ;;
    *)
        echo "Error: --profile must be 'debug' or 'release' (got '$PROFILE')" >&2
        exit 2
        ;;
esac

if ! is_positive_int "$TIMEOUT"; then
    echo "Error: --timeout must be a positive integer (got '$TIMEOUT')" >&2
    exit 2
fi

DATA_DIR="$(normalize_path "$DATA_DIR")"
assert_safe_test_data_dir "$DATA_DIR"

if [ -z "$BINARY" ]; then
    TARGET_DIR="$(normalize_path "${CARGO_TARGET_DIR:-$REPO_ROOT/target}")"
    BINARY="$TARGET_DIR/$PROFILE/horsie"
else
    BINARY="$(normalize_path "$BINARY")"
fi

stop_instance() {
    local pid=""
    pid="$(find_instance_pid "$DATA_DIR" || true)"

    if [ "$DRY_RUN" -eq 1 ]; then
        echo "=== Horsie Test Instance: stop (dry-run) ==="
        echo "Data dir:       $DATA_DIR"
        if [ -n "$pid" ]; then
            echo "Target PID:     $pid"
            echo "Shutdown mode:  ti.shutdown + SIGTERM fallback (timeout: ${TIMEOUT}s, force: $FORCE)"
        else
            echo "Target PID:     none (not running)"
        fi
        if [ "$CLEAN" -eq 1 ]; then
            echo "Cleanup:        rm -rf \"$DATA_DIR\""
        fi
        return 0
    fi

    if [ -z "$pid" ]; then
        echo "[test-instance] No running test instance found for $DATA_DIR"
        rm -f "$DATA_DIR/ti.pid" "$DATA_DIR/ti.shutdown" 2>/dev/null || true
    else
        echo "[test-instance] Stopping test instance PID $pid (data_dir: $DATA_DIR)"
        local shutdown_file="$DATA_DIR/ti.shutdown"
        mkdir -p "$DATA_DIR"
        printf '%s\n' "$pid" > "$shutdown_file"

        local max_ticks=$((TIMEOUT * 2))
        local sigterm_sent=0
        local tick=0

        while kill -0 "$pid" 2>/dev/null; do
            if [ "$sigterm_sent" -eq 0 ] && [ "$tick" -ge 4 ]; then
                kill -TERM "$pid" 2>/dev/null || true
                sigterm_sent=1
            fi
            if [ "$tick" -ge "$max_ticks" ]; then
                break
            fi
            sleep 0.5
            tick=$((tick + 1))
        done

        rm -f "$shutdown_file"

        if kill -0 "$pid" 2>/dev/null; then
            if [ "$FORCE" -eq 1 ]; then
                echo "[test-instance] Graceful stop timed out; sending SIGKILL to PID $pid"
                kill -KILL "$pid" 2>/dev/null || true
                for _ in 1 2 3 4 5 6; do
                    kill -0 "$pid" 2>/dev/null || break
                    sleep 0.5
                done
            else
                echo "Error: test instance PID $pid did not exit within ${TIMEOUT}s (re-run with --force to SIGKILL)." >&2
                exit 1
            fi
        fi

        rm -f "$DATA_DIR/ti.pid" 2>/dev/null || true
        echo "[test-instance] Test instance PID $pid stopped cleanly."
    fi

    if [ "$CLEAN" -eq 1 ]; then
        echo "[test-instance] Removing test data dir: $DATA_DIR"
        rm -rf "$DATA_DIR"
    fi
}

case "$ACTION" in
    start)
        EXISTING_PID="$(find_instance_pid "$DATA_DIR" || true)"
        TIMESTAMP="$(date '+%Y%m%d-%H%M%S')"
        LOG_DIR="$DATA_DIR/logs"
        APP_LOG="$LOG_DIR/ti-$TIMESTAMP.log"

        if [ "$DRY_RUN" -eq 1 ]; then
            echo "=== Horsie Test Instance: start (dry-run) ==="
            echo "Repo root:      $REPO_ROOT"
            echo "Profile:        $PROFILE"
            if [ "$BUILD" -eq 1 ]; then
                if [ "$PROFILE" = "release" ]; then
                    echo "Build step:     scripts/build-web.sh && cargo build --release -p horsie-app"
                else
                    echo "Build step:     scripts/build-web.sh --if-available && cargo build -p horsie-app"
                fi
            else
                echo "Build step:     SKIPPED (pass --build to compile first)"
            fi
            echo "Binary path:    $BINARY"
            echo "Data dir:       $DATA_DIR"
            echo "Window title:   $WINDOW_TITLE"
            echo "App log:        $APP_LOG"
            echo "Launch command: \"$BINARY\" --data-dir \"$DATA_DIR\" --window-title \"$WINDOW_TITLE\""
            exit 0
        fi

        if [ -n "$EXISTING_PID" ]; then
            echo "Error: a test instance is already running for $DATA_DIR (PID: $EXISTING_PID)." >&2
            echo "Run '$0 stop --data-dir \"$DATA_DIR\"' first." >&2
            exit 1
        fi

        if [ "$BUILD" -eq 1 ]; then
            # The Web UI first: release binaries embed web/dist.
            if [ "$PROFILE" = "release" ]; then
                "$REPO_ROOT/scripts/build-web.sh"
                echo "[test-instance] Building release binary: cargo build --release -p horsie-app"
                (cd "$REPO_ROOT" && cargo build --release -p horsie-app)
            else
                "$REPO_ROOT/scripts/build-web.sh" --if-available
                echo "[test-instance] Building debug binary: cargo build -p horsie-app"
                (cd "$REPO_ROOT" && cargo build -p horsie-app)
            fi
        fi

        if [ ! -f "$BINARY" ] || [ ! -x "$BINARY" ]; then
            echo "Error: Horsie binary not found or not executable at: $BINARY" >&2
            echo "Re-run with --build to compile it first." >&2
            exit 1
        fi

        mkdir -p "$LOG_DIR"
        rm -f "$DATA_DIR/ti.shutdown"

        echo "[test-instance] Launching isolated Horsie test instance..."
        nohup "$BINARY" \
            --data-dir "$DATA_DIR" \
            --window-title "$WINDOW_TITLE" \
            </dev/null >>"$APP_LOG" 2>&1 &
        NEW_PID=$!
        disown "$NEW_PID" 2>/dev/null || true

        sleep 1
        if ! kill -0 "$NEW_PID" 2>/dev/null; then
            echo "Error: test instance exited immediately. Check log: $APP_LOG" >&2
            exit 1
        fi

        echo "[test-instance] Started successfully."
        echo "  PID:          $NEW_PID"
        echo "  Data dir:     $DATA_DIR"
        echo "  Window title: $WINDOW_TITLE"
        echo "  Log file:     $APP_LOG"
        ;;

    stop)
        stop_instance
        ;;

    clean)
        CLEAN=1
        stop_instance
        ;;

    status)
        PID="$(find_instance_pid "$DATA_DIR" || true)"
        echo "Data dir:       $DATA_DIR"
        if [ -n "$PID" ]; then
            echo "Status:         running (PID: $PID)"
        else
            echo "Status:         stopped"
        fi
        if [ -d "$DATA_DIR/logs" ]; then
            LATEST_LOG="$(ls -t "$DATA_DIR/logs"/ti-*.log 2>/dev/null | head -n 1 || true)"
            if [ -n "$LATEST_LOG" ]; then
                echo "Latest log:     $LATEST_LOG"
            fi
        fi
        ;;
esac
