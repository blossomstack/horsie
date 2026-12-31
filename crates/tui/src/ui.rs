use crate::markdown::render_markdown_with_width;
use crate::notifications::{EventNotificationKind, parse_event_notification};
use crate::protocol::ViewKind;
use crate::state::{AppState, InboxFilter, InputMode};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, List, ListItem, ListState, Paragraph, Wrap};
use horsie_api::common::Role;
use horsie_api::issues::IssueStatus;
use horsie_api::pages::{CalloutTone, ChoiceKind, PageBlock, PageStatus};
use horsie_api::sessions::ContentBlock;
use horsie_api::user_inbox::{UserInboxKind, UserInboxStatus, UserInboxUrgency};
use horsie_client::ConnectionState;
use unicode_width::UnicodeWidthChar;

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
        | InputMode::QuestionPrompt
        | InputMode::PageTextPrompt
        | InputMode::InboxNotePrompt => 4,
        InputMode::Normal if is_chat => 4, // hairline + prompt + hairline + status
        InputMode::Normal => 2,            // hairline + status
    };

    let banner = connection_banner(&state.connection);
    let banner_height = if banner.is_some() { 1 } else { 0 };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),             // clean header + hairline
            Constraint::Length(banner_height), // optional offline/reconnecting banner
            Constraint::Min(4),
            Constraint::Length(footer_height),
        ])
        .split(frame.area());

    render_header(frame, chunks[0], state);

    if let Some((text, color)) = banner {
        let line = Line::from(Span::styled(
            truncate_chars(&text, chunks[1].width as usize),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
        frame.render_widget(Paragraph::new(line), chunks[1]);
    }

    match state.active_view {
        ViewKind::SpacesList => render_spaces_list(frame, chunks[2], state),
        ViewKind::MaintainerSession | ViewKind::RegularSession => {
            render_session_view(frame, chunks[2], state)
        }
        ViewKind::SessionsList => render_sessions_list(frame, chunks[2], state),
        ViewKind::IssuesList => render_issues_list(frame, chunks[2], state),
        ViewKind::IssueDetail => render_issue_detail(frame, chunks[2], state),
        ViewKind::PagesList => render_pages_list(frame, chunks[2], state),
        ViewKind::PageViewer => render_page_viewer(frame, chunks[2], state),
        ViewKind::Inbox => render_inbox(frame, chunks[2], state),
    }

    render_footer(frame, chunks[3], state, is_chat);

    if state.show_help {
        render_help_overlay(frame, frame.area());
    }
}

fn connection_banner(conn: &ConnectionState) -> Option<(String, Color)> {
    match conn {
        ConnectionState::Connected => None,
        // Avoid flashing a warning banner for the initial pre-event placeholder.
        ConnectionState::Reconnecting { attempt: 0, reason } if reason == "connecting" => None,
        ConnectionState::Reconnecting { attempt, reason } => Some((
            format!(" Reconnecting (#{attempt}): {reason}"),
            ACCENT_YELLOW,
        )),
        ConnectionState::Disconnected { reason } => {
            let text = if reason.is_empty() {
                " Disconnected · r retry".to_string()
            } else {
                format!(" Disconnected: {reason} · r retry")
            };
            Some((text, ACCENT_RED))
        }
    }
}

fn hairline(width: u16) -> Line<'static> {
    Line::from(Span::styled(
        "─".repeat(width as usize),
        Style::default().fg(FG_SUBTLE),
    ))
}

fn turn_divider(width: u16) -> Line<'static> {
    let w = width as usize;
    let rule_w = (w * 3 / 5).max(12).min(w);
    Line::from(Span::styled(
        "─".repeat(rule_w),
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
            if state.show_archived_sessions {
                spans.push(Span::styled(
                    "  [+archived]",
                    Style::default().fg(ACCENT_YELLOW),
                ));
            }
        }
        ViewKind::IssuesList => {
            spans.push(Span::styled("  /  Issues", Style::default().fg(FG_MUTED)));
            spans.push(Span::styled(
                format!("  [{}]", state.issue_filter.label()),
                Style::default().fg(ACCENT_CYAN),
            ));
        }
        ViewKind::IssueDetail => {
            spans.push(Span::styled("  /  Issues", Style::default().fg(FG_MUTED)));
            if let Some(ref detail) = state.active_issue_detail {
                spans.push(Span::styled(
                    format!("  /  #{}", detail.issue.number),
                    Style::default().fg(ACCENT_CYAN),
                ));
            }
        }
        ViewKind::PagesList => {
            spans.push(Span::styled("  /  Pages", Style::default().fg(FG_MUTED)));
        }
        ViewKind::Inbox => {
            spans.push(Span::styled("  /  Inbox", Style::default().fg(FG_MUTED)));
            spans.push(Span::styled(
                format!("  [{}]", state.inbox_filter.label()),
                Style::default().fg(ACCENT_CYAN),
            ));
            if state.inbox_space_only {
                spans.push(Span::styled(
                    "  [this space]",
                    Style::default().fg(ACCENT_YELLOW),
                ));
            }
        }
        ViewKind::PageViewer => {
            spans.push(Span::styled("  /  Pages", Style::default().fg(FG_MUTED)));
            if let Some(ref page) = state.active_page {
                let title = truncate_chars(&page.title, 36);
                spans.push(Span::styled(
                    format!("  /  {title}"),
                    Style::default().fg(FG_PRIMARY),
                ));
                let (badge, color) = match page.status {
                    PageStatus::Open => ("OPEN", ACCENT_GREEN),
                    PageStatus::Submitted => ("SUBMITTED", ACCENT_CYAN),
                    PageStatus::Archived => ("ARCHIVED", FG_MUTED),
                };
                spans.push(Span::styled(
                    format!("  [{badge}]"),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ));
            }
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

    if state.user_inbox_open_count > 0 && state.active_view != ViewKind::Inbox {
        let has_urgent = state.user_inbox_items.iter().any(|i| {
            matches!(i.status, UserInboxStatus::Open)
                && matches!(i.urgency, UserInboxUrgency::Urgent | UserInboxUrgency::High)
        });
        spans.push(Span::styled(
            format!("   ◆ {} for you [b]", state.user_inbox_open_count),
            Style::default()
                .fg(if has_urgent { ACCENT_RED } else { ACCENT_MAGENTA })
                .add_modifier(Modifier::BOLD),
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

    if state.scroll_from_bottom > 0
        && matches!(
            state.active_view,
            ViewKind::MaintainerSession | ViewKind::RegularSession
        )
    {
        spans.push(Span::styled(
            format!("   ↑ {} lines · G bottom", state.scroll_from_bottom),
            Style::default().fg(ACCENT_CYAN),
        ));
    }

    let lines = vec![Line::from(spans), hairline(area.width)];
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_spaces_list(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    if state.spaces.is_empty() {
        let content_width = area.width.saturating_sub(4).max(1) as usize;
        let error_detail = state
            .status_notice
            .as_deref()
            .filter(|n| {
                let lower = n.to_ascii_lowercase();
                lower.contains("fail") || lower.contains("error") || lower.contains("refused")
            })
            .or(match &state.connection {
                ConnectionState::Disconnected { reason } if !reason.is_empty() => {
                    Some(reason.as_str())
                }
                ConnectionState::Reconnecting { attempt, reason }
                    if *attempt > 0 && !reason.is_empty() =>
                {
                    Some(reason.as_str())
                }
                _ => None,
            });

        let mut lines = vec![Line::from("")];
        if let Some(detail) = error_detail {
            lines.push(Line::from(Span::styled(
                "  Unable to load spaces",
                Style::default()
                    .fg(ACCENT_RED)
                    .add_modifier(Modifier::BOLD),
            )));
            for wrapped in wrap_to_width(detail, content_width) {
                lines.push(Line::from(Span::styled(
                    format!("  {wrapped}"),
                    Style::default().fg(FG_MUTED),
                )));
            }
        } else {
            lines.push(Line::from(Span::styled(
                "  No spaces available.",
                Style::default().fg(FG_MUTED),
            )));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "  Press r to retry",
            Style::default().fg(ACCENT_CYAN),
        )));
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }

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

            let prefix = if sp.is_root.unwrap_or(false) && is_active {
                "▸ ★ "
            } else if sp.is_root.unwrap_or(false) {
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
    let sessions = state.visible_sessions();
    if sessions.is_empty() {
        let msg = if state.show_archived_sessions {
            "  No sessions in this space. Press 'n' to create one, or 'm' for the maintainer."
        } else {
            "  No active sessions. Press 'n' to create one, or 'A' to show archived."
        };
        let p = Paragraph::new(Line::from(Span::styled(
            msg,
            Style::default().fg(FG_MUTED),
        )));
        frame.render_widget(p, area);
        return;
    }

    let total_w = area.width as usize;
    let items: Vec<ListItem<'_>> = sessions
        .iter()
        .map(|s| {
            let prefix = if s.is_running {
                "  ● "
            } else if s.archived_at.is_some() {
                "  ◌ "
            } else {
                "    "
            };
            let prefix_w = 4usize;
            let arch_tag = if s.archived_at.is_some() {
                "archived · "
            } else {
                ""
            };
            let right_meta = format!("{arch_tag}{} msgs · {}", s.message_count, short_id(&s.id));
            let meta_w = right_meta.chars().count();
            let min_gap = 2usize;
            let title_max = total_w
                .saturating_sub(prefix_w + min_gap + meta_w)
                .max(1);
            let title_display = truncate_chars(&s.title, title_max);
            let used_title_w = title_display.chars().count();
            let gap_w = total_w
                .saturating_sub(prefix_w + used_title_w + meta_w)
                .max(min_gap);

            let title_color = if s.archived_at.is_some() {
                FG_MUTED
            } else {
                Color::White
            };

            let spans = vec![
                Span::styled(
                    prefix,
                    Style::default().fg(if s.is_running {
                        ACCENT_YELLOW
                    } else {
                        FG_SUBTLE
                    }),
                ),
                Span::styled(
                    title_display,
                    Style::default()
                        .fg(title_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{}{right_meta}", " ".repeat(gap_w)),
                    Style::default().fg(FG_MUTED),
                ),
            ];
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
    let issues = state.filtered_issues();
    if issues.is_empty() {
        let msg = if state.issue_filter == crate::state::IssueStatusFilter::All {
            "  No issues in this space. Press 'n' to create one.".to_string()
        } else {
            format!(
                "  No {} issues. Press 'f' to cycle filter or 'n' to create one.",
                state.issue_filter.label()
            )
        };
        let p = Paragraph::new(Line::from(Span::styled(
            msg,
            Style::default().fg(FG_MUTED),
        )));
        frame.render_widget(p, area);
        return;
    }

    let items: Vec<ListItem<'_>> = issues
        .iter()
        .map(|issue| {
            let (badge, color) = issue_status_style(&issue.status);
            let mut spans = vec![
                Span::styled(format!("  #{:<4} ", issue.number), Style::default().fg(FG_MUTED)),
                Span::styled(format!("{badge:<12} "), Style::default().fg(color)),
                Span::styled(issue.title.clone(), Style::default().fg(FG_PRIMARY)),
            ];
            if let Some(ref labels) = issue.labels {
                for lbl in labels.iter().take(3) {
                    spans.push(Span::styled(
                        format!("  [{}]", lbl.name),
                        Style::default().fg(ACCENT_MAGENTA),
                    ));
                }
            }
            ListItem::new(Line::from(spans))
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

fn issue_status_style(status: &IssueStatus) -> (&'static str, Color) {
    match status {
        IssueStatus::Todo => ("todo", FG_MUTED),
        IssueStatus::InProgress => ("in progress", ACCENT_YELLOW),
        IssueStatus::Review => ("review", ACCENT_CYAN),
        IssueStatus::Done => ("done", ACCENT_GREEN),
    }
}

fn render_issue_detail(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let Some(ref detail) = state.active_issue_detail else {
        let p = Paragraph::new(Line::from(Span::styled(
            "  No issue selected. Press Esc to return to Issues.",
            Style::default().fg(FG_MUTED),
        )));
        frame.render_widget(p, area);
        return;
    };

    let padded = Rect {
        x: area.x.saturating_add(1),
        y: area.y,
        width: area.width.saturating_sub(2).max(1),
        height: area.height,
    };
    let content_width = padded.width.saturating_sub(2).max(1) as usize;
    let issue = &detail.issue;
    let (badge, badge_color) = issue_status_style(&issue.status);

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(
            format!(" #{} ", issue.number),
            Style::default().fg(FG_MUTED),
        ),
        Span::styled(
            issue.title.clone(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
    ]));

    let mut meta_spans = vec![
        Span::styled(" ", Style::default()),
        Span::styled(
            format!("[{badge}]"),
            Style::default()
                .fg(badge_color)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(ref labels) = issue.labels {
        for lbl in labels {
            meta_spans.push(Span::styled(
                format!("  [{}]", lbl.name),
                Style::default().fg(ACCENT_MAGENTA),
            ));
        }
    }
    lines.push(Line::from(meta_spans));
    lines.push(hairline(padded.width));
    lines.push(Line::from(""));

    if issue.description.trim().is_empty() {
        lines.push(Line::from(Span::styled(
            "  (No description)",
            Style::default().fg(FG_MUTED),
        )));
    } else {
        lines.extend(render_markdown_with_width(
            &issue.description,
            content_width,
        ));
    }

    lines.push(Line::from(""));
    lines.push(hairline(padded.width));
    lines.push(Line::from(Span::styled(
        format!(" Comments ({})", detail.comments.len()),
        Style::default()
            .fg(ACCENT_CYAN)
            .add_modifier(Modifier::BOLD),
    )));

    if detail.comments.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No comments yet.",
            Style::default().fg(FG_MUTED),
        )));
    } else {
        for comment in &detail.comments {
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {} ", comment.author_name),
                    Style::default()
                        .fg(ACCENT_YELLOW)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    comment.created_at.chars().take(10).collect::<String>(),
                    Style::default().fg(FG_SUBTLE),
                ),
            ]));
            lines.extend(render_markdown_with_width(&comment.body, content_width));
        }
    }

    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let total_lines = paragraph.line_count(padded.width);
    let max_scroll = total_lines
        .saturating_sub(padded.height as usize)
        .min(u16::MAX as usize) as u16;
    let scroll_y = state.detail_scroll.min(max_scroll);
    frame.render_widget(paragraph.scroll((scroll_y, 0)), padded);
}

fn render_inbox(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    if state.inbox_unavailable {
        let lines = vec![
            Line::from(""),
            Line::from(Span::styled(
                "  Inbox not available on this server",
                Style::default()
                    .fg(ACCENT_YELLOW)
                    .add_modifier(Modifier::BOLD),
            )),
        ];
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }

    let items = state.filtered_inbox_items();
    if items.is_empty() {
        let msg = match state.inbox_filter {
            InboxFilter::Open => "  Inbox zero — nothing needs you right now. (f: show resolved)",
            InboxFilter::Resolved => "  No resolved items. (f: change filter)",
            InboxFilter::All => "  Inbox is empty.",
        };
        let p = Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(msg, Style::default().fg(FG_MUTED))),
        ]);
        frame.render_widget(p, area);
        return;
    }

    let padded = Rect {
        x: area.x.saturating_add(1),
        y: area.y,
        width: area.width.saturating_sub(2).max(1),
        height: area.height,
    };
    let total_w = padded.width as usize;
    let selected = state.selected_index.min(items.len() - 1);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut selected_line_start = 0usize;
    let mut selected_line_end = 0usize;

    for (idx, item) in items.iter().enumerate() {
        let is_sel = idx == selected;
        if is_sel {
            selected_line_start = lines.len();
        }
        let resolved = !matches!(item.status, UserInboxStatus::Open);
        let (dot, dot_color) = match item.urgency {
            UserInboxUrgency::Urgent => ("●", ACCENT_RED),
            UserInboxUrgency::High => ("●", ACCENT_YELLOW),
            UserInboxUrgency::Normal => ("●", ACCENT_BLUE),
            UserInboxUrgency::Low => ("○", FG_MUTED),
        };
        let kind = match item.kind {
            UserInboxKind::Decision => "decision",
            UserInboxKind::Approval => "approval",
            UserInboxKind::Credentials => "credentials",
            UserInboxKind::Review => "review",
            UserInboxKind::Action => "action",
        };
        let space = item
            .space_name
            .clone()
            .unwrap_or_else(|| short_id(&item.space_id).to_string());
        let when = relative_time(&item.created_at);
        let meta = format!("{space} · {when}");

        let bg = if is_sel { SELECT_BG } else { Color::Reset };
        let marker = if is_sel { "▌" } else { " " };
        let title_style = if resolved {
            Style::default()
                .fg(FG_MUTED)
                .bg(bg)
                .add_modifier(Modifier::CROSSED_OUT)
        } else {
            Style::default()
                .fg(Color::White)
                .bg(bg)
                .add_modifier(Modifier::BOLD)
        };

        let left_w = 2 + 2 + kind.chars().count() + 2;
        let meta_w = meta.chars().count();
        let title_max = total_w.saturating_sub(left_w + meta_w + 2).max(8);
        let title = truncate_chars(&item.title, title_max);
        let gap = total_w
            .saturating_sub(left_w + title.chars().count() + meta_w)
            .max(1);

        lines.push(Line::from(vec![
            Span::styled(marker, Style::default().fg(ACCENT_CYAN).bg(bg)),
            Span::styled(
                format!(" {dot} "),
                Style::default()
                    .fg(if resolved { FG_SUBTLE } else { dot_color })
                    .bg(bg),
            ),
            Span::styled(format!("{kind}  "), Style::default().fg(FG_MUTED).bg(bg)),
            Span::styled(title, title_style),
            Span::styled(
                format!("{}{meta}", " ".repeat(gap)),
                Style::default().fg(FG_MUTED).bg(bg),
            ),
        ]));

        let summary = item.summary.trim();
        if !summary.is_empty() {
            if is_sel {
                for raw in summary.lines().take(6) {
                    lines.push(Line::from(vec![
                        Span::styled("▌", Style::default().fg(ACCENT_CYAN)),
                        Span::styled(
                            format!("     {}", truncate_chars(raw, total_w.saturating_sub(7))),
                            Style::default().fg(FG_PRIMARY),
                        ),
                    ]));
                }
            } else {
                let first = summary.lines().next().unwrap_or("");
                lines.push(Line::from(Span::styled(
                    format!("      {}", truncate_chars(first, total_w.saturating_sub(7))),
                    Style::default().fg(FG_MUTED),
                )));
            }
        }

        if is_sel {
            if let Some(ref note) = item.resolution_note
                && !note.trim().is_empty()
            {
                lines.push(Line::from(vec![
                    Span::styled("▌", Style::default().fg(ACCENT_CYAN)),
                    Span::styled("     note: ", Style::default().fg(FG_SUBTLE)),
                    Span::styled(note.trim().to_string(), Style::default().fg(FG_MUTED)),
                ]));
            }
            let mut actions = Vec::new();
            if item.session_id.is_some() {
                actions.push("Enter open session");
            }
            if resolved {
                actions.push("o reopen");
            } else {
                actions.extend(["d done", "n done + note", "x dismiss"]);
            }
            if let Some(ref link) = item.link
                && !link.is_empty()
            {
                lines.push(Line::from(vec![
                    Span::styled("▌", Style::default().fg(ACCENT_CYAN)),
                    Span::styled(
                        format!("     {}", truncate_chars(link, total_w.saturating_sub(7))),
                        Style::default().fg(ACCENT_BLUE),
                    ),
                ]));
            }
            lines.push(Line::from(vec![
                Span::styled("▌", Style::default().fg(ACCENT_CYAN)),
                Span::styled(
                    format!("     {}", actions.join(" · ")),
                    Style::default().fg(ACCENT_CYAN),
                ),
            ]));
            selected_line_end = lines.len();
        }
        lines.push(Line::from(""));
    }

    // Keep the selected item fully in view.
    let height = padded.height as usize;
    let mut scroll = 0usize;
    if selected_line_end > height {
        scroll = selected_line_end - height;
    }
    if selected_line_start < scroll {
        scroll = selected_line_start;
    }

    frame.render_widget(
        Paragraph::new(lines).scroll((scroll.min(u16::MAX as usize) as u16, 0)),
        padded,
    );
}

fn relative_time(ts: &str) -> String {
    let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(ts) else {
        return String::new();
    };
    let secs = (chrono::Utc::now() - parsed.with_timezone(&chrono::Utc))
        .num_seconds()
        .max(0);
    match secs {
        0..=59 => "now".to_string(),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

fn render_pages_list(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    if state.pages_unavailable {
        let lines = vec![
            Line::from(""),
            Line::from(Span::styled(
                "  Pages not available on this server",
                Style::default()
                    .fg(ACCENT_YELLOW)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "  Press Esc to go back.",
                Style::default().fg(FG_MUTED),
            )),
        ];
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }

    let pages = state.active_space_pages();
    if pages.is_empty() {
        let p = Paragraph::new(Line::from(Span::styled(
            "  No pages in this space yet. Press Esc to go back.",
            Style::default().fg(FG_MUTED),
        )));
        frame.render_widget(p, area);
        return;
    }

    let active_sess = state.active_session_id.as_deref();
    let total_w = area.width as usize;
    let items: Vec<ListItem<'_>> = pages
        .iter()
        .map(|page| {
            let is_active_sess = active_sess == Some(page.session_id.as_str());
            let (badge, badge_color) = match page.status {
                PageStatus::Open => ("open", ACCENT_GREEN),
                PageStatus::Submitted => ("submitted", ACCENT_CYAN),
                PageStatus::Archived => ("archived", FG_MUTED),
            };
            let prefix = if is_active_sess { "  ★ " } else { "    " };
            let meta = if page.choice_count > 0 {
                format!(
                    "{}/{} answered · {} sec",
                    page.answered_count, page.choice_count, page.section_count
                )
            } else {
                format!("{} sec", page.section_count)
            };
            let left_w = 4 + 10 + 1;
            let meta_w = meta.chars().count();
            let title_max = total_w.saturating_sub(left_w + meta_w + 3).max(8);
            let title = truncate_chars(&page.title, title_max);
            let gap = total_w
                .saturating_sub(left_w + title.chars().count() + meta_w)
                .max(2);

            let line = Line::from(vec![
                Span::styled(prefix, Style::default().fg(ACCENT_YELLOW)),
                Span::styled(
                    format!("{badge:<10} "),
                    Style::default().fg(badge_color),
                ),
                Span::styled(
                    title,
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{}{meta}", " ".repeat(gap)),
                    Style::default().fg(FG_MUTED),
                ),
            ]);
            ListItem::new(line)
        })
        .collect();

    let mut list_state = ListState::default();
    list_state.select(Some(state.selected_index.min(pages.len() - 1)));
    let list = List::new(items).highlight_style(
        Style::default()
            .bg(SELECT_BG)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn render_page_viewer(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    if state.pages_unavailable {
        let lines = vec![
            Line::from(""),
            Line::from(Span::styled(
                "  Pages not available on this server",
                Style::default()
                    .fg(ACCENT_YELLOW)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "  Press Esc to go back.",
                Style::default().fg(FG_MUTED),
            )),
        ];
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }

    let Some(ref page) = state.active_page else {
        let p = Paragraph::new(Line::from(Span::styled(
            "  No page loaded. Press Esc to return to Pages.",
            Style::default().fg(FG_MUTED),
        )));
        frame.render_widget(p, area);
        return;
    };

    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2), // section nav bar + hairline
            Constraint::Min(3),    // scrollable section body
        ])
        .split(area);

    // Section navigation header
    let sec_count = page.sections.len();
    let mut nav_spans = Vec::new();
    if sec_count == 0 {
        nav_spans.push(Span::styled(
            "  (No sections)",
            Style::default().fg(FG_MUTED),
        ));
    } else {
        let idx = state.page_section_index.min(sec_count - 1);
        let cur_title = page.sections[idx].title.as_str();
        nav_spans.push(Span::styled(" ‹ ", Style::default().fg(FG_MUTED)));
        nav_spans.push(Span::styled(
            format!("{}/{sec_count}  ", idx + 1),
            Style::default().fg(ACCENT_CYAN).add_modifier(Modifier::BOLD),
        ));
        nav_spans.push(Span::styled(
            cur_title.to_string(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ));
        nav_spans.push(Span::styled(" ›", Style::default().fg(FG_MUTED)));
        if sec_count > 1 {
            nav_spans.push(Span::styled(
                "   (h/l section)",
                Style::default().fg(FG_SUBTLE),
            ));
        }
    }
    frame.render_widget(
        Paragraph::new(vec![Line::from(nav_spans), hairline(split[0].width)]),
        split[0],
    );

    let padded = Rect {
        x: split[1].x.saturating_add(1),
        y: split[1].y,
        width: split[1].width.saturating_sub(2).max(1),
        height: split[1].height,
    };
    let content_width = padded.width.saturating_sub(2).max(1) as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();

    if let Some(section) = state.current_page_section() {
        let mut choice_idx = 0usize;
        let is_open = matches!(page.status, PageStatus::Open);

        for block in &section.blocks {
            if !lines.is_empty() {
                lines.push(Line::from(""));
            }
            match block {
                PageBlock::Markdown(md) => {
                    lines.extend(render_markdown_with_width(&md.content, content_width));
                }
                PageBlock::Callout(c) => {
                    let (border_color, label) = match c.tone {
                        CalloutTone::Info => (ACCENT_BLUE, "INFO"),
                        CalloutTone::Tip => (ACCENT_GREEN, "TIP"),
                        CalloutTone::Warning => (ACCENT_YELLOW, "WARNING"),
                    };
                    let title_text = c
                        .title
                        .as_deref()
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or(label);
                    lines.push(Line::from(vec![
                        Span::styled("│ ", Style::default().fg(border_color)),
                        Span::styled(
                            title_text.to_string(),
                            Style::default()
                                .fg(border_color)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]));
                    for raw in c.content.lines() {
                        for wrapped in wrap_to_width(raw, content_width.saturating_sub(2).max(1)) {
                            lines.push(Line::from(vec![
                                Span::styled("│ ", Style::default().fg(border_color)),
                                Span::styled(wrapped, Style::default().fg(FG_PRIMARY)),
                            ]));
                        }
                    }
                }
                PageBlock::Metrics(m) => {
                    let mut spans = vec![Span::styled("  ", Style::default())];
                    for (i, item) in m.items.iter().enumerate() {
                        if i > 0 {
                            spans.push(Span::styled("  │  ", Style::default().fg(FG_SUBTLE)));
                        }
                        spans.push(Span::styled(
                            format!("{}: ", item.label),
                            Style::default().fg(FG_MUTED),
                        ));
                        spans.push(Span::styled(
                            item.value.clone(),
                            Style::default()
                                .fg(ACCENT_CYAN)
                                .add_modifier(Modifier::BOLD),
                        ));
                        if let Some(ref cap) = item.caption {
                            spans.push(Span::styled(
                                format!(" ({cap})"),
                                Style::default().fg(FG_SUBTLE),
                            ));
                        }
                    }
                    lines.push(Line::from(spans));
                }
                PageBlock::Choice(choice) => {
                    let is_selected = is_open && choice_idx == state.page_selected_choice;
                    choice_idx += 1;
                    let border_color = if is_selected { ACCENT_CYAN } else { FG_SUBTLE };
                    let marker = if is_selected { "▸ " } else { "  " };
                    let draft = state.page_drafts.get(&choice.id);

                    let mut title_spans = vec![
                        Span::styled(marker, Style::default().fg(border_color)),
                        Span::styled(
                            choice.title.clone(),
                            Style::default()
                                .fg(if is_selected {
                                    Color::White
                                } else {
                                    FG_PRIMARY
                                })
                                .add_modifier(Modifier::BOLD),
                        ),
                    ];
                    if choice.required {
                        title_spans.push(Span::styled(
                            " *",
                            Style::default().fg(ACCENT_RED),
                        ));
                    }
                    lines.push(Line::from(title_spans));

                    if let Some(ref desc) = choice.description {
                        for wrapped in wrap_to_width(desc, content_width.saturating_sub(4).max(1)) {
                            lines.push(Line::from(vec![
                                Span::styled("│   ", Style::default().fg(border_color)),
                                Span::styled(wrapped, Style::default().fg(FG_MUTED)),
                            ]));
                        }
                    }

                    match choice.kind {
                        ChoiceKind::Single | ChoiceKind::Multi => {
                            let is_multi = matches!(choice.kind, ChoiceKind::Multi);
                            let selected_ids = draft
                                .and_then(|r| r.selected.as_deref())
                                .unwrap_or(&[]);
                            for (i, opt) in choice.options.iter().enumerate() {
                                let picked = selected_ids.iter().any(|id| id == &opt.id);
                                let glyph = if is_multi {
                                    if picked { "[✓]" } else { "[ ]" }
                                } else if picked {
                                    "(●)"
                                } else {
                                    "( )"
                                };
                                let mut opt_spans = vec![
                                    Span::styled("│   ", Style::default().fg(border_color)),
                                    Span::styled(
                                        format!("{glyph} [{}] ", i + 1),
                                        Style::default().fg(if picked {
                                            ACCENT_GREEN
                                        } else {
                                            FG_MUTED
                                        }),
                                    ),
                                    Span::styled(
                                        opt.label.clone(),
                                        Style::default().fg(if picked {
                                            Color::White
                                        } else {
                                            FG_PRIMARY
                                        }),
                                    ),
                                ];
                                if opt.default {
                                    opt_spans.push(Span::styled(
                                        "  [Default]",
                                        Style::default().fg(ACCENT_CYAN),
                                    ));
                                }
                                lines.push(Line::from(opt_spans));
                                if let Some(ref odesc) = opt.description {
                                    lines.push(Line::from(vec![
                                        Span::styled("│          ", Style::default().fg(border_color)),
                                        Span::styled(odesc.clone(), Style::default().fg(FG_MUTED)),
                                    ]));
                                }
                            }
                        }
                        ChoiceKind::Confirm => {
                            let conf = draft.and_then(|r| r.confirmed);
                            let yes_style = if conf == Some(true) {
                                Style::default()
                                    .fg(ACCENT_GREEN)
                                    .add_modifier(Modifier::BOLD)
                            } else {
                                Style::default().fg(FG_MUTED)
                            };
                            let no_style = if conf == Some(false) {
                                Style::default()
                                    .fg(ACCENT_RED)
                                    .add_modifier(Modifier::BOLD)
                            } else {
                                Style::default().fg(FG_MUTED)
                            };
                            lines.push(Line::from(vec![
                                Span::styled("│   ", Style::default().fg(border_color)),
                                Span::styled("[y] Yes", yes_style),
                                Span::styled("   ", Style::default()),
                                Span::styled("[n] No", no_style),
                            ]));
                        }
                        ChoiceKind::Text => {
                            let text_val = draft.and_then(|r| r.text.as_deref()).unwrap_or("");
                            let display = if text_val.trim().is_empty() {
                                "(press i to enter text)".to_string()
                            } else {
                                text_val.to_string()
                            };
                            lines.push(Line::from(vec![
                                Span::styled("│   > ", Style::default().fg(border_color)),
                                Span::styled(
                                    display,
                                    Style::default().fg(if text_val.trim().is_empty() {
                                        FG_MUTED
                                    } else {
                                        Color::White
                                    }),
                                ),
                            ]));
                        }
                    }

                    if let Some(note) = draft.and_then(|r| r.note.as_deref()) {
                        lines.push(Line::from(vec![
                            Span::styled("│   note: ", Style::default().fg(FG_SUBTLE)),
                            Span::styled(note.to_string(), Style::default().fg(FG_MUTED)),
                        ]));
                    } else if choice.allow_note && is_selected {
                        lines.push(Line::from(vec![
                            Span::styled("│   ", Style::default().fg(border_color)),
                            Span::styled("N add note", Style::default().fg(FG_SUBTLE)),
                        ]));
                    }
                }
                PageBlock::Image(img) => {
                    let label = img
                        .caption
                        .as_deref()
                        .or(img.alt.as_deref())
                        .unwrap_or("image");
                    lines.push(Line::from(vec![
                        Span::styled("│ [image] ", Style::default().fg(ACCENT_BLUE)),
                        Span::styled(label.to_string(), Style::default().fg(FG_PRIMARY)),
                    ]));
                    if !img.asset_url.is_empty() {
                        lines.push(Line::from(Span::styled(
                            format!("│   {}", img.asset_url),
                            Style::default().fg(FG_MUTED),
                        )));
                    }
                }
            }
        }
    }

    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let total_lines = paragraph.line_count(padded.width);
    let max_scroll = total_lines
        .saturating_sub(padded.height as usize)
        .min(u16::MAX as usize) as u16;
    let scroll_y = state.page_scroll.min(max_scroll);
    frame.render_widget(paragraph.scroll((scroll_y, 0)), padded);
}

fn broker_panel_height(state: &AppState, area_height: u16) -> u16 {
    let desired = if state.pending_approval.is_some() {
        4u16
    } else if let Some(ref question) = state.pending_question {
        let opt_count = question.options.len().min(9) as u16;
        opt_count + 3 // hairline + prompt + options + footer
    } else {
        return 0;
    };
    let cap = (area_height / 2).max(4).min(area_height.saturating_sub(1));
    desired.min(cap)
}

fn render_session_view(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let has_broker = state.pending_approval.is_some() || state.pending_question.is_some();
    let (chat_area, broker_area) = if has_broker {
        let broker_h = broker_panel_height(state, area.height);
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(4), Constraint::Length(broker_h)])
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
    let content_width = padded_chat.width.saturating_sub(2).max(1) as usize;

    // Pre-index tool results by tool_call_id (and fallback by tool_name) so tool call rows
    // know their completion status immediately without leaving orphan blank lines.
    let mut tool_results_by_id: std::collections::HashMap<&str, &horsie_api::sessions::ToolResult> =
        std::collections::HashMap::new();
    let mut tool_results_by_name: std::collections::HashMap<&str, &horsie_api::sessions::ToolResult> =
        std::collections::HashMap::new();
    let mut rendered_tool_result_ids: std::collections::HashSet<String> =
        std::collections::HashSet::new();

    for msg in &state.messages {
        for block in &msg.content {
            if let ContentBlock::ToolResult(tr) = block {
                if !tr.tool_call_id.is_empty() {
                    tool_results_by_id.insert(tr.tool_call_id.as_str(), tr);
                }
                tool_results_by_name.insert(tr.tool_name.as_str(), tr);
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum BlockKind {
        None,
        User,
        Activity,
        Prose,
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut last_kind = BlockKind::None;

    let ensure_gap = |lines: &mut Vec<Line<'static>>, prev: BlockKind, next: BlockKind| {
        if prev == BlockKind::None {
            return;
        }
        if prev == BlockKind::Activity && next == BlockKind::Activity {
            // 0 blank lines between consecutive activity/thinking/tool/notification rows.
            return;
        }
        lines.push(Line::from(""));
    };

    for msg in &state.messages {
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
                ensure_gap(&mut lines, last_kind, BlockKind::Activity);
                let (glyph, label, summary, tint) = format_notification_compact(&notif);
                let mut header_spans = vec![
                    Span::styled(glyph, Style::default().fg(tint)),
                    Span::styled(
                        label,
                        Style::default().fg(tint).add_modifier(Modifier::BOLD),
                    ),
                ];
                if !summary.is_empty() {
                    let avail = content_width
                        .saturating_sub(header_spans[1].content.chars().count() + 1);
                    if avail > 0 {
                        header_spans.push(Span::styled(
                            format!(" {}", truncate_chars(&summary, avail)),
                            Style::default().fg(FG_MUTED),
                        ));
                    }
                }
                lines.push(Line::from(header_spans));

                if state.show_thinking {
                    if !notif.bot_inbox_items.is_empty() {
                        for item in &notif.bot_inbox_items {
                            let sev_color = match item.severity.as_str() {
                                "URGENT" => ACCENT_RED,
                                "WARNING" => ACCENT_YELLOW,
                                _ => FG_SUBTLE,
                            };
                            let mut item_spans = vec![
                                Span::styled("  · ", Style::default().fg(sev_color)),
                                Span::styled(
                                    item.event_type.clone(),
                                    Style::default().fg(FG_MUTED),
                                ),
                            ];
                            if let Some(ref param) = item.key_param {
                                item_spans.push(Span::styled(
                                    format!("  {param}"),
                                    Style::default().fg(FG_PRIMARY),
                                ));
                            }
                            lines.push(Line::from(item_spans));
                        }
                    } else if !notif.body.is_empty() {
                        for raw in notif.body.lines() {
                            for wrapped in wrap_to_width(raw, content_width) {
                                lines.push(Line::from(Span::styled(
                                    format!("  {wrapped}"),
                                    Style::default().fg(FG_MUTED),
                                )));
                            }
                        }
                    }
                }

                last_kind = BlockKind::Activity;
                continue;
            }

            let mut user_lines: Vec<Line<'static>> = Vec::new();
            let mut first_line = true;
            for block in &msg.content {
                match block {
                    ContentBlock::Text(t) if !t.text.trim().is_empty() => {
                        for raw in t.text.lines() {
                            for wrapped in wrap_to_width(raw, content_width) {
                                let prefix = if first_line { "> " } else { "  " };
                                first_line = false;
                                user_lines.push(Line::from(vec![
                                    Span::styled(
                                        prefix,
                                        Style::default()
                                            .fg(ACCENT_CYAN)
                                            .add_modifier(Modifier::BOLD),
                                    ),
                                    Span::styled(wrapped, Style::default().fg(ACCENT_CYAN)),
                                ]));
                            }
                        }
                    }
                    ContentBlock::File(f) => {
                        let prefix = if first_line { "> " } else { "  " };
                        first_line = false;
                        user_lines.push(Line::from(vec![
                            Span::styled(
                                prefix,
                                Style::default()
                                    .fg(ACCENT_CYAN)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                format!("[file: {}]", f.filename),
                                Style::default().fg(FG_MUTED),
                            ),
                        ]));
                    }
                    ContentBlock::Image(i) => {
                        let prefix = if first_line { "> " } else { "  " };
                        first_line = false;
                        user_lines.push(Line::from(vec![
                            Span::styled(
                                prefix,
                                Style::default()
                                    .fg(ACCENT_CYAN)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                format!("[image: {}]", i.filename.as_deref().unwrap_or("image")),
                                Style::default().fg(FG_MUTED),
                            ),
                        ]));
                    }
                    _ => {}
                }
            }
            if !user_lines.is_empty() {
                if last_kind != BlockKind::None {
                    lines.push(Line::from(""));
                    lines.push(turn_divider(padded_chat.width));
                    lines.push(Line::from(""));
                }
                lines.extend(user_lines);
                last_kind = BlockKind::User;
            }
            continue;
        }

        // Assistant / Maintainer / Tool messages: compact activity rows + col-2 markdown prose.
        for block in &msg.content {
            match block {
                ContentBlock::Thinking(t) if !t.text.trim().is_empty() => {
                    ensure_gap(&mut lines, last_kind, BlockKind::Activity);
                    if state.show_thinking {
                        lines.push(Line::from(vec![
                            Span::styled("○ ", Style::default().fg(FG_SUBTLE)),
                            Span::styled(
                                format!("Thought ({} chars)", t.text.len()),
                                Style::default().fg(FG_MUTED),
                            ),
                        ]));
                        for raw_line in t.text.lines() {
                            for wrapped in wrap_to_width(raw_line, content_width) {
                                lines.push(Line::from(Span::styled(
                                    format!("  {wrapped}"),
                                    Style::default()
                                        .fg(FG_MUTED)
                                        .add_modifier(Modifier::ITALIC),
                                )));
                            }
                        }
                    } else {
                        let preview = t
                            .text
                            .lines()
                            .map(str::trim)
                            .find(|l| !l.is_empty())
                            .unwrap_or("");
                        let mut spans = vec![
                            Span::styled("○ ", Style::default().fg(FG_SUBTLE)),
                            Span::styled("Thought", Style::default().fg(FG_MUTED)),
                        ];
                        if !preview.is_empty() {
                            let avail = content_width.saturating_sub("Thought ()".len());
                            if avail > 0 {
                                spans.push(Span::styled(
                                    format!(" ({})", truncate_chars(preview, avail)),
                                    Style::default().fg(FG_MUTED),
                                ));
                            }
                        }
                        lines.push(Line::from(spans));
                    }
                    last_kind = BlockKind::Activity;
                }
                ContentBlock::ToolCall(tc) => {
                    ensure_gap(&mut lines, last_kind, BlockKind::Activity);
                    let matched_result = if !tc.id.is_empty() {
                        tool_results_by_id.get(tc.id.as_str()).copied()
                    } else {
                        tool_results_by_name.get(tc.name.as_str()).copied()
                    };
                    let dot_color = match matched_result {
                        Some(tr) if tr.is_error => ACCENT_RED,
                        Some(_) => ACCENT_GREEN,
                        None => ACCENT_YELLOW,
                    };
                    let (verb, summary) = tool_verb_and_summary(&tc.name, &tc.arguments);
                    let mut spans = vec![
                        Span::styled("● ", Style::default().fg(dot_color)),
                        Span::styled(
                            verb.clone(),
                            Style::default()
                                .fg(ACCENT_YELLOW)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ];
                    if !summary.is_empty() {
                        let avail = content_width.saturating_sub(verb.chars().count() + 1);
                        if avail > 0 {
                            spans.push(Span::styled(
                                format!(" {}", truncate_chars(&summary, avail)),
                                Style::default().fg(FG_MUTED),
                            ));
                        }
                    }
                    lines.push(Line::from(spans));

                    if state.show_thinking
                        && let Some(tr) = matched_result
                    {
                        if !tr.tool_call_id.is_empty() {
                            rendered_tool_result_ids.insert(tr.tool_call_id.clone());
                        }
                        let status_text = if tr.is_error { "error" } else { "ok" };
                        let status_color = if tr.is_error { ACCENT_RED } else { FG_MUTED };
                        lines.push(Line::from(Span::styled(
                            format!("  └ {} {status_text}", tr.tool_name),
                            Style::default().fg(status_color),
                        )));
                        for rb in &tr.content {
                            if let ContentBlock::Text(rt) = rb {
                                for raw_line in rt.text.lines().take(6) {
                                    lines.push(Line::from(Span::styled(
                                        format!("    {}", truncate_chars(raw_line, content_width.saturating_sub(2))),
                                        Style::default().fg(FG_MUTED),
                                    )));
                                }
                            }
                        }
                    }
                    last_kind = BlockKind::Activity;
                }
                ContentBlock::ToolResult(tr) => {
                    // Only show standalone ToolResult rows when expanded (and not already shown
                    // beneath their ToolCall) or when an error occurred without a visible ToolCall.
                    if state.show_thinking
                        && (tr.tool_call_id.is_empty()
                            || !rendered_tool_result_ids.contains(&tr.tool_call_id))
                    {
                        ensure_gap(&mut lines, last_kind, BlockKind::Activity);
                        let color = if tr.is_error { ACCENT_RED } else { FG_MUTED };
                        lines.push(Line::from(Span::styled(
                            format!(
                                "  └ {} {}",
                                tr.tool_name,
                                if tr.is_error { "error" } else { "ok" }
                            ),
                            Style::default().fg(color),
                        )));
                        last_kind = BlockKind::Activity;
                    }
                }
                ContentBlock::Text(t) if !t.text.trim().is_empty() => {
                    ensure_gap(&mut lines, last_kind, BlockKind::Prose);
                    lines.extend(render_markdown_with_width(
                        &t.text,
                        padded_chat.width as usize,
                    ));
                    last_kind = BlockKind::Prose;
                }
                ContentBlock::Question(q) => {
                    ensure_gap(&mut lines, last_kind, BlockKind::Prose);
                    lines.push(Line::from(vec![
                        Span::styled("? ", Style::default().fg(ACCENT_YELLOW)),
                        Span::styled(q.prompt.clone(), Style::default().fg(ACCENT_YELLOW)),
                    ]));
                    last_kind = BlockKind::Prose;
                }
                ContentBlock::QuestionAnswer(a) => {
                    ensure_gap(&mut lines, last_kind, BlockKind::Prose);
                    let text = if a.declined {
                        "declined".to_string()
                    } else if let Some(ref f) = a.freeform_text {
                        f.clone()
                    } else {
                        a.selected_options.join(", ")
                    };
                    lines.push(Line::from(vec![
                        Span::styled("→ ", Style::default().fg(ACCENT_CYAN)),
                        Span::styled(text, Style::default().fg(ACCENT_CYAN)),
                    ]));
                    last_kind = BlockKind::Prose;
                }
                ContentBlock::File(f) => {
                    ensure_gap(&mut lines, last_kind, BlockKind::Prose);
                    lines.push(Line::from(Span::styled(
                        format!("  [file: {}]", f.filename),
                        Style::default().fg(FG_MUTED),
                    )));
                    last_kind = BlockKind::Prose;
                }
                ContentBlock::Image(i) => {
                    ensure_gap(&mut lines, last_kind, BlockKind::Prose);
                    lines.push(Line::from(Span::styled(
                        format!(
                            "  [image: {}]",
                            i.filename.as_deref().unwrap_or("attachment")
                        ),
                        Style::default().fg(FG_MUTED),
                    )));
                    last_kind = BlockKind::Prose;
                }
                _ => {}
            }
        }
    }

    if state.active_session_running
        || !state.streaming_text.is_empty()
        || !state.streaming_thinking.is_empty()
        || !state.active_tool_calls.is_empty()
    {
        let spin = SPINNER[state.spinner_frame % SPINNER.len()];
        if !state.streaming_thinking.is_empty() {
            ensure_gap(&mut lines, last_kind, BlockKind::Activity);
            if state.show_thinking {
                lines.push(Line::from(vec![
                    Span::styled(format!("{spin} "), Style::default().fg(FG_SUBTLE)),
                    Span::styled("Thought", Style::default().fg(FG_MUTED)),
                ]));
                for l in state.streaming_thinking.lines() {
                    for wrapped in wrap_to_width(l, content_width) {
                        lines.push(Line::from(Span::styled(
                            format!("  {wrapped}"),
                            Style::default()
                                .fg(FG_MUTED)
                                .add_modifier(Modifier::ITALIC),
                        )));
                    }
                }
            } else {
                let preview = state
                    .streaming_thinking
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("");
                let avail = content_width.saturating_sub("Thought ()".len());
                let label = if preview.is_empty() || avail == 0 {
                    format!("Thought ({} chars)…", state.streaming_thinking.len())
                } else {
                    format!("Thought ({})", truncate_chars(preview, avail))
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("{spin} "), Style::default().fg(FG_SUBTLE)),
                    Span::styled(label, Style::default().fg(FG_MUTED)),
                ]));
            }
            last_kind = BlockKind::Activity;
        }
        for tool in &state.active_tool_calls {
            ensure_gap(&mut lines, last_kind, BlockKind::Activity);
            let (verb, _) = tool_verb_and_summary(tool, &serde_json::Value::Null);
            lines.push(Line::from(vec![
                Span::styled(format!("{spin} "), Style::default().fg(ACCENT_YELLOW)),
                Span::styled(
                    verb,
                    Style::default()
                        .fg(ACCENT_YELLOW)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" …", Style::default().fg(FG_MUTED)),
            ]));
            last_kind = BlockKind::Activity;
        }
        if !state.streaming_text.is_empty() {
            ensure_gap(&mut lines, last_kind, BlockKind::Prose);
            lines.extend(render_markdown_with_width(
                &state.streaming_text,
                padded_chat.width as usize,
            ));
        } else if state.streaming_thinking.is_empty() && state.active_tool_calls.is_empty() {
            ensure_gap(&mut lines, last_kind, BlockKind::Activity);
            lines.push(Line::from(vec![
                Span::styled(format!("{spin} "), Style::default().fg(FG_SUBTLE)),
                Span::styled("Working…", Style::default().fg(FG_MUTED)),
            ]));
        }
    }

    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No messages yet. Press Enter, c, or Tab to start typing.",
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
            for (idx, opt) in question.options.iter().enumerate().take(9) {
                if question.allow_multiple {
                    let mark = if state.selected_question_options.contains(&opt.id) {
                        "✓"
                    } else {
                        " "
                    };
                    b_lines.push(Line::from(format!(
                        "   [{mark}] [{}] {}",
                        idx + 1,
                        opt.label
                    )));
                } else {
                    b_lines.push(Line::from(format!("   [{}] {}", idx + 1, opt.label)));
                }
            }
            let mut footer_parts = Vec::new();
            if question.allow_multiple {
                footer_parts.push("1-9 toggle");
                footer_parts.push("Enter submit");
            } else {
                footer_parts.push("1-9 select");
            }
            if question.allow_freeform {
                footer_parts.push("a freeform");
            }
            footer_parts.push("d decline");
            b_lines.push(Line::from(Span::styled(
                format!("   {}", footer_parts.join(" · ")),
                Style::default().fg(ACCENT_CYAN),
            )));
        }
        frame.render_widget(Paragraph::new(b_lines).wrap(Wrap { trim: false }), b_area);
    }
}

fn footer_help_text(width: u16, input_mode: InputMode, is_chat: bool, active_view: ViewKind, page_open: bool) -> &'static str {
    if input_mode == InputMode::PageTextPrompt {
        return "Enter save draft · Ctrl+J newline · Esc cancel";
    }
    if input_mode == InputMode::InboxNotePrompt {
        return "Enter mark done with note · Esc cancel";
    }
    if input_mode == InputMode::Normal && !is_chat {
        return match active_view {
            ViewKind::Inbox => {
                if width >= 100 {
                    "j/k move · Enter session · d done · n note · x dismiss · o reopen · f filter · a scope · Esc back"
                } else {
                    "j/k · Enter · d done · n note · x dismiss · o reopen · f/a filter · Esc"
                }
            }
            ViewKind::IssuesList => {
                if width >= 96 {
                    "Enter detail · f filter · 1-4/m status · n new · s sess · p pages · ? help · q quit"
                } else {
                    "Enter detail · f filter · 1-4/m status · ? help · q quit"
                }
            }
            ViewKind::IssueDetail => {
                "j/k scroll · 1-4/m status · ? help · Esc/q back"
            }
            ViewKind::SessionsList => {
                if width >= 96 {
                    "Enter open · x stop · a archive · A archived · n new · i issues · p pages · ? help · q quit"
                } else {
                    "Enter open · x stop · a/A archive · n new · ? help · q quit"
                }
            }
            ViewKind::PagesList => {
                "Enter open · j/k move · s sess · i issues · ? help · Esc/q back"
            }
            ViewKind::PageViewer => {
                if page_open {
                    if width >= 100 {
                        "h/l section · Tab/n/p choice · 1-9/Space pick · y/n confirm · i text · u defaults · S submit · Esc back"
                    } else {
                        "h/l sec · Tab/n/p · 1-9 pick · y/n · i text · u defaults · S submit · Esc"
                    }
                } else {
                    "h/l section · j/k scroll · R reopen · ? help · Esc/q back"
                }
            }
            _ => {
                if width >= 100 {
                    "g spaces · m maintainer · s sessions · i issues · p pages · n new · ? help · : cmd · q quit"
                } else if width >= 72 {
                    "g spaces · m maint · s sess · i issues · p pages · ? help · : cmd · q quit"
                } else {
                    "g/m/s/i/p nav · ? help · : cmd · q quit"
                }
            }
        };
    } else {
        match input_mode {
            InputMode::Compose => {
                if width >= 100 {
                    "Enter send · Ctrl+J newline · Esc cancel · Tab save draft"
                } else if width >= 72 {
                    "Enter send · Ctrl+J newline · Esc cancel · Tab draft"
                } else {
                    "Enter send · Ctrl+J nl · Tab draft"
                }
            }
            InputMode::CommandBar => {
                if width >= 100 {
                    "space <name> · maintainer · sessions · issues · pages · help · stop · q"
                } else if width >= 72 {
                    "space · maintainer · sessions · issues · pages · help · stop · q"
                } else {
                    "space · m · s · i · p · help · q"
                }
            }
            _ => {
                if width >= 100 {
                    "g spaces · m maintainer · s sessions · i issues · p pages · t thinking · j/k scroll · ? help · : cmd · q quit"
                } else if width >= 72 {
                    "g spaces · m maint · s sess · i issues · t think · ? help · q quit"
                } else {
                    "g/m/s/i nav · t think · ? help · q quit"
                }
            }
        }
    }
}

fn format_status_line(width: u16, notice: &str, help: &str) -> Line<'static> {
    if notice.is_empty() {
        return Line::from(Span::styled(
            format!(" {help}"),
            Style::default().fg(FG_MUTED),
        ));
    }
    let avail = (width as usize).saturating_sub(1);
    let help_w = help.chars().count();
    let sep = "   ";
    if avail > help_w + sep.len() + 6 {
        let max_notice = avail - help_w - sep.len();
        let trimmed = truncate_chars(notice, max_notice);
        Line::from(vec![
            Span::styled(format!(" {trimmed}{sep}"), Style::default().fg(ACCENT_YELLOW)),
            Span::styled(help.to_string(), Style::default().fg(FG_MUTED)),
        ])
    } else {
        Line::from(Span::styled(
            format!(" {}", truncate_chars(notice, avail)),
            Style::default().fg(ACCENT_YELLOW),
        ))
    }
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &AppState, is_chat: bool) {
    let page_open = state
        .active_page
        .as_ref()
        .is_some_and(|p| matches!(p.status, PageStatus::Open));
    if state.input_mode == InputMode::Normal && !is_chat {
        let notice = state.status_notice.as_deref().unwrap_or("");
        let help = footer_help_text(area.width, state.input_mode, is_chat, state.active_view, page_open);
        let status = format_status_line(area.width, notice, help);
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
        InputMode::PageTextPrompt => ACCENT_CYAN,
        InputMode::InboxNotePrompt => ACCENT_GREEN,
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
            if !state.input_buffer.trim().is_empty() {
                let single_line = state.input_buffer.trim().replace('\n', " ↵ ");
                let suffix = " (Enter/Tab to resume)";
                let prefix_len = 3 + "[draft] ".len() + suffix.len();
                let avail = (input_area.width as usize).saturating_sub(prefix_len);
                let preview = truncate_chars(&single_line, avail.max(8));
                let line = Line::from(vec![
                    Span::styled(" ❯ ", Style::default().fg(ACCENT_CYAN)),
                    Span::styled(
                        "[draft] ",
                        Style::default()
                            .fg(ACCENT_YELLOW)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(preview, Style::default().fg(FG_PRIMARY)),
                    Span::styled(suffix, Style::default().fg(FG_MUTED)),
                ]);
                frame.render_widget(Paragraph::new(line), input_area);
            } else {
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
        InputMode::PageTextPrompt => {
            let label = if state.page_text_is_note {
                " Note: "
            } else {
                " Response: "
            };
            let prefix_len = label.chars().count() as u16;
            let line = Line::from(vec![
                Span::styled(label, Style::default().fg(ACCENT_CYAN)),
                Span::styled(state.input_buffer.as_str(), Style::default().fg(Color::White)),
            ]);
            frame.render_widget(Paragraph::new(line), input_area);
            place_cursor(frame, input_area, &state.input_buffer, state.input_cursor, prefix_len);
        }
        InputMode::InboxNotePrompt => {
            let label = " Resolution note: ";
            let prefix_len = label.chars().count() as u16;
            let line = Line::from(vec![
                Span::styled(label, Style::default().fg(ACCENT_GREEN)),
                Span::styled(state.input_buffer.as_str(), Style::default().fg(Color::White)),
            ]);
            frame.render_widget(Paragraph::new(line), input_area);
            place_cursor(frame, input_area, &state.input_buffer, state.input_cursor, prefix_len);
        }
    }

    let help = footer_help_text(area.width, state.input_mode, is_chat, state.active_view, page_open);
    let notice = state.status_notice.as_deref().unwrap_or("");
    let status_line = format_status_line(area.width, notice, help);
    frame.render_widget(Paragraph::new(status_line), split[3]);
}

fn render_help_overlay(frame: &mut Frame<'_>, area: Rect) {
    let width = 72u16.min(area.width.saturating_sub(4)).max(20);
    let height = 22u16.min(area.height.saturating_sub(2)).max(8);
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    let popup = Rect::new(x, y, width, height);

    frame.render_widget(Clear, popup);

    let section = |title: &'static str| {
        Line::from(Span::styled(
            format!(" {title}"),
            Style::default()
                .fg(ACCENT_CYAN)
                .add_modifier(Modifier::BOLD),
        ))
    };
    let row = |keys: &'static str, desc: &'static str| {
        Line::from(vec![
            Span::styled(
                format!("   {keys:<18}"),
                Style::default()
                    .fg(ACCENT_YELLOW)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(desc, Style::default().fg(FG_PRIMARY)),
        ])
    };

    let lines = vec![
        section("Navigation"),
        row("g/m/s/i/p/b", "Spaces·Maint·Sess·Issues·Pages·Inbox"),
        row("j/k/↑/↓ Enter", "Select · Open · r refresh · q quit/back"),
        section("Issues, Sessions & Inbox"),
        row("f Enter 1-4/m", "Filter · Detail · Move status / cycle"),
        row("x / a / A", "Stop · Archive · Toggle archived"),
        row("Inbox d/n/x/o", "Done · Note · Dismiss · Reopen"),
        section("Pages Viewer"),
        row("h/l / j/k", "Step sections · Scroll content"),
        row("Tab/n/p 1-9/Spc", "Select choice · Pick / toggle option"),
        row("y/n / i / N", "Confirm · Text input · Add note"),
        row("u Ctrl+S/S R", "Use defaults · Submit · Reopen"),
        section("Chat & Composer"),
        row("t / j/k / G/Esc", "Thinking · Scroll · Bottom · Interrupt"),
        row("Enter / c / Tab", "Compose (Ctrl+J nl · Tab draft)"),
        section("Approvals & Questions"),
        row("y/s/n | 1-9/a/d", "Approve/deny · Answer/decline"),
        section("Commands"),
        row(":space :sessions", ":issues :pages :new-issue :stop :help"),
        Line::from(Span::styled(
            "   Press ? or Esc to close",
            Style::default().fg(FG_MUTED),
        )),
    ];

    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT_CYAN))
        .title(Span::styled(
            " Help ",
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ));

    frame.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: false }), popup);
}

fn cursor_position_for(
    area: Rect,
    text: &str,
    char_cursor: usize,
    x_prefix: u16,
) -> Position {
    let inner_w = area.width.saturating_sub(x_prefix).max(1) as usize;
    let inner_h = area.height.max(1) as usize;

    let mut row: usize = 0;
    let mut col: usize = 0;
    for ch in text.chars().take(char_cursor) {
        if ch == '\n' {
            row += 1;
            col = 0;
        } else {
            let w = UnicodeWidthChar::width(ch).unwrap_or(0);
            if w > 0 && col + w > inner_w {
                row += 1;
                col = w;
            } else {
                col += w;
            }
        }
    }
    let clamped_row = row.min(inner_h.saturating_sub(1)) as u16;
    let clamped_col = col.min(inner_w.saturating_sub(1)) as u16;
    Position::new(area.x + x_prefix + clamped_col, area.y + clamped_row)
}

fn place_cursor(
    frame: &mut Frame<'_>,
    area: Rect,
    text: &str,
    char_cursor: usize,
    x_prefix: u16,
) {
    frame.set_cursor_position(cursor_position_for(area, text, char_cursor, x_prefix));
}

fn format_notification_compact(
    notif: &crate::notifications::ParsedEventNotification,
) -> (&'static str, String, String, Color) {
    match notif.kind {
        EventNotificationKind::ScheduledWakeup => {
            let label = "Schedule".to_string();
            let detail = notif
                .title
                .strip_prefix("Scheduled wake-up:")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    notif
                        .body
                        .lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .map(str::to_string)
                })
                .unwrap_or_default();
            ("○ ", label, detail, FG_MUTED)
        }
        EventNotificationKind::BotInboxUrgent
        | EventNotificationKind::BotInboxDigest
        | EventNotificationKind::BotInboxOther => {
            let tint = if notif.kind == EventNotificationKind::BotInboxUrgent {
                ACCENT_RED
            } else {
                ACCENT_BLUE
            };
            if notif.bot_inbox_items.len() == 1 {
                let item = &notif.bot_inbox_items[0];
                let label = human_event_label(&item.event_type);
                let summary = item.key_param.clone().unwrap_or_default();
                ("◇ ", label.to_string(), summary, tint)
            } else if !notif.bot_inbox_items.is_empty() {
                let first = &notif.bot_inbox_items[0];
                let extra = notif.bot_inbox_items.len() - 1;
                let first_summary = first
                    .key_param
                    .as_deref()
                    .unwrap_or(first.event_type.as_str());
                (
                    "◇ ",
                    "Inbox".to_string(),
                    format!("{} items: {first_summary} (+{extra} more)", notif.bot_inbox_items.len()),
                    tint,
                )
            } else {
                let summary = notif
                    .body
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| notif.title.clone());
                ("◇ ", "Inbox".to_string(), summary, tint)
            }
        }
    }
}

fn human_event_label(event_type: &str) -> &'static str {
    match event_type.to_ascii_lowercase().as_str() {
        "session_finished" => "Session finished",
        "session_created" => "Session created",
        "session_failed" => "Session failed",
        "session_interrupted" => "Session interrupted",
        "issue_created" => "Issue created",
        "issue_moved" => "Issue moved",
        "issue_updated" => "Issue updated",
        "issue_deleted" => "Issue deleted",
        "issue_reordered" => "Issue reordered",
        "schedule_fired" => "Schedule",
        "app_started" => "App started",
        "bot_resumed" => "Bot resumed",
        _ => "Inbox",
    }
}

fn tool_verb_and_summary(name: &str, args: &serde_json::Value) -> (String, String) {
    let lower = name.to_ascii_lowercase();
    if lower == "ti_page" || lower == "mcp_ti_ti_page" || lower.ends_with("__ti_page") {
        let obj = args.as_object();
        let action = obj
            .and_then(|o| o.get("action"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let title = obj
            .and_then(|o| o.get("title"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        return match action.as_str() {
            "publish" => (
                "Published page".to_string(),
                title.map(|t| format!("\"{t}\"")).unwrap_or_default(),
            ),
            "update" => (
                "Updated page".to_string(),
                title.map(|t| format!("\"{t}\"")).unwrap_or_default(),
            ),
            "list" => ("Listed pages".to_string(), String::new()),
            "get" | "read" => (
                "Read page".to_string(),
                title
                    .map(|t| format!("\"{t}\""))
                    .or_else(|| {
                        obj.and_then(|o| o.get("page_id"))
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_default(),
            ),
            "archive" => (
                "Archived page".to_string(),
                title.map(|t| format!("\"{t}\"")).unwrap_or_default(),
            ),
            _ => ("Page".to_string(), summarize_tool_args(args)),
        };
    }
    let verb = match lower.as_str() {
        "edit" | "edit_file" | "write" | "write_file" | "patch" | "apply_patch" | "replace" => {
            "Edited".to_string()
        }
        "bash" | "shell" | "run" | "run_command" | "exec" | "terminal" => "Ran".to_string(),
        "read" | "read_file" | "view" | "cat" => "Read".to_string(),
        "grep" | "search" | "find" | "glob" | "ripgrep" | "web_search" | "search_web" => {
            "Searched".to_string()
        }
        "ls" | "list" | "list_dir" | "list_files" => "Listed".to_string(),
        _ => {
            let mut chars = name.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => "Tool".to_string(),
            }
        }
    };
    let summary = summarize_tool_args(args);
    (verb, summary)
}

fn wrap_to_width(text: &str, max_width: usize) -> Vec<String> {
    if max_width == 0 {
        return vec![text.to_string()];
    }
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;

    for word in text.split_whitespace() {
        let wlen = word.chars().count();
        if current_len == 0 {
            if wlen <= max_width {
                current.push_str(word);
                current_len = wlen;
            } else {
                // Hard-break single word longer than max_width
                let mut chunk = String::new();
                let mut clen = 0usize;
                for ch in word.chars() {
                    if clen >= max_width {
                        out.push(chunk);
                        chunk = String::new();
                        clen = 0;
                    }
                    chunk.push(ch);
                    clen += 1;
                }
                current = chunk;
                current_len = clen;
            }
        } else if current_len + 1 + wlen <= max_width {
            current.push(' ');
            current.push_str(word);
            current_len += 1 + wlen;
        } else {
            out.push(current);
            if wlen <= max_width {
                current = word.to_string();
                current_len = wlen;
            } else {
                let mut chunk = String::new();
                let mut clen = 0usize;
                for ch in word.chars() {
                    if clen >= max_width {
                        out.push(chunk);
                        chunk = String::new();
                        clen = 0;
                    }
                    chunk.push(ch);
                    clen += 1;
                }
                current = chunk;
                current_len = clen;
            }
        }
    }
    if !current.is_empty() || out.is_empty() {
        out.push(current);
    }
    out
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

    use horsie_api::sessions::{Message, TextBlock, ThinkingBlock, ToolCall, ToolResult};

    fn buffer_rows(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buf = terminal.backend().buffer();
        let width = buf.area.width as usize;
        let height = buf.area.height as usize;
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buf[(x as u16, y as u16)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    fn make_sample_state(show_thinking: bool) -> AppState {
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_view = ViewKind::MaintainerSession;
        state.active_session_is_maintainer = true;
        state.show_thinking = show_thinking;
        state.messages = vec![
            Message {
                id: "u1".into(),
                role: Role::User,
                content: vec![ContentBlock::Text(TextBlock {
                    text: "Restyle the session view to match agy CLI rhythm.".into(),
                })],
                created_at: "2026-12-29T07:00:00Z".into(),
                usage: None,
                stop_reason: None,
            },
            Message {
                id: "a1".into(),
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking(ThinkingBlock {
                        text: "Evaluating the 2-column gutter alignment\nSecond detail line for expanded view".into(),
                        signature: None,
                    }),
                    ContentBlock::ToolCall(ToolCall {
                        id: "tc1".into(),
                        name: "edit_file".into(),
                        arguments: serde_json::json!({"path": "crates/tui/src/ui.rs"}),
                    }),
                    ContentBlock::ToolCall(ToolCall {
                        id: "tc2".into(),
                        name: "run_command".into(),
                        arguments: serde_json::json!({"command": "cargo test -p ti-tui"}),
                    }),
                    ContentBlock::ToolCall(ToolCall {
                        id: "tc3".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "crates/tui/src/markdown.rs"}),
                    }),
                ],
                created_at: "2026-12-29T07:00:01Z".into(),
                usage: None,
                stop_reason: None,
            },
            Message {
                id: "t1".into(),
                role: Role::Tool,
                content: vec![
                    ContentBlock::ToolResult(ToolResult {
                        tool_call_id: "tc1".into(),
                        tool_name: "edit_file".into(),
                        content: vec![ContentBlock::Text(TextBlock {
                            text: "Updated ui.rs".into(),
                        })],
                        is_error: false,
                    }),
                    ContentBlock::ToolResult(ToolResult {
                        tool_call_id: "tc2".into(),
                        tool_name: "run_command".into(),
                        content: vec![ContentBlock::Text(TextBlock {
                            text: "test result: ok".into(),
                        })],
                        is_error: true,
                    }),
                ],
                created_at: "2026-12-29T07:00:02Z".into(),
                usage: None,
                stop_reason: None,
            },
            Message {
                id: "a2".into(),
                role: Role::Assistant,
                content: vec![ContentBlock::Text(TextBlock {
                    text: "Updated `ui.rs` and `markdown.rs`:\n\n- Alignment: col 2 gutter\n  - Nested bullet stays aligned\n- Spacing: tight activity rows".into(),
                })],
                created_at: "2026-12-29T07:00:03Z".into(),
                usage: None,
                stop_reason: None,
            },
            Message {
                id: "u2".into(),
                role: Role::User,
                content: vec![ContentBlock::Text(TextBlock {
                    text: "Check the inbox notifications too.".into(),
                })],
                created_at: "2026-12-29T07:01:00Z".into(),
                usage: None,
                stop_reason: None,
            },
            Message {
                id: "n1".into(),
                role: Role::User,
                content: vec![ContentBlock::Text(TextBlock {
                    text: "[Scheduled wake-up: Morning check-in (sched-1)]\nCheck active issues and PRs.".into(),
                })],
                created_at: "2026-12-29T07:01:05Z".into(),
                usage: None,
                stop_reason: None,
            },
            Message {
                id: "n2".into(),
                role: Role::User,
                content: vec![ContentBlock::Text(TextBlock {
                    text: "[Bot Inbox Digest: 2 items]\n1. [INFO][session_finished] Session finished: ti-agent#84 (id: a, at: 2026-12-29)\n2. [INFO][app_started] Ti Agent started (v0.2.0) (id: b, at: 2026-12-29)".into(),
                })],
                created_at: "2026-12-29T07:01:06Z".into(),
                usage: None,
                stop_reason: None,
            },
        ];
        state
    }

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
        assert!(all_text.contains("> Please check"));
        assert!(all_text.contains("Follow up"));
    }

    #[test]
    fn renders_agy_alignment_dividers_activity_and_notifications() {
        let backend = TestBackend::new(80, 32);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let state = make_sample_state(false);

        terminal.draw(|f| render(f, &state)).expect("render frame");
        let rows = buffer_rows(&terminal);

        // Print the frame so `cargo test -- --nocapture` displays the exact character grid.
        println!("\n=== SAMPLE RENDERED FRAME (80x32, collapsed) ===");
        for (idx, row) in rows.iter().enumerate() {
            println!("{idx:02}| {row}");
        }
        println!("=== END FRAME ===\n");

        // Header sits on row 0, header hairline on row 1, chat starts at row 2 (1-col left pad).
        let chat_rows = &rows[2..rows.len() - 4];

        // First message has NO preceding hairline divider.
        assert!(chat_rows[0].starts_with(" > Restyle the session view"));
        // 1 blank line after user message before activity block.
        assert_eq!(chat_rows[1], "");

        // Tight activity block: 0 blank lines between thinking and tool calls.
        assert!(chat_rows[2].starts_with(" ○ Thought (Evaluating"));
        assert!(chat_rows[3].starts_with(" ● Edited crates/tui/src/ui.rs"));
        assert!(chat_rows[4].starts_with(" ● Ran cargo test -p ti-tui"));
        assert!(chat_rows[5].starts_with(" ● Read crates/tui/src/markdown.rs"));

        // Verify dot status colors (green = success, red = error, yellow = running).
        let buf = terminal.backend().buffer();
        assert_eq!(buf[(1, 5)].fg, ACCENT_GREEN); // tc1 succeeded
        assert_eq!(buf[(1, 6)].fg, ACCENT_RED); // tc2 errored
        assert_eq!(buf[(1, 7)].fg, ACCENT_YELLOW); // tc3 running / no result

        // 1 blank line between activity block and assistant prose.
        assert_eq!(chat_rows[6], "");

        // Assistant markdown paragraph and nested bullets aligned at col 2 inside padded_chat
        // (screen col 3 = 1 pad + 2 gutter).
        assert!(chat_rows[7].starts_with("   Updated ui.rs and markdown.rs:"));
        assert_eq!(chat_rows[8], "");
        assert!(chat_rows[9].starts_with("   • Alignment: col 2 gutter"));
        assert!(chat_rows[10].starts_with("     • Nested bullet stays aligned"));
        assert!(chat_rows[11].starts_with("   • Spacing: tight activity rows"));

        // Hairline divider before second user message with 1 blank line above & below.
        assert_eq!(chat_rows[12], "");
        assert!(chat_rows[13].starts_with(" ────────────"));
        assert_eq!(chat_rows[14], "");
        assert!(chat_rows[15].starts_with(" > Check the inbox notifications too."));

        // 1 blank line before notification rows, 0 blank lines between them.
        assert_eq!(chat_rows[16], "");
        assert!(chat_rows[17].starts_with(" ○ Schedule Morning check-in"));
        assert!(chat_rows[18].starts_with(" ◇ Inbox 2 items: ti-agent#84 (+1 more)"));
    }

    #[test]
    fn expand_toggle_reveals_full_thinking_tool_and_notification_details() {
        let backend = TestBackend::new(80, 40);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let state = make_sample_state(true);

        terminal.draw(|f| render(f, &state)).expect("render frame");
        let rows = buffer_rows(&terminal);
        let joined = rows.join("\n");

        // Expanded thinking reveals full second line.
        assert!(joined.contains("Second detail line for expanded view"));
        // Expanded tool call reveals result status and output.
        assert!(joined.contains("└ edit_file ok"));
        assert!(joined.contains("Updated ui.rs"));
        assert!(joined.contains("└ run_command error"));
        assert!(joined.contains("test result: ok"));
        // Expanded notification reveals parsed items without duplicating the raw body,
        // and reveals full body for notifications without parsed items (e.g. ScheduledWakeup).
        assert!(joined.contains("Check active issues and PRs."));
        assert!(joined.contains("session_finished"));
        assert!(joined.contains("app_started"));
        assert!(joined.contains("Ti Agent v0.2.0"));
        assert!(
            !joined.contains("1. [INFO][session_finished]"),
            "expanded Bot Inbox should not duplicate raw numbered body alongside parsed items"
        );
    }

    #[test]
    fn running_tool_call_with_same_name_and_new_id_stays_running() {
        let backend = TestBackend::new(80, 16);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_view = ViewKind::MaintainerSession;
        state.show_thinking = true;
        state.messages = vec![
            Message {
                id: "a1".into(),
                role: Role::Assistant,
                content: vec![
                    ContentBlock::ToolCall(ToolCall {
                        id: "tc_done".into(),
                        name: "run_command".into(),
                        arguments: serde_json::json!({"command": "echo first"}),
                    }),
                    ContentBlock::ToolCall(ToolCall {
                        id: "tc_running".into(),
                        name: "run_command".into(),
                        arguments: serde_json::json!({"command": "echo second"}),
                    }),
                ],
                created_at: "2026-12-29T07:00:00Z".into(),
                usage: None,
                stop_reason: None,
            },
            Message {
                id: "t1".into(),
                role: Role::Tool,
                content: vec![ContentBlock::ToolResult(ToolResult {
                    tool_call_id: "tc_done".into(),
                    tool_name: "run_command".into(),
                    content: vec![ContentBlock::Text(TextBlock {
                        text: "first output".into(),
                    })],
                    is_error: false,
                })],
                created_at: "2026-12-29T07:00:01Z".into(),
                usage: None,
                stop_reason: None,
            },
        ];

        terminal.draw(|f| render(f, &state)).expect("render frame");
        let rows = buffer_rows(&terminal);
        let buf = terminal.backend().buffer();

        let first_idx = rows
            .iter()
            .position(|r| r.contains("echo first"))
            .expect("first tool call");
        let second_idx = rows
            .iter()
            .position(|r| r.contains("echo second"))
            .expect("second tool call");

        assert_eq!(buf[(1, first_idx as u16)].fg, ACCENT_GREEN);
        assert_eq!(buf[(1, second_idx as u16)].fg, ACCENT_YELLOW);
        assert_eq!(
            rows.iter().filter(|r| r.contains("first output")).count(),
            1,
            "second in-flight call must not inherit first call's expanded output"
        );
    }

    #[test]
    fn wrapped_markdown_prose_and_bullets_keep_indent_and_rule_clamps() {
        let backend = TestBackend::new(50, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_view = ViewKind::MaintainerSession;
        state.messages = vec![Message {
            id: "a1".into(),
            role: Role::Assistant,
            content: vec![ContentBlock::Text(TextBlock {
                text: "This is a long assistant paragraph that definitely wraps across multiple lines inside a fifty column terminal viewport.\n\n- A bullet item that is also long enough to wrap onto a second line cleanly\n  - A nested bullet item that wraps onto a continuation line as well\n\n---".into(),
            })],
            created_at: "2026-12-29T07:00:00Z".into(),
            usage: None,
            stop_reason: None,
        }];

        terminal.draw(|f| render(f, &state)).expect("render frame");
        let rows = buffer_rows(&terminal);
        let chat_rows = &rows[2..rows.len() - 4];

        // Non-empty prose lines start at screen col 3 (1 pad + 2 gutter).
        let para_lines: Vec<&String> = chat_rows
            .iter()
            .take_while(|r| !r.is_empty())
            .collect();
        assert!(para_lines.len() >= 2, "paragraph should wrap: {para_lines:?}");
        for line in para_lines {
            assert!(
                line.starts_with("   ") && !line.starts_with("    "),
                "paragraph line must stay aligned at col 2 (screen col 3): {line:?}"
            );
        }

        // Level-1 bullet starts with "   • " and its wrapped continuation starts with "     " (col 4).
        let b1_idx = chat_rows
            .iter()
            .position(|r| r.contains("• A bullet item"))
            .expect("level 1 bullet");
        assert!(chat_rows[b1_idx].starts_with("   • "));
        assert!(
            chat_rows[b1_idx + 1].starts_with("     "),
            "level 1 bullet continuation should align under text: {:?}",
            chat_rows[b1_idx + 1]
        );

        // Level-2 nested bullet starts with "     • " and its continuation starts with "       " (col 6).
        let b2_idx = chat_rows
            .iter()
            .position(|r| r.contains("• A nested bullet"))
            .expect("level 2 bullet");
        assert!(chat_rows[b2_idx].starts_with("     • "));
        assert!(
            chat_rows[b2_idx + 1].starts_with("       "),
            "level 2 bullet continuation should align under text: {:?}",
            chat_rows[b2_idx + 1]
        );

        // Horizontal rule fits on a single line (no wrap).
        let rule_rows: Vec<&String> = chat_rows.iter().filter(|r| r.contains('─')).collect();
        assert_eq!(rule_rows.len(), 1, "rule should not wrap: {rule_rows:?}");
    }

    #[test]
    fn narrow_markdown_table_task_lists_and_code_blocks_at_72x24() {
        let backend = TestBackend::new(72, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_view = ViewKind::MaintainerSession;
        state.connection = ConnectionState::Connected;
        state.messages = vec![Message {
            id: "a1".into(),
            role: Role::Assistant,
            content: vec![ContentBlock::Text(TextBlock {
                text: "- [x] Done item\n- [ ] Pending item\n\n| Column Alpha | Column Beta | Description of narrow layout |\n| --- | --- | --- |\n| Table | Works | Wraps cleanly inside seventy two cols |\n\n```rust\nlet x = some_very_long_function_call(alpha_value, beta_value, gamma_value, delta_value);\n```".into(),
            })],
            created_at: "2026-12-29T07:00:00Z".into(),
            usage: None,
            stop_reason: None,
        }];

        terminal.draw(|f| render(f, &state)).expect("render frame");
        let rows = buffer_rows(&terminal);
        let joined = rows.join("\n");

        assert!(joined.contains("✓ Done item"), "{joined}");
        assert!(joined.contains("○ Pending item"), "{joined}");
        assert!(!joined.contains("• ✓") && !joined.contains("• ○"), "{joined}");

        let guttered_code_rows: Vec<&String> =
            rows.iter().filter(|r| r.starts_with("   │ ")).collect();
        assert!(
            guttered_code_rows.len() >= 2,
            "wrapped code lines should keep │ gutter: {guttered_code_rows:?}"
        );
        for row in &rows {
            assert!(row.chars().count() <= 72, "row overflowed 72 cols: {row:?}");
        }
    }

    #[test]
    fn status_bar_adapts_to_width_tiers() {
        for (width, height, expected, forbidden) in [
            (120, 36, "t thinking · j/k scroll · ? help · : cmd · q quit", "t think ·"),
            (72, 24, "g spaces · m maint · s sess · i issues · t think · ? help · q quit", "j/k scroll"),
            (60, 20, "g/m/s/i nav · t think · ? help · q quit", "g spaces"),
        ] {
            let backend = TestBackend::new(width, height);
            let mut terminal = Terminal::new(backend).expect("terminal");
            let mut state = AppState::new("http://127.0.0.1:7420".into());
            state.active_view = ViewKind::MaintainerSession;
            state.connection = ConnectionState::Connected;

            terminal.draw(|f| render(f, &state)).expect("render frame");
            let rows = buffer_rows(&terminal);
            let status_row = rows.last().expect("status row");
            assert!(
                status_row.contains(expected),
                "width {width}: expected {expected:?} in {status_row:?}"
            );
            assert!(
                !status_row.contains(forbidden),
                "width {width}: did not expect {forbidden:?} in {status_row:?}"
            );
        }
    }

    #[test]
    fn narrow_sessions_list_truncates_title_and_preserves_metadata() {
        let backend = TestBackend::new(72, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.connection = ConnectionState::Connected;
        state.active_view = ViewKind::SessionsList;
        state.active_space_id = Some("space-1".into());
        state.space_cache.insert(
            "space-1".into(),
            crate::state::CachedSpace {
                sessions: vec![horsie_api::sessions::Session::new(
                    "abcdef1234567890".into(),
                    "space-1".into(),
                    None,
                    None,
                    "A very long session title describing the entire narrow viewport audit and table clamping work".into(),
                    "2026-12-29T07:00:00Z".into(),
                    "2026-12-29T07:00:00Z".into(),
                    "demo".into(),
                    "demo".into(),
                    horsie_api::common::AgentTarget::Native(
                        horsie_api::common::NativeAgentTarget::new("demo".into(), "demo".into()),
                    ),
                    None,
                    24,
                    None,
                    true,
                    None,
                    None,
                    None,
                )],
                ..Default::default()
            },
        );

        terminal.draw(|f| render(f, &state)).expect("render frame");
        let rows = buffer_rows(&terminal);
        let session_row = &rows[2];
        assert!(
            session_row.contains("…"),
            "long title should truncate with ellipsis: {session_row:?}"
        );
        assert!(
            session_row.ends_with("24 msgs · abcdef12"),
            "right-side metadata must stay visible: {session_row:?}"
        );
        assert!(session_row.chars().count() <= 72);
    }

    #[test]
    fn offline_and_reconnecting_banners_render_below_header() {
        let backend = TestBackend::new(72, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_view = ViewKind::MaintainerSession;
        state.connection = ConnectionState::Reconnecting {
            attempt: 2,
            reason: "connection refused".into(),
        };

        terminal.draw(|f| render(f, &state)).expect("render frame");
        let rows = buffer_rows(&terminal);
        assert!(
            rows[2].contains("Reconnecting (#2): connection refused"),
            "reconnecting banner expected on row 2: {rows:?}"
        );
        assert_eq!(terminal.backend().buffer()[(1, 2)].fg, ACCENT_YELLOW);

        state.connection = ConnectionState::Disconnected {
            reason: "server closed".into(),
        };
        terminal.draw(|f| render(f, &state)).expect("render frame");
        let rows = buffer_rows(&terminal);
        assert!(
            rows[2].contains("Disconnected: server closed · r retry"),
            "disconnected banner expected on row 2: {rows:?}"
        );
        assert_eq!(terminal.backend().buffer()[(1, 2)].fg, ACCENT_RED);
    }

    #[test]
    fn empty_spaces_list_shows_error_and_retry_hint() {
        let backend = TestBackend::new(72, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_view = ViewKind::SpacesList;
        state.connection = ConnectionState::Disconnected {
            reason: "connection refused".into(),
        };
        state.set_notice("Initial sync failed: could not connect to local server endpoint at 127.0.0.1:7420");

        terminal.draw(|f| render(f, &state)).expect("render frame");
        let rows = buffer_rows(&terminal);
        let joined = rows.join("\n");
        assert!(joined.contains("Unable to load spaces"), "{joined}");
        assert!(joined.contains("Initial sync failed:"), "{joined}");
        assert!(joined.contains("Press r to retry"), "{joined}");
    }

    #[test]
    fn ti_page_tool_calls_render_friendly_summaries() {
        let backend = TestBackend::new(120, 36);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_view = ViewKind::MaintainerSession;
        state.connection = ConnectionState::Connected;
        state.messages = vec![Message {
            id: "a1".into(),
            role: Role::Assistant,
            content: vec![
                ContentBlock::ToolCall(ToolCall {
                    id: "p1".into(),
                    name: "ti_page".into(),
                    arguments: serde_json::json!({"action": "publish", "title": "Audit Report"}),
                }),
                ContentBlock::ToolCall(ToolCall {
                    id: "p2".into(),
                    name: "ti_page".into(),
                    arguments: serde_json::json!({"action": "update", "title": "Audit Report"}),
                }),
                ContentBlock::ToolCall(ToolCall {
                    id: "p3".into(),
                    name: "ti_page".into(),
                    arguments: serde_json::json!({"action": "list"}),
                }),
                ContentBlock::ToolCall(ToolCall {
                    id: "p4".into(),
                    name: "ti_page".into(),
                    arguments: serde_json::json!({"action": "get"}),
                }),
            ],
            created_at: "2026-12-29T07:00:00Z".into(),
            usage: None,
            stop_reason: None,
        }];

        terminal.draw(|f| render(f, &state)).expect("render frame");
        let rows = buffer_rows(&terminal);
        let joined = rows.join("\n");

        assert!(joined.contains("● Published page \"Audit Report\""), "{joined}");
        assert!(joined.contains("● Updated page \"Audit Report\""), "{joined}");
        assert!(joined.contains("● Listed pages"), "{joined}");
        assert!(joined.contains("● Read page"), "{joined}");
        assert!(!joined.contains("Ti_page"), "{joined}");
    }

    #[test]
    fn renders_five_option_question_with_multiple_and_no_freeform() {
        let backend = TestBackend::new(80, 30);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_view = ViewKind::MaintainerSession;
        state.pending_question = Some(horsie_api::sessions::QuestionRequest {
            id: "q1".into(),
            session_id: "s1".into(),
            tool_call_id: "tc1".into(),
            prompt: "Choose target platforms".into(),
            options: (1..=5)
                .map(|i| horsie_api::sessions::QuestionOption {
                    id: format!("opt-{i}"),
                    label: format!("Choice {i}"),
                    description: None,
                })
                .collect(),
            allow_multiple: true,
            allow_freeform: false,
        });
        state.toggle_question_option("opt-2");

        terminal.draw(|f| render(f, &state)).expect("render frame");
        let joined = buffer_rows(&terminal).join("\n");

        for i in 1..=5 {
            assert!(
                joined.contains(&format!("[{i}] Choice {i}")),
                "missing option {i} in:\n{joined}"
            );
        }
        assert!(joined.contains("[✓] [2] Choice 2"));
        assert!(joined.contains("[ ] [1] Choice 1"));
        assert!(joined.contains("1-9 toggle · Enter submit · d decline"));
        assert!(!joined.contains("a freeform"));
    }

    #[test]
    fn renders_help_overlay_and_scrollback_and_draft_and_active_root() {
        let backend = TestBackend::new(80, 30);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_view = ViewKind::MaintainerSession;
        state.scroll_from_bottom = 12;
        state.set_input("unsent draft text".into());
        state.input_mode = InputMode::Normal;

        terminal.draw(|f| render(f, &state)).expect("render frame");
        let joined = buffer_rows(&terminal).join("\n");
        assert!(joined.contains("↑ 12 lines · G bottom"));
        assert!(joined.contains("[draft]"));
        assert!(joined.contains("unsent draft text"));

        state.input_mode = InputMode::Compose;
        terminal.draw(|f| render(f, &state)).expect("render frame");
        let compose_joined = buffer_rows(&terminal).join("\n");
        assert!(compose_joined.contains("Ctrl+J newline"));

        state.input_mode = InputMode::Normal;
        state.show_help = true;
        terminal.draw(|f| render(f, &state)).expect("render frame");
        let help_joined = buffer_rows(&terminal).join("\n");
        assert!(help_joined.contains("Help"));
        assert!(help_joined.contains("Navigation"));
        assert!(help_joined.contains("Approvals & Questions"));
        assert!(help_joined.contains("Press ? or Esc to close"));

        // Active root Ti marker in SpacesList
        state.show_help = false;
        state.active_view = ViewKind::SpacesList;
        state.spaces = vec![horsie_api::spaces::Space::new(
            "__ti_root__".into(),
            "Ti".into(),
            "2026-01-01T00:00:00Z".into(),
            None,
            None,
            false,
            vec![],
            "/tmp/ti".into(),
            Some(true),
            None,
        )];
        state.active_space_id = Some("__ti_root__".into());
        terminal.draw(|f| render(f, &state)).expect("render frame");
        let spaces_joined = buffer_rows(&terminal).join("\n");
        assert!(
            spaces_joined.contains("▸ ★ Ti"),
            "expected active root marker in:\n{spaces_joined}"
        );
    }

    #[test]
    fn cursor_position_uses_unicode_display_width() {
        let area = Rect::new(0, 0, 40, 4);
        // "你" (2) + "好" (2) + "a" (1) + "🚀" (2) = 7 display columns
        let text = "你好a🚀";
        let pos = cursor_position_for(area, text, text.chars().count(), 3);
        assert_eq!(pos, Position::new(3 + 7, 0));

        // Wrapping when a wide char doesn't fit at the end of a line
        let narrow = Rect::new(0, 0, 6, 4); // prefix 3 => inner_w = 3
        let pos_wrap = cursor_position_for(narrow, "你好", 2, 3);
        assert_eq!(pos_wrap, Position::new(3 + 2, 1));
    }

    #[test]
    fn renders_issue_detail_with_markdown_labels_and_comments() {
        let backend = TestBackend::new(80, 28);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.connection = ConnectionState::Connected;
        state.active_view = ViewKind::IssueDetail;
        state.active_issue_detail = Some(horsie_api::issues::IssueDetail::new(
            horsie_api::issues::Issue::new(
                "iss-91".into(),
                "s1".into(),
                91,
                "Issue detail & Pages viewer".into(),
                "## Plan\n\n- Render **markdown**\n- Show comments".into(),
                IssueStatus::InProgress,
                0,
                None,
                vec![],
                "2026-12-29T00:00:00Z".into(),
                "2026-12-29T00:00:00Z".into(),
                Some(vec![horsie_api::issues::IssueLabel::new(
                    "l1".into(),
                    "s1".into(),
                    "tui".into(),
                    "#5b6ee1".into(),
                    "".into(),
                    "2026-12-29T00:00:00Z".into(),
                )]),
            ),
            vec![horsie_api::issues::IssueComment::new(
                "c1".into(),
                "iss-91".into(),
                "user".into(),
                None,
                "Alex".into(),
                "Looks great, ship it!".into(),
                "2026-12-29T01:00:00Z".into(),
            )],
            vec![],
        ));

        terminal.draw(|f| render(f, &state)).expect("render frame");
        let joined = buffer_rows(&terminal).join("\n");
        assert!(joined.contains("#91"), "{joined}");
        assert!(joined.contains("Issue detail & Pages viewer"), "{joined}");
        assert!(joined.contains("[in progress]"), "{joined}");
        assert!(joined.contains("[tui]"), "{joined}");
        assert!(joined.contains("Plan"), "{joined}");
        assert!(joined.contains("Comments (1)"), "{joined}");
        assert!(joined.contains("Alex"), "{joined}");
        assert!(joined.contains("Looks great, ship it!"), "{joined}");
    }

    #[test]
    fn renders_page_viewer_with_all_block_types_and_unavailable_fallback() {
        let backend = TestBackend::new(88, 32);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.connection = ConnectionState::Connected;
        state.active_view = ViewKind::PageViewer;

        // 404 fallback message
        state.pages_unavailable = true;
        terminal.draw(|f| render(f, &state)).expect("render frame");
        let unavail = buffer_rows(&terminal).join("\n");
        assert!(unavail.contains("Pages not available on this server"), "{unavail}");

        // Full page with markdown, callout, metrics, and choice blocks
        state.pages_unavailable = false;
        let page: horsie_api::pages::Page = serde_json::from_value(serde_json::json!({
            "id": "pg-1",
            "spaceId": "s1",
            "sessionId": "sess-1",
            "title": "Audit Summary",
            "summary": "",
            "status": "Open",
            "version": 1,
            "sections": [
                {
                    "id": "sec-1",
                    "title": "Decisions",
                    "blocks": [
                        { "type": "Markdown", "value": { "id": "b1", "content": "Review the **proposal** below." } },
                        { "type": "Callout", "value": { "id": "b2", "tone": "Warning", "title": "Note", "content": "Verify server routes." } },
                        { "type": "Metrics", "value": { "id": "b3", "items": [{ "label": "Coverage", "value": "95%" }] } },
                        {
                            "type": "Choice",
                            "value": {
                                "id": "b4",
                                "title": "Ship mode",
                                "kind": "Single",
                                "options": [
                                    { "id": "opt-1", "label": "PR first", "default": true },
                                    { "id": "opt-2", "label": "Hotfix", "default": false }
                                ],
                                "allowNote": true,
                                "required": true
                            }
                        }
                    ]
                }
            ],
            "responses": [],
            "createdAt": "2026-12-29T00:00:00Z",
            "updatedAt": "2026-12-29T00:00:00Z"
        }))
        .expect("page");
        state.apply_active_page(page);

        terminal.draw(|f| render(f, &state)).expect("render frame");
        let joined = buffer_rows(&terminal).join("\n");
        assert!(joined.contains("Audit Summary"), "{joined}");
        assert!(joined.contains("[OPEN]"), "{joined}");
        assert!(joined.contains("1/1"), "{joined}");
        assert!(joined.contains("Decisions"), "{joined}");
        assert!(joined.contains("Verify server routes."), "{joined}");
        assert!(joined.contains("Coverage: 95%"), "{joined}");
        assert!(joined.contains("Ship mode"), "{joined}");
        assert!(joined.contains("[Default]"), "{joined}");
        assert!(joined.contains("PR first"), "{joined}");
    }

    #[test]
    fn help_overlay_fits_cleanly_at_72x24_and_80x24() {
        for (w, h) in [(72, 24), (80, 24)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).expect("terminal");
            let mut state = AppState::new("http://127.0.0.1:7420".into());
            state.show_help = true;

            terminal.draw(|f| render(f, &state)).expect("render frame");
            let joined = buffer_rows(&terminal).join("\n");
            assert!(
                joined.contains(":pages"),
                "{w}x{h} help overlay missing :pages:\n{joined}"
            );
            assert!(
                joined.contains("Press ? or Esc to close"),
                "{w}x{h} help overlay clipped footer:\n{joined}"
            );
        }
    }
}

#[cfg(test)]
mod inbox_ui_tests {
    use super::*;
    use horsie_api::user_inbox::UserInboxItem;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn item(id: &str, urgency: &str, status: &str) -> UserInboxItem {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "spaceId": "s1",
            "spaceName": "TiAgent",
            "sessionId": "sess-1",
            "title": format!("Approve deploy {id}"),
            "summary": "Prod deploy is ready.\nNeeds your OK.",
            "kind": "Approval",
            "urgency": urgency,
            "status": status,
            "createdAt": "2026-12-30T10:00:00Z",
            "updatedAt": "2026-12-30T10:00:00Z",
        }))
        .expect("item json")
    }

    fn render_text(state: &AppState, w: u16, h: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("terminal");
        terminal.draw(|f| render(f, state)).expect("draw");
        let buf = terminal.backend().buffer().clone();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_inbox_list_badge_and_actions() {
        let mut state = AppState::new("http://127.0.0.1:7421".into());
        state.apply_user_inbox(vec![item("1", "Urgent", "Open"), item("2", "Low", "Open")], 2);

        // Header badge visible from other views.
        state.active_view = ViewKind::SpacesList;
        let text = render_text(&state, 100, 24);
        assert!(text.contains("2 for you [b]"), "{text}");

        state.active_view = ViewKind::Inbox;
        let text = render_text(&state, 100, 24);
        assert!(text.contains("/  Inbox"), "{text}");
        assert!(text.contains("approval"), "{text}");
        assert!(text.contains("Approve deploy 1"), "{text}");
        assert!(text.contains("Needs your OK."), "selected item shows full summary: {text}");
        assert!(text.contains("d done"), "{text}");
        assert!(!text.contains("for you [b]"), "badge hidden inside inbox: {text}");
    }

    #[test]
    fn renders_inbox_zero_and_note_prompt() {
        let mut state = AppState::new("http://127.0.0.1:7421".into());
        state.active_view = ViewKind::Inbox;
        let text = render_text(&state, 80, 20);
        assert!(text.contains("Inbox zero"), "{text}");

        state.apply_user_inbox(vec![item("1", "Normal", "Open")], 1);
        state.input_mode = InputMode::InboxNotePrompt;
        state.set_input("shipped".into());
        let text = render_text(&state, 80, 20);
        assert!(text.contains("Resolution note: shipped"), "{text}");
    }
}
