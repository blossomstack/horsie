# Providers & Runtimes

Horsie supports direct API model providers (`horsie-providers`) and external local agent CLIs (`horsie-extensions`). You bring your own API keys and runtimes — requests go directly from your machine to the endpoint you configure.

## Built-in Model Providers

### Anthropic (`anthropic`)

Direct integration with the Claude Messages API (including extended thinking).

- **Environment variables:**
  - `ANTHROPIC_API_KEY` — Your Anthropic API key (required).
  - `ANTHROPIC_BASE_URL` — Optional custom endpoint (default: `https://api.anthropic.com`).
- **Default models:**
  - `claude-opus-5-5`
  - `claude-sonnet-5-5`
  - `claude-haiku-5-5`
  - `claude-fable-5-2`

You can add or remove custom model IDs in provider settings.

---

### OpenAI & OpenAI-Compatible (`openai`)

Works with OpenAI and any local or hosted server that exposes the OpenAI Chat Completions API and `GET {base_url}/models` for model discovery.

- **Environment variables:**
  - `OPENAI_API_KEY` — Bearer API key (required by hosted APIs; optional for many local servers).
  - `OPENAI_BASE_URL` — Base URL ending in `/v1` (default: `https://api.openai.com/v1`).
- **Default models:** `gpt-4o`, `gpt-4o-mini`, `o3-mini`.

Common local and compatible endpoints:

| Service | Example `base_url` | API key |
| --- | --- | --- |
| OpenAI | `https://api.openai.com/v1` | `OPENAI_API_KEY` required |
| Ollama | `http://localhost:11434/v1` | Optional / ignored |
| oMLX | `http://localhost:8000/v1` | Match your server config (often optional) |
| llama.cpp (`llama-server`) | `http://localhost:8080/v1` | Optional unless `--api-key` is set |
| OpenRouter | `https://openrouter.ai/api/v1` | Required |

> **Tip:** Make sure the base URL includes `/v1` (for example `http://localhost:11434/v1`, not `http://localhost:11434`). Use the model refresh action in Settings to query `GET {base_url}/models` and verify connectivity.

---

### Google Vertex AI (`vertex`)

Uses Google Cloud Application Default Credentials (ADC) or a short-lived OAuth access token.

- **Authentication (checked in order):**
  1. `GOOGLE_OAUTH_ACCESS_TOKEN` environment variable.
  2. `GOOGLE_APPLICATION_CREDENTIALS` pointing to a credentials JSON file.
  3. Default gcloud ADC path: `~/.config/gcloud/application_default_credentials.json`.
- **Project ID (checked in order):**
  1. `GOOGLE_CLOUD_PROJECT`
  2. `VERTEX_PROJECT_ID`
  3. `GCLOUD_PROJECT`
  4. `quota_project_id` from your ADC JSON file
- **Location:** `GOOGLE_CLOUD_LOCATION` or `VERTEX_LOCATION` (default: `global`).
- **Default models:** `gemini-2.5-pro`, `gemini-2.5-flash`.

To authenticate locally with the Google Cloud CLI:

```bash
gcloud auth application-default login
export GOOGLE_CLOUD_PROJECT="your-gcp-project-id"
```

---

### Demo (`demo`)

Built-in offline local provider (`Demo (Local Offline)`, model `ti-demo-v1`). Registered automatically with zero configuration so you can test streaming, thoughts, grouped tool calls, `ask_user` cards, attachments, and interrupts without an API key.

---

## External Agent Runtimes

External runtimes delegate the agent loop to a CLI installed on your machine while bridging Horsie's MCP tools, space memory, skills, and approval gates.

| Runtime ID | Display Name | CLI Requirement | Notes |
| --- | --- | --- | --- |
| `claude_code` | Claude Code | Local `claude` CLI on `PATH` (or custom path in Settings) | Streaming NDJSON, session resume, `AskUserQuestion` bridging, and `PreToolUse` MCP permission gating |
| `agy` | Antigravity | Local `agy` CLI on `PATH` (or custom path in Settings) | Communicates over the Agent Client Protocol (ACP) with Horsie's MCP tool bridge and approvals |
| `pi` | Pi Agent | Local `pi` CLI on `PATH` (or custom path in Settings) | Bidirectional RPC streaming, session resume, dialog bridging, and mid-loop steering |

Configure each runtime's binary path and options in Settings. Make sure you can run the CLI directly in your terminal and complete any CLI-side login before selecting it in a session.

---

## Where API Keys & Settings Live

- **Persisted configuration:** Provider settings and API keys configured in the UI are stored locally in the SQLite `server_settings` table inside `~/.horsie/horsie.db` (or `<data_dir>/horsie.db` when `--data-dir` / `HORSIE_DATA_DIR` is set).
- **Legacy migration:** If an older `<data_dir>/settings.json` exists, Horsie imports it once into `server_settings` on startup and leaves the file on disk as a backup.
- **Environment variables:** Provider defaults fall back to the environment variables listed above when no override is configured.
- **MCP credentials:** Reference credentials in MCP server configs as `{{secret:<name>}}` instead of embedding raw values. See [MCP secrets](mcp-secrets.md).

Because `~/.horsie` holds your local settings and API keys, treat it like a sensitive user directory and never commit it or share it in bug reports.

---

## Common Connection Errors

| Symptom | Likely Cause | Fix |
| --- | --- | --- |
| Missing API key / `401 Unauthorized` | No key configured, typo, or wrong provider selected | Re-enter the key in Settings or export `ANTHROPIC_API_KEY` / `OPENAI_API_KEY` before launching. |
| `404 Not Found` on OpenAI-compatible server | Missing or duplicated `/v1` in `base_url`, or wrong model ID | Check that `base_url` ends in `/v1` (e.g. `http://localhost:11434/v1`) and verify the exact model name served by `GET {base_url}/models`. |
| Connection refused (`localhost` / `127.0.0.1`) | Local server (Ollama, oMLX, llama.cpp) is not running or listens on another port | Start the local server first and confirm `curl http://localhost:<port>/v1/models` responds. |
| Vertex AI auth or project error | ADC file missing/expired, or no project ID resolved | Run `gcloud auth application-default login` and set `GOOGLE_CLOUD_PROJECT` (or `GOOGLE_APPLICATION_CREDENTIALS`). |
| External CLI not found | Binary is not on `PATH` when Horsie launches (common for GUI apps on macOS) | Set the full binary path (e.g. from `which claude`) in Settings. |
| External runtime fails to start or hangs | CLI needs interactive login or is an incompatible version | Run the CLI once directly in your terminal to confirm it works standalone. |
