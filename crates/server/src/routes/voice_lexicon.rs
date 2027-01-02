//! HTTP routes for the opt-in `voice_lexicon` module (#HorsieDev/265).

use crate::error::{ApiResult, ServerError};
use crate::voice_lexicon::{
    DEFAULT_MAX_HOTWORDS, DEFAULT_MAX_TERMS, LexiconQuery, VoiceLexiconError, VoiceLexiconService,
};
use axum::Json;
use axum::extract::{Query, State};
use horsie_api::common::OkResponse;
use horsie_api::voice_lexicon::{
    RecordVoiceConfusionRequest, UpdateVoiceLexiconSettingsRequest, VoiceConfusion,
    VoiceLexiconResponse, VoiceLexiconSettingsResponse,
};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Debug, Deserialize)]
pub struct GetVoiceLexiconQuery {
    pub space_id: Option<String>,
    pub session_id: Option<String>,
    pub max_hotwords: Option<usize>,
    pub max_terms: Option<usize>,
}

fn require_service(
    service: Option<Arc<VoiceLexiconService>>,
) -> ApiResult<Arc<VoiceLexiconService>> {
    service.ok_or_else(|| ServerError::service_unavailable("voice lexicon service is unavailable"))
}

fn map_lexicon_error(err: VoiceLexiconError) -> ServerError {
    match err {
        VoiceLexiconError::Disabled => ServerError::conflict(err.to_string()),
        VoiceLexiconError::Invalid(msg) => ServerError::bad_request(msg),
        VoiceLexiconError::NotFound(msg) => ServerError::not_found(msg),
        VoiceLexiconError::Storage(e) => ServerError::from(e),
    }
}

/// `GET /api/v1/voice/lexicon?space_id=<opt>&session_id=<opt>&max_hotwords=32&max_terms=500`
pub async fn get_lexicon(
    State(service): State<Option<Arc<VoiceLexiconService>>>,
    Query(q): Query<GetVoiceLexiconQuery>,
) -> ApiResult<Json<VoiceLexiconResponse>> {
    let svc = require_service(service)?;
    let query = LexiconQuery {
        space_id: q.space_id,
        session_id: q.session_id,
        max_hotwords: q.max_hotwords.unwrap_or(DEFAULT_MAX_HOTWORDS),
        max_terms: q.max_terms.unwrap_or(DEFAULT_MAX_TERMS),
    };
    let resp = svc.get_lexicon(query).await?;
    Ok(Json(resp))
}

/// `POST /api/v1/voice/confusions`
pub async fn record_confusion(
    State(service): State<Option<Arc<VoiceLexiconService>>>,
    Json(req): Json<RecordVoiceConfusionRequest>,
) -> ApiResult<Json<VoiceConfusion>> {
    let svc = require_service(service)?;
    let confusion = svc
        .record_confusion(req.heard, req.intended, req.space_id)
        .await
        .map_err(map_lexicon_error)?;
    Ok(Json(confusion))
}

/// `PATCH /api/v1/voice/lexicon/settings`
pub async fn update_settings(
    State(service): State<Option<Arc<VoiceLexiconService>>>,
    Json(req): Json<UpdateVoiceLexiconSettingsRequest>,
) -> ApiResult<Json<VoiceLexiconSettingsResponse>> {
    let svc = require_service(service)?;
    let resp = svc.set_enabled(req.enabled).await?;
    Ok(Json(resp))
}

/// `DELETE /api/v1/voice/lexicon`
pub async fn delete_lexicon(
    State(service): State<Option<Arc<VoiceLexiconService>>>,
) -> ApiResult<Json<OkResponse>> {
    let svc = require_service(service)?;
    svc.reset().await?;
    Ok(Json(OkResponse::new(true)))
}
