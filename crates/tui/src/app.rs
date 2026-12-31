use crate::config::TuiConfig;
use crate::ipc::{IncomingIpc, start_ipc_server};
use crate::protocol::{AppCommand, IpcRequest, IpcResponse, ViewKind};
use crate::state::{AppState, InputMode, SseFollowUp, issue_status_label, next_issue_status};
use crate::ui;
use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::io;
use std::time::Duration;
use horsie_api::events::{
    ApprovalDecision, SubmitApprovalDecisionRequest, SubmitQuestionAnswerRequest,
};
use horsie_api::issues::{CreateIssueRequest, IssueStatus, UpdateIssueRequest};
use horsie_api::pages::{ChoiceKind, PageStatus};
use horsie_api::sessions::{CreateSessionRequest, SendMessageRequest};
use horsie_client::{ClientError, ConnectionState, StreamItem, TiClient};
use tokio::sync::mpsc;
use uuid::Uuid;

fn is_not_found(err: &ClientError) -> bool {
    matches!(err, ClientError::Api { status: 404, .. })
}

/// Parses a `:` command bar line into the shared [`AppCommand`] enum.
pub fn parse_command_line(input: &str) -> Result<AppCommand, String> {
    let trimmed = input.trim().trim_start_matches(':').trim();
    if trimmed.is_empty() {
        return Err("empty command".to_string());
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let verb = parts.next().unwrap_or("").to_lowercase();
    let rest = parts.next().map(str::trim).filter(|s| !s.is_empty());

    match verb.as_str() {
        "spaces" | "ls" => Ok(AppCommand::ShowSpaces),
        "space" | "sw" | "switch" => {
            let space = rest.ok_or_else(|| "usage: space <id-or-name>".to_string())?;
            Ok(AppCommand::SwitchSpace {
                space: space.to_string(),
            })
        }
        "maintainer" | "m" => Ok(AppCommand::OpenMaintainer {
            space: rest.map(str::to_string),
        }),
        "sessions" | "s" => Ok(AppCommand::ShowSessions {
            space: rest.map(str::to_string),
        }),
        "session" | "open" => {
            let session_id = rest.ok_or_else(|| "usage: session <session-id>".to_string())?;
            Ok(AppCommand::OpenSession {
                session_id: session_id.to_string(),
            })
        }
        "new-session" | "ns" => Ok(AppCommand::CreateSession {
            space: None,
            title: rest.map(str::to_string),
        }),
        "issues" | "i" => Ok(AppCommand::ShowIssues {
            space: rest.map(str::to_string),
        }),
        "pages" | "p" => Ok(AppCommand::ShowPages {
            space: rest.map(str::to_string),
        }),
        "page" => {
            let page_id = rest.ok_or_else(|| "usage: page <page-id>".to_string())?;
            Ok(AppCommand::OpenPage {
                page_id: page_id.to_string(),
            })
        }
        "new-issue" | "ni" => {
            let title = rest.ok_or_else(|| "usage: new-issue <title>".to_string())?;
            Ok(AppCommand::CreateIssue {
                space: None,
                title: title.to_string(),
                description: None,
            })
        }
        "send" => {
            let text = rest.ok_or_else(|| "usage: send <message>".to_string())?;
            Ok(AppCommand::SendMessage {
                text: text.to_string(),
            })
        }
        "inbox" | "b" | "for-me" => Ok(AppCommand::ShowInbox {
            space: rest.map(str::to_string),
        }),
        "stop" | "interrupt" => Ok(AppCommand::Interrupt),
        "refresh" | "r" => Ok(AppCommand::Refresh),
        "quit" | "q" | "exit" => Ok(AppCommand::Quit),
        other => Err(format!("unknown command: {other}")),
    }
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

pub async fn run(config: TuiConfig) -> Result<()> {
    let http = config.build_http_client()?;
    let client = TiClient::with_http_client(&config.server_url, config.token.clone(), http)?;
    let mut state = AppState::new(config.server_url.clone());

    let (ipc_tx, mut ipc_rx) = mpsc::unbounded_channel::<IncomingIpc>();
    let _ipc_guard = start_ipc_server(config.socket_path.clone(), ipc_tx)?;

    let mut sse = client.subscribe_events(None, None)?;

    if let Err(err) = bootstrap_state(&client, &mut state).await {
        state.set_connection(ConnectionState::Disconnected {
            reason: err.to_string(),
        });
        state.set_notice(format!("Initial sync failed: {err}"));
    }

    let _term_guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut term_events = EventStream::new();
    let mut spinner_tick = tokio::time::interval(Duration::from_millis(120));
    spinner_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut should_quit = false;

    while !should_quit {
        terminal.draw(|frame| ui::render(frame, &state))?;

        tokio::select! {
            _ = spinner_tick.tick(), if state.active_session_running => {
                state.spinner_frame = state.spinner_frame.wrapping_add(1);
            }

            maybe_term = term_events.next() => {
                if let Some(Ok(ev)) = maybe_term {
                    match ev {
                        Event::Key(key) => {
                            if let Some(cmd) = handle_key_event(&client, &mut state, key).await {
                                if matches!(cmd, AppCommand::Quit) {
                                    should_quit = true;
                                } else {
                                    let restore_draft = match &cmd {
                                        AppCommand::SendMessage { text } => Some(text.clone()),
                                        _ => None,
                                    };
                                    if let Err(err) = execute_command(&client, &mut state, cmd).await {
                                        if let Some(draft) = restore_draft {
                                            state.set_input(draft);
                                            state.input_mode = InputMode::Compose;
                                        }
                                        state.set_notice(format!("Error: {err}"));
                                    }
                                }
                            }
                        }
                        Event::Resize(_, _) => {}
                        _ => {}
                    }
                }
            }

            maybe_sse = sse.recv() => {
                if let Some(item) = maybe_sse {
                    match item {
                        StreamItem::State(conn) => {
                            state.set_connection(conn);
                        }
                        StreamItem::Event(ev) => {
                            let follow_up = state.apply_sse_event(ev);
                            handle_sse_followup(&client, &mut state, follow_up).await;
                        }
                    }
                }
            }

            maybe_ipc = ipc_rx.recv() => {
                if let Some(incoming) = maybe_ipc {
                    let response = match incoming.request {
                        IpcRequest::Ping => IpcResponse::Pong,
                        IpcRequest::GetState => IpcResponse::State {
                            state: state.snapshot(),
                        },
                        IpcRequest::Command { command } => {
                            if matches!(command, AppCommand::Quit) {
                                should_quit = true;
                                IpcResponse::Ack {
                                    message: "quitting".to_string(),
                                    state: state.snapshot(),
                                }
                            } else {
                                match execute_command(&client, &mut state, command).await {
                                    Ok(msg) => IpcResponse::Ack {
                                        message: msg,
                                        state: state.snapshot(),
                                    },
                                    Err(err) => IpcResponse::Error {
                                        message: err.to_string(),
                                    },
                                }
                            }
                        }
                    };
                    let _ = incoming.reply.send(response);
                }
            }
        }
    }

    Ok(())
}

async fn bootstrap_state(client: &TiClient, state: &mut AppState) -> Result<()> {
    let spaces = client.list_spaces().await?;
    state.apply_spaces(spaces.clone());

    for sp in &spaces {
        if let Ok(view) = client.get_space_view(&sp.id, false).await {
            state.apply_space_view(view);
        }
    }

    refresh_user_inbox(client, state).await;

    if let Some(first_id) = state.spaces.first().map(|s| s.id.clone())
        && let Err(err) = execute_command(
            client,
            state,
            AppCommand::OpenMaintainer {
                space: Some(first_id),
            },
        )
        .await
    {
        state.active_view = ViewKind::SpacesList;
        state.set_notice(format!("Loaded spaces ({err})"));
    }
    Ok(())
}

async fn refresh_user_inbox(client: &TiClient, state: &mut AppState) {
    match client.list_user_inbox(Some("all"), None).await {
        Ok(resp) => state.apply_user_inbox(resp.items, resp.open_count),
        Err(err) if is_not_found(&err) => state.inbox_unavailable = true,
        Err(_) => {}
    }
}

async fn handle_sse_followup(client: &TiClient, state: &mut AppState, follow_up: SseFollowUp) {
    match follow_up {
        SseFollowUp::None => {}
        SseFollowUp::RefreshUserInbox => refresh_user_inbox(client, state).await,
        SseFollowUp::RefreshSpaces => {
            if let Ok(spaces) = client.list_spaces().await {
                state.apply_spaces(spaces);
            }
            if let Some(sid) = state.active_space_id.clone()
                && let Ok(view) = client.get_space_view(&sid, false).await
            {
                state.apply_space_view(view);
            }
        }
        SseFollowUp::RefreshSpace(space_id) => {
            if let Ok(view) = client.get_space_view(&space_id, false).await {
                state.apply_space_view(view);
            }
        }
        SseFollowUp::RefreshIssues(space_id) => {
            if let Ok(issues) = client.list_space_issues(&space_id, None).await {
                state.apply_space_issues(&space_id, issues);
            }
            if let Some(detail_id) = state.active_issue_detail.as_ref().map(|d| d.issue.id.clone())
                && state.active_view == ViewKind::IssueDetail
                && let Ok(detail) = client.get_issue(&detail_id).await
            {
                state.active_issue_detail = Some(detail);
            }
        }
        SseFollowUp::RefreshPages(space_id) => {
            if let Ok(pages) = client.list_pages(&space_id, None, None).await {
                state.pages_unavailable = false;
                state.apply_space_pages(&space_id, pages);
            }
            if let Some(page_id) = state.active_page.as_ref().map(|p| p.id.clone())
                && state.active_view == ViewKind::PageViewer
                && let Ok(page) = client.get_page(&page_id).await
            {
                state.apply_active_page(page);
            }
        }
        SseFollowUp::RefreshActiveSession => {
            if let Some(sess_id) = state.active_session_id.clone()
                && let Ok(view) = client.get_session_view(&sess_id, Some(200), None, false).await
            {
                let is_maint = state.active_session_is_maintainer;
                state.apply_session_view(view, is_maint);
            }
        }
    }
}

/// Unified command dispatcher shared by in-TUI shortcuts, `:` command bar, and external IPC launchers.
pub async fn execute_command(
    client: &TiClient,
    state: &mut AppState,
    cmd: AppCommand,
) -> Result<String> {
    match cmd {
        AppCommand::ShowSpaces => {
            if let Ok(spaces) = client.list_spaces().await {
                state.apply_spaces(spaces);
            }
            state.active_view = ViewKind::SpacesList;
            state.selected_index = state
                .active_space_id
                .as_deref()
                .and_then(|id| state.spaces.iter().position(|s| s.id == id))
                .unwrap_or(0);
            state.set_notice("Spaces");
            Ok("switched to spaces list".to_string())
        }

        AppCommand::SwitchSpace { space } => {
            let space_id = resolve_or_refresh_space(client, state, &space).await?;
            let view = client.get_space_view(&space_id, false).await?;
            let maintainer_sid = view.bots.first().map(|b| b.bot.session_id.clone());
            state.apply_space_view(view);
            state.active_space_id = Some(space_id.clone());

            if let Some(sid) = maintainer_sid {
                let sview = client.get_session_view(&sid, Some(200), None, false).await?;
                state.apply_session_view(sview, true);
                let name = state
                    .active_space()
                    .map(|s| s.name.clone())
                    .unwrap_or(space_id);
                state.set_notice(format!("Switched to space: {name}"));
                Ok(format!("switched to space {name}"))
            } else {
                state.active_view = ViewKind::SessionsList;
                state.selected_index = 0;
                Ok(format!("switched to space {space_id} (no maintainer bot)"))
            }
        }

        AppCommand::OpenMaintainer { space } => {
            let space_id = match space {
                Some(q) => resolve_or_refresh_space(client, state, &q).await?,
                None => state
                    .active_space_id
                    .clone()
                    .or_else(|| state.spaces.first().map(|s| s.id.clone()))
                    .ok_or_else(|| anyhow::anyhow!("no spaces available"))?,
            };
            let view = client.get_space_view(&space_id, false).await?;
            let maintainer_sid = view
                .bots
                .first()
                .map(|b| b.bot.session_id.clone())
                .ok_or_else(|| anyhow::anyhow!("space {space_id} has no maintainer bot"))?;
            state.apply_space_view(view);
            let sview = client
                .get_session_view(&maintainer_sid, Some(200), None, false)
                .await?;
            state.apply_session_view(sview, true);
            state.set_notice("Opened maintainer session");
            Ok(format!("opened maintainer session {maintainer_sid}"))
        }

        AppCommand::ShowSessions { space } => {
            let space_id = match space {
                Some(q) => resolve_or_refresh_space(client, state, &q).await?,
                None => state
                    .active_space_id
                    .clone()
                    .or_else(|| state.spaces.first().map(|s| s.id.clone()))
                    .ok_or_else(|| anyhow::anyhow!("no spaces available"))?,
            };
            let view = client
                .get_space_view(&space_id, state.show_archived_sessions)
                .await?;
            state.apply_space_view(view);
            state.active_space_id = Some(space_id.clone());
            state.active_view = ViewKind::SessionsList;
            state.selected_index = 0;
            let notice = if state.show_archived_sessions {
                "Sessions (including archived)"
            } else {
                "Sessions"
            };
            state.set_notice(notice);
            Ok(format!("showing sessions for {space_id}"))
        }

        AppCommand::OpenSession { session_id } => {
            let sview = client
                .get_session_view(&session_id, Some(200), None, false)
                .await?;
            let is_maint = state.is_maintainer_session(&session_id);
            state.apply_session_view(sview, is_maint);
            state.set_notice(format!("Opened session {session_id}"));
            Ok(format!("opened session {session_id}"))
        }

        AppCommand::CreateSession { space, title } => {
            let space_id = match space {
                Some(q) => resolve_or_refresh_space(client, state, &q).await?,
                None => state
                    .active_space_id
                    .clone()
                    .or_else(|| state.spaces.first().map(|s| s.id.clone()))
                    .ok_or_else(|| anyhow::anyhow!("no spaces available"))?,
            };
            let req = CreateSessionRequest::new(space_id.clone(), title, None);
            let session = client.create_session(&req).await?;
            if let Ok(view) = client.get_space_view(&space_id, false).await {
                state.apply_space_view(view);
            }
            let sview = client
                .get_session_view(&session.id, Some(200), None, false)
                .await?;
            state.apply_session_view(sview, false);
            state.set_notice(format!("Created session: {}", session.title));
            Ok(format!("created session {}", session.id))
        }

        AppCommand::ShowIssues { space } => {
            let space_id = match space {
                Some(q) => resolve_or_refresh_space(client, state, &q).await?,
                None => state
                    .active_space_id
                    .clone()
                    .or_else(|| state.spaces.first().map(|s| s.id.clone()))
                    .ok_or_else(|| anyhow::anyhow!("no spaces available"))?,
            };
            let issues = client.list_space_issues(&space_id, None).await?;
            state.apply_space_issues(&space_id, issues);
            state.active_space_id = Some(space_id.clone());
            state.active_view = ViewKind::IssuesList;
            state.selected_index = 0;
            state.set_notice(format!("Issues [{}]", state.issue_filter.label()));
            Ok(format!("showing issues for {space_id}"))
        }

        AppCommand::OpenIssue { issue_id } => {
            let detail = client.get_issue(&issue_id).await?;
            let num = detail.issue.number;
            state.active_issue_detail = Some(detail);
            state.detail_scroll = 0;
            state.active_view = ViewKind::IssueDetail;
            state.set_notice(format!("Issue #{num}"));
            Ok(format!("opened issue #{num}"))
        }

        AppCommand::MoveIssueStatus { issue_id, status } => {
            let req = UpdateIssueRequest::new(None, None, Some(status.clone()), None, None);
            let updated = client.update_issue(&issue_id, &req).await?;
            let space_id = updated.space_id.clone();
            let num = updated.number;
            let status_label = issue_status_label(&updated.status);
            if let Some(ref mut detail) = state.active_issue_detail
                && detail.issue.id == updated.id
            {
                detail.issue = updated;
            }
            if let Ok(issues) = client.list_space_issues(&space_id, None).await {
                state.apply_space_issues(&space_id, issues);
            }
            let max_idx = state.filtered_issues().len().saturating_sub(1);
            state.selected_index = state.selected_index.min(max_idx);
            state.set_notice(format!("Moved #{num} → {status_label}"));
            Ok(format!("moved issue #{num} to {status_label}"))
        }

        AppCommand::StopSession { session_id } => {
            client.interrupt_session(&session_id).await?;
            if let Some(sid) = state.active_space_id.clone()
                && let Ok(view) = client
                    .get_space_view(&sid, state.show_archived_sessions)
                    .await
            {
                state.apply_space_view(view);
            }
            state.set_notice("Stop requested");
            Ok(format!("stopped session {session_id}"))
        }

        AppCommand::ArchiveSession { session_id } => {
            client.archive_session(&session_id).await?;
            if let Some(sid) = state.active_space_id.clone()
                && let Ok(view) = client
                    .get_space_view(&sid, state.show_archived_sessions)
                    .await
            {
                state.apply_space_view(view);
            }
            let max_idx = state.visible_sessions().len().saturating_sub(1);
            state.selected_index = state.selected_index.min(max_idx);
            state.set_notice("Session archived");
            Ok(format!("archived session {session_id}"))
        }

        AppCommand::ShowPages { space } => {
            if !matches!(state.active_view, ViewKind::PagesList | ViewKind::PageViewer) {
                state.pages_return_view = state.active_view;
            }
            let space_id = match space {
                Some(q) => resolve_or_refresh_space(client, state, &q).await?,
                None => state
                    .active_space_id
                    .clone()
                    .or_else(|| state.spaces.first().map(|s| s.id.clone()))
                    .ok_or_else(|| anyhow::anyhow!("no spaces available"))?,
            };
            state.active_space_id = Some(space_id.clone());
            match client.list_pages(&space_id, None, None).await {
                Ok(pages) => {
                    state.pages_unavailable = false;
                    let open_pages: Vec<String> = pages
                        .iter()
                        .filter(|p| matches!(p.status, PageStatus::Open))
                        .map(|p| p.id.clone())
                        .collect();
                    let active_sess_idx = state
                        .active_session_id
                        .as_deref()
                        .and_then(|sid| pages.iter().position(|p| p.session_id == sid));
                    state.apply_space_pages(&space_id, pages);

                    if open_pages.len() == 1 {
                        let page_id = open_pages[0].clone();
                        match client.get_page(&page_id).await {
                            Ok(page) => {
                                let title = page.title.clone();
                                state.apply_active_page(page);
                                state.active_view = ViewKind::PageViewer;
                                state.set_notice(format!("Opened page: {title}"));
                                return Ok(format!("opened page {page_id}"));
                            }
                            Err(err) if is_not_found(&err) => {
                                state.pages_unavailable = true;
                                state.active_view = ViewKind::PagesList;
                                state.set_notice("Pages not available on this server");
                                return Ok("pages unavailable".to_string());
                            }
                            Err(err) => return Err(err.into()),
                        }
                    }

                    state.active_view = ViewKind::PagesList;
                    state.selected_index = active_sess_idx.unwrap_or(0);
                    state.set_notice("Pages");
                    Ok(format!("showing pages for {space_id}"))
                }
                Err(err) if is_not_found(&err) => {
                    state.pages_unavailable = true;
                    state.active_view = ViewKind::PagesList;
                    state.set_notice("Pages not available on this server");
                    Ok("pages unavailable".to_string())
                }
                Err(err) => Err(err.into()),
            }
        }

        AppCommand::OpenPage { page_id } => {
            match client.get_page(&page_id).await {
                Ok(page) => {
                    state.pages_unavailable = false;
                    let title = page.title.clone();
                    state.apply_active_page(page);
                    state.active_view = ViewKind::PageViewer;
                    state.set_notice(format!("Page: {title}"));
                    Ok(format!("opened page {page_id}"))
                }
                Err(err) if is_not_found(&err) => {
                    state.pages_unavailable = true;
                    state.active_view = ViewKind::PagesList;
                    state.set_notice("Pages not available on this server");
                    Ok("pages unavailable".to_string())
                }
                Err(err) => Err(err.into()),
            }
        }

        AppCommand::SubmitPage { page_id } => {
            let responses = state.page_draft_entries();
            match client
                .submit_page(&page_id, Some(responses), Some(true))
                .await
            {
                Ok(resp) => {
                    let notified = resp.notified_session;
                    state.apply_active_page(resp.page);
                    if let Some(sid) = state.active_space_id.clone()
                        && let Ok(pages) = client.list_pages(&sid, None, None).await
                    {
                        state.apply_space_pages(&sid, pages);
                    }
                    let note = if notified {
                        "Page submitted — session notified"
                    } else {
                        "Page submitted"
                    };
                    state.set_notice(note);
                    Ok(note.to_string())
                }
                Err(err) if is_not_found(&err) => {
                    state.pages_unavailable = true;
                    state.set_notice("Pages not available on this server");
                    Ok("pages unavailable".to_string())
                }
                Err(err) => Err(err.into()),
            }
        }

        AppCommand::ReopenPage { page_id } => {
            match client.reopen_page(&page_id).await {
                Ok(page) => {
                    state.apply_active_page(page);
                    if let Some(sid) = state.active_space_id.clone()
                        && let Ok(pages) = client.list_pages(&sid, None, None).await
                    {
                        state.apply_space_pages(&sid, pages);
                    }
                    state.set_notice("Page reopened");
                    Ok("page reopened".to_string())
                }
                Err(err) if is_not_found(&err) => {
                    state.pages_unavailable = true;
                    state.set_notice("Pages not available on this server");
                    Ok("pages unavailable".to_string())
                }
                Err(err) => Err(err.into()),
            }
        }

        AppCommand::CreateIssue {
            space,
            title,
            description,
        } => {
            let space_id = match space {
                Some(q) => resolve_or_refresh_space(client, state, &q).await?,
                None => state
                    .active_space_id
                    .clone()
                    .or_else(|| state.spaces.first().map(|s| s.id.clone()))
                    .ok_or_else(|| anyhow::anyhow!("no spaces available"))?,
            };
            let req = CreateIssueRequest::new(
                title.clone(),
                description,
                None,
                None,
                None,
                None,
                None,
            );
            let issue = client.create_space_issue(&space_id, &req).await?;
            if let Ok(issues) = client.list_space_issues(&space_id, None).await {
                state.apply_space_issues(&space_id, issues);
            }
            state.active_space_id = Some(space_id);
            state.active_view = ViewKind::IssuesList;
            state.set_notice(format!("Created issue #{}: {}", issue.number, issue.title));
            Ok(format!("created issue #{}", issue.number))
        }

        AppCommand::SendMessage { text } => {
            let session_id = state
                .active_session_id
                .clone()
                .ok_or_else(|| anyhow::anyhow!("no active session"))?;
            let trimmed = text.trim();
            if trimmed.is_empty() {
                anyhow::bail!("message cannot be empty");
            }

            let client_msg_id = Uuid::new_v4().to_string();
            state.push_optimistic_user_message(client_msg_id.clone(), trimmed.to_string());

            let req = SendMessageRequest::new(
                trimmed.to_string(),
                None,
                None,
                Some(client_msg_id.clone()),
            );
            match client.send_message(&session_id, &req).await {
                Ok(resp) => {
                    state.active_session_running = true;
                    state.scroll_from_bottom = 0;
                    let note = if resp.queued {
                        match resp.delivery.as_deref() {
                            Some(d) => format!("Message queued ({d})"),
                            None => "Message queued".to_string(),
                        }
                    } else {
                        "Sent".to_string()
                    };
                    state.set_notice(note.clone());
                    Ok(note)
                }
                Err(err) => {
                    state.remove_message_by_id(&client_msg_id);
                    Err(err.into())
                }
            }
        }

        AppCommand::ShowInbox { space } => {
            if let Some(q) = space {
                let sid = resolve_or_refresh_space(client, state, &q).await?;
                state.active_space_id = Some(sid);
                state.inbox_space_only = true;
            }
            refresh_user_inbox(client, state).await;
            state.active_view = ViewKind::Inbox;
            state.selected_index = 0;
            let msg = format!("Inbox · {} open", state.user_inbox_open_count);
            state.set_notice(msg.clone());
            Ok(msg)
        }

        AppCommand::ResolveInboxItem {
            item_id,
            status,
            note,
        } => {
            let status = status.trim().to_lowercase();
            if !matches!(status.as_str(), "done" | "dismissed") {
                anyhow::bail!("status must be 'done' or 'dismissed'");
            }
            let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            let item = client
                .resolve_user_inbox_item(&item_id, &status, note.as_deref())
                .await?;
            let title = item.title.clone();
            state.upsert_user_inbox_item(item);
            let msg = format!("Marked {status}: {title}");
            state.set_notice(msg.clone());
            Ok(msg)
        }

        AppCommand::ReopenInboxItem { item_id } => {
            let item = client.reopen_user_inbox_item(&item_id).await?;
            let title = item.title.clone();
            state.upsert_user_inbox_item(item);
            let msg = format!("Reopened: {title}");
            state.set_notice(msg.clone());
            Ok(msg)
        }

        AppCommand::Interrupt => {
            let session_id = state
                .active_session_id
                .clone()
                .ok_or_else(|| anyhow::anyhow!("no active session"))?;
            client.interrupt_session(&session_id).await?;
            state.set_notice("Interrupt requested");
            Ok("interrupt requested".to_string())
        }

        AppCommand::Refresh => {
            let spaces = client.list_spaces().await?;
            state.apply_spaces(spaces);
            if let Some(sid) = state.active_space_id.clone() {
                if let Ok(view) = client
                    .get_space_view(&sid, state.show_archived_sessions)
                    .await
                {
                    state.apply_space_view(view);
                }
                if matches!(state.active_view, ViewKind::IssuesList | ViewKind::IssueDetail)
                    && let Ok(issues) = client.list_space_issues(&sid, None).await
                {
                    state.apply_space_issues(&sid, issues);
                }
                if matches!(state.active_view, ViewKind::PagesList | ViewKind::PageViewer) {
                    match client.list_pages(&sid, None, None).await {
                        Ok(pages) => {
                            state.pages_unavailable = false;
                            state.apply_space_pages(&sid, pages);
                        }
                        Err(err) if is_not_found(&err) => {
                            state.pages_unavailable = true;
                        }
                        Err(_) => {}
                    }
                }
            }
            if state.active_view == ViewKind::IssueDetail
                && let Some(issue_id) = state.active_issue_detail.as_ref().map(|d| d.issue.id.clone())
                && let Ok(detail) = client.get_issue(&issue_id).await
            {
                state.active_issue_detail = Some(detail);
            }
            refresh_user_inbox(client, state).await;
            if state.active_view == ViewKind::PageViewer
                && let Some(page_id) = state.active_page.as_ref().map(|p| p.id.clone())
                && let Ok(page) = client.get_page(&page_id).await
            {
                state.apply_active_page(page);
            }
            if let Some(sess_id) = state.active_session_id.clone()
                && matches!(
                    state.active_view,
                    ViewKind::MaintainerSession | ViewKind::RegularSession
                )
                && let Ok(sview) = client.get_session_view(&sess_id, Some(200), None, false).await
            {
                let is_maint = state.active_session_is_maintainer;
                state.apply_session_view(sview, is_maint);
            }
            state.set_notice("Refreshed");
            Ok("refreshed".to_string())
        }

        AppCommand::Quit => Ok("quitting".to_string()),
    }
}

/// Inbox-view key handling. Returns `Some(result)` when the key was consumed
/// (`result` being an optional command to execute), or `None` to fall through.
fn handle_inbox_key(state: &mut AppState, key: KeyEvent) -> Option<Option<AppCommand>> {
    let items = state.filtered_inbox_items();
    let len = items.len();
    let selected = items
        .get(state.selected_index)
        .map(|i| (i.id.clone(), i.status.clone(), i.session_id.clone()));
    drop(items);

    let is_open = |s: &horsie_api::user_inbox::UserInboxStatus| {
        matches!(s, horsie_api::user_inbox::UserInboxStatus::Open)
    };

    let result = match key.code {
        KeyCode::Down | KeyCode::Char('j') => {
            if len > 0 {
                state.selected_index = (state.selected_index + 1).min(len - 1);
            }
            None
        }
        KeyCode::Up | KeyCode::Char('k') => {
            state.selected_index = state.selected_index.saturating_sub(1);
            None
        }
        KeyCode::Char('f') => {
            state.inbox_filter = state.inbox_filter.next();
            state.selected_index = 0;
            state.set_notice(format!("Inbox filter: {}", state.inbox_filter.label()));
            None
        }
        KeyCode::Char('a') => {
            state.inbox_space_only = !state.inbox_space_only;
            state.selected_index = 0;
            let scope = if state.inbox_space_only {
                state
                    .active_space()
                    .map(|s| format!("space {}", s.name))
                    .unwrap_or_else(|| "active space".to_string())
            } else {
                "all spaces".to_string()
            };
            state.set_notice(format!("Inbox scope: {scope}"));
            None
        }
        KeyCode::Char('d') | KeyCode::Char('x') => match selected {
            Some((id, status, _)) if is_open(&status) => Some(AppCommand::ResolveInboxItem {
                item_id: id,
                status: if key.code == KeyCode::Char('d') { "done" } else { "dismissed" }
                    .to_string(),
                note: None,
            }),
            Some(_) => {
                state.set_notice("Item already resolved — press 'o' to reopen");
                None
            }
            None => None,
        },
        KeyCode::Char('n') => match selected {
            Some((id, status, _)) if is_open(&status) => {
                state.inbox_note_target_id = Some(id);
                state.input_mode = InputMode::InboxNotePrompt;
                state.clear_input();
                None
            }
            _ => None,
        },
        KeyCode::Char('o') => match selected {
            Some((id, status, _)) if !is_open(&status) => {
                Some(AppCommand::ReopenInboxItem { item_id: id })
            }
            _ => None,
        },
        KeyCode::Enter => match selected {
            Some((_, _, Some(session_id))) => Some(AppCommand::OpenSession { session_id }),
            Some(_) => {
                state.set_notice("No linked session for this item");
                None
            }
            None => None,
        },
        KeyCode::Esc => Some(AppCommand::OpenMaintainer { space: None }),
        _ => return None,
    };
    Some(result)
}

async fn resolve_or_refresh_space(
    client: &TiClient,
    state: &mut AppState,
    query: &str,
) -> Result<String> {
    if let Some(id) = state.resolve_space_id(query) {
        return Ok(id);
    }
    let spaces = client.list_spaces().await?;
    state.apply_spaces(spaces);
    state
        .resolve_space_id(query)
        .ok_or_else(|| anyhow::anyhow!("space not found: {query}"))
}

async fn handle_key_event(
    client: &TiClient,
    state: &mut AppState,
    key: KeyEvent,
) -> Option<AppCommand> {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return Some(AppCommand::Quit);
    }

    match state.input_mode {
        InputMode::Normal => handle_normal_key(client, state, key).await,
        InputMode::Compose => handle_prompt_key(state, key, true, |text| {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(AppCommand::SendMessage {
                    text: trimmed.to_string(),
                })
            }
        }),
        InputMode::CommandBar => handle_prompt_key(state, key, false, |_| None),
        InputMode::NewSessionPrompt => handle_prompt_key(state, key, false, |text| {
            let title = text.trim();
            Some(AppCommand::CreateSession {
                space: None,
                title: if title.is_empty() {
                    None
                } else {
                    Some(title.to_string())
                },
            })
        }),
        InputMode::NewIssuePrompt => handle_prompt_key(state, key, false, |text| {
            let title = text.trim();
            if title.is_empty() {
                None
            } else {
                Some(AppCommand::CreateIssue {
                    space: None,
                    title: title.to_string(),
                    description: None,
                })
            }
        }),
        InputMode::QuestionPrompt => {
            if let Some(submitted) = handle_text_edit_key(state, key, false) {
                let answer = submitted.trim().to_string();
                if let Some(q) = state.pending_question.clone() {
                    let req = SubmitQuestionAnswerRequest::new(vec![], Some(answer), false);
                    if let Err(err) = client.submit_question_answer(&q.id, &req).await {
                        state.set_notice(format!("Answer failed: {err}"));
                    } else {
                        state.pending_question = None;
                        state.selected_question_options.clear();
                        state.set_notice("Answer submitted");
                    }
                }
            }
            None
        }
        InputMode::InboxNotePrompt => {
            if let Some(submitted) = handle_text_edit_key(state, key, false)
                && let Some(item_id) = state.inbox_note_target_id.take()
            {
                let note = submitted.trim().to_string();
                return Some(AppCommand::ResolveInboxItem {
                    item_id,
                    status: "done".to_string(),
                    note: (!note.is_empty()).then_some(note),
                });
            }
            if state.input_mode == InputMode::Normal {
                state.inbox_note_target_id = None;
            }
            None
        }
        InputMode::PageTextPrompt => {
            if let Some(submitted) = handle_text_edit_key(state, key, true)
                && let Some(block_id) = state.page_text_target_block_id.take()
            {
                let is_note = state.page_text_is_note;
                state.page_text_is_note = false;
                if is_note {
                    state.page_set_note(&block_id, submitted);
                    state.set_notice("Note saved to draft");
                } else {
                    state.page_set_text(&block_id, submitted);
                    state.set_notice("Answer saved to draft");
                }
                if let Some(page_id) = state.active_page.as_ref().map(|p| p.id.clone()) {
                    let responses = state.page_draft_entries();
                    let _ = client.save_page_responses(&page_id, responses).await;
                }
            }
            None
        }
    }
}

fn handle_prompt_key<F>(
    state: &mut AppState,
    key: KeyEvent,
    allow_multiline: bool,
    on_submit: F,
) -> Option<AppCommand>
where
    F: FnOnce(&str) -> Option<AppCommand>,
{
    let mode = state.input_mode;
    if let Some(buf) = handle_text_edit_key(state, key, allow_multiline) {
        if mode == InputMode::CommandBar {
            let trimmed = buf.trim().trim_start_matches(':').trim().to_lowercase();
            if matches!(trimmed.as_str(), "help" | "h" | "?") {
                state.show_help = !state.show_help;
                return None;
            }
            match parse_command_line(&buf) {
                Ok(cmd) => Some(cmd),
                Err(err) => {
                    state.set_notice(err);
                    None
                }
            }
        } else {
            on_submit(&buf)
        }
    } else {
        None
    }
}

/// Shared UTF-8 line/multiline editor for Compose, CommandBar, and Prompts.
/// Returns `Some(text)` when the user submits with Enter; `None` otherwise.
fn handle_text_edit_key(
    state: &mut AppState,
    key: KeyEvent,
    allow_multiline: bool,
) -> Option<String> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    match key.code {
        KeyCode::Esc | KeyCode::Tab if state.input_mode == InputMode::Compose && !ctrl => {
            state.input_mode = InputMode::Normal;
            if key.code == KeyCode::Esc {
                state.clear_input();
            }
            None
        }
        KeyCode::Esc => {
            state.input_mode = InputMode::Normal;
            state.clear_input();
            None
        }
        KeyCode::Enter if allow_multiline && (alt || shift) => {
            state.input_insert_char('\n');
            None
        }
        KeyCode::Enter => {
            let buf = std::mem::take(&mut state.input_buffer);
            state.input_cursor = 0;
            state.input_mode = InputMode::Normal;
            Some(buf)
        }
        KeyCode::Backspace => {
            state.input_backspace();
            None
        }
        KeyCode::Delete => {
            state.input_delete();
            None
        }
        KeyCode::Left => {
            state.input_move_left();
            None
        }
        KeyCode::Right => {
            state.input_move_right();
            None
        }
        KeyCode::Home => {
            state.input_move_home();
            None
        }
        KeyCode::End => {
            state.input_move_end();
            None
        }
        KeyCode::Char('a') if ctrl => {
            state.input_move_home();
            None
        }
        KeyCode::Char('e') if ctrl => {
            state.input_move_end();
            None
        }
        KeyCode::Char('u') if ctrl => {
            state.clear_input();
            None
        }
        KeyCode::Char('w') if ctrl => {
            state.input_delete_word();
            None
        }
        KeyCode::Char('j') if ctrl && allow_multiline => {
            state.input_insert_char('\n');
            None
        }
        KeyCode::Char(c) if !ctrl && !alt => {
            state.input_insert_char(c);
            None
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum BrokerKeyAction {
    None,
    SubmitApproval(ApprovalDecision),
    OpenQuestionFreeform,
    ToggleQuestionOption(String),
    SubmitQuestionSelected(Vec<String>),
    SubmitQuestionDecline,
    QuestionEmptySelection,
}

/// Routes a key event strictly to the currently visible broker card
/// (`pending_approval` takes precedence over `pending_question`).
pub fn route_broker_key(state: &AppState, key: KeyEvent) -> BrokerKeyAction {
    if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
        return BrokerKeyAction::None;
    }

    if !matches!(
        state.active_view,
        ViewKind::MaintainerSession | ViewKind::RegularSession
    ) {
        return BrokerKeyAction::None;
    }

    if state.pending_approval.is_some() {
        return match key.code {
            KeyCode::Char('y') => BrokerKeyAction::SubmitApproval(ApprovalDecision::AllowOnce),
            KeyCode::Char('s') => {
                BrokerKeyAction::SubmitApproval(ApprovalDecision::AllowForSession)
            }
            KeyCode::Char('n') => {
                BrokerKeyAction::SubmitApproval(ApprovalDecision::Deny("denied in horsie-tui".into()))
            }
            _ => BrokerKeyAction::None,
        };
    }

    if let Some(ref question) = state.pending_question {
        return match key.code {
            KeyCode::Char('a') if question.allow_freeform => BrokerKeyAction::OpenQuestionFreeform,
            KeyCode::Char('d') => BrokerKeyAction::SubmitQuestionDecline,
            KeyCode::Char(c) if c.is_ascii_digit() && c != '0' => {
                let idx = (c as usize) - ('1' as usize);
                if idx < 9
                    && let Some(opt) = question.options.get(idx)
                {
                    if question.allow_multiple {
                        BrokerKeyAction::ToggleQuestionOption(opt.id.clone())
                    } else {
                        BrokerKeyAction::SubmitQuestionSelected(vec![opt.id.clone()])
                    }
                } else {
                    BrokerKeyAction::None
                }
            }
            KeyCode::Enter if question.allow_multiple => {
                if state.selected_question_options.is_empty() {
                    BrokerKeyAction::QuestionEmptySelection
                } else {
                    BrokerKeyAction::SubmitQuestionSelected(
                        state.selected_question_options.clone(),
                    )
                }
            }
            _ => BrokerKeyAction::None,
        };
    }

    BrokerKeyAction::None
}

async fn handle_normal_key(
    client: &TiClient,
    state: &mut AppState,
    key: KeyEvent,
) -> Option<AppCommand> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    if state.show_help {
        if matches!(key.code, KeyCode::Char('?') | KeyCode::Esc) {
            state.show_help = false;
        }
        return None;
    }

    if alt {
        return None;
    }

    match route_broker_key(state, key) {
        BrokerKeyAction::None => {}
        BrokerKeyAction::SubmitApproval(dec) => {
            if let Some(approval) = state.pending_approval.clone() {
                let req = SubmitApprovalDecisionRequest::new(dec);
                match client.submit_approval_decision(&approval.id, &req).await {
                    Ok(_) => {
                        state.pending_approval = None;
                        state.set_notice("Approval submitted");
                    }
                    Err(err) => state.set_notice(format!("Approval failed: {err}")),
                }
            }
            return None;
        }
        BrokerKeyAction::OpenQuestionFreeform => {
            state.input_mode = InputMode::QuestionPrompt;
            state.clear_input();
            return None;
        }
        BrokerKeyAction::ToggleQuestionOption(opt_id) => {
            state.toggle_question_option(&opt_id);
            return None;
        }
        BrokerKeyAction::SubmitQuestionSelected(selected) => {
            if let Some(question) = state.pending_question.clone() {
                let req = SubmitQuestionAnswerRequest::new(selected.clone(), None, false);
                if let Err(err) = client.submit_question_answer(&question.id, &req).await {
                    state.set_notice(format!("Answer failed: {err}"));
                } else {
                    let notice = if selected.len() == 1 {
                        question
                            .options
                            .iter()
                            .find(|o| o.id == selected[0])
                            .map(|o| format!("Selected: {}", o.label))
                            .unwrap_or_else(|| "Answer submitted".to_string())
                    } else {
                        format!("Submitted {} selections", selected.len())
                    };
                    state.pending_question = None;
                    state.selected_question_options.clear();
                    state.set_notice(notice);
                }
            }
            return None;
        }
        BrokerKeyAction::SubmitQuestionDecline => {
            if let Some(question) = state.pending_question.clone() {
                let req = SubmitQuestionAnswerRequest::new(vec![], None, true);
                if let Err(err) = client.submit_question_answer(&question.id, &req).await {
                    state.set_notice(format!("Decline failed: {err}"));
                } else {
                    state.pending_question = None;
                    state.selected_question_options.clear();
                    state.set_notice("Question declined");
                }
            }
            return None;
        }
        BrokerKeyAction::QuestionEmptySelection => {
            state.set_notice("Select at least one option (1-9) or press 'd' to decline");
            return None;
        }
    }

    // View-local keys that take precedence over global shortcuts (q, m, p, etc.)
    if state.active_view == ViewKind::PageViewer {
        return handle_page_viewer_key(client, state, key).await;
    }

    if state.active_view == ViewKind::IssueDetail {
        if let Some(cmd) = handle_issue_detail_key(state, key) {
            return Some(cmd);
        }
        // Only fall through for explicit navigation keys like ?, :, g, r
        if matches!(key.code, KeyCode::Char('q') | KeyCode::Esc | KeyCode::Char('m')) {
            return None;
        }
    }

    if state.active_view == ViewKind::Inbox
        && !ctrl
        && let Some(cmd) = handle_inbox_key(state, key)
    {
        return cmd;
    }

    if state.active_view == ViewKind::PagesList
        && matches!(key.code, KeyCode::Char('q') | KeyCode::Esc)
        && !ctrl
    {
        state.active_view = state.pages_return_view;
        state.selected_index = 0;
        return None;
    }

    if state.active_view == ViewKind::IssuesList
        && !ctrl
        && matches!(
            key.code,
            KeyCode::Char('1')
                | KeyCode::Char('2')
                | KeyCode::Char('3')
                | KeyCode::Char('4')
                | KeyCode::Char('m')
                | KeyCode::Char('f')
        )
    {
        return handle_issues_action_key(state, key);
    }

    match key.code {
        KeyCode::Char('q') if !ctrl => return Some(AppCommand::Quit),
        KeyCode::Char('?') if !ctrl => {
            state.show_help = true;
            return None;
        }
        KeyCode::Char(':') => {
            state.input_mode = InputMode::CommandBar;
            state.clear_input();
            return None;
        }
        KeyCode::Char('g') if !ctrl => return Some(AppCommand::ShowSpaces),
        KeyCode::Char('m') if !ctrl => return Some(AppCommand::OpenMaintainer { space: None }),
        KeyCode::Char('p') if !ctrl => return Some(AppCommand::ShowPages { space: None }),
        KeyCode::Char('b') if !ctrl => return Some(AppCommand::ShowInbox { space: None }),
        KeyCode::Char('r') if !ctrl => return Some(AppCommand::Refresh),
        _ => {}
    }

    match state.active_view {
        ViewKind::SpacesList => {
            let len = state.spaces.len();
            match key.code {
                KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                    state.selected_index = (state.selected_index + 1).min(len - 1);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    state.selected_index = state.selected_index.saturating_sub(1);
                }
                KeyCode::Enter => {
                    if let Some(sp) = state.spaces.get(state.selected_index) {
                        return Some(AppCommand::SwitchSpace {
                            space: sp.id.clone(),
                        });
                    }
                }
                KeyCode::Char('s') => {
                    if let Some(sp) = state.spaces.get(state.selected_index) {
                        return Some(AppCommand::ShowSessions {
                            space: Some(sp.id.clone()),
                        });
                    }
                }
                KeyCode::Char('i') => {
                    if let Some(sp) = state.spaces.get(state.selected_index) {
                        return Some(AppCommand::ShowIssues {
                            space: Some(sp.id.clone()),
                        });
                    }
                }
                _ => {}
            }
        }
        ViewKind::SessionsList => {
            let visible = state.visible_sessions();
            let len = visible.len();
            let selected_session = visible.get(state.selected_index).map(|s| ((*s).id.clone(), s.is_running, s.archived_at.is_some()));
            match key.code {
                KeyCode::Down | KeyCode::Char('j') if !ctrl && len > 0 => {
                    state.selected_index = (state.selected_index + 1).min(len - 1);
                }
                KeyCode::Up | KeyCode::Char('k') if !ctrl => {
                    state.selected_index = state.selected_index.saturating_sub(1);
                }
                KeyCode::Enter if !ctrl => {
                    if let Some((sess_id, _, _)) = selected_session {
                        return Some(AppCommand::OpenSession {
                            session_id: sess_id,
                        });
                    }
                }
                KeyCode::Char('x') if !ctrl => {
                    if let Some((sess_id, is_running, _)) = selected_session {
                        if is_running {
                            return Some(AppCommand::StopSession {
                                session_id: sess_id,
                            });
                        } else {
                            state.set_notice("Selected session is not running");
                        }
                    }
                }
                KeyCode::Char('a') if !ctrl => {
                    if let Some((sess_id, _, is_archived)) = selected_session {
                        if !is_archived {
                            return Some(AppCommand::ArchiveSession {
                                session_id: sess_id,
                            });
                        } else {
                            state.set_notice("Session is already archived");
                        }
                    }
                }
                KeyCode::Char('A') if !ctrl => {
                    state.show_archived_sessions = !state.show_archived_sessions;
                    return Some(AppCommand::ShowSessions { space: None });
                }
                KeyCode::Char('n') if !ctrl => {
                    state.input_mode = InputMode::NewSessionPrompt;
                    state.clear_input();
                }
                KeyCode::Char('i') if !ctrl => return Some(AppCommand::ShowIssues { space: None }),
                _ => {}
            }
        }
        ViewKind::IssuesList => {
            let filtered = state.filtered_issues();
            let len = filtered.len();
            let selected_issue_id = filtered.get(state.selected_index).map(|i| i.id.clone());
            match key.code {
                KeyCode::Down | KeyCode::Char('j') if !ctrl && len > 0 => {
                    state.selected_index = (state.selected_index + 1).min(len - 1);
                }
                KeyCode::Up | KeyCode::Char('k') if !ctrl => {
                    state.selected_index = state.selected_index.saturating_sub(1);
                }
                KeyCode::Enter if !ctrl => {
                    if let Some(issue_id) = selected_issue_id {
                        return Some(AppCommand::OpenIssue { issue_id });
                    }
                }
                KeyCode::Char('n') if !ctrl => {
                    state.input_mode = InputMode::NewIssuePrompt;
                    state.clear_input();
                }
                KeyCode::Char('s') if !ctrl => return Some(AppCommand::ShowSessions { space: None }),
                _ => {}
            }
        }
        ViewKind::IssueDetail => {}
        ViewKind::PagesList => {
            let len = state.active_space_pages().len();
            match key.code {
                KeyCode::Down | KeyCode::Char('j') if !ctrl && len > 0 => {
                    state.selected_index = (state.selected_index + 1).min(len - 1);
                }
                KeyCode::Up | KeyCode::Char('k') if !ctrl => {
                    state.selected_index = state.selected_index.saturating_sub(1);
                }
                KeyCode::Enter if !ctrl => {
                    if let Some(page) = state.active_space_pages().get(state.selected_index) {
                        return Some(AppCommand::OpenPage {
                            page_id: page.id.clone(),
                        });
                    }
                }
                KeyCode::Char('s') if !ctrl => return Some(AppCommand::ShowSessions { space: None }),
                KeyCode::Char('i') if !ctrl => return Some(AppCommand::ShowIssues { space: None }),
                _ => {}
            }
        }
        ViewKind::PageViewer | ViewKind::Inbox => {}
        ViewKind::MaintainerSession | ViewKind::RegularSession => match key.code {
            KeyCode::Enter | KeyCode::Char('c') | KeyCode::Tab => {
                state.input_mode = InputMode::Compose;
            }
            KeyCode::Char('s') if !ctrl => return Some(AppCommand::ShowSessions { space: None }),
            KeyCode::Char('i') if !ctrl => return Some(AppCommand::ShowIssues { space: None }),
            KeyCode::Char('n') if !ctrl => {
                state.input_mode = InputMode::NewSessionPrompt;
                state.clear_input();
            }
            KeyCode::Char('t') if !ctrl => {
                state.show_thinking = !state.show_thinking;
            }
            KeyCode::Esc if state.active_session_running => {
                return Some(AppCommand::Interrupt);
            }
            KeyCode::Up | KeyCode::Char('k') if !ctrl => {
                state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(3);
            }
            KeyCode::Down | KeyCode::Char('j') if !ctrl => {
                state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(3);
            }
            KeyCode::Char('u') if ctrl => {
                state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(12);
            }
            KeyCode::Char('d') if ctrl => {
                state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(12);
            }
            KeyCode::PageUp => {
                state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(18);
            }
            KeyCode::PageDown => {
                state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(18);
            }
            KeyCode::Char('G') => {
                state.scroll_from_bottom = 0;
            }
            _ => {}
        },
    }

    None
}

fn handle_issues_action_key(state: &mut AppState, key: KeyEvent) -> Option<AppCommand> {
    if key.code == KeyCode::Char('f') {
        let next = state.cycle_issue_filter();
        state.set_notice(format!("Filter: {}", next.label()));
        return None;
    }

    let issue = {
        let filtered = state.filtered_issues();
        filtered
            .get(state.selected_index)
            .map(|i| (i.id.clone(), i.status.clone()))
    }?;

    let target_status = match key.code {
        KeyCode::Char('1') => IssueStatus::Todo,
        KeyCode::Char('2') => IssueStatus::InProgress,
        KeyCode::Char('3') => IssueStatus::Review,
        KeyCode::Char('4') => IssueStatus::Done,
        KeyCode::Char('m') => next_issue_status(&issue.1),
        _ => return None,
    };

    if target_status == issue.1 {
        return None;
    }

    Some(AppCommand::MoveIssueStatus {
        issue_id: issue.0,
        status: target_status,
    })
}

fn handle_issue_detail_key(state: &mut AppState, key: KeyEvent) -> Option<AppCommand> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if alt {
        return None;
    }
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') if !ctrl => {
            state.active_view = ViewKind::IssuesList;
            state.detail_scroll = 0;
            None
        }
        KeyCode::Down | KeyCode::Char('j') if !ctrl => {
            state.detail_scroll = state.detail_scroll.saturating_add(2);
            None
        }
        KeyCode::Up | KeyCode::Char('k') if !ctrl => {
            state.detail_scroll = state.detail_scroll.saturating_sub(2);
            None
        }
        KeyCode::PageDown => {
            state.detail_scroll = state.detail_scroll.saturating_add(12);
            None
        }
        KeyCode::PageUp => {
            state.detail_scroll = state.detail_scroll.saturating_sub(12);
            None
        }
        KeyCode::Char('1') | KeyCode::Char('2') | KeyCode::Char('3') | KeyCode::Char('4')
        | KeyCode::Char('m')
            if !ctrl =>
        {
            let detail = state.active_issue_detail.as_ref()?;
            let target_status = match key.code {
                KeyCode::Char('1') => IssueStatus::Todo,
                KeyCode::Char('2') => IssueStatus::InProgress,
                KeyCode::Char('3') => IssueStatus::Review,
                KeyCode::Char('4') => IssueStatus::Done,
                KeyCode::Char('m') => next_issue_status(&detail.issue.status),
                _ => return None,
            };
            if target_status == detail.issue.status {
                return None;
            }
            Some(AppCommand::MoveIssueStatus {
                issue_id: detail.issue.id.clone(),
                status: target_status,
            })
        }
        _ => None,
    }
}

async fn handle_page_viewer_key(
    client: &TiClient,
    state: &mut AppState,
    key: KeyEvent,
) -> Option<AppCommand> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if alt {
        return None;
    }

    match key.code {
        KeyCode::Esc | KeyCode::Char('q') if !ctrl => {
            state.active_view = ViewKind::PagesList;
            state.page_scroll = 0;
            return None;
        }
        KeyCode::Char('?') if !ctrl => {
            state.show_help = true;
            return None;
        }
        KeyCode::Char(':') => {
            state.input_mode = InputMode::CommandBar;
            state.clear_input();
            return None;
        }
        KeyCode::Char('g') if !ctrl => return Some(AppCommand::ShowSpaces),
        KeyCode::Char('r') if !ctrl => return Some(AppCommand::Refresh),
        _ => {}
    }

    let Some(page_meta) = state
        .active_page
        .as_ref()
        .map(|p| (p.id.clone(), p.status.clone(), p.sections.len()))
    else {
        return None;
    };
    let (page_id, page_status, section_count) = page_meta;

    // Section stepping (always available)
    match key.code {
        KeyCode::Char('h') | KeyCode::Left if !ctrl => {
            if state.page_section_index > 0 {
                state.page_section_index -= 1;
                state.page_selected_choice = 0;
                state.page_scroll = 0;
            }
            return None;
        }
        KeyCode::Char('l') | KeyCode::Right if !ctrl => {
            if state.page_section_index + 1 < section_count {
                state.page_section_index += 1;
                state.page_selected_choice = 0;
                state.page_scroll = 0;
            }
            return None;
        }
        KeyCode::Char('j') if !ctrl => {
            state.page_scroll = state.page_scroll.saturating_add(2);
            return None;
        }
        KeyCode::Char('k') if !ctrl => {
            state.page_scroll = state.page_scroll.saturating_sub(2);
            return None;
        }
        KeyCode::PageDown => {
            state.page_scroll = state.page_scroll.saturating_add(12);
            return None;
        }
        KeyCode::PageUp => {
            state.page_scroll = state.page_scroll.saturating_sub(12);
            return None;
        }
        _ => {}
    }

    // Reopen submitted page
    if matches!(page_status, PageStatus::Submitted) && key.code == KeyCode::Char('R') && !ctrl {
        return Some(AppCommand::ReopenPage { page_id });
    }

    if !matches!(page_status, PageStatus::Open) {
        return None;
    }

    // Interactive controls for open pages
    match key.code {
        KeyCode::Char('s') if ctrl => {
            return Some(AppCommand::SubmitPage { page_id });
        }
        KeyCode::Char('S') if !ctrl => {
            return Some(AppCommand::SubmitPage { page_id });
        }
        KeyCode::Char('u') if !ctrl => {
            let filled = state.page_use_defaults();
            if filled > 0 {
                state.set_notice(format!("Applied defaults to {filled} choice(s) — press S to submit"));
                let responses = state.page_draft_entries();
                let _ = client.save_page_responses(&page_id, responses).await;
            } else {
                state.set_notice("No unanswered choices with defaults");
            }
            return None;
        }
        _ => {}
    }

    let choice_count = state.current_section_choice_blocks().len();
    if choice_count == 0 {
        return None;
    }

    let selected_info = state.selected_choice_block().map(|c| {
        (
            c.id.clone(),
            c.kind.clone(),
            c.allow_note,
            c.options.iter().map(|o| (o.id.clone(), o.default)).collect::<Vec<_>>(),
        )
    })?;
    let (block_id, kind, allow_note, options) = selected_info;

    let mut save_draft = false;

    match key.code {
        KeyCode::Tab | KeyCode::Down if !ctrl => {
            state.page_selected_choice = (state.page_selected_choice + 1) % choice_count;
        }
        KeyCode::BackTab | KeyCode::Up | KeyCode::Char('p') if !ctrl => {
            state.page_selected_choice = if state.page_selected_choice == 0 {
                choice_count - 1
            } else {
                state.page_selected_choice - 1
            };
        }
        KeyCode::Char('n') if !ctrl => {
            if matches!(kind, ChoiceKind::Confirm) {
                state.page_set_confirm(&block_id, false);
                save_draft = true;
            } else {
                state.page_selected_choice = (state.page_selected_choice + 1) % choice_count;
            }
        }
        KeyCode::Char('y') if !ctrl => {
            if matches!(kind, ChoiceKind::Confirm) {
                state.page_set_confirm(&block_id, true);
                save_draft = true;
            }
        }
        KeyCode::Char(' ') if !ctrl => match kind {
            ChoiceKind::Confirm => {
                let current = state
                    .page_drafts
                    .get(&block_id)
                    .and_then(|r| r.confirmed)
                    .unwrap_or(false);
                state.page_set_confirm(&block_id, !current);
                save_draft = true;
            }
            ChoiceKind::Single => {
                if !options.is_empty() {
                    let current = state
                        .page_drafts
                        .get(&block_id)
                        .and_then(|r| r.selected.as_ref())
                        .and_then(|s| s.first())
                        .cloned();
                    let next_idx = match current
                        .as_deref()
                        .and_then(|cid| options.iter().position(|(id, _)| id == cid))
                    {
                        Some(idx) => (idx + 1) % options.len(),
                        None => options.iter().position(|(_, d)| *d).unwrap_or(0),
                    };
                    state.page_set_single_option(&block_id, &options[next_idx].0);
                    save_draft = true;
                }
            }
            ChoiceKind::Multi => {
                if let Some((first_id, _)) = options.first() {
                    state.page_toggle_multi_option(&block_id, first_id);
                    save_draft = true;
                }
            }
            ChoiceKind::Text => {
                let existing = state
                    .page_drafts
                    .get(&block_id)
                    .and_then(|r| r.text.clone())
                    .unwrap_or_default();
                state.page_text_target_block_id = Some(block_id);
                state.page_text_is_note = false;
                state.set_input(existing);
                state.input_mode = InputMode::PageTextPrompt;
            }
        },
        KeyCode::Char(c) if !ctrl && c.is_ascii_digit() && c != '0' => {
            let idx = (c as usize) - ('1' as usize);
            if let Some((opt_id, _)) = options.get(idx) {
                match kind {
                    ChoiceKind::Single => {
                        state.page_set_single_option(&block_id, opt_id);
                        save_draft = true;
                    }
                    ChoiceKind::Multi => {
                        state.page_toggle_multi_option(&block_id, opt_id);
                        save_draft = true;
                    }
                    ChoiceKind::Confirm | ChoiceKind::Text => {}
                }
            }
        }
        KeyCode::Char('i') if !ctrl => {
            if matches!(kind, ChoiceKind::Text) {
                let existing = state
                    .page_drafts
                    .get(&block_id)
                    .and_then(|r| r.text.clone())
                    .unwrap_or_default();
                state.page_text_target_block_id = Some(block_id);
                state.page_text_is_note = false;
                state.set_input(existing);
                state.input_mode = InputMode::PageTextPrompt;
            } else if allow_note {
                let existing = state
                    .page_drafts
                    .get(&block_id)
                    .and_then(|r| r.note.clone())
                    .unwrap_or_default();
                state.page_text_target_block_id = Some(block_id);
                state.page_text_is_note = true;
                state.set_input(existing);
                state.input_mode = InputMode::PageTextPrompt;
            }
        }
        KeyCode::Char('N') if !ctrl && allow_note => {
            let existing = state
                .page_drafts
                .get(&block_id)
                .and_then(|r| r.note.clone())
                .unwrap_or_default();
            state.page_text_target_block_id = Some(block_id);
            state.page_text_is_note = true;
            state.set_input(existing);
            state.input_mode = InputMode::PageTextPrompt;
        }
        _ => {}
    }

    if save_draft {
        let responses = state.page_draft_entries();
        let _ = client.save_page_responses(&page_id, responses).await;
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_command_bar_verbs_into_shared_app_commands() {
        assert_eq!(parse_command_line("spaces").unwrap(), AppCommand::ShowSpaces);
        assert_eq!(
            parse_command_line(":space TiAgent").unwrap(),
            AppCommand::SwitchSpace {
                space: "TiAgent".into()
            }
        );
        assert_eq!(
            parse_command_line("new-issue Fix Linux TUI").unwrap(),
            AppCommand::CreateIssue {
                space: None,
                title: "Fix Linux TUI".into(),
                description: None,
            }
        );
        assert_eq!(
            parse_command_line("new-session").unwrap(),
            AppCommand::CreateSession {
                space: None,
                title: None,
            }
        );
        assert_eq!(parse_command_line("stop").unwrap(), AppCommand::Interrupt);
    }

    fn make_question(options: usize, allow_multiple: bool, allow_freeform: bool) -> horsie_api::sessions::QuestionRequest {
        horsie_api::sessions::QuestionRequest {
            id: "q1".into(),
            session_id: "s1".into(),
            tool_call_id: "tc1".into(),
            prompt: "Pick option(s)".into(),
            options: (1..=options)
                .map(|i| horsie_api::sessions::QuestionOption {
                    id: format!("opt-{i}"),
                    label: format!("Option {i}"),
                    description: None,
                })
                .collect(),
            allow_multiple,
            allow_freeform,
        }
    }

    fn make_approval() -> horsie_api::sessions::ApprovalRequest {
        serde_json::from_value(serde_json::json!({
            "id": "a1",
            "sessionId": "s1",
            "toolCallId": "tc2",
            "toolName": "run_command",
            "arguments": {"command": "rm -rf /tmp/x"},
            "reason": "Needs confirmation",
            "source": "Rule"
        }))
        .expect("approval request")
    }

    #[test]
    fn approval_takes_precedence_and_excludes_hidden_question_keys() {
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_view = ViewKind::MaintainerSession;
        state.pending_approval = Some(make_approval());
        state.pending_question = Some(make_question(5, false, true));

        assert_eq!(
            route_broker_key(&state, KeyEvent::from(KeyCode::Char('a'))),
            BrokerKeyAction::None
        );
        assert_eq!(
            route_broker_key(&state, KeyEvent::from(KeyCode::Char('d'))),
            BrokerKeyAction::None
        );
        assert_eq!(
            route_broker_key(&state, KeyEvent::from(KeyCode::Char('1'))),
            BrokerKeyAction::None
        );
        assert_eq!(
            route_broker_key(&state, KeyEvent::from(KeyCode::Char('y'))),
            BrokerKeyAction::SubmitApproval(ApprovalDecision::AllowOnce)
        );
        assert_eq!(
            route_broker_key(&state, KeyEvent::from(KeyCode::Char('s'))),
            BrokerKeyAction::SubmitApproval(ApprovalDecision::AllowForSession)
        );
    }

    #[test]
    fn question_allow_multiple_toggle_and_submit_and_freeform_flag() {
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_view = ViewKind::MaintainerSession;
        state.pending_question = Some(make_question(5, true, false));

        // allow_freeform == false ignores 'a'.
        assert_eq!(
            route_broker_key(&state, KeyEvent::from(KeyCode::Char('a'))),
            BrokerKeyAction::None
        );
        // Pressing Enter with nothing selected warns instead of falling through.
        assert_eq!(
            route_broker_key(&state, KeyEvent::from(KeyCode::Enter)),
            BrokerKeyAction::QuestionEmptySelection
        );
        // Pressing 2 and 5 toggles options.
        assert_eq!(
            route_broker_key(&state, KeyEvent::from(KeyCode::Char('2'))),
            BrokerKeyAction::ToggleQuestionOption("opt-2".into())
        );
        state.toggle_question_option("opt-2");
        state.toggle_question_option("opt-5");
        assert_eq!(
            route_broker_key(&state, KeyEvent::from(KeyCode::Enter)),
            BrokerKeyAction::SubmitQuestionSelected(vec!["opt-2".into(), "opt-5".into()])
        );
        // Toggling opt-2 again removes it.
        state.toggle_question_option("opt-2");
        assert_eq!(state.selected_question_options, vec!["opt-5".to_string()]);
    }

    #[test]
    fn ctrl_d_does_not_decline_active_question() {
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_view = ViewKind::MaintainerSession;
        state.pending_question = Some(make_question(3, false, true));

        assert_eq!(
            route_broker_key(
                &state,
                KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)
            ),
            BrokerKeyAction::None
        );
        assert_eq!(
            route_broker_key(
                &state,
                KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT)
            ),
            BrokerKeyAction::None
        );
        assert_eq!(
            route_broker_key(&state, KeyEvent::from(KeyCode::Char('d'))),
            BrokerKeyAction::SubmitQuestionDecline
        );
    }

    #[test]
    fn command_bar_help_toggles_overlay() {
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        assert!(!state.show_help);
        state.input_mode = InputMode::CommandBar;
        state.set_input("help".into());
        let cmd = handle_prompt_key(&mut state, KeyEvent::from(KeyCode::Enter), false, |_| None);
        assert!(cmd.is_none());
        assert!(state.show_help);

        state.input_mode = InputMode::CommandBar;
        state.set_input("help".into());
        handle_prompt_key(&mut state, KeyEvent::from(KeyCode::Enter), false, |_| None);
        assert!(!state.show_help);
    }

    #[tokio::test]
    async fn issues_list_and_detail_status_move_and_filter() {
        let client = TiClient::new("http://127.0.0.1:7420", None).expect("client");
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_space_id = Some("s1".into());
        state.active_view = ViewKind::IssuesList;
        state.apply_space_issues(
            "s1",
            vec![
                horsie_api::issues::Issue::new(
                    "iss-1".into(),
                    "s1".into(),
                    42,
                    "Fix pages viewer".into(),
                    "**Markdown** body".into(),
                    IssueStatus::Todo,
                    0,
                    None,
                    vec![],
                    "2026-12-29T00:00:00Z".into(),
                    "2026-12-29T00:00:00Z".into(),
                    None,
                ),
            ],
        );

        // 'f' cycles filter
        let cmd = handle_normal_key(&client, &mut state, KeyEvent::from(KeyCode::Char('f'))).await;
        assert!(cmd.is_none());
        assert_eq!(state.issue_filter, crate::state::IssueStatusFilter::Todo);

        // '3' moves selected issue to Review
        let cmd = handle_normal_key(&client, &mut state, KeyEvent::from(KeyCode::Char('3'))).await;
        assert_eq!(
            cmd,
            Some(AppCommand::MoveIssueStatus {
                issue_id: "iss-1".into(),
                status: IssueStatus::Review,
            })
        );

        // 'm' cycles Todo -> InProgress (does NOT jump to Maintainer)
        let cmd = handle_normal_key(&client, &mut state, KeyEvent::from(KeyCode::Char('m'))).await;
        assert_eq!(
            cmd,
            Some(AppCommand::MoveIssueStatus {
                issue_id: "iss-1".into(),
                status: IssueStatus::InProgress,
            })
        );

        // Enter opens IssueDetail
        let cmd = handle_normal_key(&client, &mut state, KeyEvent::from(KeyCode::Enter)).await;
        assert_eq!(
            cmd,
            Some(AppCommand::OpenIssue {
                issue_id: "iss-1".into(),
            })
        );

        // Esc in IssueDetail returns to IssuesList
        state.active_view = ViewKind::IssueDetail;
        let cmd = handle_normal_key(&client, &mut state, KeyEvent::from(KeyCode::Esc)).await;
        assert!(cmd.is_none());
        assert_eq!(state.active_view, ViewKind::IssuesList);
    }

    #[tokio::test]
    async fn sessions_list_stop_archive_and_toggle_archived() {
        let client = TiClient::new("http://127.0.0.1:7420", None).expect("client");
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_space_id = Some("s1".into());
        state.active_view = ViewKind::SessionsList;
        state.space_cache.insert(
            "s1".into(),
            crate::state::CachedSpace {
                sessions: vec![horsie_api::sessions::Session::new(
                    "sess-run".into(),
                    "s1".into(),
                    None,
                    None,
                    "Running task".into(),
                    "2026-12-29T00:00:00Z".into(),
                    "2026-12-29T00:00:00Z".into(),
                    "demo".into(),
                    "demo".into(),
                    horsie_api::common::AgentTarget::Native(
                        horsie_api::common::NativeAgentTarget::new("demo".into(), "demo".into()),
                    ),
                    None,
                    5,
                    None,
                    true,
                    None,
                    None,
                    None,
                )],
                ..Default::default()
            },
        );

        let stop_cmd =
            handle_normal_key(&client, &mut state, KeyEvent::from(KeyCode::Char('x'))).await;
        assert_eq!(
            stop_cmd,
            Some(AppCommand::StopSession {
                session_id: "sess-run".into(),
            })
        );

        let arch_cmd =
            handle_normal_key(&client, &mut state, KeyEvent::from(KeyCode::Char('a'))).await;
        assert_eq!(
            arch_cmd,
            Some(AppCommand::ArchiveSession {
                session_id: "sess-run".into(),
            })
        );

        let toggle_cmd =
            handle_normal_key(&client, &mut state, KeyEvent::from(KeyCode::Char('A'))).await;
        assert_eq!(toggle_cmd, Some(AppCommand::ShowSessions { space: None }));
        assert!(state.show_archived_sessions);

        // Ctrl+A / Ctrl+X / Alt+a / Alt+x must NOT archive or stop
        assert_eq!(
            handle_normal_key(
                &client,
                &mut state,
                KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL)
            )
            .await,
            None
        );
        assert_eq!(
            handle_normal_key(
                &client,
                &mut state,
                KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)
            )
            .await,
            None
        );
        assert_eq!(
            handle_normal_key(
                &client,
                &mut state,
                KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT)
            )
            .await,
            None
        );
        assert_eq!(
            handle_normal_key(
                &client,
                &mut state,
                KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT)
            )
            .await,
            None
        );
    }

    #[tokio::test]
    async fn page_viewer_section_stepping_defaults_and_submit() {
        let client = TiClient::new("http://127.0.0.1:1", None).expect("client");
        let mut state = AppState::new("http://127.0.0.1:1".into());
        let page: horsie_api::pages::Page = serde_json::from_value(serde_json::json!({
            "id": "pg-99",
            "spaceId": "s1",
            "sessionId": "sess-1",
            "title": "Audit Plan",
            "summary": "",
            "status": "Open",
            "version": 1,
            "sections": [
                {
                    "id": "sec-1",
                    "title": "First",
                    "blocks": [
                        {
                            "type": "Choice",
                            "value": {
                                "id": "c1",
                                "title": "Strategy",
                                "kind": "Single",
                                "options": [
                                    { "id": "a", "label": "Fast", "default": true },
                                    { "id": "b", "label": "Thorough", "default": false }
                                ],
                                "allowNote": false,
                                "required": true
                            }
                        }
                    ]
                },
                {
                    "id": "sec-2",
                    "title": "Second",
                    "blocks": [
                        { "type": "Markdown", "value": { "id": "m1", "content": "Done" } }
                    ]
                }
            ],
            "responses": [],
            "createdAt": "2026-12-29T00:00:00Z",
            "updatedAt": "2026-12-29T00:00:00Z"
        }))
        .expect("page");
        state.apply_active_page(page);
        state.active_view = ViewKind::PageViewer;

        // Step section forward and back
        handle_normal_key(&client, &mut state, KeyEvent::from(KeyCode::Char('l'))).await;
        assert_eq!(state.page_section_index, 1);
        handle_normal_key(&client, &mut state, KeyEvent::from(KeyCode::Char('h'))).await;
        assert_eq!(state.page_section_index, 0);

        // Apply defaults ('u')
        handle_normal_key(&client, &mut state, KeyEvent::from(KeyCode::Char('u'))).await;
        assert_eq!(
            state.page_drafts.get("c1").and_then(|r| r.selected.as_deref()),
            Some(&["a".to_string()][..])
        );

        // Submit via Ctrl+S
        let submit = handle_normal_key(
            &client,
            &mut state,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        )
        .await;
        assert_eq!(
            submit,
            Some(AppCommand::SubmitPage {
                page_id: "pg-99".into(),
            })
        );
    }
}
