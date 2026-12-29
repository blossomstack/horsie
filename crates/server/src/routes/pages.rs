use crate::error::{ApiResult, ServerError};
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::{Path, Query, State};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use ti_api::common::OkResponse;
use ti_core::ContentBlock;
use ti_extensions::{
    PageBlockResponse, PageRecord, PageStatus, PageSummary, format_page_submission_summary,
};

#[derive(Debug, Deserialize, Default)]
pub struct ListPagesQuery {
    pub session_id: Option<String>,
    pub status: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ListPagesResponse {
    pub pages: Vec<PageSummary>,
}

#[derive(Debug, Deserialize)]
pub struct SavePageResponsesRequest {
    pub responses: BTreeMap<String, PageBlockResponse>,
}

#[derive(Debug, Deserialize, Default)]
pub struct SubmitPageRequest {
    #[serde(default)]
    pub responses: Option<BTreeMap<String, PageBlockResponse>>,
    #[serde(default)]
    pub notify_session: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct SubmitPageResponse {
    pub page: PageRecord,
    pub notified_session: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
}

pub async fn list_space_pages(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
    Query(query): Query<ListPagesQuery>,
) -> ApiResult<Json<ListPagesResponse>> {
    if state.store.get_space(&space_id)?.is_none() {
        return Err(ServerError::not_found(format!("space not found: {space_id}")));
    }
    let session_filter = query
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let status_filter = match query
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(raw) => Some(PageStatus::parse(raw).ok_or_else(|| {
            ServerError::bad_request(format!(
                "invalid status '{raw}': expected open, submitted, or archived"
            ))
        })?),
    };
    let pages = state
        .store
        .list_pages(&space_id, session_filter, status_filter)?;
    Ok(Json(ListPagesResponse { pages }))
}

pub async fn get_page(
    State(state): State<Arc<ServerState>>,
    Path(page_id): Path<String>,
) -> ApiResult<Json<PageRecord>> {
    let page = state
        .store
        .get_page(&page_id)?
        .ok_or_else(|| ServerError::not_found(format!("page not found: {page_id}")))?;
    Ok(Json(page))
}

pub async fn save_page_responses(
    State(state): State<Arc<ServerState>>,
    Path(page_id): Path<String>,
    Json(req): Json<SavePageResponsesRequest>,
) -> ApiResult<Json<PageRecord>> {
    let page = state.store.save_page_responses(&page_id, req.responses)?;
    state.emit_pages_updated(Some(page.space_id.clone()), Some(page.id.clone()));
    Ok(Json(page))
}

pub async fn submit_page(
    State(state): State<Arc<ServerState>>,
    Path(page_id): Path<String>,
    body: Option<Json<SubmitPageRequest>>,
) -> ApiResult<Json<SubmitPageResponse>> {
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let page = state.store.submit_page_responses(&page_id, req.responses)?;
    state.emit_pages_updated(Some(page.space_id.clone()), Some(page.id.clone()));

    let should_notify = req.notify_session.unwrap_or(true);
    let mut notified_session = false;
    let mut message_id = None;
    let mut delivery = None;

    if should_notify {
        let summary_text = format_page_submission_summary(&page);
        match state.send_or_queue_content_message_with_delivery(
            &page.session_id,
            vec![ContentBlock::Text { text: summary_text }],
            None,
            false,
            None,
        ) {
            Ok((mid, _queued, mode)) => {
                notified_session = true;
                message_id = Some(mid);
                delivery = Some(mode.as_str().to_string());
            }
            Err(err) => {
                tracing::warn!(
                    page_id = %page.id,
                    session_id = %page.session_id,
                    error = %err,
                    "page submitted but failed to notify owning session"
                );
            }
        }
    }

    Ok(Json(SubmitPageResponse {
        page,
        notified_session,
        message_id,
        delivery,
    }))
}

pub async fn reopen_page(
    State(state): State<Arc<ServerState>>,
    Path(page_id): Path<String>,
) -> ApiResult<Json<PageRecord>> {
    let page = state.store.reopen_page(&page_id)?;
    state.emit_pages_updated(Some(page.space_id.clone()), Some(page.id.clone()));
    Ok(Json(page))
}

pub async fn delete_page(
    State(state): State<Arc<ServerState>>,
    Path(page_id): Path<String>,
) -> ApiResult<Json<OkResponse>> {
    let Some(space_id) = state.store.delete_page(&page_id)? else {
        return Err(ServerError::not_found(format!("page not found: {page_id}")));
    };
    state.emit_page_deleted(space_id, page_id);
    Ok(Json(OkResponse::new(true)))
}
