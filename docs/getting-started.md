# Getting Started with Horsie

This guide walks you through your first launch of **Horsie** on macOS — from the guided Setup Wizard to navigating the 3-column desktop UI, running your first Space workflow, and optionally enabling Phone / Remote Access.

For download, checksum verification, Gatekeeper, and uninstall instructions, see [Installing Horsie](install.md). For detailed provider and CLI configuration, see [Providers & Runtimes](providers.md).

---

## 1. First Launch & Setup Wizard

When you launch `Horsie.app` on a fresh, unconfigured install, Horsie automatically opens the **Initial Setup Wizard** — a guided 3-step flow:

1. **Welcome** — Introduces Horsie and lets you jump straight into configuring a runtime or exploring offline.
2. **Runtime & Model** — Pick how Horsie runs agents:
   - **External CLIs (1-click sign-in):** Connect a local CLI you already use — **Claude Code** (`claude`, default model `claude-opus-4-6`) or **Antigravity** (`agy`, default model `gemini-helium-medium`) — with in-app auth checks and sign-in.
   - **Native BYOK / Local:** Configure an API provider directly — **Anthropic** (`anthropic`), **OpenAI / Local** (`openai` — works with OpenAI, Ollama, oMLX, llama.cpp, OpenRouter), or **Google Vertex AI** (`vertex`).
   - **Offline Demo Mode:** Choose **Demo** (`demo` / `ti-demo-v1`) to try streaming output, collapsible thoughts/tool groups, interactive question cards, attachments, and interrupts with no API key required.
3. **Ready** — Confirms your selected runtime and model and drops you directly into the **Horsie** root agent chat.

> **Tip:** You can re-run the wizard anytime from **Settings → General → Setup Wizard → Run Setup Wizard** (`⌘,`).

If you already have a real provider, a non-demo default target, or a signed-in external CLI (`claude`, `agy`, or `pi`), Horsie skips the wizard silently on startup.

---

## 2. Navigating the 3-Column Desktop UI

Horsie uses a chromeless 3-column macOS workspace:

1. **Column 1 — Global Rail (left):**
   - **Jump…** quick switcher button (default global hotkey **`⌘⇧J`**, configurable in **Settings → General → Global Quick Switcher Hotkey** to `⌘⇧J`, `⌥Space`, `⌘⇧Space`, `⌃Space`, or `Disabled`).
   - **HQ / Global entries:**
     - **Horsie** — Your root agent chat across spaces.
     - **Inbox** — Cross-space action items waiting on you (decisions, approvals, reviews, credentials).
     - **Comms** — Group chat feed across spaces and bots.
   - **Spaces list** — Always-visible list of your spaces with circular avatars (`⌃Tab` / `⌃⇧Tab` to cycle, `⌘1`–`⌘9` to jump directly).
   - **Settings** — Opens global settings (**`⌘,`**), including General, Providers, Spaces, and Server Connection.

2. **Column 2 — Space Elements (middle):**
   - Shows the selected Space's **Maintainer Bot**, **Kanban Issues**, and **Coding Sessions** (`⌘N` to start a new session).

3. **Column 3 — Detail Canvas (right):**
   - Displays the active conversation, issue board or issue detail view, Inbox/Comms feed, or Settings panel.

On macOS, closing the window hides Horsie to the menu bar so background sessions and schedules keep running. Press **`⌘Q`** to quit completely.

---

## 3. Your First Space Workflow

Spaces isolate each project's workspace folder, memory, issues, plugins, and sessions.

1. **Create a Space:**
   - Each Space gets a short ID and its own local workspace directory under `~/.horsie/workspaces/<space_id>/`.
   - You can optionally set a per-space default runtime and model in **Settings → Spaces**.

2. **Chat with the Space Maintainer Bot:**
   - Open your Space's Maintainer Bot in Column 2 to plan work, triage tasks, or coordinate sessions in that Space.

3. **Track work with Kanban Issues (`#Space/N`):**
   - Create issues on the Space's Kanban board (`todo`, `in_progress`, `review`, `done`) with labels and descriptions.
   - Reference issues anywhere in messages, sessions, or comments using `#SpaceName/N` (for example `#MyApp/42`) so they never collide with GitHub PR/issue numbers.

4. **Delegate Coding Sessions:**
   - Start a Coding Session (`⌘N`) to edit files, run commands, and iterate in the Space's workspace. Sessions stream output, group thought/tool steps, support file/image attachments, and can ask clarifying questions inline.
   - Stop an active turn cleanly anytime with **Stop** or **`Esc`**.

5. **Persistent Memory & Schedules:**
   - **Memory (`horsie_memory`):** Each Space stores durable, hierarchical Markdown notes in Horsie's local database (starting at `index.md`) shared across sessions in that Space. Bots also keep personal bot-scoped memory.
   - **Schedules:** Create one-shot timers, repeating intervals, or 5-field cron wake-ups (for example `0 9 * * 1-5` or `@daily`) that persist across app restarts.

---

## 4. Zero-TCP Local Mode & Optional Phone / Remote Access

By default on a fresh install, Horsie Desktop runs **in-process with zero open TCP ports**:

- The UI talks directly to the embedded `horsie-server` in memory.
- No network listener is bound on `localhost` or your LAN.
- In **Settings → Server Connection**, the status badge shows **Running in-process · No network port open** and the mode reads **Local (Desktop Only)**.

### Enabling Phone / Remote Access (Opt-In)

When you want to connect from another device (such as the iOS companion app) or over a tunnel:

1. Open **Settings → Server Connection** (`⌘,`).
2. Under **Local (Desktop Only)**, toggle **Allow Phone / Remote Access** to **On**.
3. Horsie dynamically starts an authenticated HTTP/SSE listener (default `0.0.0.0:7421`) protected by a randomly generated 32-byte hex **Bearer Token** — **no app restart required**.
4. Adjust **Listen Address** and click **Apply** if you want a loopback-only bind (for example `127.0.0.1:7421` behind a tunnel) or a different port.
5. Toggle **Allow Phone / Remote Access** back to **Off** anytime to stop the listener immediately and return to zero-TCP mode.

> **Security note:** When bound to a non-loopback address (like `0.0.0.0:7421`), any device on your network that has the bearer token can access the server. Use a loopback bind or encrypted tunnel on untrusted networks, and never share your bearer token publicly.

You can also switch **Connection Mode** to **Remote Server** to connect the desktop UI to a standalone headless `horsie-server` running elsewhere. See [Installing Horsie](install.md#headless-server-horsie-server) for standalone server setup.
