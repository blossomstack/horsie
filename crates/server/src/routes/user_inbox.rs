use crate::convert::to_api_user_inbox_item;
use crate::error::{ApiResult, ServerError};
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::{Path, Query, State};
use chrono::Utc;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use horsie_api::user_inbox::{ResolveUserInboxItemRequest, UserInboxItem, UserInboxListResponse};
use horsie_core::InboxSeverity;
use horsie_extensions::{UserInboxStatus, UserInboxUrgency};

#[derive(Debug, Deserialize, Default)]
pub struct ListUserInboxQuery {
    pub status: Option<String>,
    pub space_id: Option<String>,
    pub urgency: Option<String>,
    pub limit: Option<usize>,
}

pub async fn list_user_inbox(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<ListUserInboxQuery>,
) -> ApiResult<Json<UserInboxListResponse>> {
    let status_filter = match query
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(raw) if raw.eq_ignore_ascii_case("all") => None,
        Some(raw) => Some(UserInboxStatus::parse(raw).ok_or_else(|| {
            ServerError::bad_request(format!(
                "invalid status '{raw}': expected open, done, dismissed, or all"
            ))
        })?),
    };

    let space_filter = query
        .space_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let urgency_filter = match query
        .urgency
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(raw) => Some(UserInboxUrgency::parse(raw).ok_or_else(|| {
            ServerError::bad_request(format!(
                "invalid urgency '{raw}': expected low, normal, high, or urgent"
            ))
        })?),
    };

    let items = state
        .store
        .list_user_inbox_items(status_filter, space_filter, urgency_filter, query.limit)?
        .iter()
        .map(to_api_user_inbox_item)
        .collect();
    let open_count = state.store.count_open_user_inbox_items(space_filter)?;

    Ok(Json(UserInboxListResponse::new(items, open_count)))
}

pub async fn resolve_user_inbox_item(
    State(state): State<Arc<ServerState>>,
    Path(item_id): Path<String>,
    Json(req): Json<ResolveUserInboxItemRequest>,
) -> ApiResult<Json<UserInboxItem>> {
    let status = UserInboxStatus::parse(&req.status).ok_or_else(|| {
        ServerError::bad_request(format!(
            "invalid status '{}': expected done or dismissed",
            req.status
        ))
    })?;
    if !matches!(status, UserInboxStatus::Done | UserInboxStatus::Dismissed) {
        return Err(ServerError::bad_request(
            "resolve status must be 'done' or 'dismissed'",
        ));
    }

    let item = state
        .store
        .resolve_user_inbox_item(&item_id, None, status, req.note.as_deref())?;

    state.emit_user_inbox_updated(Some(item.id.clone()), Some(item.space_id.clone()));

    // Notify originating maintainer (or fallback to space's maintainer bot) so it wakes up and continues unblocked work.
    let target_bot_id = item.bot_id.clone().or_else(|| {
        state
            .store
            .get_space_bot(&item.space_id)
            .ok()
            .flatten()
            .map(|b| b.id)
    });

    if let Some(bot_id) = target_bot_id {
        let severity = if item.resolution_note.is_some() || item.urgency.is_high_priority() {
            InboxSeverity::Urgent
        } else {
            InboxSeverity::Info
        };
        let action_word = match status {
            UserInboxStatus::Done => "done",
            UserInboxStatus::Dismissed => "dismissed",
            UserInboxStatus::Open => "open",
        };
        let title = format!("User inbox item {action_word}: {}", item.title);
        let mut body = format!(
            "The user marked inbox item \"{}\" ({}) as {action_word}.",
            item.title, item.id
        );
        if let Some(ref note) = item.resolution_note {
            body.push_str(&format!("\n\nUser note:\n{note}"));
        }
        if let Some(ref link) = item.link {
            body.push_str(&format!("\n\nLink: {link}"));
        }
        let metadata_json = json!({
            "event": "user_inbox_resolved",
            "item_id": item.id,
            "space_id": item.space_id,
            "status": item.status.as_str(),
            "kind": item.kind.as_str(),
            "urgency": item.urgency.as_str(),
            "title": item.title,
            "note": item.resolution_note,
            "link": item.link,
        })
        .to_string();

        if let Ok(Some(_)) = state.store.enqueue_bot_inbox_message(
            &bot_id,
            "user",
            "user_inbox_resolved",
            severity,
            &title,
            &body,
            &metadata_json,
        ) {
            state.emit_bot_inbox_updated(item.space_id.clone(), bot_id);
            state.process_bot_inbox_wakeups(Utc::now());
        }
    }

    Ok(Json(to_api_user_inbox_item(&item)))
}

pub async fn reopen_user_inbox_item(
    State(state): State<Arc<ServerState>>,
    Path(item_id): Path<String>,
) -> ApiResult<Json<UserInboxItem>> {
    let item = state.store.reopen_user_inbox_item(&item_id, None)?;
    state.emit_user_inbox_updated(Some(item.id.clone()), Some(item.space_id.clone()));
    Ok(Json(to_api_user_inbox_item(&item)))
}
