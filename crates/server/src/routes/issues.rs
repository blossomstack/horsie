use crate::bot_inbox_tool::{
    enqueue_issue_created, enqueue_issue_deleted, enqueue_issue_moved, enqueue_issue_reordered,
    enqueue_issue_updated,
};
use crate::convert::{
    from_api_issue_status, to_api_issue, to_api_issue_comment, to_api_issue_label,
    to_api_issue_link,
};
use crate::error::{ApiResult, ServerError};
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use std::sync::Arc;
use horsie_api::common::OkResponse;
use horsie_api::issues::{
    BoardIssueItem, CreateIssueCommentRequest, CreateIssueLabelRequest, CreateIssueLinkRequest,
    CreateIssueRequest, Issue, IssueComment, IssueCommentListResponse, IssueDetail, IssueLabel,
    IssueLabelListResponse, IssueLinkListResponse, IssueListResponse, MoveIssueRequest,
    ReorderIssueRequest, SetIssueLabelsRequest, SpaceBoardResponse, UpdateIssueLabelRequest,
    UpdateIssueRequest,
};
use horsie_core::{IssueFilter, IssueStatus, LabelMatch, normalize_issue_label_name};

#[derive(Debug, Deserialize, Default)]
pub struct ListIssuesQuery {
    /// Comma-separated statuses (`todo`, `in_progress`, `review`, `done`).
    pub status: Option<String>,
    /// Comma-separated label names (case-insensitive).
    pub labels: Option<String>,
    /// `any` (default) or `all`.
    pub label_match: Option<String>,
    /// Substring search over title, description, or `#number`.
    pub q: Option<String>,
}

fn parse_issue_filter(query: &ListIssuesQuery) -> ApiResult<IssueFilter> {
    let mut statuses = Vec::new();
    if let Some(ref raw) = query.status {
        for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let Some(st) = IssueStatus::parse(part) else {
                return Err(ServerError::bad_request(format!(
                    "invalid status '{part}': expected todo, in_progress, review, or done"
                )));
            };
            if !statuses.contains(&st) {
                statuses.push(st);
            }
        }
    }
    let mut labels = Vec::new();
    if let Some(ref raw) = query.labels {
        for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            labels.push(part.to_string());
        }
    }
    let label_match = match query
        .label_match
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => LabelMatch::parse(raw).ok_or_else(|| {
            ServerError::bad_request(format!(
                "invalid label_match '{raw}': expected 'any' or 'all'"
            ))
        })?,
        None => LabelMatch::Any,
    };
    Ok(IssueFilter {
        statuses,
        labels,
        label_match,
        query: query.q.clone(),
    })
}

fn validate_label_names(names: &[String]) -> ApiResult<()> {
    for raw in names {
        normalize_issue_label_name(raw).map_err(ServerError::bad_request)?;
    }
    Ok(())
}

pub async fn list_space_issues(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
    Query(query): Query<ListIssuesQuery>,
) -> ApiResult<Json<IssueListResponse>> {
    let filter = parse_issue_filter(&query)?;
    let issues = state.store.list_issues_filtered(&space_id, &filter)?;
    Ok(Json(IssueListResponse::new(
        issues.iter().map(to_api_issue).collect(),
    )))
}

pub async fn create_space_issue(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
    Json(req): Json<CreateIssueRequest>,
) -> ApiResult<(StatusCode, Json<Issue>)> {
    let title = req.title.trim();
    if title.is_empty() {
        return Err(ServerError::bad_request("issue title cannot be empty"));
    }
    let requested_labels = req.labels.unwrap_or_default();
    validate_label_names(&requested_labels)?;
    let status = req
        .status
        .map(from_api_issue_status)
        .unwrap_or(IssueStatus::Todo);
    let mut issue = if let Some(image_paths) = req.image_paths.filter(|v| !v.is_empty()) {
        let paths: Vec<std::path::PathBuf> =
            image_paths.into_iter().map(std::path::PathBuf::from).collect();
        state.store.create_issue_with_images(
            &space_id,
            title,
            req.description.unwrap_or_default(),
            status,
            req.assigned_bot_id,
            paths,
        )?
    } else {
        state.store.create_issue(
            &space_id,
            title,
            req.description.unwrap_or_default(),
            status,
            req.assigned_bot_id,
        )?
    };
    if !requested_labels.is_empty() {
        issue = state
            .store
            .set_issue_labels(&issue.id, &requested_labels)?;
    }
    state.emit_issue_updated(&issue);
    state.deliver_bot_inbox_event(enqueue_issue_created(&state.store, &issue));
    if req.generate_title == Some(true) && issue.description.is_empty() {
        state.spawn_issue_title(issue.id.clone(), issue.title.clone());
    }
    Ok((StatusCode::CREATED, Json(to_api_issue(&issue))))
}

pub async fn get_issue(
    State(state): State<Arc<ServerState>>,
    Path(issue_id): Path<String>,
) -> ApiResult<Json<IssueDetail>> {
    let issue = state
        .store
        .get_issue(&issue_id)?
        .ok_or_else(|| ServerError::not_found(format!("issue not found: {issue_id}")))?;
    let comments = state.store.list_issue_comments(&issue_id)?;
    let links = state.store.list_issue_session_links(&issue_id)?;
    Ok(Json(IssueDetail::new(
        to_api_issue(&issue),
        comments.iter().map(to_api_issue_comment).collect(),
        links.iter().map(to_api_issue_link).collect(),
    )))
}

pub async fn update_issue(
    State(state): State<Arc<ServerState>>,
    Path(issue_id): Path<String>,
    Json(req): Json<UpdateIssueRequest>,
) -> ApiResult<Json<Issue>> {
    let mut issue = state
        .store
        .get_issue(&issue_id)?
        .ok_or_else(|| ServerError::not_found(format!("issue not found: {issue_id}")))?;
    let prev = issue.clone();

    if let Some(ref labels) = req.labels {
        validate_label_names(labels)?;
    }

    if let Some(title) = req.title {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Err(ServerError::bad_request("issue title cannot be empty"));
        }
        issue.title = trimmed.to_string();
    }
    if let Some(description) = req.description {
        issue.description = description;
    }
    if let Some(status) = req.status {
        issue.status = from_api_issue_status(status);
    }
    if let Some(assigned) = req.assigned_bot_id {
        issue.assigned_bot_id = Some(assigned);
    }
    issue.updated_at = chrono::Utc::now();

    state.store.update_issue(&issue)?;
    if let Some(ref labels) = req.labels {
        state.store.set_issue_labels(&issue_id, labels)?;
    }
    let updated = state
        .store
        .get_issue(&issue_id)?
        .unwrap_or(issue);
    state.emit_issue_updated(&updated);
    let mut changed_fields = Vec::new();
    if updated.title != prev.title {
        changed_fields.push("title");
    }
    if updated.description != prev.description {
        changed_fields.push("description");
    }
    if updated.label_names() != prev.label_names() {
        changed_fields.push("labels");
    }
    state.deliver_bot_inbox_event(enqueue_issue_updated(&state.store, &updated, &changed_fields));
    state.deliver_bot_inbox_event(enqueue_issue_moved(&state.store, &updated, prev.status));
    Ok(Json(to_api_issue(&updated)))
}

pub async fn move_issue(
    State(state): State<Arc<ServerState>>,
    Path(issue_id): Path<String>,
    Json(req): Json<MoveIssueRequest>,
) -> ApiResult<Json<Issue>> {
    let prev = state
        .store
        .get_issue(&issue_id)?
        .ok_or_else(|| ServerError::not_found(format!("issue not found: {issue_id}")))?;
    let status = from_api_issue_status(req.status);
    let updated = state.store.move_issue_to_position(
        &issue_id,
        status,
        req.position.map(|p| p as usize),
    )?;
    state.emit_issue_updated(&updated);
    if updated.status != prev.status {
        state.deliver_bot_inbox_event(enqueue_issue_moved(&state.store, &updated, prev.status));
    } else {
        state.deliver_bot_inbox_event(enqueue_issue_reordered(
            &state.store,
            &updated,
            prev.position,
        ));
    }
    Ok(Json(to_api_issue(&updated)))
}

pub async fn reorder_issue(
    State(state): State<Arc<ServerState>>,
    Path(issue_id): Path<String>,
    Json(req): Json<ReorderIssueRequest>,
) -> ApiResult<Json<Issue>> {
    let prev = state
        .store
        .get_issue(&issue_id)?
        .ok_or_else(|| ServerError::not_found(format!("issue not found: {issue_id}")))?;
    let updated = state.store.reorder_issue(&issue_id, req.position as usize)?;
    state.emit_issue_updated(&updated);
    state.deliver_bot_inbox_event(enqueue_issue_reordered(&state.store, &updated, prev.position));
    Ok(Json(to_api_issue(&updated)))
}

pub async fn delete_issue(
    State(state): State<Arc<ServerState>>,
    Path(issue_id): Path<String>,
) -> ApiResult<Json<OkResponse>> {
    let existing = state
        .store
        .get_issue(&issue_id)?
        .ok_or_else(|| ServerError::not_found(format!("issue not found: {issue_id}")))?;
    state.store.delete_issue(&issue_id)?;
    state.deliver_bot_inbox_event(enqueue_issue_deleted(&state.store, &existing));
    state.emit_issue_deleted(existing.space_id, issue_id);
    Ok(Json(OkResponse::new(true)))
}

pub async fn list_issue_comments(
    State(state): State<Arc<ServerState>>,
    Path(issue_id): Path<String>,
) -> ApiResult<Json<IssueCommentListResponse>> {
    if state.store.get_issue(&issue_id)?.is_none() {
        return Err(ServerError::not_found(format!(
            "issue not found: {issue_id}"
        )));
    }
    let comments = state.store.list_issue_comments(&issue_id)?;
    Ok(Json(IssueCommentListResponse::new(
        comments.iter().map(to_api_issue_comment).collect(),
    )))
}

pub async fn add_issue_comment(
    State(state): State<Arc<ServerState>>,
    Path(issue_id): Path<String>,
    Json(req): Json<CreateIssueCommentRequest>,
) -> ApiResult<(StatusCode, Json<IssueComment>)> {
    let issue = state
        .store
        .get_issue(&issue_id)?
        .ok_or_else(|| ServerError::not_found(format!("issue not found: {issue_id}")))?;
    let body = req.body.trim();
    if body.is_empty() {
        return Err(ServerError::bad_request("comment body cannot be empty"));
    }
    let author_type = req.author_type.as_deref().unwrap_or("user");
    let author_name = req.author_name.as_deref().unwrap_or("User");
    let comment = state.store.add_issue_comment(
        &issue_id,
        author_type,
        req.author_id.as_deref(),
        author_name,
        body,
    )?;
    state.emit_issue_updated(&issue);
    Ok((StatusCode::CREATED, Json(to_api_issue_comment(&comment))))
}

pub async fn list_issue_links(
    State(state): State<Arc<ServerState>>,
    Path(issue_id): Path<String>,
) -> ApiResult<Json<IssueLinkListResponse>> {
    if state.store.get_issue(&issue_id)?.is_none() {
        return Err(ServerError::not_found(format!(
            "issue not found: {issue_id}"
        )));
    }
    let links = state.store.list_issue_session_links(&issue_id)?;
    Ok(Json(IssueLinkListResponse::new(
        links.iter().map(to_api_issue_link).collect(),
    )))
}

pub async fn add_issue_link(
    State(state): State<Arc<ServerState>>,
    Path(issue_id): Path<String>,
    Json(req): Json<CreateIssueLinkRequest>,
) -> ApiResult<Json<OkResponse>> {
    let issue = state
        .store
        .get_issue(&issue_id)?
        .ok_or_else(|| ServerError::not_found(format!("issue not found: {issue_id}")))?;
    state.store.link_issue_to_session(
        &issue_id,
        &req.session_id,
        req.message_id.as_deref(),
        &req.source_kind,
        req.snippet.as_deref(),
    )?;
    state.emit_issue_updated(&issue);
    Ok(Json(OkResponse::new(true)))
}

/// Composite single-round-trip Kanban board (`GET /api/v1/spaces/{space_id}/board`).
pub async fn get_space_board(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
    Query(query): Query<ListIssuesQuery>,
) -> ApiResult<Json<SpaceBoardResponse>> {
    let filter = parse_issue_filter(&query)?;
    let issues = state.store.list_issues_filtered(&space_id, &filter)?;
    let labels = state.store.list_issue_labels(&space_id)?;
    let items = issues
        .iter()
        .map(|issue| {
            let comment_count = state
                .store
                .list_issue_comments(&issue.id)
                .map(|c| c.len() as u64)
                .unwrap_or(0);
            let link_count = state
                .store
                .list_issue_session_links(&issue.id)
                .map(|l| l.len() as u64)
                .unwrap_or(0);
            BoardIssueItem::new(to_api_issue(issue), comment_count, link_count)
        })
        .collect();
    Ok(Json(SpaceBoardResponse::new(
        space_id,
        items,
        Some(labels.iter().map(to_api_issue_label).collect()),
    )))
}

pub async fn list_space_labels(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
) -> ApiResult<Json<IssueLabelListResponse>> {
    if state.store.get_space(&space_id)?.is_none() {
        return Err(ServerError::not_found(format!(
            "space not found: {space_id}"
        )));
    }
    let labels = state.store.list_issue_labels(&space_id)?;
    Ok(Json(IssueLabelListResponse::new(
        labels.iter().map(to_api_issue_label).collect(),
    )))
}

pub async fn create_space_label(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
    Json(req): Json<CreateIssueLabelRequest>,
) -> ApiResult<(StatusCode, Json<IssueLabel>)> {
    let label = state.store.create_issue_label(
        &space_id,
        &req.name,
        req.color.as_deref(),
        req.description.as_deref(),
    )?;
    state.emit_issues_updated(Some(space_id), None);
    Ok((StatusCode::CREATED, Json(to_api_issue_label(&label))))
}

pub async fn update_issue_label(
    State(state): State<Arc<ServerState>>,
    Path(label_id): Path<String>,
    Json(req): Json<UpdateIssueLabelRequest>,
) -> ApiResult<Json<IssueLabel>> {
    let updated = state.store.update_issue_label(
        &label_id,
        req.name.as_deref(),
        req.color.as_deref(),
        req.description.as_deref(),
    )?;
    state.emit_issues_updated(Some(updated.space_id.clone()), None);
    Ok(Json(to_api_issue_label(&updated)))
}

pub async fn delete_issue_label(
    State(state): State<Arc<ServerState>>,
    Path(label_id): Path<String>,
) -> ApiResult<Json<OkResponse>> {
    let existing = state
        .store
        .get_issue_label(&label_id)?
        .ok_or_else(|| ServerError::not_found(format!("label not found: {label_id}")))?;
    state.store.delete_issue_label(&label_id)?;
    state.emit_issues_updated(Some(existing.space_id), None);
    Ok(Json(OkResponse::new(true)))
}

pub async fn set_issue_labels(
    State(state): State<Arc<ServerState>>,
    Path(issue_id): Path<String>,
    Json(req): Json<SetIssueLabelsRequest>,
) -> ApiResult<Json<Issue>> {
    let prev = state
        .store
        .get_issue(&issue_id)?
        .ok_or_else(|| ServerError::not_found(format!("issue not found: {issue_id}")))?;
    let updated = state.store.set_issue_labels(&issue_id, &req.labels)?;
    state.emit_issue_updated(&updated);
    if updated.label_names() != prev.label_names() {
        state.deliver_bot_inbox_event(enqueue_issue_updated(&state.store, &updated, &["labels"]));
    }
    Ok(Json(to_api_issue(&updated)))
}

pub async fn get_issue_by_number(
    State(state): State<Arc<ServerState>>,
    Path((space_id, number)): Path<(String, i64)>,
) -> ApiResult<Json<IssueDetail>> {
    let issue = state
        .store
        .get_issue_by_number(&space_id, number)?
        .ok_or_else(|| {
            ServerError::not_found(format!("issue #{number} not found in space {space_id}"))
        })?;
    let comments = state.store.list_issue_comments(&issue.id)?;
    let links = state.store.list_issue_session_links(&issue.id)?;
    Ok(Json(IssueDetail::new(
        to_api_issue(&issue),
        comments.iter().map(to_api_issue_comment).collect(),
        links.iter().map(to_api_issue_link).collect(),
    )))
}
