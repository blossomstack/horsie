use crate::error::ServerError;
use axum::extract::{Request, State};
use axum::http::header::{AUTHORIZATION, COOKIE};
use axum::http::{HeaderMap, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

pub const SERVER_TOKEN_FILENAME: &str = "server.token";
pub const SESSION_COOKIE_NAME: &str = "horsie_session";

/// Resolved authentication policy for `ti-server`.
#[derive(Debug, Clone)]
pub struct AuthConfig {
    /// Expected bearer token, or `None` when auth is explicitly disabled on loopback.
    pub token: Option<String>,
    /// Path where an auto-generated loopback token was persisted, if any.
    pub token_file: Option<PathBuf>,
}

impl AuthConfig {
    /// Resolves authentication settings for a server binding to `bind_addr`.
    ///
    /// Rules:
    /// - If `explicit_token` is provided (non-empty), always enforce it.
    /// - If `bind_addr` is non-loopback and no explicit token is set, return an error.
    /// - If `bind_addr` is loopback and `disable_auth` is true, allow unauthenticated requests.
    /// - Otherwise on loopback, load or auto-generate `<data_dir>/server.token` and enforce it.
    pub fn resolve(
        bind_addr: SocketAddr,
        data_dir: &Path,
        explicit_token: Option<String>,
        disable_auth: bool,
    ) -> anyhow::Result<Self> {
        let is_loopback = bind_addr.ip().is_loopback();

        if let Some(tok) = explicit_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
        {
            return Ok(Self {
                token: Some(tok),
                token_file: None,
            });
        }

        if !is_loopback {
            anyhow::bail!(
                "refusing to bind non-loopback address {bind_addr} without --token (or TI_SERVER_TOKEN)"
            );
        }

        if disable_auth {
            return Ok(Self {
                token: None,
                token_file: None,
            });
        }

        std::fs::create_dir_all(data_dir)?;
        let token_path = data_dir.join(SERVER_TOKEN_FILENAME);
        if let Ok(existing) = std::fs::read_to_string(&token_path) {
            let trimmed = existing.trim();
            if !trimmed.is_empty() {
                return Ok(Self {
                    token: Some(trimmed.to_string()),
                    token_file: Some(token_path),
                });
            }
        }

        let generated = format!("ti_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        std::fs::write(&token_path, format!("{generated}\n"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600));
        }

        Ok(Self {
            token: Some(generated),
            token_file: Some(token_path),
        })
    }

    /// Returns `true` when `candidate` matches the configured token using constant-time equality.
    /// When auth is disabled (`self.token` is `None`), always returns `true`.
    pub fn verify_token(&self, candidate: &str) -> bool {
        let Some(expected) = self.token.as_deref() else {
            return true;
        };
        constant_time_eq(candidate.as_bytes(), expected.as_bytes())
    }

    /// Returns `true` if the request carries valid credentials (or if auth is disabled).
    pub fn is_request_authenticated(&self, headers: &HeaderMap, query: Option<&str>) -> bool {
        let Some(expected) = self.token.as_deref() else {
            return true;
        };
        match extract_token_from_headers(headers, query) {
            Some(ref tok) => constant_time_eq(tok.as_bytes(), expected.as_bytes()),
            None => false,
        }
    }
}

/// Returns `true` if the request arrived over HTTPS (directly or via `X-Forwarded-Proto: https`).
pub fn is_https_request(headers: &HeaderMap, uri: &Uri) -> bool {
    if uri.scheme_str().is_some_and(|s| s.eq_ignore_ascii_case("https")) {
        return true;
    }
    if let Some(proto) = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
    {
        if let Some(first) = proto.split(',').next() {
            if first.trim().eq_ignore_ascii_case("https") {
                return true;
            }
        }
    }
    false
}

/// Extracts bearer token from `Authorization: Bearer <token>`, `Cookie: horsie_session=<token>`,
/// or `?token=<token>` query param.
pub(crate) fn extract_token_from_headers(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    if let Some(header_val) = headers.get(AUTHORIZATION).and_then(|h| h.to_str().ok()) {
        if let Some(bearer) = header_val
            .strip_prefix("Bearer ")
            .or_else(|| header_val.strip_prefix("bearer "))
        {
            let trimmed = bearer.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }

    for cookie_header in headers.get_all(COOKIE) {
        if let Ok(raw) = cookie_header.to_str() {
            for pair in raw.split(';') {
                if let Some((k, v)) = pair.trim().split_once('=') {
                    if k.trim() == SESSION_COOKIE_NAME {
                        let val = v.trim();
                        if !val.is_empty() {
                            return Some(val.to_string());
                        }
                    }
                }
            }
        }
    }

    if let Some(query) = query {
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "token" && !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }

    None
}

fn extract_token(req: &Request) -> Option<String> {
    extract_token_from_headers(req.headers(), req.uri().query())
}

/// Constant-time-ish byte equality check to avoid trivial timing leaks.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub async fn bearer_auth_middleware(
    State(auth): State<Arc<AuthConfig>>,
    req: Request,
    next: Next,
) -> Response {
    let Some(expected) = auth.token.as_deref() else {
        return next.run(req).await;
    };

    let provided = extract_token(&req);
    match provided {
        Some(ref tok) if constant_time_eq(tok.as_bytes(), expected.as_bytes()) => {
            next.run(req).await
        }
        _ => ServerError::unauthorized("missing or invalid bearer token").into_response(),
    }
}
