# Troubleshooting

Quick fixes for the most common issues when installing, configuring, or running Horsie. For additional help, see [SUPPORT.md](../SUPPORT.md).

---

## macOS Gatekeeper ("cannot be opened" / "is damaged")

Release builds of `Horsie.app` are currently ad-hoc signed (not Apple-notarized). macOS may block the first launch until you clear the quarantine attribute.

**Fix (Terminal):**

```bash
xattr -dr com.apple.quarantine /Applications/Horsie.app
open /Applications/Horsie.app
```

**Alternative (System Settings GUI):**

1. Try to open `Horsie.app` once from Finder and dismiss the dialog.
2. Open **System Settings → Privacy & Security**.
3. Scroll to **Security** and click **Open Anyway** next to the Horsie notice.

If the archive still fails to open, verify its checksum against `SHA256SUMS.txt` from the release page (see [Installing Horsie](install.md#2-verify-checksums)).

---

## Provider & CLI Authentication Issues

### Claude Code (`claude_code`)

- Verify the `claude` CLI is installed, executable, and on your `PATH` (or configure its custom path in Settings).
- Run `claude` once in your terminal to make sure it is signed in and responds normally.
- If you installed `claude` after launching Horsie, re-run the check from **Settings → General → Run Setup Wizard** or refresh in Settings.

### Antigravity (`agy`)

- Verify the `agy` CLI is installed and on your `PATH` (or configure its custom path in Settings).
- Run `agy` directly in your terminal to confirm your session is signed in.
- Re-check auth status from Settings or **Run Setup Wizard**.

### OpenAI-Compatible / Local Servers (Ollama, oMLX, llama.cpp)

- **Always include `/v1` in the Base URL:**
  - Ollama: `http://localhost:11434/v1` (not `http://localhost:11434`)
  - oMLX: `http://localhost:8000/v1`
  - llama.cpp (`llama-server`): `http://localhost:8080/v1`
- Confirm the local server is running and responds to:
  ```bash
  curl http://localhost:11434/v1/models
  ```
- API keys are optional for most local servers; hosted APIs (OpenAI, OpenRouter) require a valid key.

### Anthropic / Vertex

- **Anthropic:** Confirm `ANTHROPIC_API_KEY` (or the key saved in Settings) is valid and has no leading/trailing whitespace. Default endpoint is `https://api.anthropic.com`.
- **Vertex:** Ensure Application Default Credentials exist (`gcloud auth application-default login`) or `GOOGLE_APPLICATION_CREDENTIALS` / `GOOGLE_OAUTH_ACCESS_TOKEN` is set, along with a project ID (`GOOGLE_CLOUD_PROJECT`, `VERTEX_PROJECT_ID`, or `GCLOUD_PROJECT`).

See [Providers & Runtimes](providers.md) for the full configuration reference.

---

## Phone / Remote Listener Errors

### Port already in use

If **Allow Phone / Remote Access** fails to start with an address-in-use error:

1. Check what is listening on that port (default `7421` for Desktop remote access, `7420` for standalone `horsie-server`):
   ```bash
   lsof -nP -iTCP:7421 -sTCP:LISTEN
   ```
2. Stop the conflicting process, or change **Listen Address** in **Settings → Server Connection** (for example `0.0.0.0:7422`) and click **Apply**.

### Unauthorized / bearer token mismatch (`401`)

- In **Desktop Local + Phone / Remote** mode, copy the current **Bearer Token** shown in **Settings → Server Connection**. If you regenerated the token, update your client or iOS app.
- In standalone **`horsie-server`** mode:
  - If you started on loopback without `--token` or `--no-auth`, the auto-generated token is stored in `~/.horsie/server.token` (or `<data_dir>/server.token`).
  - Non-loopback binds (like `0.0.0.0:7420`) always require a bearer token via `--token` or `HORSIE_SERVER_TOKEN`.

### Cannot connect from another device on the LAN

- Confirm **Listen Address** uses a non-loopback address (such as `0.0.0.0:7421`), not `127.0.0.1:7421`.
- Ensure macOS Firewall allows incoming connections for Horsie (or test on your LAN IP with `curl -H "Authorization: Bearer <token>" http://<mac-ip>:7421/api/v1/health`).

---

## Where Logs & Data Live

All Horsie state lives under `~/.horsie/` by default (override with `--data-dir <path>` or `HORSIE_DATA_DIR`):

| Path | Contents |
| --- | --- |
| `~/.horsie/horsie.db` | SQLite database (spaces, issues, memory, schedules, settings, provider configs) |
| `~/.horsie/sessions/<id>.jsonl` | Append-only JSONL session transcripts |
| `~/.horsie/workspaces/<space_id>/` | Per-space working directories |
| `~/.horsie/server.token` | Auto-generated bearer token for standalone `horsie-server` on loopback |
| `~/.horsie/logs/` | Log files when launched via restart scripts or with redirected output |

To see verbose logs while troubleshooting, launch from Terminal with `RUST_LOG=debug`:

```bash
RUST_LOG=debug /Applications/Horsie.app/Contents/MacOS/horsie
```

> **Privacy reminder:** `~/.horsie/horsie.db` contains your local settings and API keys. Never attach it directly to a public GitHub issue — share only redacted error messages or minimal log excerpts.
