use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use horsie_api::common::ApiError;

#[derive(Debug)]
pub struct ServerError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

impl ServerError {
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "bad_request",
            message: message.into(),
        }
    }

    pub fn payload_too_large(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            code: "payload_too_large",
            message: message.into(),
        }
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            code: "unauthorized",
            message: message.into(),
        }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: "not_found",
            message: message.into(),
        }
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "conflict",
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "internal_error",
            message: message.into(),
        }
    }

    pub fn service_unavailable(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "service_unavailable",
            message: message.into(),
        }
    }
}

impl From<horsie_extensions::SignInError> for ServerError {
    fn from(err: horsie_extensions::SignInError) -> Self {
        use horsie_extensions::SignInError as E;
        let (status, code) = match &err {
            E::NotFound => (StatusCode::NOT_FOUND, "sign_in_not_found"),
            E::Expired => (StatusCode::GONE, "sign_in_expired"),
            E::InvalidCode(_) => (StatusCode::BAD_REQUEST, "bad_request"),
            E::Spawn(_) | E::Failed(_) => (StatusCode::BAD_GATEWAY, "sign_in_failed"),
            E::TimedOut(_) => (StatusCode::GATEWAY_TIMEOUT, "sign_in_timed_out"),
            E::Storage(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        };
        Self { status, code, message: err.to_string() }
    }
}

impl From<horsie_extensions::AgySignInError> for ServerError {
    fn from(err: horsie_extensions::AgySignInError) -> Self {
        use horsie_extensions::AgySignInError as E;
        let (status, code) = match &err {
            E::NotFound => (StatusCode::NOT_FOUND, "sign_in_not_found"),
            E::Expired => (StatusCode::GONE, "sign_in_expired"),
            E::InvalidCode(_) => (StatusCode::BAD_REQUEST, "bad_request"),
            E::Spawn(_) | E::Failed(_) => (StatusCode::BAD_GATEWAY, "sign_in_failed"),
            E::TimedOut(_) => (StatusCode::GATEWAY_TIMEOUT, "sign_in_timed_out"),
        };
        Self { status, code, message: err.to_string() }
    }
}

impl From<crate::settings::NoDefaultTarget> for ServerError {
    fn from(err: crate::settings::NoDefaultTarget) -> Self {
        Self::bad_request(err.to_string())
    }
}

impl From<horsie_core::AgentError> for ServerError {
    fn from(err: horsie_core::AgentError) -> Self {
        Self::internal(err.to_string())
    }
}

impl From<horsie_extensions::IssueLabelError> for ServerError {
    fn from(err: horsie_extensions::IssueLabelError) -> Self {
        use horsie_extensions::IssueLabelError as E;
        match err {
            E::Invalid(msg) => Self::bad_request(msg),
            E::NotFound(msg) => Self::not_found(msg),
            E::Conflict(msg) => Self::conflict(msg),
            E::Storage(e) => Self::from(e),
        }
    }
}

impl From<horsie_extensions::PageError> for ServerError {
    fn from(err: horsie_extensions::PageError) -> Self {
        use horsie_extensions::PageError as E;
        match err {
            E::Invalid(msg) => Self::bad_request(msg),
            E::NotFound(msg) => Self::not_found(msg),
            E::Storage(e) => Self::from(e),
        }
    }
}

impl From<horsie_extensions::UserInboxError> for ServerError {
    fn from(err: horsie_extensions::UserInboxError) -> Self {
        use horsie_extensions::UserInboxError as E;
        match err {
            E::Invalid(msg) => Self::bad_request(msg),
            E::NotFound(msg) => Self::not_found(msg),
            E::Storage(e) => Self::from(e),
        }
    }
}

impl From<horsie_extensions::SecretError> for ServerError {
    fn from(err: horsie_extensions::SecretError) -> Self {
        use horsie_extensions::SecretError as E;
        // None of these messages contain secret material (see `SecretError`).
        match err {
            E::InvalidAlias(_) | E::MalformedHandle(_) | E::InvalidOrigin(_) | E::Invalid(_) => {
                Self::bad_request(err.to_string())
            }
            E::NotFound(_) => Self::not_found(err.to_string()),
            E::Resolve {
                code: horsie_extensions::SecretErrorCode::KeyringUnavailable,
                ..
            } => Self {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "keyring_unavailable",
                message: err.to_string(),
            },
            E::Resolve { .. } => Self {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                code: "secret_error",
                message: err.to_string(),
            },
            E::Storage(e) => Self::from(e),
        }
    }
}

impl From<anyhow::Error> for ServerError {
    fn from(err: anyhow::Error) -> Self {
        Self::internal(err.to_string())
    }
}

impl IntoResponse for ServerError {
    fn into_response(self) -> Response {
        let payload = ApiError::new(self.code.to_string(), self.message);
        (self.status, Json(payload)).into_response()
    }
}

pub type ApiResult<T> = std::result::Result<T, ServerError>;
