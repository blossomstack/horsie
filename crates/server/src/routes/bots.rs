use crate::avatar::validate_avatar_bytes;
use crate::convert::{
    from_api_agent_target, from_api_inbox_severity, from_api_thinking_level,
    from_api_working_hours, to_api_bot_inbox_settings, to_api_bot_with_status,
    to_api_inbox_message, to_api_schedule,
};
use crate::error::{ApiResult, ServerError};
use crate::routes::spaces::{MemoryFileContentResponse, MemoryFileQuery, PutMemoryFileRequest};
use crate::runtime::ServerState;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Duration, Utc};
use horsie_api::bots::{
    AckInboxRequest, AckInboxResponse, AgentMdResponse, Bot, BotInboxSettings, BotListResponse,
    CreateBotRequest, CreateScheduleRequest, InboxMessageListResponse, ScheduleListResponse,
    ScheduledTask, UpdateAgentMdRequest, UpdateBotInboxSettingsRequest, UpdateBotRequest,
};
use horsie_api::common::{MemoryFilesResponse, OkResponse};
use horsie_core::{InboxSeverity, ThinkingLevel, new_id};
use horsie_extensions::scheduler::{CronExpr, MIN_INTERVAL_SECS};
use horsie_extensions::{ScheduleKind, ScheduledTask as DomainScheduledTask, SessionStore, normalize_memory_path};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Debug, Deserialize, Default)]
pub struct ListBotsQuery {
    pub space_id: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ListInboxQuery {
    #[serde(default)]
    pub unread_only: bool,
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ListSchedulesQuery {
    #[serde(default)]
    pub include_disabled: bool,
}

pub async fn list_bots(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<ListBotsQuery>,
) -> ApiResult<Json<BotListResponse>> {
    let bots = if let Some(ref space_id) = query.space_id {
        state.store.list_bots_in_space(space_id)?
    } else {
        state.store.list_all_bots()?
    };
    Ok(Json(BotListResponse::new(
        bots.iter()
            .map(|b| {
                let status = state.session_status(&b.session_id, b.updated_at);
                to_api_bot_with_status(b, &status)
            })
            .collect(),
    )))
}

pub async fn get_bot(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
) -> ApiResult<Json<Bot>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    let status = state.session_status(&bot.session_id, bot.updated_at);
    Ok(Json(to_api_bot_with_status(&bot, &status)))
}

pub async fn create_bot(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<CreateBotRequest>,
) -> ApiResult<(StatusCode, Json<Bot>)> {
    let target = req.target.as_ref().map(from_api_agent_target);
    let thinking = req
        .thinking_level
        .map(from_api_thinking_level)
        .unwrap_or(ThinkingLevel::Medium);
    let icon = req.icon.unwrap_or_else(|| "🤖".to_string());
    let agent_md = req.agent_md.unwrap_or_default();

    let bot = state.store.create_bot(
        &req.space_id,
        &req.name,
        &icon,
        &agent_md,
        target,
        thinking,
    )?;

    state.emit_bot_updated(&bot);
    let status = state.session_status(&bot.session_id, bot.updated_at);
    Ok((StatusCode::CREATED, Json(to_api_bot_with_status(&bot, &status))))
}

pub async fn update_bot(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
    Json(req): Json<UpdateBotRequest>,
) -> ApiResult<Json<Bot>> {
    let mut bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;

    if let Some(name) = req.name {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(ServerError::bad_request("bot name cannot be empty"));
        }
        bot.name = trimmed.to_string();
    }
    if let Some(icon) = req.icon {
        bot.icon = icon;
    }
    if req.clear_target.unwrap_or(false) {
        bot.target = None;
    } else if let Some(ref api_target) = req.target {
        bot.target = Some(from_api_agent_target(api_target));
    }
    if let Some(thinking) = req.thinking_level {
        bot.thinking_level = from_api_thinking_level(thinking);
    }
    if let Some(threshold) = req.auto_compact_threshold {
        bot.auto_compact_threshold = threshold as usize;
    }
    if let Some(wh) = req.working_hours {
        let domain_wh = from_api_working_hours(&wh).normalized();
        if domain_wh.enabled {
            domain_wh
                .validate()
                .map_err(ServerError::bad_request)?;
        }
        bot.working_hours = domain_wh;
    }
    bot.updated_at = Utc::now();
    state.store.update_bot(&bot)?;

    if let Some(ref agent_md) = req.agent_md {
        state.store.write_bot_agent_md(&bot, agent_md)?;
    }

    let updated = state.store.get_bot(&bot_id)?.unwrap_or(bot);
    state.emit_bot_updated(&updated);
    let status = state.session_status(&updated.session_id, updated.updated_at);
    Ok(Json(to_api_bot_with_status(&updated, &status)))
}

pub async fn delete_bot(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
) -> ApiResult<Json<OkResponse>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    if bot.id != horsie_extensions::BUILTIN_TI_BOT_ID && bot.space_id == horsie_extensions::ROOT_SPACE_ID {
        state.cancel_session_and_wait(&bot.session_id).await;
    }
    state.store.delete_bot(&bot_id)?;
    state.emit_bot_deleted(bot.space_id, bot_id);
    Ok(Json(OkResponse::new(true)))
}

pub async fn pause_bot(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
) -> ApiResult<Json<Bot>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    tracing::info!(bot_id = %bot_id, reason = "api", "pausing bot");
    // Paused first, so no new wake-up goes out; then under `wake_lock`, queued wake-ups are
    // requeued while any running turn's prompt stays in flight so its own settle decides
    // (finished => handled, interrupted by this pause => requeued for resume).
    state.store.set_bot_paused(&bot_id, true, Utc::now())?;
    state.pause_bot_wakes_and_interrupt(&bot.id, &bot.session_id);
    let updated = state.store.get_bot(&bot_id)?.unwrap_or(bot);
    state.emit_bot_updated(&updated);
    let status = state.session_status(&updated.session_id, updated.updated_at);
    Ok(Json(to_api_bot_with_status(&updated, &status)))
}

pub async fn resume_bot(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
) -> ApiResult<Json<Bot>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    tracing::info!(bot_id = %bot_id, reason = "api", "resuming paused bot");
    state.store.set_bot_paused(&bot_id, false, Utc::now())?;
    let updated = state.store.get_bot(&bot_id)?.unwrap_or(bot);
    state.emit_bot_updated(&updated);
    let status = state.session_status(&updated.session_id, updated.updated_at);
    Ok(Json(to_api_bot_with_status(&updated, &status)))
}

pub(crate) fn if_none_match_matches(headers: &HeaderMap, expected_etag: &str) -> bool {
    let Some(raw) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    raw.split(',').any(|part| {
        let trimmed = part.trim();
        trimmed == "*"
            || trimmed == expected_etag
            || trimmed.strip_prefix("W/").map(str::trim) == Some(expected_etag)
    })
}

/// Serves a bot's custom avatar image (`GET /api/v1/bots/{bot_id}/avatar`).
pub async fn get_bot_avatar(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let Some((mime, bytes, version)) = state.store.get_bot_avatar(&bot_id)? else {
        return Err(ServerError::not_found(format!(
            "avatar not found for bot: {bot_id}"
        )));
    };
    let etag = format!("\"{version}\"");
    if if_none_match_matches(&headers, &etag) {
        return Ok((
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, "private, max-age=300".to_string()),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            ],
        )
            .into_response());
    }
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, mime),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, "private, max-age=300".to_string()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
        ],
        bytes,
    )
        .into_response())
}

/// Uploads or replaces a bot's custom avatar image (`PUT /api/v1/bots/{bot_id}/avatar`).
/// Accepts raw PNG, JPEG, or WebP bytes (magic-byte sniffed, <= 2 MiB).
pub async fn put_bot_avatar(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Bot>> {
    if state.store.get_bot(&bot_id)?.is_none() {
        return Err(ServerError::not_found(format!("bot not found: {bot_id}")));
    }
    let (mime, version) = validate_avatar_bytes(&body)?;
    let updated_ok = state
        .store
        .set_bot_avatar(&bot_id, mime, &body, &version)?;
    if !updated_ok {
        return Err(ServerError::not_found(format!("bot not found: {bot_id}")));
    }
    let updated = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    state.emit_bot_updated(&updated);
    state.emit_state_change(horsie_api::events::ServerEvent::BotsUpdated(
        horsie_api::events::StateChangePayload::new(
            Some(updated.space_id.clone()),
            Some(updated.id.clone()),
        ),
    ));
    let status = state.session_status(&updated.session_id, updated.updated_at);
    Ok(Json(to_api_bot_with_status(&updated, &status)))
}

/// Clears a bot's custom avatar image (`DELETE /api/v1/bots/{bot_id}/avatar`), reverting to its emoji icon.
pub async fn delete_bot_avatar(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
) -> ApiResult<Json<Bot>> {
    if state.store.get_bot(&bot_id)?.is_none() {
        return Err(ServerError::not_found(format!("bot not found: {bot_id}")));
    }
    state.store.clear_bot_avatar(&bot_id)?;
    let updated = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    state.emit_bot_updated(&updated);
    state.emit_state_change(horsie_api::events::ServerEvent::BotsUpdated(
        horsie_api::events::StateChangePayload::new(
            Some(updated.space_id.clone()),
            Some(updated.id.clone()),
        ),
    ));
    let status = state.session_status(&updated.session_id, updated.updated_at);
    Ok(Json(to_api_bot_with_status(&updated, &status)))
}

pub async fn get_bot_agent_md(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
) -> ApiResult<Json<AgentMdResponse>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    let content = state.store.read_bot_agent_md(&bot);
    Ok(Json(AgentMdResponse::new(bot_id, content)))
}

pub async fn update_bot_agent_md(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
    Json(req): Json<UpdateAgentMdRequest>,
) -> ApiResult<Json<AgentMdResponse>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    state.store.write_bot_agent_md(&bot, &req.content)?;
    state.emit_bot_updated(&bot);
    Ok(Json(AgentMdResponse::new(bot_id, req.content)))
}

pub async fn get_bot_memory(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
) -> ApiResult<Json<MemoryFilesResponse>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    let _ = state.store.ensure_bot_memory(&bot.id, &bot.name);
    let memory_dir = state.store.bot_memory_dir(&bot.id);
    let index_path = state.store.bot_memory_index_path(&bot.id);
    let profile_id = SessionStore::bot_profile_id(&bot.id);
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

pub async fn get_bot_memory_file(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
    Query(query): Query<MemoryFileQuery>,
) -> ApiResult<Json<MemoryFileContentResponse>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    let path = normalize_memory_path(&query.path)
        .map_err(|e| ServerError::bad_request(e.to_string()))?;
    let _ = state.store.ensure_bot_memory(&bot.id, &bot.name);
    let profile_id = SessionStore::bot_profile_id(&bot.id);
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

pub async fn put_bot_memory_file(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
    Json(req): Json<PutMemoryFileRequest>,
) -> ApiResult<Json<MemoryFileContentResponse>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    let path = normalize_memory_path(&req.path)
        .map_err(|e| ServerError::bad_request(e.to_string()))?;
    let profile_id = SessionStore::bot_profile_id(&bot.id);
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

pub async fn delete_bot_memory_file(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
    Query(query): Query<MemoryFileQuery>,
) -> ApiResult<Json<OkResponse>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    let path = normalize_memory_path(&query.path)
        .map_err(|e| ServerError::bad_request(e.to_string()))?;
    let profile_id = SessionStore::bot_profile_id(&bot.id);
    let deleted = state.store.delete_memory_file(&profile_id, &path)?;
    if !deleted {
        return Err(ServerError::not_found(format!(
            "memory file not found: {path}"
        )));
    }
    Ok(Json(OkResponse::new(true)))
}

pub async fn list_bot_inbox(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
    Query(query): Query<ListInboxQuery>,
) -> ApiResult<Json<InboxMessageListResponse>> {
    if state.store.get_bot(&bot_id)?.is_none() {
        return Err(ServerError::not_found(format!("bot not found: {bot_id}")));
    }
    let limit = query.limit.unwrap_or(50);
    let messages = state
        .store
        .list_bot_inbox_messages(&bot_id, query.unread_only, limit)?;
    Ok(Json(InboxMessageListResponse::new(
        messages.iter().map(to_api_inbox_message).collect(),
    )))
}

pub async fn ack_bot_inbox(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
    Json(req): Json<AckInboxRequest>,
) -> ApiResult<Json<AckInboxResponse>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;

    let acked = if req.all.unwrap_or(false) {
        state.store.ack_all_bot_inbox_messages(&bot_id)? as u64
    } else if let Some(ref msg_id) = req.message_id {
        if state.store.ack_bot_inbox_message(&bot_id, msg_id)? {
            1
        } else {
            0
        }
    } else {
        return Err(ServerError::bad_request(
            "provide either messageId or all=true",
        ));
    };

    state.emit_bot_inbox_updated(bot.space_id, bot_id);
    Ok(Json(AckInboxResponse::new(acked)))
}

pub async fn get_bot_inbox_settings(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
) -> ApiResult<Json<BotInboxSettings>> {
    if state.store.get_bot(&bot_id)?.is_none() {
        return Err(ServerError::not_found(format!("bot not found: {bot_id}")));
    }
    let settings = state.store.get_bot_inbox_settings(&bot_id)?;
    Ok(Json(to_api_bot_inbox_settings(&settings)))
}

pub async fn update_bot_inbox_settings(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
    Json(req): Json<UpdateBotInboxSettingsRequest>,
) -> ApiResult<Json<BotInboxSettings>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;

    let updated_settings = state.store.update_bot_inbox_settings(
        &bot_id,
        req.immediate_min_severity.map(from_api_inbox_severity),
        req.digest_interval_secs,
        req.muted_event_types,
        None,
    )?;
    state.emit_bot_inbox_updated(bot.space_id, bot_id);
    Ok(Json(to_api_bot_inbox_settings(&updated_settings)))
}

pub async fn list_bot_schedules(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
    Query(query): Query<ListSchedulesQuery>,
) -> ApiResult<Json<ScheduleListResponse>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    let schedules = state
        .store
        .list_schedules(&bot.session_id, query.include_disabled)?;
    Ok(Json(ScheduleListResponse::new(
        schedules.iter().map(to_api_schedule).collect(),
    )))
}

pub async fn create_bot_schedule(
    State(state): State<Arc<ServerState>>,
    Path(bot_id): Path<String>,
    Json(req): Json<CreateScheduleRequest>,
) -> ApiResult<(StatusCode, Json<ScheduledTask>)> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;

    let prompt = req.prompt.trim();
    if prompt.is_empty() {
        return Err(ServerError::bad_request("schedule prompt cannot be empty"));
    }

    let now = Utc::now();
    let (kind, next_run_at) = if let Some(ref cron_expr) = req.cron {
        let tz = req.timezone.unwrap_or_else(|| "local".to_string());
        let parsed = CronExpr::parse(cron_expr).map_err(ServerError::bad_request)?;
        let next = parsed
            .next_after(now, tz.eq_ignore_ascii_case("utc"))
            .ok_or_else(|| ServerError::bad_request("cron expression has no future occurrences"))?;
        (
            ScheduleKind::Cron {
                expr: cron_expr.clone(),
                timezone: tz,
            },
            Some(next),
        )
    } else if let Some(interval_secs) = req.interval_secs {
        let clamped = interval_secs.max(MIN_INTERVAL_SECS);
        (
            ScheduleKind::Interval {
                interval_secs: clamped,
            },
            Some(now + Duration::seconds(clamped as i64)),
        )
    } else if let Some(ref run_at_str) = req.run_at {
        let dt = DateTime::parse_from_rfc3339(run_at_str)
            .map_err(|e| ServerError::bad_request(format!("invalid runAt timestamp: {e}")))?
            .with_timezone(&Utc);
        (ScheduleKind::Once, Some(dt))
    } else if let Some(delay_secs) = req.delay_secs {
        (
            ScheduleKind::Once,
            Some(now + Duration::seconds(delay_secs as i64)),
        )
    } else {
        return Err(ServerError::bad_request(
            "provide one of delaySecs, runAt, intervalSecs, or cron",
        ));
    };

    let task = DomainScheduledTask {
        id: new_id(),
        session_id: bot.session_id.clone(),
        label: req.label,
        prompt: prompt.to_string(),
        kind,
        next_run_at,
        last_run_at: None,
        run_count: 0,
        max_runs: req.max_runs,
        enabled: true,
        paused_by_bot: false,
        severity: req
            .severity
            .map(from_api_inbox_severity)
            .unwrap_or(InboxSeverity::Urgent),
        created_at: now,
    };

    state.store.create_schedule(&task)?;
    state.emit_bots_updated(Some(bot.space_id), Some(bot_id));
    Ok((StatusCode::CREATED, Json(to_api_schedule(&task))))
}

pub async fn delete_bot_schedule(
    State(state): State<Arc<ServerState>>,
    Path((bot_id, schedule_id)): Path<(String, String)>,
) -> ApiResult<Json<OkResponse>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    let deleted = state
        .store
        .delete_schedule(&bot.session_id, &schedule_id)?;
    if !deleted {
        return Err(ServerError::not_found(format!(
            "schedule not found: {schedule_id}"
        )));
    }
    state.emit_bots_updated(Some(bot.space_id), Some(bot_id));
    Ok(Json(OkResponse::new(true)))
}

pub async fn pause_bot_schedule(
    State(state): State<Arc<ServerState>>,
    Path((bot_id, schedule_id)): Path<(String, String)>,
) -> ApiResult<Json<ScheduledTask>> {
    set_bot_schedule_enabled(state, bot_id, schedule_id, false).await
}

pub async fn resume_bot_schedule(
    State(state): State<Arc<ServerState>>,
    Path((bot_id, schedule_id)): Path<(String, String)>,
) -> ApiResult<Json<ScheduledTask>> {
    set_bot_schedule_enabled(state, bot_id, schedule_id, true).await
}

async fn set_bot_schedule_enabled(
    state: Arc<ServerState>,
    bot_id: String,
    schedule_id: String,
    enabled: bool,
) -> ApiResult<Json<ScheduledTask>> {
    let bot = state
        .store
        .get_bot(&bot_id)?
        .ok_or_else(|| ServerError::not_found(format!("bot not found: {bot_id}")))?;
    let task = state
        .store
        .get_schedule(&bot.session_id, &schedule_id)?
        .ok_or_else(|| ServerError::not_found(format!("schedule not found: {schedule_id}")))?;
    let next_run = if enabled {
        task.next_run_at
            .or_else(|| task.compute_next_run_after(Utc::now(), task.run_count))
    } else {
        task.next_run_at
    };
    state
        .store
        .set_schedule_enabled(&bot.session_id, &schedule_id, enabled, next_run)?;
    let updated = state
        .store
        .get_schedule(&bot.session_id, &schedule_id)?
        .unwrap_or(task);
    state.emit_bots_updated(Some(bot.space_id), Some(bot_id));
    Ok(Json(to_api_schedule(&updated)))
}
