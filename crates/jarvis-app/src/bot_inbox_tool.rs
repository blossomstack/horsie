use async_trait::async_trait;
use chrono::{DateTime, Utc};
use jarvis_core::{
    BotMeta, Extension, ExtensionContext, Hook, HookAction, InboxMessage, InboxSeverity,
    ModelRequest, Result, SessionMeta, Tool, ToolCall, ToolContext, ToolDefinition, ToolResult,
    ToolRisk,
};
use jarvis_extensions::{ROOT_SPACE_ID, SessionStore};
use serde_json::{Value, json};
use std::sync::Arc;

pub const BOT_INBOX_TOOL_NAME: &str = "bot_inbox";

/// Controls whether wake-up evaluation checks for an immediate threshold breach or a periodic digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotInboxWakeupMode {
    Immediate,
    Digest,
}

/// A claimed, coalesced inbox wake-up ready to dispatch to a bot session.
#[derive(Debug, Clone)]
pub struct BotInboxWakeup {
    pub bot: BotMeta,
    pub messages: Vec<InboxMessage>,
    pub prompt: String,
    pub is_digest: bool,
}

/// Formats one or more inbox messages into a single clean wake-up prompt for the bot.
pub fn format_coalesced_wakeup(messages: &[InboxMessage], is_digest: bool) -> String {
    let header = if is_digest {
        format!(
            "[Bot Inbox Digest: {} new notification{}]",
            messages.len(),
            if messages.len() == 1 { "" } else { "s" }
        )
    } else {
        format!(
            "[Bot Inbox Urgent Wake-Up: {} notification{}]",
            messages.len(),
            if messages.len() == 1 { "" } else { "s" }
        )
    };

    let mut lines = Vec::with_capacity(messages.len() + 3);
    lines.push(header);
    for (idx, msg) in messages.iter().enumerate() {
        let ts = msg.created_at.format("%Y-%m-%d %H:%M:%S UTC");
        let mut entry = format!(
            "{}. [{}][{}] {} (id: {}, at: {})",
            idx + 1,
            msg.severity.as_str().to_uppercase(),
            msg.event_type,
            msg.title,
            msg.id,
            ts,
        );
        if !msg.body.trim().is_empty() {
            entry.push_str(&format!("\n   {}", msg.body.trim().replace('\n', "\n   ")));
        }
        lines.push(entry);
    }
    lines.push(
        "Use `bot_inbox` (`ack` with `message_id` or `all: true`) once handled, or `update_settings` to tune your notification preferences."
            .to_string(),
    );
    lines.join("\n\n")
}

/// Evaluates whether `bot_id` should wake up now under `mode`, and if so claims all pending
/// un-notified, un-muted inbox messages by setting `notified_at` (and `last_digest_at` for digests).
///
/// Never wakes a paused bot (`bot.paused == true`); messages remain queued in its inbox.
pub fn claim_bot_inbox_wakeup(
    store: &SessionStore,
    bot_id: &str,
    mode: BotInboxWakeupMode,
    now: DateTime<Utc>,
) -> Result<Option<BotInboxWakeup>> {
    let Some(bot) = store.get_bot(bot_id)? else {
        return Ok(None);
    };
    if bot.paused {
        return Ok(None);
    }

    let settings = store.get_bot_inbox_settings(bot_id)?;
    let unnotified = store.list_unnotified_bot_inbox_messages(bot_id)?;
    let deliverable: Vec<InboxMessage> = unnotified
        .into_iter()
        .filter(|m| !settings.is_event_muted(&m.event_type))
        .collect();

    if deliverable.is_empty() {
        return Ok(None);
    }

    let has_immediate = deliverable
        .iter()
        .any(|m| settings.should_wake_immediately(&m.event_type, m.severity));

    let is_digest = match mode {
        BotInboxWakeupMode::Immediate => {
            if !has_immediate {
                return Ok(None);
            }
            false
        }
        BotInboxWakeupMode::Digest => {
            if has_immediate {
                false
            } else {
                let oldest = deliverable[0].created_at;
                if !settings.is_digest_due(oldest, now) {
                    return Ok(None);
                }
                true
            }
        }
    };

    let ids: Vec<String> = deliverable.iter().map(|m| m.id.clone()).collect();
    store.mark_bot_inbox_notified(bot_id, &ids, now)?;
    if is_digest {
        let _ = store.update_bot_inbox_settings(bot_id, None, None, None, Some(now));
    }

    let prompt = format_coalesced_wakeup(&deliverable, is_digest);
    Ok(Some(BotInboxWakeup {
        bot,
        messages: deliverable,
        prompt,
        is_digest,
    }))
}

/// Scans all unpaused bots with un-notified inbox items and claims any due digest (or pending
/// immediate) wake-ups.
pub fn claim_due_digest_wakeups(store: &SessionStore, now: DateTime<Utc>) -> Vec<BotInboxWakeup> {
    let Ok(bots) = store.list_bots_with_unnotified_inbox() else {
        return Vec::new();
    };
    let mut wakeups = Vec::new();
    for bot in bots {
        if let Ok(Some(wakeup)) =
            claim_bot_inbox_wakeup(store, &bot.id, BotInboxWakeupMode::Digest, now)
        {
            wakeups.push(wakeup);
        }
    }
    wakeups
}

/// Enqueues a space coding session lifecycle event into that space's Space Manager bot inbox.
///
/// Skips bot sessions, subagent sessions (`parent_session_id.is_some()`), and root-space sessions.
pub fn enqueue_space_session_event(
    store: &SessionStore,
    session: &SessionMeta,
    event_type: &str,
    severity: InboxSeverity,
    title: &str,
    body: &str,
    extra_metadata: Value,
) -> Option<InboxMessage> {
    if session.parent_session_id.is_some()
        || session.space_id == ROOT_SPACE_ID
        || store
            .get_bot_by_session_id(&session.id)
            .ok()
            .flatten()
            .is_some()
    {
        return None;
    }
    let bot = store.get_space_bot(&session.space_id).ok().flatten()?;

    let mut meta = match extra_metadata {
        Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    meta.insert("session_id".to_string(), json!(session.id));
    meta.insert("space_id".to_string(), json!(session.space_id));
    meta.insert("title".to_string(), json!(session.title));
    let metadata_json = Value::Object(meta).to_string();

    store
        .enqueue_bot_inbox_message(
            &bot.id,
            "session_event",
            event_type,
            severity,
            title,
            body,
            &metadata_json,
        )
        .ok()
}

// ============================================================================
// Gate Hook: expose `bot_inbox` to all bot sessions and hide from non-bot sessions
// ============================================================================

struct BotInboxGateHook {
    store: Arc<SessionStore>,
}

#[async_trait]
impl Hook for BotInboxGateHook {
    fn id(&self) -> &str {
        "jarvis.bot_inbox_gate"
    }

    async fn before_model_request(
        &self,
        session_id: &str,
        request: &mut ModelRequest,
    ) -> Result<HookAction> {
        let is_bot_session = self
            .store
            .get_bot_by_session_id(session_id)
            .ok()
            .flatten()
            .is_some();
        if !is_bot_session {
            request.tools.retain(|t| t.name != BOT_INBOX_TOOL_NAME);
        }
        Ok(HookAction::Continue)
    }

    async fn before_tool_call(
        &self,
        session_id: &str,
        call: &mut ToolCall,
    ) -> Result<HookAction> {
        if call.name == BOT_INBOX_TOOL_NAME {
            let is_bot_session = self
                .store
                .get_bot_by_session_id(session_id)
                .ok()
                .flatten()
                .is_some();
            if !is_bot_session {
                return Ok(HookAction::Block(
                    "The `bot_inbox` tool is only available to bot sessions.".to_string(),
                ));
            }
        }
        Ok(HookAction::Continue)
    }
}

// ============================================================================
// Tool: `bot_inbox`
// ============================================================================

struct BotInboxTool {
    store: Arc<SessionStore>,
}

#[async_trait]
impl Tool for BotInboxTool {
    fn risk(&self) -> ToolRisk {
        ToolRisk::Mutating
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: BOT_INBOX_TOOL_NAME.to_string(),
            description: "Inspect and acknowledge messages in your own bot inbox, and configure your automatic notification/wake-up settings.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "ack", "get_settings", "update_settings"],
                        "description": "Operation to perform on your bot inbox."
                    },
                    "unread_only": {
                        "type": "boolean",
                        "description": "For `list`: only return unacknowledged messages (default: true)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "description": "For `list`: maximum number of messages to return (default: 20)."
                    },
                    "message_id": {
                        "type": "string",
                        "description": "For `ack`: ID of a single inbox message to acknowledge."
                    },
                    "all": {
                        "type": "boolean",
                        "description": "For `ack`: set to true to acknowledge all unread messages in your inbox."
                    },
                    "immediate_min_severity": {
                        "type": "string",
                        "enum": ["low", "info", "warning", "urgent"],
                        "description": "For `update_settings`: minimum severity that triggers an immediate wake-up."
                    },
                    "digest_interval_secs": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "For `update_settings`: periodic digest interval in seconds (0 = pull-only, no automatic digest)."
                    },
                    "muted_event_types": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "For `update_settings`: list of event types ignored for automatic wake-ups (e.g. [\"session_created\"])."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(bot) = self.store.get_bot_by_session_id(&ctx.session_id)? else {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                "The `bot_inbox` tool is only available to bot sessions.",
            ));
        };

        let args = &call.arguments;
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();

        match action {
            "list" => {
                let unread_only = args
                    .get("unread_only")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let limit = args
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(20)
                    .clamp(1, 100) as usize;

                let messages = self
                    .store
                    .list_bot_inbox_messages(&bot.id, unread_only, limit)?;
                let payload = json!({
                    "bot_id": bot.id,
                    "unread_only": unread_only,
                    "count": messages.len(),
                    "messages": messages,
                });
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
                ))
            }
            "ack" => {
                let ack_all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
                if ack_all {
                    let acked_count = self.store.ack_all_bot_inbox_messages(&bot.id)?;
                    let payload = json!({
                        "bot_id": bot.id,
                        "acked_all": true,
                        "acked_count": acked_count,
                    });
                    return Ok(ToolResult::text(
                        &call.id,
                        &call.name,
                        serde_json::to_string_pretty(&payload)
                            .unwrap_or_else(|_| payload.to_string()),
                    ));
                }

                let Some(message_id) = args
                    .get("message_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Action `ack` requires either `message_id` or `all: true`.",
                    ));
                };

                let acked = self.store.ack_bot_inbox_message(&bot.id, message_id)?;
                if !acked {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Inbox message '{message_id}' was not found in your inbox."),
                    ));
                }
                let payload = json!({
                    "bot_id": bot.id,
                    "acked": true,
                    "message_id": message_id,
                });
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
                ))
            }
            "get_settings" => {
                let settings = self.store.get_bot_inbox_settings(&bot.id)?;
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&settings)
                        .unwrap_or_else(|_| format!("{settings:?}")),
                ))
            }
            "update_settings" => {
                let immediate_min_severity = match args.get("immediate_min_severity") {
                    Some(v) => {
                        let Some(s) = v.as_str() else {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "`immediate_min_severity` must be a string: low, info, warning, or urgent.",
                            ));
                        };
                        let Some(sev) = InboxSeverity::parse(s) else {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!(
                                    "Invalid `immediate_min_severity`: '{s}'. Expected one of: low, info, warning, urgent."
                                ),
                            ));
                        };
                        Some(sev)
                    }
                    None => None,
                };

                let digest_interval_secs = match args.get("digest_interval_secs") {
                    Some(v) => {
                        let Some(n) = v.as_u64() else {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "`digest_interval_secs` must be a non-negative integer (0 = pull-only).",
                            ));
                        };
                        Some(n)
                    }
                    None => None,
                };

                let muted_event_types = match args.get("muted_event_types") {
                    Some(v) => {
                        let Some(arr) = v.as_array() else {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "`muted_event_types` must be an array of strings.",
                            ));
                        };
                        let mut list = Vec::with_capacity(arr.len());
                        for item in arr {
                            let Some(s) = item.as_str() else {
                                return Ok(ToolResult::error(
                                    &call.id,
                                    &call.name,
                                    "Each entry in `muted_event_types` must be a string.",
                                ));
                            };
                            let trimmed = s.trim();
                            if !trimmed.is_empty()
                                && !list.iter().any(|existing: &String| {
                                    existing.eq_ignore_ascii_case(trimmed)
                                })
                            {
                                list.push(trimmed.to_string());
                            }
                        }
                        Some(list)
                    }
                    None => None,
                };

                let updated = self.store.update_bot_inbox_settings(
                    &bot.id,
                    immediate_min_severity,
                    digest_interval_secs,
                    muted_event_types,
                    None,
                )?;
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&updated)
                        .unwrap_or_else(|_| format!("{updated:?}")),
                ))
            }
            other => Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!(
                    "Unknown action '{other}'. Expected one of: list, ack, get_settings, update_settings."
                ),
            )),
        }
    }
}

// ============================================================================
// Extension registration
// ============================================================================

pub struct BotInboxExtension {
    store: Arc<SessionStore>,
}

impl BotInboxExtension {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }
}

impl Extension for BotInboxExtension {
    fn id(&self) -> &str {
        "jarvis.extension.bot_inbox"
    }

    fn name(&self) -> &str {
        "Bot Inbox & Self-Configurable Notifications"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_hook(Arc::new(BotInboxGateHook {
            store: self.store.clone(),
        }));
        ctx.register_tool(Arc::new(BotInboxTool {
            store: self.store.clone(),
        }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use jarvis_core::{
        BotInboxSettings, ExtensionHost, ProviderRegistry, QuestionBroker, ThinkingLevel,
        ToolRegistry,
    };
    use jarvis_extensions::{BUILTIN_JARVIS_BOT_ID, BUILTIN_JARVIS_SESSION_ID};
    use std::path::PathBuf;
    use tokio_util::sync::CancellationToken;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "jarvis_bot_inbox_test_{name}_{}",
            jarvis_core::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_tool_ctx(session_id: &str, working_dir: &PathBuf) -> ToolContext {
        let (events, _) = tokio::sync::broadcast::channel(16);
        ToolContext {
            session_id: session_id.to_string(),
            working_dir: working_dir.clone(),
            cancel: CancellationToken::new(),
            question_broker: QuestionBroker::new(),
            events,
            subagent_executor: None,
        }
    }

    fn make_call(arguments: Value) -> ToolCall {
        ToolCall {
            id: "call-1".into(),
            name: BOT_INBOX_TOOL_NAME.into(),
            arguments,
            provider_meta: std::collections::BTreeMap::new(),
        }
    }

    fn make_req(tools: Vec<ToolDefinition>) -> ModelRequest {
        ModelRequest {
            model: "gpt-4o".into(),
            system_prompt: None,
            messages: vec![],
            tools,
            max_tokens: None,
            temperature: None,
            thinking_level: Some(ThinkingLevel::Off),
            provider_options: std::collections::BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn bot_inbox_gate_exposes_to_all_bots_and_blocks_regular_sessions() {
        let dir = temp_dir("gate");
        let store = SessionStore::open(&dir).unwrap();
        let _jarvis_bot = store
            .ensure_builtin_jarvis_bot("openai", "gpt-4o", ThinkingLevel::Medium, dir.clone())
            .unwrap();
        let space = store.create_space("Alpha").unwrap();
        let space_bot = store
            .ensure_space_bot(
                &space.id,
                "openai",
                "gpt-4o",
                ThinkingLevel::Medium,
                dir.clone(),
            )
            .unwrap();
        let regular_session = store
            .create_session_in_space(
                &space.id,
                None,
                Some("Work".into()),
                "openai",
                "gpt-4o",
                dir.clone(),
            )
            .unwrap();

        let host = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        host.register_extension(Arc::new(BotInboxExtension::new(store.clone())))
            .unwrap();

        let all_defs = host.tools.definitions();
        assert!(all_defs.iter().any(|d| d.name == BOT_INBOX_TOOL_NAME));

        // Regular session: tool hidden in model request and blocked in before_tool_call
        let mut req = make_req(all_defs.clone());
        for hook in host.hooks() {
            hook.before_model_request(&regular_session.id, &mut req)
                .await
                .unwrap();
        }
        assert!(!req.tools.iter().any(|d| d.name == BOT_INBOX_TOOL_NAME));

        let mut call = make_call(json!({ "action": "get_settings" }));
        let mut blocked = false;
        for hook in host.hooks() {
            if matches!(
                hook.before_tool_call(&regular_session.id, &mut call)
                    .await
                    .unwrap(),
                HookAction::Block(_)
            ) {
                blocked = true;
            }
        }
        assert!(blocked);

        // Space Manager bot & built-in Jarvis bot both retain `bot_inbox`
        for bot_sess in [
            &space_bot.session_id,
            &BUILTIN_JARVIS_SESSION_ID.to_string(),
        ] {
            let mut req = make_req(all_defs.clone());
            for hook in host.hooks() {
                hook.before_model_request(bot_sess, &mut req).await.unwrap();
            }
            assert!(req.tools.iter().any(|d| d.name == BOT_INBOX_TOOL_NAME));

            let mut call = make_call(json!({ "action": "get_settings" }));
            for hook in host.hooks() {
                let action = hook.before_tool_call(bot_sess, &mut call).await.unwrap();
                assert!(matches!(action, HookAction::Continue));
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bot_inbox_tool_actions_and_isolation() {
        let dir = temp_dir("tool_actions");
        let store = SessionStore::open(&dir).unwrap();
        let _jarvis_bot = store
            .ensure_builtin_jarvis_bot("openai", "gpt-4o", ThinkingLevel::Medium, dir.clone())
            .unwrap();
        let space = store.create_space("Beta").unwrap();
        let space_bot = store
            .ensure_space_bot(
                &space.id,
                "openai",
                "gpt-4o",
                ThinkingLevel::Medium,
                dir.clone(),
            )
            .unwrap();

        let tool = BotInboxTool {
            store: store.clone(),
        };
        let bot_ctx = make_tool_ctx(&space_bot.session_id, &dir);
        let jarvis_ctx = make_tool_ctx(BUILTIN_JARVIS_SESSION_ID, &dir);

        // Default settings
        let res = tool
            .execute(&make_call(json!({ "action": "get_settings" })), &bot_ctx)
            .await
            .unwrap();
        assert!(!res.is_error);
        let settings: BotInboxSettings = serde_json::from_str(&res.text_summary()).unwrap();
        assert_eq!(settings.immediate_min_severity, InboxSeverity::Urgent);
        assert_eq!(settings.digest_interval_secs, 60);
        assert_eq!(settings.muted_event_types, vec!["session_created"]);

        // Update settings
        let res = tool
            .execute(
                &make_call(json!({
                    "action": "update_settings",
                    "immediate_min_severity": "warning",
                    "digest_interval_secs": 120,
                    "muted_event_types": ["session_created", "session_finished"]
                })),
                &bot_ctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error);
        let updated: BotInboxSettings = serde_json::from_str(&res.text_summary()).unwrap();
        assert_eq!(updated.immediate_min_severity, InboxSeverity::Warning);
        assert_eq!(updated.digest_interval_secs, 120);
        assert_eq!(
            updated.muted_event_types,
            vec!["session_created", "session_finished"]
        );

        // Enqueue messages for space_bot and jarvis_bot
        let m1 = store
            .enqueue_bot_inbox_message(
                &space_bot.id,
                "session_event",
                "session_finished",
                InboxSeverity::Info,
                "Finished A",
                "Summary A",
                "{}",
            )
            .unwrap();
        let m2 = store
            .enqueue_bot_inbox_message(
                &space_bot.id,
                "session_event",
                "session_failed",
                InboxSeverity::Urgent,
                "Failed B",
                "Error B",
                "{}",
            )
            .unwrap();
        let jarvis_msg = store
            .enqueue_bot_inbox_message(
                BUILTIN_JARVIS_BOT_ID,
                "system",
                "message",
                InboxSeverity::Info,
                "Jarvis Note",
                "Body",
                "{}",
            )
            .unwrap();

        // List unread for space_bot should only show space_bot's 2 messages
        let res = tool
            .execute(&make_call(json!({ "action": "list" })), &bot_ctx)
            .await
            .unwrap();
        assert!(!res.is_error);
        let list_val: Value = serde_json::from_str(&res.text_summary()).unwrap();
        assert_eq!(list_val["count"], 2);

        // Cross-bot ack must fail (space_bot cannot ack Jarvis's message)
        let cross = tool
            .execute(
                &make_call(json!({ "action": "ack", "message_id": jarvis_msg.id })),
                &bot_ctx,
            )
            .await
            .unwrap();
        assert!(cross.is_error);

        // Ack single message
        let ack1 = tool
            .execute(
                &make_call(json!({ "action": "ack", "message_id": m1.id })),
                &bot_ctx,
            )
            .await
            .unwrap();
        assert!(!ack1.is_error);

        let res = tool
            .execute(
                &make_call(json!({ "action": "list", "unread_only": true })),
                &bot_ctx,
            )
            .await
            .unwrap();
        let list_val: Value = serde_json::from_str(&res.text_summary()).unwrap();
        assert_eq!(list_val["count"], 1);
        assert_eq!(list_val["messages"][0]["id"], m2.id);

        // List all (unread_only: false) returns both
        let res = tool
            .execute(
                &make_call(json!({ "action": "list", "unread_only": false })),
                &bot_ctx,
            )
            .await
            .unwrap();
        let list_val: Value = serde_json::from_str(&res.text_summary()).unwrap();
        assert_eq!(list_val["count"], 2);

        // Ack all remaining
        let ack_all = tool
            .execute(
                &make_call(json!({ "action": "ack", "all": true })),
                &bot_ctx,
            )
            .await
            .unwrap();
        assert!(!ack_all.is_error);
        let ack_val: Value = serde_json::from_str(&ack_all.text_summary()).unwrap();
        assert_eq!(ack_val["acked_count"], 1);

        // Jarvis bot still has its unread message untouched
        let jarvis_list = tool
            .execute(&make_call(json!({ "action": "list" })), &jarvis_ctx)
            .await
            .unwrap();
        let jval: Value = serde_json::from_str(&jarvis_list.text_summary()).unwrap();
        assert_eq!(jval["count"], 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wakeup_policy_respects_pause_mute_severity_and_digest_pacing() {
        let dir = temp_dir("policy");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Gamma").unwrap();
        let mut bot = store
            .ensure_space_bot(
                &space.id,
                "openai",
                "gpt-4o",
                ThinkingLevel::Medium,
                dir.clone(),
            )
            .unwrap();

        // 1. Muted event (`session_created` is muted by default) should not trigger immediate or digest
        let created_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "session_event",
                "session_created",
                InboxSeverity::Info,
                "Created",
                "Body",
                "{}",
            )
            .unwrap();
        let now = created_msg.created_at + Duration::seconds(120);
        assert!(
            claim_bot_inbox_wakeup(&store, &bot.id, BotInboxWakeupMode::Immediate, now)
                .unwrap()
                .is_none()
        );
        assert!(
            claim_bot_inbox_wakeup(&store, &bot.id, BotInboxWakeupMode::Digest, now)
                .unwrap()
                .is_none()
        );
        // Still queryable in inbox
        assert_eq!(
            store.list_bot_inbox_messages(&bot.id, true, 10).unwrap().len(),
            1
        );

        // 2. Non-urgent un-muted event (`session_finished`, Info) does not wake immediately,
        //    waits for digest_interval_secs (60s), then coalesces in a digest.
        let fin_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "session_event",
                "session_finished",
                InboxSeverity::Info,
                "Finished",
                "Done",
                "{}",
            )
            .unwrap();
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Immediate,
                fin_msg.created_at + Duration::seconds(1),
            )
            .unwrap()
            .is_none()
        );
        // Too early for digest (30s < 60s)
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Digest,
                fin_msg.created_at + Duration::seconds(30),
            )
            .unwrap()
            .is_none()
        );
        // Due at 60s
        let digest_time = fin_msg.created_at + Duration::seconds(60);
        let wakeup = claim_bot_inbox_wakeup(&store, &bot.id, BotInboxWakeupMode::Digest, digest_time)
            .unwrap()
            .expect("digest should fire at 60s");
        assert!(wakeup.is_digest);
        assert_eq!(wakeup.messages.len(), 1);
        assert_eq!(wakeup.messages[0].id, fin_msg.id);
        let settings = store.get_bot_inbox_settings(&bot.id).unwrap();
        assert!(settings.last_digest_at.is_some());

        // Second digest call should return None (already marked notified_at)
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Digest,
                digest_time + Duration::seconds(120),
            )
            .unwrap()
            .is_none()
        );

        // 3. Urgent event coalesces with any pending non-urgent un-muted items immediately
        let info_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "session_event",
                "session_finished",
                InboxSeverity::Info,
                "Finished 2",
                "Summary 2",
                "{}",
            )
            .unwrap();
        let urgent_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "session_event",
                "session_failed",
                InboxSeverity::Urgent,
                "Failed 2",
                "Boom",
                "{}",
            )
            .unwrap();

        // Pause bot first -> must NOT wake, messages stay un-notified
        bot.paused = true;
        store.update_bot(&bot).unwrap();
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Immediate,
                urgent_msg.created_at + Duration::seconds(1),
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            store.list_unnotified_bot_inbox_messages(&bot.id).unwrap().len(),
            3 // muted created_msg + info_msg + urgent_msg
        );

        // Resume bot -> immediate wake-up coalesces info_msg + urgent_msg (excluding muted created_msg)
        bot.paused = false;
        store.update_bot(&bot).unwrap();
        let imm = claim_bot_inbox_wakeup(
            &store,
            &bot.id,
            BotInboxWakeupMode::Immediate,
            urgent_msg.created_at + Duration::seconds(2),
        )
        .unwrap()
        .expect("urgent wake-up should fire once resumed");
        assert!(!imm.is_digest);
        assert_eq!(imm.messages.len(), 2);
        assert_eq!(imm.messages[0].id, info_msg.id);
        assert_eq!(imm.messages[1].id, urgent_msg.id);
        assert!(imm.prompt.contains("Finished 2"));
        assert!(imm.prompt.contains("Failed 2"));

        // 4. Pull-only mode (`digest_interval_secs = 0`) never fires digest
        store
            .update_bot_inbox_settings(&bot.id, None, Some(0), None, None)
            .unwrap();
        let pull_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "session_event",
                "session_finished",
                InboxSeverity::Info,
                "Pull Only",
                "Wait",
                "{}",
            )
            .unwrap();
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Digest,
                pull_msg.created_at + Duration::seconds(3600),
            )
            .unwrap()
            .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enqueue_space_session_event_filters_bots_and_subagents() {
        let dir = temp_dir("lifecycle_filter");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Delta").unwrap();
        let space_bot = store
            .ensure_space_bot(
                &space.id,
                "openai",
                "gpt-4o",
                ThinkingLevel::Medium,
                dir.clone(),
            )
            .unwrap();
        let regular = store
            .create_session_in_space(
                &space.id,
                None,
                Some("Feature X".into()),
                "openai",
                "gpt-4o",
                dir.clone(),
            )
            .unwrap();
        let bot_session = store.get_session(&space_bot.session_id).unwrap().unwrap();
        let mut subagent = regular.clone();
        subagent.parent_session_id = Some(regular.id.clone());

        assert!(
            enqueue_space_session_event(
                &store,
                &bot_session,
                "session_finished",
                InboxSeverity::Info,
                "Bot finished",
                "",
                json!({}),
            )
            .is_none()
        );
        assert!(
            enqueue_space_session_event(
                &store,
                &subagent,
                "session_finished",
                InboxSeverity::Info,
                "Subagent finished",
                "",
                json!({}),
            )
            .is_none()
        );

        let msg = enqueue_space_session_event(
            &store,
            &regular,
            "session_finished",
            InboxSeverity::Info,
            "Session finished: Feature X",
            "Implemented Feature X",
            json!({}),
        )
        .expect("regular coding session should enqueue to Space Manager bot inbox");
        assert_eq!(msg.bot_id, space_bot.id);
        assert_eq!(msg.event_type, "session_finished");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
