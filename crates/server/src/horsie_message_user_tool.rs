//! `horsie_message_user` MCP tool: explicit direct messaging from Space Maintainers and the
//! Horsie root bot to the user in Comms Group Chat (`<Space> -> @You`), with native/push
//! notification dispatch on `warning` and `urgent` severities (#HorsieDev/118).

use crate::ti_tools::{TiAdminContext, TiStateChange};
use async_trait::async_trait;
use chrono::Utc;
use horsie_core::{
    Extension, ExtensionContext, InboxSeverity, PermissionMode, ROOT_SPACE_ID, Result, RuleOutcome,
    Tool, ToolCall, ToolContext, ToolDefinition, ToolResult, ToolRisk, new_id,
};
use horsie_extensions::{
    BUILTIN_HORSIE_SESSION_ID, CommsFeedItemRecord, ROOT_SPACE_NAME, SessionStore,
};
use serde_json::json;
use std::sync::Arc;

pub const HORSIE_MESSAGE_USER_TOOL_NAME: &str = "horsie_message_user";
pub const BOT_TO_USER_SOURCE_KIND: &str = "bot_to_user";

pub const HORSIE_MESSAGE_USER_ACCESS_DENIED: &str =
    "Tool `horsie_message_user` is only available to Space Maintainers and the built-in Horsie root bot.";

/// Resolved sender identity for a `horsie_message_user` tool call.
#[derive(Debug, Clone)]
pub struct HorsieMessageUserCaller {
    pub space_id: String,
    pub space_name: String,
    pub space_icon: Option<String>,
    pub bot_id: String,
    pub bot_name: String,
    pub session_id: String,
    pub is_root_bot: bool,
}

fn non_empty_trimmed(s: &str) -> Option<String> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Resolves `(space_name, sender_icon)` for Comms feed items emitted on behalf of a space
/// (including the Horsie root space), matching `horsie_message_user` sender attribution.
pub(crate) fn resolve_space_comms_sender(
    store: &SessionStore,
    space_id: &str,
) -> (String, Option<String>) {
    let canonical_space = horsie_core::canonical_space_id(space_id);
    let is_root = canonical_space == ROOT_SPACE_ID;
    let space_name = store
        .get_space(canonical_space)
        .ok()
        .flatten()
        .map(|s| s.name)
        .unwrap_or_else(|| {
            if is_root {
                ROOT_SPACE_NAME.to_string()
            } else {
                canonical_space.to_string()
            }
        });
    let sender_icon = store
        .get_space_bot(canonical_space)
        .ok()
        .flatten()
        .and_then(|b| non_empty_trimmed(&b.icon))
        .or_else(|| is_root.then(|| "🤖".to_string()));
    (space_name, sender_icon)
}

/// Authorizes `session_id` for `horsie_message_user`.
///
/// Allowed ONLY for DB-backed Space Maintainers and the built-in Horsie root bot
/// (`bot-horsie-root-bot` / legacy `bot-ti-root-bot`). Regular coding sessions, legacy
/// non-maintainer bots, subagents, and orphan sessions are rejected.
pub fn resolve_horsie_message_user_caller(
    store: &SessionStore,
    session_id: &str,
) -> std::result::Result<HorsieMessageUserCaller, String> {
    let identity = store
        .resolve_session_identity(session_id)
        .ok()
        .flatten()
        .ok_or_else(|| HORSIE_MESSAGE_USER_ACCESS_DENIED.to_string())?;
    match identity.caller_scope() {
        horsie_core::CallerScope::RootAdmin { bot_id } => {
            let space_name = store
                .get_space(ROOT_SPACE_ID)
                .ok()
                .flatten()
                .map(|s| s.name)
                .unwrap_or_else(|| ROOT_SPACE_NAME.to_string());
            let root_bot = store.get_space_bot(ROOT_SPACE_ID).ok().flatten();
            let (bot_id, bot_name, space_icon) = match root_bot {
                Some(b) => (
                    b.id,
                    b.name,
                    non_empty_trimmed(&b.icon).or_else(|| Some("🤖".to_string())),
                ),
                None => (
                    bot_id,
                    ROOT_SPACE_NAME.to_string(),
                    Some("🤖".to_string()),
                ),
            };
            Ok(HorsieMessageUserCaller {
                space_id: ROOT_SPACE_ID.to_string(),
                space_name,
                space_icon,
                bot_id,
                bot_name,
                session_id: BUILTIN_HORSIE_SESSION_ID.to_string(),
                is_root_bot: true,
            })
        }
        horsie_core::CallerScope::SpaceMaintainer { space_id, bot_id } => {
            let bot = store
                .get_bot(&bot_id)
                .ok()
                .flatten()
                .ok_or_else(|| HORSIE_MESSAGE_USER_ACCESS_DENIED.to_string())?;
            let space_name = store
                .get_space(&space_id)
                .ok()
                .flatten()
                .map(|s| s.name)
                .unwrap_or_else(|| space_id.clone());
            let space_icon = non_empty_trimmed(&bot.icon);
            Ok(HorsieMessageUserCaller {
                space_id,
                space_name,
                space_icon,
                bot_id: bot.id,
                bot_name: bot.name,
                session_id: bot.session_id,
                is_root_bot: false,
            })
        }
        horsie_core::CallerScope::SpaceCoding { .. }
        | horsie_core::CallerScope::LegacyBotOnly { .. } => {
            Err(HORSIE_MESSAGE_USER_ACCESS_DENIED.to_string())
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

fn parse_severity(raw: Option<&str>) -> std::result::Result<InboxSeverity, String> {
    let Some(raw) = raw else {
        return Ok(InboxSeverity::Info);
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

fn format_message_body(body: &str, link: Option<&str>) -> String {
    let Some(link) = link else {
        return body.to_string();
    };
    if body.contains(link) {
        body.to_string()
    } else {
        format!("{body}\n\n[{link}]({link})")
    }
}

pub struct HorsieMessageUserTool {
    admin: Arc<TiAdminContext>,
}

impl HorsieMessageUserTool {
    pub fn new(admin: Arc<TiAdminContext>) -> Self {
        Self { admin }
    }
}

#[async_trait]
impl Tool for HorsieMessageUserTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: HORSIE_MESSAGE_USER_TOOL_NAME.to_string(),
            description: "Send a direct, high-signal message from a Space Maintainer or the \
                Horsie root bot to the user in Comms Group Chat (<Space> -> @You). \
                Use severity 'warning' or 'urgent' to also alert the user via native/push \
                notifications."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "body": {
                        "type": "string",
                        "description": "Required non-empty Markdown message body to send to the user."
                    },
                    "severity": {
                        "type": "string",
                        "enum": ["info", "warning", "urgent"],
                        "description": "Optional message severity (default: 'info'). 'warning' and 'urgent' also trigger native/push user notifications."
                    },
                    "subject": {
                        "type": "string",
                        "description": "Optional short heading/subject line for the message."
                    },
                    "link": {
                        "type": "string",
                        "description": "Optional deep link (e.g. 'horsie://page/<id>', 'horsie://issue/<Space>/<N>', 'horsie://session/<id>'). Appended as a clickable link in the message body."
                    }
                },
                "required": ["body"]
            }),
        }
    }

    fn risk(&self) -> ToolRisk {
        ToolRisk::Mutating
    }

    fn permission_rule(&self, _mode: PermissionMode, _call: &ToolCall) -> Option<RuleOutcome> {
        Some(RuleOutcome::Allow(
            "Direct user message from authorized Space Maintainer / Horsie root bot auto-approved"
                .to_string(),
        ))
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let caller = match resolve_horsie_message_user_caller(&self.admin.store, &ctx.session_id) {
            Ok(c) => c,
            Err(reason) => return Ok(ToolResult::error(&call.id, &call.name, reason)),
        };

        let Some(raw_body) = str_arg(call, "body") else {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                "`body` is required and must not be empty.",
            ));
        };

        let severity = match parse_severity(str_arg(call, "severity")) {
            Ok(s) => s,
            Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
        };

        let subject = str_arg(call, "subject").map(ToString::to_string);
        let link = str_arg(call, "link");
        let body = format_message_body(raw_body, link);

        let record = CommsFeedItemRecord {
            id: new_id(),
            source_kind: BOT_TO_USER_SOURCE_KIND.to_string(),
            created_at: Utc::now().to_rfc3339(),
            sender_type: "bot".to_string(),
            sender_name: caller.space_name.clone(),
            sender_icon: caller.space_icon.clone(),
            sender_space_id: Some(caller.space_id.clone()),
            sender_space_name: Some(caller.space_name.clone()),
            recipient_alias: "@You".to_string(),
            recipient_space_id: None,
            recipient_space_name: None,
            recipient_session_id: Some(caller.session_id.clone()),
            recipient_session_title: None,
            subject: subject.clone(),
            body: body.clone(),
            kind: Some(severity.as_str().to_string()),
            thread_id: None,
            hop_count: None,
            attachments: Vec::new(),
            routed_by: None,
        };

        if let Err(err) = self.admin.store.insert_comms_feed_item(&record) {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!("Failed to persist user message: {err}"),
            ));
        }

        self.admin.emit(TiStateChange::BotMessageUserCreated {
            item: record.clone(),
            severity,
        });

        let response = json!({
            "sent": true,
            "id": record.id,
            "source_kind": record.source_kind,
            "sender_space_id": caller.space_id,
            "sender_name": record.sender_name,
            "recipient_alias": record.recipient_alias,
            "severity": severity.as_str(),
            "subject": record.subject,
            "link": link,
            "notified": severity >= InboxSeverity::Warning,
            "created_at": record.created_at,
        });

        Ok(ToolResult::text(
            &call.id,
            &call.name,
            serde_json::to_string_pretty(&response).unwrap_or_default(),
        ))
    }
}

pub struct HorsieMessageUserExtension {
    admin: Arc<TiAdminContext>,
}

impl HorsieMessageUserExtension {
    pub fn new(admin: Arc<TiAdminContext>) -> Self {
        Self { admin }
    }
}

impl Extension for HorsieMessageUserExtension {
    fn id(&self) -> &str {
        "ti.extension.horsie_message_user"
    }

    fn name(&self) -> &str {
        "Horsie Message User"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_tool(Arc::new(HorsieMessageUserTool::new(self.admin.clone())));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn assert_no_disallowed_schema_keywords(val: &Value, path: &str) {
        if let Some(obj) = val.as_object() {
            for forbidden in ["oneOf", "anyOf", "$ref", "allOf"] {
                assert!(
                    !obj.contains_key(forbidden),
                    "schema at {path} must not contain '{forbidden}'"
                );
            }
            for (k, v) in obj {
                assert_no_disallowed_schema_keywords(v, &format!("{path}.{k}"));
            }
        } else if let Some(arr) = val.as_array() {
            for (idx, v) in arr.iter().enumerate() {
                assert_no_disallowed_schema_keywords(v, &format!("{path}[{idx}]"));
            }
        }
    }

    #[test]
    fn horsie_message_user_schema_is_provider_safe() {
        let dir = std::env::temp_dir().join(format!("horsie-msg-user-schema-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir).unwrap();
        let (tx, _rx) = tokio::sync::broadcast::channel(8);
        let settings = crate::settings::SettingsService::load(
            store.clone(),
            horsie_core::ProviderRegistry::new(),
            tx.clone(),
        );
        let admin = TiAdminContext::new(store, settings, tx);
        let tool = HorsieMessageUserTool::new(admin);
        let def = tool.definition();
        assert_eq!(def.name, HORSIE_MESSAGE_USER_TOOL_NAME);
        assert_no_disallowed_schema_keywords(&def.input_schema, "root");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_message_body_appends_link_once() {
        assert_eq!(
            format_message_body("Build passed.", None),
            "Build passed."
        );
        assert_eq!(
            format_message_body("Build passed.", Some("horsie://issue/HorsieDev/118")),
            "Build passed.\n\n[horsie://issue/HorsieDev/118](horsie://issue/HorsieDev/118)"
        );
        assert_eq!(
            format_message_body(
                "See [issue](horsie://issue/HorsieDev/118)",
                Some("horsie://issue/HorsieDev/118")
            ),
            "See [issue](horsie://issue/HorsieDev/118)"
        );
    }
}
