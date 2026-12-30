use crate::convert::{
    from_api_agent_target, from_api_classifier_config, from_api_external_agents_config,
    from_api_notifications_config, from_api_permission_mode, from_api_thinking_level,
    from_api_title_model_config, to_api_mcp_snapshot, to_api_model_info, to_api_plugin_info,
    to_api_runtime_probe_info, to_api_settings,
};
use crate::error::{ApiResult, ServerError};
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::{Path, State};
use horsie_api::common::OkResponse;
use horsie_api::settings::{
    AgyAuthStatus, ClaudeCodeAuthStatus, InstallPluginRequest, InstallPluginResponse,
    McpServerListResponse, PluginListResponse, ProbeExternalAgentsResponse, ProviderInfo,
    ProviderListResponse, SetPluginEnabledRequest, Settings, StartAgySignInResponse,
    StartClaudeCodeSignInResponse, SubmitAgySignInCodeRequest, SubmitClaudeCodeSignInCodeRequest,
    UpdateSettingsRequest,
};
use horsie_extensions::{
    MAX_FLEET_MAINTAINER_INSTRUCTIONS_BYTES, RootBotAutonomy, SessionStore, check_agy_auth_status,
    claude_code_token_status, delete_claude_code_token, discover_plugins_from_store,
    install_plugin_from_source_to_store, logout_agy, mcp_bot_scope_id, mcp_space_scope_id,
    resolve_cli_binary, set_plugin_enabled_in_store,
};
use std::sync::Arc;

pub async fn get_settings(State(state): State<Arc<ServerState>>) -> ApiResult<Json<Settings>> {
    Ok(Json(state.settings.read(to_api_settings)))
}

pub async fn update_settings(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<UpdateSettingsRequest>,
) -> ApiResult<Json<Settings>> {
    if let Some(ref fleet_md) = req.fleet_maintainer_instructions_md {
        if fleet_md.len() > MAX_FLEET_MAINTAINER_INSTRUCTIONS_BYTES {
            return Err(ServerError::bad_request(format!(
                "fleet_maintainer_instructions_md exceeds maximum size of {MAX_FLEET_MAINTAINER_INSTRUCTIONS_BYTES} bytes (got {} bytes)",
                fleet_md.len()
            )));
        }
    }
    let root_bot_autonomy = match req.root_bot_autonomy.as_deref() {
        Some(raw) => match RootBotAutonomy::parse_strict(raw) {
            Some(mode) => Some(mode),
            None => {
                return Err(ServerError::bad_request(format!(
                    "invalid root_bot_autonomy '{raw}': must be 'confirm' or 'full'"
                )));
            }
        },
        None => None,
    };
    let updated = state
        .settings
        .update(|guard| {
            if let Some(theme) = req.theme {
                guard.theme = theme;
            }
            if let Some(thinking) = req.thinking_level {
                guard.thinking_level = from_api_thinking_level(thinking);
            }
            if let Some(mode) = req.permission_mode {
                guard.permission_mode = from_api_permission_mode(mode);
            }
            if let Some(classifier) = req.classifier {
                guard.classifier = from_api_classifier_config(&classifier);
            }
            if let Some(title_model) = req.title_model {
                guard.title_model = from_api_title_model_config(&title_model);
            }
            if req.clear_default_target.unwrap_or(false) {
                guard.default_target = None;
            } else if let Some(default_target) = req.default_target {
                guard.default_target = Some(from_api_agent_target(&default_target));
            }
            if let Some(external_agents) = req.external_agents {
                guard.external_agents =
                    from_api_external_agents_config(&external_agents, &guard.external_agents);
            }
            if let Some(last_space_id) = req.last_space_id {
                guard.last_space_id = Some(last_space_id);
            }
            if let Some(days) = req.archive_retention_days {
                guard.archive_retention_days = days;
            }
            if let Some(max_sub) = req.max_subagents_per_session {
                guard.max_subagents_per_session = max_sub as usize;
            }
            if let Some(notifications) = req.notifications {
                guard.notifications =
                    from_api_notifications_config(&notifications, &guard.notifications);
            }
            if let Some(fleet_md) = req.fleet_maintainer_instructions_md {
                guard.fleet_maintainer_instructions_md = fleet_md;
            }
            if let Some(autonomy) = root_bot_autonomy {
                guard.root_bot_autonomy = autonomy;
            }
        })
        .map_err(|e| ServerError::internal(format!("failed to save settings: {e}")))?;
    Ok(Json(to_api_settings(&updated)))
}

pub async fn list_providers(
    State(state): State<Arc<ServerState>>,
) -> ApiResult<Json<ProviderListResponse>> {
    let providers = state
        .providers
        .list()
        .into_iter()
        .map(|p| {
            let models = p.models().iter().map(to_api_model_info).collect();
            ProviderInfo::new(p.id().to_string(), p.name().to_string(), models)
        })
        .collect();
    Ok(Json(ProviderListResponse::new(providers)))
}

pub async fn probe_external_agents(
    State(state): State<Arc<ServerState>>,
) -> ApiResult<Json<ProbeExternalAgentsResponse>> {
    let probes = state
        .runtimes
        .probe_all()
        .await
        .into_iter()
        .filter(|p| p.runtime_id != horsie_core::RUNTIME_NATIVE)
        .map(|p| to_api_runtime_probe_info(&p))
        .collect();
    Ok(Json(ProbeExternalAgentsResponse::new(probes)))
}

fn claude_code_auth_status(state: &ServerState) -> ClaudeCodeAuthStatus {
    let status = claude_code_token_status(&state.data_dir);
    ClaudeCodeAuthStatus::new(
        status.configured,
        status.saved_at.map(|t| t.to_rfc3339()),
        state.claude_code_sign_in.active_sign_in_id(),
    )
}

pub async fn get_claude_code_auth(
    State(state): State<Arc<ServerState>>,
) -> ApiResult<Json<ClaudeCodeAuthStatus>> {
    Ok(Json(claude_code_auth_status(&state)))
}

pub async fn sign_out_claude_code(
    State(state): State<Arc<ServerState>>,
) -> ApiResult<Json<ClaudeCodeAuthStatus>> {
    let removed = delete_claude_code_token(&state.data_dir)
        .map_err(|e| ServerError::internal(format!("failed to remove Claude Code token: {e}")))?;
    if removed {
        state.emit_settings_updated();
    }
    Ok(Json(claude_code_auth_status(&state)))
}

pub async fn start_claude_code_sign_in(
    State(state): State<Arc<ServerState>>,
) -> ApiResult<Json<StartClaudeCodeSignInResponse>> {
    let configured = state
        .settings
        .read(|s| s.external_agents.claude_code.binary_path.clone());
    let binary = resolve_cli_binary(&configured, "claude").ok_or_else(|| {
        ServerError::bad_request(
            "Claude Code CLI not found; install it or set its path in Settings → External Agents",
        )
    })?;
    let started = state.claude_code_sign_in.start(&binary).await?;
    state.emit_settings_updated();
    Ok(Json(StartClaudeCodeSignInResponse::new(
        started.id,
        started.url,
        started.expires_at.to_rfc3339(),
    )))
}

pub async fn submit_claude_code_sign_in_code(
    State(state): State<Arc<ServerState>>,
    Path(sign_in_id): Path<String>,
    Json(req): Json<SubmitClaudeCodeSignInCodeRequest>,
) -> ApiResult<Json<ClaudeCodeAuthStatus>> {
    let result = state
        .claude_code_sign_in
        .submit_code(&sign_in_id, &req.code)
        .await;
    // The attempt has ended either way, so clients refresh.
    state.emit_settings_updated();
    result?;
    Ok(Json(claude_code_auth_status(&state)))
}

pub async fn cancel_claude_code_sign_in(
    State(state): State<Arc<ServerState>>,
    Path(sign_in_id): Path<String>,
) -> ApiResult<Json<OkResponse>> {
    state.claude_code_sign_in.cancel(&sign_in_id).await?;
    state.emit_settings_updated();
    Ok(Json(OkResponse::new(true)))
}

async fn agy_auth_status(state: &ServerState) -> AgyAuthStatus {
    let configured = state
        .settings
        .read(|s| s.external_agents.agy.binary_path.clone());
    let signed_in = match resolve_cli_binary(&configured, "agy") {
        Some(binary) => check_agy_auth_status(&binary).await,
        None => false,
    };
    AgyAuthStatus::new(signed_in, state.agy_sign_in.active_sign_in_id())
}

pub async fn get_agy_auth(State(state): State<Arc<ServerState>>) -> ApiResult<Json<AgyAuthStatus>> {
    Ok(Json(agy_auth_status(&state).await))
}

pub async fn sign_out_agy(State(state): State<Arc<ServerState>>) -> ApiResult<Json<AgyAuthStatus>> {
    state.agy_sign_in.cancel_active().await;
    let configured = state
        .settings
        .read(|s| s.external_agents.agy.binary_path.clone());
    if let Some(binary) = resolve_cli_binary(&configured, "agy") {
        logout_agy(&binary).await?;
    }
    state.emit_settings_updated();
    Ok(Json(agy_auth_status(&state).await))
}

pub async fn start_agy_sign_in(
    State(state): State<Arc<ServerState>>,
) -> ApiResult<Json<StartAgySignInResponse>> {
    let configured = state
        .settings
        .read(|s| s.external_agents.agy.binary_path.clone());
    let binary = resolve_cli_binary(&configured, "agy").ok_or_else(|| {
        ServerError::bad_request(
            "Antigravity CLI ('agy') not found; install it or set its path in Settings → External Agents",
        )
    })?;
    let started = state.agy_sign_in.start(&binary).await?;
    state.emit_settings_updated();
    Ok(Json(StartAgySignInResponse::new(
        started.id,
        started.url,
        started.expires_at.to_rfc3339(),
    )))
}

pub async fn submit_agy_sign_in_code(
    State(state): State<Arc<ServerState>>,
    Path(sign_in_id): Path<String>,
    Json(req): Json<SubmitAgySignInCodeRequest>,
) -> ApiResult<Json<AgyAuthStatus>> {
    let result = state.agy_sign_in.submit_code(&sign_in_id, &req.code).await;
    state.emit_settings_updated();
    result?;
    Ok(Json(agy_auth_status(&state).await))
}

pub async fn cancel_agy_sign_in(
    State(state): State<Arc<ServerState>>,
    Path(sign_in_id): Path<String>,
) -> ApiResult<Json<OkResponse>> {
    state.agy_sign_in.cancel(&sign_in_id).await?;
    state.emit_settings_updated();
    Ok(Json(OkResponse::new(true)))
}

pub async fn list_space_plugins(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
) -> ApiResult<Json<PluginListResponse>> {
    if state.store.get_space(&space_id)?.is_none() {
        return Err(ServerError::not_found(format!(
            "space not found: {space_id}"
        )));
    }
    let profile_id = SessionStore::space_profile_id(&space_id);
    let dir = state.store.space_plugins_dir(&space_id);
    let plugins = discover_plugins_from_store(&state.store, &profile_id, false, &dir)
        .iter()
        .map(to_api_plugin_info)
        .collect();
    Ok(Json(PluginListResponse::new(plugins)))
}

pub async fn set_space_plugin_enabled(
    State(state): State<Arc<ServerState>>,
    Path((space_id, plugin_id)): Path<(String, String)>,
    Json(req): Json<SetPluginEnabledRequest>,
) -> ApiResult<Json<PluginListResponse>> {
    if state.store.get_space(&space_id)?.is_none() {
        return Err(ServerError::not_found(format!(
            "space not found: {space_id}"
        )));
    }
    let profile_id = SessionStore::space_profile_id(&space_id);
    let dir = state.store.space_plugins_dir(&space_id);
    set_plugin_enabled_in_store(&state.store, &profile_id, &plugin_id, req.enabled)
        .map_err(|e| ServerError::internal(format!("failed to update plugin state: {e}")))?;
    let plugins = discover_plugins_from_store(&state.store, &profile_id, false, &dir)
        .iter()
        .map(to_api_plugin_info)
        .collect();
    state.emit_spaces_updated(Some(space_id));
    Ok(Json(PluginListResponse::new(plugins)))
}

pub async fn list_space_mcp(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
) -> ApiResult<Json<McpServerListResponse>> {
    if state.store.get_space(&space_id)?.is_none() {
        return Err(ServerError::not_found(format!(
            "space not found: {space_id}"
        )));
    }
    let scope_id = mcp_space_scope_id(&space_id);
    let dir = state.store.space_plugins_dir(&space_id);
    let snapshots = state.mcp_manager.scope_snapshots(&scope_id, &dir).await;
    Ok(Json(McpServerListResponse::new(
        snapshots.iter().map(to_api_mcp_snapshot).collect(),
    )))
}

pub async fn reload_space_mcp(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
) -> ApiResult<Json<McpServerListResponse>> {
    if state.store.get_space(&space_id)?.is_none() {
        return Err(ServerError::not_found(format!(
            "space not found: {space_id}"
        )));
    }
    let scope_id = mcp_space_scope_id(&space_id);
    let dir = state.store.space_plugins_dir(&space_id);
    let snapshots = state.mcp_manager.reload_scope(&scope_id, &dir).await;
    state.emit_spaces_updated(Some(space_id));
    Ok(Json(McpServerListResponse::new(
        snapshots.iter().map(to_api_mcp_snapshot).collect(),
    )))
}

pub async fn list_bot_plugins(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
) -> ApiResult<Json<PluginListResponse>> {
    if state.store.get_bot(&bot_id)?.is_none() {
        return Err(ServerError::not_found(format!("bot not found: {bot_id}")));
    }
    let profile_id = SessionStore::bot_profile_id(&bot_id);
    let dir = state.store.bot_plugins_dir(&bot_id);
    let plugins = discover_plugins_from_store(&state.store, &profile_id, true, &dir)
        .iter()
        .map(to_api_plugin_info)
        .collect();
    Ok(Json(PluginListResponse::new(plugins)))
}

pub async fn set_bot_plugin_enabled(
    State(state): State<Arc<ServerState>>,
    Path((bot_id, plugin_id)): Path<(String, String)>,
    Json(req): Json<SetPluginEnabledRequest>,
) -> ApiResult<Json<PluginListResponse>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    let profile_id = SessionStore::bot_profile_id(&bot_id);
    let dir = state.store.bot_plugins_dir(&bot_id);
    set_plugin_enabled_in_store(&state.store, &profile_id, &plugin_id, req.enabled)
        .map_err(|e| ServerError::internal(format!("failed to update plugin state: {e}")))?;
    let plugins = discover_plugins_from_store(&state.store, &profile_id, true, &dir)
        .iter()
        .map(to_api_plugin_info)
        .collect();
    state.emit_bots_updated(Some(bot.space_id), Some(bot_id));
    Ok(Json(PluginListResponse::new(plugins)))
}

pub async fn list_bot_mcp(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
) -> ApiResult<Json<McpServerListResponse>> {
    if state.store.get_bot(&bot_id)?.is_none() {
        return Err(ServerError::not_found(format!("bot not found: {bot_id}")));
    }
    let scope_id = mcp_bot_scope_id(&bot_id);
    let dir = state.store.bot_plugins_dir(&bot_id);
    let snapshots = state.mcp_manager.scope_snapshots(&scope_id, &dir).await;
    Ok(Json(McpServerListResponse::new(
        snapshots.iter().map(to_api_mcp_snapshot).collect(),
    )))
}

pub async fn reload_bot_mcp(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
) -> ApiResult<Json<McpServerListResponse>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    let scope_id = mcp_bot_scope_id(&bot_id);
    let dir = state.store.bot_plugins_dir(&bot_id);
    let snapshots = state.mcp_manager.reload_scope(&scope_id, &dir).await;
    state.emit_bots_updated(Some(bot.space_id), Some(bot_id));
    Ok(Json(McpServerListResponse::new(
        snapshots.iter().map(to_api_mcp_snapshot).collect(),
    )))
}

pub async fn install_space_plugin(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
    Json(req): Json<InstallPluginRequest>,
) -> ApiResult<Json<InstallPluginResponse>> {
    if state.store.get_space(&space_id)?.is_none() {
        return Err(ServerError::not_found(format!(
            "space not found: {space_id}"
        )));
    }
    let profile_id = SessionStore::space_profile_id(&space_id);
    let dir = state.store.space_plugins_dir(&space_id);
    let installed_name = install_plugin_from_source_to_store(&state.store, &profile_id, &req.source)
        .map_err(|e| ServerError::bad_request(format!("failed to install plugin: {e}")))?;
    let plugins = discover_plugins_from_store(&state.store, &profile_id, false, &dir)
        .iter()
        .map(to_api_plugin_info)
        .collect();
    state.emit_spaces_updated(Some(space_id));
    Ok(Json(InstallPluginResponse::new(installed_name, plugins)))
}

pub async fn install_bot_plugin(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
    Json(req): Json<InstallPluginRequest>,
) -> ApiResult<Json<InstallPluginResponse>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    let profile_id = SessionStore::bot_profile_id(&bot_id);
    let dir = state.store.bot_plugins_dir(&bot_id);
    let installed_name = install_plugin_from_source_to_store(&state.store, &profile_id, &req.source)
        .map_err(|e| ServerError::bad_request(format!("failed to install plugin: {e}")))?;
    let plugins = discover_plugins_from_store(&state.store, &profile_id, true, &dir)
        .iter()
        .map(to_api_plugin_info)
        .collect();
    state.emit_bot_updated(&bot);
    Ok(Json(InstallPluginResponse::new(installed_name, plugins)))
}
