use crate::convert::from_api_approval_decision;
use crate::error::ApiResult;
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::response::sse::{Event, KeepAlive, Sse};
use futures::stream::Stream;
use horsie_api::events::{
    BrokerSubmitResponse, ServerEvent, SubmitApprovalDecisionRequest, SubmitQuestionAnswerRequest,
};
use horsie_core::QuestionAnswer;
use serde::Deserialize;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;

#[derive(Debug, Deserialize, Default)]
pub struct EventsQuery {
    pub space_id: Option<String>,
    pub session_id: Option<String>,
}

fn event_matches_filter(
    event: &ServerEvent,
    space_filter: Option<&str>,
    session_filter: Option<&str>,
) -> bool {
    let (ev_space, ev_session): (Option<&str>, Option<&str>) = match event {
        ServerEvent::TurnStart(e) => (e.space_id.as_deref(), Some(e.session_id.as_str())),
        ServerEvent::MessageAdded(e) => (e.space_id.as_deref(), Some(e.session_id.as_str())),
        ServerEvent::ThinkingDelta(e) => (e.space_id.as_deref(), Some(e.session_id.as_str())),
        ServerEvent::TextDelta(e) => (e.space_id.as_deref(), Some(e.session_id.as_str())),
        ServerEvent::ToolCallStarted(e) => (e.space_id.as_deref(), Some(e.session_id.as_str())),
        ServerEvent::ToolCallFinished(e) => (e.space_id.as_deref(), Some(e.session_id.as_str())),
        ServerEvent::SubagentStarted(e) => (e.space_id.as_deref(), Some(e.session_id.as_str())),
        ServerEvent::SubagentFinished(e) => (e.space_id.as_deref(), Some(e.session_id.as_str())),
        ServerEvent::QuestionAsked(e) => {
            (e.space_id.as_deref(), Some(e.request.session_id.as_str()))
        }
        ServerEvent::QuestionAnswered(e) => (e.space_id.as_deref(), Some(e.session_id.as_str())),
        ServerEvent::ApprovalRequested(e) => {
            (e.space_id.as_deref(), Some(e.request.session_id.as_str()))
        }
        ServerEvent::ApprovalResolved(e) => (e.space_id.as_deref(), Some(e.session_id.as_str())),
        ServerEvent::ToolPolicyEvaluated(e) => {
            (e.space_id.as_deref(), Some(e.session_id.as_str()))
        }
        ServerEvent::Interrupted(e) => (e.space_id.as_deref(), Some(e.session_id.as_str())),
        ServerEvent::TurnEnd(e) => (e.space_id.as_deref(), Some(e.session_id.as_str())),
        ServerEvent::Error(e) => (e.space_id.as_deref(), Some(e.session_id.as_str())),
        ServerEvent::SpacesUpdated(p)
        | ServerEvent::SessionsUpdated(p)
        | ServerEvent::IssuesUpdated(p)
        | ServerEvent::PagesUpdated(p)
        | ServerEvent::BotsUpdated(p)
        | ServerEvent::SettingsUpdated(p) => (p.space_id.as_deref(), None),
        ServerEvent::SessionUpdated(e) => {
            (Some(e.session.space_id.as_str()), Some(e.session.id.as_str()))
        }
        ServerEvent::SessionDeleted(e) => {
            (Some(e.space_id.as_str()), Some(e.session_id.as_str()))
        }
        ServerEvent::IssueUpdated(e) => (Some(e.issue.space_id.as_str()), None),
        ServerEvent::IssueDeleted(e) => (Some(e.space_id.as_str()), None),
        ServerEvent::PageDeleted(e) => (Some(e.space_id.as_str()), None),
        ServerEvent::BotUpdated(e) => (Some(e.bot.space_id.as_str()), None),
        ServerEvent::BotDeleted(e) => (Some(e.space_id.as_str()), None),
        ServerEvent::BotInboxUpdated(e) => (Some(e.space_id.as_str()), None),
        ServerEvent::UserInboxUpdated(e) => (e.space_id.as_deref(), None),
        ServerEvent::InterSpaceMessageCreated(e) => {
            if let Some(target_session) = session_filter {
                let _ = target_session;
                return false;
            }
            if let Some(target_space) = space_filter {
                return e.message.from_space_id == target_space
                    || e.message.to_space_id == target_space;
            }
            return true;
        }
        ServerEvent::CommsFeedItemCreated(e) => {
            if let Some(target_session) = session_filter {
                return e.item.recipient_session_id.as_deref() == Some(target_session);
            }
            if let Some(target_space) = space_filter {
                return e.item.sender_space_id.as_deref() == Some(target_space)
                    || e.item.recipient_space_id.as_deref() == Some(target_space)
                    || e.item.recipient_alias == "@all";
            }
            return true;
        }
    };

    if let Some(target_session) = session_filter {
        if ev_session != Some(target_session) {
            return false;
        }
    }
    if let Some(target_space) = space_filter {
        if let Some(es) = ev_space {
            if es != target_space {
                return false;
            }
        }
    }
    true
}

pub async fn sse_events(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<EventsQuery>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.event_tx.subscribe();
    let space_filter = query.space_id;
    let session_filter = query.session_id;
    let shutdown_fut = state.shutdown.clone().cancelled_owned();

    let stream = futures::StreamExt::take_until(
        BroadcastStream::new(rx).filter_map(move |item| {
            let Ok(event) = item else {
                return None;
            };
            if !event_matches_filter(&event, space_filter.as_deref(), session_filter.as_deref()) {
                return None;
            }
            let Ok(json) = serde_json::to_string(&event) else {
                return None;
            };
            Some(Ok(Event::default().data(json)))
        }),
        shutdown_fut,
    );

    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    )
}

pub async fn submit_question_answer(
    State(state): State<Arc<ServerState>>,
    Path(request_id): Path<String>,
    Json(req): Json<SubmitQuestionAnswerRequest>,
) -> ApiResult<Json<BrokerSubmitResponse>> {
    let pending_request = state.agent.question_broker.get_pending(&request_id);
    let answer = QuestionAnswer {
        question_id: request_id,
        selected_options: req.selected_options,
        freeform_text: req.freeform_text,
        declined: req.declined,
    };
    let delivered = state.agent.question_broker.submit_answer(answer.clone());
    if delivered {
        if let Some(question_req) = pending_request {
            state.record_question_answer_comms_feed_item(&question_req, &answer);
            state.pi.notify_steer(&question_req.session_id);
        }
    }
    Ok(Json(BrokerSubmitResponse::new(delivered)))
}

pub async fn submit_approval_decision(
    State(state): State<Arc<ServerState>>,
    Path(request_id): Path<String>,
    Json(req): Json<SubmitApprovalDecisionRequest>,
) -> ApiResult<Json<BrokerSubmitResponse>> {
    let pending_request = state.agent.approval_broker.get_pending_by_id(&request_id);
    let decision = from_api_approval_decision(req.decision);
    let delivered = state.agent.approval_broker.submit(&request_id, decision);
    if delivered {
        if let Some(approval_req) = pending_request {
            state.pi.notify_steer(&approval_req.session_id);
        }
    }
    Ok(Json(BrokerSubmitResponse::new(delivered)))
}
