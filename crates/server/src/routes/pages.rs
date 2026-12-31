use crate::convert::{from_api_page_responses, to_api_page, to_api_page_summary};
use crate::error::{ApiResult, ServerError};
use crate::routes::bots::if_none_match_matches;
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use std::sync::Arc;
use horsie_api::common::OkResponse;
use horsie_api::pages::{
    Page, PageListResponse, SavePageResponsesRequest, SubmitPageRequest, SubmitPageResponse,
};
use horsie_core::ContentBlock;
use horsie_extensions::{PageStatus, format_page_submission_summary};

#[derive(Debug, Deserialize, Default)]
pub struct ListPagesQuery {
    pub session_id: Option<String>,
    pub status: Option<String>,
}

pub async fn list_space_pages(
    State(state): State<Arc<ServerState>>,
    Path(space_id): Path<String>,
    Query(query): Query<ListPagesQuery>,
) -> ApiResult<Json<PageListResponse>> {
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
        .list_pages(&space_id, session_filter, status_filter)?
        .iter()
        .map(to_api_page_summary)
        .collect();
    Ok(Json(PageListResponse::new(pages)))
}

pub async fn get_page(
    State(state): State<Arc<ServerState>>,
    Path(page_id): Path<String>,
) -> ApiResult<Json<Page>> {
    let page = state
        .store
        .get_page(&page_id)?
        .ok_or_else(|| ServerError::not_found(format!("page not found: {page_id}")))?;
    Ok(Json(to_api_page(&page)))
}

pub async fn save_page_responses(
    State(state): State<Arc<ServerState>>,
    Path(page_id): Path<String>,
    Json(req): Json<SavePageResponsesRequest>,
) -> ApiResult<Json<Page>> {
    let responses = from_api_page_responses(req.responses);
    let page = state.store.save_page_responses(&page_id, responses)?;
    state.emit_pages_updated(Some(page.space_id.clone()), Some(page.id.clone()));
    Ok(Json(to_api_page(&page)))
}

pub async fn submit_page(
    State(state): State<Arc<ServerState>>,
    Path(page_id): Path<String>,
    body: Option<Json<SubmitPageRequest>>,
) -> ApiResult<Json<SubmitPageResponse>> {
    let req = body.map(|Json(r)| r);
    let responses = req
        .as_ref()
        .and_then(|r| r.responses.clone())
        .map(from_api_page_responses);
    let should_notify = req
        .as_ref()
        .and_then(|r| r.notify_session)
        .unwrap_or(true);

    let page = state.store.submit_page_responses(&page_id, responses)?;
    state.emit_pages_updated(Some(page.space_id.clone()), Some(page.id.clone()));

    for page_link in [
        format!("horsie://page/{}", page.id),
        format!("ti://page/{}", page.id),
    ] {
        if let Ok(resolved_items) = state
            .store
            .auto_resolve_user_inbox_items_by_link(&page_link, Some("Page submitted"))
        {
            for item in resolved_items {
                state.emit_user_inbox_updated(Some(item.id), Some(item.space_id));
            }
        }
    }

    let mut notified_session = false;
    let mut message_id = None;
    let mut delivery = None;

    if should_notify {
        let summary_text = format_page_submission_summary(&page);
        match state.send_or_queue_content_message_with_origin(
            &page.session_id,
            vec![ContentBlock::Text { text: summary_text }],
            None,
            false,
            None,
            Some(horsie_core::MESSAGE_ORIGIN_HUMAN),
        ) {
            Ok((mid, _queued, mode, _created_at)) => {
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

    Ok(Json(SubmitPageResponse::new(
        to_api_page(&page),
        notified_session,
        message_id,
        delivery,
    )))
}

pub async fn reopen_page(
    State(state): State<Arc<ServerState>>,
    Path(page_id): Path<String>,
) -> ApiResult<Json<Page>> {
    let page = state.store.reopen_page(&page_id)?;
    state.emit_pages_updated(Some(page.space_id.clone()), Some(page.id.clone()));
    Ok(Json(to_api_page(&page)))
}

/// Soft-archives a page (`status = 'archived'`), keeping it and its responses.
pub async fn archive_page(
    State(state): State<Arc<ServerState>>,
    Path(page_id): Path<String>,
) -> ApiResult<Json<Page>> {
    let page = state.store.archive_page(&page_id, None)?;
    state.emit_pages_updated(Some(page.space_id.clone()), Some(page.id.clone()));
    Ok(Json(to_api_page(&page)))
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

/// Serves a hosted image asset belonging to a page (`GET /api/v1/pages/{page_id}/assets/{asset_id}`).
pub async fn get_page_asset(
    State(state): State<Arc<ServerState>>,
    Path((page_id, asset_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let Some(asset) = state.store.get_page_asset(&page_id, &asset_id)? else {
        return Err(ServerError::not_found(format!(
            "page asset not found: {page_id}/{asset_id}"
        )));
    };
    let sha_prefix = &asset.sha256[..16.min(asset.sha256.len())];
    let etag = format!("\"{sha_prefix}\"");
    if if_none_match_matches(&headers, &etag) {
        return Ok((
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, "private, max-age=3600".to_string()),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            ],
        )
            .into_response());
    }
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, asset.mime_type),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, "private, max-age=3600".to_string()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
        ],
        asset.bytes,
    )
        .into_response())
}
