use crate::convert::{
    from_api_agent_target, from_api_thinking_level, to_api_model_info, to_api_session_with_status,
    to_api_settings, to_api_space, to_api_stats,
};
use crate::error::{ApiResult, ServerError};
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use horsie_api::common::{MemoryFilesResponse, OkResponse};
use horsie_api::settings::ProviderInfo;
use horsie_api::spaces::{
    CreateSpaceRequest, Space, SpaceIssueNumbers, SpaceListResponse, SpacePermissions,
    SpaceViewResponse, StatsSummary, UpdateSpacePermissionsRequest, UpdateSpaceRequest,
};
use horsie_core::{IssueStatus, MetricsQuery, MetricsTimeRange, normalize_space_tags};
use horsie_extensions::{SessionStore, normalize_memory_path};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Deserialize, Default)]
pub struct SpaceViewQueryParams {
    #[serde(default)]
    pub include_archived: bool,
}

#[derive(Debug, Deserialize, Default)]
pub struct StatsQueryParams {
    pub range: Option<String>,
    pub space_id: Option<String>,
}

fn parse_time_range(raw: Option<&str>) -> MetricsTimeRange {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("24h" | "1d" | "day" | "today") => MetricsTimeRange::Last24h,
        Some("7d" | "week") => MetricsTimeRange::Last7d,
        Some("30d" | "month") => MetricsTimeRange::Last30d,
        _ => MetricsTimeRange::All,
    }
}

pub async fn list_spaces(
    State(state): State<Arc<ServerState>>,
) -> ApiResult<Json<SpaceListResponse>> {
    let spaces = state.store.list_spaces()?;
    Ok(Json(SpaceListResponse::new(
        spaces.iter().map(to_api_space).collect(),
    )))
}

pub async fn get_space(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
) -> ApiResult<Json<Space>> {
    let space = state
        .store
        .get_space(&space_id)?
        .ok_or_else(|| ServerError::not_found(format!("space not found: {space_id}")))?;
    Ok(Json(to_api_space(&space)))
}

pub async fn create_space(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<CreateSpaceRequest>,
) -> ApiResult<(StatusCode, Json<Space>)> {
    let name = req.name.trim();
    if name.is_empty() {
        return Err(ServerError::bad_request("space name cannot be empty"));
    }
    let normalized_tags = match req.tags.as_deref() {
        Some(raw) => Some(normalize_space_tags(raw).map_err(ServerError::bad_request)?),
        None => None,
    };
    let mut created = state.store.create_space(name)?;
    if let Some(tags) = normalized_tags {
        created = state.store.set_space_tags(&created.id, &tags)?;
    }
    state.emit_spaces_updated(Some(created.id.clone()));
    Ok((StatusCode::CREATED, Json(to_api_space(&created))))
}

pub async fn update_space(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
    Json(req): Json<UpdateSpaceRequest>,
) -> ApiResult<Json<Space>> {
    let mut current = state
        .store
        .get_space(&space_id)?
        .ok_or_else(|| ServerError::not_found(format!("space not found: {space_id}")))?;

    if let Some(ref new_name) = req.name
        && new_name.trim().is_empty()
    {
        return Err(ServerError::bad_request("space name cannot be empty"));
    }
    let normalized_tags = match req.tags.as_deref() {
        Some(raw) => Some(normalize_space_tags(raw).map_err(ServerError::bad_request)?),
        None => None,
    };

    if let Some(ref new_name) = req.name {
        current = state.store.rename_space(&space_id, new_name.trim())?;
    }

    let clear_target = req.clear_default_target.unwrap_or(false);
    let clear_thinking = req.clear_default_thinking.unwrap_or(false);
    if req.default_target.is_some()
        || req.default_thinking_level.is_some()
        || clear_target
        || clear_thinking
    {
        let target = if clear_target {
            None
        } else {
            req.default_target
                .as_ref()
                .map(from_api_agent_target)
                .or(current.default_target)
        };
        let thinking = if clear_thinking {
            None
        } else {
            req.default_thinking_level
                .map(from_api_thinking_level)
                .or(current.default_thinking_level)
        };
        state
            .store
            .update_space_defaults(&space_id, target.as_ref(), thinking)?;
        current = state
            .store
            .get_space(&space_id)?
            .ok_or_else(|| ServerError::not_found(format!("space not found: {space_id}")))?;
    }

    if let Some(tags) = normalized_tags {
        current = state.store.set_space_tags(&space_id, &tags)?;
    }

    state.emit_spaces_updated(Some(space_id));
    Ok(Json(to_api_space(&current)))
}

pub async fn delete_space(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
) -> ApiResult<Json<OkResponse>> {
    state.cancel_space_sessions_and_wait(&space_id).await;
    // Remove the space's MCP secrets first so keyring items don't outlive it (#HorsieDev/262).
    if let Some(secrets) = state.mcp_manager.secrets() {
        let sid = space_id.clone();
        let purged = tokio::task::spawn_blocking(move || secrets.purge_space(&sid)).await;
        if !matches!(purged, Ok(Ok(()))) {
            tracing::warn!(space_id = %space_id, "failed to purge space MCP secrets");
        }
    }
    state.store.delete_space(&space_id)?;
    state.emit_spaces_updated(Some(space_id));
    Ok(Json(OkResponse::new(true)))
}

pub async fn get_space_permissions(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
) -> ApiResult<Json<SpacePermissions>> {
    let space = state
        .store
        .get_space(&space_id)?
        .ok_or_else(|| ServerError::not_found(format!("space not found: {space_id}")))?;
    Ok(Json(SpacePermissions::new(
        space.id,
        space.computer_control_enabled,
        space.computer_control_allowed_apps,
    )))
}

pub async fn update_space_permissions(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
    Json(req): Json<UpdateSpacePermissionsRequest>,
) -> ApiResult<Json<SpacePermissions>> {
    let mut space = state
        .store
        .get_space(&space_id)?
        .ok_or_else(|| ServerError::not_found(format!("space not found: {space_id}")))?;

    // Computer control is a tool the macOS desktop app registers on its embedded server; where
    // it isn't registered (Linux, Windows, a standalone server), it can't be turned on
    // (#HorsieDev/213), matching `/health`'s `computerControl`. Re-sending the current value
    // (clients save the whole form) is still accepted, and turning it off always is.
    if req.computer_control_enabled == Some(true)
        && !space.computer_control_enabled
        && !state.computer_control_available()
    {
        return Err(ServerError::bad_request(
            "computer control is not available on this server",
        ));
    }
    if let Some(enabled) = req.computer_control_enabled {
        space = state
            .store
            .set_space_computer_control(&space_id, enabled)?;
    }
    if let Some(allowed_apps) = req.computer_control_allowed_apps {
        space = state
            .store
            .set_space_computer_control_allowed_apps(&space_id, allowed_apps)?;
    }

    state.emit_spaces_updated(Some(space_id));
    Ok(Json(SpacePermissions::new(
        space.id,
        space.computer_control_enabled,
        space.computer_control_allowed_apps,
    )))
}

pub async fn get_global_stats(
    State(state): State<Arc<ServerState>>,
    Query(params): Query<StatsQueryParams>,
) -> ApiResult<Json<StatsSummary>> {
    let query = MetricsQuery::new(parse_time_range(params.range.as_deref()), params.space_id);
    let summary = state.metrics.query_summary(&query)?;
    Ok(Json(to_api_stats(&summary)))
}

pub async fn get_space_stats(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
    Query(params): Query<StatsQueryParams>,
) -> ApiResult<Json<StatsSummary>> {
    let query = MetricsQuery::new(parse_time_range(params.range.as_deref()), Some(space_id));
    let summary = state.metrics.query_summary(&query)?;
    Ok(Json(to_api_stats(&summary)))
}

/// Composite single-round-trip snapshot for showing a space (`GET /api/v1/spaces/{space_id}/view`).
pub async fn get_space_view(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
    Query(params): Query<SpaceViewQueryParams>,
) -> ApiResult<Json<SpaceViewResponse>> {
    let spaces = state.store.list_spaces()?;
    // An unknown space falls back to the first user space (the root space is listed first, but
    // is only shown when asked for), then to the root space.
    let active_space_id = if spaces.iter().any(|s| s.id == space_id) {
        space_id
    } else if let Some(first) = spaces.iter().find(|s| !s.is_root()).or(spaces.first()) {
        first.id.clone()
    } else {
        return Err(ServerError::not_found(format!(
            "space not found: {space_id}"
        )));
    };

    let mut sessions = state.store.list_sessions_in_space(&active_space_id)?;
    if params.include_archived {
        let archived = state.store.list_archived_sessions()?;
        for s in archived {
            if s.space_id == active_space_id {
                sessions.push(s);
            }
        }
    }
    let api_sessions = sessions
        .iter()
        .map(|s| {
            let status = state.session_status(&s.id, s.updated_at);
            to_api_session_with_status(s, &status)
        })
        .collect();

    let default_thinking = state.settings.read(|s| s.thinking_level);
    let _ = state.store.ensure_space_bot(&active_space_id, default_thinking);

    let bots = state.store.list_bots_in_space(&active_space_id)?;
    let api_bots = bots.iter().map(|b| state.build_bot_summary(b)).collect();

    let issues = state.store.list_issues_in_space(&active_space_id)?;
    let open_issue_count = issues
        .iter()
        .filter(|i| i.status != IssueStatus::Done)
        .count() as u64;

    let api_settings = state.settings.read(to_api_settings);

    let api_providers = state
        .providers
        .list()
        .into_iter()
        .map(|p| {
            let models = p.models().iter().map(to_api_model_info).collect();
            ProviderInfo::new(p.id().to_string(), p.name().to_string(), models)
        })
        .collect();

    let raw_space_issue_numbers = state
        .store
        .list_all_space_issue_numbers()
        .unwrap_or_default();
    let space_issue_numbers = raw_space_issue_numbers
        .into_iter()
        .map(|(space_name, nums)| {
            let sid = spaces
                .iter()
                .find(|s| s.name == space_name)
                .map(|s| s.id.clone())
                .unwrap_or_default();
            let mut sorted: Vec<i64> = nums.into_iter().collect();
            sorted.sort_unstable();
            SpaceIssueNumbers::new(sid, space_name, sorted)
        })
        .collect();

    let root_bot = state
        .store
        .ensure_builtin_ti_bot(default_thinking)
        .ok()
        .map(|b| state.build_bot_summary(&b));

    let space_memory_dir = state
        .store
        .space_memory_dir(&active_space_id)
        .to_string_lossy()
        .into_owned();
    let space_plugins_dir = state
        .store
        .space_plugins_dir(&active_space_id)
        .to_string_lossy()
        .into_owned();

    Ok(Json(SpaceViewResponse::new(
        spaces.iter().map(to_api_space).collect(),
        active_space_id,
        api_sessions,
        api_bots,
        open_issue_count,
        api_settings,
        api_providers,
        space_issue_numbers,
        root_bot,
        space_memory_dir,
        space_plugins_dir,
    )))
}

#[derive(Debug, Deserialize)]
pub struct MemoryFileQuery {
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct PutMemoryFileRequest {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryFileContentResponse {
    pub path: String,
    pub content: String,
    pub updated_at: String,
}

pub async fn get_space_memory(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
) -> ApiResult<Json<MemoryFilesResponse>> {
    let space = state
        .store
        .get_space(&space_id)?
        .ok_or_else(|| ServerError::not_found(format!("space not found: {space_id}")))?;
    let _ = state.store.ensure_space_memory(&space.id, &space.name);
    let memory_dir = state.store.space_memory_dir(&space.id);
    let index_path = state.store.space_memory_index_path(&space.id);
    let profile_id = SessionStore::space_profile_id(&space.id);
    let files = state
        .store
        .list_memory_files(&profile_id)
        .unwrap_or_default()
        .into_iter()
        .map(|m| m.path)
        .collect();
    Ok(Json(MemoryFilesResponse::new(
        memory_dir.to_string_lossy().into_owned(),
        index_path.to_string_lossy().into_owned(),
        files,
    )))
}

pub async fn get_space_memory_file(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
    Query(query): Query<MemoryFileQuery>,
) -> ApiResult<Json<MemoryFileContentResponse>> {
    let space = state
        .store
        .get_space(&space_id)?
        .ok_or_else(|| ServerError::not_found(format!("space not found: {space_id}")))?;
    let path = normalize_memory_path(&query.path)
        .map_err(|e| ServerError::bad_request(e.to_string()))?;
    let _ = state.store.ensure_space_memory(&space.id, &space.name);
    let profile_id = SessionStore::space_profile_id(&space.id);
    let (content, updated_at) = state
        .store
        .read_memory_file_with_meta(&profile_id, &path)?
        .ok_or_else(|| ServerError::not_found(format!("memory file not found: {path}")))?;
    Ok(Json(MemoryFileContentResponse {
        path,
        content,
        updated_at: updated_at.to_rfc3339(),
    }))
}

pub async fn put_space_memory_file(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
    Json(req): Json<PutMemoryFileRequest>,
) -> ApiResult<Json<MemoryFileContentResponse>> {
    let space = state
        .store
        .get_space(&space_id)?
        .ok_or_else(|| ServerError::not_found(format!("space not found: {space_id}")))?;
    let path = normalize_memory_path(&req.path)
        .map_err(|e| ServerError::bad_request(e.to_string()))?;
    let profile_id = SessionStore::space_profile_id(&space.id);
    state
        .store
        .write_memory_file(&profile_id, &path, &req.content)?;
    let (content, updated_at) = state
        .store
        .read_memory_file_with_meta(&profile_id, &path)?
        .ok_or_else(|| ServerError::internal("written memory file missing"))?;
    Ok(Json(MemoryFileContentResponse {
        path,
        content,
        updated_at: updated_at.to_rfc3339(),
    }))
}

pub async fn delete_space_memory_file(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
    Query(query): Query<MemoryFileQuery>,
) -> ApiResult<Json<OkResponse>> {
    let space = state
        .store
        .get_space(&space_id)?
        .ok_or_else(|| ServerError::not_found(format!("space not found: {space_id}")))?;
    let path = normalize_memory_path(&query.path)
        .map_err(|e| ServerError::bad_request(e.to_string()))?;
    let profile_id = SessionStore::space_profile_id(&space.id);
    let deleted = state.store.delete_memory_file(&profile_id, &path)?;
    if !deleted {
        return Err(ServerError::not_found(format!(
            "memory file not found: {path}"
        )));
    }
    Ok(Json(OkResponse::new(true)))
}
