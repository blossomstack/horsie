use crate::convert::{
    from_api_agent_target, from_api_content_block, from_api_thinking_level, to_api_message,
    to_api_session,
};
use crate::error::{ApiResult, ServerError};
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use ti_api::common::OkResponse;
use ti_api::sessions::{
    CompactSessionRequest, CompactSessionResponse, CreateSessionRequest, ForkSessionRequest,
    MessageListResponse, SendMessageRequest, SendMessageResponse, Session, SessionListResponse,
    SessionUsageSummary, SessionViewResponse, UpdateSessionRequest,
};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Deserialize, Default)]
pub struct SessionViewQuery {
    #[serde(default)]
    pub text_only: bool,
    pub limit: Option<usize>,
    pub before_id: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ListSessionsQuery {
    pub space_id: Option<String>,
    #[serde(default)]
    pub include_archived: bool,
}

#[derive(Debug, Deserialize, Default)]
pub struct ListMessagesQuery {
    #[serde(default)]
    pub text_only: bool,
    pub limit: Option<usize>,
}

pub async fn list_sessions(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<ListSessionsQuery>,
) -> ApiResult<Json<SessionListResponse>> {
    let mut sessions = if let Some(ref space_id) = query.space_id {
        state.store.list_sessions_in_space(space_id)?
    } else {
        state.store.list_sessions()?
    };

    if query.include_archived {
        let archived = state.store.list_archived_sessions()?;
        for s in archived {
            if query
                .space_id
                .as_deref()
                .map(|sid| s.space_id == sid)
                .unwrap_or(true)
            {
                sessions.push(s);
            }
        }
    }

    let items = sessions
        .iter()
        .map(|s| to_api_session(s, state.is_session_running(&s.id)))
        .collect();
    Ok(Json(SessionListResponse::new(items)))
}

pub async fn get_session(
    State(state): State<Arc<ServerState>>,
    Path(session_id): Path<String>,
) -> ApiResult<Json<Session>> {
    let sess = state
        .store
        .get_session(&session_id)?
        .ok_or_else(|| ServerError::not_found(format!("session not found: {session_id}")))?;
    Ok(Json(to_api_session(
        &sess,
        state.is_session_running(&sess.id),
    )))
}

pub async fn create_session(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<CreateSessionRequest>,
) -> ApiResult<(StatusCode, Json<Session>)> {
    let space_id = req.space_id;
    if state.store.get_space(&space_id)?.is_none() {
        return Err(ServerError::not_found(format!("space not found: {space_id}")));
    }
    let target = if let Some(ref api_target) = req.target {
        from_api_agent_target(api_target)
    } else {
        let (default_provider, default_model) = state.resolve_default_provider_and_model();
        let space_defaults = state.store.get_space(&space_id).ok().flatten();
        let provider_id = req
            .provider_id
            .or_else(|| space_defaults.as_ref().and_then(|s| s.default_provider_id.clone()))
            .unwrap_or(default_provider);
        let model_id = req
            .model_id
            .or_else(|| space_defaults.as_ref().and_then(|s| s.default_model_id.clone()))
            .unwrap_or(default_model);
        ti_core::AgentTarget::native(provider_id, model_id)
    };

    let working_dir = req
        .working_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let title = req.title.unwrap_or_else(|| "New Session".to_string());

    let sess = state.store.create_session_with_target(
        &space_id,
        req.project_id,
        Some(title),
        target,
        working_dir,
    )?;

    state.emit_session_updated(&sess);
    Ok((StatusCode::CREATED, Json(to_api_session(&sess, false))))
}

pub async fn update_session(
    State(state): State<Arc<ServerState>>,
    Path(session_id): Path<String>,
    Json(req): Json<UpdateSessionRequest>,
) -> ApiResult<Json<Session>> {
    let existing = state
        .store
        .get_session(&session_id)?
        .ok_or_else(|| ServerError::not_found(format!("session not found: {session_id}")))?;

    if let Some(ref title) = req.title {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Err(ServerError::bad_request("session title cannot be empty"));
        }
        state.store.update_session_title(&session_id, trimmed)?;
    }

    if let Some(ref api_target) = req.target {
        let target = from_api_agent_target(api_target);
        state.store.set_session_target(&session_id, &target)?;
    } else if req.provider_id.is_some() || req.model_id.is_some() {
        let provider = req
            .provider_id
            .unwrap_or_else(|| existing.provider_id.clone());
        let model = req.model_id.unwrap_or_else(|| existing.model_id.clone());
        state
            .store
            .update_session_model(&session_id, &provider, &model)?;
    }

    if let Some(level) = req.thinking_level {
        state
            .session_thinking_levels
            .lock()
            .expect("session_thinking_levels mutex poisoned")
            .insert(session_id.clone(), from_api_thinking_level(level));
    }

    if req.clear_project_id.unwrap_or(false) {
        let wd = req
            .working_dir
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| existing.working_dir.clone());
        state.store.update_session_project(&session_id, None, &wd)?;
    } else if let Some(ref project_id) = req.project_id {
        let wd = req
            .working_dir
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| existing.working_dir.clone());
        state
            .store
            .update_session_project(&session_id, Some(project_id.as_str()), &wd)?;
    }

    let updated = state
        .store
        .get_session(&session_id)?
        .ok_or_else(|| ServerError::not_found(format!("session not found: {session_id}")))?;

    state.emit_session_updated(&updated);
    Ok(Json(to_api_session(
        &updated,
        state.is_session_running(&updated.id),
    )))
}

pub async fn archive_session(
    State(state): State<Arc<ServerState>>,
    Path(session_id): Path<String>,
) -> ApiResult<Json<OkResponse>> {
    let sess = state
        .store
        .get_session(&session_id)?
        .ok_or_else(|| ServerError::not_found(format!("session not found: {session_id}")))?;
    state.interrupt_session(&session_id);
    let _ = state.store.drain_pending_messages(&session_id);
    state.store.archive_session(&session_id)?;
    if let Ok(Some(updated)) = state.store.get_session(&session_id) {
        state.emit_session_updated(&updated);
    } else {
        state.emit_session_deleted(sess.space_id, session_id);
    }
    Ok(Json(OkResponse::new(true)))
}

pub async fn delete_session(
    State(state): State<Arc<ServerState>>,
    Path(session_id): Path<String>,
) -> ApiResult<Json<OkResponse>> {
    let sess = state
        .store
        .get_session(&session_id)?
        .ok_or_else(|| ServerError::not_found(format!("session not found: {session_id}")))?;
    state.interrupt_session(&session_id);
    state.store.delete_session(&session_id)?;
    state.emit_session_deleted(sess.space_id, session_id);
    Ok(Json(OkResponse::new(true)))
}

pub async fn fork_session(
    State(state): State<Arc<ServerState>>,
    Path(session_id): Path<String>,
    Json(req): Json<ForkSessionRequest>,
) -> ApiResult<(StatusCode, Json<Session>)> {
    let forked = state
        .store
        .fork_session_from_message(&session_id, &req.message_id)?;
    if let Some(ref custom_title) = req.title {
        let trimmed = custom_title.trim();
        if !trimmed.is_empty() {
            state.store.update_session_title(&forked.id, trimmed)?;
        }
    }
    let final_meta = state
        .store
        .get_session(&forked.id)?
        .unwrap_or(forked);
    state.emit_session_updated(&final_meta);
    Ok((StatusCode::CREATED, Json(to_api_session(&final_meta, false))))
}

pub async fn list_messages(
    State(state): State<Arc<ServerState>>,
    Path(session_id): Path<String>,
    Query(query): Query<ListMessagesQuery>,
) -> ApiResult<Json<MessageListResponse>> {
    if state.store.get_session(&session_id)?.is_none() {
        return Err(ServerError::not_found(format!(
            "session not found: {session_id}"
        )));
    }
    let mut messages = state.store.load_messages(&session_id)?;
    if let Some(limit) = query.limit {
        if messages.len() > limit {
            messages = messages.split_off(messages.len() - limit);
        }
    }
    let api_messages = messages
        .iter()
        .map(|m| to_api_message(m, query.text_only))
        .collect();
    Ok(Json(MessageListResponse::new(session_id, api_messages)))
}

pub async fn send_message(
    State(state): State<Arc<ServerState>>,
    Path(session_id): Path<String>,
    Json(req): Json<SendMessageRequest>,
) -> ApiResult<(StatusCode, Json<SendMessageResponse>)> {
    let has_content = req.content.as_ref().map(|c| !c.is_empty()).unwrap_or(false);
    if !has_content && req.text.trim().is_empty() {
        return Err(ServerError::bad_request("message text cannot be empty"));
    }
    let session = state
        .store
        .get_session(&session_id)?
        .ok_or_else(|| ServerError::not_found(format!("session not found: {session_id}")))?;
    // The first user message names a fresh session.
    let title_prompt = (session.title == "New Session").then(|| {
        if !req.text.trim().is_empty() {
            return req.text.trim().to_string();
        }
        req.content
            .iter()
            .flatten()
            .filter_map(|b| match b {
                ti_api::sessions::ContentBlock::Text(t) => Some(t.text.trim()),
                _ => None,
            })
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    });
    let thinking = req.thinking_level.map(from_api_thinking_level);
    let client_message_id = req
        .message_id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty());
    let (message_id, queued) = if let Some(blocks) = req.content.filter(|c| !c.is_empty()) {
        let domain_blocks = blocks.into_iter().map(from_api_content_block).collect();
        state
            .send_or_queue_content_message_with_id(
                &session_id,
                domain_blocks,
                thinking,
                false,
                client_message_id,
            )
            .map_err(|e| ServerError::internal(e.to_string()))?
    } else {
        state
            .send_or_queue_content_message_with_id(
                &session_id,
                vec![ti_core::ContentBlock::Text { text: req.text }],
                thinking,
                false,
                client_message_id,
            )
            .map_err(|e| ServerError::internal(e.to_string()))?
    };

    if let Some(prompt) = title_prompt.filter(|p| !p.is_empty()) {
        state.spawn_session_title(session_id.clone(), prompt);
    }

    Ok((
        StatusCode::ACCEPTED,
        Json(SendMessageResponse::new(session_id, message_id, queued)),
    ))
}

pub async fn interrupt_session(
    State(state): State<Arc<ServerState>>,
    Path(session_id): Path<String>,
) -> ApiResult<Json<OkResponse>> {
    if state.store.get_session(&session_id)?.is_none() {
        return Err(ServerError::not_found(format!(
            "session not found: {session_id}"
        )));
    }
    let interrupted = state.interrupt_session(&session_id);
    Ok(Json(OkResponse::new(interrupted)))
}

pub async fn get_session_usage(
    State(state): State<Arc<ServerState>>,
    Path(session_id): Path<String>,
) -> ApiResult<Json<SessionUsageSummary>> {
    let sess = state
        .store
        .get_session(&session_id)?
        .ok_or_else(|| ServerError::not_found(format!("session not found: {session_id}")))?;
    let messages = state.store.load_messages(&session_id)?;
    Ok(Json(state.build_session_usage(&sess, &messages)))
}

/// Composite single-round-trip session view (`GET /api/v1/sessions/{session_id}/view`).
pub async fn get_session_view(
    State(state): State<Arc<ServerState>>,
    Path(session_id): Path<String>,
    Query(query): Query<SessionViewQuery>,
) -> ApiResult<Json<SessionViewResponse>> {
    let sess = state
        .store
        .get_session(&session_id)?
        .ok_or_else(|| ServerError::not_found(format!("session not found: {session_id}")))?;
    let view = state
        .build_session_view(
            &sess,
            query.limit,
            query.before_id.as_deref(),
            query.text_only,
        )
        .map_err(|e| ServerError::internal(e.to_string()))?;
    Ok(Json(view))
}

/// Composite single-round-trip subagent session view by parent tool call ID (`GET /api/v1/subagents/{tool_call_id}/view`).
pub async fn get_subagent_view(
    State(state): State<Arc<ServerState>>,
    Path(tool_call_id): Path<String>,
    Query(query): Query<SessionViewQuery>,
) -> ApiResult<Json<SessionViewResponse>> {
    let sess = state
        .store
        .get_subagent_session_by_tool_call(&tool_call_id)?
        .ok_or_else(|| {
            ServerError::not_found(format!("subagent session not found for tool call: {tool_call_id}"))
        })?;
    let view = state
        .build_session_view(
            &sess,
            query.limit,
            query.before_id.as_deref(),
            query.text_only,
        )
        .map_err(|e| ServerError::internal(e.to_string()))?;
    Ok(Json(view))
}

pub async fn compact_session(
    State(state): State<Arc<ServerState>>,
    Path(session_id): Path<String>,
    Json(req): Json<CompactSessionRequest>,
) -> ApiResult<Json<CompactSessionResponse>> {
    let sess = state
        .store
        .get_session(&session_id)?
        .ok_or_else(|| ServerError::not_found(format!("session not found: {session_id}")))?;
    let compacted = state
        .store
        .compact_session_history(&session_id, req.keep_recent as usize, None)?;
    let updated = state.store.get_session(&session_id)?.unwrap_or(sess);
    state.emit_session_updated(&updated);
    Ok(Json(CompactSessionResponse::new(
        compacted as u64,
        to_api_session(&updated, state.is_session_running(&updated.id)),
    )))
}

pub async fn remove_pending_message(
    State(state): State<Arc<ServerState>>,
    Path((_session_id, message_id)): Path<(String, String)>,
) -> ApiResult<Json<OkResponse>> {
    state.store.remove_pending_message(&message_id)?;
    Ok(Json(OkResponse::new(true)))
}
