# Horsie Self-Development & Verification Workflow

This guide describes the end-to-end workflow for developing, visually verifying, committing, and gracefully restarting Horsie without risking your live `~/.horsie` data or active agent sessions.

## Prerequisites

- **Isolated instance support**: Horsie accepts `--data-dir <path>` (`HORSIE_DATA_DIR`) and `--window-title <title>` (`HORSIE_WINDOW_TITLE`) so a test instance can run side-by-side with your live instance without sharing SQLite state, settings, or logs.
- **Computer Control (optional, for UI verification)**: Enable `Computer Control` in your Space Settings (and grant macOS Screen Recording + Accessibility permissions) so Horsie can inspect and interact with the isolated test window.

---

## End-to-End Workflow

### 1. Run the Workspace Test Suite

Always gate changes with the full Rust test suite first:

```bash
cargo +1.100.0 test --locked --workspace
```

When developing across multiple `git worktree` checkouts, keep a separate `CARGO_TARGET_DIR` per worktree instead of sharing one directory across concurrent builds (otherwise Cargo can overwrite and reuse stale workspace-crate rlibs from another checkout). You can use `scripts/cargo-wt.sh +1.100.0 test --locked --workspace`, which defaults to `<worktree>/target` and guards against pointing `CARGO_TARGET_DIR` into another worktree's `target/`.

### 2. Build & Launch an Isolated Test Instance

Use `scripts/test-instance.sh` to compile and launch a clean test instance with its own data directory (`/tmp/horsie-test`) and distinct window title (`"Horsie [TEST]"`):

```bash
scripts/test-instance.sh start --build
```

Useful options:
- `--profile release|debug` (default: `debug` for faster iteration)
- `--data-dir /tmp/horsie-test-myfeature` (isolated directory; refuses `~/.horsie`, `$HOME`, or `/`)
- `--title "Horsie [TEST]"` (distinct title so `computer_control` can target it unambiguously)
- `--dry-run` (preview the exact planned steps without executing)

Check status at any time:

```bash
scripts/test-instance.sh status
```

### 3. Visual & Interactive Verification via `computer_control`

With the test instance running, verify UI and interactive flows using the `computer_control` tool:

1. **Discover the test window**: Call `computer_control(action: "list_windows")` and locate the window titled `"Horsie [TEST]"` (capture its `window_id` and `pid`).
2. **Focus the test window**: Call `computer_control(action: "focus_window", window_id: <id>)` (or `window_title: "Horsie [TEST]"`).
3. **Inspect & verify**:
   - Capture Retina 1× screenshots with `screenshot(window_id: <id>, grid: true)` to inspect layout and coordinates.
   - Inspect accessibility elements with `inspect_ui(window_id: <id>)`.
   - Drive interactive flows with `click`, `type_text`, `paste_text`, `key_press`, `scroll`, and `screenshot_after: true`.

Because the test instance uses `--data-dir /tmp/horsie-test`, all test sessions, settings, and SQLite state remain completely isolated from `~/.horsie`.

### 4. Tear Down the Test Instance

Stop the test instance cleanly and remove its temporary data directory:

```bash
scripts/test-instance.sh stop --clean
```

(Or use `scripts/test-instance.sh clean` directly.)

### 5. Review & Commit Explicit Files

Never use `git add -A` or `git add .` — always inspect the working tree and stage only the intended files:

```bash
git status
git diff
git add <file1> <file2> ...
git commit -m "Descriptive summary of changes"
```

> **Note for coding sessions**: Always ask for user confirmation before running `git commit` or `git push`.

### 6. Optional Graceful Self-Restart

When you are ready to roll the newly verified code into your live Horsie instance (`~/.horsie`), run:

```bash
# Preview the restart plan first (safe, no side effects):
scripts/restart-ti.sh --dry-run

# Run pre-flight tests, build release binary, and gracefully hand off:
scripts/restart-ti.sh
```

How graceful handoff works:
1. **Pre-flight gates**: Runs `cargo test --workspace` (unless `--skip-tests`) and `cargo build --release -p horsie-app` (unless `--skip-build` or `--profile debug`), verifying the resulting binary exists and is executable.
2. **Safe PID detection**: Reads `<data-dir>/horsie.pid` (falling back to a `--data-dir`-aware `ps` scan) so isolated test instances are never touched.
3. **Idle-aware detached shutdown**: Spawns a detached helper process (`nohup ... &`) that writes `<data-dir>/horsie.shutdown`. Horsie checks this marker every second and waits until all active agent turns finish (`running_count == 0`), then calls `cx.quit()` cleanly so SQLite WAL/state flushes without corruption.
4. **No abrupt `SIGKILL`**: If the old instance does not exit within `--timeout` seconds (default `60`), the helper aborts cleanly without launching a duplicate unless `--force` is explicitly passed.
5. **Clean relaunch**: Launches the new binary against `<data-dir>` with logs redirected to `<data-dir>/logs/horsie-<timestamp>.log`.
