use crate::markdown::render_markdown;
use crate::notifications::{EventNotificationKind, parse_event_notification};
use crate::protocol::ViewKind;
use crate::state::{AppState, InputMode};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph, Wrap};
use ti_api::common::Role;
use ti_api::issues::IssueStatus;
use ti_api::sessions::ContentBlock;
use ti_client::ConnectionState;

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

// agy-inspired calm, borderless palette
const FG_PRIMARY: Color = Color::Rgb(220, 226, 244);
const FG_MUTED: Color = Color::Rgb(118, 127, 158);
const FG_SUBTLE: Color = Color::Rgb(68, 75, 102);
const ACCENT_CYAN: Color = Color::Rgb(125, 207, 255);
const ACCENT_BLUE: Color = Color::Rgb(122, 162, 247);
const ACCENT_GREEN: Color = Color::Rgb(158, 206, 106);
const ACCENT_YELLOW: Color = Color::Rgb(224, 175, 104);
const ACCENT_MAGENTA: Color = Color::Rgb(187, 154, 247);
const ACCENT_RED: Color = Color::Rgb(247, 118, 142);
const USER_BG: Color = Color::Rgb(34, 38, 56);
const SELECT_BG: Color = Color::Rgb(38, 43, 64);

pub fn render(frame: &mut Frame<'_>, state: &AppState) {
    let is_chat = matches!(
        state.active_view,
        ViewKind::MaintainerSession | ViewKind::RegularSession
    );

    let footer_height = match state.input_mode {
        InputMode::Compose => {
            let line_count = state.input_buffer.split('\n').count().clamp(1, 5) as u16;
            line_count + 3 // top rule + lines + bottom rule + status bar
        }
        InputMode::CommandBar
        | InputMode::NewSessionPrompt
        | InputMode::NewIssuePrompt
        | InputMode::QuestionPrompt => 4,
        InputMode::Normal if is_chat => 4, // hairline + prompt + hairline + status
        InputMode::Normal => 2,            // hairline + status
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2), // clean header + hairline
            Constraint::Min(4),
            Constraint::Length(footer_height),
        ])
        .split(frame.area());

    render_header(frame, chunks[0], state);

    match state.active_view {
        ViewKind::SpacesList => render_spaces_list(frame, chunks[1], state),
        ViewKind::MaintainerSession | ViewKind::RegularSession => {
            render_session_view(frame, chunks[1], state)
        }
        ViewKind::SessionsList => render_sessions_list(frame, chunks[1], state),
        ViewKind::IssuesList => render_issues_list(frame, chunks[1], state),
    }

    render_footer(frame, chunks[2], state, is_chat);
}

fn hairline(width: u16) -> Line<'static> {
    Line::from(Span::styled(
        "─".repeat(width as usize),
        Style::default().fg(FG_SUBTLE),
    ))
}

fn render_header(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let (dot, dot_color) = match &state.connection {
        ConnectionState::Connected => ("●", ACCENT_GREEN),
        ConnectionState::Reconnecting { .. } => ("○", ACCENT_YELLOW),
        ConnectionState::Disconnected { .. } => ("✕", ACCENT_RED),
    };

    let space_name = state
        .active_space()
        .map(|s| s.name.as_str())
        .unwrap_or("Ti");

    let mut spans = vec![
        Span::styled(format!(" {dot} "), Style::default().fg(dot_color)),
        Span::styled(
            space_name.to_string(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
    ];

    match state.active_view {
        ViewKind::SpacesList => {
            spans.push(Span::styled("  /  Spaces", Style::default().fg(FG_MUTED)));
        }
        ViewKind::MaintainerSession => {
            spans.push(Span::styled(
                "  /  Maintainer",
                Style::default().fg(ACCENT_CYAN),
            ));
        }
        ViewKind::RegularSession => {
            let title = state
                .active_session
                .as_ref()
                .map(|s| s.title.as_str())
                .unwrap_or("Session");
            spans.push(Span::styled(
                format!("  /  {title}"),
                Style::default().fg(FG_PRIMARY),
            ));
        }
        ViewKind::SessionsList => {
            spans.push(Span::styled("  /  Sessions", Style::default().fg(FG_MUTED)));
        }
        ViewKind::IssuesList => {
            spans.push(Span::styled("  /  Issues", Style::default().fg(FG_MUTED)));
        }
    }

    if state.active_session_running
        && matches!(
            state.active_view,
            ViewKind::MaintainerSession | ViewKind::RegularSession
        )
    {
        let spin = SPINNER[state.spinner_frame % SPINNER.len()];
        spans.push(Span::styled(
            format!("   {spin} working"),
            Style::default().fg(ACCENT_YELLOW),
        ));
    }

    if let Some(ref usage) = state.usage
        && matches!(
            state.active_view,
            ViewKind::MaintainerSession | ViewKind::RegularSession
        )
        && usage.context_used > 0
    {
        spans.push(Span::styled(
            format!("   {}", format_tokens(usage.context_used)),
            Style::default().fg(FG_MUTED),
        ));
    }

    let lines = vec![Line::from(spans), hairline(area.width)];
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_spaces_list(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let items: Vec<ListItem<'_>> = state
        .spaces
        .iter()
        .map(|sp| {
            let is_active = state.active_space_id.as_deref() == Some(sp.id.as_str());
            let cached = state.space_cache.get(&sp.id);
            let maintainer = cached.and_then(|c| c.bots.first());
            let running = maintainer.map(|b| b.is_running).unwrap_or(false);
            let unread = maintainer.map(|b| b.unread_inbox_count).unwrap_or(0);
            let issues = cached.map(|c| c.open_issue_count).unwrap_or(0);
            let sessions = cached.map(|c| c.sessions.len()).unwrap_or(0);

            let prefix = if sp.is_root.unwrap_or(false) {
                "  ★ "
            } else if is_active {
                "  ▸ "
            } else {
                "    "
            };

            let mut spans = vec![
                Span::styled(
                    format!("{prefix}{}", sp.name),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("  {sessions} sessions · {issues} issues"),
                    Style::default().fg(FG_MUTED),
                ),
            ];
            if running {
                spans.push(Span::styled(
                    "  ● running",
                    Style::default().fg(ACCENT_YELLOW),
                ));
            }
            if unread > 0 {
                spans.push(Span::styled(
                    format!("  {unread} unread"),
                    Style::default().fg(ACCENT_MAGENTA),
                ));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    let mut list_state = ListState::default();
    if !state.spaces.is_empty() {
        list_state.select(Some(state.selected_index.min(state.spaces.len() - 1)));
    }

    let list = List::new(items).highlight_style(
        Style::default()
            .bg(SELECT_BG)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn render_sessions_list(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let sessions = state.active_space_sessions();
    if sessions.is_empty() {
        let p = Paragraph::new(Line::from(Span::styled(
            "  No sessions in this space. Press 'n' to create one, or 'm' for the maintainer.",
            Style::default().fg(FG_MUTED),
        )));
        frame.render_widget(p, area);
        return;
    }

    let items: Vec<ListItem<'_>> = sessions
        .iter()
        .map(|s| {
            let mut spans = vec![Span::styled(
                if s.is_running { "  ● " } else { "    " },
                Style::default().fg(if s.is_running {
                    ACCENT_YELLOW
                } else {
                    FG_SUBTLE
                }),
            )];
            spans.push(Span::styled(
                s.title.clone(),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(
                format!("  {} msgs · {}", s.message_count, short_id(&s.id)),
                Style::default().fg(FG_MUTED),
            ));
            ListItem::new(Line::from(spans))
        })
        .collect();

    let mut list_state = ListState::default();
    list_state.select(Some(state.selected_index.min(sessions.len() - 1)));

    let list = List::new(items).highlight_style(
        Style::default()
            .bg(SELECT_BG)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn render_issues_list(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let issues = state.active_space_issues();
    if issues.is_empty() {
        let p = Paragraph::new(Line::from(Span::styled(
            "  No issues in this space. Press 'n' to create one.",
            Style::default().fg(FG_MUTED),
        )));
        frame.render_widget(p, area);
        return;
    }

    let items: Vec<ListItem<'_>> = issues
        .iter()
        .map(|issue| {
            let (badge, color) = match issue.status {
                IssueStatus::Todo => ("todo", FG_MUTED),
                IssueStatus::InProgress => ("in progress", ACCENT_YELLOW),
                IssueStatus::Review => ("review", ACCENT_CYAN),
                IssueStatus::Done => ("done", ACCENT_GREEN),
            };
            let line = Line::from(vec![
                Span::styled(format!("  #{:<4} ", issue.number), Style::default().fg(FG_MUTED)),
                Span::styled(format!("{badge:<12} "), Style::default().fg(color)),
                Span::styled(issue.title.clone(), Style::default().fg(FG_PRIMARY)),
            ]);
            ListItem::new(line)
        })
        .collect();

    let mut list_state = ListState::default();
    list_state.select(Some(state.selected_index.min(issues.len() - 1)));

    let list = List::new(items).highlight_style(
        Style::default()
            .bg(SELECT_BG)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn render_session_view(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let has_broker = state.pending_approval.is_some() || state.pending_question.is_some();
    let (chat_area, broker_area) = if has_broker {
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(4), Constraint::Length(6)])
            .split(area);
        (split[0], Some(split[1]))
    } else {
        (area, None)
    };

    // Subtle 1-column horizontal breathing room (borderless, clean for mouse text selection)
    let padded_chat = Rect {
        x: chat_area.x.saturating_add(1),
        y: chat_area.y,
        width: chat_area.width.saturating_sub(2).max(1),
        height: chat_area.height,
    };

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut pending_tool_group: Vec<(String, bool)> = Vec::new();
    let mut pending_thinking_chars: usize = 0;

    let flush_collapsed_group =
        |lines: &mut Vec<Line<'static>>,
         tools: &mut Vec<(String, bool)>,
         thinking_chars: &mut usize| {
            if tools.is_empty() && *thinking_chars == 0 {
                return;
            }
            let mut parts = Vec::new();
            if *thinking_chars > 0 {
                parts.push(format!("Thought ({} chars)", *thinking_chars));
            }
            if !tools.is_empty() {
                let err_count = tools.iter().filter(|(_, err)| *err).count();
                let mut counts: Vec<(String, usize)> = Vec::new();
                for (name, _) in tools.iter() {
                    if let Some((_, c)) = counts.iter_mut().find(|(n, _)| n == name) {
                        *c += 1;
                    } else {
                        counts.push((name.clone(), 1));
                    }
                }
                let summary: Vec<String> = counts
                    .into_iter()
                    .take(3)
                    .map(|(n, c)| if c > 1 { format!("{n} ×{c}") } else { n })
                    .collect();
                let mut tool_part = format!(
                    "{} tool {} ({})",
                    tools.len(),
                    if tools.len() == 1 { "call" } else { "calls" },
                    summary.join(", ")
                );
                if err_count > 0 {
                    tool_part.push_str(&format!(", {err_count} err"));
                }
                parts.push(tool_part);
            }
            lines.push(Line::from(vec![
                Span::styled("◇ ", Style::default().fg(FG_SUBTLE)),
                Span::styled(parts.join(" · "), Style::default().fg(FG_MUTED)),
                Span::styled("  [t]", Style::default().fg(FG_SUBTLE)),
            ]));
            lines.push(Line::from(""));
            tools.clear();
            *thinking_chars = 0;
        };

    for msg in &state.messages {
        if !state.show_thinking && is_collapsible_activity_message(msg) {
            for block in &msg.content {
                match block {
                    ContentBlock::Thinking(t) => pending_thinking_chars += t.text.len(),
                    ContentBlock::ToolCall(tc) => pending_tool_group.push((tc.name.clone(), false)),
                    ContentBlock::ToolResult(tr) if tr.is_error => {
                        if let Some(last) = pending_tool_group
                            .iter_mut()
                            .rev()
                            .find(|(n, _)| n == &tr.tool_name)
                        {
                            last.1 = true;
                        }
                    }
                    _ => {}
                }
            }
            continue;
        }

        flush_collapsed_group(
            &mut lines,
            &mut pending_tool_group,
            &mut pending_thinking_chars,
        );

        // User messages: either a compact system/event notification pill (matching Desktop/iOS)
        // or an agy-style clean prompt highlight (`❯ <text>` on soft slate bg).
        if matches!(msg.role, Role::User) {
            let combined_text: String = msg
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text(t) if !t.text.trim().is_empty() => Some(t.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");

            if let Some(notif) = parse_event_notification(&combined_text) {
                let (icon, accent) = match notif.kind {
                    EventNotificationKind::ScheduledWakeup => ("⏱ ", FG_MUTED),
                    EventNotificationKind::BotInboxUrgent => ("! ", ACCENT_YELLOW),
                    EventNotificationKind::BotInboxDigest | EventNotificationKind::BotInboxOther => {
                        ("◇ ", ACCENT_BLUE)
                    }
                };
                lines.push(Line::from(vec![
                    Span::styled(icon, Style::default().fg(accent)),
                    Span::styled(notif.title, Style::default().fg(accent)),
                    Span::styled("  [t]", Style::default().fg(FG_SUBTLE)),
                ]));

                if state.show_thinking {
                    if !notif.body.is_empty() {
                        for raw in notif.body.lines() {
                            lines.push(Line::from(Span::styled(
                                format!("  {raw}"),
                                Style::default().fg(FG_MUTED),
                            )));
                        }
                    }
                } else if !notif.bot_inbox_items.is_empty() {
                    let max_items = 3;
                    for item in notif.bot_inbox_items.iter().take(max_items) {
                        let sev_color = match item.severity.as_str() {
                            "URGENT" => ACCENT_RED,
                            "WARNING" => ACCENT_YELLOW,
                            _ => FG_SUBTLE,
                        };
                        let mut item_spans = vec![
                            Span::styled("  · ", Style::default().fg(sev_color)),
                            Span::styled(item.event_type.clone(), Style::default().fg(FG_MUTED)),
                        ];
                        if let Some(ref param) = item.key_param {
                            item_spans.push(Span::styled(
                                format!("  {}", truncate_chars(param, 72)),
                                Style::default().fg(FG_PRIMARY),
                            ));
                        }
                        lines.push(Line::from(item_spans));
                    }
                    if notif.bot_inbox_items.len() > max_items {
                        let hidden = notif.bot_inbox_items.len() - max_items;
                        lines.push(Line::from(Span::styled(
                            format!("  … +{hidden} more  [t]"),
                            Style::default().fg(FG_SUBTLE),
                        )));
                    }
                } else if !notif.body.is_empty() {
                    let first_non_empty = notif
                        .body
                        .lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .unwrap_or("");
                    if !first_non_empty.is_empty() {
                        lines.push(Line::from(Span::styled(
                            format!("  {}", truncate_chars(first_non_empty, 80)),
                            Style::default().fg(FG_MUTED),
                        )));
                    }
                }

                lines.push(Line::from(""));
                continue;
            }

            let mut user_lines: Vec<Line<'static>> = Vec::new();
            for block in &msg.content {
                match block {
                    ContentBlock::Text(t) if !t.text.trim().is_empty() => {
                        for (idx, raw) in t.text.lines().enumerate() {
                            let prefix = if idx == 0 { "❯ " } else { "  " };
                            user_lines.push(Line::from(vec![
                                Span::styled(
                                    prefix.to_string(),
                                    Style::default()
                                        .fg(ACCENT_CYAN)
                                        .bg(USER_BG)
                                        .add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(
                                    format!("{raw} "),
                                    Style::default().fg(Color::White).bg(USER_BG),
                                ),
                            ]));
                        }
                    }
                    ContentBlock::File(f) => {
                        user_lines.push(Line::from(Span::styled(
                            format!("  [file: {}]", f.filename),
                            Style::default().fg(FG_MUTED),
                        )));
                    }
                    ContentBlock::Image(i) => {
                        user_lines.push(Line::from(Span::styled(
                            format!("  [image: {}]", i.filename.as_deref().unwrap_or("image")),
                            Style::default().fg(FG_MUTED),
                        )));
                    }
                    _ => {}
                }
            }
            if !user_lines.is_empty() {
                lines.extend(user_lines);
                lines.push(Line::from(""));
            }
            continue;
        }

        // Assistant / Maintainer / Tool messages: clean, borderless markdown
        let mut msg_lines: Vec<Line<'static>> = Vec::new();
        let mut inline_tools = 0usize;
        let mut inline_think_chars = 0usize;

        for block in &msg.content {
            match block {
                ContentBlock::Text(t) if !t.text.trim().is_empty() => {
                    msg_lines.extend(render_markdown(&t.text));
                }
                ContentBlock::Thinking(t) if !t.text.trim().is_empty() => {
                    if state.show_thinking {
                        msg_lines.push(Line::from(Span::styled(
                            "◇ Thinking",
                            Style::default().fg(FG_MUTED),
                        )));
                        for raw_line in t.text.lines() {
                            msg_lines.push(Line::from(Span::styled(
                                format!("  {raw_line}"),
                                Style::default()
                                    .fg(FG_MUTED)
                                    .add_modifier(Modifier::ITALIC),
                            )));
                        }
                    } else {
                        inline_think_chars += t.text.len();
                    }
                }
                ContentBlock::ToolCall(tc) => {
                    if state.show_thinking {
                        let preview = summarize_tool_args(&tc.arguments);
                        if preview.is_empty() {
                            msg_lines.push(Line::from(Span::styled(
                                format!("· {}", tc.name),
                                Style::default().fg(ACCENT_BLUE),
                            )));
                        } else {
                            msg_lines.push(Line::from(vec![
                                Span::styled(
                                    format!("· {} ", tc.name),
                                    Style::default().fg(ACCENT_BLUE),
                                ),
                                Span::styled(preview, Style::default().fg(FG_MUTED)),
                            ]));
                        }
                    } else {
                        inline_tools += 1;
                    }
                }
                ContentBlock::ToolResult(tr) => {
                    if state.show_thinking || tr.is_error {
                        let color = if tr.is_error { ACCENT_RED } else { FG_MUTED };
                        msg_lines.push(Line::from(Span::styled(
                            format!(
                                "  └ {} {}",
                                tr.tool_name,
                                if tr.is_error { "error" } else { "ok" }
                            ),
                            Style::default().fg(color),
                        )));
                    }
                }
                ContentBlock::Question(q) => {
                    msg_lines.push(Line::from(Span::styled(
                        format!("? {}", q.prompt),
                        Style::default().fg(ACCENT_YELLOW),
                    )));
                }
                ContentBlock::QuestionAnswer(a) => {
                    let text = if a.declined {
                        "declined".to_string()
                    } else if let Some(ref f) = a.freeform_text {
                        f.clone()
                    } else {
                        a.selected_options.join(", ")
                    };
                    msg_lines.push(Line::from(Span::styled(
                        format!("→ {text}"),
                        Style::default().fg(ACCENT_CYAN),
                    )));
                }
                ContentBlock::File(f) => {
                    msg_lines.push(Line::from(Span::styled(
                        format!("[file: {}]", f.filename),
                        Style::default().fg(FG_MUTED),
                    )));
                }
                ContentBlock::Image(i) => {
                    msg_lines.push(Line::from(Span::styled(
                        format!(
                            "[image: {}]",
                            i.filename.as_deref().unwrap_or("attachment")
                        ),
                        Style::default().fg(FG_MUTED),
                    )));
                }
                _ => {}
            }
        }

        if inline_think_chars > 0 || inline_tools > 0 {
            let mut note = Vec::new();
            if inline_think_chars > 0 {
                note.push(format!("Thought ({inline_think_chars} chars)"));
            }
            if inline_tools > 0 {
                note.push(format!(
                    "{inline_tools} tool {}",
                    if inline_tools == 1 { "call" } else { "calls" }
                ));
            }
            msg_lines.insert(
                0,
                Line::from(vec![
                    Span::styled("◇ ", Style::default().fg(FG_SUBTLE)),
                    Span::styled(note.join(" · "), Style::default().fg(FG_MUTED)),
                    Span::styled("  [t]", Style::default().fg(FG_SUBTLE)),
                ]),
            );
        }

        if !msg_lines.is_empty() {
            lines.extend(msg_lines);
            lines.push(Line::from(""));
        }
    }

    flush_collapsed_group(
        &mut lines,
        &mut pending_tool_group,
        &mut pending_thinking_chars,
    );

    if state.active_session_running
        || !state.streaming_text.is_empty()
        || !state.streaming_thinking.is_empty()
        || !state.active_tool_calls.is_empty()
    {
        let spin = SPINNER[state.spinner_frame % SPINNER.len()];
        if !state.streaming_thinking.is_empty() {
            if state.show_thinking {
                lines.push(Line::from(Span::styled(
                    format!("{spin} Thinking"),
                    Style::default().fg(FG_MUTED),
                )));
                for l in state.streaming_thinking.lines() {
                    lines.push(Line::from(Span::styled(
                        format!("  {l}"),
                        Style::default()
                            .fg(FG_MUTED)
                            .add_modifier(Modifier::ITALIC),
                    )));
                }
            } else {
                lines.push(Line::from(Span::styled(
                    format!("{spin} Thinking ({} chars)…", state.streaming_thinking.len()),
                    Style::default().fg(FG_MUTED),
                )));
            }
        }
        for tool in &state.active_tool_calls {
            lines.push(Line::from(Span::styled(
                format!("{spin} Running {tool}…"),
                Style::default().fg(ACCENT_BLUE),
            )));
        }
        if !state.streaming_text.is_empty() {
            lines.extend(render_markdown(&state.streaming_text));
        } else if state.streaming_thinking.is_empty() && state.active_tool_calls.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("{spin} Working…"),
                Style::default().fg(FG_MUTED),
            )));
        }
    }

    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "No messages yet. Press Enter, c, or Tab to start typing.",
            Style::default().fg(FG_MUTED),
        )));
    }

    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let wrapped_lines = paragraph.line_count(padded_chat.width);
    let inner_height = padded_chat.height as usize;
    let max_scroll = wrapped_lines
        .saturating_sub(inner_height)
        .min(u16::MAX as usize) as u16;
    let scroll_y = max_scroll.saturating_sub(state.scroll_from_bottom.min(max_scroll));

    frame.render_widget(paragraph.scroll((scroll_y, 0)), padded_chat);

    if let Some(b_area) = broker_area {
        let mut b_lines = vec![hairline(b_area.width)];
        if let Some(ref approval) = state.pending_approval {
            b_lines.push(Line::from(Span::styled(
                format!(" ! Approval required: {}", approval.tool_name),
                Style::default()
                    .fg(ACCENT_YELLOW)
                    .add_modifier(Modifier::BOLD),
            )));
            b_lines.push(Line::from(Span::styled(
                format!("   {}", approval.reason),
                Style::default().fg(FG_PRIMARY),
            )));
            b_lines.push(Line::from(Span::styled(
                "   [y] allow once   [s] allow session   [n] deny",
                Style::default().fg(ACCENT_CYAN),
            )));
        } else if let Some(ref question) = state.pending_question {
            b_lines.push(Line::from(Span::styled(
                format!(" ? {}", question.prompt),
                Style::default()
                    .fg(ACCENT_YELLOW)
                    .add_modifier(Modifier::BOLD),
            )));
            for (idx, opt) in question.options.iter().enumerate().take(3) {
                b_lines.push(Line::from(format!("   [{}] {}", idx + 1, opt.label)));
            }
            b_lines.push(Line::from(Span::styled(
                "   1-9 select · a freeform · d decline",
                Style::default().fg(ACCENT_CYAN),
            )));
        }
        frame.render_widget(Paragraph::new(b_lines).wrap(Wrap { trim: false }), b_area);
    }
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &AppState, is_chat: bool) {
    if state.input_mode == InputMode::Normal && !is_chat {
        let notice = state.status_notice.as_deref().unwrap_or("");
        let help = "g spaces · m maintainer · s sessions · i issues · n new · : cmd · q quit";
        let status = if notice.is_empty() {
            Line::from(Span::styled(format!(" {help}"), Style::default().fg(FG_MUTED)))
        } else {
            Line::from(vec![
                Span::styled(format!(" {notice}   "), Style::default().fg(ACCENT_YELLOW)),
                Span::styled(help, Style::default().fg(FG_MUTED)),
            ])
        };
        let lines = vec![hairline(area.width), status];
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }

    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // top hairline
            Constraint::Min(1),    // input lines
            Constraint::Length(1), // bottom hairline
            Constraint::Length(1), // status line
        ])
        .split(area);

    let accent_rule = match state.input_mode {
        InputMode::Compose => ACCENT_CYAN,
        InputMode::CommandBar => ACCENT_MAGENTA,
        InputMode::NewSessionPrompt | InputMode::NewIssuePrompt => ACCENT_GREEN,
        InputMode::QuestionPrompt => ACCENT_YELLOW,
        InputMode::Normal => FG_SUBTLE,
    };

    let rule = Line::from(Span::styled(
        "─".repeat(area.width as usize),
        Style::default().fg(accent_rule),
    ));
    frame.render_widget(Paragraph::new(rule.clone()), split[0]);
    frame.render_widget(Paragraph::new(hairline(area.width)), split[2]);

    let input_area = split[1];
    match state.input_mode {
        InputMode::Normal => {
            let placeholder = if state.active_session_is_maintainer {
                "Ask the maintainer… (Enter or Tab to type)"
            } else {
                "Message this session… (Enter or Tab to type)"
            };
            let line = Line::from(vec![
                Span::styled(" ❯ ", Style::default().fg(FG_SUBTLE)),
                Span::styled(placeholder, Style::default().fg(FG_MUTED)),
            ]);
            frame.render_widget(Paragraph::new(line), input_area);
        }
        InputMode::Compose => {
            let lines: Vec<Line<'_>> = state
                .input_buffer
                .split('\n')
                .enumerate()
                .map(|(i, l)| {
                    let prefix = if i == 0 { " ❯ " } else { "   " };
                    Line::from(vec![
                        Span::styled(
                            prefix,
                            Style::default()
                                .fg(ACCENT_CYAN)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(l, Style::default().fg(Color::White)),
                    ])
                })
                .collect();
            frame.render_widget(Paragraph::new(lines), input_area);
            place_cursor(frame, input_area, &state.input_buffer, state.input_cursor, 3);
        }
        InputMode::CommandBar => {
            let line = Line::from(vec![
                Span::styled(
                    " : ",
                    Style::default()
                        .fg(ACCENT_MAGENTA)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(state.input_buffer.as_str(), Style::default().fg(Color::White)),
            ]);
            frame.render_widget(Paragraph::new(line), input_area);
            place_cursor(frame, input_area, &state.input_buffer, state.input_cursor, 3);
        }
        InputMode::NewSessionPrompt => {
            let line = Line::from(vec![
                Span::styled(" New session: ", Style::default().fg(ACCENT_GREEN)),
                Span::styled(state.input_buffer.as_str(), Style::default().fg(Color::White)),
            ]);
            frame.render_widget(Paragraph::new(line), input_area);
            place_cursor(frame, input_area, &state.input_buffer, state.input_cursor, 14);
        }
        InputMode::NewIssuePrompt => {
            let line = Line::from(vec![
                Span::styled(" New issue: ", Style::default().fg(ACCENT_GREEN)),
                Span::styled(state.input_buffer.as_str(), Style::default().fg(Color::White)),
            ]);
            frame.render_widget(Paragraph::new(line), input_area);
            place_cursor(frame, input_area, &state.input_buffer, state.input_cursor, 12);
        }
        InputMode::QuestionPrompt => {
            let line = Line::from(vec![
                Span::styled(" Answer: ", Style::default().fg(ACCENT_YELLOW)),
                Span::styled(state.input_buffer.as_str(), Style::default().fg(Color::White)),
            ]);
            frame.render_widget(Paragraph::new(line), input_area);
            place_cursor(frame, input_area, &state.input_buffer, state.input_cursor, 9);
        }
    }

    let help = match state.input_mode {
        InputMode::Compose => "Enter send · Alt+Enter newline · Esc cancel · Tab normal",
        InputMode::CommandBar => "space <name> · maintainer · sessions · issues · new-session · new-issue · stop · q",
        _ => "g spaces · m maintainer · s sessions · i issues · t thinking · j/k scroll · : cmd · q quit",
    };
    let notice = state.status_notice.as_deref().unwrap_or("");
    let status_line = if notice.is_empty() {
        Line::from(Span::styled(format!(" {help}"), Style::default().fg(FG_MUTED)))
    } else {
        Line::from(vec![
            Span::styled(format!(" {notice}   "), Style::default().fg(ACCENT_YELLOW)),
            Span::styled(help, Style::default().fg(FG_MUTED)),
        ])
    };
    frame.render_widget(Paragraph::new(status_line), split[3]);
}

fn place_cursor(
    frame: &mut Frame<'_>,
    area: Rect,
    text: &str,
    char_cursor: usize,
    x_prefix: u16,
) {
    let inner_w = area.width.saturating_sub(x_prefix).max(1) as usize;
    let inner_h = area.height.max(1) as usize;

    let mut row: usize = 0;
    let mut col: usize = 0;
    for ch in text.chars().take(char_cursor) {
        if ch == '\n' {
            row += 1;
            col = 0;
        } else {
            col += 1;
            if col >= inner_w {
                row += 1;
                col = 0;
            }
        }
    }
    let clamped_row = row.min(inner_h.saturating_sub(1)) as u16;
    let clamped_col = col.min(inner_w.saturating_sub(1)) as u16;
    frame.set_cursor_position(Position::new(
        area.x + x_prefix + clamped_col,
        area.y + clamped_row,
    ));
}

fn is_collapsible_activity_message(msg: &ti_api::sessions::Message) -> bool {
    if matches!(msg.role, Role::User) {
        return false;
    }
    let has_text_or_prompt = msg.content.iter().any(|b| match b {
        ContentBlock::Text(t) => !t.text.trim().is_empty(),
        ContentBlock::Question(_)
        | ContentBlock::QuestionAnswer(_)
        | ContentBlock::File(_)
        | ContentBlock::Image(_) => true,
        _ => false,
    });
    !has_text_or_prompt
}

fn summarize_tool_args(args: &serde_json::Value) -> String {
    let Some(obj) = args.as_object() else {
        return String::new();
    };
    for key in ["command", "cmd", "path", "file_path", "query", "url", "action"] {
        if let Some(val) = obj.get(key).and_then(|v| v.as_str()) {
            let one_line = val.lines().next().unwrap_or("").trim();
            if !one_line.is_empty() {
                return truncate_chars(one_line, 64);
            }
        }
    }
    String::new()
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn format_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M ctx", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k ctx", n as f64 / 1_000.0)
    } else {
        format!("{n} ctx")
    }
}

fn short_id(id: &str) -> &str {
    if id.len() > 8 { &id[..8] } else { id }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn renders_markdown_session_and_composer_without_panic() {
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_view = ViewKind::MaintainerSession;
        state.active_session_is_maintainer = true;
        state.push_optimistic_user_message(
            "m1".into(),
            "Please check **markdown** and `code`:\n\n```rust\nfn main() {}\n```".into(),
        );
        state.input_mode = InputMode::Compose;
        state.set_input("Follow up".into());

        terminal
            .draw(|f| render(f, &state))
            .expect("render frame");

        let buf = terminal.backend().buffer();
        let all_text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(all_text.contains("Maintainer"));
        assert!(all_text.contains("❯ Please check"));
        assert!(all_text.contains("Follow up"));
    }
}
