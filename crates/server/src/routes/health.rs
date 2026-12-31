use crate::error::ApiResult;
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::State;
use horsie_api::common::{HealthResponse, ServerCapabilities};
use std::sync::Arc;

pub async fn get_health(State(state): State<Arc<ServerState>>) -> ApiResult<Json<HealthResponse>> {
    // Windows without Git Bash: shell tools and hooks fail closed (#HorsieDev/214).
    let shell_error = horsie_core::policy::shell_unavailable()
        .then(|| horsie_core::git_bash::GIT_BASH_MISSING.to_string());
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
            shell_error.is_none(),
        ),
        shell_error,
        horsie_core::git_bash::git_bash().map(|g| g.bash.to_string_lossy().into_owned()),
    );
    Ok(Json(resp))
}
