use horsie_api::common::ApiError;
use thiserror::Error;

/// Errors returned by [`crate::TiClient`].
#[derive(Debug, Error)]
pub enum ClientError {
    #[error("invalid server URL: {0}")]
    InvalidUrl(String),

    #[error("HTTP transport error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("in-process transport error: {0}")]
    Transport(String),

    #[error("API error ({status} {code}): {message}")]
    Api {
        status: u16,
        code: String,
        message: String,
    },

    #[error("failed to decode server response: {0}")]
    Decode(String),
}

impl ClientError {
    pub(crate) fn from_status_and_body(status: u16, body: &str) -> Self {
        if let Ok(api_err) = serde_json::from_str::<ApiError>(body) {
            return Self::Api {
                status,
                code: api_err.code,
                message: api_err.message,
            };
        }
        let fallback_reason = reqwest::StatusCode::from_u16(status)
            .ok()
            .and_then(|s| s.canonical_reason())
            .unwrap_or("request failed")
            .to_string();
        let message = if body.trim().is_empty() {
            fallback_reason
        } else {
            body.to_string()
        };
        Self::Api {
            status,
            code: format!("http_{status}"),
            message,
        }
    }

    pub(crate) async fn from_response(resp: reqwest::Response) -> Self {
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        Self::from_status_and_body(status, &body)
    }

    /// `true` for a 409 (e.g. an inbox prompt that is no longer pending).
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Api { status: 409, .. })
    }

    /// `true` when the server could not be reached (as opposed to an API error).
    pub fn is_transport(&self) -> bool {
        matches!(self, Self::Http(_) | Self::Transport(_))
    }

    /// The server's message for API errors (user-presentable for inbox 400s).
    pub fn api_message(&self) -> Option<&str> {
        match self {
            Self::Api { message, .. } => Some(message.as_str()),
            _ => None,
        }
    }

    /// `true` only for an explicit 404; transport errors and 5xx are not "deleted".
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Api { status: 404, .. })
    }

    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Api { status: 401 | 403, .. })
    }
}

pub type ClientResult<T> = std::result::Result<T, ClientError>;
