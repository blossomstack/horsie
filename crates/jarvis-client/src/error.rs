use jarvis_api::common::ApiError;
use thiserror::Error;

/// Errors returned by [`crate::JarvisClient`].
#[derive(Debug, Error)]
pub enum ClientError {
    #[error("invalid server URL: {0}")]
    InvalidUrl(String),

    #[error("HTTP transport error: {0}")]
    Http(#[from] reqwest::Error),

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
    pub(crate) async fn from_response(resp: reqwest::Response) -> Self {
        let status = resp.status().as_u16();
        let fallback_reason = resp
            .status()
            .canonical_reason()
            .unwrap_or("request failed")
            .to_string();
        let body = resp.text().await.unwrap_or_default();
        if let Ok(api_err) = serde_json::from_str::<ApiError>(&body) {
            return Self::Api {
                status,
                code: api_err.code,
                message: api_err.message,
            };
        }
        let message = if body.trim().is_empty() {
            fallback_reason
        } else {
            body
        };
        Self::Api {
            status,
            code: format!("http_{status}"),
            message,
        }
    }

    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Api { status: 401 | 403, .. })
    }
}

pub type ClientResult<T> = std::result::Result<T, ClientError>;
