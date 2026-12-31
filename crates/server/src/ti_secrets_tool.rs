use async_trait::async_trait;
use serde_json::{Value, json};
use std::str::FromStr;
use std::sync::Arc;
use horsie_core::policy::RuleOutcome;
use horsie_core::{
    Extension, ExtensionContext, PermissionMode, Result, Tool, ToolCall, ToolContext,
    ToolDefinition, ToolResult, ToolRisk,
};
use horsie_extensions::{
    SecretBackend, SecretPolicy, SecretPolicyUpsert, SessionStore,
};

pub const TI_SECRETS_TOOL_NAME: &str = "horsie_secrets";

/// Returns `true` for `ti_secrets` actions that mutate policy metadata.
pub(crate) fn is_ti_secrets_write_action(action: &str) -> bool {
    matches!(action, "upsert_policy" | "delete_policy")
}

/// Authorized caller scope for `ti_secrets`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TiSecretsCaller {
    /// Built-in Horsie root bot (`BUILTIN_TI_SESSION_ID`): can list all policies and mutate policies.
    TiAdmin,
    /// Space Maintainer bot or coding session belonging to `space_id`: read-only `list`
    /// scoped strictly to policies permitted for `space_id`.
    SpaceReadOnly { space_id: String },
}

/// Resolves whether `session_id` is allowed to invoke `ti_secrets` with `action`.
///
/// Enforces:
/// - `BUILTIN_TI_SESSION_ID`: allowed for `list`, `upsert_policy`, and `delete_policy`.
/// - Space Maintainer bots & coding sessions belonging to a space: allowed for `list` only,
///   scoped to their own `space_id`. Mutations (`upsert_policy`, `delete_policy`) are denied.
/// - Non-space / orphan sessions: denied for all actions.
pub(crate) fn resolve_ti_secrets_access(
    store: &SessionStore,
    session_id: &str,
    action: &str,
) -> std::result::Result<TiSecretsCaller, String> {
    let action = action.trim();
    let Some(identity) = store.resolve_session_identity(session_id).ok().flatten() else {
        if is_ti_secrets_write_action(action) {
            return Err(
                "Secret policy mutations ('upsert_policy', 'delete_policy') are only available to the built-in Horsie bot."
                    .to_string(),
            );
        }
        return Err(
            "Tool `ti_secrets` is only available to sessions belonging to a space or bot."
                .to_string(),
        );
    };

    match identity.caller_scope() {
        horsie_core::CallerScope::RootAdmin { .. } => Ok(TiSecretsCaller::TiAdmin),
        horsie_core::CallerScope::SpaceMaintainer { space_id, .. }
        | horsie_core::CallerScope::SpaceCoding { space_id } => {
            if is_ti_secrets_write_action(action) {
                return Err(
                    "Secret policy mutations ('upsert_policy', 'delete_policy') are only available to the built-in Horsie bot."
                        .to_string(),
                );
            }
            if action != "list" && !action.is_empty() {
                return Err(format!(
                    "Action '{action}' on `{TI_SECRETS_TOOL_NAME}` is only allowed for the Horsie root bot. Only 'list' is available."
                ));
            }
            Ok(TiSecretsCaller::SpaceReadOnly { space_id })
        }
        horsie_core::CallerScope::LegacyBotOnly { .. } => {
            if is_ti_secrets_write_action(action) {
                return Err(
                    "Secret policy mutations ('upsert_policy', 'delete_policy') are only available to the built-in Horsie bot."
                        .to_string(),
                );
            }
            Err(
                "Tool `ti_secrets` is only available to Space Maintainers, the built-in Horsie bot, and coding sessions belonging to a space."
                    .to_string(),
            )
        }
    }
}

fn policy_metadata_for_space(policy: &SecretPolicy) -> Value {
    json!({
        "alias": policy.alias,
        "description": policy.description,
        "allowed_hosts": policy.allowed_hosts,
        "allow_stdio_env": policy.allow_stdio_env,
        "backend": policy.backend.as_str(),
    })
}

fn policy_metadata_for_admin(policy: &SecretPolicy) -> Value {
    json!({
        "alias": policy.alias,
        "description": policy.description,
        "allowed_spaces": policy.allowed_spaces,
        "allowed_hosts": policy.allowed_hosts,
        "allow_stdio_env": policy.allow_stdio_env,
        "backend": policy.backend.as_str(),
        "created_at": policy.created_at,
        "updated_at": policy.updated_at,
    })
}

pub struct TiSecretsTool {
    store: Arc<SessionStore>,
}

impl TiSecretsTool {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for TiSecretsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: TI_SECRETS_TOOL_NAME.to_string(),
            description: "Inspect secret handle policies (`list` — metadata only, never values) and, for the built-in Horsie root bot only, manage secret policies (`upsert_policy`, `delete_policy`). \
                Use `{{secret:<alias>}}` handles in MCP configs rather than raw credentials. \
                Policy mutations always require explicit user confirmation."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "upsert_policy", "delete_policy"],
                        "description": "Operation to perform. 'list' is available to spaces, maintainers, and Ti; 'upsert_policy' and 'delete_policy' are Ti-bot-only."
                    },
                    "alias": {
                        "type": "string",
                        "description": "Secret handle alias matching ^[a-z][a-z0-9._-]{1,63}$ (required for 'upsert_policy' and 'delete_policy')."
                    },
                    "description": {
                        "type": "string",
                        "description": "Human-readable description of the secret (for 'upsert_policy')."
                    },
                    "allowed_spaces": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Explicit list of permitted space IDs. Empty means Ti-only (for 'upsert_policy')."
                    },
                    "allowed_hosts": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Allowed exact hosts (e.g. 'api.example.com') or wildcard suffixes ('*.example.com') (for 'upsert_policy')."
                    },
                    "allow_stdio_env": {
                        "type": "boolean",
                        "description": "Explicit opt-in allowing injection into stdio subprocess env (default false; for 'upsert_policy')."
                    },
                    "backend": {
                        "type": "string",
                        "enum": ["broker", "local"],
                        "description": "Resolution backend ('broker' or 'local', default 'broker'; for 'upsert_policy')."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    fn risk(&self) -> ToolRisk {
        ToolRisk::Mutating
    }

    /// Always-ask security gate for secret policy mutations (`upsert_policy`, `delete_policy`).
    /// Checked first in `Agent::evaluate_tool_policy` (and on bridges): cannot be bypassed by
    /// `FullAuto` or `AllowForSession`, and is blocked in unattended runs and subagents.
    fn confirmation_required(&self, call: &ToolCall) -> Option<String> {
        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if is_ti_secrets_write_action(action) {
            Some(format!(
                "Secret policy change ('{action}') via `{TI_SECRETS_TOOL_NAME}` requires explicit user confirmation"
            ))
        } else {
            None
        }
    }

    fn permission_rule(&self, _mode: PermissionMode, call: &ToolCall) -> Option<RuleOutcome> {
        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if action == "list" {
            Some(RuleOutcome::Allow(
                "Read-only secret policy metadata lookup auto-approved".to_string(),
            ))
        } else {
            None
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(action) = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                "Missing required argument 'action'. Must be one of: list, upsert_policy, delete_policy.",
            ));
        };

        let caller = match resolve_ti_secrets_access(&self.store, &ctx.session_id, action) {
            Ok(c) => c,
            Err(reason) => return Ok(ToolResult::error(&call.id, &call.name, reason)),
        };

        match action {
            "list" => match caller {
                TiSecretsCaller::TiAdmin => match self.store.list_secret_policies() {
                    Ok(policies) => {
                        let items: Vec<Value> =
                            policies.iter().map(policy_metadata_for_admin).collect();
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            json!({
                                "scope": "all",
                                "policies": items,
                            })
                            .to_string(),
                        ))
                    }
                    Err(err) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to list secret policies: {err}"),
                    )),
                },
                TiSecretsCaller::SpaceReadOnly { space_id } => {
                    match self.store.list_secret_policies_for_space(&space_id) {
                        Ok(policies) => {
                            let items: Vec<Value> =
                                policies.iter().map(policy_metadata_for_space).collect();
                            Ok(ToolResult::text(
                                &call.id,
                                &call.name,
                                json!({
                                    "scope": "space",
                                    "space_id": space_id,
                                    "policies": items,
                                })
                                .to_string(),
                            ))
                        }
                        Err(err) => Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("Failed to list secret policies: {err}"),
                        )),
                    }
                }
            },
            "upsert_policy" => {
                if caller != TiSecretsCaller::TiAdmin {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Secret policy mutations ('upsert_policy', 'delete_policy') are only available to the built-in Horsie bot.",
                    ));
                }
                let Some(alias) = call
                    .arguments
                    .get("alias")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'alias' for 'upsert_policy'.",
                    ));
                };

                let description = call
                    .arguments
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                let allowed_spaces = match call.arguments.get("allowed_spaces") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(arr)) => {
                        let mut out = Vec::with_capacity(arr.len());
                        for item in arr {
                            let Some(s) = item.as_str() else {
                                return Ok(ToolResult::error(
                                    &call.id,
                                    &call.name,
                                    "'allowed_spaces' entries must be strings.",
                                ));
                            };
                            out.push(s.to_string());
                        }
                        out
                    }
                    Some(_) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            "'allowed_spaces' must be an array of strings.",
                        ));
                    }
                };

                let allowed_hosts = match call.arguments.get("allowed_hosts") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(arr)) => {
                        let mut out = Vec::with_capacity(arr.len());
                        for item in arr {
                            let Some(s) = item.as_str() else {
                                return Ok(ToolResult::error(
                                    &call.id,
                                    &call.name,
                                    "'allowed_hosts' entries must be strings.",
                                ));
                            };
                            out.push(s.to_string());
                        }
                        out
                    }
                    Some(_) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            "'allowed_hosts' must be an array of strings.",
                        ));
                    }
                };

                let allow_stdio_env = call
                    .arguments
                    .get("allow_stdio_env")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                let backend = match call.arguments.get("backend") {
                    None | Some(Value::Null) => SecretBackend::Broker,
                    Some(Value::String(s)) => match SecretBackend::from_str(s.trim()) {
                        Ok(b) => b,
                        Err(err) => {
                            return Ok(ToolResult::error(&call.id, &call.name, err.to_string()));
                        }
                    },
                    Some(_) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            "'backend' must be 'broker' or 'local'.",
                        ));
                    }
                };

                let input = SecretPolicyUpsert {
                    alias: alias.to_string(),
                    description,
                    allowed_spaces,
                    allowed_hosts,
                    allow_stdio_env,
                    backend,
                };

                match self.store.upsert_secret_policy(&input) {
                    Ok(saved) => Ok(ToolResult::text(
                        &call.id,
                        &call.name,
                        json!({
                            "ok": true,
                            "policy": policy_metadata_for_admin(&saved),
                        })
                        .to_string(),
                    )),
                    Err(err) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to upsert secret policy: {err}"),
                    )),
                }
            }
            "delete_policy" => {
                if caller != TiSecretsCaller::TiAdmin {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Secret policy mutations ('upsert_policy', 'delete_policy') are only available to the built-in Horsie bot.",
                    ));
                }
                let Some(alias) = call
                    .arguments
                    .get("alias")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'alias' for 'delete_policy'.",
                    ));
                };

                match self.store.delete_secret_policy(alias) {
                    Ok(deleted) => Ok(ToolResult::text(
                        &call.id,
                        &call.name,
                        json!({
                            "ok": true,
                            "alias": alias,
                            "deleted": deleted,
                        })
                        .to_string(),
                    )),
                    Err(err) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to delete secret policy: {err}"),
                    )),
                }
            }
            other => Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!(
                    "Unknown action '{other}'. Must be one of: list, upsert_policy, delete_policy."
                ),
            )),
        }
    }
}

pub struct TiSecretsExtension {
    store: Arc<SessionStore>,
}

impl TiSecretsExtension {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }
}

impl Extension for TiSecretsExtension {
    fn id(&self) -> &str {
        "ti.secrets"
    }

    fn name(&self) -> &str {
        "Horsie Secret Policies"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_tool(Arc::new(TiSecretsTool::new(self.store.clone())));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::SettingsService;
    use crate::space_bot_tools::SpaceBotExtension;
    use crate::ti_tools::{TiAdminContext, TiAdminExtension, TiStateChange};
    use crate::{ServerConfig, start_server};
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use horsie_core::{
        ExtensionHost, HookAction, ProviderRegistry, QuestionBroker, ThinkingLevel, ToolRegistry,
    };
    use horsie_extensions::{BUILTIN_TI_SESSION_ID, prepare_bridge_context};
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ti-secrets-tool-test-{label}-{}",
            horsie_core::new_id()
        ));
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
            name: TI_SECRETS_TOOL_NAME.to_string(),
            arguments: args,
            provider_meta: Default::default(),
        }
    }

    #[tokio::test]
    async fn ti_secrets_gate_matrix_and_cross_space_isolation() {
        let dir = temp_dir("gate-matrix");
        let store = SessionStore::open(&dir).unwrap();
        let _root_bot = store.ensure_builtin_ti_bot(ThinkingLevel::Medium).unwrap();
        let space_a = store.create_space("Space A").unwrap();
        let space_b = store.create_space("Space B").unwrap();
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
            .unwrap();
        let bot_b = store
            .ensure_space_bot(&space_b.id, ThinkingLevel::Medium)
            .unwrap();
        let coding_a = store
            .create_session_in_space(&space_a.id, Some("Code A".into()), "openai", "gpt-4o")
            .unwrap();
        let coding_b = store
            .create_session_in_space(&space_b.id, Some("Code B".into()), "openai", "gpt-4o")
            .unwrap();
        let orphan_sid = "orphan-session-no-space";

        let providers = ProviderRegistry::new();
        let (tx, _) = broadcast::channel::<TiStateChange>(16);
        let settings = SettingsService::load(store.clone(), providers.clone(), tx.clone());
        let admin = TiAdminContext::new(store.clone(), settings, tx);
        let host = ExtensionHost::new(ToolRegistry::new(), providers);
        host.register_extension(Arc::new(TiAdminExtension::new(admin.clone())))
            .unwrap();
        host.register_extension(Arc::new(SpaceBotExtension::new(admin.clone())))
            .unwrap();
        host.register_extension(Arc::new(TiSecretsExtension::new(store.clone())))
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
                .contains(TI_SECRETS_TOOL_NAME)
        );
        assert!(
            bridge_tool_names(&bot_a.session_id)
                .await
                .contains(TI_SECRETS_TOOL_NAME)
        );
        assert!(
            bridge_tool_names(&coding_a.id)
                .await
                .contains(TI_SECRETS_TOOL_NAME)
        );
        assert!(
            !bridge_tool_names(orphan_sid)
                .await
                .contains(TI_SECRETS_TOOL_NAME)
        );

        // 2. Hook gate matrix:
        //    - Horsie root bot: list, upsert_policy, delete_policy all allowed
        //    - Space Maintainer & coding session: list allowed; upsert_policy & delete_policy blocked
        //    - Orphan session: all actions blocked
        for action in ["list", "upsert_policy", "delete_policy"] {
            assert!(
                check_call(
                    BUILTIN_TI_SESSION_ID,
                    TI_SECRETS_TOOL_NAME,
                    json!({ "action": action })
                )
                .await
                .is_ok(),
                "Horsie root bot must be allowed '{action}'"
            );
            assert!(
                check_call(orphan_sid, TI_SECRETS_TOOL_NAME, json!({ "action": action }))
                    .await
                    .is_err(),
                "orphan session must be denied '{action}'"
            );
        }

        for sid in [&bot_a.session_id, &coding_a.id, &bot_b.session_id, &coding_b.id] {
            assert!(
                check_call(sid, TI_SECRETS_TOOL_NAME, json!({ "action": "list" }))
                    .await
                    .is_ok(),
                "space caller {sid} must be allowed 'list'"
            );
            assert!(
                check_call(
                    sid,
                    TI_SECRETS_TOOL_NAME,
                    json!({ "action": "upsert_policy", "alias": "x_key" })
                )
                .await
                .is_err(),
                "space caller {sid} must be denied 'upsert_policy'"
            );
            assert!(
                check_call(
                    sid,
                    TI_SECRETS_TOOL_NAME,
                    json!({ "action": "delete_policy", "alias": "x_key" })
                )
                .await
                .is_err(),
                "space caller {sid} must be denied 'delete_policy'"
            );
        }

        // 3. Execute-time CRUD & cross-space isolation
        let tool = TiSecretsTool::new(store.clone());
        let ti_ctx = tool_ctx(BUILTIN_TI_SESSION_ID, dir.clone());
        let bot_a_ctx = tool_ctx(&bot_a.session_id, space_a.workspace_dir.clone());
        let coding_a_ctx = tool_ctx(&coding_a.id, space_a.workspace_dir.clone());
        let coding_b_ctx = tool_ctx(&coding_b.id, space_b.workspace_dir.clone());
        let orphan_ctx = tool_ctx(orphan_sid, dir.clone());

        // Horsie root bot creates 3 policies: Space A, Space B, and Ti-only (empty allowed_spaces).
        let r1 = tool
            .execute(
                &call(json!({
                    "action": "upsert_policy",
                    "alias": "space_a_key",
                    "description": "Only A",
                    "allowed_spaces": [space_a.id],
                    "allowed_hosts": ["api.a.example"],
                    "allow_stdio_env": false,
                    "backend": "broker"
                })),
                &ti_ctx,
            )
            .await
            .unwrap();
        assert!(!r1.is_error, "upsert space_a_key failed: {}", r1.text_summary());

        let r2 = tool
            .execute(
                &call(json!({
                    "action": "upsert_policy",
                    "alias": "space_b_key",
                    "description": "Only B",
                    "allowed_spaces": [space_b.id],
                    "allowed_hosts": ["api.b.example"],
                    "allow_stdio_env": true,
                    "backend": "local"
                })),
                &ti_ctx,
            )
            .await
            .unwrap();
        assert!(!r2.is_error);

        let r3 = tool
            .execute(
                &call(json!({
                    "action": "upsert_policy",
                    "alias": "admin_only_key",
                    "description": "Ti only",
                    "allowed_spaces": [],
                    "allowed_hosts": ["admin.example"]
                })),
                &ti_ctx,
            )
            .await
            .unwrap();
        assert!(!r3.is_error);

        // Horsie root bot sees all 3 policies.
        let ti_list: Value = serde_json::from_str(
            &tool
                .execute(&call(json!({ "action": "list" })), &ti_ctx)
                .await
                .unwrap()
                .text_summary(),
        )
        .unwrap();
        assert_eq!(ti_list["policies"].as_array().unwrap().len(), 3);

        // Space A maintainer & coding session see ONLY space_a_key (metadata-only, no allowed_spaces).
        for ctx in [&bot_a_ctx, &coding_a_ctx] {
            let res = tool
                .execute(&call(json!({ "action": "list" })), ctx)
                .await
                .unwrap();
            assert!(!res.is_error);
            let parsed: Value = serde_json::from_str(&res.text_summary()).unwrap();
            let policies = parsed["policies"].as_array().unwrap();
            assert_eq!(policies.len(), 1);
            assert_eq!(policies[0]["alias"], "space_a_key");
            assert_eq!(policies[0]["description"], "Only A");
            assert_eq!(policies[0]["allowed_hosts"], json!(["api.a.example"]));
            assert_eq!(policies[0]["allow_stdio_env"], false);
            assert_eq!(policies[0]["backend"], "broker");
            assert!(policies[0].get("value").is_none());
            assert!(policies[0].get("allowed_spaces").is_none());
        }

        // Space B sees ONLY space_b_key.
        let b_list: Value = serde_json::from_str(
            &tool
                .execute(&call(json!({ "action": "list" })), &coding_b_ctx)
                .await
                .unwrap()
                .text_summary(),
        )
        .unwrap();
        let b_policies = b_list["policies"].as_array().unwrap();
        assert_eq!(b_policies.len(), 1);
        assert_eq!(b_policies[0]["alias"], "space_b_key");

        // Direct execute-time defense-in-depth blocks non-Ti mutation & orphan list.
        let denied_upsert = tool
            .execute(
                &call(json!({ "action": "upsert_policy", "alias": "sneaky_key" })),
                &bot_a_ctx,
            )
            .await
            .unwrap();
        assert!(denied_upsert.is_error);

        let denied_orphan = tool
            .execute(&call(json!({ "action": "list" })), &orphan_ctx)
            .await
            .unwrap();
        assert!(denied_orphan.is_error);

        // Horsie root bot deletes space_b_key.
        let del = tool
            .execute(
                &call(json!({ "action": "delete_policy", "alias": "space_b_key" })),
                &ti_ctx,
            )
            .await
            .unwrap();
        assert!(!del.is_error);
        let del_json: Value = serde_json::from_str(&del.text_summary()).unwrap();
        assert_eq!(del_json["deleted"], true);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ti_secrets_confirmation_required_for_mutations_only() {
        let dir = temp_dir("confirm-gate");
        let store = SessionStore::open(&dir).unwrap();
        let tool = TiSecretsTool::new(store);

        let list_call = call(json!({ "action": "list" }));
        assert!(tool.confirmation_required(&list_call).is_none());
        assert!(matches!(
            tool.permission_rule(PermissionMode::Ask, &list_call),
            Some(RuleOutcome::Allow(_))
        ));

        let upsert_call = call(json!({
            "action": "upsert_policy",
            "alias": "demo_key",
            "allowed_hosts": ["api.example.com"]
        }));
        assert!(tool.confirmation_required(&upsert_call).is_some());
        assert!(tool.permission_rule(PermissionMode::FullAuto, &upsert_call).is_none());

        let delete_call = call(json!({
            "action": "delete_policy",
            "alias": "demo_key"
        }));
        assert!(tool.confirmation_required(&delete_call).is_some());
        assert!(tool.permission_rule(PermissionMode::FullAuto, &delete_call).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn secrets_http_routes_roundtrip_and_validation() {
        let dir = temp_dir("http-routes");
        let token = "test-server-token".to_string();
        let handle = start_server(ServerConfig::local_ephemeral(
            dir.clone(),
            Some(token.clone()),
        ))
        .await
        .unwrap();
        let base = handle.base_url();
        let client = reqwest::Client::new();

        // 1. PUT /api/v1/secrets/policies/github_pat
        let put_resp = client
            .put(format!("{base}/api/v1/secrets/policies/github_pat"))
            .bearer_auth(&token)
            .json(&json!({
                "description": "GitHub API token",
                "allowedSpaces": ["space-1"],
                "allowedHosts": ["api.github.com", "*.github.com"],
                "allowStdioEnv": false,
                "backend": "Broker"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(put_resp.status(), reqwest::StatusCode::OK);
        let created: Value = put_resp.json().await.unwrap();
        assert_eq!(created["alias"], "github_pat");
        assert_eq!(created["allowedSpaces"], json!(["space-1"]));
        assert_eq!(created["allowedHosts"], json!(["api.github.com", "*.github.com"]));
        assert_eq!(created["allowStdioEnv"], false);
        assert_eq!(created["backend"], "Broker");

        // 2. GET /api/v1/secrets/policies (all & filtered by space_id)
        let list_all: Value = client
            .get(format!("{base}/api/v1/secrets/policies"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list_all["policies"].as_array().unwrap().len(), 1);

        let list_space1: Value = client
            .get(format!("{base}/api/v1/secrets/policies?space_id=space-1"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list_space1["policies"].as_array().unwrap().len(), 1);

        let list_other: Value = client
            .get(format!("{base}/api/v1/secrets/policies?space_id=space-2"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list_other["policies"].as_array().unwrap().len(), 0);

        // 3. Invalid alias returns 400 Bad Request
        let bad_put = client
            .put(format!("{base}/api/v1/secrets/policies/BAD_ALIAS"))
            .bearer_auth(&token)
            .json(&json!({ "description": "bad" }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_put.status(), reqwest::StatusCode::BAD_REQUEST);

        // 4. DELETE /api/v1/secrets/policies/github_pat -> 200, then 404 on second delete
        let del_resp = client
            .delete(format!("{base}/api/v1/secrets/policies/github_pat"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(del_resp.status(), reqwest::StatusCode::OK);

        let del_missing = client
            .delete(format!("{base}/api/v1/secrets/policies/github_pat"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(del_missing.status(), reqwest::StatusCode::NOT_FOUND);

        handle.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
