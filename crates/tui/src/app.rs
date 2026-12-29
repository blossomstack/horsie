use crate::config::TuiConfig;
use crate::ipc::{IncomingIpc, start_ipc_server};
use crate::protocol::{AppCommand, IpcRequest, IpcResponse, ViewKind};
use crate::state::{AppState, InputMode, SseFollowUp};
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
use ti_api::events::{
    ApprovalDecision, SubmitApprovalDecisionRequest, SubmitQuestionAnswerRequest,
};
use ti_api::issues::CreateIssueRequest;
use ti_api::sessions::{CreateSessionRequest, SendMessageRequest};
use ti_client::{ConnectionState, StreamItem, TiClient};
use tokio::sync::mpsc;
use uuid::Uuid;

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

async fn handle_sse_followup(client: &TiClient, state: &mut AppState, follow_up: SseFollowUp) {
    match follow_up {
        SseFollowUp::None => {}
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
            let view = client.get_space_view(&space_id, false).await?;
            state.apply_space_view(view);
            state.active_space_id = Some(space_id.clone());
            state.active_view = ViewKind::SessionsList;
            state.selected_index = 0;
            state.set_notice("Sessions");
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
            state.set_notice("Issues");
            Ok(format!("showing issues for {space_id}"))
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
                if let Ok(view) = client.get_space_view(&sid, false).await {
                    state.apply_space_view(view);
                }
                if state.active_view == ViewKind::IssuesList
                    && let Ok(issues) = client.list_space_issues(&sid, None).await
                {
                    state.apply_space_issues(&sid, issues);
                }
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
                BrokerKeyAction::SubmitApproval(ApprovalDecision::Deny("denied in ti-tui".into()))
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

    if state.show_help {
        if matches!(key.code, KeyCode::Char('?') | KeyCode::Esc) {
            state.show_help = false;
        }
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
            let len = state.active_space_sessions().len();
            match key.code {
                KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                    state.selected_index = (state.selected_index + 1).min(len - 1);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    state.selected_index = state.selected_index.saturating_sub(1);
                }
                KeyCode::Enter => {
                    if let Some(sess) = state.active_space_sessions().get(state.selected_index) {
                        return Some(AppCommand::OpenSession {
                            session_id: sess.id.clone(),
                        });
                    }
                }
                KeyCode::Char('n') => {
                    state.input_mode = InputMode::NewSessionPrompt;
                    state.clear_input();
                }
                KeyCode::Char('i') => return Some(AppCommand::ShowIssues { space: None }),
                _ => {}
            }
        }
        ViewKind::IssuesList => {
            let len = state.active_space_issues().len();
            match key.code {
                KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                    state.selected_index = (state.selected_index + 1).min(len - 1);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    state.selected_index = state.selected_index.saturating_sub(1);
                }
                KeyCode::Char('n') => {
                    state.input_mode = InputMode::NewIssuePrompt;
                    state.clear_input();
                }
                KeyCode::Char('s') => return Some(AppCommand::ShowSessions { space: None }),
                _ => {}
            }
        }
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

    fn make_question(options: usize, allow_multiple: bool, allow_freeform: bool) -> ti_api::sessions::QuestionRequest {
        ti_api::sessions::QuestionRequest {
            id: "q1".into(),
            session_id: "s1".into(),
            tool_call_id: "tc1".into(),
            prompt: "Pick option(s)".into(),
            options: (1..=options)
                .map(|i| ti_api::sessions::QuestionOption {
                    id: format!("opt-{i}"),
                    label: format!("Option {i}"),
                    description: None,
                })
                .collect(),
            allow_multiple,
            allow_freeform,
        }
    }

    fn make_approval() -> ti_api::sessions::ApprovalRequest {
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
}
