use crate::convert::{
    from_api_thinking_level, to_api_model_info, to_api_project, to_api_session, to_api_settings,
    to_api_space, to_api_stats,
};
use crate::error::{ApiResult, ServerError};
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use jarvis_api::common::{MemoryFilesResponse, OkResponse};
use jarvis_api::settings::ProviderInfo;
use jarvis_api::spaces::{
    CreateProjectRequest, CreateSpaceRequest, Project, ProjectListResponse, Space,
    SpaceIssueNumbers, SpaceListResponse, SpacePermissions, StatsSummary,
    UpdateSpacePermissionsRequest, UpdateSpaceRequest, WorkspaceResponse,
};
use jarvis_core::{IssueStatus, MetricsQuery, MetricsTimeRange};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Deserialize, Default)]
pub struct WorkspaceQueryParams {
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
    let created = state.store.create_space(name)?;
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

    if let Some(ref new_name) = req.name {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return Err(ServerError::bad_request("space name cannot be empty"));
        }
        current = state.store.rename_space(&space_id, trimmed)?;
    }

    if req.default_provider_id.is_some()
        || req.default_model_id.is_some()
        || req.default_thinking_level.is_some()
        || req.default_project_id.is_some()
        || req.clear_default_model.unwrap_or(false)
        || req.clear_default_thinking.unwrap_or(false)
        || req.clear_default_project.unwrap_or(false)
    {
        let provider = if req.clear_default_model.unwrap_or(false) {
            None
        } else {
            req.default_provider_id.or(current.default_provider_id)
        };
        let model = if req.clear_default_model.unwrap_or(false) {
            None
        } else {
            req.default_model_id.or(current.default_model_id)
        };
        let thinking = if req.clear_default_thinking.unwrap_or(false) {
            None
        } else {
            req.default_thinking_level
                .map(from_api_thinking_level)
                .or(current.default_thinking_level)
        };
        let project = if req.clear_default_project.unwrap_or(false) {
            None
        } else {
            req.default_project_id.or(current.default_project_id)
        };
        state.store.update_space_defaults(
            &space_id,
            provider,
            model,
            thinking,
            project,
        )?;
        current = state
            .store
            .get_space(&space_id)?
            .ok_or_else(|| ServerError::not_found(format!("space not found: {space_id}")))?;
    }

    state.emit_spaces_updated(Some(space_id));
    Ok(Json(to_api_space(&current)))
}

pub async fn delete_space(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
) -> ApiResult<Json<OkResponse>> {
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

pub async fn list_projects(
    State(state): State<Arc<ServerState>>,
) -> ApiResult<Json<ProjectListResponse>> {
    let projects = state.store.list_projects()?;
    Ok(Json(ProjectListResponse::new(
        projects.iter().map(to_api_project).collect(),
    )))
}

pub async fn create_project(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<CreateProjectRequest>,
) -> ApiResult<(StatusCode, Json<Project>)> {
    let trimmed = req.path.trim();
    if trimmed.is_empty() {
        return Err(ServerError::bad_request("project path cannot be empty"));
    }
    let project = state.store.create_project(req.name, PathBuf::from(trimmed))?;
    state.emit_spaces_updated(None);
    Ok((StatusCode::CREATED, Json(to_api_project(&project))))
}

pub async fn delete_project(
    State(state): State<Arc<ServerState>>,
    Path(project_id): Path<String>,
) -> ApiResult<Json<OkResponse>> {
    state.store.delete_project(&project_id)?;
    state.emit_spaces_updated(None);
    Ok(Json(OkResponse::new(true)))
}

/// Composite single-round-trip workspace snapshot (`GET /api/v1/spaces/{space_id}/workspace`).
pub async fn get_space_workspace(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
    Query(params): Query<WorkspaceQueryParams>,
) -> ApiResult<Json<WorkspaceResponse>> {
    let spaces = state.store.list_spaces()?;
    let active_space_id = if spaces.iter().any(|s| s.id == space_id) {
        space_id
    } else if let Some(first) = spaces.first() {
        first.id.clone()
    } else {
        return Err(ServerError::not_found(format!(
            "space not found: {space_id}"
        )));
    };

    let projects = state.store.list_projects()?;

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
        .map(|s| to_api_session(s, state.is_session_running(&s.id)))
        .collect();

    let (default_provider, default_model) = state.resolve_default_provider_and_model();
    let default_thinking = state
        .settings
        .read()
        .expect("settings lock poisoned")
        .thinking_level;
    let working_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let _ = state.store.ensure_space_bot(
        &active_space_id,
        default_provider.clone(),
        default_model.clone(),
        default_thinking,
        working_dir.clone(),
    );

    let bots = state.store.list_bots_in_space(&active_space_id)?;
    let api_bots = bots.iter().map(|b| state.build_bot_summary(b)).collect();

    let issues = state.store.list_issues_in_space(&active_space_id)?;
    let open_issue_count = issues
        .iter()
        .filter(|i| i.status != IssueStatus::Done)
        .count() as u64;

    let api_settings = {
        let guard = state.settings.read().expect("settings lock poisoned");
        to_api_settings(&guard)
    };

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
        .ensure_builtin_jarvis_bot(default_provider, default_model, default_thinking, working_dir)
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

    Ok(Json(WorkspaceResponse::new(
        spaces.iter().map(to_api_space).collect(),
        active_space_id,
        projects.iter().map(to_api_project).collect(),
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
    let files = state
        .store
        .list_space_memory_files(&space.id)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| {
            p.strip_prefix(&memory_dir)
                .ok()
                .map(|rel| rel.to_string_lossy().into_owned())
        })
        .collect();
    Ok(Json(MemoryFilesResponse::new(
        memory_dir.to_string_lossy().into_owned(),
        index_path.to_string_lossy().into_owned(),
        files,
    )))
}
