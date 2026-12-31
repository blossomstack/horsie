use anyhow::Result;
use clap::Parser;
use horsie_tui::app;
use horsie_tui::config::TuiConfig;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "horsie-tui", about = "Lightweight terminal UI for Horsie")]
struct Args {
    /// Horsie server URL (e.g. http://127.0.0.1:7421 or https://horsie.bloomstack.app)
    #[arg(long)]
    url: Option<String>,

    /// Bearer token for horsie-server authentication
    #[arg(long)]
    token: Option<String>,

    /// Cloudflare Access JWT (sent as `cf-access-token`; auto-fetched via `cloudflared` for HTTPS if omitted)
    #[arg(long)]
    cf_access_token: Option<String>,

    /// Cloudflare Access Service Token Client ID
    #[arg(long)]
    cf_access_client_id: Option<String>,

    /// Cloudflare Access Service Token Client Secret
    #[arg(long)]
    cf_access_client_secret: Option<String>,

    /// Run `cloudflared access login <url>` interactively before starting the TUI
    #[arg(long)]
    cf_login: bool,

    /// Unix socket path exposed for launchers and horsie-ctl
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Path to config.toml (defaults to ~/.config/horsie-tui/config.toml)
    #[arg(long)]
    config: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let config = TuiConfig::resolve(
        args.url,
        args.token,
        args.socket,
        args.config,
        args.cf_access_token,
        args.cf_access_client_id,
        args.cf_access_client_secret,
    );
    if args.cf_login {
        config.run_cloudflared_login()?;
    }
    app::run(config).await
}
