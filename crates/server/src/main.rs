use clap::{Parser, Subcommand};
use horsie_core::resolve_data_dir;
use horsie_server::{ServerConfig, start_server};
use std::net::SocketAddr;
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "horsie-server",
    version,
    about = "Headless HTTP/SSE daemon for Horsie"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Socket address to bind (e.g. 127.0.0.1:7420 or 0.0.0.0:7420)
    #[arg(long, env = "HORSIE_SERVER_BIND")]
    bind: Option<SocketAddr>,

    /// Horsie data directory (defaults to HORSIE_DATA_DIR, TI_DATA_DIR, or ~/.horsie)
    #[arg(long, env = "HORSIE_DATA_DIR")]
    data_dir: Option<String>,

    /// Bearer authentication token (required when binding non-loopback;
    /// auto-generated and persisted to <data_dir>/server.token on loopback if omitted)
    #[arg(long, env = "HORSIE_SERVER_TOKEN")]
    token: Option<String>,

    /// Disable bearer-token authentication (only permitted on loopback bind addresses)
    #[arg(long, default_value_t = false)]
    no_auth: bool,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Non-destructively copy a legacy ~/.ti data directory into a fresh ~/.horsie directory
    MigrateFromTi {
        /// Source legacy Ti Agent data directory (defaults to ~/.ti)
        #[arg(long)]
        from: Option<String>,
        /// Destination Horsie data directory (defaults to ~/.horsie)
        #[arg(long)]
        to: Option<String>,
    },
}

fn default_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    if let Some(Command::MigrateFromTi { from, to }) = cli.command {
        let home = default_home();
        let cwd = std::env::current_dir().ok();
        let from_dir = match from {
            Some(raw) => horsie_core::expand_and_normalize_path(&raw, home.as_deref(), cwd.as_deref()),
            None => horsie_core::expand_and_normalize_path("~/.ti", home.as_deref(), cwd.as_deref()),
        };
        let to_dir = match to {
            Some(raw) => horsie_core::expand_and_normalize_path(&raw, home.as_deref(), cwd.as_deref()),
            None => horsie_core::expand_and_normalize_path("~/.horsie", home.as_deref(), cwd.as_deref()),
        };
        let report = horsie_extensions::migrate_from_ti(&from_dir, &to_dir)?;
        println!(
            "Migrated {} -> {} ({} files copied, db: {}, root_migrated={})",
            report.from_dir.display(),
            report.to_dir.display(),
            report.files_copied,
            report.db_path.display(),
            report.root_migrated
        );
        return Ok(());
    }

    let bind: SocketAddr = match cli.bind {
        Some(addr) => addr,
        None => std::env::var("TI_SERVER_BIND")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.parse::<SocketAddr>())
            .transpose()?
            .unwrap_or_else(|| "127.0.0.1:7420".parse().expect("valid default bind addr")),
    };
    let token = cli.token.or_else(|| {
        std::env::var("TI_SERVER_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty())
    });
    // The server token is the user credential; agent subprocesses inherit this process's env, so
    // drop it once read (#HorsieDev/262).
    // SAFETY: called before the server starts any task or subprocess; the runtime's worker
    // threads are idle and nothing reads the environment concurrently.
    unsafe {
        std::env::remove_var("HORSIE_SERVER_TOKEN");
        std::env::remove_var("TI_SERVER_TOKEN");
    }

    let data_dir = resolve_data_dir(cli.data_dir.as_deref());
    horsie_core::set_data_dir(data_dir.clone());

    let handle = start_server(ServerConfig {
        bind_addr: bind,
        data_dir: data_dir.clone(),
        token,
        disable_auth: cli.no_auth,
    })
    .await?;

    // The built-in Horsie bot (root space maintainer) is otherwise only created by the first
    // space view, so `/bots` (and the Web UI's root chat) wouldn't see it on a fresh data dir.
    let thinking = handle.state.settings.read(|s| s.thinking_level);
    if let Err(err) = handle.state.store.ensure_builtin_ti_bot(thinking) {
        tracing::warn!(error = %err, "failed to create the built-in Horsie bot");
    }

    tracing::info!(
        addr = %handle.local_addr,
        data_dir = %data_dir.display(),
        auth_enabled = handle.auth.token.is_some(),
        token_file = ?handle.auth.token_file,
        "horsie-server listening"
    );

    wait_for_shutdown_signal().await;
    tracing::info!("shutdown signal received; stopping horsie-server...");
    handle.shutdown().await?;
    tracing::info!("horsie-server stopped cleanly");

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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    #[test]
    fn cli_version_flag_displays_package_version() {
        for flag in ["--version", "-V"] {
            let err = Cli::try_parse_from(["horsie-server", flag])
                .expect_err("expected version flag to short-circuit parsing");
            assert_eq!(err.kind(), ErrorKind::DisplayVersion);
            let output = err.to_string();
            assert_eq!(
                output.trim(),
                format!("horsie-server {}", env!("CARGO_PKG_VERSION"))
            );
        }
    }
}
