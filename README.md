# Horsie

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![CI](https://github.com/blossomstack/horsie/actions/workflows/ci.yml/badge.svg)](https://github.com/blossomstack/horsie/actions/workflows/ci.yml)

**Your Personal Software Factory — agents do the work, you make the calls.**

Horsie is a free, open-source ([MIT](LICENSE)), local-first platform for running human-in-the-loop AI agents across your repositories. Organize your projects into isolated **Spaces** — each with its own Space Maintainer bot, coding sessions, Kanban board, memory, and scheduled wake-ups — and stay in control from the native **Desktop** app (Rust/[GPUI](https://gpui.rs)), **Web UI**, or **iOS** companion.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/hero.png">
  <img alt="Horsie desktop app: spaces rail, space sidebar, and a coding session" src="docs/images/hero-light.png">
</picture>

Everything stays local on your machine under `~/.horsie`. Bring your own keys and agent runtimes (BYOK) — no cloud lock-in, no proxy, and no pricing tiers. Built by [BlossomStack](https://horsie.dev).

> **iOS Companion:** Free native iOS companion app for reviewing Inbox decisions, Comms, and live sessions on the go (submitted to App Store Review).

## Try in 30 seconds

No API key required — `DemoProvider` (`demo` / `ti-demo-v1`, **"Demo (Local Offline)"**) is registered automatically on startup.

**Option A — Download the macOS app (Apple Silicon):**

Official macOS releases are **Developer ID signed and Apple notarized**. Download `Horsie-v0.2.0-darwin-arm64.tar.gz` and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/blossomstack/horsie/releases), verify the checksum, and open `Horsie.app`:

```bash
shasum -a 256 -c SHA256SUMS.txt --ignore-missing
tar -xzf Horsie-v0.2.0-darwin-arm64.tar.gz
open Horsie.app
```

**Option B — Run from source:**

```bash
git clone https://github.com/blossomstack/horsie.git && cd horsie
cargo +1.100.0 run --release -p horsie-app --bin horsie
```

Prefer headless? Run `cargo +1.100.0 run --release -p horsie-server --bin horsie-server -- --no-auth` (listens on `127.0.0.1:7420`). See [docs/install.md](docs/install.md) for checksum verification, updating, and uninstall instructions, [docs/getting-started.md](docs/getting-started.md) for the Setup Wizard and 3-column desktop tour, and [docs/troubleshooting.md](docs/troubleshooting.md) for common fixes.

## Inside the Personal Software Factory

### Human-in-the-Loop Inbox ("For Me")

When an agent needs a decision, approval, or review, it posts a structured question to your cross-space **Inbox** — tap an option or add a note, and the agent resumes with your call.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/inbox.png">
  <img alt="Horsie User Inbox showing cross-space decisions and structured questions" src="docs/images/inbox-light.png">
</picture>

### Per-Space Kanban Boards

Track work across `Todo`, `In Progress`, `Review`, and `Done` inside every Space. Maintainer bots and coding sessions read, update, and comment on issues alongside you.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/kanban.png">
  <img alt="Horsie per-space Kanban board with labeled issues across columns" src="docs/images/kanban-light.png">
</picture>

### Cross-Space Comms

Coordinate across repos in a shared **Comms** feed where Space Maintainers hand off API changes, docs updates, and release readiness — and you can jump in anytime with `@space` or natural routing.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/comms.png">
  <img alt="Horsie Comms feed showing inter-space coordination between maintainer bots and the user" src="docs/images/comms-light.png">
</picture>

### Interactive Pages

Instead of walls of chat markdown, agents publish structured **Pages** with metrics, callouts, decision forms, and contextual Q&A sidebars for release readiness, design reviews, and architecture proposals.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/pages.png">
  <img alt="Horsie Interactive Page with metrics, callout, ship decision form, and contextual Q&A" src="docs/images/pages-light.png">
</picture>

## Highlights

- **Isolated Spaces & Maintainer Bots**: Organize coding sessions, Space Maintainer bots, Kanban issues, memory, schedules, and plugins into isolated spaces (`~/.horsie/workspaces/<space_id>`).
- **Human-in-the-loop by design**: Agents work autonomously on coding sessions and scheduled checks, then surface decisions, approvals, and interactive Pages in your Inbox so you make the calls.
- **Local-first persistence**: SQLite session index and metadata (`~/.horsie/horsie.db`) paired with append-only JSONL transcripts (`~/.horsie/sessions/<id>.jsonl`).
- **Bring your own keys & runtimes (BYOK)**: Use direct API providers or local agent CLIs you already run (`claude_code`, `agy`, `pi`) — no proxy or vendor lock-in.
- **Extensible**: Built-in MCP client/bridge, custom skills, subagents, lifecycle hooks, secret handle policies, and cron/interval wake-ups.
- **Desktop, Web UI, and iOS**: Fast native desktop app built with GPUI, embedded browser Web UI served by `horsie-server`, and a native iOS companion for checking in remotely.

## Installation

### macOS Desktop App

Download the latest release archive (`Horsie-<tag>-darwin-arm64.tar.gz`) from [GitHub Releases](https://github.com/blossomstack/horsie/releases), extract `Horsie.app`, and move it to `/Applications`.

Official macOS release builds are **Developer ID signed and Apple notarized**, so `Horsie.app` opens directly without bypassing Gatekeeper. Verify downloads against `SHA256SUMS.txt` attached to each release. See [docs/install.md](docs/install.md) for step-by-step instructions.

### Headless Server (`horsie-server`)

Prebuilt server archives are published on [GitHub Releases](https://github.com/blossomstack/horsie/releases) for:

- `horsie-server-<tag>-darwin-arm64.tar.gz` (macOS Apple Silicon)
- `horsie-server-<tag>-linux-x86_64.tar.gz` (Linux x86_64)

Each archive extracts to `horsie-server-<tag>-<target>/horsie-server`:

```bash
tar -xzf horsie-server-<tag>-<target>.tar.gz
./horsie-server-<tag>-<target>/horsie-server --version
```

## Build from Source

Requires **Rust 1.100.0** (`rustup toolchain install 1.100.0`). The GPUI desktop app (`horsie-app`) targets macOS; the server and core crates are standard Rust.

```bash
git clone https://github.com/blossomstack/horsie.git
cd horsie

# Run the desktop app (binary: horsie)
cargo +1.100.0 run --release -p horsie-app --bin horsie

# Build the Web UI (Node.js, see web/.nvmrc); release binaries embed web/dist
./scripts/build-web.sh

# Build the headless server (binary: horsie-server)
cargo +1.100.0 build --locked --release -p horsie-server --bin horsie-server
```

Without the Web UI build, the server still works but `/` shows a "Web UI assets are not built" page.

To package a macOS `.app` bundle locally:

```bash
./scripts/package-macos-app.sh \
  --binary target/release/horsie \
  --icon crates/app/assets/AppIcon.icns \
  --out-dir dist/bundle
```

## Quick Start

### Desktop App

Launch `horsie` directly. On a fresh install, the guided **Setup Wizard** helps you connect Claude Code, Antigravity (`agy`), a BYOK/local provider, or the offline `demo` provider (`demo` / `ti-demo-v1`). See [docs/getting-started.md](docs/getting-started.md) for the full first-run walkthrough (3-column UI, Spaces, Kanban issues, Memory, Schedules, and opt-in Phone / Remote Access).

To connect or switch providers anytime, see [Supported Providers & Runtimes](#supported-providers--runtimes) and [docs/providers.md](docs/providers.md), or re-run the wizard from **Settings → General → Run Setup Wizard**.

### Headless Server

```bash
# Start on loopback (default: 127.0.0.1:7420)
./horsie-server-v0.2.0-<target>/horsie-server

# Custom bind address, data directory, and bearer token
./horsie-server-v0.2.0-<target>/horsie-server \
  --bind 0.0.0.0:7420 \
  --data-dir ~/.horsie \
  --token "$HORSIE_SERVER_TOKEN"

# Health check (note: there is no bare /health route)
curl -fsS -H "Authorization: Bearer $(cat ~/.horsie/server.token)" \
  http://127.0.0.1:7420/api/v1/health
```

**Web UI:** open `http://127.0.0.1:7420/` in a browser and sign in with the server token (`cat ~/.horsie/server.token`). The browser keeps an `HttpOnly` session cookie instead of the token. See [docs/server.md § Web UI](docs/server.md#7-web-ui) for shortcuts, bundling and the dev workflow.

Bearer authentication is required when binding non-loopback; on loopback, a token is auto-generated and persisted to `<data_dir>/server.token` if omitted (or pass `--no-auth` for local-only development). See [docs/server.md](docs/server.md) for all CLI flags, environment variables, auth details, and headless Linux/macOS setup.

If migrating from a legacy `~/.ti` directory, a non-destructive copy command is built in:

```bash
./horsie-server-v0.2.0-<target>/horsie-server migrate-from-ti --from ~/.ti --to ~/.horsie
```

## Supported Providers & Runtimes

See [docs/providers.md](docs/providers.md) for setup details, local servers (Ollama, oMLX, llama.cpp), API key storage, and troubleshooting.

### Built-in Model Providers (`horsie-providers`)

- **OpenAI & OpenAI-compatible** (`OpenAiCompatibleProvider`): OpenAI, Ollama, oMLX, llama.cpp, OpenRouter, and other compatible endpoints via `OPENAI_API_KEY` and `OPENAI_BASE_URL`.
- **Anthropic** (`AnthropicProvider`): Claude Messages API (with extended thinking) via `ANTHROPIC_API_KEY` and optional `ANTHROPIC_BASE_URL`.
- **Google Vertex AI** (`VertexProvider`): Authenticated via Application Default Credentials (`GOOGLE_APPLICATION_CREDENTIALS` or `GOOGLE_OAUTH_ACCESS_TOKEN`), with project/location from `GOOGLE_CLOUD_PROJECT` / `VERTEX_PROJECT_ID` / `GCLOUD_PROJECT` and `GOOGLE_CLOUD_LOCATION` / `VERTEX_LOCATION`.
- **Demo** (`DemoProvider`): Built-in offline local provider for testing without credentials.

### External Agent Runtimes (`horsie-extensions`)

- **Claude Code CLI** (`claude_code`): Runs the local Claude Code CLI with MCP bridge tools and `PreToolUse` permission gating.
- **Antigravity / ACP** (`agy`): Integrates with ACP-compatible agent runtimes and MCP tool bridging.
- **Pi Agent CLI** (`pi`): Runs the local Pi agent CLI runtime.

## Documentation

- [Getting Started](docs/getting-started.md) — Setup Wizard, 3-column Desktop UI, first Space workflow, and opt-in Phone / Remote Access.
- [Installing Horsie](docs/install.md) — Downloads, SHA-256 verification, updating, and uninstalling.
- [Headless Server](docs/server.md) — Running `horsie-server` on Linux/macOS, CLI flags, bearer auth, `GET /api/v1/health`, and the browser Web UI (sign-in, shortcuts, bundling, dev workflow, E2E).
- [Windows Security](docs/windows-security.md) — Which Git Bash Horsie trusts (Program Files or `git-bash-path`), what the Windows gate blocks, and the remaining risk.
- [Providers & Runtimes](docs/providers.md) — Anthropic, OpenAI/Ollama/oMLX/llama.cpp, Vertex, Demo, and external CLIs (`claude_code`, `agy`, `pi`).
- [Troubleshooting](docs/troubleshooting.md) — Gatekeeper, CLI/provider auth, remote listener errors, and `~/.horsie/` data & logs.
- [Self-Development](docs/self-development.md) — Isolated test instances and safe local restart workflows.

## Architecture

The Cargo workspace contains seven crates:

- `horsie-core` (`crates/core`) — Provider-agnostic data model, agent loop, extension/hook host, `ToolRegistry`, `ProviderRegistry`, and `QuestionBroker`.
- `horsie-providers` (`crates/providers`) — Built-in `ModelProvider` implementations (`OpenAiCompatibleProvider`, `AnthropicProvider`, `VertexProvider`, `DemoProvider`) and SSE streaming parser.
- `horsie-extensions` (`crates/extensions`) — SQLite + JSONL session store, core tools, MCP client/bridge, skills/plugins/hooks, scheduler, secret handles, pages, user inbox, metrics, inter-space comms, and external agent runtimes.
- `horsie-api` (`crates/api`) — Canonical Fluorite-generated HTTP/SSE API contract types from `api/*.fl`.
- `horsie-client` (`crates/client`) — Typed HTTP/SSE client for `horsie-server`.
- `horsie-server` (`crates/server`) — Headless Axum HTTP/SSE daemon (`horsie-server` binary) with bearer auth and `migrate-from-ti`.
- `horsie-app` (`crates/app`) — Native macOS desktop UI built with GPUI (`horsie` binary).

## Development & Testing

```bash
cargo +1.100.0 check --locked --workspace --all-targets
cargo +1.100.0 test --locked --workspace

# Web UI (in web/): dev server with hot reload, checks and headless E2E
npm ci
npm run dev                       # http://localhost:5173, proxies /api to 127.0.0.1:7420
npm run typecheck && npm test && npm run build
npm run e2e                       # Playwright smoke test on an isolated demo server
```

CI runs the web typecheck, unit tests and build, then both cargo commands and the E2E smoke test, on `macos-latest` for every pull request and push to `main`. See [docs/server.md § Developing the Web UI](docs/server.md#developing-the-web-ui) for details. See [CONTRIBUTING.md](CONTRIBUTING.md) for project conventions (including `no_deferred_tx` and Fluorite schema rules) and [docs/self-development.md](docs/self-development.md) for isolated test instance workflows.

## Contributing

Horsie is open source under the [MIT License](LICENSE), and **we do not accept external pull requests** (similar to SQLite and Litestream). Bug reports, feature requests, and design discussions via [GitHub Issues](https://github.com/blossomstack/horsie/issues) are very welcome, and forks under the MIT License are of course welcome.

See [CONTRIBUTING.md](CONTRIBUTING.md) for the full policy and local build notes, [SUPPORT.md](SUPPORT.md) for help channels, and [SECURITY.md](SECURITY.md) for private security vulnerability reporting.

## Security

Please report security vulnerabilities privately — do **not** open a public issue. See [SECURITY.md](SECURITY.md) for reporting instructions and scope.

## License

[MIT License](LICENSE) — Copyright (c) 2026 BlossomStack Technologies Inc.
