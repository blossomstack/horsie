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

    let raw_items =
        state
            .store
            .list_user_inbox_items(status_filter, space_filter, urgency_filter, query.limit)?;
    let mut items = Vec::with_capacity(raw_items.len());
    for item in raw_items {
        let orphan_key = if item.status == UserInboxStatus::Open {
            item.dedup_key.as_deref().and_then(|key| {
                if let Some(approval_id) = key.strip_prefix("approval:") {
                    if state
                        .agent
                        .approval_broker
                        .get_pending_by_id(approval_id)
                        .is_none()
                    {
                        return Some(key);
                    }
                } else if let Some(question_id) = key.strip_prefix("question:") {
                    if state
                        .agent
                        .question_broker
                        .get_pending_by_id(question_id)
                        .is_none()
                    {
                        return Some(key);
                    }
                }
                None
            })
        } else {
            None
        };

        if let Some(dedup_key) = orphan_key {
            match state
                .store
                .dismiss_user_inbox_by_dedup_key(dedup_key, Some("No longer pending"))
            {
                Ok(dismissed) => {
                    let mut updated_self = None;
                    for d in dismissed {
                        state.emit_user_inbox_updated(Some(d.id.clone()), Some(d.space_id.clone()));
                        if d.id == item.id {
                            updated_self = Some(d);
                        }
                    }
                    if status_filter == Some(UserInboxStatus::Open) {
                        continue;
                    }
                    if let Some(updated) = updated_self {
                        items.push(state.to_api_user_inbox_item(&updated));
                        continue;
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        item_id = %item.id,
                        dedup_key = %dedup_key,
                        error = %err,
                        "failed to self-heal orphaned transient user inbox item"
                    );
                }
            }
        }

        items.push(state.to_api_user_inbox_item(&item));
    }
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

    let (item, was_open) = state
        .store
        .resolve_user_inbox_item_with_transition(&item_id, None, status, req.note.as_deref())?;

    state.emit_user_inbox_updated(Some(item.id.clone()), Some(item.space_id.clone()));

    let target_bot = item
        .bot_id
        .as_deref()
        .and_then(|id| state.store.get_bot(id).ok().flatten())
        .or_else(|| state.store.get_space_bot(&item.space_id).ok().flatten());

    if was_open {
        let (space_name, _sender_icon) =
            crate::horsie_message_user_tool::resolve_space_comms_sender(
                &state.store,
                &item.space_id,
            );
        let label = match status {
            UserInboxStatus::Done => "Done",
            UserInboxStatus::Dismissed => "Dismissed",
            UserInboxStatus::Open => "Open",
        };
        let mut comms_body = format!("**{label}:** {}", item.title.trim());
        if let Some(ref note) = item.resolution_note {
            let trimmed_note = note.trim();
            if !trimmed_note.is_empty() {
                comms_body.push_str("\n\n");
                comms_body.push_str(trimmed_note);
            }
        }
        let record = horsie_extensions::CommsFeedItemRecord {
            id: horsie_core::new_id(),
            source_kind: "user_to_maintainer".to_string(),
            created_at: Utc::now().to_rfc3339(),
            sender_type: "user".to_string(),
            sender_name: "You".to_string(),
            sender_icon: None,
            sender_space_id: None,
            sender_space_name: None,
            recipient_alias: format!("@{space_name}"),
            recipient_space_id: Some(item.space_id.clone()),
            recipient_space_name: Some(space_name),
            recipient_session_id: target_bot.as_ref().map(|b| b.session_id.clone()),
            recipient_session_title: None,
            subject: None,
            body: comms_body,
            kind: None,
            thread_id: None,
            hop_count: None,
            attachments: Vec::new(),
            routed_by: None,
        };
        if let Err(err) = state.store.insert_comms_feed_item(&record) {
            tracing::warn!(
                item_id = %item.id,
                space_id = %item.space_id,
                error = %err,
                "failed to mirror user inbox resolution into comms"
            );
        } else {
            state.emit_comms_feed_item_created(&record);
        }
    }

    // Notify originating maintainer (or fallback to space's maintainer bot) so it wakes up and continues unblocked work.
    let target_bot_id = target_bot.as_ref().map(|b| b.id.clone());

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

    Ok(Json(state.to_api_user_inbox_item(&item)))
}

pub async fn reopen_user_inbox_item(
    State(state): State<Arc<ServerState>>,
    Path(item_id): Path<String>,
) -> ApiResult<Json<UserInboxItem>> {
    let item = state.store.reopen_user_inbox_item(&item_id, None)?;
    state.emit_user_inbox_updated(Some(item.id.clone()), Some(item.space_id.clone()));
    Ok(Json(state.to_api_user_inbox_item(&item)))
}
