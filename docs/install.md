# Installing Horsie

This guide covers installing, verifying, updating, and uninstalling Horsie from [GitHub Releases](https://github.com/blossomstack/horsie/releases).

Currently supported release targets:

- **macOS Desktop App (`Horsie.app`)**: Apple Silicon (`darwin-arm64`)
- **Headless Server (`horsie-server`)**: macOS Apple Silicon (`darwin-arm64`) and Linux x86_64 (`linux-x86_64`)

---

## 1. Download from GitHub Releases

Visit [github.com/blossomstack/horsie/releases](https://github.com/blossomstack/horsie/releases) and download the archive for your platform along with `SHA256SUMS.txt`:

| Artifact | Platform |
| --- | --- |
| `Horsie-<tag>-darwin-arm64.tar.gz` | macOS desktop app (Apple Silicon) |
| `horsie-server-<tag>-darwin-arm64.tar.gz` | Headless server (macOS Apple Silicon) |
| `horsie-server-<tag>-linux-x86_64.tar.gz` | Headless server (Linux x86_64) |
| `SHA256SUMS.txt` | SHA-256 checksums for all release archives |

For example, with `TAG=v0.1.3` in the directory containing your downloads:

```bash
TAG=v0.1.3
curl -LO "https://github.com/blossomstack/horsie/releases/download/${TAG}/Horsie-${TAG}-darwin-arm64.tar.gz"
curl -LO "https://github.com/blossomstack/horsie/releases/download/${TAG}/SHA256SUMS.txt"
```

---

## 2. Verify Checksums

Verify the downloaded archive against `SHA256SUMS.txt` before extracting:

**macOS:**

```bash
shasum -a 256 --check --ignore-missing SHA256SUMS.txt
```

**Linux:**

```bash
sha256sum --check --ignore-missing SHA256SUMS.txt
```

You should see `OK` next to each downloaded archive. Do not extract or run an archive if verification fails.

---

## 3. Install

### macOS Desktop App (`Horsie.app`)

1. Extract the archive and move `Horsie.app` into `/Applications`:

   ```bash
   tar -xzf "Horsie-${TAG}-darwin-arm64.tar.gz"
   mv Horsie.app /Applications/
   ```

2. **Remove Gatekeeper quarantine (required for ad-hoc signed builds):**

   Release builds are currently ad-hoc signed (not yet Apple-notarized). Before launching `Horsie.app` for the first time, remove the quarantine extended attribute:

   ```bash
   xattr -dr com.apple.quarantine /Applications/Horsie.app
   ```

   **GUI alternative ("Open Anyway"):** If you prefer not to use Terminal, attempt to open `Horsie.app` once from Finder, then open **System Settings → Privacy & Security**, scroll down to the **Security** section, and click **Open Anyway** next to the Horsie notice.

### Headless Server (`horsie-server`)

Each server archive extracts to a folder containing the single `horsie-server` binary:

```bash
# macOS Apple Silicon (replace darwin-arm64 with linux-x86_64 on Linux)
TARGET=darwin-arm64
tar -xzf "horsie-server-${TAG}-${TARGET}.tar.gz"
sudo install -m 0755 "horsie-server-${TAG}-${TARGET}/horsie-server" /usr/local/bin/horsie-server
```

Verify the installed version:

```bash
horsie-server --version
```

---

## 4. First Launch (Offline `demo` Provider)

No API key is required to try Horsie. On first launch, Horsie registers the built-in offline provider:

- Provider ID: `demo` (`Demo (Local Offline)`)
- Model: `ti-demo-v1`

Open **Horsie.app** from `/Applications` (or run `horsie-server --no-auth` for local-only headless testing on `127.0.0.1:7420`). You can explore streaming output, collapsible thought/tool groups, interactive question cards, file/image attachments, and interruption without configuring any credentials.

When you are ready to connect a real model or local runtime, see [Providers & Runtimes](providers.md).

### Data Directory

All Horsie state stays local under `~/.horsie` by default (override with `--data-dir <path>` or `HORSIE_DATA_DIR`):

- `~/.horsie/horsie.db` — SQLite index, spaces, issues, settings, and provider configuration
- `~/.horsie/sessions/<id>.jsonl` — Append-only session transcripts
- `~/.horsie/workspaces/<space_id>/` — Per-space working directories
- `~/.horsie/server.token` — Auto-generated bearer token when running `horsie-server` on loopback without `--token` or `--no-auth`

---

## 5. Updating

Updating preserves your spaces, sessions, memory, and settings under `~/.horsie`:

1. Quit `Horsie.app` (or stop `horsie-server`).
2. Download and verify the new release archive and `SHA256SUMS.txt`.
3. Replace `/Applications/Horsie.app` (or `/usr/local/bin/horsie-server`), re-running `xattr -dr com.apple.quarantine /Applications/Horsie.app` on macOS if the build is ad-hoc signed.
4. Relaunch Horsie.

---

## 6. Uninstalling

To remove the application while keeping your local data:

```bash
# Desktop app
rm -rf /Applications/Horsie.app

# Headless server (if installed)
sudo rm -f /usr/local/bin/horsie-server
```

To also delete all local spaces, sessions, transcripts, workspaces, and stored API keys:

```bash
rm -rf ~/.horsie
```

> **Tip:** Back up `~/.horsie/horsie.db` and `~/.horsie/sessions/` before deleting `~/.horsie` if you want to keep your conversation history.
