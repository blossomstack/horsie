# Horsie

A minimal, extensible desktop coding agent built from scratch in Rust with [GPUI](https://gpui.rs).

## Workspace Structure

```text
horsie/
├── Cargo.toml
└── crates/
    ├── core/        # Generic provider-agnostic data model, pi-style Agent loop,
    │                # Extension/Hook host, ToolRegistry, ProviderRegistry, QuestionBroker
    ├── providers/   # Built-in ModelProvider implementations:
    │                #   - OpenAiCompatibleProvider (OpenAI, Ollama, oMLX, OpenRouter, etc.)
    │                #   - AnthropicProvider (Claude Messages API + extended thinking)
    │                #   - DemoProvider (offline local test provider)
    ├── extensions/  # Built-in Extensions:
    │                #   - SessionStoreExtension (SQLite session index + local JSONL logs)
    │                #   - CoreToolsExtension (read, write, edit, bash, ask_user)
    └── app/         # GPUI desktop UI (horsie-app / horsie)
```

## Key Features

- **Core Agent Loop (`horsie-core`)**: Provider-agnostic `Message`, `ContentBlock` (`Text`, `Thinking`, `Image`, `File`, `ToolCall`, `ToolResult`, `Question`, `QuestionAnswer`), streaming events, multi-step tool loop, and cancellation (`CancellationToken`).
- **Extension & Hook System**: Implement `horsie_core::Extension` to register custom `Tool`s, `ModelProvider`s, and `Hook`s (`before_model_request`, `before_tool_call`, `after_tool_call`, `on_message_appended`, `on_interrupted`, `on_event`).
- **Hybrid Persistence (`SessionStoreExtension`)**:
  - Session list & metadata stored in SQLite (`~/.horsie/horsie.db`).
  - Session history stored as append-only local JSONL files (`~/.horsie/sessions/<id>.jsonl`).
- **Spaces & workspaces**: a space is created with just a name and gets a short id (e.g. `k7x2m9qa`). Every session and bot in it runs in the space's workspace folder, `~/.horsie/workspaces/<space_id>`; agents clone repos or create files there. Space memory and plugins stay under `~/.horsie/spaces/<space_id>/`.
- **Desktop UI (`horsie-app`)**:
  - Create, switch, and delete sessions.
  - Attach images and files (`+ Attach`) with inline image thumbnails.
  - Interrupt running turns or shell commands (`Stop` / `Esc`).
  - Interactive question cards rendered when the agent invokes `ask_user`.
  - Consecutive thoughts and tool calls grouped together and **collapsed by default** (click to expand).

## Running

```bash
cd horsie
cargo run --bin horsie
```

By default, Horsie starts on the `demo` provider so you can test streaming thoughts, grouped tool calls (`check files`), interactive questions (`ask me a question`), interrupts (`slow task`), and image/file attachments without an API key.

To use a real model, set `OPENAI_API_KEY` / `OPENAI_BASE_URL` or `ANTHROPIC_API_KEY` (or click **Configure Provider Keys / URL** in the sidebar).

## Testing

```bash
cd ti-agent
cargo test --workspace
```

## Self-Development & Verification

Horsie includes helper scripts for isolated UI testing and graceful self-restart:

```bash
# 1. Run all tests
cargo test --workspace

# 2. Build and launch an isolated test instance (leaves ~/.horsie and ~/.ti untouched)
scripts/test-instance.sh start --build

# 3. Verify visually / interactively (e.g. via computer_control), then tear down
scripts/test-instance.sh stop --clean

# 4. Preview or execute a graceful self-restart of your live Horsie instance
scripts/restart-ti.sh --dry-run
scripts/restart-ti.sh
```

See [docs/self-development.md](docs/self-development.md) for the complete workflow.
