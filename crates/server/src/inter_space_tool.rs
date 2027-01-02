//! `space_message` MCP tool: peer message passing between Space Maintainers and the Horsie root bot
//! with strict access control, space isolation, and rolling-window loop protection.

use crate::ti_tools::{TiAdminContext, TiStateChange};
use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;
use horsie_core::{
    Extension, ExtensionContext, InboxSeverity, PermissionMode, ROOT_SPACE_ID, Result, RuleOutcome,
    SpaceMeta, Tool, ToolCall, ToolContext, ToolDefinition, ToolResult, ToolRisk, new_id,
};
use horsie_extensions::{
    CheckedInsertOptions, DEFAULT_COMMS_LIST_LIMIT, INTER_SPACE_HOP_WINDOW_SECS,
    InsertInterSpaceMessageError, InterSpaceMessageKind, MAX_COMMS_LIST_LIMIT,
    MAX_INTER_SPACE_HOPS, NewInterSpaceMessage, SessionStore,
};

pub const SPACE_MESSAGE_TOOL_NAME: &str = "space_message";
pub const SPACE_MESSAGE_SOURCE: &str = "inter_space";
pub const SPACE_MESSAGE_EVENT_TYPE: &str = "space_message";
pub const SPACE_MESSAGE_LOOP_ALERT_EVENT_TYPE: &str = "space_message_loop_blocked";

pub const SPACE_MESSAGE_ACCESS_DENIED: &str =
    "Tool `space_message` is only available to Space Maintainer bots and the built-in Horsie root bot.";

/// Resolved sender identity for a `space_message` tool call.
#[derive(Debug, Clone)]
pub struct SpaceMessageCaller {
    pub space_id: String,
    pub space_name: String,
    pub bot_id: String,
    pub bot_name: String,
    pub is_ti_bot: bool,
}

/// Authorizes `session_id` for `space_message`.
///
/// Allowed ONLY for Space Maintainers (including the built-in Horsie root bot, which maintains the
/// root space). Coding sessions, legacy non-maintainer bots, and orphan sessions are rejected.
pub fn resolve_space_message_caller(
    store: &SessionStore,
    session_id: &str,
) -> std::result::Result<SpaceMessageCaller, String> {
    let identity = store
        .resolve_session_identity(session_id)
        .ok()
        .flatten()
        .ok_or_else(|| SPACE_MESSAGE_ACCESS_DENIED.to_string())?;
    match identity.caller_scope() {
        horsie_core::CallerScope::RootAdmin { bot_id } => {
            let space_name = store
                .get_space(ROOT_SPACE_ID)
                .ok()
                .flatten()
                .map(|s| s.name)
                .unwrap_or_else(|| "Ti".to_string());
            let (bot_id, bot_name) = store
                .get_space_bot(ROOT_SPACE_ID)
                .ok()
                .flatten()
                .map(|b| (b.id, b.name))
                .unwrap_or_else(|| (bot_id, "Ti".to_string()));
            Ok(SpaceMessageCaller {
                space_id: ROOT_SPACE_ID.to_string(),
                space_name,
                bot_id,
                bot_name,
                is_ti_bot: true,
            })
        }
        horsie_core::CallerScope::SpaceMaintainer { space_id, bot_id } => {
            let bot = store
                .get_bot(&bot_id)
                .ok()
                .flatten()
                .ok_or_else(|| SPACE_MESSAGE_ACCESS_DENIED.to_string())?;
            let space_name = store
                .get_space(&space_id)
                .ok()
                .flatten()
                .map(|s| s.name)
                .unwrap_or_else(|| space_id.clone());
            Ok(SpaceMessageCaller {
                space_id,
                space_name,
                bot_id: bot.id,
                bot_name: bot.name,
                is_ti_bot: false,
            })
        }
        horsie_core::CallerScope::SpaceCoding { .. }
        | horsie_core::CallerScope::LegacyBotOnly { .. } => {
            Err(SPACE_MESSAGE_ACCESS_DENIED.to_string())
        }
    }
}

fn str_arg<'a>(call: &'a ToolCall, key: &str) -> Option<&'a str> {
    call.arguments
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn parse_send_kind(raw: &str) -> std::result::Result<InterSpaceMessageKind, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "request" => Ok(InterSpaceMessageKind::Request),
        "reply" => Ok(InterSpaceMessageKind::Reply),
        "info" => Ok(InterSpaceMessageKind::Info),
        other => Err(format!(
            "Invalid 'kind' '{other}': expected one of request, reply, or info."
        )),
    }
}

fn parse_severity(
    raw: Option<&str>,
    kind: InterSpaceMessageKind,
) -> std::result::Result<InboxSeverity, String> {
    let Some(raw) = raw else {
        return Ok(match kind {
            InterSpaceMessageKind::Request => InboxSeverity::Urgent,
            InterSpaceMessageKind::Reply | InterSpaceMessageKind::Info => InboxSeverity::Info,
            _ => InboxSeverity::Info,
        });
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "info" => Ok(InboxSeverity::Info),
        "warning" => Ok(InboxSeverity::Warning),
        "urgent" => Ok(InboxSeverity::Urgent),
        other => Err(format!(
            "Invalid 'severity' '{other}': expected one of info, warning, or urgent."
        )),
    }
}

fn resolve_target_space(
    store: &SessionStore,
    to_space_id: Option<&str>,
    to_space_name: Option<&str>,
) -> std::result::Result<SpaceMeta, String> {
    if let Some(id) = to_space_id {
        return store
            .get_space(id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Target space '{id}' not found."));
    }
    if let Some(name) = to_space_name {
        let matches: Vec<SpaceMeta> = store
            .list_spaces()
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|s| s.name.eq_ignore_ascii_case(name))
            .collect();
        return match matches.len() {
            0 => Err(format!("Target space named '{name}' not found.")),
            1 => Ok(matches.into_iter().next().unwrap()),
            _ => Err(format!(
                "Target space name '{name}' is ambiguous ({} matches). Pass `to_space_id` instead.",
                matches.len()
            )),
        };
    }
    Err("Either `to_space_id` or `to_space_name` is required.".to_string())
}

fn json_ok(call: &ToolCall, value: serde_json::Value) -> ToolResult {
    ToolResult::text(&call.id, &call.name, serde_json::to_string_pretty(&value).unwrap_or_default())
}

pub struct SpaceMessageTool {
    admin: Arc<TiAdminContext>,
}

impl SpaceMessageTool {
    pub fn new(admin: Arc<TiAdminContext>) -> Self {
        Self { admin }
    }

    fn handle_list_spaces(&self, call: &ToolCall, caller: &SpaceMessageCaller) -> ToolResult {
        let spaces = match self.admin.store.list_spaces() {
            Ok(s) => s,
            Err(e) => return ToolResult::error(&call.id, &call.name, e.to_string()),
        };

        let mut directory = Vec::new();
        for space in spaces {
            let maintainer = self
                .admin
                .store
                .get_space_bot(&space.id)
                .ok()
                .flatten();
            let Some(bot) = maintainer else {
                continue;
            };
            directory.push(json!({
                "space_id": space.id,
                "name": space.name,
                "icon": bot.icon,
                "tags": space.tags,
                "maintainer_name": bot.name,
                "is_self": space.id == caller.space_id,
            }));
        }

        json_ok(call, json!({ "spaces": directory }))
    }

    fn handle_send(&self, call: &ToolCall, caller: &SpaceMessageCaller) -> ToolResult {
        let err = |msg: String| ToolResult::error(&call.id, &call.name, msg);

        let target = match resolve_target_space(
            &self.admin.store,
            str_arg(call, "to_space_id"),
            str_arg(call, "to_space_name"),
        ) {
            Ok(s) => s,
            Err(e) => return err(e),
        };

        if target.id == caller.space_id {
            return err(format!(
                "Cannot send a `space_message` to your own space ('{}').",
                caller.space_name
            ));
        }

        let target_maintainer = match self.admin.store.get_space_bot(&target.id) {
            Ok(Some(bot)) => bot,
            Ok(None) => {
                return err(format!(
                    "Target space '{}' has no active Space Maintainer bot.",
                    target.name
                ));
            }
            Err(e) => return err(e.to_string()),
        };

        if target_maintainer.paused {
            return err(format!(
                "Target maintainer '{}' ({}) is paused. Message was not sent or logged.",
                target_maintainer.name, target.name
            ));
        }

        let kind_raw = str_arg(call, "kind").unwrap_or("info");
        let kind = match parse_send_kind(kind_raw) {
            Ok(k) => k,
            Err(e) => return err(e),
        };

        let severity = match parse_severity(str_arg(call, "severity"), kind) {
            Ok(s) => s,
            Err(e) => return err(e),
        };

        let Some(body) = str_arg(call, "body") else {
            return err("`body` is required and must not be empty.".to_string());
        };
        let subject = str_arg(call, "subject").unwrap_or("").to_string();

        let message_id = new_id();
        let requested_thread_id = str_arg(call, "thread_id");
        let thread_id = requested_thread_id
            .map(ToString::to_string)
            .unwrap_or_else(|| message_id.clone());

        // Atomically verify thread participation, rolling-window thread hop cap, and
        // unordered space-pair hop cap, then insert inside a single `IMMEDIATE` write_tx.
        let record = match self.admin.store.insert_inter_space_message_checked(
            NewInterSpaceMessage {
                id: Some(message_id.clone()),
                thread_id: Some(thread_id.clone()),
                from_space_id: caller.space_id.clone(),
                from_bot_id: Some(caller.bot_id.clone()),
                to_space_id: target.id.clone(),
                to_bot_id: Some(target_maintainer.id.clone()),
                kind,
                subject: subject.clone(),
                body: body.to_string(),
                hop_count: 1,
            },
            CheckedInsertOptions {
                enforce_participants: !caller.is_ti_bot,
                enforce_hop_limits: true,
            },
        ) {
            Ok(r) => r,
            Err(InsertInterSpaceMessageError::NotParticipant { thread_id, .. }) => {
                return err(format!(
                    "Access denied: cannot send into existing thread '{thread_id}' because both '{}' and '{}' must already be participants.",
                    caller.space_name, target.name
                ));
            }
            Err(InsertInterSpaceMessageError::ThreadHopLimitExceeded {
                thread_id,
                existing_hops,
                max_hops,
            }) => {
                self.notify_ti_loop_guard(
                    caller,
                    &target,
                    kind,
                    &thread_id,
                    existing_hops,
                    max_hops,
                    "thread",
                );
                return err(format!(
                    "Loop guard blocked delivery: thread '{thread_id}' already has {existing_hops} hops \
                     within the last {} minutes (limit: {max_hops}). \
                     The Horsie root bot has been alerted with a warning notification.",
                    INTER_SPACE_HOP_WINDOW_SECS / 60
                ));
            }
            Err(InsertInterSpaceMessageError::PairHopLimitExceeded {
                existing_hops,
                max_hops,
                ..
            }) => {
                self.notify_ti_loop_guard(
                    caller,
                    &target,
                    kind,
                    &thread_id,
                    existing_hops,
                    max_hops,
                    "space_pair",
                );
                return err(format!(
                    "Loop guard blocked delivery: space pair '{}' ↔ '{}' already has {existing_hops} messages \
                     within the last {} minutes (limit: {max_hops}). \
                     The Horsie root bot has been alerted with a warning notification.",
                    caller.space_name,
                    target.name,
                    INTER_SPACE_HOP_WINDOW_SECS / 60
                ));
            }
            Err(InsertInterSpaceMessageError::Storage(e)) => return err(e.to_string()),
        };

        let hop_count = record.hop_count;

        let title = if subject.is_empty() {
            format!("[{}] {}", caller.space_name, kind.as_str())
        } else {
            format!("[{}] {}", caller.space_name, subject)
        };
        let inbox_body = format!(
            "Message from {} (maintainer of '{}', space_id: `{}`)\n\
             Kind: `{}` | Thread: `{}` | Hop: {hop_count}/{MAX_INTER_SPACE_HOPS}\n\n\
             {body}\n\n\
             To reply, call `space_message` with `action: \"send\"`, `to_space_id: \"{}\"`, \
             `kind: \"reply\"`, `thread_id: \"{}\"`, and your response.",
            caller.bot_name,
            caller.space_name,
            caller.space_id,
            kind.as_str(),
            thread_id,
            caller.space_id,
            thread_id,
        );
        let metadata = json!({
            "message_id": record.id,
            "thread_id": record.thread_id,
            "from_space_id": caller.space_id,
            "from_space_name": caller.space_name,
            "from_bot_id": caller.bot_id,
            "from_bot_name": caller.bot_name,
            "to_space_id": target.id,
            "to_space_name": target.name,
            "kind": kind.as_str(),
            "subject": subject,
            "body": body,
            "hop_count": hop_count,
        });

        let inbox_msg = match self.admin.store.enqueue_bot_inbox_message(
            &target_maintainer.id,
            SPACE_MESSAGE_SOURCE,
            SPACE_MESSAGE_EVENT_TYPE,
            severity,
            &title,
            &inbox_body,
            &metadata.to_string(),
        ) {
            Ok(Some(m)) => m,
            Ok(None) => {
                // Concurrent pause/delete race: roll back the inserted message so no phantom row
                // remains or burns a hop.
                let _ = self.admin.store.delete_inter_space_message(&record.id);
                return err(format!(
                    "Target maintainer '{}' ({}) could not receive the message (paused or removed).",
                    target_maintainer.name, target.name
                ));
            }
            Err(e) => {
                let _ = self.admin.store.delete_inter_space_message(&record.id);
                return err(e.to_string());
            }
        };

        self.admin.emit(TiStateChange::InterSpaceMessageCreated {
            message: record.clone(),
        });
        self.admin.emit(TiStateChange::BotInboxUpdated {
            bot_id: target_maintainer.id.clone(),
        });

        json_ok(
            call,
            json!({
                "sent": true,
                "message_id": record.id,
                "thread_id": record.thread_id,
                "from_space_id": caller.space_id,
                "to_space_id": target.id,
                "to_space_name": target.name,
                "kind": kind.as_str(),
                "severity": inbox_msg.severity,
                "hop_count": hop_count,
                "inbox_message_id": inbox_msg.id,
            }),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn notify_ti_loop_guard(
        &self,
        caller: &SpaceMessageCaller,
        target: &SpaceMeta,
        kind: InterSpaceMessageKind,
        thread_id: &str,
        existing_hops: usize,
        max_hops: usize,
        scope: &str,
    ) {
        if let Ok(Some(ti_bot)) = self.admin.store.get_space_bot(ROOT_SPACE_ID) {
            let alert_title = format!(
                "Inter-space loop guard blocked {scope} ({} ↔ {})",
                caller.space_name, target.name
            );
            let alert_body = format!(
                "Refused to deliver a `{}` message from '{}' ({}) to '{}' ({}) on thread `{thread_id}`: \
                 {scope} already has {existing_hops} messages within the last {} minutes (max {max_hops}).",
                kind.as_str(),
                caller.space_name,
                caller.space_id,
                target.name,
                target.id,
                INTER_SPACE_HOP_WINDOW_SECS / 60,
            );
            let alert_meta = json!({
                "scope": scope,
                "thread_id": thread_id,
                "from_space_id": caller.space_id,
                "from_space_name": caller.space_name,
                "to_space_id": target.id,
                "to_space_name": target.name,
                "existing_hops": existing_hops,
                "max_hops": max_hops,
            });
            if let Ok(Some(_)) = self.admin.store.enqueue_bot_inbox_message(
                &ti_bot.id,
                SPACE_MESSAGE_SOURCE,
                SPACE_MESSAGE_LOOP_ALERT_EVENT_TYPE,
                InboxSeverity::Warning,
                &alert_title,
                &alert_body,
                &alert_meta.to_string(),
            ) {
                self.admin.emit(TiStateChange::BotInboxUpdated {
                    bot_id: ti_bot.id,
                });
            }
        }
    }

    fn handle_list_thread(&self, call: &ToolCall, caller: &SpaceMessageCaller) -> ToolResult {
        let err = |msg: String| ToolResult::error(&call.id, &call.name, msg);
        let Some(thread_id) = str_arg(call, "thread_id") else {
            return err("`thread_id` is required for `list_thread`.".to_string());
        };

        let participants = match self
            .admin
            .store
            .get_inter_space_thread_participants(thread_id)
        {
            Ok(p) => p,
            Err(e) => return err(e.to_string()),
        };

        if participants.is_empty() {
            return json_ok(call, json!({ "thread_id": thread_id, "messages": [] }));
        }

        if !caller.is_ti_bot && !participants.iter().any(|p| p == &caller.space_id) {
            return err(format!(
                "Access denied: space '{}' is not a participant in thread '{thread_id}'.",
                caller.space_name
            ));
        }

        let limit = call
            .arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).clamp(1, MAX_COMMS_LIST_LIMIT))
            .unwrap_or(DEFAULT_COMMS_LIST_LIMIT);

        let messages = match self
            .admin
            .store
            .list_inter_space_messages(None, Some(thread_id), limit)
        {
            Ok(m) => m,
            Err(e) => return err(e.to_string()),
        };

        json_ok(
            call,
            json!({
                "thread_id": thread_id,
                "participants": participants,
                "messages": messages,
            }),
        )
    }
}

#[async_trait]
impl Tool for SpaceMessageTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: SPACE_MESSAGE_TOOL_NAME.to_string(),
            description: "Peer message passing between Space Maintainer bots and the built-in Ti \
                bot. Messages are delivered immediately to the target bot's inbox regardless of \
                kind (`request`, `reply`, or `info`) without waiting for periodic digests. \
                Preserves strict workspace/data isolation: never exposes another space's \
                files, memory, issues, or sessions. Supports `list_spaces`, `send`, and \
                `list_thread`. Loop-guarded at 10 hops per thread (24 per space pair) within 30 minutes."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list_spaces", "send", "list_thread"],
                        "description": "Operation to perform."
                    },
                    "to_space_id": {
                        "type": "string",
                        "description": "Target space ID (for `send`)."
                    },
                    "to_space_name": {
                        "type": "string",
                        "description": "Target space name, resolved case-insensitively (for `send`, when `to_space_id` is omitted)."
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["request", "reply", "info"],
                        "description": "Message kind for `send` (default: `info`)."
                    },
                    "subject": {
                        "type": "string",
                        "description": "Optional short subject line for `send`."
                    },
                    "body": {
                        "type": "string",
                        "description": "Message body text (required for `send`)."
                    },
                    "thread_id": {
                        "type": "string",
                        "description": "Optional thread ID for replying (`send`) or reading (`list_thread`)."
                    },
                    "severity": {
                        "type": "string",
                        "enum": ["info", "warning", "urgent"],
                        "description": "Optional inbox severity override for `send` (default: `urgent` for `request`, `info` for `reply`/`info`). All `space_message` kinds wake the target bot immediately unless muted."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Optional maximum messages to return for `list_thread` (default: 100, max: 500)."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    fn risk(&self) -> ToolRisk {
        ToolRisk::Mutating
    }

    fn permission_rule(&self, _mode: PermissionMode, call: &ToolCall) -> Option<RuleOutcome> {
        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        match action {
            "list_spaces" | "send" | "list_thread" => Some(RuleOutcome::Allow(
                "Loop-guarded inter-space message passing auto-approved".to_string(),
            )),
            _ => None,
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let caller = match resolve_space_message_caller(&self.admin.store, &ctx.session_id) {
            Ok(c) => c,
            Err(reason) => return Ok(ToolResult::error(&call.id, &call.name, reason)),
        };

        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        Ok(match action {
            "list_spaces" => self.handle_list_spaces(call, &caller),
            "send" => self.handle_send(call, &caller),
            "list_thread" => self.handle_list_thread(call, &caller),
            other => ToolResult::error(
                &call.id,
                &call.name,
                format!("Unknown action '{other}': expected list_spaces, send, or list_thread."),
            ),
        })
    }
}

pub struct InterSpaceExtension {
    admin: Arc<TiAdminContext>,
}

impl InterSpaceExtension {
    pub fn new(admin: Arc<TiAdminContext>) -> Self {
        Self { admin }
    }
}

impl Extension for InterSpaceExtension {
    fn id(&self) -> &str {
        "ti.extension.inter_space"
    }

    fn name(&self) -> &str {
        "Inter-Space Messaging"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_tool(Arc::new(SpaceMessageTool::new(self.admin.clone())));
        Ok(())
    }
}
