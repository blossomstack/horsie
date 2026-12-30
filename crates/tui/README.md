# horsie-tui

Lightweight terminal UI (`horsie-tui`) and IPC launcher bridge (`horsie-ctl`) for Horsie.

## Install

Install the latest rolling pre-release on Linux or macOS (`arm64` / `x86_64`):

```sh
curl -fsSL https://raw.githubusercontent.com/blossomstack/horsie/feat/tui-mvp/scripts/install-tui.sh | sh
```

Pin a specific release tag or choose a custom install directory:

```sh
curl -fsSL https://raw.githubusercontent.com/blossomstack/horsie/feat/tui-mvp/scripts/install-tui.sh | HORSIE_TUI_VERSION=tui-v0.1.0 sh
curl -fsSL https://raw.githubusercontent.com/blossomstack/horsie/feat/tui-mvp/scripts/install-tui.sh | sh -s -- --version tui-v0.1.0 --dir /usr/local/bin
```

The installer verifies `SHA256SUMS` before extracting and atomically replaces existing binaries (including symlinks) in `$HORSIE_TUI_INSTALL_DIR` (default: `~/.local/bin`).

## Build from source

```sh
cargo +1.100.0 build --release -p horsie-tui
```

Binaries are written to `target/release/horsie-tui` and `target/release/horsie-ctl`.

## Releases

The `.github/workflows/tui-release.yml` workflow builds `darwin-arm64`, `linux-x86_64`, and `linux-arm64` archives plus `SHA256SUMS`:

- Pushes to `feat/tui-mvp` or `main` affecting the TUI or shared crates update the rolling `tui-latest` pre-release.
- Pushing a version tag creates a standard GitHub Release with generated notes:

  ```sh
  git tag tui-v0.1.0
  git push origin tui-v0.1.0
  ```

- You can also trigger a manual build with **Actions -> TUI Release -> Run workflow** and optionally specify a target tag (defaults to `tui-latest`).
