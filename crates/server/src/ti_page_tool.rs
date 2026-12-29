use crate::space_bot_tools::resolve_space_caller;
use crate::ti_tools::{TiAdminContext, TiStateChange};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use ti_core::policy::RuleOutcome;
use ti_core::{
    Extension, ExtensionContext, PermissionMode, Result, Tool, ToolCall, ToolContext,
    ToolDefinition, ToolResult, ToolRisk,
};
use ti_extensions::{PageRecord, PageSection, PageStatus, SessionStore};

pub const TI_PAGE_TOOL_NAME: &str = "ti_page";

/// Resolves the authorized `space_id` for a `ti_page` call from `session_id`.
///
/// Space Maintainers, the built-in Ti bot (root space maintainer), and coding sessions in any
/// space are allowed and strictly scoped to their own `space_id`. Legacy non-maintainer bots and
/// orphan sessions outside any space are blocked.
pub(crate) fn resolve_ti_page_space(
    store: &SessionStore,
    session_id: &str,
) -> std::result::Result<String, String> {
    if let Some(caller) = resolve_space_caller(store, session_id) {
        return Ok(caller.space_id().to_string());
    }
    Err(
        "Tool `ti_page` is only available to Space Maintainers, the built-in Ti bot, and coding sessions belonging to a space."
            .to_string(),
    )
}

fn compact_page_json(page: &PageRecord) -> Value {
    json!({
        "page_id": page.id,
        "space_id": page.space_id,
        "session_id": page.session_id,
        "title": page.title,
        "summary": page.summary,
        "status": page.status.as_str(),
        "version": page.version,
        "section_count": page.section_count(),
        "choice_count": page.choice_count(),
        "answered_count": page.answered_count(),
        "link": format!("ti://page/{}", page.id),
    })
}

pub struct TiPageTool {
    admin: Arc<TiAdminContext>,
}

impl TiPageTool {
    pub fn new(admin: Arc<TiAdminContext>) -> Self {
        Self { admin }
    }
}

#[async_trait]
impl Tool for TiPageTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: TI_PAGE_TOOL_NAME.to_string(),
            description: "Publish, update, inspect, list, or archive structured multi-section **Pages** \
                with native blocks (`markdown`, `callout`, `metrics`, `choice`) stored in Ti Agent's database \
                instead of dumping long walls of markdown in chat. Strictly scoped to the caller's own space."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["publish", "update", "get", "list", "archive"],
                        "description": "Operation to perform."
                    },
                    "page_id": {
                        "type": "string",
                        "description": "Target page ID (required for update, get, archive)."
                    },
                    "title": {
                        "type": "string",
                        "description": "Non-empty page title (required for publish and update)."
                    },
                    "summary": {
                        "type": "string",
                        "description": "Optional short summary displayed in page lists and cards."
                    },
                    "sections": {
                        "type": "array",
                        "description": "Ordered array of PageSection objects ({ id, title, blocks }). Required for publish and update. Each block has a 'type' of 'markdown', 'callout', 'metrics', or 'choice'.",
                        "items": { "type": "object" }
                    },
                    "reset_responses": {
                        "type": "boolean",
                        "description": "For 'update': if true, clear all existing user responses instead of preserving surviving choice block IDs (default false)."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Optional session_id filter for 'list'."
                    },
                    "status": {
                        "type": "string",
                        "enum": ["open", "submitted", "archived"],
                        "description": "Optional status filter for 'list'."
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
            "publish" | "update" | "get" | "list" | "archive" => Some(RuleOutcome::Allow(
                "Space-isolated ti_page action auto-approved".to_string(),
            )),
            _ => None,
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(action) = call.arguments.get("action").and_then(|v| v.as_str()) else {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                "Missing required argument 'action'. Must be one of: publish, update, get, list, archive.",
            ));
        };

        let space_id = match resolve_ti_page_space(&self.admin.store, &ctx.session_id) {
            Ok(id) => id,
            Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
        };

        match action {
            "publish" => {
                let Some(title) = call.arguments.get("title").and_then(|v| v.as_str()) else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'title' for action 'publish'.",
                    ));
                };
                let summary = call
                    .arguments
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let Some(raw_sections) = call.arguments.get("sections") else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'sections' for action 'publish'.",
                    ));
                };
                let sections: Vec<PageSection> = match serde_json::from_value(raw_sections.clone()) {
                    Ok(s) => s,
                    Err(e) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("Invalid 'sections' schema: {e}"),
                        ));
                    }
                };
                let page = match self.admin.store.create_page(
                    &space_id,
                    &ctx.session_id,
                    title,
                    summary,
                    sections,
                ) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                self.admin.emit(TiStateChange::PagesUpdated {
                    space_id: page.space_id.clone(),
                    page_id: Some(page.id.clone()),
                });
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&compact_page_json(&page))
                        .unwrap_or_else(|_| "{}".to_string()),
                ))
            }
            "update" => {
                let Some(page_id) = call
                    .arguments
                    .get("page_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'page_id' for action 'update'.",
                    ));
                };
                let Some(title) = call.arguments.get("title").and_then(|v| v.as_str()) else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'title' for action 'update'.",
                    ));
                };
                let summary = call
                    .arguments
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let Some(raw_sections) = call.arguments.get("sections") else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'sections' for action 'update'.",
                    ));
                };
                let sections: Vec<PageSection> = match serde_json::from_value(raw_sections.clone()) {
                    Ok(s) => s,
                    Err(e) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("Invalid 'sections' schema: {e}"),
                        ));
                    }
                };
                let reset_responses = call
                    .arguments
                    .get("reset_responses")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let page = match self.admin.store.update_page(
                    page_id,
                    Some(&space_id),
                    title,
                    summary,
                    sections,
                    reset_responses,
                ) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                self.admin.emit(TiStateChange::PagesUpdated {
                    space_id: page.space_id.clone(),
                    page_id: Some(page.id.clone()),
                });
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&compact_page_json(&page))
                        .unwrap_or_else(|_| "{}".to_string()),
                ))
            }
            "get" => {
                let Some(page_id) = call
                    .arguments
                    .get("page_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'page_id' for action 'get'.",
                    ));
                };
                match self.admin.store.get_page(page_id) {
                    Ok(Some(page)) if page.space_id == space_id => Ok(ToolResult::text(
                        &call.id,
                        &call.name,
                        serde_json::to_string_pretty(&page).unwrap_or_else(|_| "{}".to_string()),
                    )),
                    Ok(_) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Page '{page_id}' not found in this space."),
                    )),
                    Err(e) => Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                }
            }
            "list" => {
                let session_filter = call
                    .arguments
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let status_filter = match call
                    .arguments
                    .get("status")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    None => None,
                    Some(raw) => match PageStatus::parse(raw) {
                        Some(st) => Some(st),
                        None => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!(
                                    "Invalid 'status' '{raw}': must be 'open', 'submitted', or 'archived'."
                                ),
                            ));
                        }
                    },
                };
                match self
                    .admin
                    .store
                    .list_pages(&space_id, session_filter, status_filter)
                {
                    Ok(pages) => Ok(ToolResult::text(
                        &call.id,
                        &call.name,
                        serde_json::to_string_pretty(&json!({ "pages": pages }))
                            .unwrap_or_else(|_| "{}".to_string()),
                    )),
                    Err(e) => Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                }
            }
            "archive" => {
                let Some(page_id) = call
                    .arguments
                    .get("page_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'page_id' for action 'archive'.",
                    ));
                };
                let page = match self.admin.store.archive_page(page_id, Some(&space_id)) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                self.admin.emit(TiStateChange::PagesUpdated {
                    space_id: page.space_id.clone(),
                    page_id: Some(page.id.clone()),
                });
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&compact_page_json(&page))
                        .unwrap_or_else(|_| "{}".to_string()),
                ))
            }
            other => Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!(
                    "Invalid action '{other}'. Must be one of: publish, update, get, list, archive."
                ),
            )),
        }
    }
}

pub struct TiPageExtension {
    admin: Arc<TiAdminContext>,
}

impl TiPageExtension {
    pub fn new(admin: Arc<TiAdminContext>) -> Self {
        Self { admin }
    }
}

impl Extension for TiPageExtension {
    fn id(&self) -> &str {
        "ti.extension.ti_page"
    }

    fn name(&self) -> &str {
        "Ti Page Tool"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_tool(Arc::new(TiPageTool::new(self.admin.clone())));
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
    use ti_core::{
        ExtensionHost, HookAction, ProviderRegistry, QuestionBroker, ThinkingLevel, ToolRegistry,
    };
    use ti_extensions::{BUILTIN_TI_SESSION_ID, prepare_bridge_context};
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ti-page-tool-{name}-{}", ti_core::new_id()));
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
            id: ti_core::new_id(),
            name: TI_PAGE_TOOL_NAME.to_string(),
            arguments: args,
            provider_meta: Default::default(),
        }
    }

    fn result_text(res: &ToolResult) -> String {
        res.content
            .iter()
            .filter_map(|b| match b {
                ti_core::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn ti_page_admin_gate_space_gate_and_bridge_matrix() {
        let dir = temp_dir("matrix");
        let store = SessionStore::open(&dir).unwrap();
        let _root_bot = store.ensure_builtin_ti_bot(ThinkingLevel::Medium).unwrap();
        let space_a = store.create_space("SpaceA").unwrap();
        let space_b = store.create_space("SpaceB").unwrap();
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
            .unwrap();
        let coding_a = store
            .create_session_in_space(&space_a.id, Some("Coder A".into()), "demo", "m")
            .unwrap();
        let coding_b = store
            .create_session_in_space(&space_b.id, Some("Coder B".into()), "demo", "m")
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
        host.register_extension(Arc::new(TiPageExtension::new(admin.clone())))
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
                    id: ti_core::new_id(),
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
        assert!(bridge_tool_names(BUILTIN_TI_SESSION_ID).await.contains(TI_PAGE_TOOL_NAME));
        assert!(bridge_tool_names(&bot_a.session_id).await.contains(TI_PAGE_TOOL_NAME));
        assert!(bridge_tool_names(&coding_a.id).await.contains(TI_PAGE_TOOL_NAME));
        assert!(!bridge_tool_names(orphan_sid).await.contains(TI_PAGE_TOOL_NAME));

        // 2. Gate checks: Ti bot, maintainer, coding allowed; orphan blocked
        assert!(check_call(BUILTIN_TI_SESSION_ID, TI_PAGE_TOOL_NAME, json!({ "action": "list" })).await.is_ok());
        assert!(check_call(&bot_a.session_id, TI_PAGE_TOOL_NAME, json!({ "action": "list" })).await.is_ok());
        assert!(check_call(&coding_a.id, TI_PAGE_TOOL_NAME, json!({ "action": "list" })).await.is_ok());
        assert!(check_call(orphan_sid, TI_PAGE_TOOL_NAME, json!({ "action": "list" })).await.is_err());

        // 3. Execute-time CRUD & cross-space isolation
        let tool = TiPageTool::new(admin);
        let ctx_a = tool_ctx(&coding_a.id, space_a.workspace_dir.clone());
        let ctx_b = tool_ctx(&coding_b.id, space_b.workspace_dir.clone());
        let ctx_orphan = tool_ctx(orphan_sid, dir.clone());

        let sections = json!([{
            "id": "s1",
            "title": "Overview",
            "blocks": [
                { "type": "markdown", "id": "b1", "content": "Details" },
                {
                    "type": "choice",
                    "id": "c1",
                    "title": "Proceed?",
                    "kind": "confirm"
                }
            ]
        }]);

        let pub_res = tool
            .execute(
                &call(json!({
                    "action": "publish",
                    "title": "Brief A",
                    "summary": "Short summary",
                    "sections": sections
                })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!pub_res.is_error, "publish failed: {}", result_text(&pub_res));
        let pub_json: Value = serde_json::from_str(&result_text(&pub_res)).unwrap();
        let page_id = pub_json["page_id"].as_str().unwrap().to_string();
        assert_eq!(pub_json["link"], format!("ti://page/{page_id}"));
        assert_eq!(pub_json["choice_count"], 1);
        assert_eq!(pub_json["answered_count"], 0);

        // Space B cannot get, update, or archive Space A's page
        let cross_get = tool
            .execute(&call(json!({ "action": "get", "page_id": page_id })), &ctx_b)
            .await
            .unwrap();
        assert!(cross_get.is_error);
        let cross_archive = tool
            .execute(&call(json!({ "action": "archive", "page_id": page_id })), &ctx_b)
            .await
            .unwrap();
        assert!(cross_archive.is_error);

        // Orphan session rejected at execute time
        let orphan_res = tool
            .execute(&call(json!({ "action": "list" })), &ctx_orphan)
            .await
            .unwrap();
        assert!(orphan_res.is_error);

        // Space A maintainer CAN read & archive Space A's page
        let ctx_bot_a = tool_ctx(&bot_a.session_id, space_a.workspace_dir.clone());
        let bot_get = tool
            .execute(&call(json!({ "action": "get", "page_id": page_id })), &ctx_bot_a)
            .await
            .unwrap();
        assert!(!bot_get.is_error);
        let arch = tool
            .execute(&call(json!({ "action": "archive", "page_id": page_id })), &ctx_bot_a)
            .await
            .unwrap();
        assert!(!arch.is_error);

        // Permission rule auto-allows valid actions
        let c = call(json!({ "action": "publish" }));
        assert!(matches!(
            tool.permission_rule(PermissionMode::Ask, &c),
            Some(RuleOutcome::Allow(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
