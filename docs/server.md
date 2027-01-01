# Running `horsie-server` (Headless Server)

`horsie-server` is the standalone HTTP/SSE daemon for Horsie. Use it to run Horsie on a headless Linux or macOS machine, drive sessions programmatically over HTTP/SSE, or connect a remote client (such as the iOS companion).

For checksum verification, Gatekeeper notes, and desktop installation, see [Installing Horsie](install.md).

---

## 1. Download & Extract

Prebuilt `horsie-server` archives are published on [GitHub Releases](https://github.com/blossomstack/horsie/releases) for:

- `horsie-server-v0.1.3-darwin-arm64.tar.gz` (macOS Apple Silicon)
- `horsie-server-v0.1.3-linux-x86_64.tar.gz` (Linux x86_64)

Download the archive for your platform along with `SHA256SUMS.txt`:

```bash
# Set TARGET to darwin-arm64 (macOS Apple Silicon) or linux-x86_64 (Linux x86_64)
TARGET=linux-x86_64
TAG=v0.1.3

curl -LO "https://github.com/blossomstack/horsie/releases/download/${TAG}/horsie-server-${TAG}-${TARGET}.tar.gz"
curl -LO "https://github.com/blossomstack/horsie/releases/download/${TAG}/SHA256SUMS.txt"
```

Verify the SHA-256 checksum before extracting:

```bash
# macOS
shasum -a 256 -c SHA256SUMS.txt --ignore-missing

# Linux
sha256sum --check --ignore-missing SHA256SUMS.txt
```

Extract the archive. It unpacks to `horsie-server-v0.1.3-<target>/horsie-server`:

```bash
tar -xzf "horsie-server-${TAG}-${TARGET}.tar.gz"
"./horsie-server-${TAG}-${TARGET}/horsie-server" --version
```

Optionally install the binary onto your `PATH`:

```bash
sudo install -m 0755 "horsie-server-${TAG}-${TARGET}/horsie-server" /usr/local/bin/horsie-server
```

---

## 2. CLI Flags & Environment Variables

All options below match `horsie-server` directly:

| Flag | Environment variable | Default | Description |
| --- | --- | --- | --- |
| `--bind <ADDR>` | `HORSIE_SERVER_BIND` (legacy fallback: `TI_SERVER_BIND`) | `127.0.0.1:7420` | Socket address to bind (e.g. `127.0.0.1:7420` or `0.0.0.0:7420`). |
| `--data-dir <PATH>` | `HORSIE_DATA_DIR` (legacy fallback: `TI_DATA_DIR`) | `~/.horsie` | Data directory for SQLite state, transcripts, workspaces, and `server.token`. |
| `--token <TOKEN>` | `HORSIE_SERVER_TOKEN` (legacy fallback: `TI_SERVER_TOKEN`) | Auto-generated on loopback | Bearer authentication token. Required when binding a non-loopback address. |
| `--no-auth` | — | `false` | Disable bearer-token authentication. Only permitted on loopback bind addresses. |
| `--version`, `-V` | — | — | Print `horsie-server <version>` and exit. |
| `--help`, `-h` | — | — | Print CLI help and exit. |

Logging is controlled by `RUST_LOG` (defaults to `info`).

### Subcommands

`horsie-server migrate-from-ti` performs a non-destructive copy from a legacy `~/.ti` directory into a Horsie data directory:

```bash
./horsie-server-v0.1.3-<target>/horsie-server migrate-from-ti --from ~/.ti --to ~/.horsie
```

Both `--from` (defaults to `~/.ti`) and `--to` (defaults to `~/.horsie`) are optional.

---

## 3. Authentication Model

Authentication rules are enforced on every `/api/v1/*` route (including `/api/v1/health`):

- **Explicit token (`--token` / `HORSIE_SERVER_TOKEN`):** When a non-empty token is provided, it is always enforced on both loopback and non-loopback bind addresses.
- **Non-loopback bind (e.g. `0.0.0.0:7420`):** A bearer token is **required**. Starting without `--token` (or `HORSIE_SERVER_TOKEN` / legacy `TI_SERVER_TOKEN`) exits with an error.
- **Loopback bind (default `127.0.0.1:7420`):**
  - If `--no-auth` is passed, requests are allowed without a token (intended for local-only development).
  - Otherwise, `horsie-server` loads an existing non-empty token from `<data_dir>/server.token`, or generates a new token (`ti_<64 hex chars>`), writes it to `<data_dir>/server.token` (`0600` permissions on Unix), and enforces it.

### Passing the Token

Send the token in the `Authorization` header:

```bash
Authorization: Bearer <token>
```

For clients that cannot set custom request headers (such as browser `EventSource` SSE connections), the token is also accepted as a `?token=<token>` query parameter.

Missing or invalid tokens receive HTTP `401 Unauthorized`.

---

## 4. API Base Path & Health Check

All HTTP and SSE routes are mounted under **`/api/v1`**.

| Endpoint | Description |
| --- | --- |
| `GET /api/v1/health` | Returns server status (`"ok"`), version, uptime, data directory, and capabilities. |

> **Note:** There is no bare `/health` route — requests to `/health` return `404 Not Found`. Always check `/api/v1/health`. Because bearer auth wraps the entire `/api/v1` router, include your token unless `--no-auth` is enabled on loopback.

Verify a running server:

```bash
# With the auto-generated loopback token
TOKEN=$(cat ~/.horsie/server.token)
curl -fsS -H "Authorization: Bearer ${TOKEN}" http://127.0.0.1:7420/api/v1/health

# When started with --no-auth on loopback
curl -fsS http://127.0.0.1:7420/api/v1/health
```

---

## 5. Running Headless on Linux or macOS

### Local loopback (default)

```bash
./horsie-server-v0.1.3-<target>/horsie-server
```

On first launch, `horsie-server` listens on `127.0.0.1:7420`, initializes `~/.horsie`, and writes a bearer token to `~/.horsie/server.token`.

### Remote / LAN bind

Generate a strong token and pass it via `--token` or `HORSIE_SERVER_TOKEN`:

```bash
export HORSIE_SERVER_TOKEN="$(openssl rand -hex 32)"
./horsie-server-v0.1.3-<target>/horsie-server \
  --bind 0.0.0.0:7420 \
  --data-dir ~/.horsie \
  --token "$HORSIE_SERVER_TOKEN"
```

When exposing `horsie-server` beyond a trusted local network, place it behind a TLS-terminating reverse proxy (or a private mesh/VPN such as Tailscale or WireGuard).

### Local-only development (no auth)

```bash
./horsie-server-v0.1.3-<target>/horsie-server --no-auth
```

### Graceful shutdown

`horsie-server` handles `SIGINT` (Ctrl+C) and, on Unix, `SIGTERM` for clean shutdown.

---

## 6. Providers & Data Directory

No API key is required to verify the server: the built-in offline `demo` provider (`ti-demo-v1`) is registered automatically on startup. To configure Anthropic, OpenAI/Ollama/oMLX/llama.cpp, Vertex AI, or external agent CLIs (`claude_code`, `agy`, `pi`), see [Providers & Runtimes](providers.md).

All state is stored under `--data-dir` (default `~/.horsie`):

- `horsie.db` — SQLite index, spaces, issues, settings, and provider configuration
- `sessions/<id>.jsonl` — Append-only session transcripts
- `workspaces/<space_id>/` — Per-space working directories
- `server.token` — Auto-generated loopback bearer token (when neither `--token` nor `--no-auth` is used)

For common errors (such as missing token on non-loopback bind or port conflicts), see [Troubleshooting](troubleshooting.md).

---

## 7. Web UI

`horsie-server` serves a browser UI on the same address as the API: open `http://127.0.0.1:7420/` (or your `--bind` address). It covers the root Horsie chat, spaces, Space Maintainers and coding sessions, the Kanban board, Comms, the For Me inbox, Interactive Pages and Settings, in light and dark mode. The Horsie desktop app serves the same UI from its embedded server when remote access is enabled in its settings.

### Signing in

- Enter the server token (`<data_dir>/server.token`, or the value of `--token` / `HORSIE_SERVER_TOKEN`) on the sign-in screen. The browser exchanges it once at `POST /api/v1/auth/session` for an `HttpOnly`, `SameSite=Strict` session cookie (`horsie_session`, with `Secure` on HTTPS), so the token never appears in URLs. **Sign Out** (sidebar or Settings → General) clears the cookie.
- With `--no-auth` on loopback there is no sign-in screen.
- The static UI files (`/`, `/assets/*`) are public; every `/api/v1` call still requires the cookie or a bearer token. Unknown `/api/*` routes return JSON `404`s, never the UI.

### Keyboard shortcuts

| Shortcut | Action |
| --- | --- |
| `⌘K` / `Ctrl+K` | Quick Switcher (spaces, sessions, issues, pages; `+` creates an issue) |
| `⌘B` / `Ctrl+B` | Collapse or expand the sidebar |
| `⌘,` / `Ctrl+,` | Settings (`Esc` goes back) |
| `⌘⇧B` / `Ctrl+Shift+B` | Subagent Inspector (in a chat) |
| `/` | Search issues (on the Kanban board) |

On macOS, `Ctrl+B` and `Ctrl+K` inside a text field keep their usual text-editing meaning (cursor back / delete to end of line), so use `⌘K` / `⌘B` there. On Windows and Linux, `Ctrl` shortcuts work everywhere.

### How the UI is bundled

The UI is a Vite + React app in `web/`. `npm run build` writes `web/dist/`, which `horsie-server` embeds with `rust-embed`:

- **Release builds** (`cargo build --release`) bake `web/dist` into the binary at compile time. Build the UI **before** `cargo build`. The GitHub release workflow does this for every `horsie-server` binary and `Horsie.app`, and so do `scripts/restart-ti.sh` and `scripts/test-instance.sh --build` (via `scripts/build-web.sh`).
- `crates/server/build.rs` tells Cargo to rebuild `horsie-server` whenever `web/dist` changes, so a new UI build is picked up by the next `cargo build --release` (no `cargo clean` needed).
- **Debug builds** read `web/dist` from disk at runtime, so a rebuilt UI shows up without recompiling Rust.
- If `web/dist` is empty or missing, `/` returns `503` with a "Web UI assets are not built" page and the API keeps working.
- `scripts/build-web.sh` finds Node on `PATH`, then in `~/.nvm/versions/node/v<web/.nvmrc>`, then via `nvm.sh`. If none is found but `web/dist` is already built, it reuses that bundle with a warning.
- After a redeploy, an open tab whose old route chunks are gone reloads itself once; if a view still can't load, it shows a **Reload** button.

```bash
scripts/build-web.sh                      # npm ci && npm run build in web/
cargo build --release -p horsie-server
```

### Developing the Web UI

Requires Node.js (version in `web/.nvmrc`).

```bash
# 1. Run a server (a debug build is fine) with a scratch data dir
cargo build -p horsie-server
target/debug/horsie-server --data-dir /tmp/horsie-dev --no-auth

# 2. Start the Vite dev server with hot reload: http://localhost:5173
cd web
npm ci
npm run dev        # proxies /api to http://127.0.0.1:7420; override with HORSIE_SERVER_URL
```

| Command (in `web/`) | What it does |
| --- | --- |
| `npm run dev` | Dev server with hot reload, API proxied to `HORSIE_SERVER_URL` (default `http://127.0.0.1:7420`) |
| `npm run typecheck` | TypeScript checks for the app and the E2E suite |
| `npm test` | Unit and component tests (Vitest + Testing Library, jsdom) |
| `npm run build` | Type-check and build `web/dist` |
| `npm run e2e` | Headless browser smoke test (Playwright), see below |

CI runs the typecheck, unit tests and build before `cargo test`, then the E2E smoke test.

### Headless E2E smoke test

`npm run e2e` walks through the UI in headless Chromium, in light and dark mode: sign-in, the 3-column shell, creating a space and a session, a chat turn on the offline `demo` provider, creating and moving a Kanban issue, a Comms message, resolving an inbox item, a Page, Settings, the Quick Switcher and a phone-sized viewport. It fails on any browser console error.

It starts its own `horsie-server` on a free loopback port with a random token, a fresh `/tmp/horsie-e2e-*` data dir seeded by `scripts/seed-demo-space.py` (synthetic data, demo provider only) and a throwaway `HOME`. It never talks to a running Horsie app or `~/.horsie`, and it needs no API keys.

```bash
scripts/build-web.sh                       # or: cd web && npm run build
cargo build -p horsie-server
cd web
npx playwright install chromium            # once
npm run e2e                                # HORSIE_SERVER_BIN=<path> to use another binary
```

Screenshots land in `web/e2e-results/screenshots/` and the HTML report in `web/e2e-results/report/` (CI uploads both as the `web-e2e` artifact). Set `HORSIE_E2E_KEEP=1` to keep the temp data dir and `server.log` for debugging.
