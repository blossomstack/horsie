pub mod auth;
pub mod avatar;
pub mod bot_inbox_tool;
pub mod comms_router;
pub mod convert;
pub mod error;
pub mod horsie_message_user_tool;
pub mod in_process;
pub mod inter_space_tool;
pub mod notifications;
pub mod oversight;
pub mod pricing;
pub mod routes;
pub mod runtime;
pub mod server_control;
pub mod settings;
pub mod space_bot_tools;
pub mod ti_memory_tool;
pub mod ti_page_tool;
pub mod ti_plugins_tool;
pub mod ti_secrets_tool;
pub mod ti_tools;
pub mod ti_user_inbox_tool;
pub mod titles;
pub mod voice_lexicon;
pub mod web_ui;

use crate::auth::AuthConfig;
use crate::routes::build_router;
use crate::runtime::ServerState;
pub use in_process::{EmbeddedServerHandle, RemoteListenerHandle, RouterTransport};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub(crate) fn socket_addr_to_local_url(mut addr: SocketAddr) -> String {
    if addr.ip().is_unspecified() {
        addr.set_ip(match addr {
            SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
            SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
        });
    }
    format!("http://{addr}")
}

/// Configuration for starting a headless `ti-server` instance.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub bind_addr: SocketAddr,
    pub data_dir: PathBuf,
    pub token: Option<String>,
    pub disable_auth: bool,
}

impl ServerConfig {
    pub fn local_ephemeral(data_dir: PathBuf, token: Option<String>) -> Self {
        Self {
            bind_addr: "127.0.0.1:0".parse().expect("valid loopback addr"),
            data_dir,
            token,
            disable_auth: false,
        }
    }
}

/// Handle to a running `ti-server` instance.
pub struct ServerHandle {
    pub local_addr: SocketAddr,
    pub auth: Arc<AuthConfig>,
    pub state: Arc<ServerState>,
    http_shutdown: CancellationToken,
    join_handle: JoinHandle<anyhow::Result<()>>,
}

impl ServerHandle {
    /// URL for an in-process client; a wildcard bind is reached over loopback.
    pub fn base_url(&self) -> String {
        socket_addr_to_local_url(self.local_addr)
    }

    pub fn token(&self) -> Option<&str> {
        self.auth.token.as_deref()
    }

    /// Gracefully stops the HTTP listener, background loops, active turns, brokers, and MCP servers.
    pub async fn shutdown(self) -> anyhow::Result<()> {
        self.http_shutdown.cancel();
        self.state.graceful_shutdown().await;
        let _ = self.join_handle.await;
        Ok(())
    }
}

/// Initializes runtime state, binds the TCP listener, and starts serving HTTP/SSE requests.
pub async fn start_server(config: ServerConfig) -> anyhow::Result<ServerHandle> {
    let state = ServerState::initialize(config.data_dir.clone(), |_| Vec::new())?;
    start_server_with_state(config, state).await
}

/// Starts serving HTTP/SSE requests using an already-constructed [`ServerState`].
pub async fn start_server_with_state(
    config: ServerConfig,
    state: Arc<ServerState>,
) -> anyhow::Result<ServerHandle> {
    let auth = Arc::new(AuthConfig::resolve(
        config.bind_addr,
        &config.data_dir,
        config.token,
        config.disable_auth,
    )?);

    let router = build_router(state.clone(), auth.clone());

    let listener = TcpListener::bind(config.bind_addr).await?;
    let local_addr = listener.local_addr()?;

    let http_shutdown = CancellationToken::new();
    let shutdown_signal = http_shutdown.clone();
    let join_handle = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                shutdown_signal.cancelled().await;
            })
            .await?;
        Ok(())
    });

    Ok(ServerHandle {
        local_addr,
        auth,
        state,
        http_shutdown,
        join_handle,
    })
}

/// Initializes runtime state and returns an [`EmbeddedServerHandle`] with **zero TCP ports bound**.
///
/// Use [`EmbeddedServerHandle::client`] for zero-TCP in-process calls, and optionally call
/// [`EmbeddedServerHandle::start_remote_listener`] to enable Phone / Remote HTTP access on demand.
pub fn start_embedded_server(
    data_dir: PathBuf,
    token: Option<String>,
) -> anyhow::Result<EmbeddedServerHandle> {
    let state = ServerState::initialize(data_dir.clone(), |_| Vec::new())?;
    start_embedded_server_with_state(state, &data_dir, token, false)
}

/// Constructs an [`EmbeddedServerHandle`] around an already-initialized [`ServerState`]
/// with **zero TCP ports bound**.
pub fn start_embedded_server_with_state(
    state: Arc<ServerState>,
    data_dir: &Path,
    token: Option<String>,
    disable_auth: bool,
) -> anyhow::Result<EmbeddedServerHandle> {
    let loopback: SocketAddr = "127.0.0.1:0".parse().expect("valid loopback addr");
    let auth = Arc::new(AuthConfig::resolve(loopback, data_dir, token, disable_auth)?);
    Ok(EmbeddedServerHandle::new(state, auth))
}
