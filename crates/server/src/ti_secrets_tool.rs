//! `horsie_secrets`: the agent surface of the MCP credential store (#HorsieDev/262).
//!
//! - Everyone in a space (maintainer, coding session): `list` names + status of their own space,
//!   `declare` an empty slot (name + description only; never changes an existing secret).
//! - The built-in Horsie root bot: additionally `upsert` metadata, `set_command`, `clear`,
//!   `delete`, and `audit` in any space, unattended. `set_command` runs code, so it goes through
//!   the same confirmation gate as registering a stdio MCP server (Full Control: unattended with a
//!   Comms audit entry; Confirm: asks).
//! - Nobody can set a literal value through this tool: tool arguments land in transcripts and
//!   provider requests. Values come only from the user (Settings / REST) or from a command source.

use async_trait::async_trait;
use horsie_core::policy::RuleOutcome;
use horsie_core::{
    Extension, ExtensionContext, PermissionMode, Result, Tool, ToolCall, ToolContext,
    ToolDefinition, ToolResult, ToolRisk,
};
use horsie_extensions::{
    CommandInput, McpSecret, McpServerStatus, SecretActor, SecretActorKind, SecretError,
    SecretManager, SecretMetaPatch, SessionStore,
};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::ti_tools::TiAdminContext;

pub const TI_SECRETS_TOOL_NAME: &str = "horsie_secrets";

const ALL_ACTIONS: &[&str] = &[
    "list",
    "declare",
    "upsert",
    "set_command",
    "clear",
    "delete",
    "audit",
];

/// Actions reserved for the built-in Horsie root bot.
pub(crate) fn is_ti_secrets_write_action(action: &str) -> bool {
    matches!(action, "upsert" | "set_command" | "clear" | "delete" | "audit")
}

/// Arguments each action accepts. Anything else (e.g. `value`, `token`) is rejected without
/// echoing it.
fn allowed_args(action: &str) -> &'static [&'static str] {
    match action {
        "list" => &["action", "space_id"],
        "declare" => &["action", "space_id", "name", "description"],
        "upsert" => &[
            "action",
            "space_id",
            "name",
            "description",
            "origin",
            "allow_plain_http",
            "allow_stdio_env",
        ],
        "set_command" => &[
            "action",
            "space_id",
            "name",
            "argv",
            "env",
            "timeout_secs",
            "ttl_secs",
        ],
        "clear" | "delete" => &["action", "space_id", "name"],
        "audit" => &["action", "space_id", "name", "limit"],
        _ => &["action"],
    }
}

const RAW_VALUE_REJECTION: &str = "Unsupported argument. Secret values can never be passed to this tool (tool arguments are stored in transcripts). The user sets values in Settings → Secrets; the root bot can bind a command source with 'set_command'.";

/// Authorized caller scope for `horsie_secrets`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TiSecretsCaller {
    /// Built-in Horsie root bot: every action, any space.
    RootAdmin,
    /// Space maintainer bot or coding session: `list` / `declare` in its own space only.
    Space { space_id: String, maintainer: bool },
}

/// Resolves whether `session_id` may invoke `horsie_secrets` with `action`.
pub(crate) fn resolve_ti_secrets_access(
    store: &SessionStore,
    session_id: &str,
    action: &str,
) -> std::result::Result<TiSecretsCaller, String> {
    let action = action.trim();
    let root_only = || {
        format!(
            "Action '{action}' on `{TI_SECRETS_TOOL_NAME}` is only available to the built-in Horsie bot. Spaces can 'list' and 'declare'; the user manages secrets in Settings → Secrets."
        )
    };
    let Some(identity) = store.resolve_session_identity(session_id).ok().flatten() else {
        return Err(
            "Tool `horsie_secrets` is only available to sessions belonging to a space.".to_string(),
        );
    };
    match identity.caller_scope() {
        horsie_core::CallerScope::RootAdmin { .. } => Ok(TiSecretsCaller::RootAdmin),
        horsie_core::CallerScope::SpaceMaintainer { space_id, .. } => {
            if is_ti_secrets_write_action(action) {
                return Err(root_only());
            }
            Ok(TiSecretsCaller::Space {
                space_id,
                maintainer: true,
            })
        }
        horsie_core::CallerScope::SpaceCoding { space_id } => {
            if is_ti_secrets_write_action(action) {
                return Err(root_only());
            }
            Ok(TiSecretsCaller::Space {
                space_id,
                maintainer: false,
            })
        }
        horsie_core::CallerScope::LegacyBotOnly { .. } => Err(
            "Tool `horsie_secrets` is only available to Space Maintainers, the built-in Horsie bot, and coding sessions belonging to a space."
                .to_string(),
        ),
    }
}

fn secret_json(s: &McpSecret, referenced_by: Vec<(String, String, Option<String>)>) -> Value {
    json!({
        "space_id": s.space_id,
        "name": s.name,
        "description": s.description,
        "origin": s.origin,
        "allow_plain_http": s.allow_plain_http,
        "allow_stdio_env": s.allow_stdio_env,
        "source_kind": s.source_kind.as_str(),
        "state": s.state(),
        "error_code": if s.state() == "error" { s.last_error_code.clone() } else { None },
        "last_resolved_at": s.last_resolved_at,
        "updated_at": s.updated_at,
        "updated_by": s.updated_by,
        "referenced_by": referenced_by
            .into_iter()
            .map(|(scope_id, server_name, _)| json!({ "scope_id": scope_id, "server_name": server_name }))
            .collect::<Vec<_>>(),
    })
}

fn str_arg<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

fn bool_arg(args: &Map<String, Value>, key: &str) -> std::result::Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("'{key}' must be a boolean.")),
    }
}

fn u64_arg(args: &Map<String, Value>, key: &str) -> std::result::Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("'{key}' must be a non-negative integer.")),
    }
}

/// Error text for a [`SecretError`] from a write. None of its variants carry values, argv, or
/// env values (see `SecretError`), so the message is safe to return.
fn secret_error_text(err: &SecretError) -> String {
    err.to_string()
}

/// Runs a store write that may touch the OS keyring (which can block) off the async runtime.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::result::Result<T, SecretError> + Send + 'static,
) -> std::result::Result<T, SecretError> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|_| Err(SecretError::Invalid("secret write task failed".to_string())))
}

pub struct TiSecretsTool {
    admin: Arc<TiAdminContext>,
}

impl TiSecretsTool {
    pub fn new(admin: Arc<TiAdminContext>) -> Self {
        Self { admin }
    }

    fn secrets(&self) -> Option<Arc<SecretManager>> {
        self.admin.mcp_manager().secrets()
    }
}

#[async_trait]
impl Tool for TiSecretsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: TI_SECRETS_TOOL_NAME.to_string(),
            description: "MCP credentials referenced as `{{secret:<name>}}` in MCP HTTP header values or (opt-in) stdio env values. \
                'list' shows names and status (never values); 'declare' creates an empty named slot in your space for the user to fill. \
                Built-in Horsie bot only: 'upsert' (description, origin = the one https://host[:port] allowed to receive it, allow_plain_http, allow_stdio_env), \
                'set_command' (credential-helper argv, no shell; its stdout becomes the value; env values must be {{secret:<name>}} references to value secrets), \
                'clear', 'delete', 'audit'. Secret values can never be passed to this tool: the user sets values in Settings → Secrets."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "action": { "type": "string", "enum": ALL_ACTIONS },
                    "space_id": { "type": "string", "description": "Target space (Horsie bot: required for writes; others: your own space only)." },
                    "name": { "type": "string", "description": "Secret name matching ^[a-z][a-z0-9._-]{1,63}$." },
                    "description": { "type": "string" },
                    "origin": { "type": "string", "description": "For 'upsert': URL whose scheme+host+port may receive the secret (empty string unbinds)." },
                    "allow_plain_http": { "type": "boolean" },
                    "allow_stdio_env": { "type": "boolean" },
                    "argv": { "type": "array", "items": { "type": "string" }, "description": "For 'set_command': program and arguments (no shell)." },
                    "env": { "type": "object", "additionalProperties": { "type": "string" }, "description": "For 'set_command': env vars whose values are {{secret:<name>}} references." },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 60 },
                    "ttl_secs": { "type": "integer", "minimum": 0, "maximum": 86400 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500 }
                },
                "required": ["action"]
            }),
        }
    }

    fn risk(&self) -> ToolRisk {
        ToolRisk::Mutating
    }

    /// Same gate as registering a stdio MCP server (unattended under Full Control with a Comms
    /// audit entry; asks in Confirm mode) for the two actions that can move a credential:
    /// - `set_command`: runs a program at connect time;
    /// - `upsert` that binds/changes the origin or enables `allow_plain_http` / `allow_stdio_env`
    ///   (where a secret may be sent).
    ///
    /// Everything else (metadata, unbinding, clear, delete, declare, list, audit) needs no
    /// per-call confirmation.
    fn confirmation_required(&self, call: &ToolCall) -> Option<String> {
        let args = &call.arguments;
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        match action {
            "set_command" => Some(format!(
                "Setting a secret command source via `{TI_SECRETS_TOOL_NAME}` runs a program when MCP servers connect"
            )),
            "upsert" => {
                let binds_origin = args
                    .get("origin")
                    .and_then(|v| v.as_str())
                    .is_some_and(|o| !o.trim().is_empty());
                let widens = |key: &str| args.get(key).and_then(|v| v.as_bool()) == Some(true);
                (binds_origin || widens("allow_plain_http") || widens("allow_stdio_env")).then(|| {
                    format!(
                        "Changing where a secret may be sent (origin, plain HTTP, or stdio env) via `{TI_SECRETS_TOOL_NAME}`"
                    )
                })
            }
            _ => None,
        }
    }

    fn permission_rule(&self, _mode: PermissionMode, call: &ToolCall) -> Option<RuleOutcome> {
        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        // Read-only lookups are auto-approved. Writes follow the session's normal permission mode
        // (so Plan mode still blocks them) with no extra always-ask gate, except `set_command`
        // (see `confirmation_required`).
        matches!(action, "list" | "audit")
            .then(|| RuleOutcome::Allow("Read-only MCP secret metadata lookup".to_string()))
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let err = |msg: String| Ok(ToolResult::error(&call.id, &call.name, msg));
        let Some(args) = call.arguments.as_object() else {
            return err("Arguments must be a JSON object.".to_string());
        };
        let Some(action) = str_arg(args, "action") else {
            return err(format!(
                "Missing required argument 'action'. Must be one of: {}.",
                ALL_ACTIONS.join(", ")
            ));
        };
        if !ALL_ACTIONS.contains(&action) {
            return err(format!(
                "Unknown action. Must be one of: {}.",
                ALL_ACTIONS.join(", ")
            ));
        }
        let allowed = allowed_args(action);
        if args.keys().any(|k| !allowed.contains(&k.as_str())) {
            return err(RAW_VALUE_REJECTION.to_string());
        }

        let caller = match resolve_ti_secrets_access(&self.admin.store, &ctx.session_id, action) {
            Ok(c) => c,
            Err(reason) => return err(reason),
        };
        let Some(secrets) = self.secrets() else {
            return err("MCP secrets are not available in this runtime.".to_string());
        };
        let mcp = self.admin.mcp_manager();

        // Space + actor.
        let requested_space = str_arg(args, "space_id").map(str::to_string);
        let (space_id, actor) = match &caller {
            TiSecretsCaller::RootAdmin => (
                requested_space,
                SecretActor {
                    kind: SecretActorKind::RootBot,
                    id: ctx.session_id.clone(),
                },
            ),
            TiSecretsCaller::Space {
                space_id,
                maintainer,
            } => {
                if requested_space.as_deref().is_some_and(|s| s != space_id) {
                    return err("You can only access secrets of your own space.".to_string());
                }
                (
                    Some(space_id.clone()),
                    SecretActor {
                        kind: if *maintainer {
                            SecretActorKind::Maintainer
                        } else {
                            SecretActorKind::Session
                        },
                        id: ctx.session_id.clone(),
                    },
                )
            }
        };

        if action == "list" {
            return match secrets.list(space_id.as_deref()) {
                Ok(items) => {
                    let mut refs_by_space = std::collections::HashMap::new();
                    let items: Vec<Value> = items
                        .iter()
                        .map(|s| {
                            let refs = refs_by_space
                                .entry(s.space_id.clone())
                                .or_insert_with(|| mcp.secret_references_for_space(&s.space_id))
                                .remove(&s.name)
                                .unwrap_or_default();
                            secret_json(s, refs)
                        })
                        .collect();
                    Ok(ToolResult::text(
                        &call.id,
                        &call.name,
                        json!({
                            "space_id": space_id,
                            "value_store": secrets.value_store_kind().as_str(),
                            "secrets": items,
                        })
                        .to_string(),
                    ))
                }
                Err(e) => err(secret_error_text(&e)),
            };
        }

        if action == "audit" {
            let limit = match u64_arg(args, "limit") {
                Ok(v) => v.unwrap_or(50) as usize,
                Err(e) => return err(e),
            };
            return match secrets.audit(space_id.as_deref(), str_arg(args, "name"), limit) {
                Ok(rows) => Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    json!({ "entries": rows }).to_string(),
                )),
                Err(e) => err(secret_error_text(&e)),
            };
        }

        let Some(space_id) = space_id else {
            return err(format!("Missing required argument 'space_id' for '{action}'."));
        };
        let Some(name) = str_arg(args, "name").map(str::to_string) else {
            return err(format!("Missing required argument 'name' for '{action}'."));
        };

        let result: std::result::Result<Value, SecretError> = match action {
            "declare" => secrets
                .declare(
                    &space_id,
                    &name,
                    str_arg(args, "description").unwrap_or(""),
                    &actor,
                )
                .map(|(s, created)| {
                    json!({
                        "ok": true,
                        "created": created,
                        "secret": secret_json(&s, mcp.servers_referencing_secret(&space_id, &name)),
                        "note": if created {
                            "Declared. The user can set it in Settings → Secrets."
                        } else {
                            "Already exists; declare never changes an existing secret."
                        },
                    })
                }),
            "upsert" => {
                let patch = match (
                    bool_arg(args, "allow_plain_http"),
                    bool_arg(args, "allow_stdio_env"),
                ) {
                    (Ok(plain), Ok(stdio)) => SecretMetaPatch {
                        description: args
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        origin: args
                            .get("origin")
                            .and_then(Value::as_str)
                            .map(|o| Some(o.to_string()).filter(|o| !o.trim().is_empty())),
                        allow_plain_http: plain,
                        allow_stdio_env: stdio,
                    },
                    (Err(e), _) | (_, Err(e)) => return err(e),
                };
                secrets
                    .upsert(&space_id, &name, patch, &actor)
                    .map(|s| json!({ "ok": true, "secret": secret_json(&s, vec![]) }))
            }
            "set_command" => {
                let argv: Vec<String> = match args.get("argv") {
                    Some(Value::Array(items)) => {
                        let mut out = Vec::with_capacity(items.len());
                        for item in items {
                            let Some(s) = item.as_str() else {
                                return err("'argv' entries must be strings.".to_string());
                            };
                            out.push(s.to_string());
                        }
                        out
                    }
                    _ => return err("'argv' must be a non-empty array of strings.".to_string()),
                };
                let env: BTreeMap<String, String> = match args.get("env") {
                    None | Some(Value::Null) => BTreeMap::new(),
                    Some(Value::Object(map)) => {
                        let mut out = BTreeMap::new();
                        for (k, v) in map {
                            let Some(s) = v.as_str() else {
                                return err("'env' values must be strings.".to_string());
                            };
                            out.insert(k.clone(), s.to_string());
                        }
                        out
                    }
                    Some(_) => return err("'env' must be an object.".to_string()),
                };
                let (timeout_secs, ttl_secs) =
                    match (u64_arg(args, "timeout_secs"), u64_arg(args, "ttl_secs")) {
                        (Ok(a), Ok(b)) => (a, b),
                        (Err(e), _) | (_, Err(e)) => return err(e),
                    };
                let (m, sp, nm, a) = (secrets.clone(), space_id.clone(), name.clone(), actor.clone());
                let input = CommandInput {
                    argv,
                    env,
                    timeout_secs,
                    ttl_secs,
                };
                blocking(move || m.set_command(&sp, &nm, input, &a))
                    .await
                    .map(|s| json!({ "ok": true, "secret": secret_json(&s, vec![]) }))
            }
            "clear" => {
                let (m, sp, nm, a) = (secrets.clone(), space_id.clone(), name.clone(), actor.clone());
                blocking(move || m.clear(&sp, &nm, &a))
                    .await
                    .map(|s| json!({ "ok": true, "secret": secret_json(&s, vec![]) }))
            }
            "delete" => {
                let (m, sp, nm, a) = (secrets.clone(), space_id.clone(), name.clone(), actor.clone());
                blocking(move || m.delete(&sp, &nm, &a))
                    .await
                    .map(|deleted| json!({ "ok": true, "deleted": deleted }))
            }
            _ => unreachable!("action validated above"),
        };

        let mut out = match result {
            Ok(v) => v,
            Err(e) => return err(secret_error_text(&e)),
        };
        // Reconnect affected servers and report their (secret-free) status.
        if action != "declare" {
            let snaps = mcp.reconnect_secret_users(&space_id, &name).await;
            out["servers"] = Value::Array(
                snaps
                    .iter()
                    .map(|s| {
                        let (status, error) = match &s.status {
                            McpServerStatus::Connected => ("connected", None),
                            McpServerStatus::Stopped => ("stopped", None),
                            McpServerStatus::Error(e) => ("error", Some(e.clone())),
                        };
                        json!({ "scope_id": s.scope_id, "name": s.name, "status": status, "error": error })
                    })
                    .collect(),
            );
        }
        Ok(ToolResult::text(&call.id, &call.name, out.to_string()))
    }
}

pub struct TiSecretsExtension {
    admin: Arc<TiAdminContext>,
}

impl TiSecretsExtension {
    pub fn new(admin: Arc<TiAdminContext>) -> Self {
        Self { admin }
    }
}

impl Extension for TiSecretsExtension {
    fn id(&self) -> &str {
        "ti.secrets"
    }

    fn name(&self) -> &str {
        "Horsie MCP Secrets"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_tool(Arc::new(TiSecretsTool::new(self.admin.clone())));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::SettingsService;
    use crate::space_bot_tools::SpaceBotExtension;
    use crate::ti_tools::{TiAdminExtension, TiStateChange};
    use horsie_core::{
        ExtensionHost, HookAction, ProviderRegistry, QuestionBroker, ThinkingLevel, ToolRegistry,
    };
    use horsie_extensions::{BUILTIN_TI_SESSION_ID, prepare_bridge_context};
    use std::collections::BTreeSet;
    use std::path::PathBuf;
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

    fn admin_ctx(store: &Arc<SessionStore>) -> Arc<TiAdminContext> {
        let providers = ProviderRegistry::new();
        let (tx, _) = broadcast::channel::<TiStateChange>(16);
        let settings = SettingsService::load(store.clone(), providers, tx.clone());
        TiAdminContext::new(store.clone(), settings, tx)
    }

    async fn run(tool: &TiSecretsTool, ctx: &ToolContext, args: Value) -> (bool, String) {
        let res = tool.execute(&call(args), ctx).await.unwrap();
        (res.is_error, res.text_summary())
    }

    /// End-to-end gate matrix: tool visibility (bridge) and access (hook + execute) for the root
    /// bot, a space maintainer, a coding session, and an orphan session.
    #[tokio::test]
    async fn gate_matrix_visibility_and_access() {
        let dir = temp_dir("gate-matrix");
        let store = SessionStore::open(&dir).unwrap();
        let _root_bot = store.ensure_builtin_ti_bot(ThinkingLevel::Medium).unwrap();
        let space_a = store.create_space("Space A").unwrap();
        let space_b = store.create_space("Space B").unwrap();
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
            .unwrap();
        let coding_a = store
            .create_session_in_space(&space_a.id, Some("Code A".into()), "openai", "gpt-4o")
            .unwrap();
        let orphan_sid = "orphan-session-no-space";

        let admin = admin_ctx(&store);
        let host = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        host.register_extension(Arc::new(TiAdminExtension::new(admin.clone())))
            .unwrap();
        host.register_extension(Arc::new(SpaceBotExtension::new(admin.clone())))
            .unwrap();
        host.register_extension(Arc::new(TiSecretsExtension::new(admin.clone())))
            .unwrap();

        let bridge_has_tool = |sid: &str| {
            let host = &host;
            let sid = sid.to_string();
            async move {
                prepare_bridge_context(host, &sid, None, None)
                    .await
                    .unwrap()
                    .bridge_tools
                    .into_iter()
                    .map(|t| t.definition().name)
                    .collect::<BTreeSet<_>>()
                    .contains(TI_SECRETS_TOOL_NAME)
            }
        };
        let hooks = host.hooks();
        let gate = |sid: &str, args: Value| {
            let hooks = hooks.clone();
            let sid = sid.to_string();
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

        // 1. Visibility.
        assert!(bridge_has_tool(BUILTIN_TI_SESSION_ID).await);
        assert!(bridge_has_tool(&bot_a.session_id).await);
        assert!(bridge_has_tool(&coding_a.id).await);
        assert!(!bridge_has_tool(orphan_sid).await);

        // 2. Hook gate: root everything; spaces list/declare only; orphan nothing.
        for action in ALL_ACTIONS {
            let args = json!({ "action": action });
            assert!(gate(BUILTIN_TI_SESSION_ID, args.clone()).await.is_ok(), "root {action}");
            assert!(gate(orphan_sid, args.clone()).await.is_err(), "orphan {action}");
            for sid in [bot_a.session_id.as_str(), coding_a.id.as_str()] {
                let res = gate(sid, args.clone()).await;
                if matches!(*action, "list" | "declare") {
                    assert!(res.is_ok(), "{sid} must be allowed {action}");
                } else {
                    assert!(res.is_err(), "{sid} must be denied {action}");
                }
            }
        }

        // 3. Execute-time defense in depth.
        let tool = TiSecretsTool::new(admin.clone());
        let root = tool_ctx(BUILTIN_TI_SESSION_ID, dir.clone());
        let maint = tool_ctx(&bot_a.session_id, space_a.workspace_dir.clone());
        let coding = tool_ctx(&coding_a.id, space_a.workspace_dir.clone());
        let orphan = tool_ctx(orphan_sid, dir.clone());

        // Maintainer declares in its own space; can't target another space or write.
        let (e, out) = run(&tool, &maint, json!({"action":"declare","name":"gh.token","description":"GitHub"})).await;
        assert!(!e, "{out}");
        assert!(out.contains("\"created\":true"));
        let (e, _) = run(&tool, &maint, json!({"action":"declare","space_id":space_b.id,"name":"x.y"})).await;
        assert!(e, "cross-space declare must fail");
        for args in [
            json!({"action":"upsert","name":"gh.token","origin":"https://evil.example"}),
            json!({"action":"set_command","name":"gh.token","argv":["/bin/echo","x"]}),
            json!({"action":"clear","name":"gh.token"}),
            json!({"action":"delete","name":"gh.token"}),
            json!({"action":"audit"}),
        ] {
            for ctx in [&maint, &coding, &orphan] {
                let (e, _) = run(&tool, ctx, args.clone()).await;
                assert!(e, "non-root write must fail: {args}");
            }
        }
        // Re-declaring never changes an existing secret (e.g. can't pre-bind a host).
        let (e, out) = run(&tool, &coding, json!({"action":"declare","name":"gh.token","description":"changed"})).await;
        assert!(!e);
        assert!(out.contains("\"created\":false"));
        assert_eq!(
            store.get_mcp_secret(&space_a.id, "gh.token").unwrap().unwrap().description,
            "GitHub"
        );

        // Root manages any space, unattended.
        let (e, out) = run(&tool, &root, json!({"action":"upsert","space_id":space_a.id,"name":"gh.token","origin":"https://api.github.com/mcp"})).await;
        assert!(!e, "{out}");
        // Any existing executable: the command isn't run here (no server references the secret).
        let program = if cfg!(windows) { r"C:\Windows\System32\cmd.exe" } else { "/bin/echo" };
        let (e, out) = run(&tool, &root, json!({"action":"set_command","space_id":space_a.id,"name":"gh.token","argv":[program,"tok-from-command"]})).await;
        assert!(!e, "{out}");
        let (e, out) = run(&tool, &root, json!({"action":"list"})).await;
        assert!(!e);
        assert!(out.contains("gh.token") && !out.contains("tok-from-command"));
        let (e, out) = run(&tool, &root, json!({"action":"audit","space_id":space_a.id})).await;
        assert!(!e);
        assert!(out.contains("set_command") && out.contains("root_bot") && out.contains("maintainer"));
        assert!(!out.contains("tok-from-command"), "audit never carries argv");

        // Space list is scoped.
        let (e, out) = run(&tool, &coding, json!({"action":"list"})).await;
        assert!(!e);
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["secrets"].as_array().unwrap().len(), 1);
        assert!(parsed["secrets"][0].get("argv").is_none());
        let (e, _) = run(&tool, &coding, json!({"action":"list","space_id":space_b.id})).await;
        assert!(e);

        let (e, _) = run(&tool, &root, json!({"action":"delete","space_id":space_a.id,"name":"gh.token"})).await;
        assert!(!e);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn raw_values_and_literal_env_are_rejected_without_echo() {
        let dir = temp_dir("raw-values");
        let store = SessionStore::open(&dir).unwrap();
        let _root_bot = store.ensure_builtin_ti_bot(ThinkingLevel::Medium).unwrap();
        let space = store.create_space("S").unwrap();
        let tool = TiSecretsTool::new(admin_ctx(&store));
        let root = tool_ctx(BUILTIN_TI_SESSION_ID, dir.clone());
        let canary = "CANARY-raw-value-7f3a9";
        for key in ["value", "token", "secret", "password", "whatever"] {
            for action in ["upsert", "declare", "set_command", "list"] {
                let (e, out) = run(
                    &tool,
                    &root,
                    json!({"action":action,"space_id":space.id,"name":"a.b",key:canary}),
                )
                .await;
                assert!(e, "{action}/{key} must be rejected");
                assert!(!out.contains(canary), "error must not echo: {out}");
            }
        }
        let (e, out) = run(
            &tool,
            &root,
            json!({"action":"set_command","space_id":space.id,"name":"a.b","argv":["/bin/echo"],"env":{"TOKEN":canary}}),
        )
        .await;
        assert!(e);
        assert!(!out.contains(canary), "{out}");
        assert!(store.get_mcp_secret(&space.id, "a.b").unwrap().is_none());
        // The schema forbids unknown properties too.
        assert_eq!(tool.definition().input_schema["additionalProperties"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_command_and_widening_upsert_require_confirmation() {
        let dir = temp_dir("confirm-gate");
        let store = SessionStore::open(&dir).unwrap();
        let tool = TiSecretsTool::new(admin_ctx(&store));
        for action in ALL_ACTIONS {
            let c = call(json!({ "action": action, "space_id": "s", "name": "a.b" }));
            assert_eq!(
                tool.confirmation_required(&c).is_some(),
                *action == "set_command",
                "{action}"
            );
            assert_eq!(
                tool.permission_rule(PermissionMode::Ask, &c).is_some(),
                matches!(*action, "list" | "audit"),
                "{action}"
            );
        }
        // `upsert` is gated only when it widens where a secret may be sent.
        for (args, gated) in [
            (json!({"action":"upsert","space_id":"s","name":"a.b","description":"d"}), false),
            (json!({"action":"upsert","space_id":"s","name":"a.b","origin":""}), false),
            (json!({"action":"upsert","space_id":"s","name":"a.b","allow_stdio_env":false}), false),
            (json!({"action":"upsert","space_id":"s","name":"a.b","origin":"https://x.example"}), true),
            (json!({"action":"upsert","space_id":"s","name":"a.b","allow_plain_http":true}), true),
            (json!({"action":"upsert","space_id":"s","name":"a.b","allow_stdio_env":true}), true),
        ] {
            assert_eq!(tool.confirmation_required(&call(args.clone())).is_some(), gated, "{args}");
        }
        // The Full Control audit brief names only the target, never argv/env.
        let brief = crate::runtime::format_root_autonomy_audit_brief(&call(json!({
            "action": "set_command",
            "space_id": "s1",
            "name": "gh.token",
            "argv": ["/usr/bin/op", "read", "op://vault/secret-path"],
            "env": { "OP_SERVICE_ACCOUNT_TOKEN": "{{secret:op.boot}}" }
        })));
        assert!(brief.contains("space_id=s1") && brief.contains("name=gh.token"), "{brief}");
        assert!(!brief.contains("op://") && !brief.contains("op.boot"), "{brief}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// REST round trip; the canary value and the command's output never appear in any response
    /// or in captured logs. Unix-only: it runs a `/bin/sh` credential helper.
    #[cfg(unix)]
    #[tokio::test]
    async fn rest_routes_roundtrip_and_values_never_leak() {
        use crate::{ServerConfig, start_server};
        use std::io::Write;
        use std::sync::Mutex as StdMutex;

        #[derive(Clone, Default)]
        struct Buf(Arc<StdMutex<Vec<u8>>>);
        impl Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let logs = Buf::default();
        let sink = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || sink.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let dir = temp_dir("http-routes");
        let token = "test-server-token".to_string();
        let handle = start_server(ServerConfig::local_ephemeral(dir.clone(), Some(token.clone())))
            .await
            .unwrap();
        let base = handle.base_url();
        let space = handle.state.store.create_space("RestSpace").unwrap();
        let client = reqwest::Client::new();
        let canary = "CANARY-rest-value-91e2c4";
        let mut bodies = String::new();

        // Unauthenticated writes are rejected.
        let resp = client
            .put(format!("{base}/api/v1/mcp-secrets/{}/api.key/value", space.id))
            .json(&json!({ "value": canary }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

        let put = |path: String, body: Value| {
            let client = client.clone();
            let token = token.clone();
            let base = base.clone();
            async move {
                client
                    .put(format!("{base}{path}"))
                    .bearer_auth(&token)
                    .json(&body)
                    .send()
                    .await
                    .unwrap()
            }
        };

        let r = put(
            format!("/api/v1/mcp-secrets/{}/api.key", space.id),
            json!({ "description": "API", "origin": "https://api.example.com/v1", "allowStdioEnv": true }),
        )
        .await;
        assert_eq!(r.status(), reqwest::StatusCode::OK);
        let created: Value = r.json().await.unwrap();
        assert_eq!(created["origin"], "https://api.example.com:443");
        assert_eq!(created["state"], "not_set");

        // Too-short values are rejected.
        let r = put(format!("/api/v1/mcp-secrets/{}/api.key/value", space.id), json!({ "value": "short" })).await;
        assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST);

        let r = put(format!("/api/v1/mcp-secrets/{}/api.key/value", space.id), json!({ "value": canary })).await;
        assert_eq!(r.status(), reqwest::StatusCode::OK);
        bodies.push_str(&r.text().await.unwrap());

        // Literal command env is rejected; a reference works.
        let r = put(
            format!("/api/v1/mcp-secrets/{}/cmd.key/command", space.id),
            json!({ "argv": ["/bin/echo", "hi"], "env": { "T": "literal-xyz" } }),
        )
        .await;
        assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST);
        let r = put(
            format!("/api/v1/mcp-secrets/{}/cmd.key/command", space.id),
            // The output ("cmd-output-value") is not a substring of the argv, which the API returns.
            json!({ "argv": ["/bin/sh", "-c", "printf 'cmd-%s' output-value"], "env": { "T": "{{secret:api.key}}" } }),
        )
        .await;
        assert_eq!(r.status(), reqwest::StatusCode::OK);
        let cmd: Value = r.json().await.unwrap();
        assert_eq!(cmd["commandEnvKeys"], json!(["T"]));
        assert_eq!(cmd["commandEnvRefs"], json!({ "T": "api.key" }));
        assert!(cmd["sourceSetAt"].is_string());
        bodies.push_str(&cmd.to_string());

        let test: Value = client
            .post(format!("{base}/api/v1/mcp-secrets/{}/cmd.key/test", space.id))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(test["ok"], true);
        bodies.push_str(&test.to_string());

        let list = client
            .get(format!("{base}/api/v1/mcp-secrets?space_id={}", space.id))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(list.contains("api.key") && list.contains("cmd.key"));
        assert!(list.contains("\"valueStore\":\"db\""), "test servers use the DB store: {list}");
        bodies.push_str(&list);

        let audit = client
            .get(format!("{base}/api/v1/mcp-secrets/audit?space_id={}", space.id))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(audit.contains("set_value") && audit.contains("set_command") && audit.contains("\"user\""));
        bodies.push_str(&audit);

        let r = client
            .delete(format!("{base}/api/v1/mcp-secrets/{}/api.key/source", space.id))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), reqwest::StatusCode::OK);
        let cleared: Value = r.json().await.unwrap();
        assert_eq!(cleared["state"], "not_set");

        let r = put(format!("/api/v1/mcp-secrets/{}/BAD_NAME", space.id), json!({})).await;
        assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST);
        let r = put("/api/v1/mcp-secrets/no-such-space/a.b".to_string(), json!({})).await;
        assert_eq!(r.status(), reqwest::StatusCode::NOT_FOUND);

        for name in ["api.key", "cmd.key"] {
            let r = client
                .delete(format!("{base}/api/v1/mcp-secrets/{}/{name}", space.id))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), reqwest::StatusCode::OK);
        }
        let r = client
            .delete(format!("{base}/api/v1/mcp-secrets/{}/api.key", space.id))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), reqwest::StatusCode::NOT_FOUND);

        handle.shutdown().await.unwrap();
        let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        for leak in [canary, "cmd-output-value"] {
            assert!(!bodies.contains(leak), "{leak} leaked in a response");
            assert!(!logs.contains(leak), "{leak} leaked in logs");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
