use crate::jarvis_tools::{JarvisAdminContext, JarvisStateChange};
use async_trait::async_trait;
use jarvis_core::policy::{is_read_only_bash_command, resolve_path};
use jarvis_core::{
    BotMeta, COMPUTER_CONTROL_TOOL_NAME, Extension, ExtensionContext, Hook, HookAction,
    IssueComment, IssueStatus, ModelRequest, Result, SUBAGENT_TOOL_NAME, SessionMeta, Tool,
    ToolCall, ToolContext, ToolDefinition, ToolResult,
};
use jarvis_extensions::{ROOT_SPACE_ID, SessionStore};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn resolve_space_bot(store: &SessionStore, session_id: &str) -> Option<BotMeta> {
    let bot = store.get_bot_by_session_id(session_id).ok().flatten()?;
    if bot.space_id == ROOT_SPACE_ID {
        return None;
    }
    Some(bot)
}

enum SpaceIssueCaller {
    Bot(BotMeta),
    Session(SessionMeta),
}

impl SpaceIssueCaller {
    fn space_id(&self) -> &str {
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

fn resolve_space_caller(store: &SessionStore, session_id: &str) -> Option<SpaceIssueCaller> {
    if let Some(bot) = resolve_space_bot(store, session_id) {
        return Some(SpaceIssueCaller::Bot(bot));
    }
    let session = store.get_session(session_id).ok().flatten()?;
    if session.space_id == ROOT_SPACE_ID {
        return None;
    }
    Some(SpaceIssueCaller::Session(session))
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

fn canonical_dir(path: &Path) -> PathBuf {
    resolve_path(path, ".")
}

fn is_space_tool_name(name: &str) -> bool {
    matches!(name, "space_sessions" | "space_issues")
}

fn is_within_dir(resolved_target: &Path, allowed_dir: &Path) -> bool {
    let base = canonical_dir(allowed_dir);
    resolved_target.starts_with(&base)
}

fn is_other_space_or_bot_path(store: &SessionStore, bot: &BotMeta, resolved: &Path) -> bool {
    let spaces_root = canonical_dir(store.spaces_dir());
    let own_space_dir = canonical_dir(&store.space_dir(&bot.space_id));
    if resolved.starts_with(&spaces_root) && !resolved.starts_with(&own_space_dir) {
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
// Gate Hook: space-bot tool visibility, read-only project access, and space isolation
// ============================================================================

struct SpaceBotGateHook {
    store: Arc<SessionStore>,
}

#[async_trait]
impl Hook for SpaceBotGateHook {
    fn id(&self) -> &str {
        "jarvis.space_bot_gate"
    }

    async fn before_model_request(
        &self,
        session_id: &str,
        request: &mut ModelRequest,
    ) -> Result<HookAction> {
        if resolve_space_bot(&self.store, session_id).is_some() {
            // Space bots delegate via `space_sessions` rather than spawning subagents,
            // managing background bash jobs, or using Computer Control.
            request.tools.retain(|t| {
                t.name != SUBAGENT_TOOL_NAME
                    && t.name != COMPUTER_CONTROL_TOOL_NAME
                    && t.name != "bash_output"
                    && t.name != "bash_stop"
            });
        } else if resolve_space_caller(&self.store, session_id).is_some() {
            // Regular coding sessions in a non-root space get `space_issues`,
            // while `space_sessions` remains strictly reserved for Space Manager bots.
            request.tools.retain(|t| t.name != "space_sessions");
        } else {
            // Root Jarvis bot and non-space sessions do not get space tools.
            request.tools.retain(|t| !is_space_tool_name(&t.name));
        }
        Ok(HookAction::Continue)
    }

    async fn before_tool_call(
        &self,
        session_id: &str,
        call: &mut ToolCall,
    ) -> Result<HookAction> {
        let Some(bot) = resolve_space_bot(&self.store, session_id) else {
            if call.name == "space_sessions" {
                return Ok(HookAction::Block(
                    "Space session management is only available to a space's manager bot."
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

        match call.name.as_str() {
            SUBAGENT_TOOL_NAME => {
                return Ok(HookAction::Block(
                    "Space Manager Bot cannot spawn subagents. Delegate tasks to coding sessions using `space_sessions`."
                        .to_string(),
                ));
            }
            COMPUTER_CONTROL_TOOL_NAME => {
                return Ok(HookAction::Block(
                    "Space Manager Bots cannot use Computer Control. Delegate desktop/UI tasks to a coding session via `space_sessions`."
                        .to_string(),
                ));
            }
            "bash_output" | "bash_stop" => {
                return Ok(HookAction::Block(
                    "Background bash jobs are not available to the Space Manager Bot. Delegate execution tasks to a coding session via `space_sessions`."
                        .to_string(),
                ));
            }
            "write" | "edit" => {
                let Some(path_str) = call.arguments.get("path").and_then(|v| v.as_str()) else {
                    return Ok(HookAction::Block(
                        "Missing required argument: path".to_string(),
                    ));
                };
                let resolved = resolve_path(&bot.working_dir, path_str);
                let allowed = is_within_dir(&resolved, &bot.bot_dir);
                if !allowed {
                    return Ok(HookAction::Block(format!(
                        "Space Manager Bot has read-only access to the project and space memory, and cannot modify '{}'. \
                         You may only write to your own bot directory ({}). \
                         Delegate project changes and space memory updates to a coding session via `space_sessions`.",
                        resolved.display(),
                        bot.bot_dir.display(),
                    )));
                }
                let bot_plugins_dir = self.store.bot_plugins_dir(&bot.id);
                let bot_custom_plugins_dir = self.store.bot_custom_plugins_dir(&bot.id);
                if is_within_dir(&resolved, &bot_plugins_dir)
                    && !is_within_dir(&resolved, &bot_custom_plugins_dir)
                {
                    return Ok(HookAction::Block(format!(
                        "Space Manager Bot may only write plugin files inside its own custom plugins directory ({}), not '{}'.",
                        bot_custom_plugins_dir.display(),
                        resolved.display(),
                    )));
                }
            }
            "read" => {
                if let Some(path_str) = call.arguments.get("path").and_then(|v| v.as_str()) {
                    let resolved = resolve_path(&bot.working_dir, path_str);
                    if is_other_space_or_bot_path(&self.store, &bot, &resolved) {
                        return Ok(HookAction::Block(
                            "Access denied: Space Manager Bot cannot read files belonging to other spaces or bots."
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
                        "Space Manager Bot cannot run background shell commands. Delegate execution tasks to a coding session via `space_sessions`."
                            .to_string(),
                    ));
                }
                let raw_cmd = call
                    .arguments
                    .get("command")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if !is_read_only_bash_command(raw_cmd, &bot.working_dir) {
                    return Ok(HookAction::Block(
                        "Space Manager Bot has read-only access to the project and may only run strictly read-only shell commands (e.g., ls, find, rg, grep, git status/log/diff). Delegate code changes, builds, or tests to a coding session via `space_sessions`."
                            .to_string(),
                    ));
                }
                // Enforce space isolation for any path arguments in the command.
                for token in raw_cmd.split_whitespace().skip(1) {
                    if !token.starts_with('-') && token != "&&" {
                        let candidate = resolve_path(&bot.working_dir, token);
                        if is_other_space_or_bot_path(&self.store, &bot, &candidate) {
                            return Ok(HookAction::Block(
                                "Access denied: Space Manager Bot cannot access files belonging to other spaces or bots."
                                    .to_string(),
                            ));
                        }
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
    admin: Arc<JarvisAdminContext>,
}

#[async_trait]
impl Tool for SpaceSessionsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "space_sessions".to_string(),
            description: "Manage coding sessions within THIS space only: list sessions, inspect a session's recent messages, create a new session (optionally with an initial prompt to start immediately), send/delegate a task prompt to an existing session, rename, open in UI, archive, or delete.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "get", "create", "send_message", "rename", "open", "archive", "delete"]
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Target session ID in this space (required for get, send_message, rename, open, archive, delete)."
                    },
                    "title": {
                        "type": "string",
                        "description": "Session title (for create or rename)."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Task prompt to send and execute immediately in the session (optional for create, required for send_message)."
                    },
                    "project_id": {
                        "type": "string",
                        "description": "Optional project ID to associate with a newly created session."
                    },
                    "working_dir": {
                        "type": "string",
                        "description": "Optional explicit working directory for a newly created session."
                    },
                    "runtime_id": {
                        "type": "string",
                        "description": "Optional agent runtime ID for a newly created session (defaults to 'native')."
                    },
                    "provider_id": {
                        "type": "string",
                        "description": "Optional provider ID override for a newly created session."
                    },
                    "model_id": {
                        "type": "string",
                        "description": "Optional model ID override for a newly created session."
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
                "Only a space's manager bot can call `space_sessions`.",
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
                        json!({
                            "id": s.id,
                            "title": s.title,
                            "project_id": s.project_id,
                            "working_dir": s.working_dir.display().to_string(),
                            "runtime_id": s.runtime_id,
                            "provider_id": s.provider_id,
                            "model_id": s.model_id,
                            "message_count": s.message_count,
                            "archived": s.archived_at.is_some(),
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
                let messages = self.admin.store.load_messages(&sess.id).unwrap_or_default();
                let start = messages.len().saturating_sub(last_n);
                let recent: Vec<_> = messages[start..]
                    .iter()
                    .map(|m| {
                        let text = m.plain_text();
                        let preview: String = text.chars().take(1200).collect();
                        json!({
                            "role": format!("{:?}", m.role).to_ascii_lowercase(),
                            "created_at": m.created_at.to_rfc3339(),
                            "text": preview,
                        })
                    })
                    .collect();
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "session": {
                            "id": sess.id,
                            "title": sess.title,
                            "project_id": sess.project_id,
                            "working_dir": sess.working_dir.display().to_string(),
                            "runtime_id": sess.runtime_id,
                            "provider_id": sess.provider_id,
                            "model_id": sess.model_id,
                            "message_count": sess.message_count,
                            "archived": sess.archived_at.is_some(),
                            "updated_at": sess.updated_at.to_rfc3339(),
                        },
                        "total_messages": messages.len(),
                        "recent_messages": recent,
                    }))
                    .unwrap_or_default(),
                ))
            }
            "create" => {
                let space_meta = self.admin.store.get_space(&space_id).ok().flatten();
                let (def_prov, def_model) = self.admin.default_provider_model();
                let provider_id = call
                    .arguments
                    .get("provider_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .or_else(|| {
                        space_meta
                            .as_ref()
                            .and_then(|s| s.default_provider_id.clone())
                    })
                    .unwrap_or(def_prov);
                let model_id = call
                    .arguments
                    .get("model_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .or_else(|| space_meta.as_ref().and_then(|s| s.default_model_id.clone()))
                    .unwrap_or(def_model);
                let title = call
                    .arguments
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("New Session")
                    .to_string();

                let project_id = call
                    .arguments
                    .get("project_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .or_else(|| {
                        space_meta
                            .as_ref()
                            .and_then(|s| s.default_project_id.clone())
                    });

                let working_dir = if let Some(wd) = call
                    .arguments
                    .get("working_dir")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    PathBuf::from(wd)
                } else {
                    project_id
                        .as_deref()
                        .and_then(|pid| {
                            self.admin
                                .store
                                .list_projects()
                                .ok()
                                .and_then(|ps| ps.into_iter().find(|p| p.id == pid))
                                .map(|p| p.path)
                        })
                        .unwrap_or_else(|| bot.working_dir.clone())
                };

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

                let runtime_id = call
                    .arguments
                    .get("runtime_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(jarvis_core::NATIVE_RUNTIME_ID)
                    .to_string();

                match self.admin.store.create_session_in_space_with_runtime(
                    &space_id,
                    project_id,
                    Some(title),
                    runtime_id,
                    provider_id,
                    model_id,
                    working_dir,
                ) {
                    Ok(sess) => {
                        if let Some(msg) = crate::bot_inbox_tool::enqueue_space_session_event(
                            &self.admin.store,
                            &sess,
                            "session_created",
                            jarvis_core::InboxSeverity::Info,
                            &format!("Session created: {}", sess.title),
                            &format!(
                                "New coding session '{}' (id: {}) was created in this space.",
                                sess.title, sess.id
                            ),
                            json!({}),
                        ) {
                            self.admin
                                .emit(JarvisStateChange::BotInboxUpdated { bot_id: msg.bot_id });
                        }
                        self.admin.emit(JarvisStateChange::SessionsUpdated);
                        let delegated = if let Some(prompt_text) = prompt {
                            self.admin.emit(JarvisStateChange::SendSessionMessage {
                                space_id: space_id.clone(),
                                session_id: sess.id.clone(),
                                prompt: prompt_text,
                            });
                            true
                        } else {
                            false
                        };
                        if open {
                            self.admin.emit(JarvisStateChange::OpenSession {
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
                                    "runtime_id": sess.runtime_id,
                                    "provider_id": sess.provider_id,
                                    "model_id": sess.model_id,
                                    "working_dir": sess.working_dir.display().to_string(),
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
                self.admin.emit(JarvisStateChange::SendSessionMessage {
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
                    self.admin.emit(JarvisStateChange::OpenSession {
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
                    }))
                    .unwrap_or_default(),
                ))
            }
            "rename" | "open" | "archive" | "delete" => {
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
                        self.admin.emit(JarvisStateChange::SessionsUpdated);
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
                        self.admin.emit(JarvisStateChange::OpenSession {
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
                        if let Err(e) = self.admin.store.archive_session(&sess.id) {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!("Failed to archive session: {e}"),
                            ));
                        }
                        let _ = self.admin.store.drain_pending_messages(&sess.id);
                        self.admin.emit(JarvisStateChange::CancelSession {
                            session_id: sess.id.clone(),
                        });
                        self.admin.emit(JarvisStateChange::SessionsUpdated);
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
                        if let Err(e) = self.admin.store.delete_session(&sess.id) {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!("Failed to delete session: {e}"),
                            ));
                        }
                        let _ = self.admin.store.drain_pending_messages(&sess.id);
                        self.admin.emit(JarvisStateChange::CancelSession {
                            session_id: sess.id.clone(),
                        });
                        self.admin.emit(JarvisStateChange::SessionsUpdated);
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
) -> std::result::Result<jarvis_core::IssueMeta, String> {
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
    admin: Arc<JarvisAdminContext>,
}

#[async_trait]
impl Tool for SpaceIssuesTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "space_issues".to_string(),
            description: "Manage issues on THIS space's Kanban board: list (ordered by position ASC, created_at ASC), get (includes comments), create, update, move status/position (todo, in_progress, review, done), reorder within a column, comment / list_comments, or delete. Always refer to Kanban issues in text using `#<space_name>/<N>` (e.g. `#Jarvis/50` or `[#Jarvis/50](jarvis://issue/Jarvis/50)`) rather than bare `#N` so references never collide with GitHub PRs/issues and auto-link cleanly.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "get", "create", "update", "move", "reorder", "comment", "list_comments", "delete"]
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
                        "description": "Issue description / execution plan (optional for create and update)."
                    },
                    "body": {
                        "type": "string",
                        "description": "Comment body in Markdown (required for 'comment'; 'comment' is also accepted as an alias)."
                    },
                    "status": {
                        "type": "string",
                        "enum": ["todo", "in_progress", "review", "done"],
                        "description": "Issue status (filter for list, initial status for create, new status for update/move/reorder)."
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
            "list" => {
                let status_filter = match call.arguments.get("status").and_then(|v| v.as_str()) {
                    Some(raw) => match parse_issue_status(raw) {
                        Some(st) => Some(st),
                        None => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "Invalid status: must be 'todo', 'in_progress', 'review', or 'done'.",
                            ));
                        }
                    },
                    None => None,
                };
                let issues: Vec<_> = self
                    .admin
                    .store
                    .list_issues_in_space(&space_id)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|i| status_filter.map(|st| i.status == st).unwrap_or(true))
                    .map(|i| {
                        json!({
                            "id": i.id,
                            "number": i.number,
                            "ref": format!("#{space_name}/{}", i.number),
                            "title": i.title,
                            "description": i.description,
                            "status": i.status.as_str(),
                            "position": i.position,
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
                        self.admin.emit(JarvisStateChange::IssuesUpdated);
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
                match self.admin.store.create_issue(
                    space_id,
                    title,
                    description,
                    status,
                    caller.bot_id(),
                ) {
                    Ok(issue) => {
                        self.admin.emit(JarvisStateChange::IssuesUpdated);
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
                        self.admin.emit(JarvisStateChange::IssuesUpdated);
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
                        self.admin.emit(JarvisStateChange::IssuesUpdated);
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
                        let refreshed_pos = self
                            .admin
                            .store
                            .get_issue(&issue.id)
                            .ok()
                            .flatten()
                            .map(|i| i.position)
                            .unwrap_or(issue.position);
                        self.admin.emit(JarvisStateChange::IssuesUpdated);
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
                                    "position": refreshed_pos,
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
    admin: Arc<JarvisAdminContext>,
}

impl SpaceBotExtension {
    pub fn new(admin: Arc<JarvisAdminContext>) -> Self {
        Self { admin }
    }
}

impl Extension for SpaceBotExtension {
    fn id(&self) -> &str {
        "jarvis.extension.space_bot"
    }

    fn name(&self) -> &str {
        "Space Manager Bot Tools & Isolation"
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
    use jarvis_core::{
        ExtensionHost, ProviderRegistry, QuestionBroker, ThinkingLevel, ToolRegistry,
    };
    use jarvis_extensions::BUILTIN_JARVIS_SESSION_ID;
    use jarvis_providers::{
        AnthropicConfig, AnthropicProvider, OpenAiConfig, OpenAiCompatibleProvider, VertexConfig,
        VertexProvider,
    };
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "jarvis_space_bot_test_{name}_{}",
            jarvis_core::new_id()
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
        broadcast::Receiver<JarvisStateChange>,
    ) {
        let data_dir = temp_dir(&format!("{name}_data"));
        let project_dir = temp_dir(&format!("{name}_proj"));
        let store = SessionStore::open(&data_dir).unwrap();
        let (tx, rx) = broadcast::channel(64);
        let vertex = Arc::new(VertexProvider::new(VertexConfig {
            models: vec!["gemini-2.5-pro".to_string()],
            ..VertexConfig::default()
        }));
        let openai = Arc::new(OpenAiCompatibleProvider::new(OpenAiConfig::default()));
        let anthropic = Arc::new(AnthropicProvider::new(AnthropicConfig::default()));
        let admin = JarvisAdminContext::new(
            store.clone(),
            data_dir.clone(),
            vertex,
            openai,
            anthropic,
            tx,
        );
        let host = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        host.register_extension(Arc::new(SpaceBotExtension::new(admin)))
            .unwrap();
        (data_dir, project_dir, store, host, rx)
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
                jarvis_core::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn gate_hook_enforces_readonly_project_and_space_isolation() {
        let (data_dir, project_dir, store, host, _rx) = make_test_env("gate");
        let space_a = store.create_space("Alpha").unwrap();
        let space_b = store.create_space("Beta").unwrap();
        let bot_a = store
            .ensure_space_bot(
                &space_a.id,
                "vertex",
                "gemini-2.5-pro",
                ThinkingLevel::Medium,
                project_dir.clone(),
            )
            .unwrap();
        let bot_b = store
            .ensure_space_bot(
                &space_b.id,
                "vertex",
                "gemini-2.5-pro",
                ThinkingLevel::Medium,
                project_dir.clone(),
            )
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
        hook.before_model_request(BUILTIN_JARVIS_SESSION_ID, &mut req_root).await.unwrap();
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

        // 2. Write to project file is BLOCKED for space bot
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

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&project_dir);
    }

    #[tokio::test]
    async fn space_tools_manage_own_space_and_isolate_other_spaces() {
        let (data_dir, project_dir, store, host, mut rx) = make_test_env("tools");
        let space_a = store.create_space("Alpha").unwrap();
        let space_b = store.create_space("Beta").unwrap();
        let bot_a = store
            .ensure_space_bot(
                &space_a.id,
                "vertex",
                "gemini-2.5-pro",
                ThinkingLevel::Medium,
                project_dir.clone(),
            )
            .unwrap();
        let _bot_b = store
            .ensure_space_bot(
                &space_b.id,
                "vertex",
                "gemini-2.5-pro",
                ThinkingLevel::Medium,
                project_dir.clone(),
            )
            .unwrap();

        // Pre-create a session & issue in Space B
        let sess_b = store
            .create_session_in_space(
                &space_b.id,
                None,
                Some("Secret B Session".to_string()),
                "vertex",
                "gemini-2.5-pro",
                project_dir.clone(),
            )
            .unwrap();
        let issue_b = store
            .create_issue(&space_b.id, "Secret B Issue", "desc", IssueStatus::Todo, None)
            .unwrap();

        let ctx_a = tool_ctx(&bot_a.session_id, project_dir.clone());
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
                        "prompt": "Please implement feature X"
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
            if let JarvisStateChange::SendSessionMessage {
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
        let _ = std::fs::remove_dir_all(&project_dir);
    }

    #[tokio::test]
    async fn space_issues_resolves_numbers_space_refs_and_uuids() {
        let (data_dir, project_dir, store, host, _rx) = make_test_env("issue-nums");

        let space_a = store.create_space("Jarvis").unwrap();
        let space_b = store.create_space("OtherSpace").unwrap();
        let bot_a = store
            .ensure_space_bot(
                &space_a.id,
                "vertex",
                "gemini-2.5-pro",
                ThinkingLevel::Medium,
                project_dir.clone(),
            )
            .unwrap();
        let issue_b = store
            .create_issue(&space_b.id, "B Issue 1", "secret", IssueStatus::Todo, None)
            .unwrap();
        assert_eq!(issue_b.number, 1);

        let ctx_a = tool_ctx(&bot_a.session_id, project_dir.clone());
        let issues_tool = host.tools.get("space_issues").unwrap();

        // Create #1 and #2 in Space A ("Jarvis")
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
        assert_eq!(v1["issue"]["ref"], "#Jarvis/1");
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
        assert_eq!(v2["issue"]["ref"], "#Jarvis/2");

        // `list` returns `number` and `ref`
        let list_res = issues_tool
            .execute(&mk_call("l1", "space_issues", json!({ "action": "list" })), &ctx_a)
            .await
            .unwrap();
        assert!(!list_res.is_error);
        let list_v: serde_json::Value = serde_json::from_str(&result_text(&list_res)).unwrap();
        let listed = list_v["issues"].as_array().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().any(|i| i["number"] == 1 && i["ref"] == "#Jarvis/1"));
        assert!(listed.iter().any(|i| i["number"] == 2 && i["ref"] == "#Jarvis/2"));

        // `get` by canonical `#<space_name>/<N>` (case-insensitive)
        let get_canonical = issues_tool
            .execute(
                &mk_call("g0", "space_issues", json!({ "action": "get", "issue_id": "#jArViS/1" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!get_canonical.is_error, "{}", result_text(&get_canonical));
        let gcv: serde_json::Value = serde_json::from_str(&result_text(&get_canonical)).unwrap();
        assert_eq!(gcv["issue"]["id"], issue1_uuid);
        assert_eq!(gcv["issue"]["number"], 1);
        assert_eq!(gcv["issue"]["ref"], "#Jarvis/1");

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
        assert_eq!(gv["issue"]["ref"], "#Jarvis/1");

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

        // `update` by legacy case-insensitive `<space_name>#N` (`"jArViS#1"`)
        let upd_res = issues_tool
            .execute(
                &mk_call(
                    "u1",
                    "space_issues",
                    json!({
                        "action": "update",
                        "issue_id": "jArViS#1",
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
        assert_eq!(uv["issue"]["ref"], "#Jarvis/1");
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
        assert_eq!(mv_v["ref"], "#Jarvis/1");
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

        // Reject unknown/invalid number (`#99`, `99`, `#Jarvis/99`, `Jarvis#99`, `#/1`, `#0`, `0`, `#abc`)
        for bad_ref in ["#99", "99", "#Jarvis/99", "Jarvis#99", "#/1", "#0", "0", "#abc"] {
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
        assert_eq!(dv["ref"], "#Jarvis/2");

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
        assert_eq!(v3["issue"]["ref"], "#Jarvis/3");

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&project_dir);
    }

    #[tokio::test]
    async fn space_issues_ordering_and_position_aware_move_and_reorder() {
        let (data_dir, project_dir, store, host, _rx) = make_test_env("space_issues_ordering");
        let space = store.create_space("Board").unwrap();
        let bot = store
            .ensure_space_bot(
                &space.id,
                "demo",
                "demo-model",
                ThinkingLevel::Medium,
                project_dir.clone(),
            )
            .unwrap();
        let ctx = tool_ctx(&bot.session_id, project_dir.clone());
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
        let _ = std::fs::remove_dir_all(&project_dir);
    }

    #[tokio::test]
    async fn space_issues_bot_mutations_do_not_enqueue_self_notifications() {
        let (data_dir, project_dir, store, host, _rx) =
            make_test_env("space_issues_no_self_notify");

        let space = store.create_space("BotOwned").unwrap();
        let bot = store
            .ensure_space_bot(
                &space.id,
                "openai",
                "gpt-4o",
                ThinkingLevel::Medium,
                project_dir.clone(),
            )
            .unwrap();

        let issues_tool = host.tools.get("space_issues").unwrap();
        let ctx = tool_ctx(&bot.session_id, project_dir.clone());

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
        let _ = std::fs::remove_dir_all(&project_dir);
    }

    #[tokio::test]
    async fn space_bot_gate_allows_own_plugins_and_isolates_other_plugins() {
        let (data_dir, project_dir, store, _host, _rx) = make_test_env("plugins_gate");
        let space_a = store.create_space("Alpha").unwrap();
        let space_b = store.create_space("Beta").unwrap();

        let bot_a = store
            .ensure_space_bot(
                &space_a.id,
                "vertex",
                "gemini-2.5-pro",
                ThinkingLevel::Medium,
                project_dir.clone(),
            )
            .unwrap();
        let bot_b = store
            .ensure_space_bot(
                &space_b.id,
                "vertex",
                "gemini-2.5-pro",
                ThinkingLevel::Medium,
                project_dir.clone(),
            )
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
        let _ = std::fs::remove_dir_all(&project_dir);
    }

    #[tokio::test]
    async fn regular_space_session_gets_space_issues_not_space_sessions_and_isolates_spaces() {
        let (data_dir, project_dir, store, host, mut rx) =
            make_test_env("regular_session_space_issues");
        let space_a = store.create_space("Alpha").unwrap();
        let space_b = store.create_space("Beta").unwrap();
        let bot_a = store
            .ensure_space_bot(
                &space_a.id,
                "vertex",
                "gemini-2.5-pro",
                ThinkingLevel::Medium,
                project_dir.clone(),
            )
            .unwrap();
        let sess_a = store
            .create_session_in_space(
                &space_a.id,
                None,
                Some("Auth Refactor".to_string()),
                "vertex",
                "gemini-2.5-pro",
                project_dir.clone(),
            )
            .unwrap();
        let sess_a_untitled = store
            .create_session_in_space(
                &space_a.id,
                None,
                None,
                "vertex",
                "gemini-2.5-pro",
                project_dir.clone(),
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

        // Root Jarvis bot still cannot see or call `space_issues`.
        let mut call_root_issues = mk_call("h3", "space_issues", json!({ "action": "list" }));
        assert!(matches!(
            hook.before_tool_call(BUILTIN_JARVIS_SESSION_ID, &mut call_root_issues)
                .await
                .unwrap(),
            HookAction::Block(_)
        ));

        let issues_tool = host.tools.get("space_issues").unwrap();
        let ctx_sess = tool_ctx(&sess_a.id, project_dir.clone());
        let ctx_untitled = tool_ctx(&sess_a_untitled.id, project_dir.clone());
        let ctx_bot = tool_ctx(&bot_a.session_id, project_dir.clone());
        let ctx_root = tool_ctx(BUILTIN_JARVIS_SESSION_ID, project_dir.clone());

        // Root session rejected at tool level too.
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
                        "body": "Triaged by **Space Manager**."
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
            if matches!(ev, JarvisStateChange::IssuesUpdated) {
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
        let _ = std::fs::remove_dir_all(&project_dir);
    }

    #[tokio::test]
    async fn space_bot_custom_plugins_gate_and_policy_enforce_isolation_and_hook_confirmation() {
        use jarvis_core::{
            PermissionMode, RuleOutcome, ToolRisk, evaluate_deterministic_with_context,
        };

        let data_dir = std::env::temp_dir().join(format!("jarvis-sb-custom-{}", jarvis_core::new_id()));
        let project_dir = std::env::temp_dir().join(format!("jarvis-sb-proj-{}", jarvis_core::new_id()));
        std::fs::create_dir_all(&project_dir).unwrap();
        let store = SessionStore::open(&data_dir).unwrap();

        let space_a = store.create_space("Space A").unwrap();
        let space_b = store.create_space("Space B").unwrap();
        let bot_a = store
            .ensure_space_bot(
                &space_a.id,
                "p",
                "m",
                jarvis_core::ThinkingLevel::Off,
                project_dir.clone(),
            )
            .unwrap();
        let bot_b = store
            .ensure_space_bot(
                &space_b.id,
                "p",
                "m",
                jarvis_core::ThinkingLevel::Off,
                project_dir.clone(),
            )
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
                        &bot_a.working_dir,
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
                    &bot_a.working_dir,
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
        let _ = std::fs::remove_dir_all(&project_dir);
    }

    #[tokio::test]
    async fn space_sessions_archive_and_delete_emit_cancel_session_and_drain_pending() {
        let (data_dir, project_dir, store, host, mut rx) = make_test_env("sb_cancel_session");
        let space = store.create_space("Cancel Space").unwrap();
        let bot = store
            .ensure_space_bot(
                &space.id,
                "vertex",
                "gemini-2.5-pro",
                jarvis_core::ThinkingLevel::Off,
                project_dir.clone(),
            )
            .unwrap();
        let tool = host.tools.get("space_sessions").unwrap();
        let tctx = tool_ctx(&bot.session_id, project_dir.clone());

        let s_archive = store
            .create_session_in_space(
                &space.id,
                None,
                Some("To Archive".into()),
                "vertex",
                "gemini-2.5-pro",
                project_dir.clone(),
            )
            .unwrap();
        store
            .enqueue_pending_message(
                &s_archive.id,
                &jarvis_core::Message::new(
                    jarvis_core::Role::User,
                    vec![jarvis_core::ContentBlock::Text {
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
            if matches!(ev, JarvisStateChange::CancelSession { ref session_id } if session_id == &s_archive.id)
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
                None,
                Some("To Delete".into()),
                "vertex",
                "gemini-2.5-pro",
                project_dir.clone(),
            )
            .unwrap();
        store
            .enqueue_pending_message(
                &s_delete.id,
                &jarvis_core::Message::new(
                    jarvis_core::Role::User,
                    vec![jarvis_core::ContentBlock::Text {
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
            if matches!(ev, JarvisStateChange::CancelSession { ref session_id } if session_id == &s_delete.id)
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
        let _ = std::fs::remove_dir_all(&project_dir);
    }

    #[tokio::test]
    async fn space_sessions_runtime_id_round_trips_through_create_get_list() {
        let (data_dir, project_dir, store, host, _rx) = make_test_env("sb_runtime_id");
        let space = store.create_space("Runtime Space").unwrap();
        let bot = store
            .ensure_space_bot(
                &space.id,
                "vertex",
                "gemini-2.5-pro",
                jarvis_core::ThinkingLevel::Off,
                project_dir.clone(),
            )
            .unwrap();
        let tool = host.tools.get("space_sessions").unwrap();
        let tctx = tool_ctx(&bot.session_id, project_dir.clone());

        // 1. Create without runtime_id -> defaults to "native"
        let res_default = tool
            .execute(
                &mk_call(
                    "c1",
                    "space_sessions",
                    json!({"action": "create", "title": "Default RT"}),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res_default.is_error, "{}", result_text(&res_default));
        let v_default: serde_json::Value =
            serde_json::from_str(&result_text(&res_default)).unwrap();
        assert_eq!(v_default["session"]["runtime_id"], "native");

        // 2. Create with explicit runtime_id
        let res_ext = tool
            .execute(
                &mk_call(
                    "c2",
                    "space_sessions",
                    json!({"action": "create", "title": "Ext RT", "runtime_id": "claude-code"}),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res_ext.is_error, "{}", result_text(&res_ext));
        let v_ext: serde_json::Value = serde_json::from_str(&result_text(&res_ext)).unwrap();
        let ext_id = v_ext["session"]["id"].as_str().unwrap().to_string();
        assert_eq!(v_ext["session"]["runtime_id"], "claude-code");

        // 3. Get returns runtime_id
        let res_get = tool
            .execute(
                &mk_call(
                    "g1",
                    "space_sessions",
                    json!({"action": "get", "session_id": ext_id}),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res_get.is_error, "{}", result_text(&res_get));
        let v_get: serde_json::Value = serde_json::from_str(&result_text(&res_get)).unwrap();
        assert_eq!(v_get["session"]["runtime_id"], "claude-code");

        // 4. List returns runtime_id for every session
        let res_list = tool
            .execute(&mk_call("l1", "space_sessions", json!({"action": "list"})), &tctx)
            .await
            .unwrap();
        assert!(!res_list.is_error, "{}", result_text(&res_list));
        let v_list: serde_json::Value = serde_json::from_str(&result_text(&res_list)).unwrap();
        let sessions = v_list["sessions"].as_array().unwrap();
        let found_ext = sessions
            .iter()
            .find(|s| s["id"].as_str() == Some(ext_id.as_str()))
            .expect("ext session should appear in list");
        assert_eq!(found_ext["runtime_id"], "claude-code");
        assert_eq!(
            store.get_session(&ext_id).unwrap().unwrap().runtime_id,
            "claude-code"
        );

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&project_dir);
    }
}
