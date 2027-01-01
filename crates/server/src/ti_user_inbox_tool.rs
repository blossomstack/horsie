use crate::ti_tools::{TiAdminContext, TiStateChange};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use horsie_core::policy::RuleOutcome;
use horsie_core::{
    CallerScope, Extension, ExtensionContext, PermissionMode, ROOT_SPACE_ID, Result, Tool,
    ToolCall, ToolContext, ToolDefinition, ToolResult, ToolRisk,
};
use horsie_extensions::{
    SessionStore, UpdateUserInboxItem, UpsertUserInboxItem, UserInboxContent, UserInboxItemRecord,
    UserInboxItemType, UserInboxKind, UserInboxQuestion, UserInboxStatus, UserInboxUrgency,
    is_reserved_transient_dedup_key,
};

pub const TI_USER_INBOX_TOOL_NAME: &str = "horsie_user_inbox";

/// Resolved caller identity for `ti_user_inbox`.
#[derive(Debug, Clone)]
pub(crate) struct UserInboxCaller {
    pub space_id: String,
    pub bot_id: Option<String>,
    pub is_ti_bot: bool,
}

/// Resolves the authorized caller for a `ti_user_inbox` call from `session_id`.
///
/// Space Maintainers, the built-in Horsie root bot (root space maintainer), and coding sessions in any
/// space are allowed. Non-maintainer bots and orphan sessions outside any space are blocked.
pub(crate) fn resolve_ti_user_inbox_caller(
    store: &SessionStore,
    session_id: &str,
) -> std::result::Result<UserInboxCaller, String> {
    let Some(identity) = store.resolve_session_identity(session_id).ok().flatten() else {
        return Err(
            "Tool `ti_user_inbox` is only available to Space Maintainers, the built-in Horsie root bot, and coding sessions belonging to a space."
                .to_string(),
        );
    };
    match identity.caller_scope() {
        CallerScope::RootAdmin { bot_id } => Ok(UserInboxCaller {
            space_id: ROOT_SPACE_ID.to_string(),
            bot_id: Some(bot_id),
            is_ti_bot: true,
        }),
        CallerScope::SpaceMaintainer { space_id, bot_id } => Ok(UserInboxCaller {
            space_id,
            bot_id: Some(bot_id),
            is_ti_bot: false,
        }),
        CallerScope::SpaceCoding { space_id } => {
            let fallback_bot_id = store
                .get_space_bot(&space_id)
                .ok()
                .flatten()
                .map(|b| b.id);
            Ok(UserInboxCaller {
                space_id,
                bot_id: fallback_bot_id,
                is_ti_bot: false,
            })
        }
        CallerScope::LegacyBotOnly { .. } => Err(
            "Tool `ti_user_inbox` is only available to Space Maintainers, the built-in Horsie root bot, and coding sessions belonging to a space."
                .to_string(),
        ),
    }
}

fn item_to_json(item: &UserInboxItemRecord) -> Value {
    json!({
        "id": item.id,
        "space_id": item.space_id,
        "space_name": item.space_name,
        "space_icon": item.space_icon,
        "bot_id": item.bot_id,
        "session_id": item.session_id,
        "title": item.title,
        "summary": item.summary,
        "kind": item.kind.as_str(),
        "urgency": item.urgency.as_str(),
        "status": item.status.as_str(),
        "link": item.link,
        "resolution_note": item.resolution_note,
        "dedup_key": item.dedup_key,
        "created_at": item.created_at,
        "updated_at": item.updated_at,
        "resolved_at": item.resolved_at,
        "type": item.item_type.as_str(),
        "questions": item.questions,
        "answers": item.answers,
        "legacy": item.legacy,
    })
}

/// Parses v2 `type` + `questions` for create/upsert. `Ok(None)` = legacy item (neither given).
/// Accepts `default` as a string or an array of option ids.
fn parse_content(args: &Value) -> std::result::Result<Option<UserInboxContent>, String> {
    let raw_type = args.get("type").and_then(|v| v.as_str());
    let raw_questions = args.get("questions").filter(|v| !v.is_null());
    let item_type = match raw_type {
        Some(raw) => Some(
            UserInboxItemType::parse(raw)
                .ok_or_else(|| format!("Invalid type '{raw}': expected 'fyi' or 'question'."))?,
        ),
        None if raw_questions.is_some() => Some(UserInboxItemType::Question),
        None => None,
    };
    let Some(item_type) = item_type else {
        return Ok(None);
    };
    let questions = match raw_questions {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for (i, q) in items.iter().enumerate() {
                let mut q = q.clone();
                if let Some(obj) = q.as_object_mut()
                    && let Some(Value::String(d)) = obj.get("default").cloned()
                {
                    obj.insert("default".to_string(), json!([d]));
                }
                let parsed: UserInboxQuestion = serde_json::from_value(q)
                    .map_err(|e| format!("Invalid questions[{i}]: {e}"))?;
                out.push(parsed);
            }
            out
        }
        Some(_) => return Err("Argument 'questions' must be an array.".to_string()),
    };
    Ok(Some(UserInboxContent {
        item_type,
        questions,
        system: false,
    }))
}

pub struct TiUserInboxTool {
    admin: Arc<TiAdminContext>,
}

impl TiUserInboxTool {
    pub fn new(admin: Arc<TiAdminContext>) -> Self {
        Self { admin }
    }
}

#[async_trait]
impl Tool for TiUserInboxTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: TI_USER_INBOX_TOOL_NAME.to_string(),
            description: "Post, update, list, resolve, or dismiss items in the user's cross-space \
                **User Inbox (\"For Me\")** when something is waiting on the user. Every item has a `type`:\n\
                - `question` (preferred for anything you need decided): one or more `questions`, each with \
                concrete `options` (2–6) the user taps. Ask ONE question per decision, with short option \
                labels. Don't pack several decisions into prose in `summary`: make each a question. The user \
                can answer with \"Other…\" free text unless `allow_other` is false. Partial answers are saved; \
                when every question is answered you get a `user_inbox_resolved` event whose metadata has \
                `answers: [{question_id, option_ids, option_labels, other_text}]` plus the user's `note`, so \
                act on the ids, not on prose. `action: resolved` with `complete: false` means the user \
                closed the item without answering (e.g. Done/Dismiss in an older app): ask again or follow up.\n\
                - `fyi`: status updates the user should see but not answer (one \"Got it\" button; you get \
                an `acknowledged` event at low priority).\n\
                Items created without `type`/`questions` are legacy items shown as Done / Not now. \
                `list` returns `type`, `questions` and saved `answers`. Other callers are strictly scoped to \
                their own space; the Horsie root bot can list cross-space."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["upsert", "create", "update", "list", "resolve", "dismiss"],
                        "description": "Operation to perform."
                    },
                    "item_id": {
                        "type": "string",
                        "description": "Target inbox item ID (required for update, resolve, dismiss)."
                    },
                    "space_id": {
                        "type": "string",
                        "description": "Optional space_id (Horsie root bot only for cross-space list/upsert; other callers are strictly scoped to their own space)."
                    },
                    "title": {
                        "type": "string",
                        "description": "Concise action item title (required for upsert/create; optional for update)."
                    },
                    "type": {
                        "type": "string",
                        "enum": ["question", "fyi"],
                        "description": "Item type for upsert/create: 'question' (needs 'questions') or 'fyi' (no questions). Defaults to 'question' when 'questions' is given. Change it only by upserting with the same dedup_key ('update' keeps type and questions)."
                    },
                    "questions": {
                        "type": "array",
                        "description": "For type 'question' (1–10): one entry per decision. Re-upserting with changed questions clears saved answers.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {
                                    "type": "string",
                                    "description": "Stable id, unique within the item ([A-Za-z0-9_.:-], ≤64 chars; default q1, q2…)."
                                },
                                "prompt": {
                                    "type": "string",
                                    "description": "The question itself, one decision."
                                },
                                "options": {
                                    "type": "array",
                                    "description": "2–6 concrete choices (fewer only with allow_other).",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "id": {
                                                "type": "string",
                                                "description": "Stable id, unique within the question (default o1, o2…)."
                                            },
                                            "label": { "type": "string", "description": "Short button label." },
                                            "description": { "type": "string", "description": "Optional one-line detail." }
                                        },
                                        "required": ["label"]
                                    }
                                },
                                "multi": { "type": "boolean", "description": "Allow several options (default false)." },
                                "allow_other": { "type": "boolean", "description": "Allow a free-text \"Other…\" answer (default true)." },
                                "default": {
                                    "type": "array",
                                    "items": { "type": "string" },
                                    "description": "Optional pre-selected option id(s) (one unless multi)."
                                }
                            },
                            "required": ["prompt"]
                        }
                    },
                    "summary": {
                        "type": "string",
                        "description": "Short explanation of what is needed from the user."
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["decision", "approval", "credentials", "review", "action"],
                        "description": "Category of waiting item (default: 'action')."
                    },
                    "urgency": {
                        "type": "string",
                        "enum": ["low", "normal", "high", "urgent"],
                        "description": "Priority level (default: 'normal'). Also used as filter for 'list'."
                    },
                    "status": {
                        "type": "string",
                        "enum": ["open", "done", "dismissed", "all"],
                        "description": "Status filter for 'list' (default: 'open')."
                    },
                    "link": {
                        "type": "string",
                        "description": "Optional deep link (e.g. 'horsie://page/<id>', 'horsie://issue/<Space>/<N>', 'horsie://session/<id>'; legacy 'ti://' links also accepted). Pass empty string on 'update' to clear."
                    },
                    "dedup_key": {
                        "type": "string",
                        "description": "Optional per-space idempotency key for upsert/create: if an open item with the same (space_id, dedup_key) exists, it is updated in place. Prefixes 'approval:' and 'question:' are reserved for system-managed interactive prompts."
                    },
                    "note": {
                        "type": "string",
                        "description": "Optional resolution note for 'resolve' or 'dismiss'."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of items to return for 'list' (default 200, max 500)."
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
            "upsert" | "create" | "update" | "list" | "resolve" | "dismiss" => {
                Some(RuleOutcome::Allow(
                    "Space-isolated ti_user_inbox action auto-approved".to_string(),
                ))
            }
            _ => None,
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(action) = call.arguments.get("action").and_then(|v| v.as_str()) else {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                "Missing required argument 'action'. Must be one of: upsert, create, update, list, resolve, dismiss.",
            ));
        };

        let caller = match resolve_ti_user_inbox_caller(&self.admin.store, &ctx.session_id) {
            Ok(c) => c,
            Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
        };

        let requested_space = call
            .arguments
            .get("space_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if !caller.is_ti_bot {
            if let Some(req_space) = requested_space {
                if req_space != caller.space_id {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!(
                            "Cross-space access denied: caller is scoped to space '{}', cannot access '{}'.",
                            caller.space_id, req_space
                        ),
                    ));
                }
            }
        }

        match action {
            "upsert" | "create" => {
                let Some(title) = call.arguments.get("title").and_then(|v| v.as_str()) else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Missing required argument 'title' for action '{action}'."),
                    ));
                };
                let summary = call
                    .arguments
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let kind = match call.arguments.get("kind").and_then(|v| v.as_str()) {
                    None => UserInboxKind::Action,
                    Some(raw) => match UserInboxKind::parse(raw) {
                        Some(k) => k,
                        None => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!(
                                    "Invalid kind '{raw}': expected decision, approval, credentials, review, or action."
                                ),
                            ));
                        }
                    },
                };
                let urgency = match call.arguments.get("urgency").and_then(|v| v.as_str()) {
                    None => UserInboxUrgency::Normal,
                    Some(raw) => match UserInboxUrgency::parse(raw) {
                        Some(u) => u,
                        None => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!(
                                    "Invalid urgency '{raw}': expected low, normal, high, or urgent."
                                ),
                            ));
                        }
                    },
                };
                let link = call
                    .arguments
                    .get("link")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let dedup_key = call
                    .arguments
                    .get("dedup_key")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                if let Some(ref key) = dedup_key {
                    if is_reserved_transient_dedup_key(key) {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!(
                                "Reserved dedup_key prefix in '{key}': prefixes 'approval:' and 'question:' are reserved for system-managed interactive prompts. Use a different prefix (e.g. 'deploy-approval:...' or 'decision:...')."
                            ),
                        ));
                    }
                }

                let content = match parse_content(&call.arguments) {
                    Ok(content) => content,
                    Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
                };

                let target_space_id = if caller.is_ti_bot {
                    requested_space
                        .map(str::to_string)
                        .unwrap_or_else(|| caller.space_id.clone())
                } else {
                    caller.space_id.clone()
                };

                let item = match self.admin.store.upsert_user_inbox_item_with_content(
                    UpsertUserInboxItem {
                        space_id: target_space_id,
                        bot_id: caller.bot_id.clone(),
                        session_id: Some(ctx.session_id.clone()),
                        title: title.to_string(),
                        summary,
                        kind,
                        urgency,
                        link,
                        dedup_key,
                    },
                    content,
                ) {
                    Ok(item) => item,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };

                self.admin.emit(TiStateChange::UserInboxUpdated {
                    item_id: Some(item.id.clone()),
                    space_id: Some(item.space_id.clone()),
                });

                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&item_to_json(&item))
                        .unwrap_or_else(|_| "{}".to_string()),
                ))
            }
            "update" => {
                let Some(item_id) = call
                    .arguments
                    .get("item_id")
                    .or_else(|| call.arguments.get("id"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'item_id' for action 'update'.",
                    ));
                };

                let kind = match call.arguments.get("kind").and_then(|v| v.as_str()) {
                    None => None,
                    Some(raw) => match UserInboxKind::parse(raw) {
                        Some(k) => Some(k),
                        None => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!(
                                    "Invalid kind '{raw}': expected decision, approval, credentials, review, or action."
                                ),
                            ));
                        }
                    },
                };
                let urgency = match call.arguments.get("urgency").and_then(|v| v.as_str()) {
                    None => None,
                    Some(raw) => match UserInboxUrgency::parse(raw) {
                        Some(u) => Some(u),
                        None => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!(
                                    "Invalid urgency '{raw}': expected low, normal, high, or urgent."
                                ),
                            ));
                        }
                    },
                };
                let link = match call.arguments.get("link") {
                    None => None,
                    Some(Value::Null) => Some(None),
                    Some(Value::String(s)) => {
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            Some(None)
                        } else {
                            Some(Some(trimmed.to_string()))
                        }
                    }
                    Some(_) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            "Argument 'link' must be a string or null.",
                        ));
                    }
                };

                let patch = UpdateUserInboxItem {
                    title: call
                        .arguments
                        .get("title")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    summary: call
                        .arguments
                        .get("summary")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    kind,
                    urgency,
                    link,
                };

                let expected_space = if caller.is_ti_bot {
                    None
                } else {
                    Some(caller.space_id.as_str())
                };

                let item = match self
                    .admin
                    .store
                    .update_user_inbox_item(item_id, expected_space, patch)
                {
                    Ok(item) => item,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };

                self.admin.emit(TiStateChange::UserInboxUpdated {
                    item_id: Some(item.id.clone()),
                    space_id: Some(item.space_id.clone()),
                });

                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&item_to_json(&item))
                        .unwrap_or_else(|_| "{}".to_string()),
                ))
            }
            "list" => {
                let status = match call.arguments.get("status").and_then(|v| v.as_str()) {
                    None => Some(UserInboxStatus::Open),
                    Some(raw) if raw.trim().eq_ignore_ascii_case("all") => None,
                    Some(raw) => match UserInboxStatus::parse(raw) {
                        Some(s) => Some(s),
                        None => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!(
                                    "Invalid status '{raw}': expected open, done, dismissed, or all."
                                ),
                            ));
                        }
                    },
                };
                let urgency = match call.arguments.get("urgency").and_then(|v| v.as_str()) {
                    None => None,
                    Some(raw) => match UserInboxUrgency::parse(raw) {
                        Some(u) => Some(u),
                        None => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!(
                                    "Invalid urgency '{raw}': expected low, normal, high, or urgent."
                                ),
                            ));
                        }
                    },
                };
                let limit = call
                    .arguments
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize);

                let space_filter = if caller.is_ti_bot {
                    requested_space
                } else {
                    Some(caller.space_id.as_str())
                };

                let items = match self
                    .admin
                    .store
                    .list_user_inbox_items(status, space_filter, urgency, limit)
                {
                    Ok(items) => items,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                let open_count = self
                    .admin
                    .store
                    .count_open_user_inbox_items(space_filter)
                    .unwrap_or(0);

                let payload = json!({
                    "items": items.iter().map(item_to_json).collect::<Vec<_>>(),
                    "open_count": open_count,
                });
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string()),
                ))
            }
            "resolve" | "dismiss" => {
                let Some(item_id) = call
                    .arguments
                    .get("item_id")
                    .or_else(|| call.arguments.get("id"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Missing required argument 'item_id' for action '{action}'."),
                    ));
                };
                let status = if action == "dismiss" {
                    UserInboxStatus::Dismissed
                } else {
                    UserInboxStatus::Done
                };
                let note = call.arguments.get("note").and_then(|v| v.as_str());
                let expected_space = if caller.is_ti_bot {
                    None
                } else {
                    Some(caller.space_id.as_str())
                };

                let item = match self.admin.store.resolve_user_inbox_item(
                    item_id,
                    expected_space,
                    status,
                    note,
                ) {
                    Ok(item) => item,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };

                self.admin.emit(TiStateChange::UserInboxUpdated {
                    item_id: Some(item.id.clone()),
                    space_id: Some(item.space_id.clone()),
                });

                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&item_to_json(&item))
                        .unwrap_or_else(|_| "{}".to_string()),
                ))
            }
            other => Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!(
                    "Unknown action '{other}'. Must be one of: upsert, create, update, list, resolve, dismiss."
                ),
            )),
        }
    }
}

pub struct TiUserInboxExtension {
    admin: Arc<TiAdminContext>,
}

impl TiUserInboxExtension {
    pub fn new(admin: Arc<TiAdminContext>) -> Self {
        Self { admin }
    }
}

impl Extension for TiUserInboxExtension {
    fn id(&self) -> &str {
        "ti.extension.ti_user_inbox"
    }

    fn name(&self) -> &str {
        "Horsie User Inbox Tool"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_tool(Arc::new(TiUserInboxTool::new(self.admin.clone())));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space_bot_tools::SpaceBotExtension;
    use crate::ti_tools::TiAdminExtension;
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use horsie_core::{
        ExtensionHost, HookAction, ProviderRegistry, QuestionBroker, ThinkingLevel, ToolRegistry,
    };
    use horsie_extensions::{BUILTIN_TI_SESSION_ID, prepare_bridge_context};
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ti-user-inbox-tool-{name}-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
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

    fn call(args: Value) -> ToolCall {
        ToolCall {
            id: horsie_core::new_id(),
            name: TI_USER_INBOX_TOOL_NAME.to_string(),
            arguments: args,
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

    #[tokio::test]
    async fn ti_user_inbox_admin_gate_space_gate_bridge_matrix_and_isolation() {
        let dir = temp_dir("matrix");
        let store = SessionStore::open(&dir).unwrap();
        let _root_bot = store.ensure_builtin_ti_bot(ThinkingLevel::Medium).unwrap();
        let space_a = store.create_space("SpaceA").unwrap();
        let space_b = store.create_space("SpaceB").unwrap();
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
            .unwrap();
        let bot_b = store
            .ensure_space_bot(&space_b.id, ThinkingLevel::Medium)
            .unwrap();
        let coding_a = store
            .create_session_in_space(&space_a.id, Some("Coder A".into()), "demo", "m")
            .unwrap();
        let orphan_sid = "orphan-non-space-session";

        let (tx, _rx) = broadcast::channel(16);
        let settings = crate::settings::SettingsService::load(
            store.clone(),
            ProviderRegistry::new(),
            tx.clone(),
        );
        let admin = TiAdminContext::new(store.clone(), settings, tx);
        let host = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        host.register_extension(Arc::new(TiAdminExtension::new(admin.clone())))
            .unwrap();
        host.register_extension(Arc::new(SpaceBotExtension::new(admin.clone())))
            .unwrap();
        host.register_extension(Arc::new(TiUserInboxExtension::new(admin.clone())))
            .unwrap();

        let bridge_tool_names = |sid: &str| {
            let host = &host;
            let sid = sid.to_string();
            async move {
                let prepared = prepare_bridge_context(host, &sid, None, None)
                    .await
                    .unwrap();
                prepared
                    .bridge_tools
                    .into_iter()
                    .map(|t| t.definition().name)
                    .collect::<BTreeSet<_>>()
            }
        };

        let hooks = host.hooks();
        let check_call = |sid: &str, name: &str, args: Value| {
            let hooks = hooks.clone();
            let sid = sid.to_string();
            let name = name.to_string();
            async move {
                let mut c = ToolCall {
                    id: horsie_core::new_id(),
                    name,
                    arguments: args,
                    provider_meta: Default::default(),
                };
                for h in hooks {
                    if let HookAction::Block(reason) =
                        h.before_tool_call(&sid, &mut c).await.unwrap()
                    {
                        return Err(reason);
                    }
                }
                Ok(())
            }
        };

        // 1. Visibility in prepare_bridge_context
        assert!(
            bridge_tool_names(BUILTIN_TI_SESSION_ID)
                .await
                .contains(TI_USER_INBOX_TOOL_NAME)
        );
        assert!(
            bridge_tool_names(&bot_a.session_id)
                .await
                .contains(TI_USER_INBOX_TOOL_NAME)
        );
        assert!(
            bridge_tool_names(&coding_a.id)
                .await
                .contains(TI_USER_INBOX_TOOL_NAME)
        );
        assert!(
            !bridge_tool_names(orphan_sid)
                .await
                .contains(TI_USER_INBOX_TOOL_NAME)
        );

        // 2. Gate checks: Horsie root bot, Space Maintainer, coding session allowed; orphan blocked
        assert!(
            check_call(
                BUILTIN_TI_SESSION_ID,
                TI_USER_INBOX_TOOL_NAME,
                json!({ "action": "list" })
            )
            .await
            .is_ok()
        );
        assert!(
            check_call(
                &bot_a.session_id,
                TI_USER_INBOX_TOOL_NAME,
                json!({ "action": "list" })
            )
            .await
            .is_ok()
        );
        assert!(
            check_call(
                &coding_a.id,
                TI_USER_INBOX_TOOL_NAME,
                json!({ "action": "list" })
            )
            .await
            .is_ok()
        );
        assert!(
            check_call(
                orphan_sid,
                TI_USER_INBOX_TOOL_NAME,
                json!({ "action": "list" })
            )
            .await
            .is_err()
        );

        // 3. Execute-time CRUD & cross-space isolation
        let tool = TiUserInboxTool::new(admin);
        let ctx_ti = tool_ctx(BUILTIN_TI_SESSION_ID, dir.clone());
        let ctx_a = tool_ctx(&bot_a.session_id, space_a.workspace_dir.clone());
        let ctx_b = tool_ctx(&bot_b.session_id, space_b.workspace_dir.clone());
        let ctx_coding_a = tool_ctx(&coding_a.id, space_a.workspace_dir.clone());
        let ctx_orphan = tool_ctx(orphan_sid, dir.clone());

        // Orphan denied at execute-time too
        let orphan_res = tool
            .execute(&call(json!({ "action": "list" })), &ctx_orphan)
            .await
            .unwrap();
        assert!(orphan_res.is_error);

        // Space A creates an item
        let res_a = tool
            .execute(
                &call(json!({
                    "action": "upsert",
                    "title": "Approve Space A deploy",
                    "summary": "Ready for prod",
                    "kind": "approval",
                    "urgency": "high",
                    "dedup_key": "deploy-prod"
                })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!res_a.is_error, "upsert A failed: {}", result_text(&res_a));
        let item_a: Value = serde_json::from_str(&result_text(&res_a)).unwrap();
        let item_a_id = item_a["id"].as_str().unwrap().to_string();

        // Space B creates an item
        let res_b = tool
            .execute(
                &call(json!({
                    "action": "create",
                    "title": "Provide Space B API token",
                    "kind": "credentials",
                    "urgency": "urgent"
                })),
                &ctx_b,
            )
            .await
            .unwrap();
        assert!(!res_b.is_error, "create B failed: {}", result_text(&res_b));
        let item_b: Value = serde_json::from_str(&result_text(&res_b)).unwrap();
        let item_b_id = item_b["id"].as_str().unwrap().to_string();

        // Space A cannot list Space B's items (default list only shows Space A)
        let list_a = tool
            .execute(&call(json!({ "action": "list" })), &ctx_coding_a)
            .await
            .unwrap();
        assert!(!list_a.is_error);
        let list_a_json: Value = serde_json::from_str(&result_text(&list_a)).unwrap();
        assert_eq!(list_a_json["items"].as_array().unwrap().len(), 1);
        assert_eq!(list_a_json["items"][0]["id"], item_a_id);

        // Space A explicitly passing space_b is denied
        let cross_list = tool
            .execute(
                &call(json!({ "action": "list", "space_id": space_b.id })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(cross_list.is_error);

        // Space A cannot update or resolve Space B's item
        let cross_update = tool
            .execute(
                &call(json!({
                    "action": "update",
                    "item_id": item_b_id,
                    "title": "Hijacked"
                })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(cross_update.is_error);

        let cross_resolve = tool
            .execute(
                &call(json!({
                    "action": "resolve",
                    "item_id": item_b_id
                })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(cross_resolve.is_error);

        // Horsie root bot can list cross-space and sees both items (urgent first)
        let list_ti = tool
            .execute(&call(json!({ "action": "list" })), &ctx_ti)
            .await
            .unwrap();
        assert!(!list_ti.is_error);
        let list_ti_json: Value = serde_json::from_str(&result_text(&list_ti)).unwrap();
        let ti_items = list_ti_json["items"].as_array().unwrap();
        assert_eq!(ti_items.len(), 2);
        assert_eq!(ti_items[0]["id"], item_b_id);
        assert_eq!(ti_items[1]["id"], item_a_id);
        assert_eq!(list_ti_json["open_count"], 2);

        // Space A can dismiss its own item
        let dismiss_a = tool
            .execute(
                &call(json!({
                    "action": "dismiss",
                    "item_id": item_a_id,
                    "note": "Already handled in chat"
                })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!dismiss_a.is_error);
        let dismissed: Value = serde_json::from_str(&result_text(&dismiss_a)).unwrap();
        assert_eq!(dismissed["status"], "dismissed");
        assert_eq!(dismissed["resolution_note"], "Already handled in chat");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ti_user_inbox_v2_create_list_and_validation() {
        let dir = temp_dir("v2");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Dev").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        let (tx, _rx) = broadcast::channel(16);
        let settings = crate::settings::SettingsService::load(
            store.clone(),
            ProviderRegistry::new(),
            tx.clone(),
        );
        let admin = TiAdminContext::new(store.clone(), settings, tx);
        let tool = TiUserInboxTool::new(admin);
        let ctx = tool_ctx(&bot.session_id, space.workspace_dir.clone());
        let run = |args: Value| {
            let tool = &tool;
            let ctx = &ctx;
            async move { tool.execute(&call(args), ctx).await.unwrap() }
        };

        // question: type inferred from `questions`; `default` accepted as a string.
        let res = run(json!({
            "action": "create",
            "title": "Release plan",
            "questions": [
                {
                    "id": "channel",
                    "prompt": "Which channel?",
                    "options": [{ "id": "beta", "label": "Beta" }, { "id": "stable", "label": "Stable", "description": "everyone" }],
                    "allow_other": false,
                    "default": "beta"
                },
                {
                    "prompt": "Platforms?",
                    "options": [{ "label": "macOS" }, { "label": "Windows" }],
                    "multi": true
                }
            ]
        }))
        .await;
        assert!(!res.is_error, "{}", result_text(&res));
        let item: Value = serde_json::from_str(&result_text(&res)).unwrap();
        assert_eq!(item["type"], "question");
        assert_eq!(item["legacy"], false);
        assert_eq!(item["questions"][0]["default"], json!(["beta"]));
        assert_eq!(item["questions"][0]["allow_other"], false);
        assert_eq!(item["questions"][1]["id"], "q2");
        assert_eq!(item["questions"][1]["allow_other"], true, "allow_other defaults to true");
        assert_eq!(item["questions"][1]["options"][1]["id"], "o2");
        assert_eq!(item["answers"], json!([]));
        let id = item["id"].as_str().unwrap().to_string();

        // fyi and legacy (no type) items.
        let res = run(json!({ "action": "create", "title": "Deployed", "type": "fyi" })).await;
        assert!(!res.is_error, "{}", result_text(&res));
        let fyi: Value = serde_json::from_str(&result_text(&res)).unwrap();
        assert_eq!(fyi["type"], "fyi");
        assert_eq!(fyi["questions"], json!([]));
        let res = run(json!({ "action": "create", "title": "Old style", "kind": "review" })).await;
        let legacy: Value = serde_json::from_str(&result_text(&res)).unwrap();
        assert_eq!(legacy["type"], "question");
        assert_eq!(legacy["legacy"], true);
        assert_eq!(legacy["questions"][0]["options"][1]["label"], "Not now");

        // list returns structure + saved answers.
        store
            .answer_user_inbox_item(
                &id,
                None,
                &[horsie_extensions::UserInboxAnswerInput {
                    question_id: "channel".into(),
                    option_ids: vec!["stable".into()],
                    other_text: None,
                }],
                None,
            )
            .unwrap();
        let res = run(json!({ "action": "list" })).await;
        let listed: Value = serde_json::from_str(&result_text(&res)).unwrap();
        let listed_item = listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == id)
            .unwrap()
            .clone();
        assert_eq!(listed_item["answers"][0]["option_ids"], json!(["stable"]));
        assert_eq!(listed_item["answers"][0]["option_labels"], json!(["Stable"]));
        assert_eq!(listed_item["status"], "open", "partial answers keep the item open");

        // Validation errors.
        let two = json!([{ "label": "A" }, { "label": "B" }]);
        for (name, args, needle) in [
            ("bad type", json!({ "type": "poll" }), "Invalid type"),
            ("questions not array", json!({ "questions": {} }), "must be an array"),
            ("question without questions", json!({ "type": "question" }), "at least one question"),
            ("fyi with questions", json!({ "type": "fyi", "questions": [{ "prompt": "x", "options": two }] }), "must not have questions"),
            ("dup question ids", json!({ "questions": [{ "id": "a", "prompt": "x", "options": two }, { "id": "a", "prompt": "y", "options": two }] }), "duplicate question id"),
            ("one option", json!({ "questions": [{ "prompt": "x", "options": [{ "label": "A" }], "allow_other": false }] }), "needs 2–6 options"),
            ("missing prompt", json!({ "questions": [{ "options": two }] }), "Invalid questions[0]"),
        ] {
            let mut args = args;
            args["action"] = json!("create");
            args["title"] = json!(name);
            let res = run(args).await;
            assert!(res.is_error, "{name} should fail");
            assert!(result_text(&res).contains(needle), "{name}: {}", result_text(&res));
        }
        assert_eq!(store.count_open_user_inbox_items(Some(&space.id)).unwrap(), 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ti_user_inbox_schema_is_provider_safe() {
        let dir = temp_dir("schema");
        let store = SessionStore::open(&dir).unwrap();
        let (tx, _rx) = broadcast::channel(16);
        let settings = crate::settings::SettingsService::load(
            store.clone(),
            ProviderRegistry::new(),
            tx.clone(),
        );
        let admin = TiAdminContext::new(store, settings, tx);
        let def = TiUserInboxTool::new(admin).definition();
        let serialized = serde_json::to_string(&def.input_schema).unwrap();
        assert!(!serialized.contains("oneOf"));
        assert!(!serialized.contains("anyOf"));
        assert!(!serialized.contains("$ref"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ti_user_inbox_rejects_reserved_transient_dedup_key_prefixes() {
        let dir = temp_dir("reserved-dedup");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Dev").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        let (tx, _rx) = broadcast::channel(16);
        let settings = crate::settings::SettingsService::load(
            store.clone(),
            ProviderRegistry::new(),
            tx.clone(),
        );
        let admin = TiAdminContext::new(store.clone(), settings, tx);
        let tool = TiUserInboxTool::new(admin);
        let ctx = tool_ctx(&bot.session_id, space.workspace_dir.clone());

        for (action, bad_key) in [
            ("upsert", "approval:deploy-prod"),
            ("create", "question:api-design"),
            ("upsert", "Approval:MixedCase"),
            ("create", "  QUESTION:padded  "),
        ] {
            let res = tool
                .execute(
                    &call(json!({
                        "action": action,
                        "title": "Should fail",
                        "summary": "Reserved prefix",
                        "kind": "approval",
                        "dedup_key": bad_key
                    })),
                    &ctx,
                )
                .await
                .unwrap();
            assert!(
                res.is_error,
                "expected error for action={action} dedup_key={bad_key:?}"
            );
            let msg = result_text(&res);
            assert!(
                msg.contains("Reserved dedup_key prefix"),
                "unexpected error message for {bad_key:?}: {msg}"
            );
        }

        // Non-reserved prefixes still succeed.
        for ok_key in ["deploy-approval:prod", "decision:api-design"] {
            let res = tool
                .execute(
                    &call(json!({
                        "action": "upsert",
                        "title": "Allowed item",
                        "summary": "Normal prefix",
                        "kind": "decision",
                        "dedup_key": ok_key
                    })),
                    &ctx,
                )
                .await
                .unwrap();
            assert!(
                !res.is_error,
                "expected success for dedup_key={ok_key:?}, got: {}",
                result_text(&res)
            );
        }
        assert_eq!(store.count_open_user_inbox_items(Some(&space.id)).unwrap(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
