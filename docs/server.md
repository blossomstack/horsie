# Running `horsie-server` (Headless Server)

`horsie-server` is the standalone HTTP/SSE daemon for Horsie. Use it to run Horsie on a headless Linux or macOS machine, drive sessions programmatically over HTTP/SSE, or connect a remote client (such as the iOS companion).

For checksum verification, Gatekeeper notes, and desktop installation, see [Installing Horsie](install.md).

---

## 1. Download & Extract

Prebuilt `horsie-server` archives are published on [GitHub Releases](https://github.com/blossomstack/horsie/releases) for:

- `horsie-server-v0.1.2-darwin-arm64.tar.gz` (macOS Apple Silicon)
- `horsie-server-v0.1.2-linux-x86_64.tar.gz` (Linux x86_64)

Download the archive for your platform along with `SHA256SUMS.txt`:

```bash
# Set TARGET to darwin-arm64 (macOS Apple Silicon) or linux-x86_64 (Linux x86_64)
TARGET=linux-x86_64
TAG=v0.1.2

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

Extract the archive. It unpacks to `horsie-server-v0.1.2-<target>/horsie-server`:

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
./horsie-server-v0.1.2-<target>/horsie-server migrate-from-ti --from ~/.ti --to ~/.horsie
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
./horsie-server-v0.1.2-<target>/horsie-server
```

On first launch, `horsie-server` listens on `127.0.0.1:7420`, initializes `~/.horsie`, and writes a bearer token to `~/.horsie/server.token`.

### Remote / LAN bind

Generate a strong token and pass it via `--token` or `HORSIE_SERVER_TOKEN`:

```bash
export HORSIE_SERVER_TOKEN="$(openssl rand -hex 32)"
./horsie-server-v0.1.2-<target>/horsie-server \
  --bind 0.0.0.0:7420 \
  --data-dir ~/.horsie \
  --token "$HORSIE_SERVER_TOKEN"
```

When exposing `horsie-server` beyond a trusted local network, place it behind a TLS-terminating reverse proxy (or a private mesh/VPN such as Tailscale or WireGuard).

### Local-only development (no auth)

```bash
./horsie-server-v0.1.2-<target>/horsie-server --no-auth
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
