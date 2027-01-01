use crate::convert::{
    from_api_agent_target, from_api_content_block, from_api_thinking_level, to_api_message,
    to_api_session, to_api_session_with_status,
};
use crate::error::{ApiResult, ServerError};
use crate::runtime::ServerState;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use horsie_api::common::OkResponse;
use horsie_api::sessions::{
    CompactSessionRequest, CompactSessionResponse, CreateSessionRequest, DiscardedMessages,
    ForkSessionRequest, InterruptSessionResponse, MessageListResponse, SendMessageRequest,
    SendMessageResponse, Session, SessionListResponse, SessionUsageSummary, SessionViewResponse,
    UpdateSessionRequest, UploadAttachmentResponse,
};
use serde::Deserialize;
use std::sync::Arc;

/// Maximum raw attachment upload size (50 MiB).
pub const MAX_ATTACHMENT_UPLOAD_BYTES: usize = horsie_core::attachment::MAX_ATTACHMENT_BYTES;
/// Maximum JSON request body size for sending messages (20 MiB, allowing inline base64 images).
pub const MAX_MESSAGE_BODY_BYTES: usize = 20 * 1024 * 1024;
const DEFAULT_ATTACHMENT_MEDIA_TYPE: &str = "application/octet-stream";

pub use horsie_core::attachment::sanitize_attachment_filename;

/// `tokio::fs::canonicalize` without Windows' `\\?\` verbatim prefix (`dunce`), so canonical
/// paths compare with, and display like, the paths Horsie builds (#HorsieDev/214).
pub(crate) async fn canonicalize_path(
    path: impl AsRef<std::path::Path>,
) -> std::io::Result<std::path::PathBuf> {
    let path = path.as_ref().to_path_buf();
    tokio::task::spawn_blocking(move || dunce::canonicalize(path))
        .await
        .map_err(std::io::Error::other)?
}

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
    #[serde(default)]
    pub include_bots: bool,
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

    if query.include_bots {
        let bots = if let Some(ref space_id) = query.space_id {
            state.store.list_bots_in_space(space_id)?
        } else {
            state.store.list_all_bots()?
        };
        let mut seen: std::collections::HashSet<String> =
            sessions.iter().map(|s| s.id.clone()).collect();
        for bot in bots {
            if seen.insert(bot.session_id.clone()) {
                if let Some(sess) = state.store.get_session(&bot.session_id)? {
                    if query.include_archived || sess.archived_at.is_none() {
                        sessions.push(sess);
                    }
                }
            }
        }
    }

    let items = sessions
        .iter()
        .map(|s| {
            let status = state.session_status(&s.id, s.updated_at);
            to_api_session_with_status(s, &status)
        })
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
    let status = state.session_status(&sess.id, sess.updated_at);
    Ok(Json(to_api_session_with_status(&sess, &status)))
}

pub async fn create_session(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<CreateSessionRequest>,
) -> ApiResult<(StatusCode, Json<Session>)> {
    let space_id = req.space_id;
    let space = state
        .store
        .get_space(&space_id)?
        .ok_or_else(|| ServerError::not_found(format!("space not found: {space_id}")))?;
    let target = match req.target {
        Some(ref api_target) => from_api_agent_target(api_target),
        None => state.settings.default_target(Some(&space))?,
    };

    let title = req.title.unwrap_or_else(|| "New Session".to_string());

    let sess = state
        .store
        .create_session_with_target(&space_id, Some(title), target)?;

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

    let updated = state
        .store
        .get_session(&session_id)?
        .ok_or_else(|| ServerError::not_found(format!("session not found: {session_id}")))?;

    // A Claude Code CLI kept alive for background tasks runs the old target / model; drop it.
    if updated.target != existing.target
        || updated.provider_id != existing.provider_id
        || updated.model_id != existing.model_id
    {
        state.claude_code.discard_parked(&session_id).await;
    }

    state.emit_session_updated(&updated);
    let status = state.session_status(&updated.id, updated.updated_at);
    Ok(Json(to_api_session_with_status(&updated, &status)))
}

pub async fn archive_session(
    State(state): State<Arc<ServerState>>,
    Path(session_id): Path<String>,
) -> ApiResult<Json<OkResponse>> {
    if state
        .store
        .resolve_session_identity(&session_id)?
        .is_some_and(|id| id.is_any_bot())
    {
        return Err(ServerError::bad_request(format!(
            "Cannot archive bot backing session '{session_id}'; pause or delete the bot instead."
        )));
    }
    let sess = state
        .store
        .get_session(&session_id)?
        .ok_or_else(|| ServerError::not_found(format!("session not found: {session_id}")))?;
    state.cancel_session_and_wait(&session_id).await;
    state.store.archive_session(&session_id)?;
    tracing::info!(
        session_id = %session_id,
        space_id = %sess.space_id,
        actor = "http_user",
        message_count = sess.message_count,
        "session archived"
    );
    let _ = state.store.drain_pending_messages(&session_id);
    if state.is_session_running(&session_id) {
        state.cancel_without_report(&session_id);
    }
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
    if state
        .store
        .resolve_session_identity(&session_id)?
        .is_some_and(|id| id.is_any_bot())
    {
        return Err(ServerError::bad_request(format!(
            "Cannot delete bot backing session '{session_id}'; delete the bot instead."
        )));
    }
    let sess = state
        .store
        .get_session(&session_id)?
        .ok_or_else(|| ServerError::not_found(format!("session not found: {session_id}")))?;
    state.cancel_session_and_wait(&session_id).await;
    state.store.delete_session(&session_id)?;
    tracing::info!(
        session_id = %session_id,
        space_id = %sess.space_id,
        actor = "http_user",
        message_count = sess.message_count,
        "session deleted"
    );
    if state.is_session_running(&session_id) {
        state.cancel_without_report(&session_id);
    }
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
    if state.is_draining() {
        return Err(ServerError::service_unavailable(
            "Server is draining for restart; new turns are temporarily rejected.",
        ));
    }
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
                horsie_api::sessions::ContentBlock::Text(t) => Some(t.text.trim()),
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
    let (message_id, queued, delivery, _created_at) = if let Some(blocks) =
        req.content.filter(|c| !c.is_empty())
    {
        let domain_blocks = blocks.into_iter().map(from_api_content_block).collect();
        state
            .send_or_queue_content_message_with_origin(
                &session_id,
                domain_blocks,
                thinking,
                false,
                client_message_id,
                Some(horsie_core::MESSAGE_ORIGIN_HUMAN),
            )
            .map_err(|e| ServerError::internal(e.to_string()))?
    } else {
        state
            .send_or_queue_content_message_with_origin(
                &session_id,
                vec![horsie_core::ContentBlock::Text { text: req.text }],
                thinking,
                false,
                client_message_id,
                Some(horsie_core::MESSAGE_ORIGIN_HUMAN),
            )
            .map_err(|e| ServerError::internal(e.to_string()))?
    };

    if let Some(prompt) = title_prompt.filter(|p| !p.is_empty()) {
        state.spawn_session_title(session_id.clone(), prompt);
    }

    Ok((
        StatusCode::ACCEPTED,
        Json(SendMessageResponse::new(
            session_id,
            message_id,
            queued,
            Some(delivery.as_str().to_string()),
        )),
    ))
}

pub async fn interrupt_session(
    State(state): State<Arc<ServerState>>,
    Path(session_id): Path<String>,
) -> ApiResult<Json<InterruptSessionResponse>> {
    if state.store.get_session(&session_id)?.is_none() {
        return Err(ServerError::not_found(format!(
            "session not found: {session_id}"
        )));
    }
    // A user's Stop clears the queue too, and says so (see `user_interrupt_session`).
    let (interrupted, dropped) = state.user_interrupt_session(&session_id);
    let discarded = (!dropped.is_empty()).then(|| {
        let count = dropped.len() as u64;
        let (message_ids, previews) = dropped.into_iter().map(|d| (d.id, d.preview)).unzip();
        DiscardedMessages::new(count, previews, message_ids)
    });
    Ok(Json(InterruptSessionResponse::new(interrupted, discarded)))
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
    let (compacted, feed_item) = state.store.compact_session_history_with_feed_item(
        &session_id,
        req.keep_recent as usize,
        None,
    )?;
    if let Some(record) = feed_item {
        state.emit_comms_feed_item_created(&record);
    }
    let updated = state.store.get_session(&session_id)?.unwrap_or(sess);
    state.emit_session_updated(&updated);
    let status = state.session_status(&updated.id, updated.updated_at);
    Ok(Json(CompactSessionResponse::new(
        compacted as u64,
        to_api_session_with_status(&updated, &status),
    )))
}

pub async fn remove_pending_message(
    State(state): State<Arc<ServerState>>,
    Path((session_id, message_id)): Path<(String, String)>,
) -> ApiResult<Json<OkResponse>> {
    // Scoped to `session_id`; also drops the Comms feed item mirrored at enqueue time so the
    // cancelled message doesn't linger in Comms as a ghost.
    state.store.cancel_pending_message(&session_id, &message_id)?;
    // A user removing a queued wake-up decided not to run it: like Stop, its events count as
    // handled (and aren't mistaken for consumed by the next turn).
    state.discard_wake_prompt(&session_id, &message_id);
    Ok(Json(OkResponse::new(true)))
}

fn parse_media_type(headers: &HeaderMap) -> String {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| DEFAULT_ATTACHMENT_MEDIA_TYPE.to_string())
}

/// Uploads a raw attachment for a session (`POST /api/v1/sessions/{session_id}/attachments`).
///
/// Files are stored under `<data_dir>/attachments/<session_id>/<uuid>-<sanitized_filename>`
/// so user git workspaces remain clean while all runtimes (native, Claude Code, Pi, Agy)
/// can read them via `source_path`.
pub async fn upload_attachment(
    State(state): State<Arc<ServerState>>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<UploadAttachmentResponse>)> {
    if session_id.is_empty()
        || session_id.contains('/')
        || session_id.contains('\\')
        || session_id.contains("..")
        || session_id.contains('\0')
    {
        return Err(ServerError::bad_request("invalid session id"));
    }

    let sess = state
        .store
        .get_session(&session_id)?
        .ok_or_else(|| ServerError::not_found(format!("session not found: {session_id}")))?;
    if sess.archived_at.is_some() {
        return Err(ServerError::conflict(format!(
            "cannot upload attachment to archived session: {session_id}"
        )));
    }

    let raw_filename = headers.get("x-filename").and_then(|v| v.to_str().ok());
    let filename = sanitize_attachment_filename(raw_filename);
    let media_type = parse_media_type(&headers);
    let is_image = horsie_core::is_raster_image_mime(&media_type);

    let session_dir = state.store.session_attachments_dir(&session_id);
    tokio::fs::create_dir_all(&session_dir)
        .await
        .map_err(|e| ServerError::internal(format!("failed to create attachments dir: {e}")))?;
    let canonical_dir = canonicalize_path(&session_dir)
        .await
        .map_err(|e| ServerError::internal(format!("failed to canonicalize attachments dir: {e}")))?;

    let id = horsie_core::new_id();
    let stored_name = format!("{id}-{filename}");
    let target_path = canonical_dir.join(&stored_name);

    // Ensure the write target stays strictly inside `<data_dir>/attachments/<session_id>/`.
    if target_path.parent() != Some(canonical_dir.as_path())
        || !target_path.starts_with(&canonical_dir)
    {
        return Err(ServerError::bad_request("invalid attachment filename"));
    }

    tokio::fs::write(&target_path, &body)
        .await
        .map_err(|e| ServerError::internal(format!("failed to write attachment: {e}")))?;

    let size_bytes = body.len() as u64;
    let source_path = target_path.to_string_lossy().into_owned();

    Ok((
        StatusCode::CREATED,
        Json(UploadAttachmentResponse::new(
            id,
            filename,
            media_type,
            size_bytes,
            Some(source_path),
            None,
            None,
            is_image,
        )),
    ))
}

#[cfg(test)]
mod tests {
    use super::sanitize_attachment_filename;

    #[test]
    fn sanitize_attachment_filename_handles_traversal_and_control_chars() {
        assert_eq!(sanitize_attachment_filename(None), "attachment");
        assert_eq!(sanitize_attachment_filename(Some("")), "attachment");
        assert_eq!(sanitize_attachment_filename(Some("   ")), "attachment");
        assert_eq!(sanitize_attachment_filename(Some("..")), "attachment");
        assert_eq!(sanitize_attachment_filename(Some("../../..")), "attachment");
        assert_eq!(sanitize_attachment_filename(Some("../../etc/passwd")), "passwd");
        assert_eq!(
            sanitize_attachment_filename(Some(r"..\..\Windows\System32\cmd.exe")),
            "cmd.exe"
        );
        assert_eq!(
            sanitize_attachment_filename(Some("hello\0world\n\r.pdf")),
            "helloworld.pdf"
        );
        assert_eq!(
            sanitize_attachment_filename(Some("a..b..c.txt")),
            "a.b.c.txt"
        );
        assert_eq!(
            sanitize_attachment_filename(Some("...leading.dots...")),
            "leading.dots"
        );

        let long_name = format!("{}.pdf", "a".repeat(200));
        let sanitized = sanitize_attachment_filename(Some(&long_name));
        assert!(sanitized.len() <= 120);
        assert!(sanitized.ends_with(".pdf"));

        // Multi-byte UTF-8 (3 bytes per char): 100 CJK chars = 300 bytes -> capped <= 120 bytes
        let utf8_long = format!("{}.pdf", "文".repeat(100));
        let sanitized_utf8 = sanitize_attachment_filename(Some(&utf8_long));
        assert!(sanitized_utf8.len() <= 120);
        assert!(sanitized_utf8.ends_with(".pdf"));
    }
}
