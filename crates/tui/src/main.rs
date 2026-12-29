use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;
use ti_tui::app;
use ti_tui::config::TuiConfig;

#[derive(Debug, Parser)]
#[command(name = "ti-tui", about = "Lightweight terminal UI for Ti Agent")]
struct Args {
    /// Ti server URL (e.g. http://127.0.0.1:7420 or https://ti.bloomstack.app)
    #[arg(long)]
    url: Option<String>,

    /// Bearer token for ti-server authentication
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

    /// Unix socket path exposed for launchers and ti-ctl
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Path to config.toml (defaults to ~/.config/ti-tui/config.toml)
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
