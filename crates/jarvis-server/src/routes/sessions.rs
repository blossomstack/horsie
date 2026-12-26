use crate::convert::{
    from_api_agent_target, from_api_thinking_level, to_api_message, to_api_session,
};
use crate::error::{ApiResult, ServerError};
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use jarvis_api::common::OkResponse;
use jarvis_api::sessions::{
    CreateSessionRequest, ForkSessionRequest, MessageListResponse, SendMessageRequest,
    SendMessageResponse, Session, SessionListResponse, SessionUsageSummary, UpdateSessionRequest,
};
use jarvis_extensions::DEFAULT_SPACE_ID;
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;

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
    let space_id = req
        .space_id
        .unwrap_or_else(|| DEFAULT_SPACE_ID.to_string());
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
        jarvis_core::AgentTarget::native(provider_id, model_id)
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

    state.emit_sessions_updated(Some(sess.space_id.clone()), Some(sess.id.clone()));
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

    if let Some(ref project_id) = req.project_id {
        state
            .store
            .update_session_project(&session_id, Some(project_id.as_str()), &existing.working_dir)?;
    }

    let updated = state
        .store
        .get_session(&session_id)?
        .ok_or_else(|| ServerError::not_found(format!("session not found: {session_id}")))?;

    state.emit_sessions_updated(Some(updated.space_id.clone()), Some(updated.id.clone()));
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
    state.store.archive_session(&session_id)?;
    state.emit_sessions_updated(Some(sess.space_id), Some(session_id));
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
    state.emit_sessions_updated(Some(sess.space_id), Some(session_id));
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
    state.emit_sessions_updated(
        Some(final_meta.space_id.clone()),
        Some(final_meta.id.clone()),
    );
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
    if req.text.trim().is_empty() {
        return Err(ServerError::bad_request("message text cannot be empty"));
    }
    if state.store.get_session(&session_id)?.is_none() {
        return Err(ServerError::not_found(format!(
            "session not found: {session_id}"
        )));
    }
    let thinking = req.thinking_level.map(from_api_thinking_level);
    let (message_id, queued) = state
        .send_or_queue_message(&session_id, req.text, thinking, false)
        .map_err(|e| ServerError::internal(e.to_string()))?;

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
    let context_window = state
        .lookup_model_context_window(&sess.provider_id, &sess.model_id)
        .map(|w| w as u64);

    let mut context_used = 0u64;
    let mut total_input = 0u64;
    let mut total_output = 0u64;
    let mut total_cache_read = 0u64;
    let mut total_cache_write = 0u64;
    let mut turns_with_usage = 0u64;

    for msg in &messages {
        let Some(u) = &msg.usage else {
            continue;
        };
        if u.is_empty() {
            continue;
        }
        turns_with_usage += 1;
        if u.input_tokens > 0 {
            context_used = u.input_tokens;
        }
        total_input = total_input.saturating_add(u.input_tokens);
        total_output = total_output.saturating_add(u.output_tokens);
        total_cache_read = total_cache_read.saturating_add(u.cache_read_tokens.unwrap_or(0));
        total_cache_write = total_cache_write.saturating_add(u.cache_write_tokens.unwrap_or(0));
    }

    Ok(Json(SessionUsageSummary::new(
        session_id,
        context_used,
        context_window,
        total_input,
        total_output,
        total_cache_read,
        total_cache_write,
        turns_with_usage,
        None,
    )))
}
