//! Zero-TCP in-process transport adapter wrapping an [`axum::Router`] plus an
//! optional dynamic TCP listener handle for opt-in remote/phone access.

use crate::auth::AuthConfig;
use crate::routes::build_router;
use crate::runtime::ServerState;
use crate::socket_addr_to_local_url;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request};
use futures::StreamExt;
use futures::future::BoxFuture;
use horsie_client::{
    InProcessTransport, TiClient, TransportByteStream, TransportRequest, TransportResponse,
    TransportStreamResponse,
};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

/// [`InProcessTransport`] adapter that invokes an [`axum::Router`] directly
/// via [`tower::ServiceExt::oneshot`] with zero TCP sockets.
#[derive(Clone)]
pub struct RouterTransport {
    router: Router,
}

impl RouterTransport {
    pub fn new(router: Router) -> Self {
        Self { router }
    }

    pub fn router(&self) -> Router {
        self.router.clone()
    }
}

fn build_http_request(req: TransportRequest) -> Result<Request<Body>, String> {
    let method = Method::from_bytes(req.method.as_bytes())
        .map_err(|e| format!("invalid HTTP method '{}': {e}", req.method))?;
    let mut builder = Request::builder().method(method).uri(&req.path_and_query);
    for (name, value) in req.headers {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| format!("invalid header name '{name}': {e}"))?;
        let header_value = HeaderValue::from_str(&value)
            .map_err(|e| format!("invalid header value for '{name}': {e}"))?;
        builder = builder.header(header_name, header_value);
    }
    builder
        .body(Body::from(req.body))
        .map_err(|e| format!("failed to build in-process HTTP request: {e}"))
}

fn extract_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|vs| (k.as_str().to_string(), vs.to_string()))
        })
        .collect()
}

impl InProcessTransport for RouterTransport {
    fn send(&self, req: TransportRequest) -> BoxFuture<'static, Result<TransportResponse, String>> {
        let router = self.router.clone();
        Box::pin(async move {
            let http_req = build_http_request(req)?;
            let resp = router
                .oneshot(http_req)
                .await
                .unwrap_or_else(|never| match never {});
            let status = resp.status().as_u16();
            let headers = extract_headers(resp.headers());
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .map_err(|e| format!("failed to read in-process response body: {e}"))?;
            Ok(TransportResponse {
                status,
                headers,
                body: bytes.to_vec(),
            })
        })
    }

    fn send_stream(
        &self,
        req: TransportRequest,
    ) -> BoxFuture<'static, Result<TransportStreamResponse, String>> {
        let router = self.router.clone();
        Box::pin(async move {
            let http_req = build_http_request(req)?;
            let resp = router
                .oneshot(http_req)
                .await
                .unwrap_or_else(|never| match never {});
            let status = resp.status().as_u16();
            let headers = extract_headers(resp.headers());
            let body: TransportByteStream = resp
                .into_body()
                .into_data_stream()
                .map(|chunk| {
                    chunk
                        .map(|b| b.to_vec())
                        .map_err(|e| format!("in-process stream error: {e}"))
                })
                .boxed();
            Ok(TransportStreamResponse {
                status,
                headers,
                body,
            })
        })
    }
}

/// Handle to an active optional TCP listener serving a `horsie-server` [`Router`].
pub struct RemoteListenerHandle {
    local_addr: SocketAddr,
    shutdown: CancellationToken,
    join_handle: Option<JoinHandle<anyhow::Result<()>>>,
}

impl RemoteListenerHandle {
    /// Binds a TCP listener at `bind_addr` and serves `router` until [`Self::stop`] is called.
    pub async fn start(bind_addr: SocketAddr, router: Router) -> anyhow::Result<Self> {
        let listener = TcpListener::bind(bind_addr).await?;
        let local_addr = listener.local_addr()?;

        let shutdown = CancellationToken::new();
        let shutdown_signal = shutdown.clone();
        let join_handle = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    shutdown_signal.cancelled().await;
                })
                .await?;
            Ok(())
        });

        Ok(Self {
            local_addr,
            shutdown,
            join_handle: Some(join_handle),
        })
    }

    /// The bound local socket address (with resolved port if `bind_addr` used port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Base HTTP URL reachable from this host (wildcards map to loopback).
    pub fn base_url(&self) -> String {
        socket_addr_to_local_url(self.local_addr)
    }

    /// Gracefully stops the TCP listener and waits briefly for active connections to drain.
    pub async fn stop(mut self) {
        self.shutdown.cancel();
        if let Some(mut handle) = self.join_handle.take() {
            if tokio::time::timeout(Duration::from_secs(2), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                let _ = handle.await;
            }
        }
    }
}

impl Drop for RemoteListenerHandle {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// Embedded `horsie-server` handle that runs in-process with **zero TCP sockets bound**
/// by default and supports dynamically starting/stopping an optional TCP listener on the
/// exact same [`Router`] at runtime without restarting [`ServerState`] or disrupting
/// in-process [`TiClient`] calls.
pub struct EmbeddedServerHandle {
    pub auth: Arc<AuthConfig>,
    pub state: Arc<ServerState>,
    router: Router,
    remote_listener: Mutex<Option<RemoteListenerHandle>>,
}

impl EmbeddedServerHandle {
    /// Constructs an embedded server handle around an existing [`ServerState`] and [`AuthConfig`]
    /// without binding any TCP port.
    pub fn new(state: Arc<ServerState>, auth: Arc<AuthConfig>) -> Self {
        let router = build_router(state.clone(), auth.clone());
        Self {
            auth,
            state,
            router,
            remote_listener: Mutex::new(None),
        }
    }

    /// Clones the underlying [`Router`] shared by both in-process calls and any optional TCP listener.
    pub fn router(&self) -> Router {
        self.router.clone()
    }

    /// Bearer token enforced by this server's router, if any.
    pub fn token(&self) -> Option<&str> {
        self.auth.token.as_deref()
    }

    /// Returns an [`InProcessTransport`] adapter backed directly by this server's [`Router`].
    pub fn transport(&self) -> Arc<RouterTransport> {
        Arc::new(RouterTransport::new(self.router.clone()))
    }

    /// Returns a zero-TCP in-process [`TiClient`] connected directly to this server's [`Router`].
    pub fn client(&self) -> TiClient {
        TiClient::in_process(self.transport(), self.auth.token.clone())
    }

    /// Dynamically binds and starts a TCP listener at `bind_addr` serving the exact same
    /// [`Router`]. If a remote listener is already active, it is stopped cleanly first.
    ///
    /// Non-loopback bind addresses require a configured bearer token on `self.auth`.
    pub async fn start_remote_listener(&self, bind_addr: SocketAddr) -> anyhow::Result<SocketAddr> {
        if !bind_addr.ip().is_loopback() && self.auth.token.is_none() {
            anyhow::bail!(
                "refusing to bind non-loopback address {bind_addr} without a bearer token"
            );
        }

        let mut guard = self.remote_listener.lock().await;
        if let Some(prev) = guard.take() {
            prev.stop().await;
        }
        let handle = RemoteListenerHandle::start(bind_addr, self.router.clone()).await?;
        let local_addr = handle.local_addr();
        *guard = Some(handle);
        Ok(local_addr)
    }

    /// Stops the active TCP listener (if any) without disrupting [`ServerState`] or
    /// in-process [`TiClient`] calls. Returns `true` if a listener was stopped.
    pub async fn stop_remote_listener(&self) -> bool {
        let prev = {
            let mut guard = self.remote_listener.lock().await;
            guard.take()
        };
        match prev {
            Some(handle) => {
                handle.stop().await;
                true
            }
            None => false,
        }
    }

    /// Returns the currently bound TCP socket address, or `None` in Desktop-only zero-TCP mode.
    pub async fn remote_addr(&self) -> Option<SocketAddr> {
        let guard = self.remote_listener.lock().await;
        guard.as_ref().map(RemoteListenerHandle::local_addr)
    }

    /// Returns the base HTTP URL of the active TCP listener, if any.
    pub async fn remote_base_url(&self) -> Option<String> {
        let guard = self.remote_listener.lock().await;
        guard.as_ref().map(RemoteListenerHandle::base_url)
    }

    /// Returns `true` if the optional remote TCP listener is currently running.
    pub async fn is_remote_listening(&self) -> bool {
        let guard = self.remote_listener.lock().await;
        guard.is_some()
    }

    /// Stops any active remote TCP listener and gracefully shuts down [`ServerState`].
    pub async fn shutdown(self) -> anyhow::Result<()> {
        self.stop_remote_listener().await;
        self.state.graceful_shutdown().await;
        Ok(())
    }
}
