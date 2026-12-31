use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;
use horsie_core::policy::RuleOutcome;
use horsie_core::{
    CallerScope, Extension, ExtensionContext, PermissionMode, ROOT_SPACE_ID, Result, Tool,
    ToolCall, ToolContext, ToolDefinition, ToolResult, ToolRisk,
};
use horsie_extensions::{SessionStore, normalize_memory_path};

pub const TI_MEMORY_TOOL_NAME: &str = "horsie_memory";

/// Resolves the authorized `agent_profiles.id` and canonical scope (`"space"` or `"bot"`)
/// for a `ti_memory` call from `session_id`.
///
/// Enforces the strict isolation matrix:
/// - Space Maintainer / Horsie root bot: read/write on its own `bot:<bot_id>`, read-only on its space's
///   `space:<space_id>` (defaults to `"bot"` when `scope_arg` is omitted).
/// - Legacy non-maintainer bot: read/write on its own `bot:<bot_id>`, no space memory access
///   (defaults to `"bot"`).
/// - Coding session: read/write on its own space's `space:<space_id>`, no bot memory access
///   (defaults to `"space"` when `scope_arg` is omitted).
pub(crate) fn resolve_ti_memory_access(
    store: &SessionStore,
    session_id: &str,
    scope_arg: Option<&str>,
    is_write: bool,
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
            "Tool `ti_memory` is only available to sessions belonging to a space or bot."
                .to_string(),
        );
    };

    match identity.caller_scope() {
        CallerScope::RootAdmin { bot_id } => {
            let scope = normalized_scope.unwrap_or("bot");
            match scope {
                "bot" => Ok((SessionStore::bot_profile_id(&bot_id), "bot")),
                "space" => {
                    if is_write {
                        return Err(
                            "Space Maintainer Bot has read-only access to space memory and cannot modify it. \
                             Delegate space memory updates to a coding session via `space_sessions`."
                                .to_string(),
                        );
                    }
                    Ok((SessionStore::space_profile_id(ROOT_SPACE_ID), "space"))
                }
                _ => unreachable!(),
            }
        }
        CallerScope::SpaceMaintainer { space_id, bot_id } => {
            let scope = normalized_scope.unwrap_or("bot");
            match scope {
                "bot" => Ok((SessionStore::bot_profile_id(&bot_id), "bot")),
                "space" => {
                    if is_write {
                        return Err(
                            "Space Maintainer Bot has read-only access to space memory and cannot modify it. \
                             Delegate space memory updates to a coding session via `space_sessions`."
                                .to_string(),
                        );
                    }
                    Ok((SessionStore::space_profile_id(&space_id), "space"))
                }
                _ => unreachable!(),
            }
        }
        CallerScope::LegacyBotOnly { bot_id, .. } => {
            let scope = normalized_scope.unwrap_or("bot");
            match scope {
                "bot" => Ok((SessionStore::bot_profile_id(&bot_id), "bot")),
                "space" => Err(
                    "Non-maintainer bots cannot access space memory. Use scope='bot' for your own bot memory."
                        .to_string(),
                ),
                _ => unreachable!(),
            }
        }
        CallerScope::SpaceCoding { space_id } => {
            let scope = normalized_scope.unwrap_or("space");
            match scope {
                "space" => Ok((SessionStore::space_profile_id(&space_id), "space")),
                "bot" => Err(
                    "Coding sessions cannot access bot memory. Use scope='space' for this space's shared memory."
                        .to_string(),
                ),
                _ => unreachable!(),
            }
        }
    }
}

pub(crate) fn is_ti_memory_write_action(action: &str) -> bool {
    matches!(action, "write" | "edit" | "delete")
}

pub struct TiMemoryTool {
    store: Arc<SessionStore>,
}

impl TiMemoryTool {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for TiMemoryTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: TI_MEMORY_TOOL_NAME.to_string(),
            description: "Read and manage persistent hierarchical markdown memory stored in Horsie's database (`list`, `read`, `write`, `edit`, `delete`). \
                Coding sessions have read/write access to `scope: \"space\"` (default). \
                Space Maintainer bots have read/write access to `scope: \"bot\"` (default) and read-only access to `scope: \"space\"`. \
                Paths are relative forward-slash paths such as `index.md` or `projects/architecture.md`."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "read", "write", "edit", "delete"],
                        "description": "Operation to perform on memory files."
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["space", "bot"],
                        "description": "Memory scope: 'space' (shared space memory) or 'bot' (personal bot memory). Defaults to 'bot' for bot sessions and 'space' for coding sessions."
                    },
                    "path": {
                        "type": "string",
                        "description": "Relative forward-slash path (e.g. 'index.md', 'retros/2026-12-27.md'). Required for read, write, edit, and delete."
                    },
                    "content": {
                        "type": "string",
                        "description": "Full markdown file content to write (required for 'write')."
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

    fn permission_rule(&self, mode: PermissionMode, call: &ToolCall) -> Option<RuleOutcome> {
        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        match action {
            "list" | "read" => Some(RuleOutcome::Allow(
                "Read-only memory lookup auto-approved".to_string(),
            )),
            "write" | "edit" | "delete" => match mode {
                PermissionMode::Auto | PermissionMode::FullAuto => Some(RuleOutcome::Allow(
                    "Memory update auto-approved".to_string(),
                )),
                PermissionMode::Ask | PermissionMode::Plan => None,
            },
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
                format!("Invalid action '{action}'. Must be one of: list, read, write, edit, delete."),
            ));
        }

        let scope_arg = call.arguments.get("scope").and_then(|v| v.as_str());
        let is_write = is_ti_memory_write_action(action);
        let (profile_id, scope) =
            match resolve_ti_memory_access(&self.store, &ctx.session_id, scope_arg, is_write) {
                Ok(v) => v,
                Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
            };

        match action {
            "list" => {
                let files = match self.store.list_memory_files(&profile_id) {
                    Ok(files) => files,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                let items: Vec<_> = files
                    .into_iter()
                    .map(|f| {
                        json!({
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
                let Some(raw_path) = call.arguments.get("path").and_then(|v| v.as_str()) else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'path' for action 'read'.",
                    ));
                };
                let path = match normalize_memory_path(raw_path) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                match self.store.read_memory_file_with_meta(&profile_id, &path) {
                    Ok(Some((content, updated_at))) => Ok(ToolResult::text(
                        &call.id,
                        &call.name,
                        serde_json::to_string_pretty(&json!({
                            "scope": scope,
                            "path": path,
                            "updated_at": updated_at.to_rfc3339(),
                            "content": content,
                        }))
                        .unwrap_or_else(|_| "{}".to_string()),
                    )),
                    Ok(None) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Memory file not found: '{path}' (scope: '{scope}')."),
                    )),
                    Err(e) => Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                }
            }
            "write" => {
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
                let path = match normalize_memory_path(raw_path) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                if let Err(e) = self.store.write_memory_file(&profile_id, &path, content) {
                    return Ok(ToolResult::error(&call.id, &call.name, e.to_string()));
                }
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "scope": scope,
                        "path": path,
                        "byte_len": content.len(),
                    }))
                    .unwrap_or_else(|_| "{}".to_string()),
                ))
            }
            "edit" => {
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
                let path = match normalize_memory_path(raw_path) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                let existing = match self.store.read_memory_file(&profile_id, &path) {
                    Ok(Some(c)) => c,
                    Ok(None) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("Memory file not found: '{path}' (scope: '{scope}')."),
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
                if let Err(e) = self.store.write_memory_file(&profile_id, &path, &updated) {
                    return Ok(ToolResult::error(&call.id, &call.name, e.to_string()));
                }
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "scope": scope,
                        "path": path,
                        "replacements": if replace_all { matches } else { 1 },
                        "byte_len": updated.len(),
                    }))
                    .unwrap_or_else(|_| "{}".to_string()),
                ))
            }
            "delete" => {
                let Some(raw_path) = call.arguments.get("path").and_then(|v| v.as_str()) else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'path' for action 'delete'.",
                    ));
                };
                let path = match normalize_memory_path(raw_path) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                match self.store.delete_memory_file(&profile_id, &path) {
                    Ok(deleted) => Ok(ToolResult::text(
                        &call.id,
                        &call.name,
                        serde_json::to_string_pretty(&json!({
                            "ok": true,
                            "scope": scope,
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

pub struct TiMemoryExtension {
    store: Arc<SessionStore>,
}

impl TiMemoryExtension {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }
}

impl Extension for TiMemoryExtension {
    fn id(&self) -> &str {
        "ti.extension.ti_memory"
    }

    fn name(&self) -> &str {
        "Horsie Memory Tool"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_tool(Arc::new(TiMemoryTool::new(self.store.clone())));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space_bot_tools::SpaceBotExtension;
    use crate::ti_tools::TiAdminContext;
    use std::path::PathBuf;
    use horsie_core::{
        ExtensionHost, HookAction, ProviderRegistry, QuestionBroker, ThinkingLevel, ToolRegistry,
    };
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ti-memory-tool-{name}-{}", horsie_core::new_id()));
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
            name: TI_MEMORY_TOOL_NAME.to_string(),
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
    async fn ti_memory_crud_and_permission_isolation_matrix() {
        let dir = temp_dir("matrix");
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

        let (tx, _) = broadcast::channel(16);
        let settings = crate::settings::SettingsService::load(
            store.clone(),
            ProviderRegistry::new(),
            tx.clone(),
        );
        let admin = TiAdminContext::new(store.clone(), settings, tx);
        let host = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        host.register_extension(Arc::new(SpaceBotExtension::new(admin)))
            .unwrap();
        host.register_extension(Arc::new(TiMemoryExtension::new(store.clone())))
            .unwrap();

        let tool = TiMemoryTool::new(store.clone());
        let hooks = host.hooks();

        let check_gate = |session_id: &str, args: serde_json::Value| {
            let hooks = hooks.clone();
            let sid = session_id.to_string();
            async move {
                let mut c = call(args);
                for h in hooks {
                    if let HookAction::Block(reason) = h.before_tool_call(&sid, &mut c).await.unwrap() {
                        return Err(reason);
                    }
                }
                Ok(())
            }
        };

        // 1. Coding session A: default scope ("space") CRUD (write, read, edit, list, delete)
        let ctx_a = tool_ctx(&coding_a.id, space_a.workspace_dir.clone());
        assert!(
            check_gate(
                &coding_a.id,
                json!({ "action": "write", "path": "notes/arch.md", "content": "line1\nfoo\nfoo\n" })
            )
            .await
            .is_ok()
        );
        let res = tool
            .execute(
                &call(json!({ "action": "write", "path": "notes/arch.md", "content": "line1\nfoo\nfoo\n" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "write failed: {}", result_text(&res));

        // Ambiguous edit without replace_all errors cleanly
        let res = tool
            .execute(
                &call(json!({ "action": "edit", "path": "notes/arch.md", "target": "foo", "replacement": "bar" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(res.is_error);

        // Edit with replace_all=true succeeds
        let res = tool
            .execute(
                &call(json!({ "action": "edit", "path": "notes/arch.md", "target": "foo", "replacement": "bar", "replace_all": true })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "edit failed: {}", result_text(&res));

        let res = tool
            .execute(
                &call(json!({ "action": "read", "path": "notes/arch.md" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!res.is_error);
        let parsed: serde_json::Value = serde_json::from_str(&result_text(&res)).unwrap();
        assert_eq!(parsed["content"], "line1\nbar\nbar\n");

        // 2. Coding session A is BLOCKED from reading or writing bot memory
        assert!(
            check_gate(&coding_a.id, json!({ "action": "list", "scope": "bot" }))
                .await
                .is_err()
        );
        let res = tool
            .execute(
                &call(json!({ "action": "read", "scope": "bot", "path": "index.md" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(res.is_error);
        let res = tool
            .execute(
                &call(json!({ "action": "write", "scope": "bot", "path": "hack.md", "content": "no" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(res.is_error);

        // 3. Space A Maintainer bot: read/write own bot memory (default scope "bot")
        let ctx_bot_a = tool_ctx(&bot_a.session_id, space_a.workspace_dir.clone());
        assert!(
            check_gate(
                &bot_a.session_id,
                json!({ "action": "write", "path": "plan.md", "content": "# Plan A" })
            )
            .await
            .is_ok()
        );
        let res = tool
            .execute(
                &call(json!({ "action": "write", "path": "plan.md", "content": "# Plan A" })),
                &ctx_bot_a,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "bot write failed: {}", result_text(&res));

        // 4. Space A Maintainer bot: READ-ONLY on Space A memory (list & read allowed; write/edit/delete BLOCKED)
        assert!(
            check_gate(&bot_a.session_id, json!({ "action": "read", "scope": "space", "path": "notes/arch.md" }))
                .await
                .is_ok()
        );
        let res = tool
            .execute(
                &call(json!({ "action": "read", "scope": "space", "path": "notes/arch.md" })),
                &ctx_bot_a,
            )
            .await
            .unwrap();
        assert!(!res.is_error);
        assert!(result_text(&res).contains("line1\\nbar\\nbar\\n"));

        for write_action in [
            json!({ "action": "write", "scope": "space", "path": "notes/arch.md", "content": "x" }),
            json!({ "action": "edit", "scope": "space", "path": "notes/arch.md", "target": "bar", "replacement": "baz" }),
            json!({ "action": "delete", "scope": "space", "path": "notes/arch.md" }),
        ] {
            assert!(
                check_gate(&bot_a.session_id, write_action.clone())
                    .await
                    .is_err(),
                "gate must block maintainer writing space memory: {write_action}"
            );
            let res = tool.execute(&call(write_action), &ctx_bot_a).await.unwrap();
            assert!(res.is_error, "tool must block maintainer writing space memory");
        }

        // 5. Cross-space isolation: Space B coder and Space B maintainer cannot see Space A files
        let ctx_b = tool_ctx(&coding_b.id, space_b.workspace_dir.clone());
        let res = tool
            .execute(
                &call(json!({ "action": "read", "scope": "space", "path": "notes/arch.md" })),
                &ctx_b,
            )
            .await
            .unwrap();
        assert!(res.is_error);

        let ctx_bot_b = tool_ctx(&bot_b.session_id, space_b.workspace_dir.clone());
        let res = tool
            .execute(
                &call(json!({ "action": "read", "scope": "bot", "path": "plan.md" })),
                &ctx_bot_b,
            )
            .await
            .unwrap();
        assert!(res.is_error);

        // 6. Path traversal rejected
        for bad_path in ["../secret.md", "/etc/passwd", "a/../../b.md", "bad\0.md"] {
            let res = tool
                .execute(
                    &call(json!({ "action": "write", "path": bad_path, "content": "x" })),
                    &ctx_a,
                )
                .await
                .unwrap();
            assert!(res.is_error, "expected path traversal rejection for {bad_path}");
        }

        // 7. Delete works for coding session A
        let res = tool
            .execute(
                &call(json!({ "action": "delete", "path": "notes/arch.md" })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!res.is_error);
        let parsed: serde_json::Value = serde_json::from_str(&result_text(&res)).unwrap();
        assert_eq!(parsed["deleted"], true);

        // 8. Permission rules: read/list always allowed; writes auto-approved in Auto/FullAuto, None in Ask/Plan
        let read_call = call(json!({ "action": "read", "path": "index.md" }));
        assert!(matches!(
            tool.permission_rule(PermissionMode::Plan, &read_call),
            Some(RuleOutcome::Allow(_))
        ));
        let write_call = call(json!({ "action": "write", "path": "index.md", "content": "hi" }));
        assert!(matches!(
            tool.permission_rule(PermissionMode::Auto, &write_call),
            Some(RuleOutcome::Allow(_))
        ));
        assert!(tool.permission_rule(PermissionMode::Ask, &write_call).is_none());
        assert!(tool.permission_rule(PermissionMode::Plan, &write_call).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ti_memory_bridge_and_admin_gate_matrix() {
        use crate::ti_tools::TiAdminExtension;
        use std::collections::BTreeSet;
        use horsie_extensions::{BUILTIN_TI_SESSION_ID, prepare_bridge_context};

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
        host.register_extension(Arc::new(TiMemoryExtension::new(store.clone())))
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

        // 1. Space Maintainer session: ti_memory present & allowed (bot RW, space RO);
        //    ti_spaces / ti_settings absent & blocked.
        let maintainer_tools = bridge_tool_names(&bot.session_id).await;
        assert!(
            maintainer_tools.contains(TI_MEMORY_TOOL_NAME),
            "maintainer must see ti_memory, got: {maintainer_tools:?}"
        );
        assert!(!maintainer_tools.contains("horsie_spaces"));
        assert!(!maintainer_tools.contains("horsie_settings"));

        assert!(
            check_call(
                &bot.session_id,
                TI_MEMORY_TOOL_NAME,
                json!({ "action": "write", "scope": "bot", "path": "index.md", "content": "hi" })
            )
            .await
            .is_ok()
        );
        assert!(
            check_call(
                &bot.session_id,
                TI_MEMORY_TOOL_NAME,
                json!({ "action": "read", "scope": "space", "path": "index.md" })
            )
            .await
            .is_ok()
        );
        assert!(
            check_call(
                &bot.session_id,
                TI_MEMORY_TOOL_NAME,
                json!({ "action": "write", "scope": "space", "path": "index.md", "content": "no" })
            )
            .await
            .is_err()
        );
        assert!(
            check_call(&bot.session_id, "horsie_spaces", json!({ "action": "list" }))
                .await
                .is_err()
        );
        assert!(
            check_call(&bot.session_id, "horsie_settings", json!({ "action": "get" }))
                .await
                .is_err()
        );

        // 2. Regular coding session: ti_memory present & allowed (space RW, bot blocked);
        //    space_sessions / ti_spaces / ti_settings absent & blocked.
        let coding_tools = bridge_tool_names(&coding.id).await;
        assert!(
            coding_tools.contains(TI_MEMORY_TOOL_NAME),
            "coding session must see ti_memory, got: {coding_tools:?}"
        );
        assert!(!coding_tools.contains("space_sessions"));
        assert!(!coding_tools.contains("horsie_spaces"));
        assert!(!coding_tools.contains("horsie_settings"));

        assert!(
            check_call(
                &coding.id,
                TI_MEMORY_TOOL_NAME,
                json!({ "action": "write", "scope": "space", "path": "index.md", "content": "ok" })
            )
            .await
            .is_ok()
        );
        assert!(
            check_call(
                &coding.id,
                TI_MEMORY_TOOL_NAME,
                json!({ "action": "read", "scope": "bot", "path": "index.md" })
            )
            .await
            .is_err()
        );
        assert!(
            check_call(&coding.id, "space_sessions", json!({ "action": "list" }))
                .await
                .is_err()
        );
        assert!(
            check_call(&coding.id, "horsie_spaces", json!({ "action": "list" }))
                .await
                .is_err()
        );

        // 3. Horsie Root bot (BUILTIN_TI_SESSION_ID): sees both ti_memory and ti_* admin tools.
        let root_tools = bridge_tool_names(BUILTIN_TI_SESSION_ID).await;
        assert!(root_tools.contains(TI_MEMORY_TOOL_NAME));
        assert!(root_tools.contains("horsie_spaces"));
        assert!(root_tools.contains("horsie_settings"));
        assert!(
            check_call(
                BUILTIN_TI_SESSION_ID,
                TI_MEMORY_TOOL_NAME,
                json!({ "action": "write", "scope": "bot", "path": "index.md", "content": "root" })
            )
            .await
            .is_ok()
        );
        assert!(
            check_call(BUILTIN_TI_SESSION_ID, "horsie_spaces", json!({ "action": "list" }))
                .await
                .is_ok()
        );

        // 4. Session outside any space/bot: does NOT see ti_memory or ti_* admin tools.
        let orphan_tools = bridge_tool_names("nonexistent-orphan-session").await;
        assert!(!orphan_tools.contains(TI_MEMORY_TOOL_NAME));
        assert!(!orphan_tools.contains("horsie_spaces"));
        assert!(!orphan_tools.contains("horsie_settings"));
        assert!(
            check_call(
                "nonexistent-orphan-session",
                TI_MEMORY_TOOL_NAME,
                json!({ "action": "list" })
            )
            .await
            .is_err()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
