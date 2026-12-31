use crate::auth::{AuthConfig, SESSION_COOKIE_NAME, is_https_request};
use crate::error::{ApiResult, ServerError};
use axum::Json;
use axum::extract::State;
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use horsie_api::common::OkResponse;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthStatusResponse {
    pub auth_required: bool,
    pub authenticated: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSessionRequest {
    pub token: String,
}

/// `GET /api/v1/auth/status` — unauthenticated probe so the Web UI knows whether
/// to show the Sign-In screen or enter directly (e.g. loopback with auth disabled).
pub async fn get_auth_status(
    State(auth): State<Arc<AuthConfig>>,
    headers: HeaderMap,
    uri: Uri,
) -> Json<AuthStatusResponse> {
    let auth_required = auth.token.is_some();
    let authenticated = auth.is_request_authenticated(&headers, uri.query());
    Json(AuthStatusResponse {
        auth_required,
        authenticated,
    })
}

/// `POST /api/v1/auth/session` — validates the bearer token and sets an `HttpOnly`
/// `SameSite=Strict` session cookie so browser requests, `<img>` tags, and SSE work
/// without exposing tokens in URLs.
pub async fn create_auth_session(
    State(auth): State<Arc<AuthConfig>>,
    headers: HeaderMap,
    uri: Uri,
    Json(req): Json<CreateSessionRequest>,
) -> ApiResult<Response> {
    let Some(expected) = auth.token.as_deref() else {
        return Ok((StatusCode::OK, Json(OkResponse::new(true))).into_response());
    };

    let candidate = req.token.trim();
    if candidate.is_empty() || !auth.verify_token(candidate) {
        return Err(ServerError::unauthorized("invalid server token"));
    }

    let secure_attr = if is_https_request(&headers, &uri) {
        "; Secure"
    } else {
        ""
    };
    let cookie_value = format!(
        "{SESSION_COOKIE_NAME}={expected}; HttpOnly; SameSite=Strict; Path=/{secure_attr}"
    );
    let header_val = HeaderValue::from_str(&cookie_value)
        .map_err(|_| ServerError::internal("failed to format session cookie"))?;

    let mut resp = (StatusCode::OK, Json(OkResponse::new(true))).into_response();
    resp.headers_mut().append(SET_COOKIE, header_val);
    Ok(resp)
}

/// `POST /api/v1/auth/logout` — clears the `horsie_session` cookie.
pub async fn clear_auth_session(headers: HeaderMap, uri: Uri) -> Response {
    let secure_attr = if is_https_request(&headers, &uri) {
        "; Secure"
    } else {
        ""
    };
    let cookie_value = format!(
        "{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0{secure_attr}"
    );

    let mut resp = (StatusCode::OK, Json(OkResponse::new(true))).into_response();
    if let Ok(header_val) = HeaderValue::from_str(&cookie_value) {
        resp.headers_mut().append(SET_COOKIE, header_val);
    }
    resp
}
