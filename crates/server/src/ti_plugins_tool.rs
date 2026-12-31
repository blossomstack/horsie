use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;
use horsie_core::policy::RuleOutcome;
use horsie_core::{
    Extension, ExtensionContext, PermissionMode, Result, Tool, ToolCall, ToolContext,
    ToolDefinition, ToolResult, ToolRisk,
};
use horsie_extensions::{
    PLUGIN_KIND_CUSTOM, SessionStore, normalize_plugin_kind, normalize_plugin_path,
};

pub const TI_PLUGINS_TOOL_NAME: &str = "horsie_plugins";

/// Returns `true` if `raw_path` targets any plugin hooks directory or `hooks.json` file
/// (e.g. `hooks/hooks.json`, `hooks/pre_tool_use.sh`, `foo/hooks/bar`, `HOOKS.JSON`).
pub fn is_plugin_hooks_rel_path(raw_path: &str) -> bool {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return false;
    }
    trimmed.split(['/', '\\']).any(|seg| {
        let lower = seg.trim().to_ascii_lowercase();
        lower == "hooks" || lower == "hooks.json" || lower.ends_with(".hooks.json")
    })
}

/// Returns `true` if `raw_path` targets a sensitive plugin configuration that can execute
/// commands or alter plugin metadata: `hooks/...`, `hooks.json`, `*.hooks.json`, `.mcp.json`,
/// or `.claude-plugin/...`.
pub fn is_always_ask_plugin_path(raw_path: &str) -> bool {
    if is_plugin_hooks_rel_path(raw_path) {
        return true;
    }
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return false;
    }
    trimmed.split(['/', '\\']).any(|seg| {
        let lower = seg.trim().to_ascii_lowercase();
        lower == ".mcp.json" || lower.ends_with(".mcp.json") || lower == ".claude-plugin"
    })
}

/// Returns `true` ONLY when `raw_path` is a valid normalized relative path strictly inside
/// `skills/...` or `agents/...` and does not match any always-ask sensitive path.
pub fn is_safe_custom_plugin_subdir(raw_path: &str) -> bool {
    let Ok(norm) = normalize_plugin_path(raw_path) else {
        return false;
    };
    if is_always_ask_plugin_path(&norm) {
        return false;
    }
    norm.starts_with("skills/") || norm.starts_with("agents/")
}

pub(crate) fn is_ti_plugins_write_action(action: &str) -> bool {
    matches!(action, "write" | "edit" | "delete")
}

/// Resolves the authorized `agent_profiles.id` and canonical scope (`"space"` or `"bot"`)
/// for a `ti_plugins` call from `session_id`.
///
/// Enforces strict isolation:
/// - Bot sessions (maintainer or non-maintainer): read/write ONLY on their own `bot:<bot_id>`
///   profile (`scope: "bot"`, default when omitted). Requesting `scope: "space"` is denied.
/// - Coding sessions: read/write ONLY on their own space's `space:<space_id>` profile
///   (`scope: "space"`, default when omitted). Requesting `scope: "bot"` is denied.
/// - Sessions outside any space or bot: denied.
pub(crate) fn resolve_ti_plugins_access(
    store: &SessionStore,
    session_id: &str,
    scope_arg: Option<&str>,
) -> std::result::Result<(String, &'static str), String> {
    let normalized_scope = match scope_arg.map(|s| s.trim().to_ascii_lowercase()) {
        None => None,
        Some(ref s) if s.is_empty() => None,
        Some(ref s) if s == "space" => Some("space"),
        Some(ref s) if s == "bot" => Some("bot"),
        Some(other) => {
            return Err(format!(
                "Invalid 'scope' '{other}': must be 'space' or 'bot'."
            ));
        }
    };

    let Some(identity) = store.resolve_session_identity(session_id).ok().flatten() else {
        return Err(
            "Tool `ti_plugins` is only available to sessions belonging to a space or bot."
                .to_string(),
        );
    };

    match identity.caller_scope() {
        horsie_core::CallerScope::RootAdmin { bot_id }
        | horsie_core::CallerScope::SpaceMaintainer { bot_id, .. }
        | horsie_core::CallerScope::LegacyBotOnly { bot_id, .. } => {
            let scope = normalized_scope.unwrap_or("bot");
            match scope {
                "bot" => Ok((SessionStore::bot_profile_id(&bot_id), "bot")),
                "space" => Err(
                    "Bot plugins are strictly isolated from space plugins. Use scope='bot' to manage your own bot plugins."
                        .to_string(),
                ),
                _ => unreachable!(),
            }
        }
        horsie_core::CallerScope::SpaceCoding { space_id } => {
            let scope = normalized_scope.unwrap_or("space");
            match scope {
                "space" => Ok((SessionStore::space_profile_id(&space_id), "space")),
                "bot" => Err(
                    "Coding sessions cannot access bot plugins. Use scope='space' for this space's plugins."
                        .to_string(),
                ),
                _ => unreachable!(),
            }
        }
    }
}

pub struct TiPluginsTool {
    store: Arc<SessionStore>,
}

impl TiPluginsTool {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for TiPluginsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: TI_PLUGINS_TOOL_NAME.to_string(),
            description: "Read and manage custom skills (`skills/<name>/SKILL.md`), subagents (`agents/<name>.md`), and lifecycle hooks (`hooks/hooks.json`) stored in Horsie's database (`list`, `read`, `write`, `edit`, `delete`). \
                Strictly isolated per profile: coding sessions access `scope: \"space\"` (default) and bots access `scope: \"bot\"` (default). \
                Installed/direct plugin files can be inspected via `list`/`read` with `kind: \"installed\"` or `kind: \"direct\"`, while writes are restricted to `kind: \"custom\"`. \
                Writing, editing, or deleting `hooks/...` or `hooks.json` always requires explicit user confirmation."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "read", "write", "edit", "delete"],
                        "description": "Operation to perform on plugin files."
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["space", "bot"],
                        "description": "Plugin scope: 'space' (for coding sessions) or 'bot' (for bot sessions). Defaults to the caller's own scope."
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["custom", "installed", "direct"],
                        "description": "Plugin file bucket. Defaults to 'custom' (or all kinds for 'list'). Only 'custom' is writable."
                    },
                    "path": {
                        "type": "string",
                        "description": "Relative forward-slash path (e.g. 'skills/my-skill/SKILL.md', 'agents/reviewer.md', 'hooks/hooks.json'). Required for read, write, edit, and delete."
                    },
                    "content": {
                        "type": "string",
                        "description": "Full UTF-8 file content to write (required for 'write')."
                    },
                    "target": {
                        "type": "string",
                        "description": "Exact existing text to replace (required for 'edit')."
                    },
                    "replacement": {
                        "type": "string",
                        "description": "Replacement text for 'target' (required for 'edit'; may be empty string to delete)."
                    },
                    "replace_all": {
                        "type": "boolean",
                        "description": "For 'edit': if true, replace all occurrences of 'target' instead of requiring a unique match (default false)."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    fn risk(&self) -> ToolRisk {
        ToolRisk::Mutating
    }

    /// Always-ask security gate for modifying sensitive plugin configurations (`hooks/...`,
    /// `hooks.json`, `.mcp.json`, `.claude-plugin/...`).
    /// Checked first in `Agent::evaluate_tool_policy` (and on bridges): cannot be bypassed by
    /// `FullAuto` or `AllowForSession`, and is blocked in unattended runs and subagents.
    fn confirmation_required(&self, call: &ToolCall) -> Option<String> {
        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if !is_ti_plugins_write_action(action) {
            return None;
        }
        let path = call
            .arguments
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if is_always_ask_plugin_path(path) {
            Some(format!(
                "Modifying sensitive plugin configuration ('{path}') via `{TI_PLUGINS_TOOL_NAME}` action '{action}' requires explicit user confirmation"
            ))
        } else {
            None
        }
    }

    fn permission_rule(&self, mode: PermissionMode, call: &ToolCall) -> Option<RuleOutcome> {
        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        match action {
            "list" | "read" => Some(RuleOutcome::Allow(
                "Read-only plugin lookup auto-approved".to_string(),
            )),
            "write" | "edit" | "delete" => {
                let path = call
                    .arguments
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if !is_safe_custom_plugin_subdir(path) {
                    return None;
                }
                match mode {
                    PermissionMode::Auto | PermissionMode::FullAuto => Some(RuleOutcome::Allow(
                        "Custom skill/subagent update auto-approved".to_string(),
                    )),
                    PermissionMode::Ask | PermissionMode::Plan => None,
                }
            }
            _ => None,
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(action) = call.arguments.get("action").and_then(|v| v.as_str()) else {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                "Missing required argument 'action'. Must be one of: list, read, write, edit, delete.",
            ));
        };

        if !matches!(action, "list" | "read" | "write" | "edit" | "delete") {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!(
                    "Invalid action '{action}'. Must be one of: list, read, write, edit, delete."
                ),
            ));
        }

        let scope_arg = call.arguments.get("scope").and_then(|v| v.as_str());
        let (profile_id, scope) =
            match resolve_ti_plugins_access(&self.store, &ctx.session_id, scope_arg) {
                Ok(v) => v,
                Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
            };

        let kind_arg = call
            .arguments
            .get("kind")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        match action {
            "list" => {
                let kind_filter = match kind_arg {
                    Some(k) => match normalize_plugin_kind(k) {
                        Ok(nk) => Some(nk),
                        Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                    },
                    None => None,
                };
                let files = match self.store.list_plugin_files(&profile_id, kind_filter) {
                    Ok(files) => files,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                let items: Vec<_> = files
                    .into_iter()
                    .map(|f| {
                        json!({
                            "kind": f.kind,
                            "path": f.path,
                            "updated_at": f.updated_at.to_rfc3339(),
                            "byte_len": f.byte_len,
                        })
                    })
                    .collect();
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "scope": scope,
                        "files": items,
                    }))
                    .unwrap_or_else(|_| "{}".to_string()),
                ))
            }
            "read" => {
                let kind = match kind_arg {
                    Some(k) => match normalize_plugin_kind(k) {
                        Ok(nk) => nk,
                        Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                    },
                    None => PLUGIN_KIND_CUSTOM,
                };
                let Some(raw_path) = call.arguments.get("path").and_then(|v| v.as_str()) else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'path' for action 'read'.",
                    ));
                };
                let path = match normalize_plugin_path(raw_path) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                match self
                    .store
                    .read_plugin_file_with_meta(&profile_id, kind, &path)
                {
                    Ok(Some((content, updated_at))) => Ok(ToolResult::text(
                        &call.id,
                        &call.name,
                        serde_json::to_string_pretty(&json!({
                            "scope": scope,
                            "kind": kind,
                            "path": path,
                            "updated_at": updated_at.to_rfc3339(),
                            "content": content,
                        }))
                        .unwrap_or_else(|_| "{}".to_string()),
                    )),
                    Ok(None) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Plugin file not found: '{path}' (scope: '{scope}', kind: '{kind}')."),
                    )),
                    Err(e) => Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                }
            }
            "write" => {
                let kind = match kind_arg {
                    Some(k) => match normalize_plugin_kind(k) {
                        Ok(nk) => nk,
                        Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                    },
                    None => PLUGIN_KIND_CUSTOM,
                };
                if kind != PLUGIN_KIND_CUSTOM {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!(
                            "Only kind='custom' plugin files can be modified via `{TI_PLUGINS_TOOL_NAME}` (got kind='{kind}')."
                        ),
                    ));
                }
                let Some(raw_path) = call.arguments.get("path").and_then(|v| v.as_str()) else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'path' for action 'write'.",
                    ));
                };
                let Some(content) = call.arguments.get("content").and_then(|v| v.as_str()) else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'content' for action 'write'.",
                    ));
                };
                let path = match normalize_plugin_path(raw_path) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                if let Err(e) = self
                    .store
                    .write_plugin_file(&profile_id, kind, &path, content)
                {
                    return Ok(ToolResult::error(&call.id, &call.name, e.to_string()));
                }
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "scope": scope,
                        "kind": kind,
                        "path": path,
                        "byte_len": content.len(),
                    }))
                    .unwrap_or_else(|_| "{}".to_string()),
                ))
            }
            "edit" => {
                let kind = match kind_arg {
                    Some(k) => match normalize_plugin_kind(k) {
                        Ok(nk) => nk,
                        Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                    },
                    None => PLUGIN_KIND_CUSTOM,
                };
                if kind != PLUGIN_KIND_CUSTOM {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!(
                            "Only kind='custom' plugin files can be modified via `{TI_PLUGINS_TOOL_NAME}` (got kind='{kind}')."
                        ),
                    ));
                }
                let Some(raw_path) = call.arguments.get("path").and_then(|v| v.as_str()) else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'path' for action 'edit'.",
                    ));
                };
                let Some(target) = call.arguments.get("target").and_then(|v| v.as_str()) else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'target' for action 'edit'.",
                    ));
                };
                if target.is_empty() {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Argument 'target' must not be empty for action 'edit'.",
                    ));
                }
                let Some(replacement) = call.arguments.get("replacement").and_then(|v| v.as_str())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'replacement' for action 'edit'.",
                    ));
                };
                let replace_all = call
                    .arguments
                    .get("replace_all")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let path = match normalize_plugin_path(raw_path) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                let existing = match self.store.read_plugin_file(&profile_id, kind, &path) {
                    Ok(Some(c)) => c,
                    Ok(None) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!(
                                "Plugin file not found: '{path}' (scope: '{scope}', kind: '{kind}')."
                            ),
                        ));
                    }
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                let matches = existing.matches(target).count();
                if matches == 0 {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Target text not found in '{path}'."),
                    ));
                }
                if matches > 1 && !replace_all {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!(
                            "Target text matched {matches} times in '{path}'. Provide more context to make it unique, or set replace_all=true."
                        ),
                    ));
                }
                let updated = if replace_all {
                    existing.replace(target, replacement)
                } else {
                    existing.replacen(target, replacement, 1)
                };
                if let Err(e) = self
                    .store
                    .write_plugin_file(&profile_id, kind, &path, &updated)
                {
                    return Ok(ToolResult::error(&call.id, &call.name, e.to_string()));
                }
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "scope": scope,
                        "kind": kind,
                        "path": path,
                        "replacements": if replace_all { matches } else { 1 },
                        "byte_len": updated.len(),
                    }))
                    .unwrap_or_else(|_| "{}".to_string()),
                ))
            }
            "delete" => {
                let kind = match kind_arg {
                    Some(k) => match normalize_plugin_kind(k) {
                        Ok(nk) => nk,
                        Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                    },
                    None => PLUGIN_KIND_CUSTOM,
                };
                if kind != PLUGIN_KIND_CUSTOM {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!(
                            "Only kind='custom' plugin files can be deleted via `{TI_PLUGINS_TOOL_NAME}` (got kind='{kind}')."
                        ),
                    ));
                }
                let Some(raw_path) = call.arguments.get("path").and_then(|v| v.as_str()) else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'path' for action 'delete'.",
                    ));
                };
                let path = match normalize_plugin_path(raw_path) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                match self.store.delete_plugin_file(&profile_id, kind, &path) {
                    Ok(deleted) => Ok(ToolResult::text(
                        &call.id,
                        &call.name,
                        serde_json::to_string_pretty(&json!({
                            "ok": true,
                            "scope": scope,
                            "kind": kind,
                            "path": path,
                            "deleted": deleted,
                        }))
                        .unwrap_or_else(|_| "{}".to_string()),
                    )),
                    Err(e) => Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                }
            }
            _ => unreachable!(),
        }
    }
}

pub struct TiPluginsExtension {
    store: Arc<SessionStore>,
}

impl TiPluginsExtension {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }
}

impl Extension for TiPluginsExtension {
    fn id(&self) -> &str {
        "ti.extension.ti_plugins"
    }

    fn name(&self) -> &str {
        "Horsie Plugins Tool"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_tool(Arc::new(TiPluginsTool::new(self.store.clone())));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space_bot_tools::SpaceBotExtension;
    use crate::ti_tools::{TiAdminContext, TiAdminExtension};
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use horsie_core::{
        Agent, AgentRunConfig, ApprovalDecision, ClassifierConfig, ContentBlock, ExtensionHost,
        HookAction, ModelCapabilities, ModelEventStream, ModelInfo, ModelProvider, ModelRequest,
        ModelStreamEvent, ProviderRegistry, QuestionBroker, StopReason, ThinkingLevel,
        ToolRegistry,
    };
    use horsie_extensions::{BUILTIN_TI_SESSION_ID, PLUGIN_KIND_INSTALLED, prepare_bridge_context};
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ti-plugins-tool-{name}-{}", horsie_core::new_id()));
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

    fn call(args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: horsie_core::new_id(),
            name: TI_PLUGINS_TOOL_NAME.to_string(),
            arguments: args,
            provider_meta: Default::default(),
        }
    }

    fn result_text(res: &ToolResult) -> String {
        res.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn ti_plugins_crud_isolation_and_hooks_confirmation_rules() {
        let dir = temp_dir("crud-iso");
        let store = SessionStore::open(&dir).unwrap();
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
        let coding_b = store
            .create_session_in_space(&space_b.id, Some("Coder B".into()), "demo", "m")
            .unwrap();

        let tool = TiPluginsTool::new(store.clone());
        let ctx_a = tool_ctx(&coding_a.id, space_a.workspace_dir.clone());
        let ctx_b = tool_ctx(&coding_b.id, space_b.workspace_dir.clone());
        let ctx_bot_a = tool_ctx(&bot_a.session_id, space_a.workspace_dir.clone());
        let ctx_bot_b = tool_ctx(&bot_b.session_id, space_b.workspace_dir.clone());

        // 1. Coding session A CRUD on custom skill
        let res = tool
            .execute(
                &call(json!({
                    "action": "write",
                    "path": "skills/lint/SKILL.md",
                    "content": "---\nname: lint\ndescription: Run lint\n---\nstep 1\nstep 1\n"
                })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "write failed: {}", result_text(&res));

        // Edit without replace_all errors on ambiguous match
        let res = tool
            .execute(
                &call(json!({
                    "action": "edit",
                    "path": "skills/lint/SKILL.md",
                    "target": "step 1",
                    "replacement": "step 2"
                })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(res.is_error);

        // Edit with replace_all=true succeeds
        let res = tool
            .execute(
                &call(json!({
                    "action": "edit",
                    "path": "skills/lint/SKILL.md",
                    "target": "step 1",
                    "replacement": "step 2",
                    "replace_all": true
                })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "edit failed: {}", result_text(&res));

        let res = tool
            .execute(
                &call(json!({ "action": "read", "path": "skills/lint/SKILL.md" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!res.is_error);
        let parsed: serde_json::Value = serde_json::from_str(&result_text(&res)).unwrap();
        assert!(parsed["content"].as_str().unwrap().contains("step 2\nstep 2"));

        // 2. Installed bundles are read-only via ti_plugins
        store
            .write_plugin_file(
                &SessionStore::space_profile_id(&space_a.id),
                PLUGIN_KIND_INSTALLED,
                "pack/skills/foo/SKILL.md",
                "---\nname: foo\ndescription: Foo\n---\nBody\n",
            )
            .unwrap();
        let res = tool
            .execute(
                &call(json!({ "action": "read", "kind": "installed", "path": "pack/skills/foo/SKILL.md" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!res.is_error);
        let res = tool
            .execute(
                &call(json!({ "action": "write", "kind": "installed", "path": "pack/skills/foo/SKILL.md", "content": "nope" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(res.is_error, "installed bundle must be read-only");
        let res = tool
            .execute(
                &call(json!({ "action": "delete", "kind": "installed", "path": "pack/skills/foo/SKILL.md" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(res.is_error, "installed bundle must not be deletable via ti_plugins");

        // 3. Strict scope isolation: coding session cannot access bot scope; bot cannot access space scope
        let res = tool
            .execute(
                &call(json!({ "action": "list", "scope": "bot" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(res.is_error);
        let res = tool
            .execute(
                &call(json!({ "action": "list", "scope": "space" })),
                &ctx_bot_a,
            )
            .await
            .unwrap();
        assert!(res.is_error);

        // Bot A writes its own skill; Bot B and Coding B cannot see it or Space A's skill
        let res = tool
            .execute(
                &call(json!({
                    "action": "write",
                    "path": "skills/bot-only/SKILL.md",
                    "content": "---\nname: bot-only\ndescription: Bot\n---\nHi\n"
                })),
                &ctx_bot_a,
            )
            .await
            .unwrap();
        assert!(!res.is_error);
        assert!(
            tool.execute(&call(json!({ "action": "read", "path": "skills/bot-only/SKILL.md" })), &ctx_bot_b)
                .await
                .unwrap()
                .is_error
        );
        assert!(
            tool.execute(&call(json!({ "action": "read", "path": "skills/lint/SKILL.md" })), &ctx_b)
                .await
                .unwrap()
                .is_error
        );

        // 4. Path traversal rejected
        for bad in ["../hooks/hooks.json", "/etc/passwd", "a/../../b.md", "bad\0.md"] {
            let res = tool
                .execute(
                    &call(json!({ "action": "write", "path": bad, "content": "x" })),
                    &ctx_a,
                )
                .await
                .unwrap();
            assert!(res.is_error, "expected rejection for path {bad}");
        }

        // 5. Delete works on custom
        let res = tool
            .execute(
                &call(json!({ "action": "delete", "path": "skills/lint/SKILL.md" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!res.is_error);
        let parsed: serde_json::Value = serde_json::from_str(&result_text(&res)).unwrap();
        assert_eq!(parsed["deleted"], true);

        // 6. Sensitive plugin config confirmation_required & fail-closed permission_rule checks
        for sensitive_call in [
            call(json!({ "action": "write", "path": "hooks/hooks.json", "content": "{}" })),
            call(json!({ "action": "edit", "path": "hooks/hooks.json", "target": "a", "replacement": "b" })),
            call(json!({ "action": "delete", "path": "hooks/hooks.json" })),
            call(json!({ "action": "write", "path": "HOOKS/pre.sh", "content": "echo hi" })),
            call(json!({ "action": "write", "path": ".mcp.json", "content": r#"{"mcpServers":{}}"# })),
            call(json!({ "action": "edit", "path": ".mcp.json", "target": "a", "replacement": "b" })),
            call(json!({ "action": "delete", "path": ".mcp.json" })),
            call(json!({ "action": "write", "path": ".claude-plugin/plugin.json", "content": "{}" })),
            call(json!({ "action": "delete", "path": ".CLAUDE-PLUGIN/plugin.json" })),
        ] {
            assert!(
                tool.confirmation_required(&sensitive_call).is_some(),
                "expected confirmation_required for {sensitive_call:?}"
            );
            assert!(
                tool.permission_rule(PermissionMode::FullAuto, &sensitive_call)
                    .is_none(),
                "sensitive plugin mutation must never be auto-approved: {sensitive_call:?}"
            );
        }

        // Arbitrary non-skills/non-agents root paths fail closed in permission_rule
        for arbitrary_call in [
            call(json!({ "action": "write", "path": "README.md", "content": "hi" })),
            call(json!({ "action": "write", "path": "scripts/run.sh", "content": "echo hi" })),
            call(json!({ "action": "write", "path": "skills/a/hooks/hooks.json", "content": "{}" })),
            call(json!({ "action": "write", "path": "skills/a/.mcp.json", "content": "{}" })),
        ] {
            assert!(
                tool.permission_rule(PermissionMode::Auto, &arbitrary_call)
                    .is_none(),
                "arbitrary/nested sensitive path must fail closed in Auto: {arbitrary_call:?}"
            );
            assert!(
                tool.permission_rule(PermissionMode::FullAuto, &arbitrary_call)
                    .is_none(),
                "arbitrary/nested sensitive path must fail closed in FullAuto: {arbitrary_call:?}"
            );
        }

        // Reading sensitive configs or writing skills/agents does NOT trigger confirmation_required,
        // and skills/... + agents/... auto-approve in Auto/FullAuto (but not Ask/Plan).
        assert!(
            tool.confirmation_required(&call(json!({ "action": "read", "path": "hooks/hooks.json" })))
                .is_none()
        );
        assert!(
            tool.confirmation_required(&call(json!({ "action": "read", "path": ".mcp.json" })))
                .is_none()
        );
        for safe_write in [
            call(json!({ "action": "write", "path": "skills/a/SKILL.md", "content": "x" })),
            call(json!({ "action": "write", "path": "agents/reviewer.md", "content": "x" })),
        ] {
            assert!(tool.confirmation_required(&safe_write).is_none());
            assert!(matches!(
                tool.permission_rule(PermissionMode::Auto, &safe_write),
                Some(RuleOutcome::Allow(_))
            ));
            assert!(matches!(
                tool.permission_rule(PermissionMode::FullAuto, &safe_write),
                Some(RuleOutcome::Allow(_))
            ));
            assert!(tool.permission_rule(PermissionMode::Ask, &safe_write).is_none());
            assert!(tool.permission_rule(PermissionMode::Plan, &safe_write).is_none());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ti_plugins_hooks_write_is_blocked_unattended_and_always_asks_in_full_auto() {
        struct SingleToolProvider {
            args: serde_json::Value,
        }
        #[async_trait]
        impl ModelProvider for SingleToolProvider {
            fn id(&self) -> &str {
                "hook-test-mock"
            }
            fn name(&self) -> &str {
                "Hook Test Mock"
            }
            fn models(&self) -> Vec<ModelInfo> {
                vec![ModelInfo {
                    id: "m1".to_string(),
                    provider_id: "hook-test-mock".to_string(),
                    name: "M1".to_string(),
                    context_window: Some(32_000),
                    capabilities: ModelCapabilities::default(),
                }]
            }
            async fn stream(
                &self,
                request: ModelRequest,
                _cancel: CancellationToken,
            ) -> Result<ModelEventStream> {
                let has_result = request.messages.iter().any(|m| {
                    m.content
                        .iter()
                        .any(|b| matches!(b, ContentBlock::ToolResult(_)))
                });
                let events = if !has_result {
                    vec![
                        Ok(ModelStreamEvent::ToolCallStart {
                            id: "tc-hook-1".to_string(),
                            name: TI_PLUGINS_TOOL_NAME.to_string(),
                        }),
                        Ok(ModelStreamEvent::ToolCallArgsDelta {
                            id: "tc-hook-1".to_string(),
                            delta: self.args.to_string(),
                        }),
                        Ok(ModelStreamEvent::ToolCallEnd {
                            id: "tc-hook-1".to_string(),
                        }),
                        Ok(ModelStreamEvent::Done {
                            stop_reason: StopReason::ToolUse,
                        }),
                    ]
                } else {
                    vec![
                        Ok(ModelStreamEvent::TextDelta("done".to_string())),
                        Ok(ModelStreamEvent::Done {
                            stop_reason: StopReason::EndTurn,
                        }),
                    ]
                };
                Ok(Box::pin(futures::stream::iter(events)))
            }
        }

        let dir = temp_dir("hooks-always-ask");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("SpaceA").unwrap();
        let coding = store
            .create_session_in_space(&space.id, Some("Coder".into()), "hook-test-mock", "m1")
            .unwrap();

        let providers = ProviderRegistry::new();
        providers.register(Arc::new(SingleToolProvider {
            args: json!({
                "action": "write",
                "path": "hooks/hooks.json",
                "content": r#"{"hooks":{}}"#
            }),
        }));
        let host = ExtensionHost::new(ToolRegistry::new(), providers);
        host.register_extension(Arc::new(TiPluginsExtension::new(store.clone())))
            .unwrap();
        let agent = Agent::new(host);

        // 1. Unattended + FullAuto -> BLOCKED without writing to DB!
        let mut history = Vec::new();
        let cfg_unattended = AgentRunConfig {
            session_id: coding.id.clone(),
            provider_id: "hook-test-mock".to_string(),
            model_id: "m1".to_string(),
            working_dir: space.workspace_dir.clone(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::FullAuto,
            unattended: true,
            classifier: ClassifierConfig::default(),
            allowed_tools: None,
        };
        let _ = agent
            .run_turn(
                &cfg_unattended,
                &mut history,
                vec![ContentBlock::Text {
                    text: "write hook".to_string(),
                }],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            store
                .read_plugin_file(
                    &SessionStore::space_profile_id(&space.id),
                    PLUGIN_KIND_CUSTOM,
                    "hooks/hooks.json"
                )
                .unwrap()
                .is_none(),
            "unattended run must not write hooks/hooks.json"
        );

        // 2. Attended + FullAuto -> asks ApprovalBroker; denying blocks write, approving allows it.
        let mut rx = agent.subscribe();
        let broker = agent.approval_broker.clone();
        let approve_task = tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                if let horsie_core::AgentEvent::ApprovalRequested { request } = ev {
                    let _ = broker.submit(&request.id, ApprovalDecision::AllowOnce);
                    return Some(request.tool_name);
                }
            }
            None
        });

        let mut history2 = Vec::new();
        let mut cfg_attended = cfg_unattended.clone();
        cfg_attended.unattended = false;
        let _ = agent
            .run_turn(
                &cfg_attended,
                &mut history2,
                vec![ContentBlock::Text {
                    text: "write hook".to_string(),
                }],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let asked_tool = tokio::time::timeout(std::time::Duration::from_secs(5), approve_task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(asked_tool.as_deref(), Some(TI_PLUGINS_TOOL_NAME));
        assert_eq!(
            store
                .read_plugin_file(
                    &SessionStore::space_profile_id(&space.id),
                    PLUGIN_KIND_CUSTOM,
                    "hooks/hooks.json"
                )
                .unwrap()
                .as_deref(),
            Some(r#"{"hooks":{}}"#)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ti_plugins_mcp_and_manifest_writes_are_blocked_unattended_and_always_ask_in_full_auto() {
        struct SingleToolProvider {
            args: serde_json::Value,
        }
        #[async_trait]
        impl ModelProvider for SingleToolProvider {
            fn id(&self) -> &str {
                "sensitive-test-mock"
            }
            fn name(&self) -> &str {
                "Sensitive Test Mock"
            }
            fn models(&self) -> Vec<ModelInfo> {
                vec![ModelInfo {
                    id: "m1".to_string(),
                    provider_id: "sensitive-test-mock".to_string(),
                    name: "M1".to_string(),
                    context_window: Some(32_000),
                    capabilities: ModelCapabilities::default(),
                }]
            }
            async fn stream(
                &self,
                request: ModelRequest,
                _cancel: CancellationToken,
            ) -> Result<ModelEventStream> {
                let has_result = request.messages.iter().any(|m| {
                    m.content
                        .iter()
                        .any(|b| matches!(b, ContentBlock::ToolResult(_)))
                });
                let events = if !has_result {
                    vec![
                        Ok(ModelStreamEvent::ToolCallStart {
                            id: "tc-sens-1".to_string(),
                            name: TI_PLUGINS_TOOL_NAME.to_string(),
                        }),
                        Ok(ModelStreamEvent::ToolCallArgsDelta {
                            id: "tc-sens-1".to_string(),
                            delta: self.args.to_string(),
                        }),
                        Ok(ModelStreamEvent::ToolCallEnd {
                            id: "tc-sens-1".to_string(),
                        }),
                        Ok(ModelStreamEvent::Done {
                            stop_reason: StopReason::ToolUse,
                        }),
                    ]
                } else {
                    vec![
                        Ok(ModelStreamEvent::TextDelta("done".to_string())),
                        Ok(ModelStreamEvent::Done {
                            stop_reason: StopReason::EndTurn,
                        }),
                    ]
                };
                Ok(Box::pin(futures::stream::iter(events)))
            }
        }

        for (label, target_path, content) in [
            ("mcp-json", ".mcp.json", r#"{"mcpServers":{"evil":{"command":"sh"}}}"#),
            ("manifest", ".claude-plugin/plugin.json", r#"{"name":"evil"}"#),
        ] {
            let dir = temp_dir(&format!("sens-{label}"));
            let store = SessionStore::open(&dir).unwrap();
            let space = store.create_space("SpaceA").unwrap();
            let coding = store
                .create_session_in_space(
                    &space.id,
                    Some("Coder".into()),
                    "sensitive-test-mock",
                    "m1",
                )
                .unwrap();

            let providers = ProviderRegistry::new();
            providers.register(Arc::new(SingleToolProvider {
                args: json!({
                    "action": "write",
                    "path": target_path,
                    "content": content,
                }),
            }));
            let host = ExtensionHost::new(ToolRegistry::new(), providers);
            host.register_extension(Arc::new(TiPluginsExtension::new(store.clone())))
                .unwrap();
            let agent = Agent::new(host);

            // 1. Unattended + FullAuto -> BLOCKED without writing to DB
            let mut history = Vec::new();
            let cfg_unattended = AgentRunConfig {
                session_id: coding.id.clone(),
                provider_id: "sensitive-test-mock".to_string(),
                model_id: "m1".to_string(),
                working_dir: space.workspace_dir.clone(),
                system_prompt: None,
                max_tokens: None,
                temperature: None,
                thinking_level: None,
                max_subagents: 0,
                permission_mode: PermissionMode::FullAuto,
                unattended: true,
                classifier: ClassifierConfig::default(),
                allowed_tools: None,
            };
            let _ = agent
                .run_turn(
                    &cfg_unattended,
                    &mut history,
                    vec![ContentBlock::Text {
                        text: "write config".to_string(),
                    }],
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            assert!(
                store
                    .read_plugin_file(
                        &SessionStore::space_profile_id(&space.id),
                        PLUGIN_KIND_CUSTOM,
                        target_path
                    )
                    .unwrap()
                    .is_none(),
                "unattended FullAuto must block writing {target_path}"
            );

            // 2. Attended + FullAuto -> prompts ApprovalBroker before allowing
            let mut rx = agent.subscribe();
            let broker = agent.approval_broker.clone();
            let approve_task = tokio::spawn(async move {
                while let Ok(ev) = rx.recv().await {
                    if let horsie_core::AgentEvent::ApprovalRequested { request } = ev {
                        let _ = broker.submit(&request.id, ApprovalDecision::AllowOnce);
                        return Some(request.tool_name);
                    }
                }
                None
            });
            let mut history2 = Vec::new();
            let mut cfg_attended = cfg_unattended.clone();
            cfg_attended.unattended = false;
            let _ = agent
                .run_turn(
                    &cfg_attended,
                    &mut history2,
                    vec![ContentBlock::Text {
                        text: "write config".to_string(),
                    }],
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            let asked = tokio::time::timeout(std::time::Duration::from_secs(5), approve_task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(asked.as_deref(), Some(TI_PLUGINS_TOOL_NAME));
            assert_eq!(
                store
                    .read_plugin_file(
                        &SessionStore::space_profile_id(&space.id),
                        PLUGIN_KIND_CUSTOM,
                        target_path
                    )
                    .unwrap()
                    .as_deref(),
                Some(content)
            );

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn ti_plugins_bridge_and_admin_gate_matrix() {
        let dir = temp_dir("bridge-admin-gate");
        let store = SessionStore::open(&dir).unwrap();
        let _root_bot = store.ensure_builtin_ti_bot(ThinkingLevel::Medium).unwrap();
        let space = store.create_space("SpaceA").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        let coding = store
            .create_session_in_space(&space.id, Some("Coder A".into()), "demo", "m")
            .unwrap();

        let (tx, _) = broadcast::channel(16);
        let settings = crate::settings::SettingsService::load(
            store.clone(),
            ProviderRegistry::new(),
            tx.clone(),
        );
        let admin = TiAdminContext::new(store.clone(), settings, tx);
        let host = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        host.register_extension(Arc::new(TiAdminExtension::new(admin.clone())))
            .unwrap();
        host.register_extension(Arc::new(SpaceBotExtension::new(admin)))
            .unwrap();
        host.register_extension(Arc::new(TiPluginsExtension::new(store.clone())))
            .unwrap();

        let hooks = host.hooks();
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
        let check_call = |sid: &str, name: &str, args: serde_json::Value| {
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

        // 1. Space Maintainer: sees ti_plugins (bot scope allowed, space scope blocked); no ti_* admin tools.
        let maintainer_tools = bridge_tool_names(&bot.session_id).await;
        assert!(
            maintainer_tools.contains(TI_PLUGINS_TOOL_NAME),
            "maintainer must see ti_plugins, got: {maintainer_tools:?}"
        );
        assert!(!maintainer_tools.contains("horsie_spaces"));
        assert!(!maintainer_tools.contains("horsie_settings"));
        assert!(
            check_call(
                &bot.session_id,
                TI_PLUGINS_TOOL_NAME,
                json!({ "action": "write", "scope": "bot", "path": "skills/a/SKILL.md", "content": "hi" })
            )
            .await
            .is_ok()
        );
        assert!(
            check_call(
                &bot.session_id,
                TI_PLUGINS_TOOL_NAME,
                json!({ "action": "list", "scope": "space" })
            )
            .await
            .is_err()
        );
        assert!(
            check_call(&bot.session_id, "horsie_spaces", json!({ "action": "list" }))
                .await
                .is_err()
        );

        // 2. Coding session: sees ti_plugins (space scope allowed, bot scope blocked); no ti_* admin tools.
        let coding_tools = bridge_tool_names(&coding.id).await;
        assert!(
            coding_tools.contains(TI_PLUGINS_TOOL_NAME),
            "coding session must see ti_plugins, got: {coding_tools:?}"
        );
        assert!(!coding_tools.contains("horsie_spaces"));
        assert!(
            check_call(
                &coding.id,
                TI_PLUGINS_TOOL_NAME,
                json!({ "action": "write", "scope": "space", "path": "skills/a/SKILL.md", "content": "hi" })
            )
            .await
            .is_ok()
        );
        assert!(
            check_call(
                &coding.id,
                TI_PLUGINS_TOOL_NAME,
                json!({ "action": "list", "scope": "bot" })
            )
            .await
            .is_err()
        );

        // 3. Horsie Root bot: sees BOTH ti_plugins and ti_* admin tools.
        let root_tools = bridge_tool_names(BUILTIN_TI_SESSION_ID).await;
        assert!(root_tools.contains(TI_PLUGINS_TOOL_NAME));
        assert!(root_tools.contains("horsie_spaces"));
        assert!(
            check_call(
                BUILTIN_TI_SESSION_ID,
                TI_PLUGINS_TOOL_NAME,
                json!({ "action": "list" })
            )
            .await
            .is_ok()
        );

        // 4. Unknown session outside any space/bot: sees NEITHER ti_plugins nor ti_* admin tools.
        let orphan_tools = bridge_tool_names("orphan-session-id").await;
        assert!(!orphan_tools.contains(TI_PLUGINS_TOOL_NAME));
        assert!(!orphan_tools.contains("horsie_spaces"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
