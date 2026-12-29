use crate::error::ApiResult;
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::State;
use horsie_api::common::{HealthResponse, ServerCapabilities};
use std::sync::Arc;

pub async fn get_health(State(state): State<Arc<ServerState>>) -> ApiResult<Json<HealthResponse>> {
    let resp = HealthResponse::new(
        "ok".to_string(),
        env!("CARGO_PKG_VERSION").to_string(),
        state.started_at.elapsed().as_secs(),
        state.data_dir.to_string_lossy().into_owned(),
        ServerCapabilities::new(
            true,
            true,
            true,
            true,
            true,
            true,
            state.computer_control_available(),
        ),
    );
    Ok(Json(resp))
}
