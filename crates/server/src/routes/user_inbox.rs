use crate::error::{ApiResult, ServerError};
use crate::runtime::ServerState;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use chrono::Utc;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use horsie_api::user_inbox::{
    AcknowledgeUserInboxItemRequest, AnswerUserInboxItemRequest, ResolveUserInboxItemRequest,
    UserInboxItem, UserInboxListResponse,
};
use horsie_core::{ApprovalDecision, InboxSeverity, QuestionAnswer};
use horsie_extensions::{
    APPROVAL_OPTION_ALLOW_ONCE, APPROVAL_OPTION_ALLOW_SESSION, APPROVAL_OPTION_DENY,
    UserInboxAnswerInput, UserInboxItemRecord, UserInboxItemType, UserInboxStatus,
    UserInboxUrgency, validate_user_inbox_answer,
};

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

    // Reconcile any orphaned open `approval:*` / `question:*` items whose in-memory broker entry
    // is no longer pending BEFORE applying `LIMIT` and reading the response list. Batching all
    // orphan dismissals into a single `IMMEDIATE` transaction avoids per-row lock churn and
    // ensures concurrent `GET /api/v1/user-inbox` requests always observe committed dismissed
    // rows instead of stale `open` snapshots.
    let open_transients = state
        .store
        .list_open_transient_user_inbox_items(space_filter)?;
    let orphan_ids: Vec<String> = open_transients
        .into_iter()
        .filter_map(|(id, key)| {
            let is_orphan = if let Some(approval_id) = key.strip_prefix("approval:") {
                state
                    .agent
                    .approval_broker
                    .get_pending_by_id(approval_id)
                    .is_none()
            } else if let Some(question_id) = key.strip_prefix("question:") {
                state
                    .agent
                    .question_broker
                    .get_pending_by_id(question_id)
                    .is_none()
            } else {
                false
            };
            is_orphan.then_some(id)
        })
        .collect();

    if !orphan_ids.is_empty() {
        match state
            .store
            .dismiss_open_user_inbox_items_by_ids(&orphan_ids, Some("No longer pending"))
        {
            Ok(dismissed) => {
                for d in dismissed {
                    state.emit_user_inbox_updated(Some(d.id), Some(d.space_id));
                }
            }
            Err(err) => {
                tracing::warn!(
                    count = orphan_ids.len(),
                    error = %err,
                    "failed to self-heal orphaned transient user inbox items"
                );
            }
        }
    }

    let raw_items =
        state
            .store
            .list_user_inbox_items(status_filter, space_filter, urgency_filter, query.limit)?;
    let items = raw_items
        .iter()
        .map(|item| state.to_api_user_inbox_item(item))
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

    let (item, was_open) = state
        .store
        .resolve_user_inbox_item_with_transition(&item_id, None, status, req.note.as_deref())?;

    state.emit_user_inbox_updated(Some(item.id.clone()), Some(item.space_id.clone()));
    deliver_user_inbox_resolution(&state, &item, was_open, ResolutionAction::Resolved);

    Ok(Json(state.to_api_user_inbox_item(&item)))
}

/// How an item left `open`; decides the Comms label, bot event text and severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolutionAction {
    /// Legacy `POST /resolve` (done / dismissed), or a legacy item answered Done / Not now.
    Resolved,
    /// Every question of a `question` item answered.
    Answered,
    /// `fyi` item acknowledged ("Got it").
    Acknowledged,
}

impl ResolutionAction {
    fn as_str(self) -> &'static str {
        match self {
            Self::Resolved => "resolved",
            Self::Answered => "answered",
            Self::Acknowledged => "acknowledged",
        }
    }
}

/// Human-readable answer lines (`- prompt: Label, Label — other text`).
fn format_answer_lines(item: &UserInboxItemRecord) -> Vec<String> {
    item.answers
        .iter()
        .map(|a| {
            let prompt = item
                .questions
                .iter()
                .find(|q| q.id == a.question_id)
                .map(|q| q.prompt.as_str())
                .unwrap_or(a.question_id.as_str());
            let mut parts = Vec::new();
            if !a.option_labels.is_empty() {
                parts.push(a.option_labels.join(", "));
            }
            if let Some(ref other) = a.other_text {
                parts.push(format!("Other: {other}"));
            }
            format!("- {prompt}: {}", parts.join(" — "))
        })
        .collect()
}

/// Structured `answers` for the `user_inbox_resolved` bot event.
fn answers_json(item: &UserInboxItemRecord) -> serde_json::Value {
    serde_json::Value::Array(
        item.answers
            .iter()
            .map(|a| {
                json!({
                    "question_id": a.question_id,
                    "prompt": item
                        .questions
                        .iter()
                        .find(|q| q.id == a.question_id)
                        .map(|q| q.prompt.clone()),
                    "option_ids": a.option_ids,
                    "option_labels": a.option_labels,
                    "other_text": a.other_text,
                })
            })
            .collect(),
    )
}

/// Mirrors a resolution into Comms (only on the `open` → resolved transition) and delivers the
/// `user_inbox_resolved` event (structured answers + note) to the originating maintainer, or
/// the space's maintainer as a fallback.
fn deliver_user_inbox_resolution(
    state: &Arc<ServerState>,
    item: &UserInboxItemRecord,
    was_open: bool,
    action: ResolutionAction,
) {
    let status = item.status;
    // Old clients only know Done/Dismiss: "Done" on an FYI is its "Got it", on every path.
    let action = if action == ResolutionAction::Resolved
        && item.item_type == UserInboxItemType::Fyi
        && status == UserInboxStatus::Done
    {
        ResolutionAction::Acknowledged
    } else {
        action
    };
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
        let label = match (action, status) {
            (ResolutionAction::Acknowledged, _) => "Acknowledged",
            (ResolutionAction::Answered, UserInboxStatus::Done) => "Answered",
            (_, UserInboxStatus::Done) => "Done",
            (_, UserInboxStatus::Dismissed) => "Dismissed",
            (_, UserInboxStatus::Open) => "Open",
        };
        let mut comms_body = format!("**{label}:** {}", item.title.trim());
        if action == ResolutionAction::Answered {
            let lines = format_answer_lines(item);
            if !lines.is_empty() {
                comms_body.push_str("\n\n");
                comms_body.push_str(&lines.join("\n"));
            }
        }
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
        let has_user_answers = !item.legacy
            && item.item_type == UserInboxItemType::Question
            && !item.answers.is_empty();
        let severity = if item.resolution_note.is_some() {
            InboxSeverity::Urgent
        } else if action == ResolutionAction::Acknowledged {
            // A bare "Got it" on an FYI needs no follow-up: ride along with the next wake.
            InboxSeverity::Low
        } else if item.urgency.is_high_priority() || has_user_answers {
            InboxSeverity::Urgent
        } else {
            InboxSeverity::Info
        };
        let action_word = match (action, status) {
            (ResolutionAction::Acknowledged, _) => "acknowledged",
            (ResolutionAction::Answered, UserInboxStatus::Done) => "answered",
            (_, UserInboxStatus::Done) => "done",
            (_, UserInboxStatus::Dismissed) => "dismissed",
            (_, UserInboxStatus::Open) => "open",
        };
        let title = format!("User inbox item {action_word}: {}", item.title);
        let mut body = if (action, status) == (ResolutionAction::Answered, UserInboxStatus::Done) {
            format!("The user answered inbox item \"{}\" ({}).", item.title, item.id)
        } else {
            format!(
                "The user marked inbox item \"{}\" ({}) as {action_word}.",
                item.title, item.id
            )
        };
        if has_user_answers {
            body.push_str("\n\nAnswers:\n");
            body.push_str(&format_answer_lines(item).join("\n"));
        }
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
            "type": item.item_type.as_str(),
            "legacy": item.legacy,
            "action": action.as_str(),
            "acknowledged": action == ResolutionAction::Acknowledged,
            "complete": item.all_questions_answered(),
            "answers": answers_json(item),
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
}

/// `POST /api/v1/user-inbox/{id}/answer`: saves answers to one or more questions. The item
/// resolves once every question is answered, which delivers `user_inbox_resolved` (with the
/// structured answers) to the creating maintainer. System approval / `ask_user` items are
/// answered through their pending prompt, so the waiting turn receives the answer exactly as
/// from the session view.
pub async fn answer_user_inbox_item(
    State(state): State<Arc<ServerState>>,
    Path(item_id): Path<String>,
    Json(req): Json<AnswerUserInboxItemRequest>,
) -> ApiResult<Json<UserInboxItem>> {
    let inputs: Vec<UserInboxAnswerInput> = req
        .answers
        .into_iter()
        .map(crate::convert::from_api_user_inbox_answer_input)
        .collect();
    let existing = state
        .store
        .get_user_inbox_item(&item_id)?
        .ok_or_else(|| ServerError::not_found(format!("user inbox item not found: {item_id}")))?;

    if existing.is_transient() {
        answer_transient_user_inbox_item(&state, &existing, &inputs, req.note.as_deref())?;
        let item = state
            .store
            .get_user_inbox_item(&item_id)?
            .ok_or_else(|| ServerError::not_found(format!("user inbox item not found: {item_id}")))?;
        return Ok(Json(state.to_api_user_inbox_item(&item)));
    }

    let (item, resolved) =
        state
            .store
            .answer_user_inbox_item(&item_id, None, &inputs, req.note.as_deref())?;
    state.emit_user_inbox_updated(Some(item.id.clone()), Some(item.space_id.clone()));
    if resolved {
        let action = if item.legacy {
            ResolutionAction::Resolved
        } else {
            ResolutionAction::Answered
        };
        deliver_user_inbox_resolution(&state, &item, true, action);
    }
    Ok(Json(state.to_api_user_inbox_item(&item)))
}

/// Routes an inbox answer for a system approval / `ask_user` item to its broker (the same path
/// as `POST /approvals/{id}/decision` and `/questions/{id}/answer`). Only if the broker accepts
/// it is the structured answer recorded on the item; a 409 records nothing.
fn answer_transient_user_inbox_item(
    state: &Arc<ServerState>,
    item: &UserInboxItemRecord,
    inputs: &[UserInboxAnswerInput],
    note: Option<&str>,
) -> Result<(), ServerError> {
    let note = note.map(str::trim).filter(|n| !n.is_empty());
    // A closed system prompt is "no longer pending" (answered elsewhere, timed out, expired on
    // restart): the same 409 as a broker that no longer has it, whichever closed it first.
    if item.status != UserInboxStatus::Open {
        return Err(ServerError::conflict(format!(
            "this prompt is no longer pending (item is {})",
            item.status.as_str()
        )));
    }
    if item.legacy || item.unknown_format {
        return Err(ServerError::bad_request(
            "this prompt has no structured question; answer it in its session",
        ));
    }
    let [input] = inputs else {
        return Err(ServerError::bad_request(
            "system prompts take exactly one answer",
        ));
    };
    let answer = validate_user_inbox_answer(&item.questions, input)?;
    let key = item.dedup_key.as_deref().unwrap_or_default();
    let no_longer_pending = || ServerError::conflict("this prompt is no longer pending");

    if let Some(approval_id) = key.strip_prefix("approval:") {
        let decision = match answer.option_ids.first().map(String::as_str) {
            Some(APPROVAL_OPTION_ALLOW_ONCE | APPROVAL_OPTION_ALLOW_SESSION) if note.is_some() => {
                return Err(ServerError::bad_request(
                    "a note can only go with 'deny' (it becomes the denial reason)",
                ));
            }
            Some(APPROVAL_OPTION_ALLOW_ONCE) => ApprovalDecision::AllowOnce,
            Some(APPROVAL_OPTION_ALLOW_SESSION) => ApprovalDecision::AllowForSession,
            // Same default reason as the web inbox's inline Deny button.
            Some(APPROVAL_OPTION_DENY) => {
                ApprovalDecision::Deny(note.unwrap_or("User denied").to_string())
            }
            _ => return Err(ServerError::bad_request("pick allow_once, allow_session or deny")),
        };
        let pending = state.agent.approval_broker.get_pending_by_id(approval_id);
        // The broker decides who wins (inbox vs. session view); record only an accepted answer.
        if !state.agent.approval_broker.submit(approval_id, decision) {
            return Err(no_longer_pending());
        }
        if let Some(pending) = pending {
            state.pi.notify_steer(&pending.session_id);
        }
        let recorded = UserInboxAnswerInput {
            other_text: note.map(str::to_string),
            ..input.clone()
        };
        record_accepted_answer(state, &item.id, recorded, "Approval resolved");
    } else if let Some(question_id) = key.strip_prefix("question:") {
        if note.is_some() {
            return Err(ServerError::bad_request(
                "ask_user prompts take no note; put free text in otherText",
            ));
        }
        let qa = QuestionAnswer {
            question_id: question_id.to_string(),
            selected_options: answer.option_ids.clone(),
            freeform_text: answer.other_text.clone(),
            declined: false,
        };
        let pending = state.agent.question_broker.get_pending(question_id);
        if !state.agent.question_broker.submit_answer(qa.clone()) {
            return Err(no_longer_pending());
        }
        if let Some(pending) = pending {
            state.record_question_answer_comms_feed_item(&pending, &qa);
            state.pi.notify_steer(&pending.session_id);
        }
        record_accepted_answer(state, &item.id, input.clone(), "Question answered");
    }
    Ok(())
}

/// Records the inbox answer the broker just ACCEPTED on the item, overwriting whatever the
/// event loop's close (on `ApprovalResolved` / `QuestionAnswered`) may already have written,
/// since the inbox answer is more precise (e.g. carries the deny note). On a 409 nothing is
/// recorded here, so the event loop's close records the answer that actually won.
fn record_accepted_answer(
    state: &Arc<ServerState>,
    item_id: &str,
    answer: UserInboxAnswerInput,
    note: &str,
) {
    match state
        .store
        .record_transient_user_inbox_answer(item_id, &answer, Some(note))
    {
        Ok(Some(item)) => state.emit_user_inbox_updated(Some(item.id), Some(item.space_id)),
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(item_id = %item_id, error = %err, "failed to record answered prompt")
        }
    }
}

/// `POST /api/v1/user-inbox/{id}/acknowledge`: "Got it" for `fyi` items (body optional:
/// `{"note": "..."}`). Idempotent: acknowledging a resolved item returns it unchanged.
pub async fn acknowledge_user_inbox_item(
    State(state): State<Arc<ServerState>>,
    Path(item_id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<UserInboxItem>> {
    let note = if body.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        serde_json::from_slice::<AcknowledgeUserInboxItemRequest>(&body)
            .map_err(|e| ServerError::bad_request(format!("invalid acknowledge body: {e}")))?
            .note
    };
    let existing = state
        .store
        .get_user_inbox_item(&item_id)?
        .ok_or_else(|| ServerError::not_found(format!("user inbox item not found: {item_id}")))?;
    if existing.item_type != UserInboxItemType::Fyi {
        return Err(ServerError::bad_request(
            "only 'fyi' items can be acknowledged; answer 'question' items via /answer",
        ));
    }
    if existing.status != UserInboxStatus::Open {
        return Ok(Json(state.to_api_user_inbox_item(&existing)));
    }
    let (item, was_open) = state.store.resolve_user_inbox_item_with_transition(
        &item_id,
        None,
        UserInboxStatus::Done,
        note.as_deref(),
    )?;
    state.emit_user_inbox_updated(Some(item.id.clone()), Some(item.space_id.clone()));
    if was_open {
        deliver_user_inbox_resolution(&state, &item, true, ResolutionAction::Acknowledged);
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
