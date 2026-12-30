#!/usr/bin/env bash
set -euo pipefail

# Run cargo with a per-worktree CARGO_TARGET_DIR so concurrent builds across
# git worktrees cannot overwrite each other's workspace-crate rlibs.

usage() {
    cat <<'EOF'
Usage: scripts/cargo-wt.sh [--print-target-dir] [CARGO_ARGS...]

Runs `cargo` with CARGO_TARGET_DIR scoped to the current git worktree
(<worktree>/target) unless CARGO_TARGET_DIR is already explicitly set.

If CARGO_TARGET_DIR points into another git worktree's target directory, the
script aborts to prevent stale/mixed workspace-crate artifacts. Set
HORSIE_ALLOW_SHARED_TARGET=1 to override intentionally when no other worktree
is building concurrently.

Options:
  --print-target-dir   Print the resolved CARGO_TARGET_DIR and exit
  -h, --help           Show this help message

Examples:
  scripts/cargo-wt.sh +1.100.0 check --locked --workspace
  scripts/cargo-wt.sh +1.100.0 test --locked --workspace
  CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 scripts/cargo-wt.sh +1.100.0 check --workspace
EOF
}

PRINT_ONLY=0
if [ $# -gt 0 ]; then
    case "$1" in
        -h|--help)
            usage
            exit 0
            ;;
        --print-target-dir)
            PRINT_ONLY=1
            shift
            ;;
    esac
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
FALLBACK_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

if WORKTREE_ROOT="$(git rev-parse --show-toplevel 2>/dev/null)"; then
    :
else
    WORKTREE_ROOT="$FALLBACK_ROOT"
fi

normalize_path() {
    local raw="$1"
    case "$raw" in
        "~") raw="$HOME" ;;
        "~/"*) raw="$HOME/${raw#\~/}" ;;
        /*) ;;
        *) raw="$(pwd)/$raw" ;;
    esac
    if [ -d "$raw" ]; then
        (cd "$raw" && pwd -P)
        return 0
    fi
    local parent base
    parent="$(dirname "$raw")"
    base="$(basename "$raw")"
    if [ -d "$parent" ]; then
        printf '%s/%s\n' "$(cd "$parent" && pwd -P)" "$base"
        return 0
    fi
    while [ "$raw" != "/" ] && [ "${raw%/}" != "$raw" ]; do
        raw="${raw%/}"
    done
    printf '%s\n' "$raw"
}

WORKTREE_ROOT="$(normalize_path "$WORKTREE_ROOT")"

if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    RESOLVED_TARGET="$(normalize_path "$CARGO_TARGET_DIR")"
    if [ "${HORSIE_ALLOW_SHARED_TARGET:-0}" != "1" ]; then
        while IFS= read -r line; do
            case "$line" in
                "worktree "*)
                    other_wt="${line#worktree }"
                    other_wt="$(normalize_path "$other_wt")"
                    if [ "$other_wt" != "$WORKTREE_ROOT" ]; then
                        other_target="$other_wt/target"
                        case "$RESOLVED_TARGET" in
                            "$other_target"|"$other_target"/*)
                                echo "Error: CARGO_TARGET_DIR ($RESOLVED_TARGET) belongs to another worktree ($other_wt)." >&2
                                echo "Sharing a target directory across worktrees can mix up workspace-crate rlibs." >&2
                                echo "Unset CARGO_TARGET_DIR to use $WORKTREE_ROOT/target, or set HORSIE_ALLOW_SHARED_TARGET=1 to override." >&2
                                exit 1
                                ;;
                        esac
                    fi
                    ;;
            esac
        done < <(git -C "$WORKTREE_ROOT" worktree list --porcelain 2>/dev/null || true)
    fi
    export CARGO_TARGET_DIR="$RESOLVED_TARGET"
else
    export CARGO_TARGET_DIR="$WORKTREE_ROOT/target"
fi

if [ "$PRINT_ONLY" -eq 1 ]; then
    printf '%s\n' "$CARGO_TARGET_DIR"
    exit 0
fi

if [ $# -eq 0 ]; then
    usage >&2
    exit 2
fi

exec cargo "$@"
