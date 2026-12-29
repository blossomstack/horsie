use crate::convert::to_api_inter_space_message;
use crate::error::ApiResult;
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::{Query, State};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use ti_api::comms::InterSpaceMessageListResponse;
use ti_extensions::DEFAULT_COMMS_LIST_LIMIT;

#[derive(Debug, Deserialize, Default)]
pub struct ListCommsMessagesQuery {
    pub space_id: Option<String>,
    pub thread_id: Option<String>,
    pub limit: Option<usize>,
}

pub async fn list_comms_messages(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<ListCommsMessagesQuery>,
) -> ApiResult<Json<InterSpaceMessageListResponse>> {
    let space_filter = query
        .space_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let thread_filter = query
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = query.limit.unwrap_or(DEFAULT_COMMS_LIST_LIMIT);

    let records = state
        .store
        .list_inter_space_messages(space_filter, thread_filter, limit)?;

    let spaces: HashMap<String, (String, String)> = state
        .store
        .list_spaces()
        .unwrap_or_default()
        .into_iter()
        .map(|s| {
            let icon = state
                .store
                .get_space_bot(&s.id)
                .ok()
                .flatten()
                .map(|b| b.icon)
                .unwrap_or_default();
            (s.id, (s.name, icon))
        })
        .collect();

    let messages = records
        .iter()
        .map(|r| to_api_inter_space_message(r, &spaces))
        .collect();

    Ok(Json(InterSpaceMessageListResponse::new(messages)))
}
