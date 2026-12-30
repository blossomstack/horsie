//! Transport abstraction allowing [`crate::TiClient`] to communicate over either
//! HTTP/HTTPS (`reqwest`) or a zero-TCP in-process transport.

use crate::error::{ClientError, ClientResult};
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use reqwest::{Client, Url};
use std::fmt;
use std::sync::Arc;

/// Sentinel base URL returned by [`crate::TiClient::base_url`] for in-process clients.
pub const IN_PROCESS_BASE_URL: &str = "in-process://local";

/// Transport-neutral HTTP request passed to [`InProcessTransport`].
#[derive(Debug, Clone)]
pub struct TransportRequest {
    /// HTTP method (e.g. `"GET"`, `"POST"`, `"PATCH"`, `"PUT"`, `"DELETE"`).
    pub method: String,
    /// Absolute path and optional query string starting with `/`
    /// (e.g. `"/api/v1/spaces?include_archived=true"`).
    pub path_and_query: String,
    /// HTTP request headers as `(name, value)` pairs.
    pub headers: Vec<(String, String)>,
    /// Raw request body bytes (empty when there is no request body).
    pub body: Vec<u8>,
}

/// Transport-neutral buffered HTTP response returned by [`InProcessTransport::send`].
#[derive(Debug, Clone)]
pub struct TransportResponse {
    /// HTTP status code (e.g. `200`, `401`, `404`).
    pub status: u16,
    /// HTTP response headers as `(name, value)` pairs.
    pub headers: Vec<(String, String)>,
    /// Full response body bytes.
    pub body: Vec<u8>,
}

impl TransportResponse {
    /// Returns the first header value matching `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Returns `true` if `status` is in the 2xx success range.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Async stream of raw response body chunks yielded by [`TransportStreamResponse`].
pub type TransportByteStream = BoxStream<'static, Result<Vec<u8>, String>>;

/// Transport-neutral streaming HTTP response (used for SSE `/api/v1/events`).
pub struct TransportStreamResponse {
    /// HTTP status code.
    pub status: u16,
    /// HTTP response headers as `(name, value)` pairs.
    pub headers: Vec<(String, String)>,
    /// Async stream of raw response body chunks.
    pub body: TransportByteStream,
}

impl TransportStreamResponse {
    /// Returns `true` if `status` is in the 2xx success range.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// In-process HTTP transport invoked directly by [`crate::TiClient`] without TCP sockets.
///
/// Implemented in `horsie-server` by wrapping an `axum::Router` via
/// `tower::ServiceExt::oneshot`.
pub trait InProcessTransport: Send + Sync + 'static {
    /// Executes a standard buffered HTTP request (JSON REST, binary uploads/downloads).
    fn send(&self, req: TransportRequest) -> BoxFuture<'static, Result<TransportResponse, String>>;

    /// Executes a streaming HTTP request (such as `GET /api/v1/events` SSE).
    fn send_stream(
        &self,
        req: TransportRequest,
    ) -> BoxFuture<'static, Result<TransportStreamResponse, String>>;
}

/// Underlying transport used by [`crate::TiClient`].
#[derive(Clone)]
pub enum ClientTransport {
    /// Standard remote or loopback HTTP/HTTPS transport via `reqwest::Client`.
    Http {
        client: Client,
        base_url: Url,
        token: Option<String>,
    },
    /// Zero-TCP in-process transport directly invoking a local router.
    InProcess {
        transport: Arc<dyn InProcessTransport>,
        token: Option<String>,
    },
}

impl fmt::Debug for ClientTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http {
                base_url, token, ..
            } => f
                .debug_struct("ClientTransport::Http")
                .field("base_url", &base_url.as_str())
                .field("has_token", &token.is_some())
                .finish(),
            Self::InProcess { token, .. } => f
                .debug_struct("ClientTransport::InProcess")
                .field("has_token", &token.is_some())
                .finish(),
        }
    }
}

impl ClientTransport {
    /// Base URL string for display/logging.
    pub fn base_url(&self) -> &str {
        match self {
            Self::Http { base_url, .. } => base_url.as_str().trim_end_matches('/'),
            Self::InProcess { .. } => IN_PROCESS_BASE_URL,
        }
    }

    /// Configured bearer token, if any.
    pub fn token(&self) -> Option<&str> {
        match self {
            Self::Http { token, .. } | Self::InProcess { token, .. } => token.as_deref(),
        }
    }

    /// Returns `true` when using the zero-TCP in-process transport.
    pub fn is_in_process(&self) -> bool {
        matches!(self, Self::InProcess { .. })
    }

    pub(crate) fn build_http_url(
        base_url: &Url,
        segments: &[&str],
        query: &[(&str, &str)],
    ) -> ClientResult<Url> {
        let mut url = base_url.clone();
        {
            let mut path_segments = url
                .path_segments_mut()
                .map_err(|_| ClientError::InvalidUrl("base URL cannot be a base".into()))?;
            path_segments.pop_if_empty();
            path_segments.push("api");
            path_segments.push("v1");
            for seg in segments {
                path_segments.push(seg);
            }
        }
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (k, v) in query {
                pairs.append_pair(k, v);
            }
        }
        Ok(url)
    }

    pub(crate) fn build_path_and_query(
        segments: &[&str],
        query: &[(&str, &str)],
    ) -> ClientResult<String> {
        let dummy_base =
            Url::parse("http://in-process.local").expect("valid dummy in-process base URL");
        let url = Self::build_http_url(&dummy_base, segments, query)?;
        Ok(match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_string(),
        })
    }
}
