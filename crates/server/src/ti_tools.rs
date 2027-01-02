use crate::runtime::ServerState;
use crate::settings::{ServerSettings, SettingsService};
use async_trait::async_trait;
use horsie_core::{
    AgentTarget, BotMeta, Extension, ExtensionContext, Hook, HookAction, ModelRequest, Result,
    SpaceMeta, ThinkingLevel, Tool, ToolCall, ToolContext, ToolDefinition, ToolResult,
};
use horsie_extensions::{
    BUILTIN_TI_BOT_ID, CustomMcpServerConfig,
    MAX_FLEET_MAINTAINER_INSTRUCTIONS_BYTES, McpManager,
    McpServerSnapshot, McpServerStatus, McpTransportConfig, ROOT_SPACE_ID, RootBotAutonomy,
    SessionStore, discover_mcp_servers_from_store, extract_secret_handles, mcp_bot_scope_id,
    mcp_space_scope_id, remove_custom_mcp_server, set_custom_mcp_server_enabled,
    upsert_custom_mcp_server, validate_mcp_http_url,
};
use horsie_providers::detect_adc_status;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use tokio::sync::broadcast;

/// Live UI notification emitted whenever a Horsie or Space Bot management tool mutates state.
#[derive(Debug, Clone)]
pub enum TiStateChange {
    SettingsUpdated,
    SpacesUpdated,
    SwitchSpace(String),
    BotsUpdated,
    OpenBot { space_id: String, bot_id: String },
    SessionsUpdated,
    CancelSession { session_id: String },
    OpenSession { space_id: String, session_id: String },
    SendSessionMessage {
        space_id: String,
        session_id: String,
        prompt: String,
    },
    IssuesUpdated,
    PagesUpdated { space_id: String, page_id: Option<String> },
    BotInboxUpdated { bot_id: String },
    UserInboxUpdated { item_id: Option<String>, space_id: Option<String> },
    InterSpaceMessageCreated { message: horsie_extensions::InterSpaceMessageRecord },
    BotMessageUserCreated {
        item: horsie_extensions::CommsFeedItemRecord,
        severity: horsie_core::InboxSeverity,
    },
}

/// Async hook registered by `ServerState` so admin/bot tools can cancel and await active
/// session turns before mutating SQLite.
pub type SessionCanceller = Arc<
    dyn Fn(Vec<String>) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

/// Live execution state of a session or bot backing session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRunState {
    Idle,
    Running,
    WaitingForInput,
    WaitingOnBackgroundTasks,
}

impl SessionRunState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::WaitingForInput => "waiting_for_input",
            Self::WaitingOnBackgroundTasks => "waiting_on_background_tasks",
        }
    }
}

/// Live runtime status snapshot for a session.
#[derive(Debug, Clone)]
pub struct SessionStatusSnapshot {
    pub state: SessionRunState,
    pub is_running: bool,
    pub current_turn_started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_activity_at: chrono::DateTime<chrono::Utc>,
}

/// How a message dispatched to a session will be delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageDeliveryMode {
    Started,
    Steered,
    Queued,
}

impl MessageDeliveryMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Steered => "steered",
            Self::Queued => "queued",
        }
    }
}

/// Classifies how a new message sent to a session with `status` and `target` will be delivered.
pub fn classify_message_delivery(
    status: &SessionStatusSnapshot,
    target: &AgentTarget,
) -> MessageDeliveryMode {
    if !status.is_running {
        return MessageDeliveryMode::Started;
    }
    if status.state == SessionRunState::WaitingForInput {
        return MessageDeliveryMode::Queued;
    }
    match target {
        AgentTarget::Native { .. }
        | AgentTarget::ClaudeCode { .. }
        | AgentTarget::Pi { .. }
        | AgentTarget::Agy { .. } => MessageDeliveryMode::Steered,
    }
}

/// Synchronous hook registered by `ServerState` so admin/bot tools can inspect live session state
/// (running, waiting for input, waiting on background tasks, turn start time, last activity).
pub type SessionStatusProbe = Arc<
    dyn Fn(&str, chrono::DateTime<chrono::Utc>) -> SessionStatusSnapshot + Send + Sync,
>;

/// What a tool-initiated stop (`space_sessions stop`) did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionStopOutcome {
    /// The session was running a turn (or parked on background tasks).
    pub was_running: bool,
    /// Messages queued to run next once the stopped turn exited (e.g. sent while it waited on an
    /// approval, or popped by the turn but never run). They are kept, never dropped. On a bot
    /// session only user messages count: its queued wake-ups go back to its inbox.
    pub queued_messages: usize,
    /// A new turn started to run those queued messages, in queue order. `false` with queued
    /// messages: the stopped turn hadn't exited yet; it starts them itself when it does.
    pub queued_resumed: bool,
}

/// Async hook registered by `ServerState` so `space_sessions stop` can interrupt a running turn
/// (and tear down external CLI resources) without archiving the session. Queued messages then run
/// as the next turn.
pub type SessionStopper = Arc<
    dyn Fn(
            String,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = SessionStopOutcome> + Send>>
        + Send
        + Sync,
>;

/// Shared backend handles used by all `ti_*` management tools.
pub struct TiAdminContext {
    pub store: Arc<SessionStore>,
    pub data_dir: PathBuf,
    pub settings: Arc<SettingsService>,
    pub changes_tx: broadcast::Sender<TiStateChange>,
    session_canceller: std::sync::RwLock<Option<SessionCanceller>>,
    session_status_probe: std::sync::RwLock<Option<SessionStatusProbe>>,
    session_stopper: std::sync::RwLock<Option<SessionStopper>>,
    server_state: std::sync::RwLock<Option<Weak<ServerState>>>,
    mcp_manager: std::sync::RwLock<Option<Arc<McpManager>>>,
}

impl TiAdminContext {
    pub fn new(
        store: Arc<SessionStore>,
        settings: Arc<SettingsService>,
        changes_tx: broadcast::Sender<TiStateChange>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            data_dir: settings.data_dir().to_path_buf(),
            settings,
            changes_tx,
            session_canceller: std::sync::RwLock::new(None),
            session_status_probe: std::sync::RwLock::new(None),
            session_stopper: std::sync::RwLock::new(None),
            server_state: std::sync::RwLock::new(None),
            mcp_manager: std::sync::RwLock::new(None),
        })
    }

    pub fn set_session_canceller(&self, canceller: SessionCanceller) {
        *self
            .session_canceller
            .write()
            .expect("session_canceller rwlock poisoned") = Some(canceller);
    }

    pub fn set_session_status_probe(&self, probe: SessionStatusProbe) {
        *self
            .session_status_probe
            .write()
            .expect("session_status_probe rwlock poisoned") = Some(probe);
    }

    pub fn set_session_stopper(&self, stopper: SessionStopper) {
        *self
            .session_stopper
            .write()
            .expect("session_stopper rwlock poisoned") = Some(stopper);
    }

    pub fn session_status(
        &self,
        session_id: &str,
        updated_at: chrono::DateTime<chrono::Utc>,
    ) -> SessionStatusSnapshot {
        let probe = self
            .session_status_probe
            .read()
            .expect("session_status_probe rwlock poisoned")
            .clone();
        if let Some(probe) = probe {
            return probe(session_id, updated_at);
        }
        let is_running = self
            .store
            .running_session_ids()
            .is_some_and(|set| set.contains(session_id));
        SessionStatusSnapshot {
            state: if is_running {
                SessionRunState::Running
            } else {
                SessionRunState::Idle
            },
            is_running,
            current_turn_started_at: None,
            last_activity_at: updated_at,
        }
    }

    pub(crate) async fn stop_session(&self, session_id: &str) -> SessionStopOutcome {
        let stopper = self
            .session_stopper
            .read()
            .expect("session_stopper rwlock poisoned")
            .clone();
        if let Some(stop) = stopper {
            return stop(session_id.to_string()).await;
        }
        SessionStopOutcome {
            was_running: self
                .store
                .running_session_ids()
                .is_some_and(|set| set.contains(session_id)),
            ..Default::default()
        }
    }

    pub fn set_server_state(&self, state: Weak<ServerState>) {
        *self
            .server_state
            .write()
            .expect("server_state rwlock poisoned") = Some(state);
    }

    /// True only when `session_id` resolves to the built-in root bot (`CallerScope::RootAdmin`),
    /// accepting both the canonical and legacy root session IDs.
    pub fn is_root_admin_session(&self, session_id: &str) -> bool {
        self.store
            .resolve_session_identity(session_id)
            .ok()
            .flatten()
            .is_some_and(|id| id.is_root_admin())
    }

    pub fn server_state(&self) -> Option<Arc<ServerState>> {
        self.server_state
            .read()
            .expect("server_state rwlock poisoned")
            .as_ref()
            .and_then(Weak::upgrade)
    }

    pub fn set_mcp_manager(&self, mcp_manager: Arc<McpManager>) {
        *self
            .mcp_manager
            .write()
            .expect("mcp_manager rwlock poisoned") = Some(mcp_manager);
    }

    /// Returns the live [`McpManager`] from the bound [`ServerState`], or a lazily initialized
    /// fallback manager for isolated unit tests.
    pub fn mcp_manager(&self) -> Arc<McpManager> {
        if let Some(state) = self.server_state() {
            return state.mcp_manager.clone();
        }
        let mut guard = self
            .mcp_manager
            .write()
            .expect("mcp_manager rwlock poisoned");
        guard
            .get_or_insert_with(|| {
                McpManager::with_secret_resolver(
                    self.store.clone(),
                    Some(crate::runtime::build_secret_resolver()),
                )
            })
            .clone()
    }

    pub(crate) async fn cancel_sessions(&self, session_ids: Vec<String>) {
        if session_ids.is_empty() {
            return;
        }
        let canceller = self
            .session_canceller
            .read()
            .expect("session_canceller rwlock poisoned")
            .clone();
        if let Some(cancel) = canceller {
            cancel(session_ids).await;
        }
    }

    pub(crate) async fn cancel_session(&self, session_id: &str) {
        self.cancel_sessions(vec![session_id.to_string()]).await;
    }

    pub(crate) fn emit(&self, change: TiStateChange) {
        let _ = self.changes_tx.send(change);
    }

    fn load_settings(&self) -> ServerSettings {
        self.settings.get()
    }

    fn save_settings_with<F>(&self, f: F) -> std::io::Result<ServerSettings>
    where
        F: FnOnce(&mut ServerSettings),
    {
        self.settings.update(f)
    }

    /// A tool call's explicit agent target: `target`, else `provider_id` + `model_id` as a native
    /// pick; `None` when the call names none.
    pub(crate) fn explicit_target_from_args(
        args: &Value,
    ) -> std::result::Result<Option<AgentTarget>, String> {
        if let Some(raw) = args.get("target") {
            return serde_json::from_value::<AgentTarget>(raw.clone())
                .map(Some)
                .map_err(|e| format!("Invalid 'target' parameter: {e}"));
        }
        let arg = |key: &str| {
            args.get(key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        };
        match (arg("provider_id"), arg("model_id")) {
            (None, None) => Ok(None),
            (Some(provider_id), Some(model_id)) => Ok(Some(AgentTarget::native(provider_id, model_id))),
            _ => Err("Give both 'provider_id' and 'model_id', or a 'target'.".to_string()),
        }
    }

    /// A tool call's agent target, else [`SettingsService::default_target`] for `space`.
    pub(crate) fn target_from_args(
        &self,
        args: &Value,
        space: Option<&SpaceMeta>,
    ) -> std::result::Result<AgentTarget, String> {
        match Self::explicit_target_from_args(args)? {
            Some(target) => Ok(target),
            None => self.settings.default_target(space).map_err(|e| e.to_string()),
        }
    }

    /// What a bot runs on: its own target, else the defaults it follows (`None` when unset).
    fn effective_bot_target(&self, bot: &BotMeta) -> Option<AgentTarget> {
        bot.target.clone().or_else(|| {
            let space = self.store.get_space(&bot.space_id).ok().flatten();
            self.settings.default_target(space.as_ref()).ok()
        })
    }

    fn resolve_target_space_id(&self, requested: Option<&str>) -> std::result::Result<String, String> {
        if let Some(id) = requested.map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(Some(space)) = self.store.get_space(id) {
                return Ok(space.id);
            }
            // Allow matching by space name (case-insensitive) for convenience
            if let Ok(spaces) = self.store.list_spaces() {
                if let Some(found) = spaces
                    .into_iter()
                    .find(|s| s.name.eq_ignore_ascii_case(id))
                {
                    return Ok(found.id);
                }
            }
            return Err(format!("Space '{id}' not found."));
        }
        let settings = self.load_settings();
        if let Some(last) = settings.last_space_id {
            if let Ok(Some(_)) = self.store.get_space(&last) {
                return Ok(last);
            }
        }
        let spaces = self
            .store
            .list_user_spaces()
            .map_err(|e| format!("Failed to list spaces: {e}"))?;
        spaces
            .first()
            .map(|s| s.id.clone())
            .ok_or_else(|| "No spaces available.".to_string())
    }
}

fn parse_thinking_level(s: &str) -> Option<ThinkingLevel> {
    match s.trim().to_ascii_lowercase().as_str() {
        "off" => Some(ThinkingLevel::Off),
        "low" => Some(ThinkingLevel::Low),
        "medium" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        _ => None,
    }
}

fn thinking_level_str(t: ThinkingLevel) -> &'static str {
    match t {
        ThinkingLevel::Off => "off",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
    }
}

fn mask_secret(secret: &Option<String>) -> Value {
    match secret.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => json!({ "set": false }),
        Some(s) => {
            let tail: String = s
                .chars()
                .rev()
                .take(4)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            json!({ "set": true, "hint": format!("****{tail}") })
        }
    }
}

// ============================================================================
// Confirmation for destructive server-wide actions
// ============================================================================

/// Why a `ti_*` call is a destructive server-wide action, or `None` when it is not: deleting a
/// space, bot, or session, removing a candidate model, changing a provider's configuration
/// (keys included), or changing app settings (switching the active space alone is harmless).
fn destructive_ti_action(call: &ToolCall) -> Option<String> {
    let action = call
        .arguments
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let destructive = match call.name.as_str() {
        "horsie_spaces" | "horsie_sessions" => action == "delete",
        "horsie_bots" => {
            action == "delete"
                || (action == "update"
                    && call
                        .arguments
                        .get("readonly_bin_scripts")
                        .is_some_and(|v| !v.is_null()))
        }
        "horsie_models" => action == "remove",
        "horsie_providers" => action == "update",
        "horsie_mcp_servers" => matches!(action, "upsert" | "remove" | "set_enabled"),
        "horsie_settings" => {
            action == "update"
                && call.arguments.as_object().is_some_and(|args| {
                    args.iter().any(|(key, value)| {
                        !matches!(key.as_str(), "action" | "active_space_id") && !value.is_null()
                    })
                })
        }
        _ => false,
    };
    destructive.then(|| {
        format!(
            "'{}' action '{action}' is a destructive server-wide change and needs the user's confirmation",
            call.name
        )
    })
}

/// Hard-stop actions that MUST ALWAYS require explicit user confirmation in an attended turn
/// and can NEVER be bypassed by `root_bot_autonomy == "full"`.
fn hard_stop_ti_action(call: &ToolCall) -> bool {
    let action = call
        .arguments
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    match call.name.as_str() {
        "horsie_spaces" => action == "delete",
        "horsie_bots" => action == "delete",
        "horsie_settings" => {
            action == "update"
                && call
                    .arguments
                    .get("root_bot_autonomy")
                    .is_some_and(|v| !v.is_null())
        }
        _ => false,
    }
}


// ============================================================================
// Gate Hook: restrict all `ti_*` management tools to the built-in Horsie root bot
// ============================================================================

/// Returns `true` for server-wide `ti_*` admin tools reserved for the built-in Horsie root bot.
/// Shared agent tools that carry a `ti_` prefix (such as `ti_memory` and `ti_plugins`) are
/// governed by their own gate hooks and execute-time isolation checks instead of this admin gate.
fn is_ti_admin_tool(name: &str) -> bool {
    name.starts_with("horsie_")
        && name != crate::ti_memory_tool::TI_MEMORY_TOOL_NAME
        && name != crate::ti_plugins_tool::TI_PLUGINS_TOOL_NAME
        && name != crate::ti_page_tool::TI_PAGE_TOOL_NAME
        && name != crate::ti_secrets_tool::TI_SECRETS_TOOL_NAME
        && name != crate::ti_user_inbox_tool::TI_USER_INBOX_TOOL_NAME
        && name != crate::horsie_message_user_tool::HORSIE_MESSAGE_USER_TOOL_NAME
}

struct TiAdminToolGateHook {
    store: Arc<SessionStore>,
}

#[async_trait]
impl Hook for TiAdminToolGateHook {
    fn id(&self) -> &str {
        "ti.admin_tool_gate"
    }

    async fn before_model_request(
        &self,
        session_id: &str,
        request: &mut ModelRequest,
    ) -> Result<HookAction> {
        let is_root_admin = self
            .store
            .resolve_session_identity(session_id)
            .ok()
            .flatten()
            .is_some_and(|id| id.is_root_admin());
        if !is_root_admin {
            request.tools.retain(|t| !is_ti_admin_tool(&t.name));
        }
        Ok(HookAction::Continue)
    }

    async fn before_tool_call(
        &self,
        session_id: &str,
        call: &mut ToolCall,
    ) -> Result<HookAction> {
        let is_root_admin = self
            .store
            .resolve_session_identity(session_id)
            .ok()
            .flatten()
            .is_some_and(|id| id.is_root_admin());
        if !is_root_admin && is_ti_admin_tool(&call.name) {
            return Ok(HookAction::Block(
                "Horsie management tools are only available to the built-in Horsie bot."
                    .to_string(),
            ));
        }
        Ok(HookAction::Continue)
    }
}

// ============================================================================
// 1. ti_settings
// ============================================================================

struct TiSettingsTool {
    admin: Arc<TiAdminContext>,
}

#[async_trait]
impl Tool for TiSettingsTool {
    /// Destructive server-wide actions ([`destructive_ti_action`]) are always-ask: confirmed
    /// with the user for every call, in every permission mode (Full Auto included) and on every
    /// runtime (native, and Claude Code / Pi through the MCP bridge). Session allowances never
    /// cover them, and unattended runs (inbox wakes, schedules) are blocked, so the bot has to
    /// get the user's go-ahead in an attended turn (`ask_user`).
    fn confirmation_required(&self, call: &ToolCall) -> Option<String> {
        destructive_ti_action(call)
    }

    fn is_hard_stop_confirmation(&self, call: &ToolCall) -> bool {
        hard_stop_ti_action(call)
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "horsie_settings".to_string(),
            description: "Inspect or update general Horsie application settings (theme, thinking_level, archive_retention_days, max_subagents_per_session, active_space_id, fleet_maintainer_instructions_md, root_bot_autonomy).".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["get", "update"],
                        "description": "Whether to read ('get') or modify ('update') settings."
                    },
                    "theme": {
                        "type": "string",
                        "enum": ["dark", "light"],
                        "description": "UI theme mode."
                    },
                    "thinking_level": {
                        "type": "string",
                        "enum": ["off", "low", "medium", "high"],
                        "description": "Default global thinking level."
                    },
                    "archive_retention_days": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Number of days to keep archived sessions before purging."
                    },
                    "max_subagents_per_session": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Maximum number of subagents a single session may spawn (0 disables subagents)."
                    },
                    "active_space_id": {
                        "type": "string",
                        "description": "Space ID or name to switch the UI to."
                    },
                    "fleet_maintainer_instructions_md": {
                        "type": "string",
                        "description": "Shared base instructions Markdown injected into every Space Maintainer bot (max 64 KiB; empty string clears it)."
                    },
                    "root_bot_autonomy": {
                        "type": "string",
                        "enum": ["confirm", "full"],
                        "description": "Revocable root bot autonomy mode ('confirm' default, or 'full'). Changing this setting is a hard-stop that always requires explicit user confirmation."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("get");

        match action {
            "get" => {
                let s = self.admin.load_settings();
                let out = json!({
                    "theme": s.theme,
                    "thinking_level": thinking_level_str(s.thinking_level),
                    "archive_retention_days": s.archive_retention_days,
                    "max_subagents_per_session": s.max_subagents_per_session,
                    "last_space_id": s.last_space_id,
                    "fleet_maintainer_instructions_md": s.fleet_maintainer_instructions_md,
                    "root_bot_autonomy": s.root_bot_autonomy.as_str(),
                    "data_dir": self.admin.data_dir.display().to_string(),
                });
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&out).unwrap_or_default(),
                ))
            }
            "update" => {
                let theme = call
                    .arguments
                    .get("theme")
                    .and_then(|v| v.as_str())
                    .map(|t| t.trim().to_ascii_lowercase());
                if let Some(ref t) = theme {
                    if t != "dark" && t != "light" {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            "Invalid theme: must be 'dark' or 'light'.",
                        ));
                    }
                }

                let thinking = match call.arguments.get("thinking_level").and_then(|v| v.as_str()) {
                    Some(raw) => match parse_thinking_level(raw) {
                        Some(t) => Some(t),
                        None => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "Invalid thinking_level: must be 'off', 'low', 'medium', or 'high'.",
                            ));
                        }
                    },
                    None => None,
                };

                let archive_days = call
                    .arguments
                    .get("archive_retention_days")
                    .and_then(|v| v.as_u64())
                    .map(|d| (d as u32).max(1));

                let max_subagents = call
                    .arguments
                    .get("max_subagents_per_session")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize);

                let switch_space = match call
                    .arguments
                    .get("active_space_id")
                    .and_then(|v| v.as_str())
                {
                    Some(req) => match self.admin.resolve_target_space_id(Some(req)) {
                        Ok(id) => Some(id),
                        Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                    },
                    None => None,
                };

                let fleet_instructions = match call
                    .arguments
                    .get("fleet_maintainer_instructions_md")
                    .and_then(|v| v.as_str())
                {
                    Some(raw) => {
                        if raw.len() > MAX_FLEET_MAINTAINER_INSTRUCTIONS_BYTES {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!(
                                    "fleet_maintainer_instructions_md exceeds maximum size of {MAX_FLEET_MAINTAINER_INSTRUCTIONS_BYTES} bytes (got {} bytes).",
                                    raw.len()
                                ),
                            ));
                        }
                        Some(raw.to_string())
                    }
                    None => None,
                };

                let root_bot_autonomy = match call.arguments.get("root_bot_autonomy") {
                    Some(v) if !v.is_null() => match v.as_str().and_then(RootBotAutonomy::parse_strict) {
                        Some(mode) => Some(mode),
                        None => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "Invalid root_bot_autonomy: must be 'confirm' or 'full'.",
                            ));
                        }
                    },
                    _ => None,
                };

                let updated = match self.admin.save_settings_with(|s| {
                    if let Some(ref t) = theme {
                        s.theme = t.clone();
                    }
                    if let Some(tl) = thinking {
                        s.thinking_level = tl;
                    }
                    if let Some(days) = archive_days {
                        s.archive_retention_days = days;
                    }
                    if let Some(max_sub) = max_subagents {
                        s.max_subagents_per_session = max_sub;
                    }
                    if let Some(ref sp) = switch_space {
                        s.last_space_id = Some(sp.clone());
                    }
                    if let Some(ref md) = fleet_instructions {
                        s.fleet_maintainer_instructions_md = md.clone();
                    }
                    if let Some(autonomy) = root_bot_autonomy {
                        s.root_bot_autonomy = autonomy;
                    }
                }) {
                    Ok(s) => s,
                    Err(e) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("Failed to save settings: {e}"),
                        ));
                    }
                };

                let _ = self
                    .admin
                    .store
                    .purge_expired_archived_sessions(updated.archive_retention_days);
                if let Some(sp) = switch_space {
                    self.admin.emit(TiStateChange::SwitchSpace(sp));
                }

                let out = json!({
                    "ok": true,
                    "theme": updated.theme,
                    "thinking_level": thinking_level_str(updated.thinking_level),
                    "archive_retention_days": updated.archive_retention_days,
                    "max_subagents_per_session": updated.max_subagents_per_session,
                    "last_space_id": updated.last_space_id,
                    "fleet_maintainer_instructions_md": updated.fleet_maintainer_instructions_md,
                    "root_bot_autonomy": updated.root_bot_autonomy.as_str(),
                });
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&out).unwrap_or_default(),
                ))
            }
            other => Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!("Unsupported action '{other}'. Expected 'get' or 'update'."),
            )),
        }
    }
}

// ============================================================================
// 2. ti_spaces
// ============================================================================

struct TiSpacesTool {
    admin: Arc<TiAdminContext>,
}

#[async_trait]
impl Tool for TiSpacesTool {
    /// Destructive server-wide actions ([`destructive_ti_action`]) are always-ask: confirmed
    /// with the user for every call, in every permission mode (Full Auto included) and on every
    /// runtime (native, and Claude Code / Pi through the MCP bridge). Session allowances never
    /// cover them, and unattended runs (inbox wakes, schedules) are blocked, so the bot has to
    /// get the user's go-ahead in an attended turn (`ask_user`).
    fn confirmation_required(&self, call: &ToolCall) -> Option<String> {
        destructive_ti_action(call)
    }

    fn is_hard_stop_confirmation(&self, call: &ToolCall) -> bool {
        hard_stop_ti_action(call)
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "horsie_spaces".to_string(),
            description: "Manage Horsie spaces: list, create, rename, update_defaults, switch, or delete spaces.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "create", "rename", "update_defaults", "switch", "delete"]
                    },
                    "space_id": {
                        "type": "string",
                        "description": "Target space ID or name (required for rename, update_defaults, switch, delete)."
                    },
                    "name": {
                        "type": "string",
                        "description": "Name for the space (required for create and rename)."
                    },
                    "default_target": {
                        "type": ["object", "null"],
                        "description": "Default agent target for new sessions in the space (null clears it): {\"type\":\"native\",\"provider_id\":\"...\",\"model_id\":\"...\"} | {\"type\":\"claude_code\",\"model\":\"sonnet\"} | {\"type\":\"pi\",\"model\":\"...\"} | {\"type\":\"agy\",\"model\":\"...\"}."
                    },
                    "default_thinking_level": {
                        "type": "string",
                        "enum": ["off", "low", "medium", "high"],
                        "description": "Default thinking level for the space."
                    },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional tags for grouping and filtering the space (lowercased, deduplicated, <= 32 chars/tag, <= 20 tags/space; pass [] to clear on update_defaults)."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("list");

        match action {
            "list" => {
                let spaces = match self.admin.store.list_spaces() {
                    Ok(s) => s,
                    Err(e) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("Failed to list spaces: {e}"),
                        ));
                    }
                };
                let active_id = self.admin.load_settings().last_space_id;
                let items: Vec<Value> = spaces
                    .into_iter()
                    .map(|s| {
                        let is_active = active_id.as_deref() == Some(s.id.as_str());
                        let memory_dir = self.admin.store.space_memory_dir(&s.id);
                        let memory_index_path = self.admin.store.space_memory_index_path(&s.id);
                        json!({
                            "id": s.id,
                            "name": s.name,
                            "is_root": s.is_root(),
                            "active": is_active,
                            "default_target": s.default_target,
                            "default_thinking_level": s.default_thinking_level.map(thinking_level_str),
                            "workspace_dir": s.workspace_dir.to_string_lossy(),
                            "computer_control_enabled": s.computer_control_enabled,
                            "computer_control_allowed_apps": s.computer_control_allowed_apps,
                            "tags": s.tags,
                            "memory_dir": memory_dir.to_string_lossy(),
                            "memory_index_path": memory_index_path.to_string_lossy(),
                            "created_at": s.created_at.to_rfc3339(),
                        })
                    })
                    .collect();
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({ "spaces": items }))
                    .unwrap_or_default(),
                ))
            }
            "create" => {
                let name = call
                    .arguments
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if name.is_empty() {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'name' parameter.",
                    ));
                }
                let requested_tags: Option<Vec<String>> = match call.arguments.get("tags") {
                    None | Some(Value::Null) => None,
                    Some(raw) => match serde_json::from_value::<Vec<String>>(raw.clone()) {
                        Ok(list) => match horsie_core::normalize_space_tags(&list) {
                            Ok(normalized) => Some(normalized),
                            Err(e) => {
                                return Ok(ToolResult::error(
                                    &call.id,
                                    &call.name,
                                    format!("Invalid tags: {e}"),
                                ));
                            }
                        },
                        Err(e) => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!("Invalid tags: {e}"),
                            ));
                        }
                    },
                };
                match self.admin.store.create_space(name) {
                    Ok(mut space) => {
                        if let Some(tags) = requested_tags {
                            match self.admin.store.set_space_tags(&space.id, &tags) {
                                Ok(updated) => space = updated,
                                Err(e) => {
                                    return Ok(ToolResult::error(
                                        &call.id,
                                        &call.name,
                                        format!("Failed to set space tags: {e}"),
                                    ));
                                }
                            }
                        }
                        let settings = self.admin.load_settings();
                        let space_bot = self
                            .admin
                            .store
                            .ensure_space_bot(&space.id, settings.thinking_level)
                            .ok();
                        self.admin.emit(TiStateChange::SpacesUpdated);
                        self.admin.emit(TiStateChange::BotsUpdated);
                        let memory_dir = self.admin.store.space_memory_dir(&space.id);
                        let memory_index_path = self.admin.store.space_memory_index_path(&space.id);
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "space": {
                                    "id": space.id,
                                    "name": space.name,
                                    "tags": space.tags,
                                    "memory_dir": memory_dir.to_string_lossy(),
                                    "memory_index_path": memory_index_path.to_string_lossy(),
                                    "workspace_dir": space.workspace_dir.to_string_lossy(),
                                    "created_at": space.created_at.to_rfc3339(),
                                    "space_bot_id": space_bot.as_ref().map(|b| b.id.clone()),
                                }
                            }))
                            .unwrap_or_default(),
                        ))
                    }
                    Err(e) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to create space: {e}"),
                    )),
                }
            }
            "rename" => {
                let req_id = call.arguments.get("space_id").and_then(|v| v.as_str());
                if req_id.map(str::trim).unwrap_or("").is_empty() {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'space_id' parameter.",
                    ));
                }
                let space_id = match self.admin.resolve_target_space_id(req_id) {
                    Ok(id) => id,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                };
                let name = call
                    .arguments
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if name.is_empty() {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'name' parameter.",
                    ));
                }
                match self.admin.store.rename_space(&space_id, name) {
                    Ok(space) => {
                        self.admin.emit(TiStateChange::SpacesUpdated);
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "space": {
                                    "id": space.id,
                                    "name": space.name,
                                    "tags": space.tags,
                                    "created_at": space.created_at.to_rfc3339(),
                                }
                            }))
                            .unwrap_or_default(),
                        ))
                    }
                    Err(e) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to rename space: {e}"),
                    )),
                }
            }
            "update_defaults" => {
                let req_id = call.arguments.get("space_id").and_then(|v| v.as_str());
                let space_id = match self.admin.resolve_target_space_id(req_id) {
                    Ok(id) => id,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                };
                let existing = match self.admin.store.get_space(&space_id) {
                    Ok(Some(s)) => s,
                    _ => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("Space '{space_id}' not found."),
                        ));
                    }
                };

                let default_target = match call.arguments.get("default_target") {
                    None => existing.default_target,
                    Some(Value::Null) => None,
                    Some(raw) => match serde_json::from_value::<AgentTarget>(raw.clone()) {
                        Ok(t) => Some(t),
                        Err(e) => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!("Invalid default_target: {e}"),
                            ));
                        }
                    },
                };
                let default_thinking_level = match call.arguments.get("default_thinking_level") {
                    None => existing.default_thinking_level,
                    Some(Value::Null) => None,
                    Some(Value::String(s)) if s.trim().is_empty() => None,
                    Some(Value::String(s)) => match parse_thinking_level(s) {
                        Some(tl) => Some(tl),
                        None => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "Invalid default_thinking_level.",
                            ));
                        }
                    },
                    _ => existing.default_thinking_level,
                };

                let requested_tags: Option<Vec<String>> = match call.arguments.get("tags") {
                    None => None,
                    Some(raw) => match serde_json::from_value::<Vec<String>>(raw.clone()) {
                        Ok(list) => match horsie_core::normalize_space_tags(&list) {
                            Ok(normalized) => Some(normalized),
                            Err(e) => {
                                return Ok(ToolResult::error(
                                    &call.id,
                                    &call.name,
                                    format!("Invalid tags: {e}"),
                                ));
                            }
                        },
                        Err(e) => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!("Invalid tags: {e}"),
                            ));
                        }
                    },
                };

                if let Err(e) = self.admin.store.update_space_defaults(
                    &space_id,
                    default_target.as_ref(),
                    default_thinking_level,
                ) {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to update space defaults: {e}"),
                    ));
                }
                let final_tags = if let Some(tags) = requested_tags {
                    match self.admin.store.set_space_tags(&space_id, &tags) {
                        Ok(updated) => updated.tags,
                        Err(e) => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!("Failed to update space tags: {e}"),
                            ));
                        }
                    }
                } else {
                    existing.tags
                };
                self.admin.emit(TiStateChange::SpacesUpdated);
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "space_id": space_id,
                        "default_target": default_target,
                        "default_thinking_level": default_thinking_level.map(thinking_level_str),
                        "tags": final_tags,
                    }))
                    .unwrap_or_default(),
                ))
            }
            "switch" => {
                let req_id = call.arguments.get("space_id").and_then(|v| v.as_str());
                let space_id = match self.admin.resolve_target_space_id(req_id) {
                    Ok(id) => id,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                };
                let _ = self.admin.save_settings_with(|s| {
                    s.last_space_id = Some(space_id.clone());
                });
                self.admin
                    .emit(TiStateChange::SwitchSpace(space_id.clone()));
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({ "ok": true, "active_space_id": space_id }))
                        .unwrap_or_default(),
                ))
            }
            "delete" => {
                let req_id = call.arguments.get("space_id").and_then(|v| v.as_str());
                if req_id.map(str::trim).unwrap_or("").is_empty() {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'space_id' parameter.",
                    ));
                }
                let space_id = match self.admin.resolve_target_space_id(req_id) {
                    Ok(id) => id,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                };
                let can_delete = space_id != ROOT_SPACE_ID
                    && self
                        .admin
                        .store
                        .list_user_spaces()
                        .map(|s| s.len() > 1)
                        .unwrap_or(false);
                let session_ids = if can_delete {
                    self.admin
                        .store
                        .list_all_session_ids_in_space(&space_id)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                if !session_ids.is_empty() {
                    self.admin.cancel_sessions(session_ids.clone()).await;
                }
                match self.admin.store.delete_space(&space_id) {
                    Ok(()) => {
                        for sid in session_ids {
                            self.admin.emit(TiStateChange::CancelSession {
                                session_id: sid,
                            });
                        }
                        self.admin.emit(TiStateChange::SpacesUpdated);
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({ "ok": true, "deleted_space_id": space_id }))
                                .unwrap_or_default(),
                        ))
                    }
                    Err(e) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to delete space: {e}"),
                    )),
                }
            }
            other => Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!("Unsupported action '{other}'."),
            )),
        }
    }
}

// ============================================================================
// 3. horsie_providers
// ============================================================================

struct TiProvidersTool {
    admin: Arc<TiAdminContext>,
}

#[async_trait]
impl Tool for TiProvidersTool {
    /// Destructive server-wide actions ([`destructive_ti_action`]) are always-ask: confirmed
    /// with the user for every call, in every permission mode (Full Auto included) and on every
    /// runtime (native, and Claude Code / Pi through the MCP bridge). Session allowances never
    /// cover them, and unattended runs (inbox wakes, schedules) are blocked, so the bot has to
    /// get the user's go-ahead in an attended turn (`ask_user`).
    fn confirmation_required(&self, call: &ToolCall) -> Option<String> {
        destructive_ti_action(call)
    }

    fn is_hard_stop_confirmation(&self, call: &ToolCall) -> bool {
        hard_stop_ti_action(call)
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "horsie_providers".to_string(),
            description: "Inspect or configure Horsie model providers (vertex, openai, anthropic).".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "get", "update"]
                    },
                    "provider_id": {
                        "type": "string",
                        "enum": ["vertex", "openai", "anthropic"],
                        "description": "Provider ID (required for get and update)."
                    },
                    "project_id": {
                        "type": "string",
                        "description": "Vertex AI GCP project ID."
                    },
                    "location": {
                        "type": "string",
                        "description": "Vertex AI location (e.g. 'global', 'us-central1')."
                    },
                    "include_thoughts": {
                        "type": "boolean",
                        "description": "Whether Vertex AI requests include model thoughts."
                    },
                    "name": {
                        "type": "string",
                        "description": "Display name for OpenAI-compatible provider."
                    },
                    "base_url": {
                        "type": "string",
                        "description": "Base URL for openai or anthropic provider."
                    },
                    "api_key": {
                        "type": "string",
                        "description": "API key for openai or anthropic provider (pass empty string to clear)."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("list");

        let provider_summary = |pid: &str| -> Value {
            let cfg = self.admin.load_settings();
            match pid {
                "vertex" => json!({
                    "id": "vertex",
                    "name": "Vertex AI (Gemini)",
                    "project_id": cfg.vertex.project_id,
                    "location": cfg.vertex.location,
                    "include_thoughts": cfg.vertex.include_thoughts,
                    "adc_status": detect_adc_status(),
                    "models": cfg.vertex.models,
                }),
                "openai" => json!({
                    "id": "openai",
                    "name": cfg.openai.name,
                    "base_url": cfg.openai.base_url,
                    "api_key": mask_secret(&cfg.openai.api_key),
                    "models": cfg.openai.models,
                }),
                "anthropic" => json!({
                    "id": "anthropic",
                    "name": "Anthropic (Claude)",
                    "base_url": cfg.anthropic.base_url,
                    "api_key": mask_secret(&cfg.anthropic.api_key),
                    "models": cfg.anthropic.models,
                }),
                _ => json!({ "id": pid, "error": "unknown provider" }),
            }
        };

        match action {
            "list" => {
                let out = json!({
                    "providers": [
                        provider_summary("vertex"),
                        provider_summary("openai"),
                        provider_summary("anthropic"),
                    ]
                });
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&out).unwrap_or_default(),
                ))
            }
            "get" => {
                let pid = call
                    .arguments
                    .get("provider_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if !matches!(pid, "vertex" | "openai" | "anthropic") {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Invalid or missing provider_id. Must be 'vertex', 'openai', or 'anthropic'.",
                    ));
                }
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&provider_summary(pid)).unwrap_or_default(),
                ))
            }
            "update" => {
                let pid = call
                    .arguments
                    .get("provider_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if !matches!(pid, "vertex" | "openai" | "anthropic") {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Invalid or missing provider_id. Must be 'vertex', 'openai', or 'anthropic'.",
                    ));
                }
                let args = &call.arguments;
                let str_arg = |key: &str| {
                    args.get(key)
                        .and_then(|v| v.as_str())
                        .map(|v| v.trim().to_string())
                };
                // Absent leaves the key alone; null or empty clears it.
                let api_key = args.get("api_key").map(|val| match val {
                    Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                    _ => None,
                });
                let saved = self.admin.save_settings_with(|s| match pid {
                    "vertex" => {
                        if let Some(p) = str_arg("project_id") {
                            s.vertex.project_id = p;
                        }
                        if let Some(loc) = str_arg("location") {
                            s.vertex.location = loc;
                        }
                        if let Some(inc) = args.get("include_thoughts").and_then(|v| v.as_bool()) {
                            s.vertex.include_thoughts = inc;
                        }
                    }
                    "openai" => {
                        if let Some(n) = str_arg("name").filter(|n| !n.is_empty()) {
                            s.openai.name = n;
                        }
                        if let Some(url) = str_arg("base_url").filter(|u| !u.is_empty()) {
                            s.openai.base_url = url;
                        }
                        if let Some(key) = api_key.clone() {
                            s.openai.api_key = key;
                        }
                    }
                    _ => {
                        if let Some(url) = str_arg("base_url").filter(|u| !u.is_empty()) {
                            s.anthropic.base_url = url;
                        }
                        if let Some(key) = api_key.clone() {
                            s.anthropic.api_key = key;
                        }
                    }
                });
                if let Err(e) = saved {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to save settings: {e}"),
                    ));
                }
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "provider": provider_summary(pid),
                    }))
                    .unwrap_or_default(),
                ))
            }
            other => Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!("Unsupported action '{other}'."),
            )),
        }
    }
}

// ============================================================================
// 4. ti_models
// ============================================================================

struct TiModelsTool {
    admin: Arc<TiAdminContext>,
}

#[async_trait]
impl Tool for TiModelsTool {
    /// Destructive server-wide actions ([`destructive_ti_action`]) are always-ask: confirmed
    /// with the user for every call, in every permission mode (Full Auto included) and on every
    /// runtime (native, and Claude Code / Pi through the MCP bridge). Session allowances never
    /// cover them, and unattended runs (inbox wakes, schedules) are blocked, so the bot has to
    /// get the user's go-ahead in an attended turn (`ask_user`).
    fn confirmation_required(&self, call: &ToolCall) -> Option<String> {
        destructive_ti_action(call)
    }

    fn is_hard_stop_confirmation(&self, call: &ToolCall) -> bool {
        hard_stop_ti_action(call)
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "horsie_models".to_string(),
            description: "List, add, or remove candidate models for any provider (vertex, openai, anthropic).".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "add", "remove"]
                    },
                    "provider_id": {
                        "type": "string",
                        "enum": ["vertex", "openai", "anthropic"],
                        "description": "Provider ID (optional for list; required for add/remove)."
                    },
                    "model_id": {
                        "type": "string",
                        "description": "Model ID to add or remove."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("list");

        match action {
            "list" => {
                let filter = call.arguments.get("provider_id").and_then(|v| v.as_str());
                let cfg = self.admin.load_settings();
                let mut map = serde_json::Map::new();
                if filter.is_none() || filter == Some("vertex") {
                    map.insert(
                        "vertex".to_string(),
                        json!(cfg.vertex.models),
                    );
                }
                if filter.is_none() || filter == Some("openai") {
                    map.insert(
                        "openai".to_string(),
                        json!(cfg.openai.models),
                    );
                }
                if filter.is_none() || filter == Some("anthropic") {
                    map.insert(
                        "anthropic".to_string(),
                        json!(cfg.anthropic.models),
                    );
                }
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&Value::Object(map)).unwrap_or_default(),
                ))
            }
            "add" | "remove" => {
                let pid = call
                    .arguments
                    .get("provider_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let model_id = call
                    .arguments
                    .get("model_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if model_id.is_empty() {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'model_id' parameter.",
                    ));
                }
                if !matches!(pid, "vertex" | "openai" | "anthropic") {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Invalid provider_id. Must be 'vertex', 'openai', or 'anthropic'.",
                    ));
                }
                let saved = self.admin.save_settings_with(|s| {
                    let models = match pid {
                        "vertex" => &mut s.vertex.models,
                        "openai" => &mut s.openai.models,
                        _ => &mut s.anthropic.models,
                    };
                    if action == "add" {
                        if !models.iter().any(|m| m == model_id) {
                            models.push(model_id.to_string());
                        }
                    } else {
                        models.retain(|m| m != model_id);
                    }
                });
                let updated_models = match saved {
                    Ok(s) => match pid {
                        "vertex" => s.vertex.models,
                        "openai" => s.openai.models,
                        _ => s.anthropic.models,
                    },
                    Err(e) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("Failed to persist settings: {e}"),
                        ));
                    }
                };
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "provider_id": pid,
                        "models": updated_models,
                    }))
                    .unwrap_or_default(),
                ))
            }
            other => Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!("Unsupported action '{other}'."),
            )),
        }
    }
}

// ============================================================================
// 5. ti_bots
// ============================================================================

struct TiBotsTool {
    admin: Arc<TiAdminContext>,
}

#[async_trait]
impl Tool for TiBotsTool {
    /// Destructive server-wide actions ([`destructive_ti_action`]) are always-ask: confirmed
    /// with the user for every call, in every permission mode (Full Auto included) and on every
    /// runtime (native, and Claude Code / Pi through the MCP bridge). Session allowances never
    /// cover them, and unattended runs (inbox wakes, schedules) are blocked, so the bot has to
    /// get the user's go-ahead in an attended turn (`ask_user`).
    fn confirmation_required(&self, call: &ToolCall) -> Option<String> {
        destructive_ti_action(call)
    }

    fn is_hard_stop_confirmation(&self, call: &ToolCall) -> bool {
        hard_stop_ti_action(call)
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "horsie_bots".to_string(),
            description: "Manage bots in any space: list, create, update, pause, resume, open in UI, reset_worker (terminate/evict a wedged ACP worker and optionally drain pending messages), or delete.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "create", "update", "pause", "resume", "open", "reset_worker", "delete"]
                    },
                    "space_id": {
                        "type": "string",
                        "description": "Space ID or name. For 'list', omit to list across all spaces. For 'create', defaults to active space."
                    },
                    "bot_id": {
                        "type": "string",
                        "description": "Target bot ID (required for update, pause, resume, open, reset_worker, delete)."
                    },
                    "drain_pending": {
                        "type": "boolean",
                        "description": "For reset_worker: if true (default), start a fresh turn to drain queued pending_messages after resetting the worker (skipped if the bot is paused)."
                    },
                    "name": {
                        "type": "string",
                        "description": "Bot display name."
                    },
                    "icon": {
                        "type": "string",
                        "description": "Emoji icon for the bot (e.g. '🤖', '🔍', '🛠️')."
                    },
                    "initial_prompt": {
                        "type": "string",
                        "description": "Initial instructions written to agent.md when creating a bot."
                    },
                    "agent_md": {
                        "type": "string",
                        "description": "Updated agent.md contents (for update)."
                    },
                    "memory_index": {
                        "type": "string",
                        "description": "Updated root memory/index.md contents (for update)."
                    },
                    "provider_id": {
                        "type": "string",
                        "description": "Native model provider ID (e.g. 'vertex', 'openai', 'anthropic'); give with model_id."
                    },
                    "model_id": {
                        "type": "string",
                        "description": "Native model ID; give with provider_id."
                    },
                    "target": {
                        "type": "object",
                        "description": "Typed agent target overriding provider_id/model_id: {\"type\":\"native\",\"provider_id\":\"...\",\"model_id\":\"...\"} | {\"type\":\"claude_code\",\"model\":\"sonnet\"} | {\"type\":\"pi\",\"model\":\"...\"} | {\"type\":\"agy\",\"model\":\"...\"}. Omit on create to follow the space default, then the global default."
                    },
                    "clear_target": {
                        "type": "boolean",
                        "description": "For update: make the bot follow the space default, then the global default."
                    },
                    "thinking_level": {
                        "type": "string",
                        "enum": ["off", "low", "medium", "high"]
                    },
                    "auto_compact_threshold": {
                        "type": "integer",
                        "minimum": 5,
                        "description": "Fallback message count threshold for auto-compaction when the model's context window is unknown (default 1000)."
                    },
                    "avatar_path": {
                        "type": "string",
                        "description": "For update: local file path to a PNG, JPEG, or WebP image (<= 2 MiB) to set as the bot's custom avatar. Cannot be combined with clear_avatar: true."
                    },
                    "clear_avatar": {
                        "type": "boolean",
                        "description": "For update: clear the bot's custom avatar image and revert to its emoji icon. Cannot be combined with avatar_path."
                    },
                    "readonly_bin_scripts": {
                        "type": "array",
                        "items": {
                            "oneOf": [
                                { "type": "string" },
                                {
                                    "type": "object",
                                    "properties": {
                                        "script": { "type": "string" },
                                        "args_prefix": {
                                            "type": "array",
                                            "items": { "type": "string" },
                                            "minItems": 1
                                        },
                                        "allow_extra_args": { "type": "boolean" }
                                    },
                                    "required": ["script", "args_prefix"],
                                    "additionalProperties": false
                                }
                            ]
                        },
                        "description": "For update: explicit allowlist of read-only scripts under `<bot_dir>/bin/`. Each item may be a plain relative script path string (e.g. `ghs` or `ops/worker-logs.sh`) or an arg-pinned object `{\"script\": \"asc/run.sh\", \"args_prefix\": [\"state.mjs\"], \"allow_extra_args\": false}` (`allow_extra_args` defaults to `false`). Written to `<bot_dir>/readonly-bin.json`. Requires explicit user confirmation."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("list");

        match action {
            "list" => {
                let target_spaces = if let Some(req) =
                    call.arguments.get("space_id").and_then(|v| v.as_str())
                {
                    let id = match self.admin.resolve_target_space_id(Some(req)) {
                        Ok(id) => id,
                        Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                    };
                    vec![id]
                } else {
                    self.admin
                        .store
                        .list_spaces()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|s| s.id)
                        .collect()
                };

                let mut items = Vec::new();
                for sid in target_spaces {
                    if let Ok(bots) = self.admin.store.list_bots_in_space(&sid) {
                        for b in bots {
                            let memory_dir = self.admin.store.bot_memory_dir(&b.id);
                            let memory_index_path = self.admin.store.bot_memory_index_path(&b.id);
                            items.push(json!({
                                "id": b.id,
                                "space_id": b.space_id,
                                "session_id": b.session_id,
                                "name": b.name,
                                "icon": b.icon,
                                "target": b.target,
                                "effective_target": self.admin.effective_bot_target(&b),
                                "thinking_level": thinking_level_str(b.thinking_level),
                                "memory_dir": memory_dir.display().to_string(),
                                "memory_index_path": memory_index_path.display().to_string(),
                                "paused": b.paused,
                                "auto_compact_threshold": b.auto_compact_threshold,
                                "avatar_url": b.avatar_url(),
                                "has_avatar": b.avatar_version.is_some(),
                                "avatar_version": b.avatar_version,
                                "readonly_bin_scripts": horsie_core::policy::load_bot_readonly_bin_manifest(&b.bot_dir),
                            }));
                        }
                    }
                }
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({ "bots": items })).unwrap_or_default(),
                ))
            }
            "create" => {
                let name = call
                    .arguments
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if name.is_empty() {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'name' parameter.",
                    ));
                }
                let space_id = match self.admin.resolve_target_space_id(
                    call.arguments.get("space_id").and_then(|v| v.as_str()),
                ) {
                    Ok(id) => id,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                };
                let space_meta = self.admin.store.get_space(&space_id).ok().flatten();
                let settings = self.admin.load_settings();
                let target = match TiAdminContext::explicit_target_from_args(&call.arguments) {
                    Ok(t) => t,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                };

                let thinking_level = call
                    .arguments
                    .get("thinking_level")
                    .and_then(|v| v.as_str())
                    .and_then(parse_thinking_level)
                    .or_else(|| space_meta.as_ref().and_then(|s| s.default_thinking_level))
                    .unwrap_or(settings.thinking_level);

                let icon = call
                    .arguments
                    .get("icon")
                    .and_then(|v| v.as_str())
                    .unwrap_or("🤖");
                let initial_prompt = call
                    .arguments
                    .get("initial_prompt")
                    .or_else(|| call.arguments.get("agent_md"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                match self.admin.store.create_bot(
                    &space_id,
                    name,
                    icon,
                    initial_prompt,
                    target,
                    thinking_level,
                ) {
                    Ok(bot) => {
                        self.admin.emit(TiStateChange::BotsUpdated);
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "bot": {
                                    "id": bot.id,
                                    "space_id": bot.space_id,
                                    "session_id": bot.session_id,
                                    "name": bot.name,
                                    "icon": bot.icon,
                                    "target": bot.target,
                                    "effective_target": self.admin.effective_bot_target(&bot),
                                    "thinking_level": thinking_level_str(bot.thinking_level),
                                }
                            }))
                            .unwrap_or_default(),
                        ))
                    }
                    Err(e) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to create bot: {e}"),
                    )),
                }
            }
            "update" | "pause" | "resume" | "open" | "reset_worker" | "delete" => {
                let bot_id = call
                    .arguments
                    .get("bot_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if bot_id.is_empty() {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'bot_id' parameter.",
                    ));
                }
                if action == "delete" {
                    if bot_id == BUILTIN_TI_BOT_ID {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            "Cannot delete the built-in Horsie bot.",
                        ));
                    }
                    let bot_session_id = self
                        .admin
                        .store
                        .get_bot(bot_id)
                        .ok()
                        .flatten()
                        .filter(|b| b.space_id == ROOT_SPACE_ID)
                        .map(|b| b.session_id);
                    if let Some(ref sid) = bot_session_id {
                        self.admin.cancel_session(sid).await;
                    }
                    return match self.admin.store.delete_bot(bot_id) {
                        Ok(()) => {
                            if let Some(sid) = bot_session_id {
                                self.admin.emit(TiStateChange::CancelSession {
                                    session_id: sid,
                                });
                            }
                            self.admin.emit(TiStateChange::BotsUpdated);
                            Ok(ToolResult::text(
                                &call.id,
                                &call.name,
                                serde_json::to_string_pretty(&json!({ "ok": true, "deleted_bot_id": bot_id }))
                                    .unwrap_or_default(),
                            ))
                        }
                        Err(e) => Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("Failed to delete bot: {e}"),
                        )),
                    };
                }

                let mut bot = match self.admin.store.get_bot(bot_id) {
                    Ok(Some(b)) => b,
                    _ => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("Bot '{bot_id}' not found."),
                        ));
                    }
                };

                if action == "open" {
                    if bot.id == BUILTIN_TI_BOT_ID {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            "The built-in Horsie bot is already open in the floating panel.",
                        ));
                    }
                    self.admin.emit(TiStateChange::OpenBot {
                        space_id: bot.space_id.clone(),
                        bot_id: bot.id.clone(),
                    });
                    return Ok(ToolResult::text(
                        &call.id,
                        &call.name,
                        serde_json::to_string_pretty(&json!({ "ok": true, "opened_bot_id": bot.id, "space_id": bot.space_id }))
                            .unwrap_or_default(),
                    ));
                }

                if action == "reset_worker" {
                    if bot.session_id == ctx.session_id {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            "Cannot reset the currently executing bot's own worker.",
                        ));
                    }
                    let drain_pending = call
                        .arguments
                        .get("drain_pending")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    if let Some(state) = self.admin.server_state() {
                        return match state.reset_bot_worker(&bot.id, drain_pending).await {
                            Ok(res) => Ok(ToolResult::text(
                                &call.id,
                                &call.name,
                                serde_json::to_string_pretty(&json!({
                                    "ok": true,
                                    "bot_id": res.bot_id,
                                    "session_id": res.session_id,
                                    "killed_pid": res.killed_pid,
                                    "was_running": res.was_running,
                                    "drained_pending": res.drained_pending,
                                }))
                                .unwrap_or_default(),
                            )),
                            Err(e) => Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!("Failed to reset bot worker: {e}"),
                            )),
                        };
                    }
                    let stopped = self.admin.stop_session(&bot.session_id).await;
                    return Ok(ToolResult::text(
                        &call.id,
                        &call.name,
                        serde_json::to_string_pretty(&json!({
                            "ok": true,
                            "bot_id": bot.id,
                            "session_id": bot.session_id,
                            "killed_pid": Value::Null,
                            "was_running": stopped.was_running,
                            "drained_pending": stopped.queued_resumed,
                        }))
                        .unwrap_or_default(),
                    ));
                }

                if action == "pause" || action == "resume" {
                    let target_paused = action == "pause";
                    tracing::info!(bot_id = %bot.id, paused = target_paused, reason = "ti tool", "setting bot paused state");
                    match self
                        .admin
                        .store
                        .set_bot_paused(&bot.id, target_paused, chrono::Utc::now())
                    {
                        Ok(Some(updated)) => {
                            bot = updated;
                        }
                        Ok(None) => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!("Bot '{}' not found.", bot.id),
                            ));
                        }
                        Err(e) => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!("Failed to update bot pause state: {e}"),
                            ));
                        }
                    }
                    if target_paused {
                        // Queued wake-ups go back to undelivered under wake_lock, for when the
                        // bot resumes, without interrupting an already-running turn.
                        if let Some(state) = self.admin.server_state() {
                            state.requeue_queued_wakes(&bot.id, &bot.session_id);
                        } else {
                            let _ = self
                                .admin
                                .store
                                .requeue_queued_bot_inbox_deliveries(&bot.id, &bot.session_id);
                        }
                        let _ = self.admin.store.clear_pending_messages(&bot.session_id);
                    }
                    self.admin.emit(TiStateChange::BotsUpdated);
                    if !target_paused {
                        self.admin.emit(TiStateChange::BotInboxUpdated {
                            bot_id: bot.id.clone(),
                        });
                    }
                    return Ok(ToolResult::text(
                        &call.id,
                        &call.name,
                        serde_json::to_string_pretty(&json!({
                            "ok": true,
                            "bot": {
                                "id": bot.id,
                                "space_id": bot.space_id,
                                "name": bot.name,
                                "icon": bot.icon,
                                "paused": bot.paused,
                            }
                        }))
                        .unwrap_or_default(),
                    ));
                }

                {
                    if let Some(n) = call.arguments.get("name").and_then(|v| v.as_str()) {
                        if !n.trim().is_empty() {
                            bot.name = n.trim().to_string();
                        }
                    }
                    if let Some(ic) = call.arguments.get("icon").and_then(|v| v.as_str()) {
                        if !ic.trim().is_empty() {
                            bot.icon = ic.trim().to_string();
                        }
                    }
                    if call.arguments.get("clear_target").and_then(|v| v.as_bool()) == Some(true) {
                        bot.target = None;
                    } else {
                        match TiAdminContext::explicit_target_from_args(&call.arguments) {
                            Ok(Some(t)) => bot.target = Some(t),
                            Ok(None) => {}
                            Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                        }
                    }
                    if let Some(tl) = call
                        .arguments
                        .get("thinking_level")
                        .and_then(|v| v.as_str())
                        .and_then(parse_thinking_level)
                    {
                        bot.thinking_level = tl;
                    }
                    if let Some(th) = call
                        .arguments
                        .get("auto_compact_threshold")
                        .and_then(|v| v.as_u64())
                    {
                        bot.auto_compact_threshold = (th as usize).max(5);
                    }
                    if let Some(md) = call.arguments.get("agent_md").and_then(|v| v.as_str()) {
                        let _ = self.admin.store.write_bot_agent_md(&bot, md);
                    }
                    if let Some(mem) = call
                        .arguments
                        .get("memory_index")
                        .or_else(|| call.arguments.get("memory_md"))
                        .and_then(|v| v.as_str())
                    {
                        let _ = self.admin.store.write_bot_memory_index(&bot.id, mem);
                    }
                }

                let avatar_path = call
                    .arguments
                    .get("avatar_path")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let clear_avatar = call
                    .arguments
                    .get("clear_avatar")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                if avatar_path.is_some() && clear_avatar {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Cannot specify both 'avatar_path' and 'clear_avatar: true'.".to_string(),
                    ));
                }

                let avatar_update = if let Some(raw_path) = avatar_path {
                    match crate::avatar::load_and_validate_avatar_file(raw_path) {
                        Ok(validated) => Some(validated),
                        Err(e) => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                e.message().to_string(),
                            ));
                        }
                    }
                } else {
                    None
                };

                let readonly_bin_scripts_update = match call.arguments.get("readonly_bin_scripts") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(serde_json::Value::Array(arr)) => {
                        let mut entries = Vec::with_capacity(arr.len());
                        for item in arr {
                            match horsie_core::policy::ReadonlyBinEntry::from_json_value(item) {
                                Ok(entry) => entries.push(entry),
                                Err(err) => {
                                    return Ok(ToolResult::error(&call.id, &call.name, err));
                                }
                            }
                        }
                        Some(entries)
                    }
                    Some(_) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            "'readonly_bin_scripts' must be an array of script path strings or arg-pinned entry objects.".to_string(),
                        ));
                    }
                };

                if let Err(e) = self.admin.store.update_bot(&bot) {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to update bot: {e}"),
                    ));
                }

                if let Some(scripts) = readonly_bin_scripts_update {
                    if let Err(e) =
                        horsie_core::policy::write_bot_readonly_bin_manifest(&bot.bot_dir, &scripts)
                    {
                        return Ok(ToolResult::error(&call.id, &call.name, e));
                    }
                }

                if let Some((mime, bytes, version)) = avatar_update {
                    if let Err(e) = self
                        .admin
                        .store
                        .set_bot_avatar(&bot.id, mime, &bytes, &version)
                    {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("Failed to save bot avatar: {e}"),
                        ));
                    }
                } else if clear_avatar {
                    if let Err(e) = self.admin.store.clear_bot_avatar(&bot.id) {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("Failed to clear bot avatar: {e}"),
                        ));
                    }
                }

                let updated = self
                    .admin
                    .store
                    .get_bot(&bot.id)
                    .ok()
                    .flatten()
                    .unwrap_or(bot);
                if let Some(state) = self.admin.server_state() {
                    state.emit_bot_updated(&updated);
                }
                self.admin.emit(TiStateChange::BotsUpdated);
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "bot": {
                            "id": updated.id,
                            "space_id": updated.space_id,
                            "name": updated.name,
                            "icon": updated.icon,
                            "target": updated.target,
                            "effective_target": self.admin.effective_bot_target(&updated),
                            "paused": updated.paused,
                            "avatar_url": updated.avatar_url(),
                            "has_avatar": updated.avatar_version.is_some(),
                            "readonly_bin_scripts": horsie_core::policy::load_bot_readonly_bin_manifest(&updated.bot_dir),
                            "avatar_version": updated.avatar_version,
                        }
                    }))
                    .unwrap_or_default(),
                ))
            }
            other => Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!("Unsupported action '{other}'."),
            )),
        }
    }
}

// ============================================================================
// 6. ti_sessions
// ============================================================================

struct TiSessionsTool {
    admin: Arc<TiAdminContext>,
}

#[async_trait]
impl Tool for TiSessionsTool {
    /// Destructive server-wide actions ([`destructive_ti_action`]) are always-ask: confirmed
    /// with the user for every call, in every permission mode (Full Auto included) and on every
    /// runtime (native, and Claude Code / Pi through the MCP bridge). Session allowances never
    /// cover them, and unattended runs (inbox wakes, schedules) are blocked, so the bot has to
    /// get the user's go-ahead in an attended turn (`ask_user`).
    fn confirmation_required(&self, call: &ToolCall) -> Option<String> {
        destructive_ti_action(call)
    }

    fn is_hard_stop_confirmation(&self, call: &ToolCall) -> bool {
        hard_stop_ti_action(call)
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "horsie_sessions".to_string(),
            description: "Manage chat sessions in any space: list, create, archive, open in UI, or delete.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "create", "archive", "open", "delete"]
                    },
                    "space_id": {
                        "type": "string",
                        "description": "Space ID or name. For 'list', omit to list across all spaces. For 'create', defaults to active space."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Target session ID (required for archive, open, delete)."
                    },
                    "title": {
                        "type": "string",
                        "description": "Title for the new session (defaults to 'New Session')."
                    },
                    "provider_id": {
                        "type": "string",
                        "description": "Legacy native model provider ID."
                    },
                    "model_id": {
                        "type": "string",
                        "description": "Legacy native model ID."
                    },
                    "target": {
                        "type": "object",
                        "description": "Optional typed agent target overriding provider_id/model_id: {\"type\":\"native\",\"provider_id\":\"...\",\"model_id\":\"...\"} | {\"type\":\"claude_code\",\"model\":\"sonnet\"} | {\"type\":\"pi\",\"model\":\"...\"} | {\"type\":\"agy\",\"model\":\"...\"}."
                    },
                    "open_in_ui": {
                        "type": "boolean",
                        "description": "When creating a session, whether to switch the main UI to it immediately (default false)."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("list");

        match action {
            "list" => {
                let sessions = if let Some(req) =
                    call.arguments.get("space_id").and_then(|v| v.as_str())
                {
                    let sid = match self.admin.resolve_target_space_id(Some(req)) {
                        Ok(id) => id,
                        Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                    };
                    self.admin
                        .store
                        .list_sessions_in_space(&sid)
                        .unwrap_or_default()
                } else {
                    self.admin.store.list_sessions().unwrap_or_default()
                };

                let items: Vec<Value> = sessions
                    .into_iter()
                    .map(|s| {
                        json!({
                            "id": s.id,
                            "space_id": s.space_id,
                            "title": s.title,
                            "provider_id": s.provider_id,
                            "model_id": s.model_id,
                            "target": s.target,
                            "message_count": s.message_count,
                            "updated_at": s.updated_at.to_rfc3339(),
                        })
                    })
                    .collect();
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({ "sessions": items })).unwrap_or_default(),
                ))
            }
            "create" => {
                let space_id = match self.admin.resolve_target_space_id(
                    call.arguments.get("space_id").and_then(|v| v.as_str()),
                ) {
                    Ok(id) => id,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                };
                let space_meta = self.admin.store.get_space(&space_id).ok().flatten();
                let target = match self.admin.target_from_args(&call.arguments, space_meta.as_ref()) {
                    Ok(t) => t,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                };

                let open_in_ui = call
                    .arguments
                    .get("open_in_ui")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                let title = call
                    .arguments
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("New Session");

                match self.admin.store.create_session_with_target(
                    &space_id,
                    Some(title.to_string()),
                    target,
                ) {
                    Ok(sess) => {
                        if let Some(msg) = crate::bot_inbox_tool::enqueue_space_session_event(
                            &self.admin.store,
                            &sess,
                            "session_created",
                            horsie_core::InboxSeverity::Info,
                            &format!("Session created: {}", sess.title),
                            &format!(
                                "New coding session '{}' (id: {}) was created in this space.",
                                sess.title, sess.id
                            ),
                            json!({}),
                        ) {
                            self.admin
                                .emit(TiStateChange::BotInboxUpdated { bot_id: msg.bot_id });
                        }
                        if open_in_ui {
                            self.admin.emit(TiStateChange::OpenSession {
                                space_id: sess.space_id.clone(),
                                session_id: sess.id.clone(),
                            });
                        } else {
                            self.admin.emit(TiStateChange::SessionsUpdated);
                        }
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "session": {
                                    "id": sess.id,
                                    "space_id": sess.space_id,
                                    "title": sess.title,
                                    "provider_id": sess.provider_id,
                                    "model_id": sess.model_id,
                                    "target": sess.target,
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
            "archive" | "open" | "delete" => {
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
                if horsie_core::is_builtin_root_session_id(sid) {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Cannot archive, open, or delete the built-in Horsie bot session.",
                    ));
                }
                if matches!(action, "archive" | "delete")
                    && self
                        .admin
                        .store
                        .resolve_session_identity(sid)
                        .ok()
                        .flatten()
                        .is_some_and(|id| id.is_any_bot())
                {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!(
                            "Cannot {action} bot backing session '{sid}'; manage the bot via `horsie_bots` instead."
                        ),
                    ));
                }
                let sess = match self.admin.store.get_session(sid) {
                    Ok(Some(s)) => s,
                    _ => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("Session '{sid}' not found."),
                        ));
                    }
                };

                match action {
                    "open" => {
                        self.admin.emit(TiStateChange::OpenSession {
                            space_id: sess.space_id.clone(),
                            session_id: sess.id.clone(),
                        });
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({ "ok": true, "opened_session_id": sess.id }))
                                .unwrap_or_default(),
                        ))
                    }
                    "archive" => {
                        let _ = self.admin.store.drain_pending_messages(&sess.id);
                        self.admin.cancel_session(&sess.id).await;
                        match self.admin.store.archive_session(&sess.id) {
                            Ok(()) => {
                                tracing::info!(
                                    session_id = %sess.id,
                                    space_id = %sess.space_id,
                                    actor = "ti_bot",
                                    message_count = sess.message_count,
                                    "session archived"
                                );
                                let _ = self.admin.store.drain_pending_messages(&sess.id);
                                self.admin.emit(TiStateChange::CancelSession {
                                    session_id: sess.id.clone(),
                                });
                                self.admin.emit(TiStateChange::SessionsUpdated);
                                Ok(ToolResult::text(
                                    &call.id,
                                    &call.name,
                                    serde_json::to_string_pretty(&json!({ "ok": true, "archived_session_id": sid }))
                                        .unwrap_or_default(),
                                ))
                            }
                            Err(e) => Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!("Failed to archive session: {e}"),
                            )),
                        }
                    }
                    "delete" => {
                        let _ = self.admin.store.drain_pending_messages(&sess.id);
                        self.admin.cancel_session(&sess.id).await;
                        match self.admin.store.delete_session(&sess.id) {
                            Ok(()) => {
                                tracing::info!(
                                    session_id = %sess.id,
                                    space_id = %sess.space_id,
                                    actor = "ti_bot",
                                    message_count = sess.message_count,
                                    "session deleted"
                                );
                                let _ = self.admin.store.drain_pending_messages(&sess.id);
                                self.admin.emit(TiStateChange::CancelSession {
                                    session_id: sess.id.clone(),
                                });
                                self.admin.emit(TiStateChange::SessionsUpdated);
                                Ok(ToolResult::text(
                                    &call.id,
                                    &call.name,
                                    serde_json::to_string_pretty(&json!({ "ok": true, "deleted_session_id": sid }))
                                        .unwrap_or_default(),
                                ))
                            }
                            Err(e) => Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!("Failed to delete session: {e}"),
                            )),
                        }
                    }
                    _ => unreachable!(),
                }
            }
            other => Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!("Unsupported action '{other}'."),
            )),
        }
    }
}

// ============================================================================
// 7. ti_mcp_servers
// ============================================================================

pub const TI_MCP_SERVERS_TOOL_NAME: &str = "horsie_mcp_servers";

enum McpScopeTarget {
    Space {
        space_id: String,
        scope_id: String,
        plugins_dir: PathBuf,
    },
    Bot {
        bot_id: String,
        space_id: String,
        scope_id: String,
        plugins_dir: PathBuf,
    },
}

impl McpScopeTarget {
    fn scope_id(&self) -> &str {
        match self {
            Self::Space { scope_id, .. } | Self::Bot { scope_id, .. } => scope_id,
        }
    }

    fn plugins_dir(&self) -> &std::path::Path {
        match self {
            Self::Space { plugins_dir, .. } | Self::Bot { plugins_dir, .. } => plugins_dir,
        }
    }

    fn summary_json(&self) -> Value {
        match self {
            Self::Space {
                space_id, scope_id, ..
            } => json!({
                "kind": "space",
                "space_id": space_id,
                "scope_id": scope_id,
            }),
            Self::Bot {
                bot_id,
                space_id,
                scope_id,
                ..
            } => json!({
                "kind": "bot",
                "bot_id": bot_id,
                "space_id": space_id,
                "scope_id": scope_id,
            }),
        }
    }

    fn emit_updated(&self, admin: &TiAdminContext) {
        match self {
            Self::Space { space_id, .. } => {
                if let Some(state) = admin.server_state() {
                    state.emit_spaces_updated(Some(space_id.clone()));
                }
                admin.emit(TiStateChange::SpacesUpdated);
            }
            Self::Bot {
                bot_id, space_id, ..
            } => {
                if let Some(state) = admin.server_state() {
                    state.emit_bots_updated(Some(space_id.clone()), Some(bot_id.clone()));
                }
                admin.emit(TiStateChange::BotsUpdated);
            }
        }
    }
}

fn resolve_mcp_scope_target(
    store: &SessionStore,
    args: &Value,
) -> std::result::Result<McpScopeTarget, String> {
    let raw_space = args.get("space_id").filter(|v| !v.is_null());
    let raw_bot = args.get("bot_id").filter(|v| !v.is_null());

    match (raw_space, raw_bot) {
        (Some(_), Some(_)) => {
            return Err("Provide exactly one of 'space_id' or 'bot_id', not both.".to_string());
        }
        (None, None) => {
            return Err("Provide exactly one of 'space_id' or 'bot_id'.".to_string());
        }
        (Some(val), None) => {
            let space_id = val
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "'space_id' must be a non-empty string.".to_string())?;
            let space = store
                .get_space(space_id)
                .map_err(|e| format!("Failed to look up space '{space_id}': {e}"))?
                .ok_or_else(|| format!("Space '{space_id}' not found."))?;
            let scope_id = mcp_space_scope_id(&space.id);
            let plugins_dir = store.space_plugins_dir(&space.id);
            Ok(McpScopeTarget::Space {
                space_id: space.id,
                scope_id,
                plugins_dir,
            })
        }
        (None, Some(val)) => {
            let bot_id = val
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "'bot_id' must be a non-empty string.".to_string())?;
            let bot = store
                .get_bot(bot_id)
                .map_err(|e| format!("Failed to look up bot '{bot_id}': {e}"))?
                .ok_or_else(|| format!("Bot '{bot_id}' not found."))?;
            let scope_id = mcp_bot_scope_id(&bot.id);
            let plugins_dir = store.bot_plugins_dir(&bot.id);
            Ok(McpScopeTarget::Bot {
                bot_id: bot.id,
                space_id: bot.space_id,
                scope_id,
                plugins_dir,
            })
        }
    }
}

fn parse_string_map(
    args: &Value,
    field: &str,
) -> std::result::Result<BTreeMap<String, String>, String> {
    let Some(raw) = args.get(field).filter(|v| !v.is_null()) else {
        return Ok(BTreeMap::new());
    };
    let obj = raw
        .as_object()
        .ok_or_else(|| format!("Invalid '{field}': expected a JSON object of string values."))?;
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        let key = k.trim();
        if key.is_empty() {
            return Err(format!("Invalid '{field}': key must not be empty."));
        }
        let val = v.as_str().ok_or_else(|| {
            // Never echo secret values in error messages.
            format!("Invalid '{field}': value for key '{key}' must be a string.")
        })?;
        out.insert(key.to_string(), val.to_string());
    }
    Ok(out)
}

fn parse_string_array(args: &Value, field: &str) -> std::result::Result<Vec<String>, String> {
    let Some(raw) = args.get(field).filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let arr = raw
        .as_array()
        .ok_or_else(|| format!("Invalid '{field}': expected an array of strings."))?;
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let s = item
            .as_str()
            .ok_or_else(|| format!("Invalid '{field}': element at index {idx} must be a string."))?;
        out.push(s.to_string());
    }
    Ok(out)
}

fn mcp_snapshot_to_json(snap: &McpServerSnapshot) -> Value {
    let (status, error) = match &snap.status {
        McpServerStatus::Connected => ("connected", None),
        McpServerStatus::Stopped => ("stopped", None),
        McpServerStatus::Error(err) => ("error", Some(err.as_str())),
    };
    let mut obj = json!({
        "name": snap.name,
        "transport": snap.transport_kind,
        "detail": snap.transport_detail,
        "plugin_id": snap.plugin_id,
        "enabled": snap.enabled,
        "status": status,
        "tools": snap.tool_names,
    });
    if let Some(err) = error {
        obj["error"] = json!(err);
    }
    obj
}

/// Credential *shape* of an MCP server config: header/env names and `{{secret:}}` aliases.
/// Never includes values, so a missing `Authorization` header (or a handle that differs
/// between scopes) is diagnosable without exposing credentials.
fn mcp_credential_shape(transport: &McpTransportConfig) -> Value {
    let (field, map) = match transport {
        McpTransportConfig::Http { headers, .. } => ("header_names", headers),
        McpTransportConfig::Stdio { env, .. } => ("env_names", env),
    };
    let mut handles: Vec<String> = Vec::new();
    for v in map.values() {
        for alias in extract_secret_handles(v) {
            if !handles.contains(&alias) {
                handles.push(alias);
            }
        }
    }
    let mut out = serde_json::Map::new();
    out.insert(field.to_string(), json!(map.keys().collect::<Vec<_>>()));
    out.insert("secret_handles".to_string(), json!(handles));
    Value::Object(out)
}

fn mcp_list_servers_json(
    store: &SessionStore,
    scope_id: &str,
    plugins_dir: &std::path::Path,
    snapshots: &[McpServerSnapshot],
) -> Vec<Value> {
    let configs: BTreeMap<String, McpTransportConfig> =
        discover_mcp_servers_from_store(store, scope_id, plugins_dir, true)
            .into_iter()
            .map(|s| (s.name, s.transport))
            .collect();
    snapshots
        .iter()
        .map(|snap| {
            let mut obj = mcp_snapshot_to_json(snap);
            if let Some(transport) = configs.get(&snap.name) {
                obj["credentials"] = mcp_credential_shape(transport);
            }
            obj
        })
        .collect()
}

struct TiMcpServersTool {
    admin: Arc<TiAdminContext>,
}

#[async_trait]
impl Tool for TiMcpServersTool {
    /// Mutating MCP server actions (`upsert`, `remove`, `set_enabled`) are always-ask via
    /// [`destructive_ti_action`]: confirmed with the user for every call, in every permission
    /// mode, and blocked in unattended runs. `list` and `reload` do not require confirmation.
    fn confirmation_required(&self, call: &ToolCall) -> Option<String> {
        destructive_ti_action(call)
    }

    fn is_hard_stop_confirmation(&self, call: &ToolCall) -> bool {
        hard_stop_ti_action(call)
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: TI_MCP_SERVERS_TOOL_NAME.to_string(),
            description: "Manage MCP servers configured for any space or bot: list, upsert (HTTP/Streamable HTTP or stdio), remove, set_enabled, or reload live connections. Pass exactly one of 'space_id' or 'bot_id'.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "upsert", "remove", "set_enabled", "reload"],
                        "description": "Operation to perform on the target space or bot MCP servers."
                    },
                    "space_id": {
                        "type": "string",
                        "description": "Target space ID (mutually exclusive with 'bot_id'; provide exactly one)."
                    },
                    "bot_id": {
                        "type": "string",
                        "description": "Target bot ID (mutually exclusive with 'space_id'; provide exactly one)."
                    },
                    "name": {
                        "type": "string",
                        "description": "MCP server name (required for 'upsert', 'remove', and 'set_enabled')."
                    },
                    "url": {
                        "type": "string",
                        "description": "For 'upsert' (HTTP / Streamable HTTP transport): endpoint URL starting with http:// or https://. Mutually exclusive with 'command'."
                    },
                    "headers": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "For 'upsert' with 'url': optional HTTP headers map (values are never echoed in tool output)."
                    },
                    "command": {
                        "type": "string",
                        "description": "For 'upsert' (stdio transport): executable command to spawn. Mutually exclusive with 'url'."
                    },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "For 'upsert' with 'command': optional command-line arguments."
                    },
                    "env": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "For 'upsert' with 'command': optional environment variables map (values are never echoed in tool output)."
                    },
                    "disabled": {
                        "type": "boolean",
                        "description": "For 'upsert': whether the server starts disabled (default: false)."
                    },
                    "enabled": {
                        "type": "boolean",
                        "description": "For 'set_enabled': true to enable the server, false to disable it."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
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
                "Missing required 'action' parameter. Expected 'list', 'upsert', 'remove', 'set_enabled', or 'reload'.",
            ));
        };

        if !matches!(action, "list" | "upsert" | "remove" | "set_enabled" | "reload") {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!(
                    "Unsupported action '{action}'. Expected 'list', 'upsert', 'remove', 'set_enabled', or 'reload'."
                ),
            ));
        }

        let target = match resolve_mcp_scope_target(&self.admin.store, &call.arguments) {
            Ok(t) => t,
            Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
        };

        let mcp_manager = self.admin.mcp_manager();

        match action {
            "list" => {
                let snapshots = mcp_manager
                    .scope_snapshots(target.scope_id(), target.plugins_dir())
                    .await;
                let servers = mcp_list_servers_json(
                    &self.admin.store,
                    target.scope_id(),
                    target.plugins_dir(),
                    &snapshots,
                );
                let out = json!({
                    "scope": target.summary_json(),
                    "servers": servers,
                });
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&out).unwrap_or_default(),
                ))
            }
            "reload" => {
                let snapshots = mcp_manager
                    .reload_scope(target.scope_id(), target.plugins_dir())
                    .await;
                target.emit_updated(&self.admin);
                let servers: Vec<Value> = snapshots.iter().map(mcp_snapshot_to_json).collect();
                let out = json!({
                    "ok": true,
                    "action": "reload",
                    "scope": target.summary_json(),
                    "servers": servers,
                });
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&out).unwrap_or_default(),
                ))
            }
            "upsert" => {
                let Some(name) = call
                    .arguments
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'name' parameter.",
                    ));
                };

                let raw_url = call.arguments.get("url").filter(|v| !v.is_null());
                let raw_cmd = call.arguments.get("command").filter(|v| !v.is_null());

                let disabled = match call.arguments.get("disabled").filter(|v| !v.is_null()) {
                    None => false,
                    Some(v) => match v.as_bool() {
                        Some(b) => b,
                        None => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "Invalid 'disabled' parameter: expected a boolean.",
                            ));
                        }
                    },
                };

                let headers = match parse_string_map(&call.arguments, "headers") {
                    Ok(h) => h,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                };
                let args = match parse_string_array(&call.arguments, "args") {
                    Ok(a) => a,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                };
                let env = match parse_string_map(&call.arguments, "env") {
                    Ok(e) => e,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                };

                let transport = match (raw_url, raw_cmd) {
                    (Some(_), Some(_)) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            "Provide either 'url' (HTTP) or 'command' (stdio), not both.",
                        ));
                    }
                    (None, None) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            "Provide either 'url' (HTTP) or 'command' (stdio).",
                        ));
                    }
                    (Some(url_val), None) => {
                        let Some(raw_url_str) = url_val.as_str() else {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "Invalid 'url' parameter: expected a string.",
                            ));
                        };
                        let url = match validate_mcp_http_url(raw_url_str) {
                            Ok(u) => u,
                            Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                        };
                        if !args.is_empty() || !env.is_empty() {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "'args' and 'env' are only valid for stdio ('command') MCP servers.",
                            ));
                        }
                        McpTransportConfig::Http { url, headers }
                    }
                    (None, Some(cmd_val)) => {
                        let Some(cmd_str) = cmd_val
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        else {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "Invalid 'command' parameter: expected a non-empty string.",
                            ));
                        };
                        if !headers.is_empty() {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "'headers' is only valid for HTTP ('url') MCP servers.",
                            ));
                        }
                        McpTransportConfig::Stdio {
                            command: cmd_str.to_string(),
                            args,
                            env,
                        }
                    }
                };

                let outcome = match upsert_custom_mcp_server(
                    &self.admin.store,
                    target.scope_id(),
                    name,
                    &CustomMcpServerConfig {
                        transport,
                        disabled,
                    },
                ) {
                    Ok(o) => o,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                };

                let snapshots = mcp_manager
                    .reload_scope(target.scope_id(), target.plugins_dir())
                    .await;
                target.emit_updated(&self.admin);

                let servers: Vec<Value> = snapshots.iter().map(mcp_snapshot_to_json).collect();
                let mut out = json!({
                    "ok": true,
                    "action": "upsert",
                    "name": name,
                    "scope": target.summary_json(),
                    "servers": servers,
                });
                if outcome.shadowed_by_direct {
                    out["shadowed_by_direct"] = json!(true);
                    out["warning"] = json!(format!(
                        "MCP server '{name}' is also defined in 'direct' .mcp.json, which shadows 'custom'."
                    ));
                }
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&out).unwrap_or_default(),
                ))
            }
            "remove" => {
                let Some(name) = call
                    .arguments
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'name' parameter.",
                    ));
                };

                let outcome =
                    match remove_custom_mcp_server(&self.admin.store, target.scope_id(), name) {
                        Ok(o) => o,
                        Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                    };

                let snapshots = mcp_manager
                    .reload_scope(target.scope_id(), target.plugins_dir())
                    .await;
                target.emit_updated(&self.admin);

                let servers: Vec<Value> = snapshots.iter().map(mcp_snapshot_to_json).collect();
                let mut out = json!({
                    "ok": true,
                    "action": "remove",
                    "name": name,
                    "scope": target.summary_json(),
                    "servers": servers,
                });
                if outcome.shadowed_by_direct {
                    out["shadowed_by_direct"] = json!(true);
                    out["warning"] = json!(format!(
                        "MCP server '{name}' is still defined in 'direct' .mcp.json and remains active."
                    ));
                }
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&out).unwrap_or_default(),
                ))
            }
            "set_enabled" => {
                let Some(name) = call
                    .arguments
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'name' parameter.",
                    ));
                };
                let Some(enabled) = call.arguments.get("enabled").and_then(|v| v.as_bool()) else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing or invalid required boolean 'enabled' parameter.",
                    ));
                };

                let outcome = match set_custom_mcp_server_enabled(
                    &self.admin.store,
                    target.scope_id(),
                    name,
                    enabled,
                ) {
                    Ok(o) => o,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e)),
                };

                let snapshots = mcp_manager
                    .reload_scope(target.scope_id(), target.plugins_dir())
                    .await;
                target.emit_updated(&self.admin);

                let servers: Vec<Value> = snapshots.iter().map(mcp_snapshot_to_json).collect();
                let mut out = json!({
                    "ok": true,
                    "action": "set_enabled",
                    "name": name,
                    "enabled": enabled,
                    "scope": target.summary_json(),
                    "servers": servers,
                });
                if outcome.shadowed_by_direct {
                    out["shadowed_by_direct"] = json!(true);
                    out["warning"] = json!(format!(
                        "MCP server '{name}' is also defined in 'direct' .mcp.json, which shadows 'custom'."
                    ));
                }
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&out).unwrap_or_default(),
                ))
            }
            _ => unreachable!(),
        }
    }
}

// ============================================================================
// Extension registration
// ============================================================================

pub struct TiAdminExtension {
    admin: Arc<TiAdminContext>,
}

impl TiAdminExtension {
    pub fn new(admin: Arc<TiAdminContext>) -> Self {
        Self { admin }
    }
}

impl Extension for TiAdminExtension {
    fn id(&self) -> &str {
        "ti.extension.admin_tools"
    }

    fn name(&self) -> &str {
        "Horsie Built-in Admin Tools"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_hook(Arc::new(TiAdminToolGateHook {
            store: self.admin.store.clone(),
        }));
        ctx.register_tool(Arc::new(TiSettingsTool {
            admin: self.admin.clone(),
        }));
        ctx.register_tool(Arc::new(TiSpacesTool {
            admin: self.admin.clone(),
        }));
        ctx.register_tool(Arc::new(TiProvidersTool {
            admin: self.admin.clone(),
        }));
        ctx.register_tool(Arc::new(TiModelsTool {
            admin: self.admin.clone(),
        }));
        ctx.register_tool(Arc::new(TiBotsTool {
            admin: self.admin.clone(),
        }));
        ctx.register_tool(Arc::new(TiSessionsTool {
            admin: self.admin.clone(),
        }));
        ctx.register_tool(Arc::new(TiMcpServersTool {
            admin: self.admin.clone(),
        }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use horsie_core::{ExtensionHost, ProviderRegistry, QuestionBroker, ToolRegistry};
    use horsie_extensions::BUILTIN_TI_SESSION_ID;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn mcp_credential_shape_lists_names_and_handles_never_values() {
        let http = McpTransportConfig::Http {
            url: "https://x.example.com/mcp".to_string(),
            headers: BTreeMap::from([
                ("Authorization".to_string(), "Bearer {{secret:browserd.token}}".to_string()),
                ("X-Raw".to_string(), "raw-value-123456".to_string()),
            ]),
        };
        let shape = mcp_credential_shape(&http);
        assert_eq!(
            shape,
            json!({ "header_names": ["Authorization", "X-Raw"], "secret_handles": ["browserd.token"] })
        );
        assert!(!shape.to_string().contains("raw-value-123456"));

        let stdio = McpTransportConfig::Stdio {
            command: "x".to_string(),
            args: vec![],
            env: BTreeMap::from([("TOKEN".to_string(), "{{secret:a.b}}{{secret:a.b}}".to_string())]),
        };
        assert_eq!(
            mcp_credential_shape(&stdio),
            json!({ "env_names": ["TOKEN"], "secret_handles": ["a.b"] })
        );
    }

    fn ti_call(name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            id: "c".into(),
            name: name.into(),
            arguments,
            provider_meta: Default::default(),
        }
    }

    #[test]
    fn destructive_server_wide_actions_always_ask_the_user() {
        let (dir, _admin, host) = make_test_ctx("always-ask");
        let destructive = [
            ti_call("horsie_spaces", json!({ "action": "delete", "space_id": "x" })),
            ti_call("horsie_bots", json!({ "action": "delete", "bot_id": "x" })),
            ti_call(
                "horsie_sessions",
                json!({ "action": "delete", "session_id": "x" }),
            ),
            ti_call(
                "horsie_models",
                json!({ "action": "remove", "provider_id": "openai" }),
            ),
            ti_call(
                "horsie_providers",
                json!({ "action": "update", "provider_id": "openai", "api_key": "k" }),
            ),
            ti_call(
                "horsie_settings",
                json!({ "action": "update", "theme": "dark" }),
            ),
            ti_call(
                "horsie_settings",
                json!({ "action": "update", "fleet_maintainer_instructions_md": "Rule 1" }),
            ),
            ti_call(
                "horsie_mcp_servers",
                json!({ "action": "upsert", "space_id": "x", "name": "s", "url": "https://example.com/mcp" }),
            ),
            ti_call(
                "horsie_mcp_servers",
                json!({ "action": "remove", "space_id": "x", "name": "s" }),
            ),
            ti_call(
                "horsie_mcp_servers",
                json!({ "action": "set_enabled", "space_id": "x", "name": "s", "enabled": false }),
            ),
        ];
        let tool_for = |name: &str| host.tools.get(name).unwrap();
        for call in &destructive {
            assert!(
                tool_for(&call.name).confirmation_required(call).is_some(),
                "{} {}",
                call.name,
                call.arguments
            );
            // No tool-level rule: the always-ask gate is the only special case.
            assert!(
                tool_for(&call.name)
                    .permission_rule(horsie_core::PermissionMode::FullAuto, call)
                    .is_none()
            );
        }

        let harmless = [
            ti_call("horsie_spaces", json!({ "action": "list" })),
            ti_call("horsie_spaces", json!({ "action": "create", "name": "New" })),
            ti_call("horsie_spaces", json!({ "action": "switch", "space_id": "x" })),
            ti_call("horsie_settings", json!({ "action": "get" })),
            ti_call("horsie_settings", json!({ "action": "update", "active_space_id": "x" })),
            ti_call("horsie_providers", json!({ "action": "get", "provider_id": "openai" })),
            ti_call("horsie_models", json!({ "action": "add", "provider_id": "openai" })),
            ti_call("horsie_bots", json!({ "action": "pause", "bot_id": "x" })),
            ti_call("horsie_sessions", json!({ "action": "archive", "session_id": "x" })),
            ti_call("horsie_mcp_servers", json!({ "action": "list", "space_id": "x" })),
            ti_call("horsie_mcp_servers", json!({ "action": "reload", "space_id": "x" })),
        ];
        for call in &harmless {
            assert_eq!(
                tool_for(&call.name).confirmation_required(call),
                None,
                "{} {}",
                call.name,
                call.arguments
            );
        }

        // Approving one `ti_*` action for the session does not approve the others.
        assert_ne!(
            horsie_core::ApprovalBroker::allowance_key(&harmless[0]),
            horsie_core::ApprovalBroker::allowance_key(&destructive[0])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_test_ctx(tag: &str) -> (PathBuf, Arc<TiAdminContext>, Arc<ExtensionHost>) {
        let dir = std::env::temp_dir().join(format!(
            "ti-admin-tools-{}-{}",
            tag,
            horsie_core::new_id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = SessionStore::open(&dir).expect("open store");
        let (tx, _) = broadcast::channel(32);
        let providers = ProviderRegistry::new();
        let settings = SettingsService::load(store.clone(), providers.clone(), tx.clone());
        let admin = TiAdminContext::new(store, settings, tx);
        let tools = ToolRegistry::new();
        let host = ExtensionHost::new(tools, providers);
        host.register_extension(Arc::new(TiAdminExtension::new(admin.clone())))
            .expect("register admin extension");
        (dir, admin, host)
    }

    fn dummy_tool_ctx(session_id: &str) -> ToolContext {
        let (events, _) = broadcast::channel(8);
        ToolContext {
            session_id: session_id.to_string(),
            working_dir: PathBuf::from("."),
            cancel: CancellationToken::new(),
            question_broker: QuestionBroker::new(),
            events,
            subagent_executor: None,
        }
    }

    #[tokio::test]
    async fn gate_hook_hides_and_blocks_admin_tools_for_regular_sessions() {
        let (dir, _admin, host) = make_test_ctx("gate");
        let hooks = host.hooks();
        assert_eq!(hooks.len(), 1);
        let hook = &hooks[0];

        let mut req_regular = ModelRequest {
            model: "m".to_string(),
            system_prompt: None,
            messages: vec![],
            tools: host.tools.definitions(),
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            provider_options: Default::default(),
        };
        hook.before_model_request("regular-session", &mut req_regular)
            .await
            .unwrap();
        assert!(
            req_regular
                .tools
                .iter()
                .all(|t| !t.name.starts_with("horsie_"))
        );

        let mut req_ti = ModelRequest {
            model: "m".to_string(),
            system_prompt: None,
            messages: vec![],
            tools: host.tools.definitions(),
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            provider_options: Default::default(),
        };
        hook.before_model_request(BUILTIN_TI_SESSION_ID, &mut req_ti)
            .await
            .unwrap();
        assert!(req_ti.tools.len() >= 6);

        let mut call = ToolCall {
            id: "c1".to_string(),
            name: "horsie_spaces".to_string(),
            arguments: json!({"action": "list"}),
            provider_meta: Default::default(),
        };
        let blocked = hook
            .before_tool_call("regular-session", &mut call)
            .await
            .unwrap();
        assert!(matches!(blocked, HookAction::Block(_)));

        let allowed = hook
            .before_tool_call(BUILTIN_TI_SESSION_ID, &mut call)
            .await
            .unwrap();
        assert_eq!(allowed, HookAction::Continue);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn admin_tools_manage_spaces_models_bots_and_sessions() {
        let (dir, admin, host) = make_test_ctx("crud");
        let tctx = dummy_tool_ctx(BUILTIN_TI_SESSION_ID);

        // Create a space
        let spaces_tool = host.tools.get("horsie_spaces").unwrap();
        let res = spaces_tool
            .execute(
                &ToolCall {
                    id: "1".into(),
                    name: "horsie_spaces".into(),
                    arguments: json!({"action": "create", "name": "Research"}),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.text_summary());
        let parsed: Value = serde_json::from_str(&res.text_summary()).unwrap();
        let space_id = parsed["space"]["id"].as_str().unwrap().to_string();

        // The list shows the root space first, flagged, then the user spaces.
        let res = spaces_tool
            .execute(&ti_call("horsie_spaces", json!({"action": "list"})), &tctx)
            .await
            .unwrap();
        let listed: Value = serde_json::from_str(&res.text_summary()).unwrap();
        let listed = listed.get("spaces").unwrap_or(&listed).as_array().unwrap().clone();
        assert_eq!(listed[0]["id"], horsie_extensions::ROOT_SPACE_ID);
        assert_eq!(listed[0]["is_root"], true);
        assert!(listed.iter().any(|s| s["id"] == space_id && s["is_root"] == false));

        // Rename the space
        let res = spaces_tool
            .execute(
                &ToolCall {
                    id: "1b".into(),
                    name: "horsie_spaces".into(),
                    arguments: json!({"action": "rename", "space_id": space_id, "name": "R&D"}),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.text_summary());
        assert_eq!(
            admin.store.get_space(&space_id).unwrap().unwrap().name,
            "R&D"
        );

        // Add a model to OpenAI
        let models_tool = host.tools.get("horsie_models").unwrap();
        let res = models_tool
            .execute(
                &ToolCall {
                    id: "2".into(),
                    name: "horsie_models".into(),
                    arguments: json!({"action": "add", "provider_id": "openai", "model_id": "gpt-4.1"}),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error);
        assert!(
            admin
                .settings
                .read(|s| s.openai.models.contains(&"gpt-4.1".to_string()))
        );

        // New space automatically has its one-and-only Space Maintainer Bot;
        // creating a second bot is rejected, while updating the existing space bot succeeds.
        assert_eq!(admin.store.list_bots_in_space(&space_id).unwrap().len(), 1);
        let space_bot = admin.store.get_space_bot(&space_id).unwrap().unwrap();
        let bots_tool = host.tools.get("horsie_bots").unwrap();
        let res = bots_tool
            .execute(
                &ToolCall {
                    id: "3".into(),
                    name: "horsie_bots".into(),
                    arguments: json!({
                        "action": "create",
                        "space_id": space_id,
                        "name": "Extra Bot",
                        "icon": "🔍"
                    }),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(res.is_error, "expected second bot creation to fail");

        let res = bots_tool
            .execute(
                &ToolCall {
                    id: "3b".into(),
                    name: "horsie_bots".into(),
                    arguments: json!({
                        "action": "update",
                        "bot_id": space_bot.id,
                        "name": "R&D Maintainer",
                        "icon": "🔍"
                    }),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.text_summary());
        assert_eq!(
            admin.store.get_space_bot(&space_id).unwrap().unwrap().name,
            "R&D Maintainer"
        );

        // Create a session in the new space
        let sessions_tool = host.tools.get("horsie_sessions").unwrap();
        let res = sessions_tool
            .execute(
                &ToolCall {
                    id: "4".into(),
                    name: "horsie_sessions".into(),
                    arguments: json!({
                        "action": "create",
                        "space_id": space_id,
                        "title": "Architecture Exploration",
                        "target": { "type": "native", "provider_id": "demo", "model_id": "demo-1" }
                    }),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.text_summary());
        assert_eq!(
            admin.store.list_sessions_in_space(&space_id).unwrap().len(),
            1
        );

        // Update theme setting
        let settings_tool = host.tools.get("horsie_settings").unwrap();
        let res = settings_tool
            .execute(
                &ToolCall {
                    id: "5".into(),
                    name: "horsie_settings".into(),
                    arguments: json!({"action": "update", "theme": "light", "thinking_level": "high"}),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error);
        let reloaded = ServerSettings::load(&admin.store);
        assert_eq!(reloaded.theme, "light");
        assert_eq!(reloaded.thinking_level, ThinkingLevel::High);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ti_sessions_archive_and_delete_emit_cancel_session_and_drain_pending() {
        let (dir, admin, host) = make_test_ctx("cancel_session");
        let mut rx = admin.changes_tx.subscribe();
        let tctx = dummy_tool_ctx(BUILTIN_TI_SESSION_ID);
        let sessions_tool = host.tools.get("horsie_sessions").unwrap();
        let space_id = admin.store.list_user_spaces().unwrap()[0].id.clone();

        let s_archive = admin
            .store
            .create_session_in_space(
                &space_id,
                Some("To Archive".into()),
                "openai",
                "gpt-4.1",
            )
            .unwrap();
        admin
            .store
            .enqueue_pending_message(
                &s_archive.id,
                &horsie_core::Message::new(
                    horsie_core::Role::User,
                    vec![horsie_core::ContentBlock::Text {
                        text: "queued before archive".into(),
                    }],
                ),
            )
            .unwrap();

        let res = sessions_tool
            .execute(
                &ToolCall {
                    id: "arch".into(),
                    name: "horsie_sessions".into(),
                    arguments: json!({"action": "archive", "session_id": s_archive.id}),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.text_summary());

        let mut saw_cancel_archive = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, TiStateChange::CancelSession { ref session_id } if session_id == &s_archive.id)
            {
                saw_cancel_archive = true;
            }
        }
        assert!(saw_cancel_archive, "expected CancelSession for archive");
        assert!(
            admin
                .store
                .drain_pending_messages(&s_archive.id)
                .unwrap()
                .is_empty()
        );

        let s_delete = admin
            .store
            .create_session_in_space(
                &space_id,
                Some("To Delete".into()),
                "openai",
                "gpt-4.1",
            )
            .unwrap();
        admin
            .store
            .enqueue_pending_message(
                &s_delete.id,
                &horsie_core::Message::new(
                    horsie_core::Role::User,
                    vec![horsie_core::ContentBlock::Text {
                        text: "queued before delete".into(),
                    }],
                ),
            )
            .unwrap();

        let res = sessions_tool
            .execute(
                &ToolCall {
                    id: "del".into(),
                    name: "horsie_sessions".into(),
                    arguments: json!({"action": "delete", "session_id": s_delete.id}),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.text_summary());

        let mut saw_cancel_delete = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, TiStateChange::CancelSession { ref session_id } if session_id == &s_delete.id)
            {
                saw_cancel_delete = true;
            }
        }
        assert!(saw_cancel_delete, "expected CancelSession for delete");
        assert!(
            admin
                .store
                .drain_pending_messages(&s_delete.id)
                .unwrap()
                .is_empty()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ti_sessions_and_bots_typed_target_roundtrip() {
        let (dir, admin, _host) = make_test_ctx("typed-target");
        let space = admin.store.create_space("ExternalSpace").unwrap();
        let tctx = dummy_tool_ctx(BUILTIN_TI_SESSION_ID);

        let sessions_tool = TiSessionsTool {
            admin: admin.clone(),
        };
        let s_res = sessions_tool
            .execute(
                &ToolCall {
                    id: "s1".to_string(),
                    name: "horsie_sessions".to_string(),
                    arguments: json!({
                        "action": "create",
                        "space_id": space.id,
                        "title": "Pi Session",
                        "target": { "type": "pi", "model": "pi-pro" }
                    }),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!s_res.is_error, "{}", s_res.text_summary());
        let s_body: serde_json::Value = serde_json::from_str(&s_res.text_summary()).unwrap();
        assert_eq!(s_body["session"]["target"]["type"], "pi");
        assert_eq!(s_body["session"]["target"]["model"], "pi-pro");

        let bots_tool = TiBotsTool {
            admin: admin.clone(),
        };
        let b_res = bots_tool
            .execute(
                &ToolCall {
                    id: "b1".to_string(),
                    name: "horsie_bots".to_string(),
                    arguments: json!({
                        "action": "create",
                        "space_id": space.id,
                        "name": "CC Maintainer",
                        "target": { "type": "claude_code", "model": "opus" }
                    }),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!b_res.is_error, "{}", b_res.text_summary());
        let b_body: serde_json::Value = serde_json::from_str(&b_res.text_summary()).unwrap();
        assert_eq!(b_body["bot"]["target"]["type"], "claude_code");
        assert_eq!(b_body["bot"]["target"]["model"], "opus");

        let bot_id = b_body["bot"]["id"].as_str().unwrap().to_string();
        let u_res = bots_tool
            .execute(
                &ToolCall {
                    id: "b2".to_string(),
                    name: "horsie_bots".to_string(),
                    arguments: json!({
                        "action": "update",
                        "bot_id": bot_id,
                        "target": { "type": "pi", "model": "pi-fast" }
                    }),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!u_res.is_error, "{}", u_res.text_summary());
        let u_body: serde_json::Value = serde_json::from_str(&u_res.text_summary()).unwrap();
        assert_eq!(u_body["bot"]["target"]["type"], "pi");
        assert_eq!(u_body["bot"]["target"]["model"], "pi-fast");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ti_mcp_servers_gate_hook_allows_ti_bot_and_blocks_all_other_sessions() {
        let (dir, admin, host) = make_test_ctx("mcp-gate");
        let hooks = host.hooks();
        assert_eq!(hooks.len(), 1);
        let hook = &hooks[0];

        let space = admin.store.create_space("GateSpace").unwrap();
        let maintainer = admin
            .store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        let coding = admin
            .store
            .create_session_in_space(&space.id, Some("Code".into()), "openai", "gpt-4.1")
            .unwrap();

        let check_visibility = |session_id: &str| {
            let hook = hook.clone();
            let defs = host.tools.definitions();
            let session_id = session_id.to_string();
            async move {
                let mut req = ModelRequest {
                    model: "m".to_string(),
                    system_prompt: None,
                    messages: vec![],
                    tools: defs,
                    max_tokens: None,
                    temperature: None,
                    thinking_level: None,
                    provider_options: Default::default(),
                };
                hook.before_model_request(&session_id, &mut req)
                    .await
                    .unwrap();
                req.tools
                    .iter()
                    .any(|t| t.name == TI_MCP_SERVERS_TOOL_NAME)
            }
        };

        let check_call = |session_id: &str| {
            let hook = hook.clone();
            let session_id = session_id.to_string();
            async move {
                let mut call = ti_call(
                    TI_MCP_SERVERS_TOOL_NAME,
                    json!({ "action": "list", "space_id": "any" }),
                );
                hook.before_tool_call(&session_id, &mut call).await.unwrap()
            }
        };

        // Built-in Horsie root bot: visible & allowed.
        assert!(check_visibility(BUILTIN_TI_SESSION_ID).await);
        assert_eq!(
            check_call(BUILTIN_TI_SESSION_ID).await,
            HookAction::Continue
        );

        // Space maintainer bot: hidden & blocked.
        assert!(!check_visibility(&maintainer.session_id).await);
        assert!(matches!(
            check_call(&maintainer.session_id).await,
            HookAction::Block(_)
        ));

        // Coding session: hidden & blocked.
        assert!(!check_visibility(&coding.id).await);
        assert!(matches!(
            check_call(&coding.id).await,
            HookAction::Block(_)
        ));

        // Orphan / unknown session: hidden & blocked.
        assert!(!check_visibility("orphan-session-id").await);
        assert!(matches!(
            check_call("orphan-session-id").await,
            HookAction::Block(_)
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ti_mcp_servers_space_and_bot_crud_redaction_shadowing_and_validation() {
        let (dir, admin, host) = make_test_ctx("mcp-crud");
        let mut rx = admin.changes_tx.subscribe();
        let tctx = dummy_tool_ctx(BUILTIN_TI_SESSION_ID);
        let tool = host.tools.get(TI_MCP_SERVERS_TOOL_NAME).unwrap();

        let space = admin.store.create_space("BrowserSpace").unwrap();
        let bot = admin
            .store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();

        // Validation: missing target, both targets, unknown space/bot.
        for bad_args in [
            json!({ "action": "list" }),
            json!({ "action": "list", "space_id": space.id, "bot_id": bot.id }),
            json!({ "action": "list", "space_id": "nonexistent-space" }),
            json!({ "action": "list", "bot_id": "nonexistent-bot" }),
            json!({ "action": "upsert", "space_id": space.id, "name": "s" }),
            json!({
                "action": "upsert",
                "space_id": space.id,
                "name": "s",
                "url": "https://example.com/mcp",
                "command": "echo"
            }),
            json!({
                "action": "upsert",
                "space_id": space.id,
                "name": "s",
                "url": "ftp://example.com/mcp"
            }),
            json!({
                "action": "upsert",
                "space_id": space.id,
                "name": "s",
                "url": "https://example.com/mcp",
                "env": { "K": "V" }
            }),
            json!({
                "action": "upsert",
                "space_id": space.id,
                "name": "s",
                "command": "echo",
                "headers": { "X-Test": "1" }
            }),
        ] {
            let res = tool
                .execute(&ti_call(TI_MCP_SERVERS_TOOL_NAME, bad_args), &tctx)
                .await
                .unwrap();
            assert!(res.is_error, "expected error, got: {}", res.text_summary());
        }

        // Write a tiny mock Python stdio MCP server so live reload connects cleanly without network.
        let mock_script = dir.join("mock_mcp.py");
        std::fs::write(
            &mock_script,
            r#"import json, sys
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    rid = msg.get("id")
    if rid is None:
        continue
    m = msg.get("method")
    if m == "initialize":
        resp = {"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"mock","version":"0.1"}}}
    elif m == "tools/list":
        resp = {"jsonrpc":"2.0","id":rid,"result":{"tools":[{"name":"ping","description":"Ping tool","inputSchema":{"type":"object"}}]}}
    else:
        resp = {"jsonrpc":"2.0","id":rid,"error":{"code":-32601,"message":"not found"}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let http_secret = "Bearer SUPER_SECRET_HTTP_TOKEN_999";
        let env_secret = "SUPER_SECRET_ENV_VALUE_888";

        // 1. Space upsert (HTTP, disabled so reload doesn't hit network).
        let res = tool
            .execute(
                &ti_call(
                    TI_MCP_SERVERS_TOOL_NAME,
                    json!({
                        "action": "upsert",
                        "space_id": space.id,
                        "name": "browserd",
                        "url": "https://browserd.example.com/mcp",
                        "headers": { "Authorization": http_secret },
                        "disabled": true
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.text_summary());
        let text = res.text_summary();
        assert!(!text.contains(http_secret), "HTTP header secret leaked: {text}");
        let body: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["servers"].as_array().unwrap().len(), 1);
        assert_eq!(body["servers"][0]["name"], "browserd");
        assert_eq!(body["servers"][0]["transport"], "http");
        assert_eq!(body["servers"][0]["detail"], "https://browserd.example.com/mcp");
        assert_eq!(body["servers"][0]["enabled"], false);
        assert_eq!(body["servers"][0]["status"], "stopped");

        // Verify SpacesUpdated was emitted.
        let mut saw_spaces = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, TiStateChange::SpacesUpdated) {
                saw_spaces = true;
            }
        }
        assert!(saw_spaces, "expected TiStateChange::SpacesUpdated");

        // 2. Space upsert (stdio, enabled — connects live to mock_mcp.py).
        let res = tool
            .execute(
                &ti_call(
                    TI_MCP_SERVERS_TOOL_NAME,
                    json!({
                        "action": "upsert",
                        "space_id": space.id,
                        "name": "local-mock",
                        "command": "python3",
                        "args": ["-u", mock_script.to_string_lossy()],
                        "env": { "SECRET_KEY": env_secret }
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.text_summary());
        let text = res.text_summary();
        assert!(!text.contains(env_secret), "stdio env secret leaked: {text}");
        assert!(!text.contains(http_secret), "HTTP header secret leaked: {text}");
        let body: Value = serde_json::from_str(&text).unwrap();
        let servers = body["servers"].as_array().unwrap();
        assert_eq!(servers.len(), 2, "sibling server must be preserved");
        let mock_srv = servers.iter().find(|s| s["name"] == "local-mock").unwrap();
        assert_eq!(mock_srv["transport"], "stdio");
        assert_eq!(mock_srv["enabled"], true);
        assert_eq!(mock_srv["status"], "connected");
        assert_eq!(mock_srv["tools"], json!(["mcp__local-mock__ping"]));

        // 3. Space list: verify redaction & both servers present.
        let res = tool
            .execute(
                &ti_call(
                    TI_MCP_SERVERS_TOOL_NAME,
                    json!({ "action": "list", "space_id": space.id }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.text_summary());
        let text = res.text_summary();
        assert!(!text.contains(http_secret));
        assert!(!text.contains(env_secret));
        let body: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(body["servers"].as_array().unwrap().len(), 2);

        // 4. Space set_enabled: disable local-mock, then re-enable.
        let res = tool
            .execute(
                &ti_call(
                    TI_MCP_SERVERS_TOOL_NAME,
                    json!({
                        "action": "set_enabled",
                        "space_id": space.id,
                        "name": "local-mock",
                        "enabled": false
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.text_summary());
        let body: Value = serde_json::from_str(&res.text_summary()).unwrap();
        let mock_srv = body["servers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "local-mock")
            .unwrap();
        assert_eq!(mock_srv["enabled"], false);
        assert_eq!(mock_srv["status"], "stopped");

        // 5. Space reload.
        let res = tool
            .execute(
                &ti_call(
                    TI_MCP_SERVERS_TOOL_NAME,
                    json!({ "action": "reload", "space_id": space.id }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.text_summary());

        // 6. Direct shadowing warning.
        admin
            .store
            .write_plugin_file(
                &SessionStore::space_profile_id(&space.id),
                horsie_extensions::PLUGIN_KIND_DIRECT,
                horsie_extensions::MCP_CONFIG_FILENAME,
                r#"{"mcpServers":{"browserd":{"url":"https://direct.example.com/mcp","disabled":true}}}"#,
            )
            .unwrap();
        let res = tool
            .execute(
                &ti_call(
                    TI_MCP_SERVERS_TOOL_NAME,
                    json!({
                        "action": "upsert",
                        "space_id": space.id,
                        "name": "browserd",
                        "url": "https://custom.example.com/mcp",
                        "disabled": true
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.text_summary());
        let body: Value = serde_json::from_str(&res.text_summary()).unwrap();
        assert_eq!(body["shadowed_by_direct"], true);
        assert!(body["warning"].as_str().unwrap_or("").contains("direct"));

        // 7. Space remove local-mock (preserves browserd).
        let res = tool
            .execute(
                &ti_call(
                    TI_MCP_SERVERS_TOOL_NAME,
                    json!({
                        "action": "remove",
                        "space_id": space.id,
                        "name": "local-mock"
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.text_summary());
        let body: Value = serde_json::from_str(&res.text_summary()).unwrap();
        assert!(
            body["servers"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["name"] != "local-mock")
        );

        // 8. Bot scope: upsert, list, set_enabled, reload, remove + BotsUpdated event.
        while rx.try_recv().is_ok() {}
        let res = tool
            .execute(
                &ti_call(
                    TI_MCP_SERVERS_TOOL_NAME,
                    json!({
                        "action": "upsert",
                        "bot_id": bot.id,
                        "name": "bot-mcp",
                        "url": "https://bot.example.com/mcp",
                        "headers": { "X-Bot-Secret": "bot-secret-777" },
                        "disabled": true
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.text_summary());
        assert!(!res.text_summary().contains("bot-secret-777"));

        let mut saw_bots = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, TiStateChange::BotsUpdated) {
                saw_bots = true;
            }
        }
        assert!(saw_bots, "expected TiStateChange::BotsUpdated");

        let res = tool
            .execute(
                &ti_call(
                    TI_MCP_SERVERS_TOOL_NAME,
                    json!({ "action": "list", "bot_id": bot.id }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.text_summary());
        let body: Value = serde_json::from_str(&res.text_summary()).unwrap();
        assert_eq!(body["scope"]["kind"], "bot");
        assert_eq!(body["servers"].as_array().unwrap().len(), 1);
        assert_eq!(body["servers"][0]["name"], "bot-mcp");
        // Header names (never values) are listed so a dropped Authorization is diagnosable.
        assert_eq!(
            body["servers"][0]["credentials"],
            json!({ "header_names": ["X-Bot-Secret"], "secret_handles": [] })
        );
        assert!(!res.text_summary().contains("bot-secret-777"));

        let res = tool
            .execute(
                &ti_call(
                    TI_MCP_SERVERS_TOOL_NAME,
                    json!({ "action": "remove", "bot_id": bot.id, "name": "bot-mcp" }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.text_summary());
        let body: Value = serde_json::from_str(&res.text_summary()).unwrap();
        assert!(body["servers"].as_array().unwrap().is_empty());

        admin.mcp_manager().stop_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classify_message_delivery_agy_steers_when_running() {
        let target = AgentTarget::Agy { model: None };
        let idle = SessionStatusSnapshot {
            state: SessionRunState::Idle,
            is_running: false,
            current_turn_started_at: None,
            last_activity_at: chrono::Utc::now(),
        };
        let running = SessionStatusSnapshot {
            state: SessionRunState::Running,
            is_running: true,
            current_turn_started_at: Some(chrono::Utc::now()),
            last_activity_at: chrono::Utc::now(),
        };
        let waiting = SessionStatusSnapshot {
            state: SessionRunState::WaitingForInput,
            is_running: true,
            current_turn_started_at: Some(chrono::Utc::now()),
            last_activity_at: chrono::Utc::now(),
        };
        assert_eq!(
            classify_message_delivery(&idle, &target),
            MessageDeliveryMode::Started
        );
        assert_eq!(
            classify_message_delivery(&running, &target),
            MessageDeliveryMode::Steered
        );
        assert_eq!(
            classify_message_delivery(&waiting, &target),
            MessageDeliveryMode::Queued
        );
    }

    #[tokio::test]
    async fn horsie_bots_update_avatar_path_and_clear_avatar() {
        let (dir, admin, host) = make_test_ctx("bot-avatar");
        admin
            .store
            .ensure_builtin_ti_bot(ThinkingLevel::Medium)
            .expect("ensure root bot");
        let tctx = dummy_tool_ctx(BUILTIN_TI_SESSION_ID);
        let bots_tool = host.tools.get("horsie_bots").unwrap();

        let sample_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89";
        let png_path = dir.join("avatar.png");
        let svg_path = dir.join("evil.svg");
        let big_path = dir.join("huge.png");
        std::fs::write(&png_path, sample_png).unwrap();
        std::fs::write(&svg_path, b"<svg xmlns='http://www.w3.org/2000/svg'></svg>").unwrap();
        let mut oversized = vec![0u8; crate::avatar::MAX_BOT_AVATAR_BYTES + 1];
        oversized[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        std::fs::write(&big_path, &oversized).unwrap();

        // 1. Both avatar_path and clear_avatar: true -> rejected.
        let both_res = bots_tool
            .execute(
                &ti_call(
                    "horsie_bots",
                    json!({
                        "action": "update",
                        "bot_id": horsie_extensions::BUILTIN_HORSIE_BOT_ID,
                        "avatar_path": png_path.to_string_lossy(),
                        "clear_avatar": true
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(both_res.is_error, "expected mutual exclusion error");

        // 2. SVG rejected.
        let svg_res = bots_tool
            .execute(
                &ti_call(
                    "horsie_bots",
                    json!({
                        "action": "update",
                        "bot_id": horsie_extensions::BUILTIN_HORSIE_BOT_ID,
                        "avatar_path": svg_path.to_string_lossy()
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(svg_res.is_error, "expected svg rejection");

        // 3. Oversized (> 2 MiB) rejected.
        let big_res = bots_tool
            .execute(
                &ti_call(
                    "horsie_bots",
                    json!({
                        "action": "update",
                        "bot_id": horsie_extensions::BUILTIN_HORSIE_BOT_ID,
                        "avatar_path": big_path.to_string_lossy()
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(big_res.is_error, "expected oversized rejection");

        // 4. Valid PNG persists avatar and exposes avatar_url/has_avatar/avatar_version.
        let ok_res = bots_tool
            .execute(
                &ti_call(
                    "horsie_bots",
                    json!({
                        "action": "update",
                        "bot_id": horsie_extensions::BUILTIN_HORSIE_BOT_ID,
                        "avatar_path": png_path.to_string_lossy()
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!ok_res.is_error, "{}", ok_res.text_summary());
        let expected_ver = crate::avatar::compute_avatar_version(sample_png);
        let parsed: Value = serde_json::from_str(&ok_res.text_summary()).unwrap();
        assert_eq!(parsed["bot"]["has_avatar"], true);
        assert_eq!(parsed["bot"]["avatar_version"], expected_ver);
        assert_eq!(
            parsed["bot"]["avatar_url"],
            format!("/api/v1/bots/{}/avatar?v={expected_ver}", horsie_extensions::BUILTIN_HORSIE_BOT_ID)
        );
        let stored = admin
            .store
            .get_bot_avatar(horsie_extensions::BUILTIN_HORSIE_BOT_ID)
            .unwrap()
            .expect("avatar persisted");
        assert_eq!(stored.0, "image/png");
        assert_eq!(stored.1, sample_png);
        assert_eq!(stored.2, expected_ver);

        // 5. clear_avatar: true removes avatar.
        let clear_res = bots_tool
            .execute(
                &ti_call(
                    "horsie_bots",
                    json!({
                        "action": "update",
                        "bot_id": horsie_extensions::BUILTIN_HORSIE_BOT_ID,
                        "clear_avatar": true
                    }),
                ),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!clear_res.is_error, "{}", clear_res.text_summary());
        let parsed_clear: Value = serde_json::from_str(&clear_res.text_summary()).unwrap();
        assert_eq!(parsed_clear["bot"]["has_avatar"], false);
        assert!(parsed_clear["bot"]["avatar_url"].is_null());
        assert!(
            admin
                .store
                .get_bot_avatar(horsie_extensions::BUILTIN_HORSIE_BOT_ID)
                .unwrap()
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn horsie_bots_update_readonly_bin_scripts_and_confirmation_required() {
        let (dir, admin, host) = make_test_ctx("bots_readonly_bin");
        let space = admin.store.create_space("Dev").unwrap();
        let bot = admin
            .store
            .ensure_space_bot(&space.id, ThinkingLevel::Off)
            .unwrap();
        let bots_tool = host.tools.get("horsie_bots").unwrap();
        let tctx = dummy_tool_ctx(BUILTIN_TI_SESSION_ID);

        // Updating readonly_bin_scripts requires explicit user confirmation.
        let update_call = ti_call(
            "horsie_bots",
            json!({
                "action": "update",
                "bot_id": bot.id,
                "readonly_bin_scripts": ["ghs", "cycle-check.sh"]
            }),
        );
        assert!(bots_tool.confirmation_required(&update_call).is_some());

        // Regular name update does not require confirmation.
        let name_call = ti_call(
            "horsie_bots",
            json!({
                "action": "update",
                "bot_id": bot.id,
                "name": "Dev Maintainer"
            }),
        );
        assert!(bots_tool.confirmation_required(&name_call).is_none());

        // Invalid script paths (traversal, absolute, empty segments, backslash) are rejected.
        for bad in ["../evil.sh", "/abs/ghs", "ops//ghs", "ops/", "ops\\ghs", "..", "."] {
            let bad_res = bots_tool
                .execute(
                    &ti_call(
                        "horsie_bots",
                        json!({
                            "action": "update",
                            "bot_id": bot.id,
                            "readonly_bin_scripts": [bad]
                        }),
                    ),
                    &tctx,
                )
                .await
                .unwrap();
            assert!(bad_res.is_error, "expected invalid script '{bad}' to error");
        }

        // Valid update writes `<bot_dir>/readonly-bin.json` and is returned in update & list.
        let ok_res = bots_tool.execute(&update_call, &tctx).await.unwrap();
        assert!(!ok_res.is_error, "{}", ok_res.text_summary());
        let parsed: Value = serde_json::from_str(&ok_res.text_summary()).unwrap();
        assert_eq!(
            parsed["bot"]["readonly_bin_scripts"],
            json!(["ghs", "cycle-check.sh"])
        );
        assert_eq!(
            horsie_core::policy::load_bot_readonly_bin_manifest(&bot.bot_dir),
            vec![
                horsie_core::policy::ReadonlyBinEntry::script("ghs"),
                horsie_core::policy::ReadonlyBinEntry::script("cycle-check.sh"),
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn horsie_bots_update_and_list_mixed_arg_pinned_readonly_bin_scripts() {
        let (dir, admin, host) = make_test_ctx("bots_readonly_bin_arg_pinned");
        let space = admin.store.create_space("Dev").unwrap();
        let bot = admin
            .store
            .ensure_space_bot(&space.id, ThinkingLevel::Off)
            .unwrap();
        let bots_tool = host.tools.get("horsie_bots").unwrap();
        let tctx = dummy_tool_ctx(BUILTIN_TI_SESSION_ID);

        let mixed_entries = json!([
            "cycle-check.sh",
            {
                "script": "asc/run.sh",
                "args_prefix": ["state.mjs"]
            },
            {
                "script": "ghs",
                "args_prefix": ["pr", "list"],
                "allow_extra_args": true
            }
        ]);

        let update_call = ti_call(
            "horsie_bots",
            json!({
                "action": "update",
                "bot_id": bot.id,
                "readonly_bin_scripts": mixed_entries
            }),
        );
        // Confirmation gating stays intact for arg-pinned updates.
        assert!(bots_tool.confirmation_required(&update_call).is_some());

        // Invalid arg-pinned objects are rejected with error results.
        for bad_item in [
            json!({"script": "asc/run.sh", "args_prefix": []}),
            json!({"script": "../evil.sh", "args_prefix": ["state.mjs"]}),
            json!({"script": "asc/run.sh", "args_prefix": [""]}),
            json!({"script": "asc/run.sh", "args_prefix": ["state.mjs\n"]}),
            json!({"script": "asc/run.sh", "args_prefix": ["$SUBCMD"]}),
            json!({"script": "asc/run.sh", "args_prefix": ["state.mjs"], "allow_extra_args": "yes"}),
            json!({"script": "asc/run.sh", "args_prefix": ["state.mjs"], "bogus": true}),
            json!(42),
        ] {
            let bad_res = bots_tool
                .execute(
                    &ti_call(
                        "horsie_bots",
                        json!({
                            "action": "update",
                            "bot_id": bot.id,
                            "readonly_bin_scripts": [bad_item]
                        }),
                    ),
                    &tctx,
                )
                .await
                .unwrap();
            assert!(
                bad_res.is_error,
                "expected invalid readonly_bin_scripts item to error"
            );
        }

        // Valid mixed update persists to readonly-bin.json and round-trips in update & list.
        let ok_res = bots_tool.execute(&update_call, &tctx).await.unwrap();
        assert!(!ok_res.is_error, "{}", ok_res.text_summary());
        let expected_json = json!([
            "cycle-check.sh",
            {
                "script": "asc/run.sh",
                "args_prefix": ["state.mjs"],
                "allow_extra_args": false
            },
            {
                "script": "ghs",
                "args_prefix": ["pr", "list"],
                "allow_extra_args": true
            }
        ]);
        let parsed: Value = serde_json::from_str(&ok_res.text_summary()).unwrap();
        assert_eq!(parsed["bot"]["readonly_bin_scripts"], expected_json);

        let list_res = bots_tool
            .execute(
                &ti_call("horsie_bots", json!({ "action": "list", "space_id": space.id })),
                &tctx,
            )
            .await
            .unwrap();
        assert!(!list_res.is_error, "{}", list_res.text_summary());
        let listed: Value = serde_json::from_str(&list_res.text_summary()).unwrap();
        let listed_bot = listed["bots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["id"] == bot.id)
            .expect("bot in list");
        assert_eq!(listed_bot["readonly_bin_scripts"], expected_json);

        assert_eq!(
            horsie_core::policy::load_bot_readonly_bin_manifest(&bot.bot_dir),
            vec![
                horsie_core::policy::ReadonlyBinEntry::script("cycle-check.sh"),
                horsie_core::policy::ReadonlyBinEntry::arg_pinned(
                    "asc/run.sh",
                    vec!["state.mjs".to_string()],
                    false
                ),
                horsie_core::policy::ReadonlyBinEntry::arg_pinned(
                    "ghs",
                    vec!["pr".to_string(), "list".to_string()],
                    true
                ),
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
