use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use horsie_tui::config::TuiConfig;
use horsie_tui::ipc::send_ipc_request;
use horsie_tui::protocol::{AppCommand, IpcRequest, IpcResponse, StateSnapshot};

#[derive(Debug, Parser)]
#[command(
    name = "horsie-ctl",
    about = "Query live horsie-tui state and send commands from CLI or external launchers"
)]
struct Cli {
    /// Path to horsie-tui Unix socket (defaults to $XDG_RUNTIME_DIR/horsie-tui.sock)
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    /// Output raw JSON responses
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Sub,
}

#[derive(Debug, Subcommand)]
enum Sub {
    /// Check if horsie-tui is running
    Ping,
    /// Print the live cached StateSnapshot as JSON (for launchers)
    State,
    /// Show the spaces list view in horsie-tui
    ShowSpaces,
    /// Switch active space (by ID or name) and open its maintainer session
    SwitchSpace { space: String },
    /// Open the maintainer session for the given (or active) space
    Maintainer { space: Option<String> },
    /// Show regular sessions in the given (or active) space
    Sessions { space: Option<String> },
    /// Open a specific session by ID
    OpenSession { session_id: String },
    /// Create a new regular session and open it
    NewSession {
        #[arg(long)]
        space: Option<String>,
        title: Option<String>,
    },
    /// Show issues in the given (or active) space
    Issues { space: Option<String> },
    /// Create a new issue
    NewIssue {
        #[arg(long)]
        space: Option<String>,
        #[arg(long)]
        description: Option<String>,
        title: String,
    },
    /// Send a message to the currently open session
    Send { text: String },
    /// Interrupt the currently running turn
    Interrupt,
    /// Show the User Inbox ("For Me"); without --list it switches the TUI view
    Inbox {
        /// Print open inbox items instead of switching the TUI view
        #[arg(long)]
        list: bool,
        /// Optional space (ID or name) to scope to
        space: Option<String>,
    },
    /// Mark an inbox item done (optionally with a resolution note)
    InboxDone {
        item_id: String,
        #[arg(long)]
        note: Option<String>,
    },
    /// Dismiss an inbox item
    InboxDismiss {
        item_id: String,
        #[arg(long)]
        note: Option<String>,
    },
    /// Reopen a resolved inbox item
    InboxReopen { item_id: String },
    /// Force-refresh state from horsie-server
    Refresh,
    /// Quit horsie-tui
    Quit,
    /// Send a raw AppCommand JSON payload
    Raw { json_command: String },
    /// Open a Spotlight-style menu (fuzzel/wmenu/rofi/fzf) powered by horsie-tui's live state
    Launch {
        /// Menu binary to use: auto, fuzzel, wmenu, rofi, or fzf
        #[arg(long, default_value = "auto")]
        menu: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = TuiConfig::resolve(None, None, cli.socket, None, None, None, None);

    match cli.command {
        Sub::Ping => {
            let resp = send_ipc_request(&cfg.socket_path, &IpcRequest::Ping).await?;
            print_response(&resp, cli.json)?;
        }
        Sub::State => {
            let resp = send_ipc_request(&cfg.socket_path, &IpcRequest::GetState).await?;
            match resp {
                IpcResponse::State { state } => {
                    println!("{}", serde_json::to_string_pretty(&state)?);
                }
                other => print_response(&other, true)?,
            }
        }
        Sub::ShowSpaces => send_cmd(&cfg.socket_path, AppCommand::ShowSpaces, cli.json).await?,
        Sub::SwitchSpace { space } => {
            send_cmd(&cfg.socket_path, AppCommand::SwitchSpace { space }, cli.json).await?
        }
        Sub::Maintainer { space } => {
            send_cmd(
                &cfg.socket_path,
                AppCommand::OpenMaintainer { space },
                cli.json,
            )
            .await?
        }
        Sub::Sessions { space } => {
            send_cmd(
                &cfg.socket_path,
                AppCommand::ShowSessions { space },
                cli.json,
            )
            .await?
        }
        Sub::OpenSession { session_id } => {
            send_cmd(
                &cfg.socket_path,
                AppCommand::OpenSession { session_id },
                cli.json,
            )
            .await?
        }
        Sub::NewSession { space, title } => {
            send_cmd(
                &cfg.socket_path,
                AppCommand::CreateSession { space, title },
                cli.json,
            )
            .await?
        }
        Sub::Issues { space } => {
            send_cmd(&cfg.socket_path, AppCommand::ShowIssues { space }, cli.json).await?
        }
        Sub::NewIssue {
            space,
            description,
            title,
        } => {
            send_cmd(
                &cfg.socket_path,
                AppCommand::CreateIssue {
                    space,
                    title,
                    description,
                },
                cli.json,
            )
            .await?
        }
        Sub::Send { text } => {
            send_cmd(&cfg.socket_path, AppCommand::SendMessage { text }, cli.json).await?
        }
        Sub::Interrupt => send_cmd(&cfg.socket_path, AppCommand::Interrupt, cli.json).await?,
        Sub::Inbox { list: true, .. } => {
            let resp = send_ipc_request(&cfg.socket_path, &IpcRequest::GetState).await?;
            let IpcResponse::State { state } = resp else {
                return print_response(&resp, true);
            };
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&state.user_inbox)?);
            } else {
                println!("{} open", state.user_inbox_open_count);
                for item in &state.user_inbox {
                    println!(
                        "{}  [{:?}/{:?}] {}  — {}",
                        item.id,
                        item.urgency,
                        item.kind,
                        item.title,
                        item.space_name.as_deref().unwrap_or(&item.space_id)
                    );
                }
            }
        }
        Sub::Inbox { space, .. } => {
            send_cmd(&cfg.socket_path, AppCommand::ShowInbox { space }, cli.json).await?
        }
        Sub::InboxDone { item_id, note } => {
            send_cmd(
                &cfg.socket_path,
                AppCommand::ResolveInboxItem {
                    item_id,
                    status: "done".into(),
                    note,
                },
                cli.json,
            )
            .await?
        }
        Sub::InboxDismiss { item_id, note } => {
            send_cmd(
                &cfg.socket_path,
                AppCommand::ResolveInboxItem {
                    item_id,
                    status: "dismissed".into(),
                    note,
                },
                cli.json,
            )
            .await?
        }
        Sub::InboxReopen { item_id } => {
            send_cmd(&cfg.socket_path, AppCommand::ReopenInboxItem { item_id }, cli.json).await?
        }
        Sub::Refresh => send_cmd(&cfg.socket_path, AppCommand::Refresh, cli.json).await?,
        Sub::Quit => send_cmd(&cfg.socket_path, AppCommand::Quit, cli.json).await?,
        Sub::Raw { json_command } => {
            let cmd: AppCommand =
                serde_json::from_str(&json_command).context("parse AppCommand JSON")?;
            send_cmd(&cfg.socket_path, cmd, cli.json).await?;
        }
        Sub::Launch { menu } => {
            run_launcher(&cfg.socket_path, &menu, cli.json).await?;
        }
    }

    Ok(())
}

async fn send_cmd(socket: &Path, command: AppCommand, as_json: bool) -> Result<()> {
    let resp = send_ipc_request(socket, &IpcRequest::Command { command }).await?;
    print_response(&resp, as_json)
}

fn print_response(resp: &IpcResponse, as_json: bool) -> Result<()> {
    if as_json {
        println!("{}", serde_json::to_string_pretty(resp)?);
        return Ok(());
    }
    match resp {
        IpcResponse::Pong => println!("pong"),
        IpcResponse::State { state } => {
            println!("{}", serde_json::to_string_pretty(state)?);
        }
        IpcResponse::Ack { message, .. } => println!("{message}"),
        IpcResponse::Error { message } => bail!("{message}"),
    }
    Ok(())
}

async fn run_launcher(socket: &Path, menu: &str, as_json: bool) -> Result<()> {
    let resp = send_ipc_request(socket, &IpcRequest::GetState).await?;
    let state = match resp {
        IpcResponse::State { state } => state,
        IpcResponse::Error { message } => bail!("{message}"),
        _ => bail!("unexpected IPC response"),
    };

    let entries = build_launcher_entries(&state);
    if entries.is_empty() {
        bail!("no launcher items available");
    }

    let menu_input = entries
        .iter()
        .map(|(label, _)| label.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    let Some(choice) = pick_with_menu(menu, &menu_input)? else {
        return Ok(());
    };

    if let Some((_, cmd)) = entries.into_iter().find(|(label, _)| label == &choice) {
        send_cmd(socket, cmd, as_json).await?;
    }
    Ok(())
}

fn build_launcher_entries(state: &StateSnapshot) -> Vec<(String, AppCommand)> {
    let mut entries = Vec::new();

    for item in state
        .user_inbox
        .iter()
        .filter(|i| matches!(i.status, horsie_api::user_inbox::UserInboxStatus::Open))
    {
        let space = item.space_name.as_deref().unwrap_or(&item.space_id);
        let label = format!("inbox: {}  [{space}]  ({})", item.title, item.id);
        let cmd = match item.session_id.clone() {
            Some(session_id) => AppCommand::OpenSession { session_id },
            None => AppCommand::ShowInbox { space: None },
        };
        entries.push((label, cmd));
    }

    for sp in &state.spaces {
        let mut meta = Vec::new();
        if sp.is_root {
            meta.push("root".to_string());
        }
        if sp.maintainer_running {
            meta.push("running".to_string());
        }
        if sp.unread_inbox_count > 0 {
            meta.push(format!("{} unread", sp.unread_inbox_count));
        }
        meta.push(format!("{} sessions", sp.session_count));
        meta.push(format!("{} issues", sp.open_issue_count));
        let label = format!("space: {}  [{}]", sp.name, meta.join(" · "));
        entries.push((
            label,
            AppCommand::SwitchSpace {
                space: sp.id.clone(),
            },
        ));
    }

    for sess in &state.sessions {
        let prefix = if sess.is_running { "● " } else { "" };
        let label = format!("session: {prefix}{}  ({})", sess.title, sess.id);
        entries.push((
            label,
            AppCommand::OpenSession {
                session_id: sess.id.clone(),
            },
        ));
    }

    entries.push((
        "action: New session in active space".to_string(),
        AppCommand::CreateSession {
            space: None,
            title: None,
        },
    ));
    entries.push((
        "action: Show all spaces".to_string(),
        AppCommand::ShowSpaces,
    ));
    entries.push((
        "action: Show sessions in active space".to_string(),
        AppCommand::ShowSessions { space: None },
    ));
    entries.push((
        "action: Show issues in active space".to_string(),
        AppCommand::ShowIssues { space: None },
    ));
    entries.push((
        format!("action: Show inbox ({} open)", state.user_inbox_open_count),
        AppCommand::ShowInbox { space: None },
    ));
    entries.push((
        "action: Refresh state".to_string(),
        AppCommand::Refresh,
    ));

    entries
}

fn pick_with_menu(menu: &str, input: &str) -> Result<Option<String>> {
    let candidates: Vec<(&str, &[&str])> = match menu {
        "auto" => vec![
            ("fuzzel", &["--dmenu", "--prompt", "Ti > "]),
            ("wmenu", &["-p", "Ti > "]),
            ("rofi", &["-dmenu", "-p", "Ti"]),
            ("fzf", &["--prompt", "Ti > "]),
        ],
        "fuzzel" => vec![("fuzzel", &["--dmenu", "--prompt", "Ti > "])],
        "wmenu" => vec![("wmenu", &["-p", "Ti > "])],
        "rofi" => vec![("rofi", &["-dmenu", "-p", "Ti"])],
        "fzf" => vec![("fzf", &["--prompt", "Ti > "])],
        other => bail!("unsupported menu '{other}' (expected auto, fuzzel, wmenu, rofi, fzf)"),
    };

    for (bin, args) in candidates {
        let Ok(mut child) = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
        else {
            continue;
        };

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.as_bytes());
        }
        let output = child.wait_with_output()?;
        if !output.status.success() {
            return Ok(None);
        }
        let selected = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Ok((!selected.is_empty()).then_some(selected));
    }

    bail!("no supported menu binary found (tried fuzzel, wmenu, rofi, fzf)")
}
