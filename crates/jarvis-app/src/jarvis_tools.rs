use crate::settings::AppSettings;
use async_trait::async_trait;
use jarvis_core::{
    Extension, ExtensionContext, Hook, HookAction, ModelRequest, Result, ThinkingLevel, Tool,
    ToolCall, ToolContext, ToolDefinition, ToolResult,
};
use jarvis_extensions::{
    BUILTIN_JARVIS_BOT_ID, BUILTIN_JARVIS_SESSION_ID, DEFAULT_SPACE_ID, ROOT_SPACE_ID, SessionStore,
};
use jarvis_providers::{
    AnthropicProvider, OpenAiCompatibleProvider, VertexProvider, detect_adc_status,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

/// Live UI notification emitted whenever a Jarvis or Space Bot management tool mutates state.
#[derive(Debug, Clone)]
pub enum JarvisStateChange {
    SettingsUpdated,
    SpacesUpdated,
    SwitchSpace(String),
    ProjectsUpdated,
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
    BotInboxUpdated { bot_id: String },
}

/// Shared backend handles used by all `jarvis_*` management tools.
pub struct JarvisAdminContext {
    pub store: Arc<SessionStore>,
    pub data_dir: PathBuf,
    pub vertex_provider: Arc<VertexProvider>,
    pub openai_provider: Arc<OpenAiCompatibleProvider>,
    pub anthropic_provider: Arc<AnthropicProvider>,
    pub changes_tx: broadcast::Sender<JarvisStateChange>,
    settings_lock: Mutex<()>,
}

impl JarvisAdminContext {
    pub fn new(
        store: Arc<SessionStore>,
        data_dir: PathBuf,
        vertex_provider: Arc<VertexProvider>,
        openai_provider: Arc<OpenAiCompatibleProvider>,
        anthropic_provider: Arc<AnthropicProvider>,
        changes_tx: broadcast::Sender<JarvisStateChange>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            data_dir,
            vertex_provider,
            openai_provider,
            anthropic_provider,
            changes_tx,
            settings_lock: Mutex::new(()),
        })
    }

    pub(crate) fn emit(&self, change: JarvisStateChange) {
        let _ = self.changes_tx.send(change);
    }

    fn load_settings(&self) -> AppSettings {
        let _guard = self.settings_lock.lock().expect("settings lock poisoned");
        let mut s = AppSettings::load(&self.data_dir);
        s.vertex = self.vertex_provider.current_config();
        s.openai = self.openai_provider.current_config();
        s.anthropic = self.anthropic_provider.current_config();
        s
    }

    fn save_settings_with<F>(&self, f: F) -> std::io::Result<AppSettings>
    where
        F: FnOnce(&mut AppSettings),
    {
        let _guard = self.settings_lock.lock().expect("settings lock poisoned");
        let mut s = AppSettings::load(&self.data_dir);
        s.vertex = self.vertex_provider.current_config();
        s.openai = self.openai_provider.current_config();
        s.anthropic = self.anthropic_provider.current_config();
        f(&mut s);
        s.save(&self.data_dir)?;
        Ok(s)
    }

    pub(crate) fn default_provider_model(&self) -> (String, String) {
        let v = self.vertex_provider.current_config();
        if let Some(m) = v.models.first() {
            return ("vertex".to_string(), m.clone());
        }
        let oa = self.openai_provider.current_config();
        if let Some(m) = oa.models.first() {
            return ("openai".to_string(), m.clone());
        }
        let an = self.anthropic_provider.current_config();
        if let Some(m) = an.models.first() {
            return ("anthropic".to_string(), m.clone());
        }
        ("vertex".to_string(), "gemini-2.5-pro".to_string())
    }

    fn resolve_target_space_id(&self, requested: Option<&str>) -> std::result::Result<String, String> {
        if let Some(id) = requested.map(str::trim).filter(|s| !s.is_empty()) {
            if id == ROOT_SPACE_ID {
                return Err("Cannot target the hidden root space directly.".to_string());
            }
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
                if last != ROOT_SPACE_ID {
                    return Ok(last);
                }
            }
        }
        let spaces = self
            .store
            .list_spaces()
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
// Gate Hook: restrict all `jarvis_*` management tools to the built-in Jarvis bot
// ============================================================================

struct JarvisAdminToolGateHook;

#[async_trait]
impl Hook for JarvisAdminToolGateHook {
    fn id(&self) -> &str {
        "jarvis.admin_tool_gate"
    }

    async fn before_model_request(
        &self,
        session_id: &str,
        request: &mut ModelRequest,
    ) -> Result<HookAction> {
        if session_id != BUILTIN_JARVIS_SESSION_ID {
            request.tools.retain(|t| !t.name.starts_with("jarvis_"));
        }
        Ok(HookAction::Continue)
    }

    async fn before_tool_call(
        &self,
        session_id: &str,
        call: &mut ToolCall,
    ) -> Result<HookAction> {
        if session_id != BUILTIN_JARVIS_SESSION_ID && call.name.starts_with("jarvis_") {
            return Ok(HookAction::Block(
                "Jarvis management tools are only available to the built-in Jarvis bot."
                    .to_string(),
            ));
        }
        Ok(HookAction::Continue)
    }
}

// ============================================================================
// 1. jarvis_settings
// ============================================================================

struct JarvisSettingsTool {
    admin: Arc<JarvisAdminContext>,
}

#[async_trait]
impl Tool for JarvisSettingsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "jarvis_settings".to_string(),
            description: "Inspect or update general Jarvis application settings (theme, thinking_level, archive_retention_days, max_subagents_per_session, active_space_id).".to_string(),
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
                self.admin.emit(JarvisStateChange::SettingsUpdated);
                if let Some(sp) = switch_space {
                    self.admin.emit(JarvisStateChange::SwitchSpace(sp));
                }

                let out = json!({
                    "ok": true,
                    "theme": updated.theme,
                    "thinking_level": thinking_level_str(updated.thinking_level),
                    "archive_retention_days": updated.archive_retention_days,
                    "max_subagents_per_session": updated.max_subagents_per_session,
                    "last_space_id": updated.last_space_id,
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
// 2. jarvis_spaces
// ============================================================================

struct JarvisSpacesTool {
    admin: Arc<JarvisAdminContext>,
}

#[async_trait]
impl Tool for JarvisSpacesTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "jarvis_spaces".to_string(),
            description: "Manage Jarvis spaces: list, create, rename, update_defaults, switch, or delete spaces.".to_string(),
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
                    "default_provider_id": {
                        "type": "string",
                        "description": "Default provider ID for the space (pass empty string to clear)."
                    },
                    "default_model_id": {
                        "type": "string",
                        "description": "Default model ID for the space (pass empty string to clear)."
                    },
                    "default_thinking_level": {
                        "type": "string",
                        "enum": ["off", "low", "medium", "high"],
                        "description": "Default thinking level for the space."
                    },
                    "default_project_id": {
                        "type": "string",
                        "description": "Default project ID for the space (pass empty string to clear)."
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
                            "active": is_active,
                            "default_provider_id": s.default_provider_id,
                            "default_model_id": s.default_model_id,
                            "default_thinking_level": s.default_thinking_level.map(thinking_level_str),
                            "default_project_id": s.default_project_id,
                            "computer_control_enabled": s.computer_control_enabled,
                            "computer_control_allowed_apps": s.computer_control_allowed_apps,
                            "memory_dir": memory_dir.to_string_lossy(),
                            "memory_index_path": memory_index_path.to_string_lossy(),
                            "created_at": s.created_at.to_rfc3339(),
                        })
                    })
                    .collect();
                let perms = jarvis_extensions::check_computer_control_permissions();
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "spaces": items,
                        "computer_control_permissions": perms,
                    }))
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
                match self.admin.store.create_space(name) {
                    Ok(space) => {
                        let settings = self.admin.load_settings();
                        let (def_prov, def_model) = self.admin.default_provider_model();
                        let working_dir =
                            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                        let space_bot = self
                            .admin
                            .store
                            .ensure_space_bot(
                                &space.id,
                                def_prov,
                                def_model,
                                settings.thinking_level,
                                working_dir,
                            )
                            .ok();
                        self.admin.emit(JarvisStateChange::SpacesUpdated);
                        self.admin.emit(JarvisStateChange::BotsUpdated);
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
                                    "memory_dir": memory_dir.to_string_lossy(),
                                    "memory_index_path": memory_index_path.to_string_lossy(),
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
                        self.admin.emit(JarvisStateChange::SpacesUpdated);
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "space": {
                                    "id": space.id,
                                    "name": space.name,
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

                let parse_opt_str = |key: &str, current: Option<String>| -> Option<String> {
                    match call.arguments.get(key) {
                        None => current,
                        Some(Value::Null) => None,
                        Some(Value::String(s)) if s.trim().is_empty() => None,
                        Some(Value::String(s)) => Some(s.trim().to_string()),
                        _ => current,
                    }
                };

                let default_provider_id =
                    parse_opt_str("default_provider_id", existing.default_provider_id);
                let default_model_id = parse_opt_str("default_model_id", existing.default_model_id);
                let default_project_id =
                    parse_opt_str("default_project_id", existing.default_project_id);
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

                if let Err(e) = self.admin.store.update_space_defaults(
                    &space_id,
                    default_provider_id.clone(),
                    default_model_id.clone(),
                    default_thinking_level,
                    default_project_id.clone(),
                ) {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to update space defaults: {e}"),
                    ));
                }
                self.admin.emit(JarvisStateChange::SpacesUpdated);
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "space_id": space_id,
                        "default_provider_id": default_provider_id,
                        "default_model_id": default_model_id,
                        "default_thinking_level": default_thinking_level.map(thinking_level_str),
                        "default_project_id": default_project_id,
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
                    .emit(JarvisStateChange::SwitchSpace(space_id.clone()));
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
                match self.admin.store.delete_space(&space_id) {
                    Ok(()) => {
                        self.admin.emit(JarvisStateChange::SpacesUpdated);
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
// 3. jarvis_providers
// ============================================================================

struct JarvisProvidersTool {
    admin: Arc<JarvisAdminContext>,
}

#[async_trait]
impl Tool for JarvisProvidersTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "jarvis_providers".to_string(),
            description: "Inspect or configure Jarvis model providers (vertex, openai, anthropic).".to_string(),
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
                    },
                    "thinking_budget": {
                        "type": "integer",
                        "description": "Thinking token budget for anthropic provider."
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
            match pid {
                "vertex" => {
                    let cfg = self.admin.vertex_provider.current_config();
                    json!({
                        "id": "vertex",
                        "name": "Vertex AI (Gemini)",
                        "project_id": cfg.project_id,
                        "location": cfg.location,
                        "include_thoughts": cfg.include_thoughts,
                        "adc_status": detect_adc_status(),
                        "models": cfg.models,
                    })
                }
                "openai" => {
                    let cfg = self.admin.openai_provider.current_config();
                    json!({
                        "id": "openai",
                        "name": cfg.name,
                        "base_url": cfg.base_url,
                        "api_key": mask_secret(&cfg.api_key),
                        "models": cfg.models,
                    })
                }
                "anthropic" => {
                    let cfg = self.admin.anthropic_provider.current_config();
                    json!({
                        "id": "anthropic",
                        "name": "Anthropic (Claude)",
                        "base_url": cfg.base_url,
                        "api_key": mask_secret(&cfg.api_key),
                        "thinking_budget": cfg.thinking_budget,
                        "models": cfg.models,
                    })
                }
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
                match pid {
                    "vertex" => {
                        let mut cfg = self.admin.vertex_provider.current_config();
                        if let Some(p) = call.arguments.get("project_id").and_then(|v| v.as_str()) {
                            cfg.project_id = p.trim().to_string();
                        }
                        if let Some(loc) = call.arguments.get("location").and_then(|v| v.as_str()) {
                            cfg.location = loc.trim().to_string();
                        }
                        if let Some(inc) = call
                            .arguments
                            .get("include_thoughts")
                            .and_then(|v| v.as_bool())
                        {
                            cfg.include_thoughts = inc;
                        }
                        self.admin.vertex_provider.update_config(cfg);
                    }
                    "openai" => {
                        let mut cfg = self.admin.openai_provider.current_config();
                        if let Some(n) = call.arguments.get("name").and_then(|v| v.as_str()) {
                            if !n.trim().is_empty() {
                                cfg.name = n.trim().to_string();
                            }
                        }
                        if let Some(url) = call.arguments.get("base_url").and_then(|v| v.as_str()) {
                            if !url.trim().is_empty() {
                                cfg.base_url = url.trim().to_string();
                            }
                        }
                        if let Some(val) = call.arguments.get("api_key") {
                            cfg.api_key = match val {
                                Value::Null => None,
                                Value::String(s) if s.trim().is_empty() => None,
                                Value::String(s) => Some(s.trim().to_string()),
                                _ => cfg.api_key,
                            };
                        }
                        self.admin.openai_provider.set_config(cfg);
                    }
                    "anthropic" => {
                        let mut cfg = self.admin.anthropic_provider.current_config();
                        if let Some(url) = call.arguments.get("base_url").and_then(|v| v.as_str()) {
                            if !url.trim().is_empty() {
                                cfg.base_url = url.trim().to_string();
                            }
                        }
                        if let Some(val) = call.arguments.get("api_key") {
                            cfg.api_key = match val {
                                Value::Null => None,
                                Value::String(s) if s.trim().is_empty() => None,
                                Value::String(s) => Some(s.trim().to_string()),
                                _ => cfg.api_key,
                            };
                        }
                        if let Some(val) = call.arguments.get("thinking_budget") {
                            cfg.thinking_budget = match val {
                                Value::Null => None,
                                Value::Number(n) => n.as_u64().map(|x| x as u32),
                                _ => cfg.thinking_budget,
                            };
                        }
                        self.admin.anthropic_provider.set_config(cfg);
                    }
                    _ => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            "Invalid or missing provider_id. Must be 'vertex', 'openai', or 'anthropic'.",
                        ));
                    }
                }

                if let Err(e) = self.admin.save_settings_with(|_| {}) {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Updated provider in memory, but failed to save settings: {e}"),
                    ));
                }
                self.admin.emit(JarvisStateChange::SettingsUpdated);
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
// 4. jarvis_models
// ============================================================================

struct JarvisModelsTool {
    admin: Arc<JarvisAdminContext>,
}

#[async_trait]
impl Tool for JarvisModelsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "jarvis_models".to_string(),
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
                let mut map = serde_json::Map::new();
                if filter.is_none() || filter == Some("vertex") {
                    map.insert(
                        "vertex".to_string(),
                        json!(self.admin.vertex_provider.current_config().models),
                    );
                }
                if filter.is_none() || filter == Some("openai") {
                    map.insert(
                        "openai".to_string(),
                        json!(self.admin.openai_provider.current_config().models),
                    );
                }
                if filter.is_none() || filter == Some("anthropic") {
                    map.insert(
                        "anthropic".to_string(),
                        json!(self.admin.anthropic_provider.current_config().models),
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
                let updated_models = match (pid, action) {
                    ("vertex", "add") => {
                        self.admin.vertex_provider.add_model(model_id.to_string());
                        self.admin.vertex_provider.current_config().models
                    }
                    ("vertex", "remove") => {
                        self.admin.vertex_provider.remove_model(model_id);
                        self.admin.vertex_provider.current_config().models
                    }
                    ("openai", "add") => {
                        self.admin.openai_provider.add_model(model_id.to_string());
                        self.admin.openai_provider.current_config().models
                    }
                    ("openai", "remove") => {
                        self.admin.openai_provider.remove_model(model_id);
                        self.admin.openai_provider.current_config().models
                    }
                    ("anthropic", "add") => {
                        self.admin
                            .anthropic_provider
                            .add_model(model_id.to_string());
                        self.admin.anthropic_provider.current_config().models
                    }
                    ("anthropic", "remove") => {
                        self.admin.anthropic_provider.remove_model(model_id);
                        self.admin.anthropic_provider.current_config().models
                    }
                    _ => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            "Invalid provider_id. Must be 'vertex', 'openai', or 'anthropic'.",
                        ));
                    }
                };

                if let Err(e) = self.admin.save_settings_with(|_| {}) {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to persist settings: {e}"),
                    ));
                }
                self.admin.emit(JarvisStateChange::SettingsUpdated);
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
// 5. jarvis_projects
// ============================================================================

struct JarvisProjectsTool {
    admin: Arc<JarvisAdminContext>,
}

#[async_trait]
impl Tool for JarvisProjectsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "jarvis_projects".to_string(),
            description: "Manage registered Jarvis projects (list, create, delete).".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "create", "delete"]
                    },
                    "project_id": {
                        "type": "string",
                        "description": "Project ID to delete."
                    },
                    "name": {
                        "type": "string",
                        "description": "Optional display name for the project (defaults to directory name)."
                    },
                    "path": {
                        "type": "string",
                        "description": "Filesystem path to the project directory (required for create)."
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
                let projects = match self.admin.store.list_projects() {
                    Ok(p) => p,
                    Err(e) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("Failed to list projects: {e}"),
                        ));
                    }
                };
                let items: Vec<Value> = projects
                    .into_iter()
                    .map(|p| {
                        json!({
                            "id": p.id,
                            "name": p.name,
                            "path": p.path.display().to_string(),
                            "created_at": p.created_at.to_rfc3339(),
                        })
                    })
                    .collect();
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({ "projects": items })).unwrap_or_default(),
                ))
            }
            "create" => {
                let path_str = call
                    .arguments
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if path_str.is_empty() {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'path' parameter.",
                    ));
                }
                let name = call
                    .arguments
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                match self
                    .admin
                    .store
                    .create_project(name, PathBuf::from(path_str))
                {
                    Ok(p) => {
                        self.admin.emit(JarvisStateChange::ProjectsUpdated);
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "project": {
                                    "id": p.id,
                                    "name": p.name,
                                    "path": p.path.display().to_string(),
                                }
                            }))
                            .unwrap_or_default(),
                        ))
                    }
                    Err(e) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to create project: {e}"),
                    )),
                }
            }
            "delete" => {
                let pid = call
                    .arguments
                    .get("project_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if pid.is_empty() {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required 'project_id' parameter.",
                    ));
                }
                match self.admin.store.delete_project(pid) {
                    Ok(()) => {
                        self.admin.emit(JarvisStateChange::ProjectsUpdated);
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({ "ok": true, "deleted_project_id": pid }))
                                .unwrap_or_default(),
                        ))
                    }
                    Err(e) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to delete project: {e}"),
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
// 6. jarvis_bots
// ============================================================================

struct JarvisBotsTool {
    admin: Arc<JarvisAdminContext>,
}

#[async_trait]
impl Tool for JarvisBotsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "jarvis_bots".to_string(),
            description: "Manage bots in any space: list, create, update, pause, resume, open in UI, or delete.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "create", "update", "pause", "resume", "open", "delete"]
                    },
                    "space_id": {
                        "type": "string",
                        "description": "Space ID or name. For 'list', omit to list across all spaces. For 'create', defaults to active space."
                    },
                    "bot_id": {
                        "type": "string",
                        "description": "Target bot ID (required for update, pause, resume, open, delete)."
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
                    "runtime_id": {
                        "type": "string",
                        "description": "Optional agent runtime ID for the bot (defaults to 'native')."
                    },
                    "provider_id": {
                        "type": "string",
                        "description": "Model provider ID (e.g. 'vertex', 'openai', 'anthropic')."
                    },
                    "model_id": {
                        "type": "string",
                        "description": "Model ID."
                    },
                    "thinking_level": {
                        "type": "string",
                        "enum": ["off", "low", "medium", "high"]
                    },
                    "project_id": {
                        "type": "string",
                        "description": "Project ID to derive working_dir from."
                    },
                    "working_dir": {
                        "type": "string",
                        "description": "Explicit working directory path."
                    },
                    "auto_compact_threshold": {
                        "type": "integer",
                        "minimum": 5,
                        "description": "Fallback message count threshold for auto-compaction when the model's context window is unknown (default 1000)."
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
                                "runtime_id": b.runtime_id,
                                "provider_id": b.provider_id,
                                "model_id": b.model_id,
                                "thinking_level": thinking_level_str(b.thinking_level),
                                "working_dir": b.working_dir.display().to_string(),
                                "memory_dir": memory_dir.display().to_string(),
                                "memory_index_path": memory_index_path.display().to_string(),
                                "paused": b.paused,
                                "auto_compact_threshold": b.auto_compact_threshold,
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
                let (fallback_p, fallback_m) = self.admin.default_provider_model();

                let provider_id = call
                    .arguments
                    .get("provider_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        space_meta
                            .as_ref()
                            .and_then(|s| s.default_provider_id.clone())
                    })
                    .unwrap_or(fallback_p);

                let model_id = call
                    .arguments
                    .get("model_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| space_meta.as_ref().and_then(|s| s.default_model_id.clone()))
                    .unwrap_or(fallback_m);

                let thinking_level = call
                    .arguments
                    .get("thinking_level")
                    .and_then(|v| v.as_str())
                    .and_then(parse_thinking_level)
                    .or_else(|| space_meta.as_ref().and_then(|s| s.default_thinking_level))
                    .unwrap_or(settings.thinking_level);

                let working_dir = if let Some(wd) = call
                    .arguments
                    .get("working_dir")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    PathBuf::from(wd)
                } else {
                    let project_id = call
                        .arguments
                        .get("project_id")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            space_meta
                                .as_ref()
                                .and_then(|s| s.default_project_id.clone())
                        });
                    let proj_path = project_id.and_then(|pid| {
                        self.admin
                            .store
                            .list_projects()
                            .ok()
                            .and_then(|ps| ps.into_iter().find(|p| p.id == pid))
                            .map(|p| p.path)
                    });
                    proj_path.unwrap_or_else(|| {
                        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                    })
                };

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

                let runtime_id = call
                    .arguments
                    .get("runtime_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(jarvis_core::NATIVE_RUNTIME_ID)
                    .to_string();

                match self.admin.store.create_bot_with_runtime(
                    &space_id,
                    name,
                    icon,
                    initial_prompt,
                    runtime_id,
                    provider_id,
                    model_id,
                    thinking_level,
                    working_dir,
                ) {
                    Ok(bot) => {
                        self.admin.emit(JarvisStateChange::BotsUpdated);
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
                                    "runtime_id": bot.runtime_id,
                                    "provider_id": bot.provider_id,
                                    "model_id": bot.model_id,
                                    "thinking_level": thinking_level_str(bot.thinking_level),
                                    "working_dir": bot.working_dir.display().to_string(),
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
            "update" | "pause" | "resume" | "open" | "delete" => {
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
                    if bot_id == BUILTIN_JARVIS_BOT_ID {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            "Cannot delete the built-in Jarvis bot.",
                        ));
                    }
                    return match self.admin.store.delete_bot(bot_id) {
                        Ok(()) => {
                            self.admin.emit(JarvisStateChange::BotsUpdated);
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
                    if bot.space_id == ROOT_SPACE_ID {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            "The built-in Jarvis bot is already open in the floating panel.",
                        ));
                    }
                    self.admin.emit(JarvisStateChange::OpenBot {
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

                if action == "pause" || action == "resume" {
                    let target_paused = action == "pause";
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
                        let _ = self.admin.store.clear_pending_messages(&bot.session_id);
                    }
                    self.admin.emit(JarvisStateChange::BotsUpdated);
                    if !target_paused {
                        self.admin.emit(JarvisStateChange::BotInboxUpdated {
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
                                "runtime_id": bot.runtime_id,
                                "provider_id": bot.provider_id,
                                "model_id": bot.model_id,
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
                    if let Some(rt) = call.arguments.get("runtime_id").and_then(|v| v.as_str()) {
                        if !rt.trim().is_empty() {
                            bot.runtime_id = rt.trim().to_string();
                        }
                    }
                    if let Some(p) = call.arguments.get("provider_id").and_then(|v| v.as_str()) {
                        if !p.trim().is_empty() {
                            bot.provider_id = p.trim().to_string();
                        }
                    }
                    if let Some(m) = call.arguments.get("model_id").and_then(|v| v.as_str()) {
                        if !m.trim().is_empty() {
                            bot.model_id = m.trim().to_string();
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
                    if let Some(wd) = call.arguments.get("working_dir").and_then(|v| v.as_str()) {
                        if !wd.trim().is_empty() {
                            bot.working_dir = PathBuf::from(wd.trim());
                        }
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

                if let Err(e) = self.admin.store.update_bot(&bot) {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Failed to update bot: {e}"),
                    ));
                }
                self.admin.emit(JarvisStateChange::BotsUpdated);
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "bot": {
                            "id": bot.id,
                            "space_id": bot.space_id,
                            "name": bot.name,
                            "icon": bot.icon,
                            "runtime_id": bot.runtime_id,
                            "provider_id": bot.provider_id,
                            "model_id": bot.model_id,
                            "paused": bot.paused,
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
// 7. jarvis_sessions
// ============================================================================

struct JarvisSessionsTool {
    admin: Arc<JarvisAdminContext>,
}

#[async_trait]
impl Tool for JarvisSessionsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "jarvis_sessions".to_string(),
            description: "Manage chat sessions in any space: list, get, create, archive, open in UI, or delete.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "get", "create", "archive", "open", "delete"]
                    },
                    "space_id": {
                        "type": "string",
                        "description": "Space ID or name. For 'list', omit to list across all spaces. For 'create', defaults to active space."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Target session ID (required for get, archive, open, delete)."
                    },
                    "title": {
                        "type": "string",
                        "description": "Title for the new session (defaults to 'New Session')."
                    },
                    "project_id": {
                        "type": "string",
                        "description": "Optional project ID to associate with the session."
                    },
                    "runtime_id": {
                        "type": "string",
                        "description": "Optional agent runtime ID for the session (defaults to 'native')."
                    },
                    "provider_id": {
                        "type": "string",
                        "description": "Model provider ID."
                    },
                    "model_id": {
                        "type": "string",
                        "description": "Model ID."
                    },
                    "working_dir": {
                        "type": "string",
                        "description": "Working directory path."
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
                    self.admin
                        .store
                        .list_sessions()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|s| s.space_id != ROOT_SPACE_ID)
                        .collect()
                };

                let items: Vec<Value> = sessions
                    .into_iter()
                    .map(|s| {
                        json!({
                            "id": s.id,
                            "space_id": s.space_id,
                            "project_id": s.project_id,
                            "title": s.title,
                            "runtime_id": s.runtime_id,
                            "provider_id": s.provider_id,
                            "model_id": s.model_id,
                            "working_dir": s.working_dir.display().to_string(),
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
            "get" => {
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
                let Some(sess) = self.admin.store.get_session(sid).ok().flatten() else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Session '{sid}' not found."),
                    ));
                };
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&json!({
                        "session": {
                            "id": sess.id,
                            "space_id": sess.space_id,
                            "project_id": sess.project_id,
                            "title": sess.title,
                            "runtime_id": sess.runtime_id,
                            "provider_id": sess.provider_id,
                            "model_id": sess.model_id,
                            "working_dir": sess.working_dir.display().to_string(),
                            "message_count": sess.message_count,
                            "archived": sess.archived_at.is_some(),
                            "updated_at": sess.updated_at.to_rfc3339(),
                        }
                    }))
                    .unwrap_or_default(),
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
                let (fallback_p, fallback_m) = self.admin.default_provider_model();

                let title = call
                    .arguments
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("New Session");

                let provider_id = call
                    .arguments
                    .get("provider_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        space_meta
                            .as_ref()
                            .and_then(|s| s.default_provider_id.clone())
                    })
                    .unwrap_or(fallback_p);

                let model_id = call
                    .arguments
                    .get("model_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| space_meta.as_ref().and_then(|s| s.default_model_id.clone()))
                    .unwrap_or(fallback_m);

                let project_id = call
                    .arguments
                    .get("project_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        space_meta
                            .as_ref()
                            .and_then(|s| s.default_project_id.clone())
                    });

                let working_dir = if let Some(wd) = call
                    .arguments
                    .get("working_dir")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    PathBuf::from(wd)
                } else if let Some(ref pid) = project_id {
                    self.admin
                        .store
                        .list_projects()
                        .ok()
                        .and_then(|ps| ps.into_iter().find(|p| &p.id == pid))
                        .map(|p| p.path)
                        .unwrap_or_else(|| {
                            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                        })
                } else {
                    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                };

                let open_in_ui = call
                    .arguments
                    .get("open_in_ui")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                let runtime_id = call
                    .arguments
                    .get("runtime_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(jarvis_core::NATIVE_RUNTIME_ID)
                    .to_string();

                match self.admin.store.create_session_in_space_with_runtime(
                    &space_id,
                    project_id,
                    Some(title.to_string()),
                    runtime_id,
                    provider_id,
                    model_id,
                    working_dir,
                ) {
                    Ok(sess) => {
                        if let Some(msg) = crate::bot_inbox_tool::enqueue_space_session_event(
                            &self.admin.store,
                            &sess,
                            "session_created",
                            jarvis_core::InboxSeverity::Info,
                            &format!("Session created: {}", sess.title),
                            &format!(
                                "New coding session '{}' (id: {}) was created in this space.",
                                sess.title, sess.id
                            ),
                            json!({}),
                        ) {
                            self.admin
                                .emit(JarvisStateChange::BotInboxUpdated { bot_id: msg.bot_id });
                        }
                        if open_in_ui {
                            self.admin.emit(JarvisStateChange::OpenSession {
                                space_id: sess.space_id.clone(),
                                session_id: sess.id.clone(),
                            });
                        } else {
                            self.admin.emit(JarvisStateChange::SessionsUpdated);
                        }
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "session": {
                                    "id": sess.id,
                                    "space_id": sess.space_id,
                                    "project_id": sess.project_id,
                                    "title": sess.title,
                                    "runtime_id": sess.runtime_id,
                                    "provider_id": sess.provider_id,
                                    "model_id": sess.model_id,
                                    "working_dir": sess.working_dir.display().to_string(),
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
                if sid == BUILTIN_JARVIS_SESSION_ID {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Cannot archive or delete the built-in Jarvis bot session.",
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
                        let target_space = if sess.space_id == ROOT_SPACE_ID {
                            DEFAULT_SPACE_ID.to_string()
                        } else {
                            sess.space_id.clone()
                        };
                        self.admin.emit(JarvisStateChange::OpenSession {
                            space_id: target_space,
                            session_id: sess.id.clone(),
                        });
                        Ok(ToolResult::text(
                            &call.id,
                            &call.name,
                            serde_json::to_string_pretty(&json!({ "ok": true, "opened_session_id": sess.id }))
                                .unwrap_or_default(),
                        ))
                    }
                    "archive" => match self.admin.store.archive_session(&sess.id) {
                        Ok(()) => {
                            let _ = self.admin.store.drain_pending_messages(&sess.id);
                            self.admin.emit(JarvisStateChange::CancelSession {
                                session_id: sess.id.clone(),
                            });
                            self.admin.emit(JarvisStateChange::SessionsUpdated);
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
                    },
                    "delete" => match self.admin.store.delete_session(&sess.id) {
                        Ok(()) => {
                            let _ = self.admin.store.drain_pending_messages(&sess.id);
                            self.admin.emit(JarvisStateChange::CancelSession {
                                session_id: sess.id.clone(),
                            });
                            self.admin.emit(JarvisStateChange::SessionsUpdated);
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
                    },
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
// Extension registration
// ============================================================================

pub struct JarvisAdminExtension {
    admin: Arc<JarvisAdminContext>,
}

impl JarvisAdminExtension {
    pub fn new(admin: Arc<JarvisAdminContext>) -> Self {
        Self { admin }
    }
}

impl Extension for JarvisAdminExtension {
    fn id(&self) -> &str {
        "jarvis.extension.admin_tools"
    }

    fn name(&self) -> &str {
        "Jarvis Built-in Admin Tools"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_hook(Arc::new(JarvisAdminToolGateHook));
        ctx.register_tool(Arc::new(JarvisSettingsTool {
            admin: self.admin.clone(),
        }));
        ctx.register_tool(Arc::new(JarvisSpacesTool {
            admin: self.admin.clone(),
        }));
        ctx.register_tool(Arc::new(JarvisProvidersTool {
            admin: self.admin.clone(),
        }));
        ctx.register_tool(Arc::new(JarvisModelsTool {
            admin: self.admin.clone(),
        }));
        ctx.register_tool(Arc::new(JarvisProjectsTool {
            admin: self.admin.clone(),
        }));
        ctx.register_tool(Arc::new(JarvisBotsTool {
            admin: self.admin.clone(),
        }));
        ctx.register_tool(Arc::new(JarvisSessionsTool {
            admin: self.admin.clone(),
        }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jarvis_core::{ExtensionHost, ProviderRegistry, QuestionBroker, ToolRegistry};
    use jarvis_providers::{AnthropicConfig, OpenAiConfig, VertexConfig};
    use tokio_util::sync::CancellationToken;

    fn make_test_ctx(tag: &str) -> (PathBuf, Arc<JarvisAdminContext>, Arc<ExtensionHost>) {
        let dir = std::env::temp_dir().join(format!(
            "jarvis-admin-tools-{}-{}",
            tag,
            jarvis_core::new_id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = SessionStore::open(&dir).expect("open store");
        let vertex = Arc::new(VertexProvider::new(VertexConfig::default()));
        let openai = Arc::new(OpenAiCompatibleProvider::new(OpenAiConfig::default()));
        let anthropic = Arc::new(AnthropicProvider::new(AnthropicConfig::default()));
        let (tx, _) = broadcast::channel(32);
        let admin = JarvisAdminContext::new(
            store,
            dir.clone(),
            vertex.clone(),
            openai.clone(),
            anthropic.clone(),
            tx,
        );
        let tools = ToolRegistry::new();
        let providers = ProviderRegistry::new();
        let host = ExtensionHost::new(tools, providers);
        host.register_extension(Arc::new(JarvisAdminExtension::new(admin.clone())))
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
                .all(|t| !t.name.starts_with("jarvis_"))
        );

        let mut req_jarvis = ModelRequest {
            model: "m".to_string(),
            system_prompt: None,
            messages: vec![],
            tools: host.tools.definitions(),
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            provider_options: Default::default(),
        };
        hook.before_model_request(BUILTIN_JARVIS_SESSION_ID, &mut req_jarvis)
            .await
            .unwrap();
        assert!(req_jarvis.tools.len() >= 7);

        let mut call = ToolCall {
            id: "c1".to_string(),
            name: "jarvis_spaces".to_string(),
            arguments: json!({"action": "list"}),
            provider_meta: Default::default(),
        };
        let blocked = hook
            .before_tool_call("regular-session", &mut call)
            .await
            .unwrap();
        assert!(matches!(blocked, HookAction::Block(_)));

        let allowed = hook
            .before_tool_call(BUILTIN_JARVIS_SESSION_ID, &mut call)
            .await
            .unwrap();
        assert_eq!(allowed, HookAction::Continue);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn admin_tools_manage_spaces_models_bots_and_sessions() {
        let (dir, admin, host) = make_test_ctx("crud");
        let tctx = dummy_tool_ctx(BUILTIN_JARVIS_SESSION_ID);

        // Create a space
        let spaces_tool = host.tools.get("jarvis_spaces").unwrap();
        let res = spaces_tool
            .execute(
                &ToolCall {
                    id: "1".into(),
                    name: "jarvis_spaces".into(),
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

        // Rename the space
        let res = spaces_tool
            .execute(
                &ToolCall {
                    id: "1b".into(),
                    name: "jarvis_spaces".into(),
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
        let models_tool = host.tools.get("jarvis_models").unwrap();
        let res = models_tool
            .execute(
                &ToolCall {
                    id: "2".into(),
                    name: "jarvis_models".into(),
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
                .openai_provider
                .current_config()
                .models
                .contains(&"gpt-4.1".to_string())
        );

        // New space automatically has its one-and-only Space Manager Bot;
        // creating a second bot is rejected, while updating the existing space bot succeeds.
        assert_eq!(admin.store.list_bots_in_space(&space_id).unwrap().len(), 1);
        let space_bot = admin.store.get_space_bot(&space_id).unwrap().unwrap();
        let bots_tool = host.tools.get("jarvis_bots").unwrap();
        let res = bots_tool
            .execute(
                &ToolCall {
                    id: "3".into(),
                    name: "jarvis_bots".into(),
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
                    name: "jarvis_bots".into(),
                    arguments: json!({
                        "action": "update",
                        "bot_id": space_bot.id,
                        "name": "R&D Manager",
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
            "R&D Manager"
        );

        // Create a session in the new space
        let sessions_tool = host.tools.get("jarvis_sessions").unwrap();
        let res = sessions_tool
            .execute(
                &ToolCall {
                    id: "4".into(),
                    name: "jarvis_sessions".into(),
                    arguments: json!({
                        "action": "create",
                        "space_id": space_id,
                        "title": "Architecture Exploration"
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
        let settings_tool = host.tools.get("jarvis_settings").unwrap();
        let res = settings_tool
            .execute(
                &ToolCall {
                    id: "5".into(),
                    name: "jarvis_settings".into(),
                    arguments: json!({"action": "update", "theme": "light", "thinking_level": "high"}),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error);
        let reloaded = AppSettings::load(&dir);
        assert_eq!(reloaded.theme, "light");
        assert_eq!(reloaded.thinking_level, ThinkingLevel::High);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn jarvis_sessions_archive_and_delete_emit_cancel_session_and_drain_pending() {
        let (dir, admin, host) = make_test_ctx("cancel_session");
        let mut rx = admin.changes_tx.subscribe();
        let tctx = dummy_tool_ctx(BUILTIN_JARVIS_SESSION_ID);
        let sessions_tool = host.tools.get("jarvis_sessions").unwrap();

        let s_archive = admin
            .store
            .create_session_in_space(
                DEFAULT_SPACE_ID,
                None,
                Some("To Archive".into()),
                "openai",
                "gpt-4.1",
                dir.clone(),
            )
            .unwrap();
        admin
            .store
            .enqueue_pending_message(
                &s_archive.id,
                &jarvis_core::Message::new(
                    jarvis_core::Role::User,
                    vec![jarvis_core::ContentBlock::Text {
                        text: "queued before archive".into(),
                    }],
                ),
            )
            .unwrap();

        let res = sessions_tool
            .execute(
                &ToolCall {
                    id: "arch".into(),
                    name: "jarvis_sessions".into(),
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
            if matches!(ev, JarvisStateChange::CancelSession { ref session_id } if session_id == &s_archive.id)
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
                DEFAULT_SPACE_ID,
                None,
                Some("To Delete".into()),
                "openai",
                "gpt-4.1",
                dir.clone(),
            )
            .unwrap();
        admin
            .store
            .enqueue_pending_message(
                &s_delete.id,
                &jarvis_core::Message::new(
                    jarvis_core::Role::User,
                    vec![jarvis_core::ContentBlock::Text {
                        text: "queued before delete".into(),
                    }],
                ),
            )
            .unwrap();

        let res = sessions_tool
            .execute(
                &ToolCall {
                    id: "del".into(),
                    name: "jarvis_sessions".into(),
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
            if matches!(ev, JarvisStateChange::CancelSession { ref session_id } if session_id == &s_delete.id)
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
    async fn jarvis_sessions_and_bots_runtime_id_round_trips() {
        let (dir, admin, host) = make_test_ctx("runtime_id");
        let sessions_tool = host.tools.get("jarvis_sessions").unwrap();
        let bots_tool = host.tools.get("jarvis_bots").unwrap();
        let tctx = dummy_tool_ctx(BUILTIN_JARVIS_SESSION_ID);

        // 1. jarvis_sessions create without runtime_id -> "native"
        let res_def = sessions_tool
            .execute(
                &ToolCall {
                    id: "s1".into(),
                    name: "jarvis_sessions".into(),
                    arguments: json!({"action": "create", "title": "Default Session"}),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res_def.is_error, "{}", res_def.text_summary());
        let v_def: Value = serde_json::from_str(&res_def.text_summary()).unwrap();
        assert_eq!(v_def["session"]["runtime_id"], "native");

        // 2. jarvis_sessions create with explicit runtime_id
        let res_ext = sessions_tool
            .execute(
                &ToolCall {
                    id: "s2".into(),
                    name: "jarvis_sessions".into(),
                    arguments: json!({
                        "action": "create",
                        "title": "Claude Session",
                        "runtime_id": "claude-code"
                    }),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res_ext.is_error, "{}", res_ext.text_summary());
        let v_ext: Value = serde_json::from_str(&res_ext.text_summary()).unwrap();
        let ext_sid = v_ext["session"]["id"].as_str().unwrap().to_string();
        assert_eq!(v_ext["session"]["runtime_id"], "claude-code");

        // 3. jarvis_sessions get returns runtime_id
        let res_get = sessions_tool
            .execute(
                &ToolCall {
                    id: "s3".into(),
                    name: "jarvis_sessions".into(),
                    arguments: json!({"action": "get", "session_id": ext_sid}),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res_get.is_error, "{}", res_get.text_summary());
        let v_get: Value = serde_json::from_str(&res_get.text_summary()).unwrap();
        assert_eq!(v_get["session"]["runtime_id"], "claude-code");

        // 4. jarvis_sessions list returns runtime_id
        let res_list = sessions_tool
            .execute(
                &ToolCall {
                    id: "s4".into(),
                    name: "jarvis_sessions".into(),
                    arguments: json!({"action": "list"}),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res_list.is_error, "{}", res_list.text_summary());
        let v_list: Value = serde_json::from_str(&res_list.text_summary()).unwrap();
        let found = v_list["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"].as_str() == Some(ext_sid.as_str()))
            .expect("session should appear in list");
        assert_eq!(found["runtime_id"], "claude-code");

        // 5. jarvis_bots create + update + list round-trip runtime_id
        let bot_space = admin.store.create_space("Bot RT Space").unwrap();
        let res_bot = bots_tool
            .execute(
                &ToolCall {
                    id: "b1".into(),
                    name: "jarvis_bots".into(),
                    arguments: json!({
                        "action": "create",
                        "space_id": bot_space.id,
                        "name": "Ext Bot",
                        "runtime_id": "claude-code"
                    }),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res_bot.is_error, "{}", res_bot.text_summary());
        let v_bot: Value = serde_json::from_str(&res_bot.text_summary()).unwrap();
        let bot_id = v_bot["bot"]["id"].as_str().unwrap().to_string();
        assert_eq!(v_bot["bot"]["runtime_id"], "claude-code");

        let res_bot_upd = bots_tool
            .execute(
                &ToolCall {
                    id: "b2".into(),
                    name: "jarvis_bots".into(),
                    arguments: json!({
                        "action": "update",
                        "bot_id": bot_id,
                        "runtime_id": "native"
                    }),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!res_bot_upd.is_error, "{}", res_bot_upd.text_summary());
        let v_bot_upd: Value = serde_json::from_str(&res_bot_upd.text_summary()).unwrap();
        assert_eq!(v_bot_upd["bot"]["runtime_id"], "native");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
