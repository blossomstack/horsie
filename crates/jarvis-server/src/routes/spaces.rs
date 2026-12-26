use crate::convert::{
    from_api_thinking_level, to_api_project, to_api_space, to_api_stats,
};
use crate::error::{ApiResult, ServerError};
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use jarvis_api::common::OkResponse;
use jarvis_api::spaces::{
    CreateProjectRequest, CreateSpaceRequest, Project, ProjectListResponse, Space,
    SpaceListResponse, SpacePermissions, StatsSummary, UpdateSpacePermissionsRequest,
    UpdateSpaceRequest,
};
use jarvis_core::{MetricsQuery, MetricsStore, MetricsTimeRange};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;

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
    {
        let provider = req.default_provider_id.or(current.default_provider_id);
        let model = req.default_model_id.or(current.default_model_id);
        let thinking = req
            .default_thinking_level
            .map(from_api_thinking_level)
            .or(current.default_thinking_level);
        let project = req.default_project_id.or(current.default_project_id);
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
