use crate::ti_tools::{TiAdminContext, TiStateChange, classify_message_delivery};
use async_trait::async_trait;
use horsie_core::policy::{
    extract_read_only_bash_path_args, is_bot_readonly_bin_protected_path,
    is_read_only_bash_command_for_bot, resolve_path, split_leading_read_only_cd,
};
use horsie_core::{
    BotMeta, ContentBlock, Extension, ExtensionContext, Hook, HookAction, IssueComment,
    IssueStatus, ModelRequest, Result, SUBAGENT_TOOL_NAME, SessionMeta, Tool, ToolCall,
    ToolContext, ToolDefinition, ToolResult,
};
use horsie_extensions::SessionStore;
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const DEFAULT_MESSAGE_TEXT_CAP: usize = 1_500;
const FULL_MESSAGE_TEXT_CAP: usize = 32_768;
const TOOL_BRIEF_MAX_CHARS: usize = 100;

fn compact_preview(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let preview: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}

fn summarize_tool_call(name: &str, arguments: &serde_json::Value) -> String {
    let lower = name.to_ascii_lowercase();
    if matches!(lower.as_str(), "bash" | "run_command") {
        if let Some(cmd) = arguments
            .get("command")
            .or_else(|| arguments.get("CommandLine"))
            .and_then(|v| v.as_str())
        {
            let is_bg = arguments
                .get("background")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let text = if is_bg {
                format!("[bg] {cmd}")
            } else {
                cmd.to_string()
            };
            return compact_preview(&text, TOOL_BRIEF_MAX_CHARS);
        }
    }
    if lower == "bash_output" {
        return match arguments
            .get("job_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(id) => compact_preview(id, TOOL_BRIEF_MAX_CHARS),
            None => "list jobs".to_string(),
        };
    }
    if lower == "bash_stop" {
        if let Some(id) = arguments.get("job_id").and_then(|v| v.as_str()) {
            return compact_preview(id, TOOL_BRIEF_MAX_CHARS);
        }
    }
    if matches!(
        lower.as_str(),
        "read" | "write" | "edit" | "read_file" | "write_file" | "edit_file"
    ) {
        if let Some(path) = arguments
            .get("path")
            .or_else(|| arguments.get("file_path"))
            .or_else(|| arguments.get("Path"))
            .and_then(|v| v.as_str())
        {
            return compact_preview(path, TOOL_BRIEF_MAX_CHARS);
        }
    }
    if matches!(lower.as_str(), "glob" | "grep") {
        if let Some(pat) = arguments.get("pattern").and_then(|v| v.as_str()) {
            let summary = match arguments.get("path").and_then(|v| v.as_str()) {
                Some(p) if !p.is_empty() => format!("{pat} in {p}"),
                _ => pat.to_string(),
            };
            return compact_preview(&summary, TOOL_BRIEF_MAX_CHARS);
        }
    }
    if lower.ends_with("ask_user") {
        if let Some(prompt) = arguments.get("prompt").and_then(|v| v.as_str()) {
            return compact_preview(prompt, TOOL_BRIEF_MAX_CHARS);
        }
    }
    if lower == "subagent" {
        let action = arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("spawn");
        let text = match action {
            "status" | "cancel" => match arguments.get("subagent_id").and_then(|v| v.as_str()) {
                Some(id) if !id.trim().is_empty() => format!("{action}: {id}"),
                _ => action.to_string(),
            },
            _ => arguments
                .get("task")
                .and_then(|v| v.as_str())
                .unwrap_or(action)
                .to_string(),
        };
        return compact_preview(&text, TOOL_BRIEF_MAX_CHARS);
    }
    if let Some(action) = arguments.get("action").and_then(|v| v.as_str()) {
        let detail = arguments
            .get("session_id")
            .or_else(|| arguments.get("issue_id"))
            .or_else(|| arguments.get("title"))
            .or_else(|| arguments.get("label"))
            .or_else(|| arguments.get("schedule_id"))
            .or_else(|| arguments.get("app_name"))
            .or_else(|| arguments.get("window_title"))
            .or_else(|| arguments.get("message_id"))
            .or_else(|| arguments.get("status"))
            .or_else(|| arguments.get("prompt"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let summary = match detail {
            Some(d) => format!("{action} {d}"),
            None => action.to_string(),
        };
        return compact_preview(&summary, TOOL_BRIEF_MAX_CHARS);
    }
    let raw = arguments.to_string();
    if raw == "{}" || raw == "null" {
        String::new()
    } else {
        compact_preview(&raw, TOOL_BRIEF_MAX_CHARS)
    }
}

fn summarize_tool_result(tr: &ToolResult) -> String {
    let text = tr
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    compact_preview(&text, TOOL_BRIEF_MAX_CHARS)
}

/// The space maintainer bot behind `session_id`, if it is one. Every space has exactly one,
/// the root space included (the built-in Horsie bot); legacy extra bots in the root space and
/// subagents are not maintainers and get no maintainer tools.
pub(crate) fn resolve_space_bot(store: &SessionStore, session_id: &str) -> Option<BotMeta> {
    let identity = store.resolve_session_identity(session_id).ok().flatten()?;
    match identity.caller_scope() {
        horsie_core::CallerScope::RootAdmin { .. } => store
            .get_space_bot(horsie_core::ROOT_SPACE_ID)
            .ok()
            .flatten()
            .or_else(|| store.get_bot_by_session_id(&identity.session_id).ok().flatten()),
        horsie_core::CallerScope::SpaceMaintainer { bot_id, .. } => {
            store.get_bot(&bot_id).ok().flatten()
        }
        horsie_core::CallerScope::SpaceCoding { .. }
        | horsie_core::CallerScope::LegacyBotOnly { .. } => None,
    }
}

pub(crate) enum SpaceIssueCaller {
    Bot(BotMeta),
    Session(SessionMeta),
}

impl SpaceIssueCaller {
    pub(crate) fn space_id(&self) -> &str {
        match self {
            Self::Bot(bot) => &bot.space_id,
            Self::Session(session) => &session.space_id,
        }
    }

    fn bot_id(&self) -> Option<String> {
        match self {
            Self::Bot(bot) => Some(bot.id.clone()),
            Self::Session(_) => None,
        }
    }

    fn comment_author(&self) -> (&'static str, Option<String>, String) {
        match self {
            Self::Bot(bot) => ("bot", Some(bot.id.clone()), bot.name.clone()),
            Self::Session(session) => {
                let short_id: String = session.id.chars().take(8).collect();
                let trimmed = session.title.trim();
                let name = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("new session") {
                    format!("Session {short_id}")
                } else {
                    trimmed.to_string()
                };
                ("session", Some(session.id.clone()), name)
            }
        }
    }
}

pub(crate) fn resolve_space_caller(
    store: &SessionStore,
    session_id: &str,
) -> Option<SpaceIssueCaller> {
    let identity = store.resolve_session_identity(session_id).ok().flatten()?;
    match identity.caller_scope() {
        horsie_core::CallerScope::RootAdmin { .. } => {
            let bot = store
                .get_space_bot(horsie_core::ROOT_SPACE_ID)
                .ok()
                .flatten()
                .or_else(|| store.get_bot_by_session_id(&identity.session_id).ok().flatten())?;
            Some(SpaceIssueCaller::Bot(BotMeta {
                space_id: horsie_core::ROOT_SPACE_ID.to_string(),
                ..bot
            }))
        }
        horsie_core::CallerScope::SpaceMaintainer { bot_id, .. } => {
            let bot = store.get_bot(&bot_id).ok().flatten()?;
            Some(SpaceIssueCaller::Bot(bot))
        }
        horsie_core::CallerScope::SpaceCoding { space_id } => {
            // The authorized space is the identity's (canonical, parent-derived for
            // subagents), never the raw row's.
            let mut session = store.get_session(session_id).ok().flatten()?;
            session.space_id = space_id;
            Some(SpaceIssueCaller::Session(session))
        }
        horsie_core::CallerScope::LegacyBotOnly { .. } => None,
    }
}

fn issue_comment_to_json(c: &IssueComment) -> serde_json::Value {
    json!({
        "id": c.id,
        "issue_id": c.issue_id,
        "author_type": c.author_type,
        "author_id": c.author_id,
        "author_name": c.author_name,
        "body": c.body,
        "created_at": c.created_at.to_rfc3339(),
    })
}

fn issue_label_to_json(l: &horsie_core::IssueLabel) -> serde_json::Value {
    json!({
        "id": l.id,
        "name": l.name,
        "color": l.color,
        "description": l.description,
    })
}

fn parse_string_list_arg(
    val: Option<&serde_json::Value>,
    field: &str,
) -> std::result::Result<Option<Vec<String>>, String> {
    let Some(val) = val else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    if let Some(arr) = val.as_array() {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(s) = item.as_str() else {
                return Err(format!("'{field}' must be an array of strings."));
            };
            out.push(s.to_string());
        }
        return Ok(Some(out));
    }
    if let Some(s) = val.as_str() {
        let out: Vec<String> = s
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(String::from)
            .collect();
        return Ok(Some(out));
    }
    Err(format!(
        "'{field}' must be an array of strings or a comma-separated string."
    ))
}

fn parse_status_filter_arg(
    val: Option<&serde_json::Value>,
) -> std::result::Result<Vec<IssueStatus>, String> {
    let Some(raw_list) = parse_string_list_arg(val, "status")? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for raw in raw_list {
        for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let Some(st) = IssueStatus::parse(part) else {
                return Err(
                    "Invalid status: must be 'todo', 'in_progress', 'review', or 'done'."
                        .to_string(),
                );
            };
            if !out.contains(&st) {
                out.push(st);
            }
        }
    }
    Ok(out)
}

fn canonical_dir(path: &Path) -> PathBuf {
    resolve_path(path, ".")
}

/// Resolves a native tool's `path` argument. Windows: a literal (Win32) path, so Git Bash-only
/// spellings like `/c/x` are unresolvable and fail closed (#HorsieDev/214). Unix: unchanged.
fn resolve_tool_path(working_dir: &Path, raw: &str) -> PathBuf {
    if cfg!(windows) {
        horsie_core::policy::resolve_literal_path(working_dir, raw)
    } else {
        resolve_path(working_dir, raw)
    }
}

fn is_space_tool_name(name: &str) -> bool {
    matches!(name, "space_sessions" | "space_issues")
}

fn is_within_dir(resolved_target: &Path, allowed_dir: &Path) -> bool {
    let base = canonical_dir(allowed_dir);
    resolved_target.starts_with(&base)
}

fn is_other_space_or_bot_path(store: &SessionStore, bot: &BotMeta, resolved: &Path) -> bool {
    // Windows: a UNC/device path can't be pinned down, so it may be another space's.
    if horsie_core::native_path::is_unresolvable(resolved) {
        return true;
    }
    let spaces_root = canonical_dir(store.spaces_dir());
    let own_space_dir = canonical_dir(&store.space_dir(&bot.space_id));
    if resolved.starts_with(&spaces_root) && !resolved.starts_with(&own_space_dir) {
        return true;
    }
    let workspaces_root = canonical_dir(store.workspaces_dir());
    let own_workspace = canonical_dir(&store.workspace_dir(&bot.space_id));
    if resolved.starts_with(&workspaces_root) && !resolved.starts_with(&own_workspace) {
        return true;
    }
    let bots_root = canonical_dir(store.bots_dir());
    let own_bot_dir = canonical_dir(&bot.bot_dir);
    if resolved.starts_with(&bots_root) && !resolved.starts_with(&own_bot_dir) {
        return true;
    }
    false
}

fn parse_issue_status(s: &str) -> Option<IssueStatus> {
    match s.trim().to_ascii_lowercase().as_str() {
        "todo" => Some(IssueStatus::Todo),
        "in_progress" | "in-progress" | "inprogress" => Some(IssueStatus::InProgress),
        "review" => Some(IssueStatus::Review),
        "done" => Some(IssueStatus::Done),
        _ => None,
    }
}

fn parse_optional_position(args: &serde_json::Value) -> std::result::Result<Option<usize>, String> {
    match args.get("position") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => match v.as_u64() {
            Some(n) => Ok(Some(n as usize)),
            None => Err("Invalid 'position': must be a non-negative integer (0-based index).".to_string()),
        },
    }
}

// ============================================================================
// Gate Hook: space-bot tool visibility, read-only workspace access, and space isolation
// ============================================================================

struct SpaceBotGateHook {
    store: Arc<SessionStore>,
}

#[async_trait]
impl Hook for SpaceBotGateHook {
    fn id(&self) -> &str {
        "ti.space_bot_gate"
    }

    async fn before_model_request(
        &self,
        session_id: &str,
        request: &mut ModelRequest,
    ) -> Result<HookAction> {
        let scope = self
            .store
            .resolve_session_identity(session_id)
            .ok()
            .flatten()
            .map(|id| id.caller_scope());
        match scope {
            Some(
                horsie_core::CallerScope::RootAdmin { .. }
                | horsie_core::CallerScope::SpaceMaintainer { .. },
            ) => {
                // Space bots delegate via `space_sessions` rather than spawning subagents
                // or managing background bash jobs.
                request.tools.retain(|t| {
                    t.name != SUBAGENT_TOOL_NAME
                        && t.name != "bash_output"
                        && t.name != "bash_stop"
                });
            }
            Some(horsie_core::CallerScope::SpaceCoding { .. }) => {
                // Regular coding sessions (in any space, the root space included) get `space_issues`,
                // while `space_sessions` remains strictly reserved for Space Maintainer bots.
                request.tools.retain(|t| t.name != "space_sessions");
            }
            Some(horsie_core::CallerScope::LegacyBotOnly { .. }) => {
                // Non-maintainer bots (and their subagents) do not get space tools or secrets;
                // they keep `horsie_memory` and `horsie_plugins` restricted to `scope="bot"`.
                request.tools.retain(|t| {
                    !is_space_tool_name(&t.name)
                        && t.name != crate::ti_page_tool::TI_PAGE_TOOL_NAME
                        && t.name != crate::ti_user_inbox_tool::TI_USER_INBOX_TOOL_NAME
                        && t.name != crate::ti_secrets_tool::TI_SECRETS_TOOL_NAME
                });
            }
            None => {
                // Orphan sessions outside any space do not get space, memory, plugin, or secret tools.
                request.tools.retain(|t| {
                    !is_space_tool_name(&t.name)
                        && t.name != crate::ti_page_tool::TI_PAGE_TOOL_NAME
                        && t.name != crate::ti_user_inbox_tool::TI_USER_INBOX_TOOL_NAME
                        && t.name != crate::ti_memory_tool::TI_MEMORY_TOOL_NAME
                        && t.name != crate::ti_plugins_tool::TI_PLUGINS_TOOL_NAME
                        && t.name != crate::ti_secrets_tool::TI_SECRETS_TOOL_NAME
                });
            }
        }
        // Single source of truth for `space_message` visibility: only Space Maintainers and
        // the built-in Horsie root bot may see or call it.
        if crate::inter_space_tool::resolve_space_message_caller(&self.store, session_id).is_err() {
            request
                .tools
                .retain(|t| t.name != crate::inter_space_tool::SPACE_MESSAGE_TOOL_NAME);
        }
        // Single source of truth for `horsie_message_user` visibility: only Space Maintainers
        // and the built-in Horsie root bot may see or call it.
        if crate::horsie_message_user_tool::resolve_horsie_message_user_caller(
            &self.store,
            session_id,
        )
        .is_err()
        {
            request
                .tools
                .retain(|t| t.name != crate::horsie_message_user_tool::HORSIE_MESSAGE_USER_TOOL_NAME);
        }
        Ok(HookAction::Continue)
    }

    async fn before_tool_call(
        &self,
        session_id: &str,
        call: &mut ToolCall,
    ) -> Result<HookAction> {
        if call.name == crate::ti_memory_tool::TI_MEMORY_TOOL_NAME {
            let scope_arg = call.arguments.get("scope").and_then(|v| v.as_str());
            let action = call
                .arguments
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let is_write = crate::ti_memory_tool::is_ti_memory_write_action(action);
            if let Err(reason) = crate::ti_memory_tool::resolve_ti_memory_access(
                &self.store,
                session_id,
                scope_arg,
                is_write,
            ) {
                return Ok(HookAction::Block(reason));
            }
            return Ok(HookAction::Continue);
        }

        if call.name == crate::ti_plugins_tool::TI_PLUGINS_TOOL_NAME {
            let scope_arg = call.arguments.get("scope").and_then(|v| v.as_str());
            if let Err(reason) = crate::ti_plugins_tool::resolve_ti_plugins_access(
                &self.store,
                session_id,
                scope_arg,
            ) {
                return Ok(HookAction::Block(reason));
            }
            return Ok(HookAction::Continue);
        }

        if call.name == crate::ti_page_tool::TI_PAGE_TOOL_NAME {
            if let Err(reason) = crate::ti_page_tool::resolve_ti_page_space(&self.store, session_id)
            {
                return Ok(HookAction::Block(reason));
            }
            return Ok(HookAction::Continue);
        }

        if call.name == crate::ti_user_inbox_tool::TI_USER_INBOX_TOOL_NAME {
            if let Err(reason) =
                crate::ti_user_inbox_tool::resolve_ti_user_inbox_caller(&self.store, session_id)
            {
                return Ok(HookAction::Block(reason));
            }
            return Ok(HookAction::Continue);
        }

        if call.name == crate::inter_space_tool::SPACE_MESSAGE_TOOL_NAME {
            if let Err(reason) =
                crate::inter_space_tool::resolve_space_message_caller(&self.store, session_id)
            {
                return Ok(HookAction::Block(reason));
            }
            return Ok(HookAction::Continue);
        }

        if call.name == crate::horsie_message_user_tool::HORSIE_MESSAGE_USER_TOOL_NAME {
            if let Err(reason) =
                crate::horsie_message_user_tool::resolve_horsie_message_user_caller(
                    &self.store,
                    session_id,
                )
            {
                return Ok(HookAction::Block(reason));
            }
            return Ok(HookAction::Continue);
        }

        if call.name == crate::ti_secrets_tool::TI_SECRETS_TOOL_NAME {
            let action = call
                .arguments
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if let Err(reason) =
                crate::ti_secrets_tool::resolve_ti_secrets_access(&self.store, session_id, action)
            {
                return Ok(HookAction::Block(reason));
            }
            return Ok(HookAction::Continue);
        }

        let Some(bot) = resolve_space_bot(&self.store, session_id) else {
            if call.name == "space_sessions" {
                return Ok(HookAction::Block(
                    "Space session management is only available to a space's maintainer bot."
                        .to_string(),
                ));
            }
            if call.name == "space_issues"
                && resolve_space_caller(&self.store, session_id).is_none()
            {
                return Ok(HookAction::Block(
                    "Tool `space_issues` is only available to sessions belonging to a space."
                        .to_string(),
                ));
            }
            return Ok(HookAction::Continue);
        };

        // Tool names are matched case-insensitively (`Bash` and `bash` are the same tool).
        match call.name.to_ascii_lowercase().as_str() {
            SUBAGENT_TOOL_NAME => {
                return Ok(HookAction::Block(
                    "Space Maintainer Bot cannot spawn subagents. Delegate tasks to coding sessions using `space_sessions`."
                        .to_string(),
                ));
            }
            "bash_output" | "bash_stop" => {
                return Ok(HookAction::Block(
                    "Background bash jobs are not available to the Space Maintainer Bot. Delegate execution tasks to a coding session via `space_sessions`."
                        .to_string(),
                ));
            }
            "write" | "edit" => {
                let Some(path_str) = call.arguments.get("path").and_then(|v| v.as_str()) else {
                    return Ok(HookAction::Block(
                        "Missing required argument: path".to_string(),
                    ));
                };
                let resolved = resolve_tool_path(&self.store.workspace_dir(&bot.space_id), path_str);
                let allowed = is_within_dir(&resolved, &bot.bot_dir);
                if !allowed {
                    return Ok(HookAction::Block(format!(
                        "Space Maintainer Bot has read-only access to the workspace and space memory, and cannot modify '{}'. \
                         You may only write to your own bot directory ({}). \
                         Delegate workspace changes and space memory updates to a coding session via `space_sessions`.",
                        resolved.display(),
                        bot.bot_dir.display(),
                    )));
                }
                if is_bot_readonly_bin_protected_path(&resolved, &bot.bot_dir) {
                    return Ok(HookAction::Block(format!(
                        "Space Maintainer Bot cannot modify its own `bin/` directory or `readonly-bin.json` manifest ('{}').",
                        resolved.display(),
                    )));
                }
                let bot_plugins_dir = self.store.bot_plugins_dir(&bot.id);
                let bot_custom_plugins_dir = self.store.bot_custom_plugins_dir(&bot.id);
                if is_within_dir(&resolved, &bot_plugins_dir)
                    && !is_within_dir(&resolved, &bot_custom_plugins_dir)
                {
                    return Ok(HookAction::Block(format!(
                        "Space Maintainer Bot may only write plugin files inside its own custom plugins directory ({}), not '{}'.",
                        bot_custom_plugins_dir.display(),
                        resolved.display(),
                    )));
                }
            }
            "read" => {
                if let Some(path_str) = call.arguments.get("path").and_then(|v| v.as_str()) {
                    let resolved =
                        resolve_tool_path(&self.store.workspace_dir(&bot.space_id), path_str);
                    if is_other_space_or_bot_path(&self.store, &bot, &resolved) {
                        return Ok(HookAction::Block(
                            "Access denied: Space Maintainer Bot cannot read files belonging to other spaces or bots."
                                .to_string(),
                        ));
                    }
                }
            }
            "bash" => {
                if call
                    .arguments
                    .get("background")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    return Ok(HookAction::Block(
                        "Space Maintainer Bot cannot run background shell commands. Delegate execution tasks to a coding session via `space_sessions`."
                            .to_string(),
                    ));
                }
                let full_cmd = call
                    .arguments
                    .get("command")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let workspace = self.store.workspace_dir(&bot.space_id);
                // `cd <dir> && <rest>`: `<rest>` and its relative paths are judged from `<dir>`.
                let (cwd, raw_cmd) = match split_leading_read_only_cd(full_cmd, &workspace) {
                    Some((dir, rest)) => {
                        if is_other_space_or_bot_path(&self.store, &bot, &dir) {
                            return Ok(HookAction::Block(
                                "Access denied: Space Maintainer Bot cannot access files belonging to other spaces or bots."
                                    .to_string(),
                            ));
                        }
                        (dir, rest)
                    }
                    None => (workspace, full_cmd.to_string()),
                };
                let raw_cmd = raw_cmd.as_str();
                if !is_read_only_bash_command_for_bot(raw_cmd, &cwd, &bot.bot_dir) {
                    return Ok(HookAction::Block(
                        "Space Maintainer Bot has read-only access to the workspace and may only run strictly read-only shell commands (e.g., ls, find, rg, grep, git status/log/diff, read-only pipelines, or explicitly allowlisted scripts in its own bin/). Delegate code changes, builds, or tests to a coding session via `space_sessions`."
                            .to_string(),
                    ));
                }
                // Enforce space isolation for any path arguments in the command.
                let Some(path_args) = extract_read_only_bash_path_args(raw_cmd) else {
                    return Ok(HookAction::Block(
                        "Space Maintainer Bot has read-only access to the workspace and may only run strictly read-only shell commands (e.g., ls, find, rg, grep, git status/log/diff). Delegate code changes, builds, or tests to a coding session via `space_sessions`."
                            .to_string(),
                    ));
                };
                // Windows: also the backslash-kept readings of native paths left unquoted.
                for token in path_args
                    .into_iter()
                    .chain(horsie_core::native_path::windows_backslash_readings(raw_cmd))
                {
                    let candidate = resolve_path(&cwd, &token);
                    if is_other_space_or_bot_path(&self.store, &bot, &candidate) {
                        return Ok(HookAction::Block(
                            "Access denied: Space Maintainer Bot cannot access files belonging to other spaces or bots."
                                .to_string(),
                        ));
                    }
                }
            }
            _ => {}
        }

        Ok(HookAction::Continue)
    }
}

// ============================================================================
// 1. space_sessions — manage & delegate tasks to sessions within the bot's space
// ============================================================================

struct SpaceSessionsTool {
    admin: Arc<TiAdminContext>,
}

#[async_trait]
impl Tool for SpaceSessionsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "space_sessions".to_string(),
            description: "Manage coding sessions within THIS space only: list sessions (with live running/idle/waiting state), inspect a session's recent messages and tool activity (with optional full_text), create a new session (optionally with an initial prompt to start immediately), send/delegate a task prompt to an existing session (reporting started/steered/queued delivery), stop a running turn, rename, open in UI, archive, or delete. send_message returns `delivery`: \"started\" (new turn), \"steered\" (fed into the running turn), or \"queued\" (the turn is waiting on a tool approval or question; the prompt runs after it). stop cancels the current turn (a pending approval/question is resolved as cancelled) and KEEPS queued prompts: they run next as a new turn, in the order they were sent (automated wake-ups after them). It returns {was_running, queued_messages, queued_resumed}; queued_resumed=false with queued_messages>0 means the turn hadn't exited yet: they stay queued and start when it does (get shows session.queued_messages), so don't resend them. A user's Stop button in the app drops queued prompts instead, with a notice in the session. Archive and delete drop queued prompts.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "get", "create", "send_message", "stop", "rename", "open", "archive", "delete"]
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Target session ID in this space (required for get, send_message, stop, rename, open, archive, delete)."
                    },
                    "title": {
                        "type": "string",
                        "description": "Session title (for create or rename)."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Task prompt to send and execute immediately in the session (optional for create, required for send_message)."
                    },
                    "provider_id": {
                        "type": "string",
                        "description": "Optional legacy provider ID override for a newly created native session."
                    },
                    "model_id": {
                        "type": "string",
                        "description": "Optional legacy model ID override for a newly created native session."
                    },
                    "target": {
                        "type": "object",
                        "description": "Optional typed agent target overriding provider_id/model_id: {\"type\":\"native\",\"provider_id\":\"...\",\"model_id\":\"...\"} | {\"type\":\"claude_code\",\"model\":\"sonnet\"} | {\"type\":\"pi\",\"model\":\"...\"} | {\"type\":\"agy\",\"model\":\"...\"}."
                    },
                    "open": {
                        "type": "boolean",
                        "description": "If true, focus/open the session in the UI (for create or send_message)."
                    },
                    "include_archived": {
                        "type": "boolean",
                        "description": "For 'list': also include archived sessions in this space (default false)."
                    },
                    "last_n_messages": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 50,
                        "description": "For 'get': number of recent messages to return (default 10)."
                    },
                    "full_text": {
                        "type": "boolean",
                        "description": "For 'get': when true, return full message text up to 32k chars instead of truncating at ~1.5k chars (default false)."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(bot) = resolve_space_bot(&self.admin.store, &ctx.session_id) else {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                "Only a space's maintainer bot can call `space_sessions`.",
            ));
        };
        let space_id = bot.space_id.clone();

        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("list");

        match action {
            "list" => {
                let include_archived = call
                    .arguments
                    .get("include_archived")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let mut sessions = self
                    .admin
                    .store
                    .list_sessions_in_space(&space_id)
                    .unwrap_or_default();
                if include_archived {
                    let archived: Vec<_> = self
                        .admin
                        .store
                        .list_archived_sessions()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|s| s.space_id == space_id)
                        .collect();
                    sessions.extend(archived);
                }
                let items: Vec<_> = sessions
                    .into_iter()
                    .map(|s| {
                        let status = self.admin.session_status(&s.id, s.updated_at);
                        json!({
                            "id": s.id,
                            "title": s.title,
                            "provider_id": s.provider_id,
                            "model_id": s.model_id,
                            "target": s.target,
                            "message_count": s.message_count,
                            "archived": s.archived_at.is_some(),
                            "state": status.state.as_str(),
                            "is_running": status.is_running,
                            "current_turn_started_at": status.current_turn_started_at.map(|dt| dt.to_rfc3339()),
                            "last_activity_at": status.last_activity_at.to_rfc3339(),
                            "created_at": s.created_at.to_rfc3339(),
                            "updated_at": s.updated_at.to_rfc3339(),
                        })
                    })
                    .collect();
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "space_id": space_id,
                        "sessions": items
                    }))
                    .unwrap_or_default(),
                ))
            }
            "get" => {
                let sid = call
                    .arguments
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if sid.is_empty() {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'session_id' parameter.",
                    ));
                }
                let Some(sess) = self.admin.store.get_session(sid).ok().flatten() else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Session '{sid}' not found."),
                    ));
                };
                let is_bot_session = self
                    .admin
                    .store
                    .get_bot_by_session_id(&sess.id)
                    .ok()
                    .flatten()
                    .is_some();
                if sess.space_id != space_id || is_bot_session {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Session '{sid}' does not belong to this space."),
                    ));
                }
                let last_n = call
                    .arguments
                    .get("last_n_messages")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(10)
                    .clamp(1, 50) as usize;
                let full_text = call
                    .arguments
                    .get("full_text")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let text_cap = if full_text {
                    FULL_MESSAGE_TEXT_CAP
                } else {
                    DEFAULT_MESSAGE_TEXT_CAP
                };
                let messages = self.admin.store.load_messages(&sess.id).unwrap_or_default();
                let mut tool_calls_by_id: HashMap<&str, &ToolCall> = HashMap::new();
                let mut tool_results_by_id: HashMap<&str, &ToolResult> = HashMap::new();
                for msg in &messages {
                    for block in &msg.content {
                        match block {
                            ContentBlock::ToolCall(tc) => {
                                tool_calls_by_id.insert(tc.id.as_str(), tc);
                            }
                            ContentBlock::ToolResult(tr) => {
                                tool_results_by_id.insert(tr.tool_call_id.as_str(), tr);
                            }
                            _ => {}
                        }
                    }
                }
                let start = messages.len().saturating_sub(last_n);
                let recent: Vec<_> = messages[start..]
                    .iter()
                    .map(|m| {
                        let mut tool_summaries: Vec<serde_json::Value> = Vec::new();
                        let mut question_fallback: Option<String> = None;
                        for block in &m.content {
                            match block {
                                ContentBlock::ToolCall(tc) => {
                                    let is_error = tool_results_by_id
                                        .get(tc.id.as_str())
                                        .map(|r| r.is_error)
                                        .unwrap_or(false);
                                    tool_summaries.push(json!({
                                        "name": tc.name,
                                        "brief": summarize_tool_call(&tc.name, &tc.arguments),
                                        "is_error": is_error,
                                    }));
                                }
                                ContentBlock::ToolResult(tr) => {
                                    let brief = tool_calls_by_id
                                        .get(tr.tool_call_id.as_str())
                                        .map(|tc| summarize_tool_call(&tc.name, &tc.arguments))
                                        .filter(|b| !b.is_empty())
                                        .unwrap_or_else(|| summarize_tool_result(tr));
                                    tool_summaries.push(json!({
                                        "name": tr.tool_name,
                                        "brief": brief,
                                        "is_error": tr.is_error,
                                    }));
                                }
                                ContentBlock::Question(q) if question_fallback.is_none() => {
                                    question_fallback = Some(format!("[question] {}", q.prompt));
                                }
                                _ => {}
                            }
                        }

                        let raw_text = m.plain_text();
                        let effective_text = if !raw_text.is_empty() {
                            raw_text
                        } else {
                            question_fallback.unwrap_or_default()
                        };
                        let mut chars = effective_text.chars();
                        let preview: String = chars.by_ref().take(text_cap).collect();
                        let truncated = chars.next().is_some();

                        let mut obj = serde_json::Map::new();
                        obj.insert(
                            "role".to_string(),
                            json!(format!("{:?}", m.role).to_ascii_lowercase()),
                        );
                        obj.insert("created_at".to_string(), json!(m.created_at.to_rfc3339()));
                        if !preview.is_empty() || tool_summaries.is_empty() {
                            obj.insert("text".to_string(), json!(preview));
                        }
                        if truncated {
                            obj.insert("truncated".to_string(), json!(true));
                        }
                        if !tool_summaries.is_empty() {
                            obj.insert("tool_calls".to_string(), json!(tool_summaries));
                        }
                        serde_json::Value::Object(obj)
                    })
                    .collect();
                let status = self.admin.session_status(&sess.id, sess.updated_at);
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "session": {
                            "id": sess.id,
                            "title": sess.title,
                            "provider_id": sess.provider_id,
                            "model_id": sess.model_id,
                            "target": sess.target,
                            "message_count": sess.message_count,
                            "archived": sess.archived_at.is_some(),
                            "state": status.state.as_str(),
                            "is_running": status.is_running,
                            "current_turn_started_at": status.current_turn_started_at.map(|dt| dt.to_rfc3339()),
                            "last_activity_at": status.last_activity_at.to_rfc3339(),
                            "updated_at": sess.updated_at.to_rfc3339(),
                            "queued_messages": self
                                .admin
                                .store
                                .pending_message_ids(&sess.id)
                                .map(|ids| ids.len())
                                .unwrap_or(0),
                        },
                        "total_messages": messages.len(),
                        "recent_messages": recent,
                    }))
                    .unwrap_or_default(),
                ))
            }
            "create" => {
                let space_meta = self.admin.store.get_space(&space_id).ok().flatten();
                let target = match self.admin.target_from_args(&call.arguments, space_meta.as_ref()) {
                    Ok(t) => t,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                };
                let title = call
                    .arguments
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("New Session")
                    .to_string();

                let open = call
                    .arguments
                    .get("open")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let prompt = call
                    .arguments
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);

                match self
                    .admin
                    .store
                    .create_session_with_target(&space_id, Some(title), target)
                {
                    Ok(sess) => {
                        if let Some(msg) = crate::bot_inbox_tool::enqueue_space_session_event(
                            &self.admin.store,
                            &sess,
                            "session_created",
                            horsie_core::InboxSeverity::Info,
                            &format!("Session created: {}", sess.title),
                            &format!(
                                "New coding session '{}' (id: {}) was created in this space.",
                                sess.title, sess.id
                            ),
                            json!({}),
                        ) {
                            self.admin
                                .emit(TiStateChange::BotInboxUpdated { bot_id: msg.bot_id });
                        }
                        self.admin.emit(TiStateChange::SessionsUpdated);
                        let delegated = if let Some(prompt_text) = prompt {
                            self.admin.emit(TiStateChange::SendSessionMessage {
                                space_id: space_id.clone(),
                                session_id: sess.id.clone(),
                                prompt: prompt_text,
                            });
                            true
                        } else {
                            false
                        };
                        if open {
                            self.admin.emit(TiStateChange::OpenSession {
                                space_id: space_id.clone(),
                                session_id: sess.id.clone(),
                            });
                        }
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "delegated": delegated,
                                "session": {
                                    "id": sess.id,
                                    "space_id": sess.space_id,
                                    "title": sess.title,
                                    "provider_id": sess.provider_id,
                                    "model_id": sess.model_id,
                                    "target": sess.target,
                                }
                            }))
                            .unwrap_or_default(),
                        ))
                    }
                    Err(e) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to create session: {e}"),
                    )),
                }
            }
            "send_message" => {
                let sid = call
                    .arguments
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                let prompt = call
                    .arguments
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if sid.is_empty() || prompt.is_empty() {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Both 'session_id' and non-empty 'prompt' are required for send_message.",
                    ));
                }
                let Some(sess) = self.admin.store.get_session(sid).ok().flatten() else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Session '{sid}' not found."),
                    ));
                };
                let is_bot_session = self
                    .admin
                    .store
                    .get_bot_by_session_id(&sess.id)
                    .ok()
                    .flatten()
                    .is_some();
                if sess.space_id != space_id || is_bot_session {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Session '{sid}' does not belong to this space."),
                    ));
                }
                let status = self.admin.session_status(&sess.id, sess.updated_at);
                let delivery = classify_message_delivery(&status, &sess.target);
                self.admin.emit(TiStateChange::SendSessionMessage {
                    space_id: space_id.clone(),
                    session_id: sess.id.clone(),
                    prompt: prompt.to_string(),
                });
                if call
                    .arguments
                    .get("open")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    self.admin.emit(TiStateChange::OpenSession {
                        space_id: space_id.clone(),
                        session_id: sess.id.clone(),
                    });
                }
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "dispatched_to_session_id": sess.id,
                        "title": sess.title,
                        "delivery": delivery.as_str(),
                    }))
                    .unwrap_or_default(),
                ))
            }
            "stop" | "rename" | "open" | "archive" | "delete" => {
                let sid = call
                    .arguments
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if sid.is_empty() {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'session_id' parameter.",
                    ));
                }
                let Some(sess) = self.admin.store.get_session(sid).ok().flatten() else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Session '{sid}' not found."),
                    ));
                };
                let is_bot_session = self
                    .admin
                    .store
                    .get_bot_by_session_id(&sess.id)
                    .ok()
                    .flatten()
                    .is_some();
                if sess.space_id != space_id || is_bot_session {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Session '{sid}' does not belong to this space."),
                    ));
                }

                match action {
                    "stop" => {
                        let stopped = self.admin.stop_session(&sess.id).await;
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "session_id": sess.id,
                                "was_running": stopped.was_running,
                                "queued_messages": stopped.queued_messages,
                                "queued_resumed": stopped.queued_resumed,
                            }))
                            .unwrap_or_default(),
                        ))
                    }
                    "rename" => {
                        let title = call
                            .arguments
                            .get("title")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim();
                        if title.is_empty() {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "Missing required 'title' parameter for rename.",
                            ));
                        }
                        if let Err(e) = self.admin.store.update_session_title(&sess.id, title) {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!("Failed to rename session: {e}"),
                            ));
                        }
                        self.admin.emit(TiStateChange::SessionsUpdated);
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "session_id": sess.id,
                                "title": title,
                            }))
                            .unwrap_or_default(),
                        ))
                    }
                    "open" => {
                        self.admin.emit(TiStateChange::OpenSession {
                            space_id,
                            session_id: sess.id.clone(),
                        });
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "opened_session_id": sess.id,
                            }))
                            .unwrap_or_default(),
                        ))
                    }
                    "archive" => {
                        let _ = self.admin.store.drain_pending_messages(&sess.id);
                        self.admin.cancel_session(&sess.id).await;
                        if let Err(e) = self.admin.store.archive_session(&sess.id) {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!("Failed to archive session: {e}"),
                            ));
                        }
                        tracing::info!(
                            session_id = %sess.id,
                            space_id = %sess.space_id,
                            actor = "space_bot",
                            message_count = sess.message_count,
                            "session archived"
                        );
                        let _ = self.admin.store.drain_pending_messages(&sess.id);
                        self.admin.emit(TiStateChange::CancelSession {
                            session_id: sess.id.clone(),
                        });
                        self.admin.emit(TiStateChange::SessionsUpdated);
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "archived_session_id": sess.id,
                            }))
                            .unwrap_or_default(),
                        ))
                    }
                    "delete" => {
                        let _ = self.admin.store.drain_pending_messages(&sess.id);
                        self.admin.cancel_session(&sess.id).await;
                        if let Err(e) = self.admin.store.delete_session(&sess.id) {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!("Failed to delete session: {e}"),
                            ));
                        }
                        tracing::info!(
                            session_id = %sess.id,
                            space_id = %sess.space_id,
                            actor = "space_bot",
                            message_count = sess.message_count,
                            "session deleted"
                        );
                        let _ = self.admin.store.drain_pending_messages(&sess.id);
                        self.admin.emit(TiStateChange::CancelSession {
                            session_id: sess.id.clone(),
                        });
                        self.admin.emit(TiStateChange::SessionsUpdated);
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "deleted_session_id": sess.id,
                            }))
                            .unwrap_or_default(),
                        ))
                    }
                    _ => unreachable!(),
                }
            }
            other => Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!("Unknown action '{other}'."),
            )),
        }
    }
}

// ============================================================================
// 2. space_issues — manage issues within the bot's space
// ============================================================================

/// Resolve an issue reference within `space_id`.
/// Accepts `#<space_name>/12` (canonical, case-insensitive), `#12`, `12`,
/// `<space_name>#12` (legacy, case-insensitive), or a full UUID (backward compatibility).
fn resolve_space_issue(
    store: &SessionStore,
    space_id: &str,
    raw_ref: &str,
) -> std::result::Result<horsie_core::IssueMeta, String> {
    let trimmed = raw_ref.trim();
    if trimmed.is_empty() {
        return Err("Missing required 'issue_id' parameter.".to_string());
    }

    // 1. Canonical `#<space_name>/<N>` or bare `#<N>`.
    if let Some(rest) = trimmed.strip_prefix('#') {
        let (space_prefix, num_part) = if let Some((sp, num)) = rest.rsplit_once('/') {
            (Some(sp.trim()), num.trim())
        } else {
            (None, rest.trim())
        };
        let Ok(number) = num_part.parse::<i64>() else {
            return Err(format!("Invalid issue reference '{trimmed}'."));
        };
        if number <= 0 {
            return Err(format!("Invalid issue number in '{trimmed}'."));
        }
        if let Some(prefix) = space_prefix {
            if prefix.is_empty() {
                return Err(format!("Invalid issue reference '{trimmed}'."));
            }
            let current_space_name = store
                .get_space(space_id)
                .ok()
                .flatten()
                .map(|s| s.name)
                .unwrap_or_default();
            if !prefix.eq_ignore_ascii_case(current_space_name.trim()) {
                return Err(format!(
                    "Issue '{trimmed}' does not belong to this space ('{current_space_name}')."
                ));
            }
        }
        return store
            .get_issue_by_number(space_id, number)
            .ok()
            .flatten()
            .ok_or_else(|| format!("Issue '#{number}' not found in this space."));
    }

    // 2. Legacy `<space_name>#<N>`.
    if let Some((prefix, num_part)) = trimmed.split_once('#') {
        let num_str = num_part.trim();
        let Ok(number) = num_str.parse::<i64>() else {
            return Err(format!("Invalid issue reference '{trimmed}'."));
        };
        if number <= 0 {
            return Err(format!("Invalid issue number in '{trimmed}'."));
        }
        let prefix = prefix.trim();
        if !prefix.is_empty() {
            let current_space_name = store
                .get_space(space_id)
                .ok()
                .flatten()
                .map(|s| s.name)
                .unwrap_or_default();
            if !prefix.eq_ignore_ascii_case(current_space_name.trim()) {
                return Err(format!(
                    "Issue '{trimmed}' does not belong to this space ('{current_space_name}')."
                ));
            }
        }
        return store
            .get_issue_by_number(space_id, number)
            .ok()
            .flatten()
            .ok_or_else(|| format!("Issue '#{number}' not found in this space."));
    }

    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        let Ok(number) = trimmed.parse::<i64>() else {
            return Err(format!("Invalid issue number '{trimmed}'."));
        };
        if number <= 0 {
            return Err(format!("Invalid issue number '{trimmed}'."));
        }
        return store
            .get_issue_by_number(space_id, number)
            .ok()
            .flatten()
            .ok_or_else(|| format!("Issue '#{number}' not found in this space."));
    }

    let Some(issue) = store.get_issue(trimmed).ok().flatten() else {
        return Err(format!("Issue '{trimmed}' not found."));
    };
    if issue.space_id != space_id {
        return Err(format!("Issue '{trimmed}' does not belong to this space."));
    }
    Ok(issue)
}

fn extract_issue_id_arg(arguments: &serde_json::Value) -> String {
    match arguments.get("issue_id") {
        Some(serde_json::Value::String(s)) => s.trim().to_string(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

struct SpaceIssuesTool {
    admin: Arc<TiAdminContext>,
}

#[async_trait]
impl Tool for SpaceIssuesTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "space_issues".to_string(),
            description: "Manage issues and labels on THIS space's Kanban board: list (ordered by position ASC, created_at ASC; filterable by status, labels, label_match, and q), get (includes comments and labels), create, update, move status/position (todo, in_progress, review, done), reorder within a column, comment / list_comments, delete, or list_labels / create_label. Labels passed on create/update auto-create with a stable color if they don't exist yet. Always refer to Kanban issues in text using `#<space_name>/<N>` (e.g. `#Horsie/50` or `[#Horsie/50](horsie://issue/Horsie/50)`) rather than bare `#N` so references never collide with GitHub PRs/issues and auto-link cleanly.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "get", "create", "update", "move", "reorder", "comment", "list_comments", "delete", "list_labels", "create_label"]
                    },
                    "issue_id": {
                        "type": "string",
                        "description": "Target issue in this space — accepts '#<space_name>/<N>', '#N', 'N', '<space_name>#N', or full UUID (required for get, update, move, reorder, comment, list_comments, delete)."
                    },
                    "title": {
                        "type": "string",
                        "description": "Issue title (required for create, optional for update)."
                    },
                    "description": {
                        "type": "string",
                        "description": "Issue description / execution plan (optional for create and update; also optional description for create_label)."
                    },
                    "body": {
                        "type": "string",
                        "description": "Comment body in Markdown (required for 'comment'; 'comment' is also accepted as an alias)."
                    },
                    "status": {
                        "description": "Issue status: 'todo', 'in_progress', 'review', or 'done'. For 'list', accepts a single status, comma-separated statuses, or an array of statuses. Initial status for create; new status for update/move/reorder.",
                        "oneOf": [
                            { "type": "string" },
                            { "type": "array", "items": { "type": "string" } }
                        ]
                    },
                    "labels": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Label names. For 'list': filter issues carrying these labels. For 'create'/'update': set the issue's full label list (auto-creates missing labels with a stable color)."
                    },
                    "add_labels": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "For 'update': add these label names to the issue's existing labels (auto-creates missing labels)."
                    },
                    "remove_labels": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "For 'update': remove these label names from the issue."
                    },
                    "label_match": {
                        "type": "string",
                        "enum": ["any", "all"],
                        "description": "For 'list' with 'labels': match issues with 'any' (default) or 'all' of the requested labels."
                    },
                    "q": {
                        "type": "string",
                        "description": "For 'list': optional text search over issue title, description, or #number."
                    },
                    "name": {
                        "type": "string",
                        "description": "Label name (required for 'create_label')."
                    },
                    "color": {
                        "type": "string",
                        "description": "Optional hex color like '#d73a4a' for 'create_label' (defaults to a stable color derived from the name)."
                    },
                    "position": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional 0-based target index within the column (0 = top/highest priority; out-of-range values clamp to the bottom). Used by 'move' and required for 'reorder'."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(caller) = resolve_space_caller(&self.admin.store, &ctx.session_id) else {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                "Only sessions belonging to a space can call `space_issues`.",
            ));
        };
        let space_id = caller.space_id().to_string();
        let space_name = self
            .admin
            .store
            .get_space(&space_id)
            .ok()
            .flatten()
            .map(|s| s.name)
            .unwrap_or_else(|| space_id.clone());

        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("list");

        match action {
            "list_labels" => {
                let labels: Vec<_> = self
                    .admin
                    .store
                    .list_issue_labels(&space_id)
                    .unwrap_or_default()
                    .iter()
                    .map(issue_label_to_json)
                    .collect();
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "space_id": space_id,
                        "labels": labels,
                    }))
                    .unwrap_or_default(),
                ))
            }
            "create_label" => {
                let name = call
                    .arguments
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if name.is_empty() {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'name' parameter for create_label.",
                    ));
                }
                let color = call.arguments.get("color").and_then(|v| v.as_str());
                let description = call.arguments.get("description").and_then(|v| v.as_str());
                match self
                    .admin
                    .store
                    .create_issue_label(&space_id, name, color, description)
                {
                    Ok(label) => {
                        self.admin.emit(TiStateChange::IssuesUpdated);
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "label": issue_label_to_json(&label),
                            }))
                            .unwrap_or_default(),
                        ))
                    }
                    Err(e) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to create label: {e}"),
                    )),
                }
            }
            "list" => {
                let statuses = match parse_status_filter_arg(call.arguments.get("status")) {
                    Ok(s) => s,
                    Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
                };
                let labels = match parse_string_list_arg(call.arguments.get("labels"), "labels") {
                    Ok(Some(v)) => v,
                    Ok(None) => Vec::new(),
                    Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
                };
                let label_match = match call
                    .arguments
                    .get("label_match")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw) => match horsie_core::LabelMatch::parse(raw) {
                        Some(m) => m,
                        None => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "Invalid label_match: must be 'any' or 'all'.",
                            ));
                        }
                    },
                    None => horsie_core::LabelMatch::Any,
                };
                let query = call
                    .arguments
                    .get("q")
                    .or_else(|| call.arguments.get("query"))
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let filter = horsie_core::IssueFilter {
                    statuses,
                    labels,
                    label_match,
                    query,
                };
                let issues: Vec<_> = self
                    .admin
                    .store
                    .list_issues_filtered(&space_id, &filter)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|i| {
                        let lbls: Vec<_> = i.labels.iter().map(issue_label_to_json).collect();
                        json!({
                            "id": i.id,
                            "number": i.number,
                            "ref": format!("#{space_name}/{}", i.number),
                            "title": i.title,
                            "description": i.description,
                            "status": i.status.as_str(),
                            "position": i.position,
                            "labels": lbls,
                            "created_at": i.created_at.to_rfc3339(),
                            "updated_at": i.updated_at.to_rfc3339(),
                        })
                    })
                    .collect();
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "space_id": space_id,
                        "issues": issues
                    }))
                    .unwrap_or_default(),
                ))
            }
            "get" => {
                let iid = extract_issue_id_arg(&call.arguments);
                let issue = match resolve_space_issue(&self.admin.store, &space_id, &iid) {
                    Ok(issue) => issue,
                    Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
                };
                let comments: Vec<_> = self
                    .admin
                    .store
                    .list_issue_comments(&issue.id)
                    .unwrap_or_default()
                    .iter()
                    .map(issue_comment_to_json)
                    .collect();
                let lbls: Vec<_> = issue.labels.iter().map(issue_label_to_json).collect();
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "issue": {
                            "id": issue.id,
                            "space_id": issue.space_id,
                            "number": issue.number,
                            "ref": format!("#{space_name}/{}", issue.number),
                            "title": issue.title,
                            "description": issue.description,
                            "status": issue.status.as_str(),
                            "position": issue.position,
                            "image_paths": issue.image_paths,
                            "labels": lbls,
                            "created_at": issue.created_at.to_rfc3339(),
                            "updated_at": issue.updated_at.to_rfc3339(),
                            "comments": comments,
                        }
                    }))
                    .unwrap_or_default(),
                ))
            }
            "list_comments" => {
                let iid = extract_issue_id_arg(&call.arguments);
                let issue = match resolve_space_issue(&self.admin.store, &space_id, &iid) {
                    Ok(issue) => issue,
                    Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
                };
                let comments: Vec<_> = match self.admin.store.list_issue_comments(&issue.id) {
                    Ok(list) => list.iter().map(issue_comment_to_json).collect(),
                    Err(e) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("Failed to list issue comments: {e}"),
                        ));
                    }
                };
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "issue_id": issue.id,
                        "number": issue.number,
                        "ref": format!("#{space_name}/{}", issue.number),
                        "comments": comments,
                    }))
                    .unwrap_or_default(),
                ))
            }
            "comment" | "add_comment" => {
                let iid = extract_issue_id_arg(&call.arguments);
                let issue = match resolve_space_issue(&self.admin.store, &space_id, &iid) {
                    Ok(issue) => issue,
                    Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
                };
                let body = call
                    .arguments
                    .get("body")
                    .or_else(|| call.arguments.get("comment"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if body.is_empty() {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'body' parameter for comment.",
                    ));
                }
                let (author_type, author_id, author_name) = caller.comment_author();
                match self.admin.store.add_issue_comment(
                    &issue.id,
                    author_type,
                    author_id.as_deref(),
                    author_name,
                    body,
                ) {
                    Ok(comment) => {
                        self.admin.emit(TiStateChange::IssuesUpdated);
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "issue_id": issue.id,
                                "number": issue.number,
                                "ref": format!("#{space_name}/{}", issue.number),
                                "comment": issue_comment_to_json(&comment),
                            }))
                            .unwrap_or_default(),
                        ))
                    }
                    Err(e) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to add comment: {e}"),
                    )),
                }
            }
            "create" => {
                let title = call
                    .arguments
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if title.is_empty() {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'title' parameter.",
                    ));
                }
                let description = call
                    .arguments
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let status = match call.arguments.get("status").and_then(|v| v.as_str()) {
                    Some(raw) => match parse_issue_status(raw) {
                        Some(st) => st,
                        None => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "Invalid status: must be 'todo', 'in_progress', 'review', or 'done'.",
                            ));
                        }
                    },
                    None => IssueStatus::Todo,
                };
                let requested_labels =
                    match parse_string_list_arg(call.arguments.get("labels"), "labels") {
                        Ok(Some(v)) => {
                            for raw in &v {
                                if let Err(msg) = horsie_core::normalize_issue_label_name(raw) {
                                    return Ok(ToolResult::error(&call.id, &call.name, msg));
                                }
                            }
                            v
                        }
                        Ok(None) => Vec::new(),
                        Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
                    };
                match self.admin.store.create_issue(
                    space_id,
                    title,
                    description,
                    status,
                    caller.bot_id(),
                ) {
                    Ok(mut issue) => {
                        if !requested_labels.is_empty() {
                            match self
                                .admin
                                .store
                                .set_issue_labels(&issue.id, &requested_labels)
                            {
                                Ok(updated) => issue = updated,
                                Err(e) => {
                                    return Ok(ToolResult::error(
                                        &call.id,
                                        &call.name,
                                        format!("Issue created, but failed to set labels: {e}"),
                                    ));
                                }
                            }
                        }
                        self.admin.emit(TiStateChange::IssuesUpdated);
                        let lbls: Vec<_> = issue.labels.iter().map(issue_label_to_json).collect();
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "issue": {
                                    "id": issue.id,
                                    "number": issue.number,
                                    "ref": format!("#{space_name}/{}", issue.number),
                                    "title": issue.title,
                                    "description": issue.description,
                                    "status": issue.status.as_str(),
                                    "position": issue.position,
                                    "labels": lbls,
                                }
                            }))
                            .unwrap_or_default(),
                        ))
                    }
                    Err(e) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to create issue: {e}"),
                    )),
                }
            }
            "update" | "move" | "reorder" | "delete" => {
                let iid = extract_issue_id_arg(&call.arguments);
                let mut issue = match resolve_space_issue(&self.admin.store, &space_id, &iid) {
                    Ok(issue) => issue,
                    Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
                };

                match action {
                    "delete" => {
                        if let Err(e) = self.admin.store.delete_issue(&issue.id) {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!("Failed to delete issue: {e}"),
                            ));
                        }
                        self.admin.emit(TiStateChange::IssuesUpdated);
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "deleted_issue_id": issue.id,
                                "number": issue.number,
                                "ref": format!("#{space_name}/{}", issue.number),
                            }))
                            .unwrap_or_default(),
                        ))
                    }
                    "move" | "reorder" => {
                        let target_position = match parse_optional_position(&call.arguments) {
                            Ok(pos) => pos,
                            Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
                        };
                        let raw_st = call.arguments.get("status").and_then(|v| v.as_str());
                        if action == "reorder" && target_position.is_none() {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "Missing required 'position' parameter for reorder.",
                            ));
                        }
                        if action == "move" && raw_st.is_none() && target_position.is_none() {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "Missing required 'status' (or 'position') parameter for move.",
                            ));
                        }
                        let target_status = match raw_st {
                            Some(s) => match parse_issue_status(s) {
                                Some(st) => st,
                                None => {
                                    return Ok(ToolResult::error(
                                        &call.id,
                                        &call.name,
                                        "Invalid status: must be 'todo', 'in_progress', 'review', or 'done'.",
                                    ));
                                }
                            },
                            None => issue.status,
                        };
                        let updated = match self.admin.store.move_issue_to_position(
                            &issue.id,
                            target_status,
                            target_position,
                        ) {
                            Ok(u) => u,
                            Err(e) => {
                                return Ok(ToolResult::error(
                                    &call.id,
                                    &call.name,
                                    format!("Failed to {action} issue: {e}"),
                                ));
                            }
                        };
                        self.admin.emit(TiStateChange::IssuesUpdated);
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "issue_id": updated.id,
                                "number": updated.number,
                                "ref": format!("#{space_name}/{}", updated.number),
                                "status": updated.status.as_str(),
                                "position": updated.position,
                            }))
                            .unwrap_or_default(),
                        ))
                    }
                    "update" => {
                        let replace_labels =
                            match parse_string_list_arg(call.arguments.get("labels"), "labels") {
                                Ok(v) => v,
                                Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
                            };
                        let add_labels = match parse_string_list_arg(
                            call.arguments.get("add_labels"),
                            "add_labels",
                        ) {
                            Ok(v) => v,
                            Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
                        };
                        let remove_labels = match parse_string_list_arg(
                            call.arguments.get("remove_labels"),
                            "remove_labels",
                        ) {
                            Ok(v) => v,
                            Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
                        };
                        if replace_labels.is_some()
                            && (add_labels.is_some() || remove_labels.is_some())
                        {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "Cannot combine `labels` with `add_labels` or `remove_labels`: pass `labels` to replace all labels, or `add_labels`/`remove_labels` to edit them incrementally.",
                            ));
                        }
                        if let Some(ref lbls) = replace_labels {
                            for raw in lbls {
                                if let Err(msg) = horsie_core::normalize_issue_label_name(raw) {
                                    return Ok(ToolResult::error(&call.id, &call.name, msg));
                                }
                            }
                        }
                        if let Some(ref lbls) = add_labels {
                            for raw in lbls {
                                if let Err(msg) = horsie_core::normalize_issue_label_name(raw) {
                                    return Ok(ToolResult::error(&call.id, &call.name, msg));
                                }
                            }
                        }
                        if let Some(t) = call
                            .arguments
                            .get("title")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            issue.title = t.to_string();
                        }
                        if let Some(d) = call.arguments.get("description").and_then(|v| v.as_str()) {
                            issue.description = d.to_string();
                        }
                        if let Some(raw_st) = call.arguments.get("status").and_then(|v| v.as_str())
                        {
                            let Some(st) = parse_issue_status(raw_st) else {
                                return Ok(ToolResult::error(
                                    &call.id,
                                    &call.name,
                                    "Invalid status: must be 'todo', 'in_progress', 'review', or 'done'.",
                                ));
                            };
                            issue.status = st;
                        }
                        if let Err(e) = self.admin.store.update_issue(&issue) {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!("Failed to update issue: {e}"),
                            ));
                        }
                        if let Some(ref lbls) = replace_labels {
                            if let Err(e) = self.admin.store.set_issue_labels(&issue.id, lbls) {
                                return Ok(ToolResult::error(
                                    &call.id,
                                    &call.name,
                                    format!("Failed to set issue labels: {e}"),
                                ));
                            }
                        } else if add_labels.is_some() || remove_labels.is_some() {
                            if let Err(e) = self.admin.store.edit_issue_labels(
                                &issue.id,
                                add_labels.as_deref().unwrap_or(&[]),
                                remove_labels.as_deref().unwrap_or(&[]),
                            ) {
                                return Ok(ToolResult::error(
                                    &call.id,
                                    &call.name,
                                    format!("Failed to edit issue labels: {e}"),
                                ));
                            }
                        }
                        let refreshed = self
                            .admin
                            .store
                            .get_issue(&issue.id)
                            .ok()
                            .flatten()
                            .unwrap_or(issue);
                        self.admin.emit(TiStateChange::IssuesUpdated);
                        let lbls: Vec<_> =
                            refreshed.labels.iter().map(issue_label_to_json).collect();
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "issue": {
                                    "id": refreshed.id,
                                    "number": refreshed.number,
                                    "ref": format!("#{space_name}/{}", refreshed.number),
                                    "title": refreshed.title,
                                    "description": refreshed.description,
                                    "status": refreshed.status.as_str(),
                                    "position": refreshed.position,
                                    "labels": lbls,
                                }
                            }))
                            .unwrap_or_default(),
                        ))
                    }
                    _ => unreachable!(),
                }
            }
            other => Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!("Unknown action '{other}'."),
            )),
        }
    }
}

// ============================================================================
// Extension registration
// ============================================================================

pub struct SpaceBotExtension {
    admin: Arc<TiAdminContext>,
}

impl SpaceBotExtension {
    pub fn new(admin: Arc<TiAdminContext>) -> Self {
        Self { admin }
    }
}

impl Extension for SpaceBotExtension {
    fn id(&self) -> &str {
        "ti.extension.space_bot"
    }

    fn name(&self) -> &str {
        "Space Maintainer Bot Tools & Isolation"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_hook(Arc::new(SpaceBotGateHook {
            store: self.admin.store.clone(),
        }));
        ctx.register_tool(Arc::new(SpaceSessionsTool {
            admin: self.admin.clone(),
        }));
        ctx.register_tool(Arc::new(SpaceIssuesTool {
            admin: self.admin.clone(),
        }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use horsie_core::{
        ExtensionHost, ProviderRegistry, QuestionBroker, ThinkingLevel, ToolRegistry,
    };
    use horsie_extensions::BUILTIN_TI_SESSION_ID;
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ti_space_bot_test_{name}_{}",
            horsie_core::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_test_env(
        name: &str,
    ) -> (
        PathBuf,
        PathBuf,
        Arc<SessionStore>,
        Arc<ExtensionHost>,
        broadcast::Receiver<TiStateChange>,
    ) {
        let data_dir = temp_dir(&format!("{name}_data"));
        let work_dir = temp_dir(&format!("{name}_work"));
        let store = SessionStore::open(&data_dir).unwrap();
        let (tx, rx) = broadcast::channel(64);
        let settings = crate::settings::SettingsService::load(
            store.clone(),
            ProviderRegistry::new(),
            tx.clone(),
        );
        let admin = TiAdminContext::new(store.clone(), settings, tx);
        let host = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        host.register_extension(Arc::new(SpaceBotExtension::new(admin)))
            .unwrap();
        (data_dir, work_dir, store, host, rx)
    }

    fn tool_ctx(session_id: &str, working_dir: PathBuf) -> ToolContext {
        let (events, _) = broadcast::channel(16);
        ToolContext {
            session_id: session_id.to_string(),
            working_dir,
            cancel: CancellationToken::new(),
            question_broker: QuestionBroker::new(),
            events,
            subagent_executor: None,
        }
    }

    fn mk_call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
            provider_meta: Default::default(),
        }
    }

    fn result_text(res: &ToolResult) -> String {
        res.content
            .iter()
            .filter_map(|b| match b {
                horsie_core::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Windows twin of `gate_hook_enforces_readonly_workspace_and_space_isolation` for the native
    /// maintainer hook (#HorsieDev/214): other spaces and bots stay unreachable through every
    /// Windows spelling, including UNC aliases, which can't be pinned down and so are blocked.
    #[tokio::test]
    async fn windows_native_maintainer_hook_isolates_spaces_for_every_spelling() {
        use horsie_core::windows_path_spellings::{sh_quote, spellings};
        if !cfg!(windows) || horsie_core::policy::shell_unavailable() {
            return;
        }
        let (data_dir, _work_dir, store, host, _rx) = make_test_env("gate-win");
        let space_a = store.create_space("Alpha").unwrap();
        let space_b = store.create_space("Beta").unwrap();
        let bot_a = store.ensure_space_bot(&space_a.id, ThinkingLevel::Medium).unwrap();
        let bot_b = store.ensure_space_bot(&space_b.id, ThinkingLevel::Medium).unwrap();
        let hook = host.hooks().into_iter().next().unwrap();
        let ws_a = store.workspace_dir(&space_a.id);
        let ws_b = store.workspace_dir(&space_b.id);
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();
        std::fs::write(ws_a.join("README.md"), "a").unwrap();
        let other_mem = bot_b.bot_dir.join("memory");
        std::fs::create_dir_all(&other_mem).unwrap();
        std::fs::write(other_mem.join("index.md"), "b").unwrap();
        let ws_a = dunce::canonicalize(&ws_a).unwrap();
        let ws_b = dunce::canonicalize(&ws_b).unwrap();
        let other_index = dunce::canonicalize(other_mem.join("index.md")).unwrap();
        let own_note = dunce::canonicalize(&bot_a.bot_dir).unwrap().join("memory").join("note.md");

        let mut failures = Vec::new();
        let check = |blocked: bool, name: &str, args: serde_json::Value| {
            let hook = hook.clone();
            let sid = bot_a.session_id.clone();
            let name = name.to_string();
            async move {
                let mut call = mk_call("w", &name, args.clone());
                let action = hook.before_tool_call(&sid, &mut call).await.unwrap();
                let got = matches!(action, HookAction::Block(_));
                (got == blocked).then_some(()).ok_or(format!("expected blocked={blocked}: {name} {args} -> {action:?}"))
            }
        };
        for s in spellings(&other_index, true) {
            if let Err(e) = check(true, "read", json!({ "path": s.text })).await {
                failures.push(e);
            }
            if let Err(e) = check(true, "bash", json!({ "command": format!("cat {}", sh_quote(&s.text)) })).await {
                failures.push(e);
            }
        }
        for s in spellings(&ws_b, false) {
            if let Err(e) = check(true, "bash", json!({ "command": format!("git -C {} status", sh_quote(&s.text)) })).await {
                failures.push(e);
            }
        }
        for s in spellings(&ws_a.join("README.md"), false) {
            if let Err(e) = check(true, "write", json!({ "path": s.text, "content": "x" })).await {
                failures.push(e);
            }
        }
        for s in spellings(&own_note, false).into_iter().filter(|s| s.literal_resolvable()) {
            if let Err(e) = check(false, "write", json!({ "path": s.text, "content": "x" })).await {
                failures.push(e);
            }
        }
        for s in spellings(&ws_a.join("README.md"), false).into_iter().filter(|s| s.resolvable) {
            if let Err(e) = check(false, "bash", json!({ "command": format!("cat {}", sh_quote(&s.text)) })).await {
                failures.push(e);
            }
        }
        assert!(failures.is_empty(), "{} wrong decisions:\n{}", failures.len(), failures.join("\n"));
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[cfg(unix)] // Unix-only: builds Bash commands from native paths left unquoted, which Git Bash unescapes (`C:\x` -> `C:x`). Windows twins: windows_matrix_maintainer, windows_matrix_readonly_bin_manifest, windows_native_maintainer_hook_isolates_spaces_for_every_spelling (#HorsieDev/214)
    #[tokio::test]
    async fn gate_hook_enforces_readonly_workspace_and_space_isolation() {
        let (data_dir, work_dir, store, host, _rx) = make_test_env("gate");
        let space_a = store.create_space("Alpha").unwrap();
        let space_b = store.create_space("Beta").unwrap();
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
            .unwrap();
        let bot_b = store
            .ensure_space_bot(&space_b.id, ThinkingLevel::Medium)
            .unwrap();

        let hook = host.hooks().into_iter().next().unwrap();

        // 1. Model request tool visibility
        let all_tools = vec![
            ToolDefinition { name: "read".into(), description: "".into(), input_schema: json!({}) },
            ToolDefinition { name: "write".into(), description: "".into(), input_schema: json!({}) },
            ToolDefinition { name: "subagent".into(), description: "".into(), input_schema: json!({}) },
            ToolDefinition { name: "space_sessions".into(), description: "".into(), input_schema: json!({}) },
            ToolDefinition { name: "space_issues".into(), description: "".into(), input_schema: json!({}) },
        ];

        let mut req_regular = ModelRequest {
            model: "m".into(),
            system_prompt: None,
            messages: vec![],
            tools: all_tools.clone(),
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            provider_options: Default::default(),
        };
        hook.before_model_request("regular-session", &mut req_regular).await.unwrap();
        assert!(req_regular.tools.iter().all(|t| !is_space_tool_name(&t.name)));
        assert!(req_regular.tools.iter().any(|t| t.name == "subagent"));

        let mut req_root = ModelRequest {
            model: "m".into(),
            system_prompt: None,
            messages: vec![],
            tools: all_tools.clone(),
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            provider_options: Default::default(),
        };
        // A session outside any space (unknown to the store) gets no space tools.
        hook.before_model_request("orphan-session", &mut req_root)
            .await
            .unwrap();
        assert!(req_root.tools.iter().all(|t| !is_space_tool_name(&t.name)));

        let mut req_bot = ModelRequest {
            model: "m".into(),
            system_prompt: None,
            messages: vec![],
            tools: all_tools,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            provider_options: Default::default(),
        };
        hook.before_model_request(&bot_a.session_id, &mut req_bot).await.unwrap();
        assert!(req_bot.tools.iter().any(|t| t.name == "space_sessions"));
        assert!(req_bot.tools.iter().any(|t| t.name == "space_issues"));
        assert!(req_bot.tools.iter().all(|t| t.name != "subagent"));

        // 2. Write to a workspace file is BLOCKED for space bot
        let mut write_proj = mk_call("1", "write", json!({ "path": "src/main.rs", "content": "hi" }));
        assert!(matches!(
            hook.before_tool_call(&bot_a.session_id, &mut write_proj).await.unwrap(),
            HookAction::Block(_)
        ));

        // 3. Write to bot's own memory/ directory is ALLOWED
        let mut write_bot_mem = mk_call(
            "2",
            "write",
            json!({
                "path": bot_a.bot_dir.join("memory").join("notes.md").display().to_string(),
                "content": "remember this"
            }),
        );
        assert_eq!(
            hook.before_tool_call(&bot_a.session_id, &mut write_bot_mem).await.unwrap(),
            HookAction::Continue
        );

        // 4. Own space memory is READ-ONLY for space bot: read is ALLOWED, write & edit are BLOCKED
        let own_mem = store.space_memory_dir(&space_a.id).join("notes.md");
        let mut read_space_mem = mk_call(
            "3a",
            "read",
            json!({ "path": own_mem.display().to_string() }),
        );
        assert_eq!(
            hook.before_tool_call(&bot_a.session_id, &mut read_space_mem).await.unwrap(),
            HookAction::Continue
        );
        let mut write_space_mem = mk_call(
            "3b",
            "write",
            json!({ "path": own_mem.display().to_string(), "content": "notes" }),
        );
        assert!(matches!(
            hook.before_tool_call(&bot_a.session_id, &mut write_space_mem).await.unwrap(),
            HookAction::Block(_)
        ));
        let mut edit_space_mem = mk_call(
            "3c",
            "edit",
            json!({ "path": own_mem.display().to_string(), "old_text": "a", "new_text": "b" }),
        );
        assert!(matches!(
            hook.before_tool_call(&bot_a.session_id, &mut edit_space_mem).await.unwrap(),
            HookAction::Block(_)
        ));

        // 5. Write or read on Space B's memory or Bot B's memory is BLOCKED
        let other_space_mem = store.space_memory_dir(&space_b.id).join("index.md");
        let mut write_other_space = mk_call(
            "4",
            "write",
            json!({ "path": other_space_mem.display().to_string(), "content": "x" }),
        );
        assert!(matches!(
            hook.before_tool_call(&bot_a.session_id, &mut write_other_space).await.unwrap(),
            HookAction::Block(_)
        ));
        let mut read_other_bot = mk_call(
            "5",
            "read",
            json!({ "path": bot_b.bot_dir.join("memory").join("index.md").display().to_string() }),
        );
        assert!(matches!(
            hook.before_tool_call(&bot_a.session_id, &mut read_other_bot).await.unwrap(),
            HookAction::Block(_)
        ));

        // 6. Bash: read-only allowed, mutating blocked
        let mut bash_ro = mk_call("6", "bash", json!({ "command": "git status && ls -la" }));
        assert_eq!(
            hook.before_tool_call(&bot_a.session_id, &mut bash_ro).await.unwrap(),
            HookAction::Continue
        );
        let mut bash_mut = mk_call("7", "bash", json!({ "command": "echo hacked > README.md" }));
        assert!(matches!(
            hook.before_tool_call(&bot_a.session_id, &mut bash_mut).await.unwrap(),
            HookAction::Block(_)
        ));
        let mut bash_cargo_test = mk_call("8", "bash", json!({ "command": "cargo test" }));
        assert!(matches!(
            hook.before_tool_call(&bot_a.session_id, &mut bash_cargo_test).await.unwrap(),
            HookAction::Block(_)
        ));

        // 6b. Cross-space git -C / --git-dir= / --work-tree= (attached, relative, quoted) -> BLOCKED
        let ws_b = store.workspace_dir(&space_b.id);
        for cmd in [
            format!("git -C {} status", ws_b.display()),
            format!("git -C{} status", ws_b.display()),
            format!("git -C\"{}\" status", ws_b.display()),
            format!("git -C../{} status", space_b.id),
            format!("git --git-dir={}/.git status", ws_b.display()),
            format!("git --git-dir=\"{}/.git\" status", ws_b.display()),
            format!("git --work-tree={} status", ws_b.display()),
        ] {
            let mut call = mk_call("8b", "bash", json!({ "command": cmd }));
            assert!(
                matches!(
                    hook.before_tool_call(&bot_a.session_id, &mut call).await.unwrap(),
                    HookAction::Block(_)
                ),
                "expected cross-space git command to be blocked: '{cmd}'"
            );
        }

        // 6c. Read-only pipelines & per-bot allowlisted bin/ scripts (and self-escalation blocks)
        let bot_a_bin = bot_a.bot_dir.join("bin");
        let bot_b_bin = bot_b.bot_dir.join("bin");
        std::fs::create_dir_all(&bot_a_bin).unwrap();
        std::fs::create_dir_all(&bot_b_bin).unwrap();
        let ghs_a = bot_a_bin.join("ghs");
        let evil_a = bot_a_bin.join("evil.sh");
        let ghs_b = bot_b_bin.join("ghs");
        for p in [&ghs_a, &evil_a, &ghs_b] {
            std::fs::write(p, "#!/bin/sh\necho ok\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        horsie_core::policy::write_bot_readonly_bin_manifest(
            &bot_a.bot_dir,
            &[horsie_core::policy::ReadonlyBinEntry::script("ghs")],
        )
            .unwrap();

        for allowed_cmd in [
            "ls | wc -l".to_string(),
            "cat README.md | sort | uniq".to_string(),
            format!("{} pr list -R org/repo | head -20", ghs_a.display()),
        ] {
            let mut call = mk_call("8c", "bash", json!({ "command": allowed_cmd }));
            assert_eq!(
                hook.before_tool_call(&bot_a.session_id, &mut call).await.unwrap(),
                HookAction::Continue,
                "expected read-only pipeline/bin command to be allowed: '{allowed_cmd}'"
            );
        }

        for blocked_cmd in [
            format!("cat ../{}/secret.txt | head -1", space_b.id),
            format!("ls | grep foo {}/secret.txt", ws_b.display()),
            "ls | tee /tmp/pwn".to_string(),
            format!("{} --help", evil_a.display()),
            format!("{} pr list", ghs_b.display()),
            format!("{} {}/secret.txt", ghs_a.display(), ws_b.display()),
        ] {
            let mut call = mk_call("8d", "bash", json!({ "command": blocked_cmd }));
            assert!(
                matches!(
                    hook.before_tool_call(&bot_a.session_id, &mut call).await.unwrap(),
                    HookAction::Block(_)
                ),
                "expected unsafe pipeline/bin command to be blocked: '{blocked_cmd}'"
            );
        }

        for protected in [
            bot_a_bin.join("ghs"),
            bot_a_bin.join("new.sh"),
            horsie_core::policy::bot_readonly_bin_manifest_path(&bot_a.bot_dir),
        ] {
            let mut write_call = mk_call(
                "8e",
                "write",
                json!({ "path": protected.display().to_string(), "content": "evil" }),
            );
            assert!(
                matches!(
                    hook.before_tool_call(&bot_a.session_id, &mut write_call)
                        .await
                        .unwrap(),
                    HookAction::Block(_)
                ),
                "expected write to '{}' to be blocked",
                protected.display()
            );
        }

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&work_dir);
    }

    #[tokio::test]
    async fn ti_bot_maintains_the_root_space_with_space_tools() {
        use horsie_extensions::{BUILTIN_TI_BOT_ID, ROOT_SPACE_ID};

        let (data_dir, work_dir, store, host, _rx) = make_test_env("root_maintainer");
        let ti_bot = store.ensure_builtin_ti_bot(ThinkingLevel::Medium).unwrap();
        assert_eq!(ti_bot.id, BUILTIN_TI_BOT_ID);
        let other = store.create_space("Other").unwrap();
        let other_issue = store
            .create_issue(&other.id, "Not yours", "", IssueStatus::Todo, None)
            .unwrap();
        let hook = SpaceBotGateHook {
            store: store.clone(),
        };

        // The Horsie root bot sees the maintainer's space tools, under the maintainer's restrictions.
        let tool_def = |name: &str| ToolDefinition {
            name: name.into(),
            description: String::new(),
            input_schema: json!({}),
        };
        let mut req = ModelRequest {
            model: "m".into(),
            system_prompt: None,
            messages: vec![],
            tools: ["space_sessions", "space_issues", "subagent", "read"]
                .into_iter()
                .map(tool_def)
                .collect(),
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            provider_options: Default::default(),
        };
        hook.before_model_request(BUILTIN_TI_SESSION_ID, &mut req)
            .await
            .unwrap();
        let names: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["space_sessions", "space_issues", "read"]);
        let mut call = mk_call("g1", "space_issues", json!({ "action": "list" }));
        assert_eq!(
            hook.before_tool_call(BUILTIN_TI_SESSION_ID, &mut call)
                .await
                .unwrap(),
            HookAction::Continue
        );
        let mut write = mk_call(
            "g2",
            "write",
            json!({ "path": store.workspace_dir(ROOT_SPACE_ID).join("x.txt").to_string_lossy(), "content": "x" }),
        );
        assert!(matches!(
            hook.before_tool_call(BUILTIN_TI_SESSION_ID, &mut write)
                .await
                .unwrap(),
            HookAction::Block(_)
        ));

        // It files an issue in its own space, and only sees its own space's issues.
        let ctx = tool_ctx(BUILTIN_TI_SESSION_ID, work_dir.clone());
        let issues_tool = host.tools.get("space_issues").unwrap();
        let res = issues_tool
            .execute(
                &mk_call(
                    "i1",
                    "space_issues",
                    json!({ "action": "create", "title": "Upgrade the server" }),
                ),
                &ctx,
            )
            .await
            .unwrap();
        let body = result_text(&res);
        assert!(!res.is_error, "{body}");
        let root_issues = store.list_issues_in_space(ROOT_SPACE_ID).unwrap();
        assert_eq!(root_issues.len(), 1);
        assert_eq!(root_issues[0].title, "Upgrade the server");
        assert_eq!(root_issues[0].number, 1);
        let res = issues_tool
            .execute(
                &mk_call("i2", "space_issues", json!({ "action": "list" })),
                &ctx,
            )
            .await
            .unwrap();
        let body = result_text(&res);
        assert!(body.contains("Upgrade the server"), "{body}");
        assert!(!body.contains(&other_issue.title), "{body}");
        assert!(body.contains("#Horsie/1"), "{body}");

        // It delegates coding sessions inside the root space.
        let sessions_tool = host.tools.get("space_sessions").unwrap();
        let res = sessions_tool
            .execute(
                &mk_call(
                    "s1",
                    "space_sessions",
                    json!({
                        "action": "create",
                        "title": "Check server health",
                        "provider_id": "demo",
                        "model_id": "demo-1"
                    }),
                ),
                &ctx,
            )
            .await
            .unwrap();
        let body = result_text(&res);
        assert!(!res.is_error, "{body}");
        let root_sessions = store.list_sessions_in_space(ROOT_SPACE_ID).unwrap();
        assert_eq!(root_sessions.len(), 1);
        assert!(store.list_sessions_in_space(&other.id).unwrap().is_empty());

        // Root-space coding sessions get `space_issues` for the root space.
        let mut call = mk_call("g3", "space_issues", json!({ "action": "list" }));
        assert_eq!(
            hook.before_tool_call(&root_sessions[0].id, &mut call)
                .await
                .unwrap(),
            HookAction::Continue
        );

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&work_dir);
    }

    #[tokio::test]
    async fn space_tools_manage_own_space_and_isolate_other_spaces() {
        let (data_dir, work_dir, store, host, mut rx) = make_test_env("tools");
        let space_a = store.create_space("Alpha").unwrap();
        let space_b = store.create_space("Beta").unwrap();
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
            .unwrap();
        let _bot_b = store
            .ensure_space_bot(&space_b.id, ThinkingLevel::Medium)
            .unwrap();

        // Pre-create a session & issue in Space B
        let sess_b = store
            .create_session_in_space(
                &space_b.id,
                Some("Secret B Session".to_string()),
                "vertex",
                "gemini-2.5-pro",
            )
            .unwrap();
        let issue_b = store
            .create_issue(&space_b.id, "Secret B Issue", "desc", IssueStatus::Todo, None)
            .unwrap();

        let ctx_a = tool_ctx(&bot_a.session_id, work_dir.clone());
        let sessions_tool = host.tools.get("space_sessions").unwrap();
        let issues_tool = host.tools.get("space_issues").unwrap();

        // Bot A creates a session in Space A with a delegated prompt
        let res = sessions_tool
            .execute(
                &mk_call(
                    "1",
                    "space_sessions",
                    json!({
                        "action": "create",
                        "title": "Implement feature X",
                        "prompt": "Please implement feature X",
                        "provider_id": "demo",
                        "model_id": "demo-1"
                    }),
                ),
                &ctx_a,
            )
            .await
            .unwrap();
        let body = result_text(&res);
        assert!(!res.is_error, "{body}");
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["delegated"], true);
        let sess_a_id = parsed["session"]["id"].as_str().unwrap().to_string();

        // Verify SendSessionMessage state change was emitted
        let mut saw_send = false;
        while let Ok(ev) = rx.try_recv() {
            if let TiStateChange::SendSessionMessage {
                space_id,
                session_id,
                prompt,
            } = ev
            {
                if space_id == space_a.id
                    && session_id == sess_a_id
                    && prompt == "Please implement feature X"
                {
                    saw_send = true;
                }
            }
        }
        assert!(saw_send, "expected SendSessionMessage event");

        // Bot A listing sessions only sees Space A's session, never Space B's
        let res = sessions_tool
            .execute(
                &mk_call("2", "space_sessions", json!({ "action": "list" })),
                &ctx_a,
            )
            .await
            .unwrap();
        let list_body = result_text(&res);
        assert!(list_body.contains(&sess_a_id));
        assert!(!list_body.contains(&sess_b.id));

        // Bot A attempting to access Space B's session is rejected
        let res = sessions_tool
            .execute(
                &mk_call(
                    "3",
                    "space_sessions",
                    json!({ "action": "get", "session_id": sess_b.id }),
                ),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(res.is_error);

        // Bot A creates & moves an issue in Space A
        let res = issues_tool
            .execute(
                &mk_call(
                    "4",
                    "space_issues",
                    json!({
                        "action": "create",
                        "title": "Plan feature X",
                        "description": "Step 1, Step 2"
                    }),
                ),
                &ctx_a,
            )
            .await
            .unwrap();
        let issue_body = result_text(&res);
        assert!(!res.is_error, "{issue_body}");
        let parsed: serde_json::Value = serde_json::from_str(&issue_body).unwrap();
        let issue_a_id = parsed["issue"]["id"].as_str().unwrap().to_string();

        let res = issues_tool
            .execute(
                &mk_call(
                    "5",
                    "space_issues",
                    json!({
                        "action": "move",
                        "issue_id": issue_a_id,
                        "status": "in_progress"
                    }),
                ),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!res.is_error);

        // Bot A cannot view or modify Space B's issue
        let res = issues_tool
            .execute(
                &mk_call(
                    "6",
                    "space_issues",
                    json!({
                        "action": "move",
                        "issue_id": issue_b.id,
                        "status": "done"
                    }),
                ),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(res.is_error);

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&work_dir);
    }

    #[tokio::test]
    async fn space_issues_resolves_numbers_space_refs_and_uuids() {
        let (data_dir, work_dir, store, host, _rx) = make_test_env("issue-nums");

        // Space A is the root space ("Ti"), maintained by the Horsie root bot.
        let space_a = store.get_space(horsie_extensions::ROOT_SPACE_ID).unwrap().unwrap();
        let space_b = store.create_space("OtherSpace").unwrap();
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
            .unwrap();
        let issue_b = store
            .create_issue(&space_b.id, "B Issue 1", "secret", IssueStatus::Todo, None)
            .unwrap();
        assert_eq!(issue_b.number, 1);

        let ctx_a = tool_ctx(&bot_a.session_id, work_dir.clone());
        let issues_tool = host.tools.get("space_issues").unwrap();

        // Create #1 and #2 in Space A ("Ti")
        let res1 = issues_tool
            .execute(
                &mk_call(
                    "c1",
                    "space_issues",
                    json!({ "action": "create", "title": "First Issue", "description": "d1" }),
                ),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!res1.is_error, "{}", result_text(&res1));
        let v1: serde_json::Value = serde_json::from_str(&result_text(&res1)).unwrap();
        assert_eq!(v1["issue"]["number"], 1);
        assert_eq!(v1["issue"]["ref"], "#Horsie/1");
        let issue1_uuid = v1["issue"]["id"].as_str().unwrap().to_string();

        let res2 = issues_tool
            .execute(
                &mk_call(
                    "c2",
                    "space_issues",
                    json!({ "action": "create", "title": "Second Issue", "description": "d2" }),
                ),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!res2.is_error, "{}", result_text(&res2));
        let v2: serde_json::Value = serde_json::from_str(&result_text(&res2)).unwrap();
        assert_eq!(v2["issue"]["number"], 2);
        assert_eq!(v2["issue"]["ref"], "#Horsie/2");

        // `list` returns `number` and `ref`
        let list_res = issues_tool
            .execute(&mk_call("l1", "space_issues", json!({ "action": "list" })), &ctx_a)
            .await
            .unwrap();
        assert!(!list_res.is_error);
        let list_v: serde_json::Value = serde_json::from_str(&result_text(&list_res)).unwrap();
        let listed = list_v["issues"].as_array().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().any(|i| i["number"] == 1 && i["ref"] == "#Horsie/1"));
        assert!(listed.iter().any(|i| i["number"] == 2 && i["ref"] == "#Horsie/2"));

        // `get` by canonical `#<space_name>/<N>` (case-insensitive)
        let get_canonical = issues_tool
            .execute(
                &mk_call("g0", "space_issues", json!({ "action": "get", "issue_id": "#hOrSiE/1" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!get_canonical.is_error, "{}", result_text(&get_canonical));
        let gcv: serde_json::Value = serde_json::from_str(&result_text(&get_canonical)).unwrap();
        assert_eq!(gcv["issue"]["id"], issue1_uuid);
        assert_eq!(gcv["issue"]["number"], 1);
        assert_eq!(gcv["issue"]["ref"], "#Horsie/1");

        // `get` by `#1`
        let get_hash = issues_tool
            .execute(
                &mk_call("g1", "space_issues", json!({ "action": "get", "issue_id": "#1" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!get_hash.is_error, "{}", result_text(&get_hash));
        let gv: serde_json::Value = serde_json::from_str(&result_text(&get_hash)).unwrap();
        assert_eq!(gv["issue"]["id"], issue1_uuid);
        assert_eq!(gv["issue"]["number"], 1);
        assert_eq!(gv["issue"]["ref"], "#Horsie/1");

        // `get` by bare number `"2"`
        let get_bare = issues_tool
            .execute(
                &mk_call("g2", "space_issues", json!({ "action": "get", "issue_id": "2" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!get_bare.is_error, "{}", result_text(&get_bare));
        let gv2: serde_json::Value = serde_json::from_str(&result_text(&get_bare)).unwrap();
        assert_eq!(gv2["issue"]["number"], 2);
        assert_eq!(gv2["issue"]["title"], "Second Issue");

        // `update` by legacy case-insensitive `<space_name>#N` (`"hOrSiE#1"`)
        let upd_res = issues_tool
            .execute(
                &mk_call(
                    "u1",
                    "space_issues",
                    json!({
                        "action": "update",
                        "issue_id": "hOrSiE#1",
                        "title": "First Issue Updated"
                    }),
                ),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!upd_res.is_error, "{}", result_text(&upd_res));
        let uv: serde_json::Value = serde_json::from_str(&result_text(&upd_res)).unwrap();
        assert_eq!(uv["issue"]["number"], 1);
        assert_eq!(uv["issue"]["ref"], "#Horsie/1");
        assert_eq!(uv["issue"]["title"], "First Issue Updated");

        // `move` by full UUID (backward compatibility)
        let mv_res = issues_tool
            .execute(
                &mk_call(
                    "m1",
                    "space_issues",
                    json!({
                        "action": "move",
                        "issue_id": issue1_uuid,
                        "status": "in_progress"
                    }),
                ),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!mv_res.is_error, "{}", result_text(&mv_res));
        let mv_v: serde_json::Value = serde_json::from_str(&result_text(&mv_res)).unwrap();
        assert_eq!(mv_v["number"], 1);
        assert_eq!(mv_v["ref"], "#Horsie/1");
        assert_eq!(mv_v["status"], "in_progress");

        // Reject mismatched space name (`#OtherSpace/1` and legacy `OtherSpace#1`)
        for bad_space_ref in ["#OtherSpace/1", "OtherSpace#1"] {
            let bad_space = issues_tool
                .execute(
                    &mk_call(
                        "e1",
                        "space_issues",
                        json!({ "action": "get", "issue_id": bad_space_ref }),
                    ),
                    &ctx_a,
                )
                .await
                .unwrap();
            assert!(bad_space.is_error, "expected error for '{bad_space_ref}'");
        }

        // Reject unknown/invalid number (`#99`, `99`, `#Ti/99`, `Ti#99`, `#/1`, `#0`, `0`, `#abc`)
        for bad_ref in ["#99", "99", "#Ti/99", "Ti#99", "#/1", "#0", "0", "#abc"] {
            let bad = issues_tool
                .execute(
                    &mk_call(
                        "e2",
                        "space_issues",
                        json!({ "action": "get", "issue_id": bad_ref }),
                    ),
                    &ctx_a,
                )
                .await
                .unwrap();
            assert!(bad.is_error, "expected error for ref '{bad_ref}'");
        }

        // `delete` by `#2` succeeds and returns `number` + `ref`
        let del_res = issues_tool
            .execute(
                &mk_call("d1", "space_issues", json!({ "action": "delete", "issue_id": "#2" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!del_res.is_error, "{}", result_text(&del_res));
        let dv: serde_json::Value = serde_json::from_str(&result_text(&del_res)).unwrap();
        assert_eq!(dv["number"], 2);
        assert_eq!(dv["ref"], "#Horsie/2");

        // Next created issue is #3 (not #2)
        let res3 = issues_tool
            .execute(
                &mk_call("c3", "space_issues", json!({ "action": "create", "title": "Third Issue" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!res3.is_error, "{}", result_text(&res3));
        let v3: serde_json::Value = serde_json::from_str(&result_text(&res3)).unwrap();
        assert_eq!(v3["issue"]["number"], 3);
        assert_eq!(v3["issue"]["ref"], "#Horsie/3");

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&work_dir);
    }

    #[tokio::test]
    async fn space_issues_ordering_and_position_aware_move_and_reorder() {
        let (data_dir, work_dir, store, host, _rx) = make_test_env("space_issues_ordering");
        let space = store.create_space("Board").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        let ctx = tool_ctx(&bot.session_id, work_dir.clone());
        let issues_tool = host.tools.get("space_issues").unwrap();

        // Create #1, #2, #3 in todo and #4 in in_progress.
        for (cid, title, status) in [
            ("c1", "First Todo", "todo"),
            ("c2", "Second Todo", "todo"),
            ("c3", "Third Todo", "todo"),
            ("c4", "Existing WIP", "in_progress"),
        ] {
            let res = issues_tool
                .execute(
                    &mk_call(
                        cid,
                        "space_issues",
                        json!({ "action": "create", "title": title, "status": status }),
                    ),
                    &ctx,
                )
                .await
                .unwrap();
            assert!(!res.is_error, "{}", result_text(&res));
        }

        // `list` returns issues in `position ASC, created_at ASC` order with `position` included.
        let list_todo = issues_tool
            .execute(
                &mk_call("l1", "space_issues", json!({ "action": "list", "status": "todo" })),
                &ctx,
            )
            .await
            .unwrap();
        let lv: serde_json::Value = serde_json::from_str(&result_text(&list_todo)).unwrap();
        let todo_order: Vec<(i64, i64)> = lv["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| (i["number"].as_i64().unwrap(), i["position"].as_i64().unwrap()))
            .collect();
        assert_eq!(todo_order, vec![(1, 0), (2, 1), (3, 2)]);

        // `reorder` promotes #3 to top of todo (position 0).
        let reord = issues_tool
            .execute(
                &mk_call(
                    "r1",
                    "space_issues",
                    json!({ "action": "reorder", "issue_id": "#3", "position": 0 }),
                ),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!reord.is_error, "{}", result_text(&reord));
        let rv: serde_json::Value = serde_json::from_str(&result_text(&reord)).unwrap();
        assert_eq!(rv["status"], "todo");
        assert_eq!(rv["position"], 0);

        let list_todo2 = issues_tool
            .execute(
                &mk_call("l2", "space_issues", json!({ "action": "list", "status": "todo" })),
                &ctx,
            )
            .await
            .unwrap();
        let lv2: serde_json::Value = serde_json::from_str(&result_text(&list_todo2)).unwrap();
        let todo_order2: Vec<(i64, i64)> = lv2["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| (i["number"].as_i64().unwrap(), i["position"].as_i64().unwrap()))
            .collect();
        assert_eq!(todo_order2, vec![(3, 0), (1, 1), (2, 2)]);

        // `move` with target `status` and `position: 0` places #2 at top of in_progress.
        let mv = issues_tool
            .execute(
                &mk_call(
                    "m1",
                    "space_issues",
                    json!({
                        "action": "move",
                        "issue_id": "#2",
                        "status": "in_progress",
                        "position": 0
                    }),
                ),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!mv.is_error, "{}", result_text(&mv));
        let mv_v: serde_json::Value = serde_json::from_str(&result_text(&mv)).unwrap();
        assert_eq!(mv_v["status"], "in_progress");
        assert_eq!(mv_v["position"], 0);

        let list_wip = issues_tool
            .execute(
                &mk_call(
                    "l3",
                    "space_issues",
                    json!({ "action": "list", "status": "in_progress" }),
                ),
                &ctx,
            )
            .await
            .unwrap();
        let wip_v: serde_json::Value = serde_json::from_str(&result_text(&list_wip)).unwrap();
        let wip_order: Vec<(i64, i64)> = wip_v["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| (i["number"].as_i64().unwrap(), i["position"].as_i64().unwrap()))
            .collect();
        assert_eq!(wip_order, vec![(2, 0), (4, 1)]);

        // `move` with only `position` reorders within current column (#3 down to index 1).
        let mv_same = issues_tool
            .execute(
                &mk_call(
                    "m2",
                    "space_issues",
                    json!({ "action": "move", "issue_id": "#3", "position": 1 }),
                ),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!mv_same.is_error, "{}", result_text(&mv_same));

        let list_todo3 = issues_tool
            .execute(
                &mk_call("l4", "space_issues", json!({ "action": "list", "status": "todo" })),
                &ctx,
            )
            .await
            .unwrap();
        let lv3: serde_json::Value = serde_json::from_str(&result_text(&list_todo3)).unwrap();
        let todo_order3: Vec<(i64, i64)> = lv3["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| (i["number"].as_i64().unwrap(), i["position"].as_i64().unwrap()))
            .collect();
        assert_eq!(todo_order3, vec![(1, 0), (3, 1)]);

        // Validation: `reorder` without `position` or negative `position` returns error.
        let bad_missing = issues_tool
            .execute(
                &mk_call("e1", "space_issues", json!({ "action": "reorder", "issue_id": "#1" })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(bad_missing.is_error);

        let bad_neg = issues_tool
            .execute(
                &mk_call(
                    "e2",
                    "space_issues",
                    json!({ "action": "reorder", "issue_id": "#1", "position": -1 }),
                ),
                &ctx,
            )
            .await
            .unwrap();
        assert!(bad_neg.is_error);

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&work_dir);
    }

    #[tokio::test]
    async fn space_issues_bot_mutations_do_not_enqueue_self_notifications() {
        let (data_dir, work_dir, store, host, _rx) =
            make_test_env("space_issues_no_self_notify");

        let space = store.create_space("BotOwned").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();

        let issues_tool = host.tools.get("space_issues").unwrap();
        let ctx = tool_ctx(&bot.session_id, work_dir.clone());

        // Create two issues via bot tool
        for (cid, title) in [("c1", "Bot Issue 1"), ("c2", "Bot Issue 2")] {
            let res = issues_tool
                .execute(
                    &mk_call(cid, "space_issues", json!({ "action": "create", "title": title })),
                    &ctx,
                )
                .await
                .unwrap();
            assert!(!res.is_error, "{}", result_text(&res));
        }

        // Update issue #1
        let res = issues_tool
            .execute(
                &mk_call(
                    "u1",
                    "space_issues",
                    json!({
                        "action": "update",
                        "issue_id": "#1",
                        "title": "Bot Issue 1 Edited",
                        "description": "Updated by bot"
                    }),
                ),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", result_text(&res));

        // Reorder issue #2 within todo
        let res = issues_tool
            .execute(
                &mk_call(
                    "r1",
                    "space_issues",
                    json!({ "action": "reorder", "issue_id": "#2", "position": 0 }),
                ),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", result_text(&res));

        // Move issue #1 to in_progress
        let res = issues_tool
            .execute(
                &mk_call(
                    "m1",
                    "space_issues",
                    json!({ "action": "move", "issue_id": "#1", "status": "in_progress" }),
                ),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", result_text(&res));

        // Delete issue #2
        let res = issues_tool
            .execute(
                &mk_call(
                    "d1",
                    "space_issues",
                    json!({ "action": "delete", "issue_id": "#2" }),
                ),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", result_text(&res));

        // Bot's own inbox must remain completely empty (no self-notifications)
        let inbox = store
            .list_bot_inbox_messages(&bot.id, false, 100)
            .unwrap();
        assert!(
            inbox.is_empty(),
            "bot-initiated space_issues calls must not enqueue self-notifications, found: {inbox:?}"
        );

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&work_dir);
    }

    #[tokio::test]
    async fn space_bot_gate_allows_own_plugins_and_isolates_other_plugins() {
        let (data_dir, work_dir, store, _host, _rx) = make_test_env("plugins_gate");
        let space_a = store.create_space("Alpha").unwrap();
        let space_b = store.create_space("Beta").unwrap();

        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
            .unwrap();
        let bot_b = store
            .ensure_space_bot(&space_b.id, ThinkingLevel::Medium)
            .unwrap();

        // Populate bot A's own plugins/ (SKILL.md + references/)
        let bot_a_skill_dir = store.bot_plugins_dir(&bot_a.id).join("skills").join("triage");
        let bot_a_ref_dir = bot_a_skill_dir.join("references");
        std::fs::create_dir_all(&bot_a_ref_dir).unwrap();
        let bot_a_skill_md = bot_a_skill_dir.join("SKILL.md");
        let bot_a_ref_md = bot_a_ref_dir.join("guide.md");
        std::fs::write(&bot_a_skill_md, "---\nname: triage\ndescription: Triage.\n---\n").unwrap();
        std::fs::write(&bot_a_ref_md, "# Triage Guide\n").unwrap();

        // Populate bot B's plugins/ and space B's plugins/
        let bot_b_skill_md = store
            .bot_plugins_dir(&bot_b.id)
            .join("skills")
            .join("secret")
            .join("SKILL.md");
        std::fs::create_dir_all(bot_b_skill_md.parent().unwrap()).unwrap();
        std::fs::write(&bot_b_skill_md, "---\nname: secret\ndescription: Secret.\n---\n").unwrap();

        let space_b_skill_md = store
            .space_plugins_dir(&space_b.id)
            .join("skills")
            .join("beta-skill")
            .join("SKILL.md");
        std::fs::create_dir_all(space_b_skill_md.parent().unwrap()).unwrap();
        std::fs::write(
            &space_b_skill_md,
            "---\nname: beta-skill\ndescription: Beta.\n---\n",
        )
        .unwrap();

        let space_a_skill_md = store
            .space_plugins_dir(&space_a.id)
            .join("skills")
            .join("alpha-skill")
            .join("SKILL.md");
        std::fs::create_dir_all(space_a_skill_md.parent().unwrap()).unwrap();
        std::fs::write(
            &space_a_skill_md,
            "---\nname: alpha-skill\ndescription: Alpha.\n---\n",
        )
        .unwrap();

        let hook = SpaceBotGateHook {
            store: store.clone(),
        };
        let mk_call = |id: &str, name: &str, args: serde_json::Value| ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: args,
            provider_meta: Default::default(),
        };

        // 1. Bot A CAN read SKILL.md and references/ inside its own plugins/ directory
        let mut read_own_skill = mk_call(
            "p1",
            "read",
            json!({ "path": bot_a_skill_md.display().to_string() }),
        );
        assert_eq!(
            hook.before_tool_call(&bot_a.session_id, &mut read_own_skill)
                .await
                .unwrap(),
            HookAction::Continue
        );
        let mut read_own_ref = mk_call(
            "p2",
            "read",
            json!({ "path": bot_a_ref_md.display().to_string() }),
        );
        assert_eq!(
            hook.before_tool_call(&bot_a.session_id, &mut read_own_ref)
                .await
                .unwrap(),
            HookAction::Continue
        );

        // 2. Bot A CANNOT read another bot's plugins/ or another space's plugins/
        let mut read_other_bot_skill = mk_call(
            "p3",
            "read",
            json!({ "path": bot_b_skill_md.display().to_string() }),
        );
        assert!(matches!(
            hook.before_tool_call(&bot_a.session_id, &mut read_other_bot_skill)
                .await
                .unwrap(),
            HookAction::Block(_)
        ));
        let mut read_other_space_skill = mk_call(
            "p4",
            "read",
            json!({ "path": space_b_skill_md.display().to_string() }),
        );
        assert!(matches!(
            hook.before_tool_call(&bot_a.session_id, &mut read_other_space_skill)
                .await
                .unwrap(),
            HookAction::Block(_)
        ));

        // 3. Bot A CANNOT write to its own space's plugins/ or another bot's plugins/
        let mut write_own_space_plugin = mk_call(
            "p5",
            "write",
            json!({ "path": space_a_skill_md.display().to_string(), "content": "hack" }),
        );
        assert!(matches!(
            hook.before_tool_call(&bot_a.session_id, &mut write_own_space_plugin)
                .await
                .unwrap(),
            HookAction::Block(_)
        ));
        let mut write_other_bot_plugin = mk_call(
            "p6",
            "write",
            json!({ "path": bot_b_skill_md.display().to_string(), "content": "hack" }),
        );
        assert!(matches!(
            hook.before_tool_call(&bot_a.session_id, &mut write_other_bot_plugin)
                .await
                .unwrap(),
            HookAction::Block(_)
        ));

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&work_dir);
    }

    #[tokio::test]
    async fn regular_space_session_gets_space_issues_not_space_sessions_and_isolates_spaces() {
        let (data_dir, work_dir, store, host, mut rx) =
            make_test_env("regular_session_space_issues");
        let space_a = store.create_space("Alpha").unwrap();
        let space_b = store.create_space("Beta").unwrap();
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
            .unwrap();
        let sess_a = store
            .create_session_in_space(
                &space_a.id,
                Some("Auth Refactor".to_string()),
                "vertex",
                "gemini-2.5-pro",
            )
            .unwrap();
        let sess_a_untitled = store
            .create_session_in_space(
                &space_a.id,
                None,
                "vertex",
                "gemini-2.5-pro",
            )
            .unwrap();
        let issue_b = store
            .create_issue(&space_b.id, "Secret B Issue", "top secret", IssueStatus::Todo, None)
            .unwrap();

        let hook = host.hooks().into_iter().next().unwrap();
        let all_tools = vec![
            ToolDefinition { name: "read".into(), description: "".into(), input_schema: json!({}) },
            ToolDefinition { name: "subagent".into(), description: "".into(), input_schema: json!({}) },
            ToolDefinition { name: "space_sessions".into(), description: "".into(), input_schema: json!({}) },
            ToolDefinition { name: "space_issues".into(), description: "".into(), input_schema: json!({}) },
        ];

        // Regular space session sees `space_issues`, NOT `space_sessions`, and keeps `subagent`.
        let mut req_sess = ModelRequest {
            model: "m".into(),
            system_prompt: None,
            messages: vec![],
            tools: all_tools.clone(),
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            provider_options: Default::default(),
        };
        hook.before_model_request(&sess_a.id, &mut req_sess).await.unwrap();
        assert!(req_sess.tools.iter().any(|t| t.name == "space_issues"));
        assert!(req_sess.tools.iter().all(|t| t.name != "space_sessions"));
        assert!(req_sess.tools.iter().any(|t| t.name == "subagent"));

        // Hook blocks `space_sessions` for regular space session, allows `space_issues`.
        let mut call_sessions = mk_call("h1", "space_sessions", json!({ "action": "list" }));
        assert!(matches!(
            hook.before_tool_call(&sess_a.id, &mut call_sessions).await.unwrap(),
            HookAction::Block(_)
        ));
        let mut call_issues = mk_call("h2", "space_issues", json!({ "action": "list" }));
        assert_eq!(
            hook.before_tool_call(&sess_a.id, &mut call_issues).await.unwrap(),
            HookAction::Continue
        );

        // A session outside any space cannot call `space_issues`.
        let mut call_root_issues = mk_call("h3", "space_issues", json!({ "action": "list" }));
        assert!(matches!(
            hook.before_tool_call("orphan-session", &mut call_root_issues)
                .await
                .unwrap(),
            HookAction::Block(_)
        ));

        let issues_tool = host.tools.get("space_issues").unwrap();
        let ctx_sess = tool_ctx(&sess_a.id, work_dir.clone());
        let ctx_untitled = tool_ctx(&sess_a_untitled.id, work_dir.clone());
        let ctx_bot = tool_ctx(&bot_a.session_id, work_dir.clone());
        let ctx_root = tool_ctx("orphan-session", work_dir.clone());

        // Rejected at tool level too.
        let root_res = issues_tool
            .execute(&mk_call("r1", "space_issues", json!({ "action": "list" })), &ctx_root)
            .await
            .unwrap();
        assert!(root_res.is_error);

        // Regular session creates an issue in Space A.
        let create_res = issues_tool
            .execute(
                &mk_call(
                    "c1",
                    "space_issues",
                    json!({
                        "action": "create",
                        "title": "Add issue comments",
                        "description": "Support persistent comments"
                    }),
                ),
                &ctx_sess,
            )
            .await
            .unwrap();
        assert!(!create_res.is_error, "{}", result_text(&create_res));
        let created: serde_json::Value = serde_json::from_str(&result_text(&create_res)).unwrap();
        assert_eq!(created["issue"]["ref"], "#Alpha/1");

        // Regular session cannot read, comment on, modify, or delete Space B's issue.
        for (cid, args) in [
            ("x1", json!({ "action": "get", "issue_id": issue_b.id })),
            ("x2", json!({ "action": "comment", "issue_id": issue_b.id, "body": "intrusion" })),
            ("x3", json!({ "action": "list_comments", "issue_id": issue_b.id })),
            ("x4", json!({ "action": "update", "issue_id": issue_b.id, "title": "hacked" })),
            ("x5", json!({ "action": "move", "issue_id": issue_b.id, "status": "done" })),
            ("x6", json!({ "action": "delete", "issue_id": issue_b.id })),
        ] {
            let r = issues_tool
                .execute(&mk_call(cid, "space_issues", args), &ctx_sess)
                .await
                .unwrap();
            assert!(r.is_error, "expected cross-space error for {cid}");
        }

        // Drain events before testing comment emissions.
        while rx.try_recv().is_ok() {}

        // Bot posts a comment.
        let bot_comment = issues_tool
            .execute(
                &mk_call(
                    "cm1",
                    "space_issues",
                    json!({
                        "action": "comment",
                        "issue_id": "#1",
                        "body": "Triaged by **Space Maintainer**."
                    }),
                ),
                &ctx_bot,
            )
            .await
            .unwrap();
        assert!(!bot_comment.is_error, "{}", result_text(&bot_comment));
        let bc_json: serde_json::Value = serde_json::from_str(&result_text(&bot_comment)).unwrap();
        assert_eq!(bc_json["comment"]["author_type"], "bot");
        assert_eq!(bc_json["comment"]["author_id"], bot_a.id);
        assert_eq!(bc_json["comment"]["author_name"], bot_a.name);

        // Verify IssuesUpdated emitted.
        let mut saw_issues_updated = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, TiStateChange::IssuesUpdated) {
                saw_issues_updated = true;
            }
        }
        assert!(saw_issues_updated, "comment action must emit IssuesUpdated");

        // Titled coding session posts a comment using `comment` field alias.
        let sess_comment = issues_tool
            .execute(
                &mk_call(
                    "cm2",
                    "space_issues",
                    json!({
                        "action": "comment",
                        "issue_id": "#1",
                        "comment": "Implemented storage layer."
                    }),
                ),
                &ctx_sess,
            )
            .await
            .unwrap();
        assert!(!sess_comment.is_error, "{}", result_text(&sess_comment));
        let sc_json: serde_json::Value = serde_json::from_str(&result_text(&sess_comment)).unwrap();
        assert_eq!(sc_json["comment"]["author_type"], "session");
        assert_eq!(sc_json["comment"]["author_id"], sess_a.id);
        assert_eq!(sc_json["comment"]["author_name"], "Auth Refactor");

        // Untitled coding session posts a comment using `add_comment` alias -> falls back to `Session <short_id>`.
        let untitled_comment = issues_tool
            .execute(
                &mk_call(
                    "cm3",
                    "space_issues",
                    json!({
                        "action": "add_comment",
                        "issue_id": "#1",
                        "body": "Verified tests."
                    }),
                ),
                &ctx_untitled,
            )
            .await
            .unwrap();
        assert!(!untitled_comment.is_error, "{}", result_text(&untitled_comment));
        let uc_json: serde_json::Value =
            serde_json::from_str(&result_text(&untitled_comment)).unwrap();
        let expected_short: String = sess_a_untitled.id.chars().take(8).collect();
        assert_eq!(uc_json["comment"]["author_type"], "session");
        assert_eq!(uc_json["comment"]["author_name"], format!("Session {expected_short}"));

        // `list_comments` returns all 3 comments in chronological order.
        let listed = issues_tool
            .execute(
                &mk_call("lc1", "space_issues", json!({ "action": "list_comments", "issue_id": "#1" })),
                &ctx_sess,
            )
            .await
            .unwrap();
        assert!(!listed.is_error, "{}", result_text(&listed));
        let listed_json: serde_json::Value = serde_json::from_str(&result_text(&listed)).unwrap();
        let comments = listed_json["comments"].as_array().unwrap();
        assert_eq!(comments.len(), 3);
        assert_eq!(comments[0]["author_type"], "bot");
        assert_eq!(comments[1]["author_type"], "session");
        assert_eq!(comments[1]["author_name"], "Auth Refactor");
        assert_eq!(comments[2]["body"], "Verified tests.");

        // `get` includes the same chronological `comments` array.
        let got = issues_tool
            .execute(
                &mk_call("g1", "space_issues", json!({ "action": "get", "issue_id": "#1" })),
                &ctx_sess,
            )
            .await
            .unwrap();
        assert!(!got.is_error, "{}", result_text(&got));
        let got_json: serde_json::Value = serde_json::from_str(&result_text(&got)).unwrap();
        assert_eq!(got_json["issue"]["comments"].as_array().unwrap().len(), 3);

        // Regular session can update, move, and delete its own space's issue.
        let mv = issues_tool
            .execute(
                &mk_call("m1", "space_issues", json!({ "action": "move", "issue_id": "#1", "status": "review" })),
                &ctx_sess,
            )
            .await
            .unwrap();
        assert!(!mv.is_error, "{}", result_text(&mv));
        let del = issues_tool
            .execute(
                &mk_call("d1", "space_issues", json!({ "action": "delete", "issue_id": "#1" })),
                &ctx_sess,
            )
            .await
            .unwrap();
        assert!(!del.is_error, "{}", result_text(&del));

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&work_dir);
    }

    #[tokio::test]
    async fn space_bot_custom_plugins_gate_and_policy_enforce_isolation_and_hook_confirmation() {
        use horsie_core::{
            PermissionMode, RuleOutcome, ToolRisk, evaluate_deterministic_with_context,
        };

        let data_dir = std::env::temp_dir().join(format!("ti-sb-custom-{}", horsie_core::new_id()));
        let work_dir = std::env::temp_dir().join(format!("ti-sb-proj-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&work_dir).unwrap();
        let store = SessionStore::open(&data_dir).unwrap();

        let space_a = store.create_space("Space A").unwrap();
        let space_b = store.create_space("Space B").unwrap();
        let bot_a = store
            .ensure_space_bot(&space_a.id, horsie_core::ThinkingLevel::Off)
            .unwrap();
        let bot_b = store
            .ensure_space_bot(&space_b.id, horsie_core::ThinkingLevel::Off)
            .unwrap();

        let hook = SpaceBotGateHook {
            store: store.clone(),
        };
        let mk_call = |id: &str, name: &str, path: &Path| ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: json!({ "path": path.display().to_string(), "content": "x" }),
            provider_meta: Default::default(),
        };

        let bot_a_custom = store.bot_custom_plugins_dir(&bot_a.id);
        let bot_a_plugins = store.bot_plugins_dir(&bot_a.id);
        let bot_a_policy = Some(store.space_policy_for_session(&bot_a.session_id));

        // 1. Own plugins/custom/skills/ and agents/ pass gate AND are auto-allowed in Ask & Auto.
        for path in [
            bot_a_custom.join("skills/triage/SKILL.md"),
            bot_a_custom.join("agents/helper.md"),
        ] {
            let mut call = mk_call("c1", "write", &path);
            assert_eq!(
                hook.before_tool_call(&bot_a.session_id, &mut call).await.unwrap(),
                HookAction::Continue
            );
            for mode in [PermissionMode::Ask, PermissionMode::Auto] {
                assert!(matches!(
                    evaluate_deterministic_with_context(
                        mode,
                        &call,
                        ToolRisk::Mutating,
                        &store.workspace_dir(&bot_a.space_id),
                        bot_a_policy.clone(),
                    ),
                    RuleOutcome::Allow(_)
                ));
            }
        }

        // 2. Own plugins/custom/hooks/hooks.json passes gate (so user CAN confirm),
        //    and MUST return AskUser from policy (never silently allowed!).
        let mut hook_write = mk_call("c2", "write", &bot_a_custom.join("hooks/hooks.json"));
        assert_eq!(
            hook.before_tool_call(&bot_a.session_id, &mut hook_write)
                .await
                .unwrap(),
            HookAction::Continue
        );
        for mode in [PermissionMode::Ask, PermissionMode::Auto] {
            assert!(matches!(
                evaluate_deterministic_with_context(
                    mode,
                    &hook_write,
                    ToolRisk::Mutating,
                    &store.workspace_dir(&bot_a.space_id),
                    bot_a_policy.clone(),
                ),
                RuleOutcome::AskUser(_)
            ));
        }

        // 3. Non-custom paths inside bot's own plugins/ (third-party bundle or plugins_state.json) are BLOCKED by gate.
        for forbidden in [
            bot_a_plugins.join("plugins_state.json"),
            bot_a_plugins.join("third-party/skills/x/SKILL.md"),
            store.space_custom_plugins_dir(&space_a.id).join("skills/x/SKILL.md"),
            store.bot_custom_plugins_dir(&bot_b.id).join("skills/x/SKILL.md"),
        ] {
            let mut call = mk_call("c3", "write", &forbidden);
            assert!(
                matches!(
                    hook.before_tool_call(&bot_a.session_id, &mut call)
                        .await
                        .unwrap(),
                    HookAction::Block(_)
                ),
                "expected SpaceBotGateHook to block write to {}",
                forbidden.display()
            );
        }

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&work_dir);
    }

    /// #HorsieDev/225: the native maintainer shell matches tool names case-insensitively and
    /// judges `cd <dir> && <rest>` from `<dir>`.
    #[cfg(unix)] // Unix-only: builds Bash commands from native paths left unquoted, which Git Bash unescapes (`C:\x` -> `C:x`).
    #[tokio::test]
    async fn space_bot_gate_bash_read_only_matrix_issue_225() {
        let data_dir = std::env::temp_dir().join(format!("ti-sb-225-{}", horsie_core::new_id()));
        let store = SessionStore::open(&data_dir).unwrap();
        let space_a = store.create_space("Space A").unwrap();
        let space_b = store.create_space("Space B").unwrap();
        let bot_a = store
            .ensure_space_bot(&space_a.id, horsie_core::ThinkingLevel::Off)
            .unwrap();
        let ws_a = store.workspace_dir(&space_a.id);
        let ws_b = store.workspace_dir(&space_b.id);
        std::fs::create_dir_all(ws_a.join("sub")).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();
        let repo = std::env::temp_dir().join(format!("ti-sb-225-repo-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&repo).unwrap();

        let hook = SpaceBotGateHook {
            store: store.clone(),
        };
        let decide = |name: &'static str, cmd: String| {
            let hook = &hook;
            let sid = bot_a.session_id.clone();
            async move {
                let mut call = ToolCall {
                    id: "c".to_string(),
                    name: name.to_string(),
                    arguments: json!({ "command": cmd }),
                    provider_meta: Default::default(),
                };
                hook.before_tool_call(&sid, &mut call).await.unwrap()
            }
        };
        let r = repo.display();
        for name in ["bash", "Bash"] {
            for cmd in [
                "gh pr view 195 --json title,state".to_string(),
                format!("cd {r} && gh pr list --state open"),
                format!("git -C {r} status -sb; git -C {r} for-each-ref --count=5"),
                "curl -s -o /dev/null -m 10 -D - https://example.com/".to_string(),
                format!("cd {} && ls sub", ws_a.display()),
            ] {
                assert_eq!(
                    decide(name, cmd.clone()).await,
                    HookAction::Continue,
                    "{name}: expected allowed '{cmd}'"
                );
            }
            for cmd in [
                "rm -rf /tmp/x".to_string(),
                "gh pr merge 1".to_string(),
                "curl -X POST https://example.com/".to_string(),
                "sqlite3 -readonly /tmp/x.db \"select 1\"".to_string(),
                format!("cd {} && ls", ws_b.display()),
                format!("cd {} && cat ../{}/secret.txt", ws_a.display(), space_b.id),
                format!("cd {r}; gh pr view 1"),
            ] {
                assert!(
                    matches!(decide(name, cmd.clone()).await, HookAction::Block(_)),
                    "{name}: expected blocked '{cmd}'"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn space_sessions_archive_and_delete_emit_cancel_session_and_drain_pending() {
        let (data_dir, work_dir, store, host, mut rx) = make_test_env("sb_cancel_session");
        let space = store.create_space("Cancel Space").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, horsie_core::ThinkingLevel::Off)
            .unwrap();
        let tool = host.tools.get("space_sessions").unwrap();
        let tctx = tool_ctx(&bot.session_id, work_dir.clone());

        let s_archive = store
            .create_session_in_space(
                &space.id,
                Some("To Archive".into()),
                "vertex",
                "gemini-2.5-pro",
            )
            .unwrap();
        store
            .enqueue_pending_message(
                &s_archive.id,
                &horsie_core::Message::new(
                    horsie_core::Role::User,
                    vec![horsie_core::ContentBlock::Text {
                        text: "queued before archive".into(),
                    }],
                ),
            )
            .unwrap();

        let res = tool
            .execute(
                &mk_call(
                    "arch",
                    "space_sessions",
                    json!({"action": "archive", "session_id": s_archive.id}),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", result_text(&res));

        let mut saw_cancel_archive = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, TiStateChange::CancelSession { ref session_id } if session_id == &s_archive.id)
            {
                saw_cancel_archive = true;
            }
        }
        assert!(saw_cancel_archive, "expected CancelSession for archive");
        assert!(
            store
                .drain_pending_messages(&s_archive.id)
                .unwrap()
                .is_empty()
        );

        let s_delete = store
            .create_session_in_space(
                &space.id,
                Some("To Delete".into()),
                "vertex",
                "gemini-2.5-pro",
            )
            .unwrap();
        store
            .enqueue_pending_message(
                &s_delete.id,
                &horsie_core::Message::new(
                    horsie_core::Role::User,
                    vec![horsie_core::ContentBlock::Text {
                        text: "queued before delete".into(),
                    }],
                ),
            )
            .unwrap();

        let res = tool
            .execute(
                &mk_call(
                    "del",
                    "space_sessions",
                    json!({"action": "delete", "session_id": s_delete.id}),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", result_text(&res));

        let mut saw_cancel_delete = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, TiStateChange::CancelSession { ref session_id } if session_id == &s_delete.id)
            {
                saw_cancel_delete = true;
            }
        }
        assert!(saw_cancel_delete, "expected CancelSession for delete");
        assert!(
            store
                .drain_pending_messages(&s_delete.id)
                .unwrap()
                .is_empty()
        );

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&work_dir);
    }

    #[tokio::test]
    async fn space_sessions_typed_target_roundtrip() {
        let (data_dir, work_dir, store, host, _rx) = make_test_env("typed-target");
        let space = store.create_space("TypedTargetSpace").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        let tctx = tool_ctx(&bot.session_id, work_dir.clone());
        let tool = host.tools.get("space_sessions").unwrap();

        let res = tool
            .execute(
                &mk_call(
                    "cc-1",
                    "space_sessions",
                    json!({
                        "action": "create",
                        "title": "Claude Code Task",
                        "target": { "type": "claude_code", "model": "sonnet" }
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", result_text(&res));
        let body: serde_json::Value = serde_json::from_str(&result_text(&res)).unwrap();
        assert_eq!(body["session"]["target"]["type"], "claude_code");
        assert_eq!(body["session"]["target"]["model"], "sonnet");

        let sid = body["session"]["id"].as_str().unwrap().to_string();
        let get_res = tool
            .execute(
                &mk_call(
                    "cc-2",
                    "space_sessions",
                    json!({ "action": "get", "session_id": sid }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!get_res.is_error, "{}", result_text(&get_res));
        let get_body: serde_json::Value = serde_json::from_str(&result_text(&get_res)).unwrap();
        assert_eq!(get_body["session"]["target"]["type"], "claude_code");
        assert_eq!(get_body["session"]["target"]["model"], "sonnet");

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&work_dir);
    }

    #[tokio::test]
    async fn space_issues_labels_and_filters() {
        let (data_dir, work_dir, store, host, _rx) = make_test_env("issue-labels");
        let space = store.create_space("LabelToolSpace").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        let tctx = tool_ctx(&bot.session_id, work_dir.clone());
        let tool = host.tools.get("space_issues").unwrap();

        // create_label + list_labels
        let res = tool
            .execute(
                &mk_call(
                    "lbl-1",
                    "space_issues",
                    json!({
                        "action": "create_label",
                        "name": "bug",
                        "color": "#d73a4a",
                        "description": "Something is broken"
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", result_text(&res));
        let created_lbl: serde_json::Value = serde_json::from_str(&result_text(&res)).unwrap();
        assert_eq!(created_lbl["label"]["name"], "bug");
        assert_eq!(created_lbl["label"]["color"], "#d73a4a");

        // create issue with labels (auto-creates 'ios' with stable color)
        let res = tool
            .execute(
                &mk_call(
                    "iss-1",
                    "space_issues",
                    json!({
                        "action": "create",
                        "title": "Login crash",
                        "status": "todo",
                        "labels": ["BUG", "ios"]
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", result_text(&res));
        let iss1: serde_json::Value = serde_json::from_str(&result_text(&res)).unwrap();
        let iss1_id = iss1["issue"]["id"].as_str().unwrap().to_string();
        let iss1_labels: Vec<&str> = iss1["issue"]["labels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["name"].as_str().unwrap())
            .collect();
        assert_eq!(iss1_labels, vec!["bug", "ios"]);

        // list_labels shows both explicit 'bug' and auto-created 'ios'
        let res = tool
            .execute(
                &mk_call("lbl-list", "space_issues", json!({ "action": "list_labels" })),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", result_text(&res));
        let lbl_list: serde_json::Value = serde_json::from_str(&result_text(&res)).unwrap();
        let lbl_names: Vec<&str> = lbl_list["labels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["name"].as_str().unwrap())
            .collect();
        assert_eq!(lbl_names, vec!["bug", "ios"]);
        assert_eq!(
            lbl_list["labels"][1]["color"].as_str().unwrap(),
            horsie_core::default_issue_label_color("ios")
        );

        // create a second issue in review with 'server'
        let res = tool
            .execute(
                &mk_call(
                    "iss-2",
                    "space_issues",
                    json!({
                        "action": "create",
                        "title": "Slow query",
                        "status": "review",
                        "labels": ["bug", "server"]
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", result_text(&res));

        // update issue 1 with add_labels / remove_labels
        let res = tool
            .execute(
                &mk_call(
                    "iss-upd",
                    "space_issues",
                    json!({
                        "action": "update",
                        "issue_id": iss1_id,
                        "add_labels": ["ux"],
                        "remove_labels": ["IOS"]
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", result_text(&res));
        let upd: serde_json::Value = serde_json::from_str(&result_text(&res)).unwrap();
        let upd_labels: Vec<&str> = upd["issue"]["labels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["name"].as_str().unwrap())
            .collect();
        assert_eq!(upd_labels, vec!["bug", "ux"]);

        // update rejects combining `labels` with `add_labels` or `remove_labels`
        let err_add = tool
            .execute(
                &mk_call(
                    "iss-upd-conflict-add",
                    "space_issues",
                    json!({
                        "action": "update",
                        "issue_id": iss1_id,
                        "labels": ["bug"],
                        "add_labels": ["ux"]
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(err_add.is_error, "expected error combining labels and add_labels");
        assert!(
            result_text(&err_add).contains("Cannot combine `labels`"),
            "unexpected error text: {}",
            result_text(&err_add)
        );

        let err_rem = tool
            .execute(
                &mk_call(
                    "iss-upd-conflict-rem",
                    "space_issues",
                    json!({
                        "action": "update",
                        "issue_id": iss1_id,
                        "labels": ["bug"],
                        "remove_labels": ["ux"]
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(err_rem.is_error, "expected error combining labels and remove_labels");
        assert!(
            result_text(&err_rem).contains("Cannot combine `labels`"),
            "unexpected error text: {}",
            result_text(&err_rem)
        );

        // list with labels (all) + multi-status + q
        let res = tool
            .execute(
                &mk_call(
                    "iss-list-all",
                    "space_issues",
                    json!({
                        "action": "list",
                        "status": ["todo", "review"],
                        "labels": ["bug", "server"],
                        "label_match": "all"
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", result_text(&res));
        let filtered: serde_json::Value = serde_json::from_str(&result_text(&res)).unwrap();
        assert_eq!(filtered["issues"].as_array().unwrap().len(), 1);
        assert_eq!(filtered["issues"][0]["title"], "Slow query");

        let res = tool
            .execute(
                &mk_call(
                    "iss-list-any",
                    "space_issues",
                    json!({
                        "action": "list",
                        "labels": ["ux", "server"],
                        "label_match": "any",
                        "q": "crash"
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", result_text(&res));
        let filtered_q: serde_json::Value = serde_json::from_str(&result_text(&res)).unwrap();
        assert_eq!(filtered_q["issues"].as_array().unwrap().len(), 1);
        assert_eq!(filtered_q["issues"][0]["title"], "Login crash");

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&work_dir);
    }
}
