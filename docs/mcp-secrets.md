# MCP secrets

MCP servers often need a credential: a bearer token in an HTTP header, or an API key in a stdio
server's environment. Put a `{{secret:<name>}}` handle there instead of the raw value, and set the
value in **Settings → Secrets**.

```json
{
  "mcpServers": {
    "github": {
      "url": "https://api.github.com/mcp",
      "headers": { "Authorization": "Bearer {{secret:github.token}}" }
    },
    "notes": {
      "command": "notes-mcp",
      "env": { "NOTES_API_KEY": "{{secret:notes.key}}" }
    }
  }
}
```

Handles are filled only in **HTTP header values** and **stdio env values**, at the moment Horsie
connects to the server. A handle anywhere else (`url`, `command`, `args`, header or env names) makes
the server fail with `secret_handle_unsupported_field` instead of sending the handle literally.

## How a secret is scoped

- **One space.** A secret belongs to one space and is used by that space's MCP configs and its
  bots' MCP configs. Other spaces can't use it, even with the same name.
- **One origin.** For headers, a secret is bound to one origin: scheme, host, and port
  (`https://api.github.com:443`). Any other origin gets `host_mismatch`. Plain `http://` is only
  allowed for loopback hosts, unless you tick **Allow plain HTTP**. Redirects are never followed
  while a secret is attached.
- **Stdio env is opt-in.** A stdio server only receives a secret when **Allow in stdio env** is on.

## Where the value comes from

- **Value:** paste it in Settings. It is stored in the OS keyring (macOS Keychain, Windows
  Credential Manager). On Linux and headless servers, where Horsie has no keyring backend, it is
  stored in `horsie.db`, like provider API keys. `HORSIE_SECRETS_STORE=db|keyring` overrides the
  choice. Values shorter than 8 characters are rejected, because they can't be reliably redacted.
- **Command:** a credential helper whose stdout is the value, for example
  `op read op://vault/github/token`, `infisical secrets get GITHUB_TOKEN --plain`, or
  `security find-generic-password -s github -w`. Horsie runs it:
  - as an argv array with no shell; `argv[0]` is resolved to an absolute path when you save;
  - with a cleared environment (`PATH`, `HOME`, `USER`, `LANG`, `TMPDIR` are kept) plus the
    command's own `env`, whose values must be `{{secret:<name>}}` references to **value** secrets
    in the same space that have **Allow in stdio env** on (for a helper's bootstrap token);
    changing that value re-runs the command;
  - in `$HOME`, with stdin closed and stderr discarded;
  - with a timeout (default 10 s, max 60 s) that kills the whole process group, and a 64 KiB
    output cap;
  - caching the result for the TTL (default 300 s; 0 runs it on every connect). After a failure it
    waits 30 s before running it again. An HTTP 401/403 from the server drops the cache and
    retries once.

  One trailing newline is stripped; output shorter than 8 characters is rejected. Interactive
  helpers (biometric prompts, a locked keychain) don't work on headless servers and fail with
  `command_timeout`.

## Who can change secrets

| Who | List names + status | Declare an empty slot | Set value | Set command, bind origin, clear, delete, audit |
|---|---|---|---|---|
| You (Settings, REST API) | ✓ | ✓ | ✓ | ✓ |
| Horsie root bot (`horsie_secrets` tool) | ✓ | ✓ | ✗ | ✓ (setting a command, binding an origin, or enabling plain HTTP / stdio env asks for confirmation unless Full Control is on) |
| Space maintainers, coding sessions | own space | own space | ✗ | ✗ |

Nobody can read a value back: no API, tool, log, or UI returns it. Agents can never pass a value
as a tool argument (tool arguments end up in transcripts). Every change is recorded in the audit
log (who, what, when; never values or command arguments), shown in Settings → Secrets.

Values are scrubbed from MCP tool output and errors (raw, URL-encoded, and Base64 forms).

Agents run as your OS user, so a determined local process can still read your keyring or
`horsie.db`; the store keeps values out of model context, transcripts, and logs.

## Status codes

| Code | Meaning |
|---|---|
| `not_set` | No value or command yet. Horsie also raises one User Inbox item for it. |
| `host_unset` | No origin bound yet; confirm it in Settings. |
| `host_mismatch` | The server's origin differs from the secret's bound origin. |
| `plain_http_not_allowed` | The server uses plain `http://` on a non-loopback host. |
| `stdio_not_allowed` | A stdio server uses it, but **Allow in stdio env** is off. |
| `secret_handle_unsupported_field` | A handle is in a field that is never filled. |
| `keyring_unavailable` | The OS keyring could not be used. |
| `command_*` | The command failed (`not_found`, `timeout`, `exit_<n>`, `output_empty`, …). |
| `upstream_401` / `upstream_403` | The server rejected the credential. |

The agy runtime is its own MCP client, so it can't use secret handles: servers that contain one are
not offered to agy.
