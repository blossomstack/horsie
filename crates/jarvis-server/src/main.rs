use clap::Parser;
use jarvis_core::resolve_data_dir;
use jarvis_server::{ServerConfig, start_server};
use std::net::SocketAddr;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "jarvis-server", about = "Headless HTTP/SSE daemon for Jarvis")]
struct Cli {
    /// Socket address to bind (e.g. 127.0.0.1:7420 or 0.0.0.0:7420)
    #[arg(long, env = "JARVIS_SERVER_BIND", default_value = "127.0.0.1:7420")]
    bind: SocketAddr,

    /// Jarvis data directory (defaults to JARVIS_DATA_DIR or ~/.jarvis)
    #[arg(long, env = "JARVIS_DATA_DIR")]
    data_dir: Option<String>,

    /// Bearer authentication token (required when binding non-loopback;
    /// auto-generated and persisted to <data_dir>/server.token on loopback if omitted)
    #[arg(long, env = "JARVIS_SERVER_TOKEN")]
    token: Option<String>,

    /// Disable bearer-token authentication (only permitted on loopback bind addresses)
    #[arg(long, default_value_t = false)]
    no_auth: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let data_dir = resolve_data_dir(cli.data_dir.as_deref());
    jarvis_core::set_data_dir(data_dir.clone());

    let handle = start_server(ServerConfig {
        bind_addr: cli.bind,
        data_dir: data_dir.clone(),
        token: cli.token,
        disable_auth: cli.no_auth,
    })
    .await?;

    tracing::info!(
        addr = %handle.local_addr,
        data_dir = %data_dir.display(),
        auth_enabled = handle.auth.token.is_some(),
        token_file = ?handle.auth.token_file,
        "jarvis-server listening"
    );

    wait_for_shutdown_signal().await;
    tracing::info!("shutdown signal received; stopping jarvis-server...");
    handle.shutdown().await?;
    tracing::info!("jarvis-server stopped cleanly");

    Ok(())
}

async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
