use chrono::{DateTime, Datelike, Local, Timelike, Utc};
use horsie_core::{
    ContentBlock, FileAttachment, ImageAttachment, Message, QuestionOption, QuestionRequest, Role,
    ToolCall,
};
use std::collections::HashMap;

/// Format a message timestamp in the local timezone using a compact relative-to-today format:
/// - Same local calendar day as `now`: `HH:MM` (e.g. `14:32`)
/// - Earlier in the same local year: `MMM D HH:MM` (e.g. `Dec 18 14:32`, `Jan 5 09:07`)
/// - Prior (or different) year: `YYYY-MM-DD HH:MM` (e.g. `2025-12-18 14:32`)
pub fn format_message_local_timestamp(ts: DateTime<Local>, now: DateTime<Local>) -> String {
    if ts.date_naive() == now.date_naive() {
        format!("{:02}:{:02}", ts.hour(), ts.minute())
    } else if ts.year() == now.year() {
        format!(
            "{} {} {:02}:{:02}",
            ts.format("%b"),
            ts.day(),
            ts.hour(),
            ts.minute()
        )
    } else {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            ts.year(),
            ts.month(),
            ts.day(),
            ts.hour(),
            ts.minute()
        )
    }
}

#[derive(Debug, Clone)]
pub struct GroupedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub output: Option<String>,
    pub is_error: bool,
    pub running: bool,
}

#[derive(Debug, Clone)]
pub enum ActivityEntry {
    Thought { id: String, text: String },
    ToolCall(GroupedToolCall),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskUserStatus {
    Pending,
    Answered(String),
    Declined,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventNotificationKind {
    ScheduledWakeup,
    BotInboxDigest,
    BotInboxUrgent,
    BotInboxOther,
}

impl EventNotificationKind {
    pub fn is_bot_inbox(&self) -> bool {
        matches!(
            self,
            Self::BotInboxDigest | Self::BotInboxUrgent | Self::BotInboxOther
        )
    }
}

/// Result of computing a collapsible preview for a notification body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationPreview {
    /// Text to display when collapsed (or the full trimmed body when `is_truncated == false`).
    pub text: String,
    /// `true` when the body exceeded the preview thresholds and should show an expand/collapse toggle.
    pub is_truncated: bool,
    /// Number of remaining lines omitted from the preview (0 when not truncated or single-line).
    pub hidden_lines: usize,
}

fn truncate_line_to_chars(line: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let char_count = line.chars().count();
    if char_count <= max_chars {
        return line.trim_end().to_string();
    }
    let slice: String = line.chars().take(max_chars).collect();
    // Prefer breaking on whitespace near the end so we don't chop a word in half.
    let min_word_break = max_chars.saturating_mul(3) / 4;
    if let Some((byte_idx, _)) = slice.rmatch_indices(char::is_whitespace).next() {
        let prefix = &slice[..byte_idx];
        if prefix.chars().count() >= min_word_break {
            return prefix.trim_end().to_string();
        }
    }
    slice.trim_end().to_string()
}

/// Builds a clean collapsed preview for a Bot Inbox notification body.
///
/// Short bodies (`<= max_chars` characters and `<= max_lines` lines) are returned intact with
/// `is_truncated = false` so the UI renders them uncollapsed with no unnecessary toggle.
pub fn build_notification_preview(
    body: &str,
    max_chars: usize,
    max_lines: usize,
) -> NotificationPreview {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return NotificationPreview {
            text: String::new(),
            is_truncated: false,
            hidden_lines: 0,
        };
    }

    let lines: Vec<&str> = trimmed.lines().collect();
    let total_lines = lines.len();
    let total_chars = trimmed.chars().count();

    if total_lines <= max_lines && total_chars <= max_chars {
        return NotificationPreview {
            text: trimmed.to_string(),
            is_truncated: false,
            hidden_lines: 0,
        };
    }

    let mut kept: Vec<String> = Vec::new();
    let mut used_chars = 0usize;
    let mut truncated_mid_line = false;

    for line in lines.iter().take(max_lines) {
        let sep_cost = if kept.is_empty() { 0 } else { 1 };
        let line_chars = line.chars().count();
        if used_chars + sep_cost + line_chars <= max_chars {
            kept.push((*line).to_string());
            used_chars += sep_cost + line_chars;
        } else {
            let remaining = max_chars.saturating_sub(used_chars + sep_cost);
            if remaining > 0 {
                let partial = truncate_line_to_chars(line, remaining);
                if !partial.is_empty() {
                    kept.push(partial);
                    truncated_mid_line = true;
                }
            }
            break;
        }
    }

    // Drop trailing blank lines from the preview so the ellipsis sits cleanly.
    while kept.last().is_some_and(|l| l.trim().is_empty()) {
        kept.pop();
    }

    let shown_lines = kept.len();
    let hidden_lines = total_lines.saturating_sub(shown_lines);

    // Close any unclosed triple-backtick code fence so the preview renders cleanly as Markdown.
    let fence_count = kept
        .iter()
        .filter(|l| l.trim_start().starts_with("```"))
        .count();
    let has_unclosed_fence = fence_count % 2 == 1;

    let mut preview_text = kept.join("\n");
    if has_unclosed_fence {
        preview_text.push_str("\n```\n…");
    } else if truncated_mid_line {
        preview_text.push('…');
    } else if !preview_text.is_empty() {
        preview_text.push_str("\n…");
    }

    NotificationPreview {
        text: preview_text,
        is_truncated: true,
        hidden_lines,
    }
}

/// Messages with more than this many lines (trimmed) are considered long and collapsible.
pub const MESSAGE_COLLAPSE_MAX_LINES: usize = 12;
/// Messages with more than this many characters (trimmed) are considered long and collapsible.
pub const MESSAGE_COLLAPSE_MAX_CHARS: usize = 600;
/// Maximum lines shown in a collapsed long-message preview.
pub const MESSAGE_PREVIEW_MAX_LINES: usize = 6;
/// Maximum characters shown in a collapsed long-message preview.
pub const MESSAGE_PREVIEW_MAX_CHARS: usize = 400;

/// Returns `true` when `text` exceeds the long-message collapse thresholds
/// (`> MESSAGE_COLLAPSE_MAX_LINES` lines OR `> MESSAGE_COLLAPSE_MAX_CHARS` characters, trimmed).
pub fn is_long_message(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    trimmed.lines().count() > MESSAGE_COLLAPSE_MAX_LINES
        || trimmed.chars().count() > MESSAGE_COLLAPSE_MAX_CHARS
}

/// Builds a clean collapsed Markdown preview for a long message, balancing any unclosed
/// triple-backtick code fences. Returns `None` for short messages.
pub fn build_message_preview(text: &str) -> Option<String> {
    if !is_long_message(text) {
        return None;
    }
    let preview = build_notification_preview(
        text,
        MESSAGE_PREVIEW_MAX_CHARS,
        MESSAGE_PREVIEW_MAX_LINES,
    );
    preview.is_truncated.then_some(preview.text)
}

/// Issue descriptions with more than this many lines (trimmed) are considered long and collapsible.
pub const ISSUE_DESCRIPTION_COLLAPSE_MAX_LINES: usize = 15;
/// Issue descriptions with more than this many characters (trimmed) are considered long and collapsible.
pub const ISSUE_DESCRIPTION_COLLAPSE_MAX_CHARS: usize = 800;
/// Maximum lines shown in a collapsed long issue description preview.
pub const ISSUE_DESCRIPTION_PREVIEW_MAX_LINES: usize = 8;
/// Maximum characters shown in a collapsed long issue description preview.
pub const ISSUE_DESCRIPTION_PREVIEW_MAX_CHARS: usize = 500;

/// Returns `true` when an issue description exceeds the collapse thresholds
/// (`> ISSUE_DESCRIPTION_COLLAPSE_MAX_LINES` lines OR `> ISSUE_DESCRIPTION_COLLAPSE_MAX_CHARS` chars, trimmed).
pub fn is_long_issue_description(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    trimmed.lines().count() > ISSUE_DESCRIPTION_COLLAPSE_MAX_LINES
        || trimmed.chars().count() > ISSUE_DESCRIPTION_COLLAPSE_MAX_CHARS
}

/// Builds a clean collapsed Markdown preview for a long issue description, balancing any unclosed
/// triple-backtick code fences. Returns `None` for short descriptions.
pub fn build_issue_description_preview(text: &str) -> Option<String> {
    if !is_long_issue_description(text) {
        return None;
    }
    let preview = build_notification_preview(
        text,
        ISSUE_DESCRIPTION_PREVIEW_MAX_CHARS,
        ISSUE_DESCRIPTION_PREVIEW_MAX_LINES,
    );
    preview.is_truncated.then_some(preview.text)
}

/// Collapses arbitrary multi-line text into a compact single-line preview suitable for
/// horizontally-truncated rows (e.g. chronological linked mentions).
pub fn build_single_line_preview(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Returns whether a message should render expanded by default when no manual override exists.
///
/// - Short messages are always expanded.
/// - The latest assistant message and any currently streaming reply are expanded by default.
/// - Long user messages and older long assistant messages are collapsed by default.
pub fn is_message_expanded_by_default(
    is_long: bool,
    is_latest_assistant: bool,
    is_streaming: bool,
) -> bool {
    !is_long || is_latest_assistant || is_streaming
}

/// Resolves whether a message should currently render expanded, combining default rules with
/// any manual per-message override in `overrides`.
///
/// Short messages always return `true` regardless of overrides.
pub fn resolve_message_expanded(
    message_id: &str,
    is_long: bool,
    is_latest_assistant: bool,
    is_streaming: bool,
    overrides: &HashMap<String, bool>,
) -> bool {
    if !is_long {
        return true;
    }
    if let Some(&override_expanded) = overrides.get(message_id) {
        override_expanded
    } else {
        is_message_expanded_by_default(is_long, is_latest_assistant, is_streaming)
    }
}

/// Records a manual toggle for `message_id` based on its current resolved state and returns the
/// new expanded state.
pub fn toggle_message_collapse_override(
    overrides: &mut HashMap<String, bool>,
    message_id: String,
    currently_expanded: bool,
) -> bool {
    let next = !currently_expanded;
    overrides.insert(message_id, next);
    next
}

/// Compact 1-line summary row extracted from a numbered Bot Inbox notification entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotInboxSummaryItem {
    /// Uppercase severity label (e.g. `"URGENT"`, `"WARNING"`, `"INFO"`, `"LOW"`).
    pub severity: String,
    /// Event type identifier (e.g. `"session_finished"`, `"issue_moved"`, `"schedule_fired"`).
    pub event_type: String,
    /// Concise, human-readable context extracted from the item title.
    pub key_param: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEventNotification {
    pub kind: EventNotificationKind,
    pub title: String,
    pub body: String,
    /// Structured 1-line summary rows for Bot Inbox notifications (empty for scheduled wake-ups
    /// or unstructured Bot Inbox alerts).
    pub bot_inbox_items: Vec<BotInboxSummaryItem>,
}

fn strip_trailing_id_at_metadata(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.ends_with(')') {
        if let Some((prefix, meta)) = trimmed.rsplit_once(" (id: ") {
            if meta.contains(", at: ") {
                return prefix.trim();
            }
        }
    }
    trimmed
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let prefix_len = prefix.len();
    if s.len() >= prefix_len
        && s.is_char_boundary(prefix_len)
        && s[..prefix_len].eq_ignore_ascii_case(prefix)
    {
        Some(&s[prefix_len..])
    } else {
        None
    }
}

fn extract_issue_number_and_rest(clean: &str) -> Option<(&str, &str)> {
    let after_issue = strip_prefix_ignore_ascii_case(clean, "Issue #")?;
    let digits_len = after_issue
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digits_len == 0 {
        return None;
    }
    Some((&after_issue[..digits_len], &after_issue[digits_len..]))
}

fn extract_bot_inbox_key_param(event_type: &str, clean_title: &str) -> Option<String> {
    let clean = clean_title.trim();
    if clean.is_empty() {
        return None;
    }

    let extracted = match event_type.to_ascii_lowercase().as_str() {
        "session_finished" => strip_prefix_ignore_ascii_case(clean, "Session finished:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        "session_created" => strip_prefix_ignore_ascii_case(clean, "Session created:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        "session_failed" => strip_prefix_ignore_ascii_case(clean, "Session failed:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        "session_interrupted" => strip_prefix_ignore_ascii_case(clean, "Session interrupted:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        "issue_created" | "issue_updated" | "issue_deleted" | "issue_reordered" => {
            extract_issue_number_and_rest(clean).and_then(|(num, rest)| {
                let (_, title_part) = rest.split_once(": ")?;
                let title_part = title_part.trim();
                if title_part.is_empty() {
                    Some(format!("#{num}"))
                } else {
                    Some(format!("#{num} {title_part}"))
                }
            })
        }
        "issue_moved" => extract_issue_number_and_rest(clean).and_then(|(num, rest)| {
            let after_moved = strip_prefix_ignore_ascii_case(rest, " moved to ")?;
            let (status_part, title_part) = after_moved.split_once(": ")?;
            let status_part = status_part.trim();
            let title_part = title_part.trim();
            if status_part.is_empty() {
                None
            } else if title_part.is_empty() {
                Some(format!("#{num} → {status_part}"))
            } else {
                Some(format!("#{num} → {status_part}: {title_part}"))
            }
        }),
        "schedule_fired" => strip_prefix_ignore_ascii_case(clean, "Schedule fired:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        "app_started" => strip_prefix_ignore_ascii_case(clean, "Horsie started (")
            .or_else(|| strip_prefix_ignore_ascii_case(clean, "Ti Agent started ("))
            .and_then(|s| s.strip_suffix(')'))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|ver| format!("Horsie {ver}")),
        "bot_resumed" => strip_prefix_ignore_ascii_case(clean, "Bot resumed:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    };

    Some(extracted.unwrap_or_else(|| clean.to_string()))
}

/// Parses numbered Bot Inbox notification lines of the form
/// `1. [SEVERITY][event_type] Title (id: ..., at: ...)` into structured 1-line summary items.
pub fn parse_bot_inbox_summary_items(body: &str) -> Vec<BotInboxSummaryItem> {
    let mut items = Vec::new();
    for line in body.lines() {
        // Item headers in `format_coalesced_wakeup` start at column 0; body lines are indented.
        if line.is_empty() || line.starts_with(char::is_whitespace) {
            continue;
        }
        let digits_len = line.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len == 0 {
            continue;
        }
        let Some(after_dot) = line[digits_len..].strip_prefix(". [") else {
            continue;
        };
        let Some((sev_raw, after_sev)) = after_dot.split_once("][") else {
            continue;
        };
        let Some((event_raw, after_event)) = after_sev.split_once(']') else {
            continue;
        };
        let severity = sev_raw.trim().to_uppercase();
        let event_type = event_raw.trim().to_string();
        if severity.is_empty() || event_type.is_empty() {
            continue;
        }
        let clean_title = strip_trailing_id_at_metadata(after_event);
        let key_param = extract_bot_inbox_key_param(&event_type, clean_title);
        items.push(BotInboxSummaryItem {
            severity,
            event_type,
            key_param,
        });
    }
    items
}

fn looks_like_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(i, &b)| match i {
        8 | 13 | 18 | 23 => b == b'-',
        _ => b.is_ascii_hexdigit(),
    })
}

/// Detects system/event notification user messages (scheduled wake-ups, Bot Inbox digests/alerts)
/// and extracts a concise human-readable title plus the full body below the header line.
///
/// Returns `None` for regular user messages (including ones starting with arbitrary `[...]`).
pub fn parse_event_notification(text: &str) -> Option<ParsedEventNotification> {
    let (first_line_raw, rest) = match text.split_once('\n') {
        Some((first, remainder)) => (first, remainder),
        None => (text, ""),
    };
    let first_line = first_line_raw.trim();
    if !first_line.starts_with('[') || !first_line.ends_with(']') {
        return None;
    }
    let bracket_inner = &first_line[1..first_line.len() - 1];
    let body = rest
        .trim_start_matches(['\r', '\n'])
        .trim_end()
        .to_string();

    if let Some(after_prefix) = bracket_inner.strip_prefix("Scheduled wake-up:") {
        let inner = after_prefix.trim();
        let title = if inner.is_empty() {
            "⏰ Scheduled wake-up".to_string()
        } else if let Some(stripped_end) = inner.strip_suffix(')') {
            if let Some((label_part, id_part)) = stripped_end.rsplit_once(" (") {
                let label = label_part.trim();
                let id_part = id_part.trim();
                if !label.is_empty()
                    && !id_part.is_empty()
                    && !id_part.chars().any(char::is_whitespace)
                {
                    format!("⏰ Scheduled wake-up: {label}")
                } else if looks_like_uuid(inner) {
                    "⏰ Scheduled wake-up".to_string()
                } else {
                    format!("⏰ Scheduled wake-up: {inner}")
                }
            } else if looks_like_uuid(inner) {
                "⏰ Scheduled wake-up".to_string()
            } else {
                format!("⏰ Scheduled wake-up: {inner}")
            }
        } else if looks_like_uuid(inner) {
            "⏰ Scheduled wake-up".to_string()
        } else {
            format!("⏰ Scheduled wake-up: {inner}")
        };
        return Some(ParsedEventNotification {
            kind: EventNotificationKind::ScheduledWakeup,
            title,
            body,
            bot_inbox_items: Vec::new(),
        });
    }

    if let Some(after_prefix) = bracket_inner.strip_prefix("Bot Inbox Digest:") {
        let detail = after_prefix.trim();
        let title = if detail.is_empty() {
            "📬 Bot Inbox Digest".to_string()
        } else {
            format!("📬 Bot Inbox Digest: {detail}")
        };
        let bot_inbox_items = parse_bot_inbox_summary_items(&body);
        return Some(ParsedEventNotification {
            kind: EventNotificationKind::BotInboxDigest,
            title,
            body,
            bot_inbox_items,
        });
    }

    if let Some(after_prefix) = bracket_inner.strip_prefix("Bot Inbox Urgent Wake-Up:") {
        let detail = after_prefix.trim();
        let title = if detail.is_empty() {
            "📬 Bot Inbox Urgent Wake-Up".to_string()
        } else {
            format!("📬 Bot Inbox Urgent Wake-Up: {detail}")
        };
        let bot_inbox_items = parse_bot_inbox_summary_items(&body);
        return Some(ParsedEventNotification {
            kind: EventNotificationKind::BotInboxUrgent,
            title,
            body,
            bot_inbox_items,
        });
    }

    if let Some(after_prefix) = bracket_inner.strip_prefix("Bot Inbox") {
        // Match other structured Bot Inbox headers like `[Bot Inbox: ...]` or `[Bot Inbox Alert: ...]`,
        // while avoiding false positives on bare `[Bot Inbox]`.
        if (after_prefix.starts_with(':') || after_prefix.starts_with(' '))
            && after_prefix.contains(':')
        {
            let bot_inbox_items = parse_bot_inbox_summary_items(&body);
            return Some(ParsedEventNotification {
                kind: EventNotificationKind::BotInboxOther,
                title: format!("📬 {}", bracket_inner.trim()),
                body,
                bot_inbox_items,
            });
        }
    }

    None
}

#[derive(Debug, Clone)]
pub enum TimelineItem {
    UserMessage {
        id: String,
        message_id: String,
        text: String,
        images: Vec<ImageAttachment>,
        files: Vec<FileAttachment>,
        pending: bool,
        created_at: DateTime<Utc>,
    },
    /// Chronologically ordered thoughts + tool calls (collapsed by default in the UI).
    ActivityGroup {
        id: String,
        entries: Vec<ActivityEntry>,
        in_progress: bool,
        live_status: Option<String>,
    },
    /// Standalone interactive `ask_user` prompt (never grouped into `ActivityGroup`).
    AskUser {
        id: String,
        prompt: String,
        options: Vec<QuestionOption>,
        allow_multiple: bool,
        allow_freeform: bool,
        status: AskUserStatus,
    },
    AssistantText {
        id: String,
        message_id: Option<String>,
        text: String,
        created_at: Option<DateTime<Utc>>,
    },
    Notice {
        id: String,
        text: String,
        is_error: bool,
    },
}

fn compact_preview(s: &str, max_chars: usize) -> String {
    let line = s
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut out: String = line.chars().take(max_chars).collect();
    if line.chars().count() > max_chars {
        out.push('…');
    }
    out
}

pub fn tool_call_brief(name: &str, arguments_json: &str) -> String {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(arguments_json) {
        if name == "bash" {
            if let Some(cmd) = val.get("command").and_then(|v| v.as_str()) {
                let is_bg = val
                    .get("background")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let text = if is_bg {
                    format!("[bg] {cmd}")
                } else {
                    cmd.to_string()
                };
                return compact_preview(&text, 72);
            }
        }
        if name == "bash_output" {
            return match val
                .get("job_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(id) => compact_preview(id, 72),
                None => "list jobs".to_string(),
            };
        }
        if name == "computer_control" {
            let action = val
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("action");
            let detail = match action {
                "focus_window" => val
                    .get("app_name")
                    .or_else(|| val.get("window_title"))
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .or_else(|| {
                        val.get("window_id")
                            .and_then(|v| v.as_u64())
                            .map(|id| format!("window #{id}"))
                    })
                    .or_else(|| {
                        val.get("pid")
                            .and_then(|v| v.as_i64())
                            .map(|p| format!("pid {p}"))
                    })
                    .unwrap_or_default(),
                "click" | "double_click" | "triple_click" | "right_click" | "move" => {
                    match (val.get("x").and_then(|v| v.as_f64()), val.get("y").and_then(|v| v.as_f64())) {
                        (Some(x), Some(y)) => format!("({:.0}, {:.0})", x, y),
                        _ => String::new(),
                    }
                }
                "drag" => match (
                    val.get("from_x").and_then(|v| v.as_f64()),
                    val.get("from_y").and_then(|v| v.as_f64()),
                    val.get("to_x").and_then(|v| v.as_f64()),
                    val.get("to_y").and_then(|v| v.as_f64()),
                ) {
                    (Some(fx), Some(fy), Some(tx), Some(ty)) => {
                        format!("({:.0},{:.0}) → ({:.0},{:.0})", fx, fy, tx, ty)
                    }
                    _ => String::new(),
                },
                "key_press" => {
                    let key = val.get("key").and_then(|v| v.as_str()).unwrap_or("");
                    let rep = val.get("repeat").and_then(|v| v.as_u64()).unwrap_or(1);
                    if rep > 1 {
                        format!("{key} ×{rep}")
                    } else {
                        key.to_string()
                    }
                }
                "type_text" | "paste_text" => val
                    .get("text")
                    .and_then(|v| v.as_str())
                    .map(|t| format!("\"{}\"", compact_preview(t, 40)))
                    .unwrap_or_default(),
                "wait" => val
                    .get("ms")
                    .and_then(|v| v.as_u64())
                    .map(|ms| format!("{ms}ms"))
                    .unwrap_or_default(),
                "batch" => val
                    .get("actions")
                    .and_then(|v| v.as_array())
                    .map(|arr| format!("{} steps", arr.len()))
                    .unwrap_or_default(),
                "inspect_ui" => val
                    .get("app_name")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .unwrap_or_default(),
                _ => String::new(),
            };
            let summary = if detail.is_empty() {
                action.to_string()
            } else {
                format!("{action} {detail}")
            };
            return compact_preview(&summary, 72);
        }
        if name == "schedule" {
            let action = val
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("schedule");
            let detail = match action {
                "create" => val
                    .get("label")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string)
                    .or_else(|| {
                        val.get("cron")
                            .and_then(|v| v.as_str())
                            .map(|c| format!("cron {c}"))
                    })
                    .or_else(|| {
                        val.get("interval_secs")
                            .and_then(|v| v.as_u64())
                            .map(|s| format!("every {s}s"))
                    })
                    .or_else(|| {
                        val.get("delay_secs")
                            .and_then(|v| v.as_u64())
                            .map(|s| format!("in {s}s"))
                    })
                    .or_else(|| {
                        val.get("run_at")
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string)
                    }),
                "cancel" | "pause" | "resume" => val
                    .get("schedule_id")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string),
                _ => None,
            };
            let text = match detail {
                Some(d) => format!("{action}: {d}"),
                None => action.to_string(),
            };
            return compact_preview(&text, 72);
        }
        if name == "subagent" {
            let action = val
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("spawn");
            let text = match action {
                "status" => match val.get("subagent_id").and_then(|v| v.as_str()) {
                    Some(id) if !id.trim().is_empty() => format!("status: {id}"),
                    _ => "status (all)".to_string(),
                },
                "cancel" => match val.get("subagent_id").and_then(|v| v.as_str()) {
                    Some(id) if !id.trim().is_empty() => format!("cancel: {id}"),
                    _ => "cancel".to_string(),
                },
                _ => val
                    .get("task")
                    .and_then(|v| v.as_str())
                    .unwrap_or(arguments_json)
                    .to_string(),
            };
            return compact_preview(&text, 72);
        }
        let key = if is_ask_user_tool_name(name) {
            Some("prompt")
        } else {
            match name {
                "bash_stop" => Some("job_id"),
                "read" | "write" | "edit" => Some("path"),
                _ => None,
            }
        };
        if let Some(k) = key {
            if let Some(s) = val.get(k).and_then(|v| v.as_str()) {
                return compact_preview(s, 72);
            }
        }
    }
    compact_preview(arguments_json, 72)
}

impl TimelineItem {
    pub fn activity_summary(
        entries: &[ActivityEntry],
        in_progress: bool,
        live_status: Option<&str>,
    ) -> String {
        let mut thought_count = 0usize;
        let mut tool_names: Vec<&str> = Vec::new();
        for e in entries {
            match e {
                ActivityEntry::Thought { .. } => thought_count += 1,
                ActivityEntry::ToolCall(tc) => tool_names.push(tc.name.as_str()),
            }
        }

        let mut parts = Vec::new();
        if thought_count > 0 {
            if thought_count == 1 {
                parts.push("1 thought".to_string());
            } else {
                parts.push(format!("{thought_count} thoughts"));
            }
        }
        if !tool_names.is_empty() {
            let label = if tool_names.len() == 1 {
                format!("1 tool call ({})", tool_names[0])
            } else {
                format!("{} tool calls", tool_names.len())
            };
            parts.push(label);
        }

        let base = if parts.is_empty() {
            "Activity".to_string()
        } else {
            parts.join(" · ")
        };

        if let Some(status) = live_status {
            format!("{base}  ·  ◌ {status}")
        } else if in_progress {
            format!("{base}  ·  ◌ running…")
        } else {
            base
        }
    }
}

fn parse_ask_user_args(
    args: &serde_json::Value,
) -> (String, Vec<QuestionOption>, bool, bool) {
    let prompt = args
        .get("prompt")
        .and_then(|v| v.as_str())
        .unwrap_or("Please provide input:")
        .to_string();

    let options: Vec<QuestionOption> = args
        .get("options")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let id = item.get("id")?.as_str()?.to_string();
                    let label = item.get("label")?.as_str()?.to_string();
                    let description = item
                        .get("description")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string);
                    Some(QuestionOption {
                        id,
                        label,
                        description,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let allow_multiple = args
        .get("allow_multiple")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let allow_freeform = args
        .get("allow_freeform")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    (prompt, options, allow_multiple, allow_freeform)
}

pub(crate) fn is_ask_user_tool_name(name: &str) -> bool {
    name == "ask_user"
        || name == "mcp__horsie__ask_user"
        || name == "mcp_horsie_ask_user"
        || name == "mcp__ti__ask_user"
        || name == "mcp_ti_ask_user"
        || name.ends_with("__ask_user")
}

fn format_ask_user_result(raw: &str, options: &[QuestionOption]) -> AskUserStatus {
    let trimmed = raw.trim();
    if trimmed.starts_with("User declined") || trimmed == "(declined)" {
        return AskUserStatus::Declined;
    }
    let body = trimmed.strip_prefix("User answered: ").unwrap_or(trimmed);
    if body.is_empty() || body == "(no response)" || body == "(declined)" {
        return AskUserStatus::Declined;
    }

    // Resolve option IDs back to human-friendly labels when possible.
    let resolved_parts: Vec<String> = body
        .split(" — ")
        .map(|segment| {
            let subparts: Vec<String> = segment
                .split(", ")
                .map(|token| {
                    options
                        .iter()
                        .find(|o| o.id == token)
                        .map(|o| o.label.clone())
                        .unwrap_or_else(|| token.to_string())
                })
                .collect();
            subparts.join(", ")
        })
        .collect();

    AskUserStatus::Answered(resolved_parts.join(" — "))
}

fn flush_activity_entries(
    items: &mut Vec<TimelineItem>,
    msg_id: &str,
    group_idx: &mut usize,
    entries: &mut Vec<ActivityEntry>,
    running_status: &mut Option<String>,
) {
    if entries.is_empty() {
        return;
    }
    let group_id = if *group_idx == 0 {
        format!("group-{msg_id}")
    } else {
        format!("group-{msg_id}-{}", *group_idx)
    };
    *group_idx += 1;
    let moved = std::mem::take(entries);
    let status = running_status.take();
    let any_running = status.is_some();
    if let Some(TimelineItem::ActivityGroup {
        entries: existing,
        in_progress,
        live_status,
        ..
    }) = items.last_mut()
    {
        existing.extend(moved);
        if any_running {
            *in_progress = true;
            *live_status = status;
        }
    } else {
        items.push(TimelineItem::ActivityGroup {
            id: group_id,
            entries: moved,
            in_progress: any_running,
            live_status: status,
        });
    }
}

fn flush_assistant_texts(
    items: &mut Vec<TimelineItem>,
    msg_id: &str,
    created_at: DateTime<Utc>,
    text_idx: &mut usize,
    msg_texts: &mut Vec<String>,
) {
    if msg_texts.is_empty() {
        return;
    }
    let id = if *text_idx == 0 {
        format!("text-{msg_id}")
    } else {
        format!("text-{msg_id}-{}", *text_idx)
    };
    *text_idx += 1;
    items.push(TimelineItem::AssistantText {
        id,
        message_id: Some(msg_id.to_string()),
        text: std::mem::take(msg_texts).join("\n"),
        created_at: Some(created_at),
    });
}

/// Converts raw provider-agnostic `Message` history + live streaming buffers + queued pending
/// messages into timeline items, preserving exact chronological order of thoughts and tool calls
/// inside each `ActivityGroup`, keeping `ask_user` calls ungrouped, and always placing pending
/// user messages at the very end.
pub fn build_timeline(
    messages: &[Message],
    live_thinking: &str,
    live_text: &str,
    live_running_tool: Option<&ToolCall>,
    pending_question: Option<&QuestionRequest>,
    notices: &[(String, bool)],
    pending_messages: &[Message],
) -> Vec<TimelineItem> {
    let mut tool_results: HashMap<&str, (String, bool)> = HashMap::new();
    for msg in messages {
        if msg.role == Role::Tool {
            for block in &msg.content {
                if let ContentBlock::ToolResult(res) = block {
                    tool_results.insert(
                        res.tool_call_id.as_str(),
                        (res.text_summary(), res.is_error),
                    );
                }
            }
        }
    }

    let mut items: Vec<TimelineItem> = Vec::new();
    let mut rendered_pending_question = false;

    for msg in messages {
        match msg.role {
            Role::System | Role::Tool => {}
            Role::User => {
                let mut text_parts = Vec::new();
                let mut images = Vec::new();
                let mut files = Vec::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text } => text_parts.push(text.as_str()),
                        ContentBlock::Image(img) => images.push(img.clone()),
                        ContentBlock::File(file) => files.push(file.clone()),
                        _ => {}
                    }
                }
                items.push(TimelineItem::UserMessage {
                    id: format!("user-{}", msg.id),
                    message_id: msg.id.clone(),
                    text: text_parts.join("\n"),
                    images,
                    files,
                    pending: false,
                    created_at: msg.created_at,
                });
            }
            Role::Assistant => {
                let mut msg_entries = Vec::new();
                let mut msg_texts = Vec::new();
                let mut thought_idx = 0usize;
                let mut group_idx = 0usize;
                let mut text_idx = 0usize;
                let mut running_status: Option<String> = None;

                // Preserve exact block order as emitted by the model: any assistant text
                // acts as a boundary so thoughts/tool calls after it form a new ActivityGroup
                // below the message rather than being hoisted above it.
                for block in &msg.content {
                    match block {
                        ContentBlock::Thinking { text, .. } => {
                            if !text.trim().is_empty() {
                                flush_assistant_texts(
                                    &mut items,
                                    &msg.id,
                                    msg.created_at,
                                    &mut text_idx,
                                    &mut msg_texts,
                                );
                                msg_entries.push(ActivityEntry::Thought {
                                    id: format!("{}-th-{}", msg.id, thought_idx),
                                    text: text.clone(),
                                });
                                thought_idx += 1;
                            }
                        }
                        ContentBlock::ToolCall(tc) if is_ask_user_tool_name(&tc.name) => {
                            // Never group `ask_user` inside ActivityGroup: flush any preceding
                            // entries/text first, then emit a standalone AskUser timeline item.
                            flush_activity_entries(
                                &mut items,
                                &msg.id,
                                &mut group_idx,
                                &mut msg_entries,
                                &mut running_status,
                            );
                            flush_assistant_texts(
                                &mut items,
                                &msg.id,
                                msg.created_at,
                                &mut text_idx,
                                &mut msg_texts,
                            );

                            let (mut prompt, mut options, mut allow_multiple, mut allow_freeform) =
                                parse_ask_user_args(&tc.arguments);
                            if let Some(pq) = pending_question.filter(|q| q.tool_call_id == tc.id) {
                                prompt = pq.prompt.clone();
                                options = pq.options.clone();
                                allow_multiple = pq.allow_multiple;
                                allow_freeform = pq.allow_freeform;
                                rendered_pending_question = true;
                            }

                            let status = match tool_results.get(tc.id.as_str()) {
                                Some((out, _)) => format_ask_user_result(out, &options),
                                None => {
                                    let is_pending = pending_question
                                        .map(|q| q.tool_call_id == tc.id)
                                        .unwrap_or(false)
                                        || live_running_tool
                                            .map(|rt| rt.id == tc.id)
                                            .unwrap_or(false);
                                    if is_pending {
                                        AskUserStatus::Pending
                                    } else {
                                        AskUserStatus::Declined
                                    }
                                }
                            };

                            items.push(TimelineItem::AskUser {
                                id: format!("ask-{}", tc.id),
                                prompt,
                                options,
                                allow_multiple,
                                allow_freeform,
                                status,
                            });
                        }
                        ContentBlock::ToolCall(tc) => {
                            flush_assistant_texts(
                                &mut items,
                                &msg.id,
                                msg.created_at,
                                &mut text_idx,
                                &mut msg_texts,
                            );
                            let (output, is_error, running) =
                                match tool_results.get(tc.id.as_str()) {
                                    Some((out, err)) => (Some(out.clone()), *err, false),
                                    None => {
                                        let is_running = live_running_tool
                                            .map(|rt| rt.id == tc.id)
                                            .unwrap_or(false);
                                        (None, false, is_running)
                                    }
                                };
                            let args_pretty = serde_json::to_string_pretty(&tc.arguments)
                                .unwrap_or_else(|_| tc.arguments.to_string());
                            if running {
                                let brief = tool_call_brief(&tc.name, &args_pretty);
                                running_status = Some(format!("{}: {brief}", tc.name));
                            }
                            msg_entries.push(ActivityEntry::ToolCall(GroupedToolCall {
                                id: tc.id.clone(),
                                name: tc.name.clone(),
                                arguments: args_pretty,
                                output,
                                is_error,
                                running,
                            }));
                        }
                        ContentBlock::Text { text } => {
                            if !text.trim().is_empty() {
                                flush_activity_entries(
                                    &mut items,
                                    &msg.id,
                                    &mut group_idx,
                                    &mut msg_entries,
                                    &mut running_status,
                                );
                                msg_texts.push(text.clone());
                            }
                        }
                        _ => {}
                    }
                }

                flush_activity_entries(
                    &mut items,
                    &msg.id,
                    &mut group_idx,
                    &mut msg_entries,
                    &mut running_status,
                );
                flush_assistant_texts(
                    &mut items,
                    &msg.id,
                    msg.created_at,
                    &mut text_idx,
                    &mut msg_texts,
                );
            }
        }
    }

    // Live streaming thinking delta
    if !live_thinking.trim().is_empty() {
        let status = format!("Thinking: {}", compact_preview(live_thinking, 64));
        let live_entry = ActivityEntry::Thought {
            id: "live-thought".to_string(),
            text: live_thinking.to_string(),
        };
        if let Some(TimelineItem::ActivityGroup {
            entries,
            in_progress,
            live_status,
            ..
        }) = items.last_mut()
        {
            entries.push(live_entry);
            *in_progress = true;
            *live_status = Some(status);
        } else {
            items.push(TimelineItem::ActivityGroup {
                id: "group-live".to_string(),
                entries: vec![live_entry],
                in_progress: true,
                live_status: Some(status),
            });
        }
    }

    // Live streaming assistant text
    if !live_text.is_empty() {
        items.push(TimelineItem::AssistantText {
            id: "text-live".to_string(),
            message_id: None,
            text: live_text.to_string(),
            created_at: None,
        });
    }

    // Standalone pending question for external runtimes (e.g. Claude Code / Pi over LocalMcpBridge)
    // whose synthetic tool_call_id (like `mcp-<uuid>`) is not yet persisted in `messages`.
    if !rendered_pending_question {
        if let Some(pq) = pending_question {
            let id_suffix = if pq.tool_call_id.is_empty() {
                pq.id.as_str()
            } else {
                pq.tool_call_id.as_str()
            };
            items.push(TimelineItem::AskUser {
                id: format!("ask-{id_suffix}"),
                prompt: pq.prompt.clone(),
                options: pq.options.clone(),
                allow_multiple: pq.allow_multiple,
                allow_freeform: pq.allow_freeform,
                status: AskUserStatus::Pending,
            });
        }
    }

    for (idx, (text, is_error)) in notices.iter().enumerate() {
        items.push(TimelineItem::Notice {
            id: format!("notice-{idx}"),
            text: text.clone(),
            is_error: *is_error,
        });
    }

    // Stacked pending user messages always appear at the very end of the session timeline
    for msg in pending_messages {
        let mut text_parts = Vec::new();
        let mut images = Vec::new();
        let mut files = Vec::new();
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } => text_parts.push(text.as_str()),
                ContentBlock::Image(img) => images.push(img.clone()),
                ContentBlock::File(file) => files.push(file.clone()),
                _ => {}
            }
        }
        items.push(TimelineItem::UserMessage {
            id: format!("pending-user-{}", msg.id),
            message_id: msg.id.clone(),
            text: text_parts.join("\n"),
            images,
            files,
            pending: true,
            created_at: msg.created_at,
        });
    }

    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_messages_always_appear_at_end_of_timeline() {
        let history = vec![
            Message::user_text("first question"),
            Message::assistant(vec![ContentBlock::Text {
                text: "working on it".to_string(),
            }]),
        ];
        let pending = vec![
            Message::user_text("queued follow-up 1"),
            Message::user_text("queued follow-up 2"),
        ];
        let notices = vec![("some notice".to_string(), false)];

        let items = build_timeline(
            &history,
            "still thinking...",
            "streaming reply...",
            None,
            None,
            &notices,
            &pending,
        );

        assert!(items.len() >= 5);
        let tail = &items[items.len() - 2..];
        match &tail[0] {
            TimelineItem::UserMessage { text, pending, .. } => {
                assert_eq!(text, "queued follow-up 1");
                assert!(*pending);
            }
            other => panic!("expected pending UserMessage, got {other:?}"),
        }
        match &tail[1] {
            TimelineItem::UserMessage { text, pending, .. } => {
                assert_eq!(text, "queued follow-up 2");
                assert!(*pending);
            }
            other => panic!("expected pending UserMessage, got {other:?}"),
        }
    }

    #[test]
    fn ask_user_is_never_grouped_and_tracks_pending_answered_declined() {
        use horsie_core::ToolResult;
        use serde_json::json;
        use std::collections::BTreeMap;

        let ask_call_1 = ToolCall {
            id: "call_ask_1".to_string(),
            name: "ask_user".to_string(),
            arguments: json!({
                "prompt": "Pick a mode",
                "options": [
                    { "id": "fast", "label": "Fast mode", "description": "Quick" },
                    { "id": "safe", "label": "Safe mode" }
                ],
                "allow_multiple": false,
                "allow_freeform": true
            }),
            provider_meta: BTreeMap::new(),
        };
        let ask_call_2 = ToolCall {
            id: "call_ask_2".to_string(),
            name: "ask_user".to_string(),
            arguments: json!({ "prompt": "Another question?" }),
            provider_meta: BTreeMap::new(),
        };
        let read_call = ToolCall {
            id: "call_read".to_string(),
            name: "read".to_string(),
            arguments: json!({ "path": "Cargo.toml" }),
            provider_meta: BTreeMap::new(),
        };

        let history = vec![
            Message::assistant(vec![
                ContentBlock::Thinking {
                    text: "Let me check".to_string(),
                    signature: None,
                },
                ContentBlock::ToolCall(ask_call_1),
                ContentBlock::ToolCall(read_call),
            ]),
            Message::tool_result(ToolResult::text(
                "call_ask_1",
                "ask_user",
                "User answered: fast",
            )),
            Message::tool_result(ToolResult::text("call_read", "read", "ok")),
            Message::assistant(vec![ContentBlock::ToolCall(ask_call_2)]),
        ];

        let pending_q = QuestionRequest {
            id: "q2".to_string(),
            session_id: "s1".to_string(),
            tool_call_id: "call_ask_2".to_string(),
            prompt: "Another question?".to_string(),
            options: vec![],
            allow_multiple: false,
            allow_freeform: true,
        };

        // Case 1: call_ask_1 answered (resolved to label), call_ask_2 pending
        let items = build_timeline(&history, "", "", None, Some(&pending_q), &[], &[]);
        assert_eq!(items.len(), 4);
        assert!(matches!(items[0], TimelineItem::ActivityGroup { .. }));
        match &items[1] {
            TimelineItem::AskUser { prompt, status, .. } => {
                assert_eq!(prompt, "Pick a mode");
                assert_eq!(*status, AskUserStatus::Answered("Fast mode".to_string()));
            }
            other => panic!("expected AskUser at index 1, got {other:?}"),
        }
        assert!(matches!(items[2], TimelineItem::ActivityGroup { .. }));
        match &items[3] {
            TimelineItem::AskUser { status, .. } => {
                assert_eq!(*status, AskUserStatus::Pending);
            }
            other => panic!("expected pending AskUser at index 3, got {other:?}"),
        }

        // Case 2: call_ask_2 has no result and is no longer pending -> Declined
        let items_after_interrupt = build_timeline(&history, "", "", None, None, &[], &[]);
        match &items_after_interrupt[3] {
            TimelineItem::AskUser { status, .. } => {
                assert_eq!(*status, AskUserStatus::Declined);
            }
            other => panic!("expected declined AskUser, got {other:?}"),
        }
    }

    #[test]
    fn mcp_bridged_ask_user_renders_standalone_answered_declined_and_error() {
        use horsie_core::ToolResult;
        use serde_json::json;
        use std::collections::BTreeMap;

        let ask_answered = ToolCall {
            id: "call_mcp_1".to_string(),
            name: "mcp__ti__ask_user".to_string(),
            arguments: json!({
                "prompt": "Choose target branch?",
                "options": [
                    { "id": "main", "label": "Main branch" },
                    { "id": "dev", "label": "Develop branch" }
                ]
            }),
            provider_meta: BTreeMap::new(),
        };
        let ask_declined = ToolCall {
            id: "call_mcp_2".to_string(),
            name: "mcp__ti__ask_user".to_string(),
            arguments: json!({ "prompt": "Proceed with deploy?" }),
            provider_meta: BTreeMap::new(),
        };
        let ask_timeout = ToolCall {
            id: "call_mcp_3".to_string(),
            name: "mcp__custom__ask_user".to_string(),
            arguments: json!({ "prompt": "Need input?" }),
            provider_meta: BTreeMap::new(),
        };

        let history = vec![
            Message::assistant(vec![
                ContentBlock::ToolCall(ask_answered),
                ContentBlock::ToolCall(ask_declined),
                ContentBlock::ToolCall(ask_timeout),
            ]),
            Message::tool_result(ToolResult::text(
                "call_mcp_1",
                "mcp__ti__ask_user",
                "User answered: main",
            )),
            Message::tool_result(ToolResult::text(
                "call_mcp_2",
                "mcp__ti__ask_user",
                "User declined to answer.",
            )),
            Message::tool_result(ToolResult::error(
                "call_mcp_3",
                "mcp__custom__ask_user",
                "Question timed out waiting for user response",
            )),
        ];

        let items = build_timeline(&history, "", "", None, None, &[], &[]);
        assert_eq!(items.len(), 3, "all three bridged ask_user calls must be standalone cards");
        for item in &items {
            assert!(
                !matches!(item, TimelineItem::ActivityGroup { .. }),
                "bridged ask_user must never be grouped into ActivityGroup: {item:?}"
            );
        }

        match &items[0] {
            TimelineItem::AskUser { prompt, status, .. } => {
                assert_eq!(prompt, "Choose target branch?");
                assert_eq!(*status, AskUserStatus::Answered("Main branch".to_string()));
            }
            other => panic!("expected answered AskUser at 0, got {other:?}"),
        }
        match &items[1] {
            TimelineItem::AskUser { prompt, status, .. } => {
                assert_eq!(prompt, "Proceed with deploy?");
                assert_eq!(*status, AskUserStatus::Declined);
            }
            other => panic!("expected declined AskUser at 1, got {other:?}"),
        }
        match &items[2] {
            TimelineItem::AskUser { prompt, status, .. } => {
                assert_eq!(prompt, "Need input?");
                assert_eq!(
                    *status,
                    AskUserStatus::Answered(
                        "Question timed out waiting for user response".to_string()
                    )
                );
            }
            other => panic!("expected error/timeout AskUser at 2, got {other:?}"),
        }

        assert_eq!(
            tool_call_brief("mcp__ti__ask_user", r#"{"prompt":"Hello?"}"#),
            "Hello?"
        );
        assert!(is_ask_user_tool_name("mcp_ti_ask_user"));
        assert_eq!(
            tool_call_brief("mcp_ti_ask_user", r#"{"prompt":"From agy?"}"#),
            "From agy?"
        );
    }

    #[test]
    fn tool_calls_and_thoughts_after_assistant_text_form_new_group_below_message() {
        use horsie_core::ToolResult;
        use serde_json::json;
        use std::collections::BTreeMap;

        let read_call = ToolCall {
            id: "call_1".to_string(),
            name: "read".to_string(),
            arguments: json!({ "path": "Cargo.toml" }),
            provider_meta: BTreeMap::new(),
        };
        let bash_call = ToolCall {
            id: "call_2".to_string(),
            name: "bash".to_string(),
            arguments: json!({ "command": "cargo test" }),
            provider_meta: BTreeMap::new(),
        };

        let history = vec![
            Message::assistant(vec![
                ContentBlock::Thinking {
                    text: "Let me inspect Cargo.toml first.".to_string(),
                    signature: None,
                },
                ContentBlock::Text {
                    text: "I'll read Cargo.toml now.".to_string(),
                },
                ContentBlock::ToolCall(read_call.clone()),
            ]),
            Message::tool_result(ToolResult::text("call_1", "read", "[workspace]")),
            Message::assistant(vec![
                ContentBlock::Thinking {
                    text: "Now I'll run tests.".to_string(),
                    signature: None,
                },
                ContentBlock::ToolCall(bash_call.clone()),
            ]),
        ];

        // While bash_call is running:
        // 0: ActivityGroup [Thought("Let me inspect...")] (not in_progress)
        // 1: AssistantText "I'll read Cargo.toml now."
        // 2: ActivityGroup [ToolCall(read), Thought("Now I'll run tests."), ToolCall(bash)] (in_progress)
        let items = build_timeline(&history, "", "", Some(&bash_call), None, &[], &[]);
        assert_eq!(items.len(), 3);

        match &items[0] {
            TimelineItem::ActivityGroup {
                entries,
                in_progress,
                live_status,
                ..
            } => {
                assert_eq!(entries.len(), 1);
                assert!(matches!(entries[0], ActivityEntry::Thought { .. }));
                assert!(!in_progress);
                assert!(live_status.is_none());
            }
            other => panic!("expected ActivityGroup at index 0, got {other:?}"),
        }

        match &items[1] {
            TimelineItem::AssistantText { text, .. } => {
                assert_eq!(text, "I'll read Cargo.toml now.");
            }
            other => panic!("expected AssistantText at index 1, got {other:?}"),
        }

        match &items[2] {
            TimelineItem::ActivityGroup {
                entries,
                in_progress,
                live_status,
                ..
            } => {
                assert_eq!(entries.len(), 3);
                assert!(matches!(&entries[0], ActivityEntry::ToolCall(tc) if tc.id == "call_1"));
                assert!(matches!(&entries[1], ActivityEntry::Thought { .. }));
                assert!(
                    matches!(&entries[2], ActivityEntry::ToolCall(tc) if tc.id == "call_2" && tc.running)
                );
                assert!(*in_progress);
                assert!(live_status.is_some());
            }
            other => panic!("expected ActivityGroup at index 2, got {other:?}"),
        }
    }

    #[test]
    fn parse_scheduled_wakeup_labeled_and_unlabeled() {
        let labeled = "[Scheduled wake-up: Backlog Watcher (550e8400-e29b-41d4-a716-446655440000)]\nReview open backlog issues and summarize blockers.";
        let parsed = parse_event_notification(labeled).expect("should parse labeled wake-up");
        assert_eq!(parsed.kind, EventNotificationKind::ScheduledWakeup);
        assert_eq!(parsed.title, "⏰ Scheduled wake-up: Backlog Watcher");
        assert_eq!(
            parsed.body,
            "Review open backlog issues and summarize blockers."
        );

        let labeled_with_parens =
            "[Scheduled wake-up: Daily (Morning) Check (sched-42)]\nLine 1\nLine 2";
        let parsed = parse_event_notification(labeled_with_parens)
            .expect("should parse labeled wake-up with parens in label");
        assert_eq!(parsed.kind, EventNotificationKind::ScheduledWakeup);
        assert_eq!(parsed.title, "⏰ Scheduled wake-up: Daily (Morning) Check");
        assert_eq!(parsed.body, "Line 1\nLine 2");

        let unlabeled_uuid =
            "[Scheduled wake-up: 550e8400-e29b-41d4-a716-446655440000]\nRun periodic check";
        let parsed =
            parse_event_notification(unlabeled_uuid).expect("should parse unlabeled UUID wake-up");
        assert_eq!(parsed.kind, EventNotificationKind::ScheduledWakeup);
        assert_eq!(parsed.title, "⏰ Scheduled wake-up");
        assert_eq!(parsed.body, "Run periodic check");

        let unlabeled_short = "[Scheduled wake-up: sched-1]\nPing";
        let parsed = parse_event_notification(unlabeled_short)
            .expect("should parse unlabeled short-id wake-up");
        assert_eq!(parsed.kind, EventNotificationKind::ScheduledWakeup);
        assert_eq!(parsed.title, "⏰ Scheduled wake-up: sched-1");
        assert_eq!(parsed.body, "Ping");
    }

    #[test]
    fn parse_bot_inbox_digest_and_urgent_wakeups() {
        use horsie_server::bot_inbox_tool::format_coalesced_wakeup;
        use chrono::Utc;
        use horsie_core::{InboxMessage, InboxSeverity};

        let msg1 = InboxMessage {
            id: "msg-1".to_string(),
            bot_id: "bot-1".to_string(),
            source: "system".to_string(),
            event_type: "app_started".to_string(),
            severity: InboxSeverity::Info,
            title: "Horsie started".to_string(),
            body: "PID 1234, v0.1.0".to_string(),
            metadata_json: "{}".to_string(),
            created_at: Utc::now(),
            notified_at: None,
            acked_at: None,
        };
        let msg2 = InboxMessage {
            id: "msg-2".to_string(),
            bot_id: "bot-1".to_string(),
            source: "ci".to_string(),
            event_type: "build_failed".to_string(),
            severity: InboxSeverity::Urgent,
            title: "Main build red".to_string(),
            body: "Tests failed on main".to_string(),
            metadata_json: "{}".to_string(),
            created_at: Utc::now(),
            notified_at: None,
            acked_at: None,
        };

        let digest_single = format_coalesced_wakeup(&[msg1.clone()], true);
        let parsed = parse_event_notification(&digest_single).expect("should parse single digest");
        assert_eq!(parsed.kind, EventNotificationKind::BotInboxDigest);
        assert_eq!(parsed.title, "📬 Bot Inbox Digest: 1 new notification");
        assert!(parsed.body.contains("Horsie started"));
        assert!(!parsed.body.contains("Use `bot_inbox`"));
        assert!(!parsed.body.starts_with('\n'));

        let urgent_plural = format_coalesced_wakeup(&[msg1.clone(), msg2], false);
        let parsed =
            parse_event_notification(&urgent_plural).expect("should parse urgent wake-up");
        assert_eq!(parsed.kind, EventNotificationKind::BotInboxUrgent);
        assert_eq!(parsed.title, "📬 Bot Inbox Urgent Wake-Up: 2 notifications");
        assert!(parsed.body.contains("Main build red"));

        // Without an Urgent event the wake-up is neutral, not an Urgent card (#HorsieDev/260).
        let routine = format_coalesced_wakeup(&[msg1], false);
        let parsed = parse_event_notification(&routine).expect("should parse routine wake-up");
        assert_eq!(parsed.kind, EventNotificationKind::BotInboxOther);
        assert_eq!(parsed.title, "📬 Bot Inbox Wake-Up: 1 notification");

        let generic_inbox = "[Bot Inbox Alert: Disk space low]\nOnly 2 GB remaining.";
        let parsed =
            parse_event_notification(generic_inbox).expect("should parse generic Bot Inbox alert");
        assert_eq!(parsed.kind, EventNotificationKind::BotInboxOther);
        assert_eq!(parsed.title, "📬 Bot Inbox Alert: Disk space low");
        assert_eq!(parsed.body, "Only 2 GB remaining.");
    }

    #[test]
    fn regular_user_messages_are_not_falsely_matched() {
        let non_events = [
            "",
            "   ",
            "Hello Horsie, can you help?",
            "[TODO] Fix the flaky test",
            "[Bug]: Crash on startup\nSteps to reproduce...",
            "[feature request] Add dark mode",
            "[Bot Inbox]",
            "[Bot Inbox] what does this do?",
            "Look at [Scheduled wake-up: foo] in the logs",
            "[Scheduled wake-up: foo] extra text on header line\nbody",
            "[Bot Inbox Digest: 1 new notification] trailing text\nbody",
        ];

        for text in non_events {
            assert_eq!(
                parse_event_notification(text),
                None,
                "unexpectedly matched regular user message: {text:?}"
            );
        }
    }

    fn local_dt(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Local> {
        use chrono::TimeZone;
        Local
            .with_ymd_and_hms(year, month, day, hour, minute, 0)
            .earliest()
            .expect("valid local datetime")
    }

    #[test]
    fn format_message_local_timestamp_same_day() {
        let now = local_dt(2026, 4, 21, 16, 45);
        let earlier_today = local_dt(2026, 4, 21, 14, 32);
        let midnight_today = local_dt(2026, 4, 21, 0, 5);

        assert_eq!(format_message_local_timestamp(earlier_today, now), "14:32");
        assert_eq!(format_message_local_timestamp(midnight_today, now), "00:05");
    }

    #[test]
    fn format_message_local_timestamp_earlier_same_year() {
        let now = local_dt(2026, 12, 20, 10, 0);
        let single_digit_day = local_dt(2026, 1, 5, 9, 7);
        let double_digit_day = local_dt(2026, 12, 18, 14, 32);

        assert_eq!(
            format_message_local_timestamp(single_digit_day, now),
            "Jan 5 09:07"
        );
        assert_eq!(
            format_message_local_timestamp(double_digit_day, now),
            "Dec 18 14:32"
        );
    }

    #[test]
    fn format_message_local_timestamp_prior_year() {
        let now = local_dt(2026, 4, 21, 10, 0);
        let prev_year = local_dt(2025, 12, 18, 14, 32);
        let prev_year_single_digits = local_dt(2024, 3, 4, 8, 5);

        assert_eq!(
            format_message_local_timestamp(prev_year, now),
            "2025-12-18 14:32"
        );
        assert_eq!(
            format_message_local_timestamp(prev_year_single_digits, now),
            "2024-03-04 08:05"
        );
    }

    #[test]
    fn build_notification_preview_keeps_short_bodies_uncollapsed() {
        let empty = build_notification_preview("   \n\t ", 500, 6);
        assert!(!empty.is_truncated);
        assert!(empty.text.is_empty());
        assert_eq!(empty.hidden_lines, 0);

        let short = "1. [INFO][session_created] Session created: Fix bug\n   New coding session created.\n\nUse `bot_inbox` once handled.";
        let preview = build_notification_preview(short, 500, 6);
        assert!(!preview.is_truncated);
        assert_eq!(preview.text, short);
        assert_eq!(preview.hidden_lines, 0);
    }

    #[test]
    fn build_notification_preview_truncates_long_multiline_and_tracks_hidden_lines() {
        let lines: Vec<String> = (1..=12).map(|i| format!("Line {i}: details here")).collect();
        let body = lines.join("\n");

        let preview = build_notification_preview(&body, 500, 6);
        assert!(preview.is_truncated);
        assert_eq!(preview.hidden_lines, 6);
        assert!(preview.text.contains("Line 1: details here"));
        assert!(preview.text.contains("Line 6: details here"));
        assert!(!preview.text.contains("Line 7: details here"));
        assert!(preview.text.ends_with('…'));
    }

    #[test]
    fn build_notification_preview_truncates_long_single_line_utf8_safely() {
        let body = format!("Summary: {} 🎉", "你好世界 ".repeat(40));
        let preview = build_notification_preview(&body, 80, 6);
        assert!(preview.is_truncated);
        assert_eq!(preview.hidden_lines, 0);
        assert!(preview.text.ends_with('…'));
        assert!(preview.text.chars().count() <= 81);
    }

    #[test]
    fn build_notification_preview_closes_unclosed_code_fence() {
        let body = "Header\n```rust\nlet a = 1;\nlet b = 2;\nlet c = 3;\nlet d = 4;\n```\nFooter";
        let preview = build_notification_preview(body, 500, 4);
        assert!(preview.is_truncated);
        let fence_count = preview
            .text
            .lines()
            .filter(|l| l.trim_start().starts_with("```"))
            .count();
        assert_eq!(fence_count % 2, 0, "code fence should be balanced in preview");
        assert!(preview.text.ends_with('…'));
    }

    #[test]
    fn bot_inbox_long_digest_parses_summary_and_preserves_full_body() {
        use horsie_server::bot_inbox_tool::format_coalesced_wakeup;
        use chrono::Utc;
        use horsie_core::{InboxMessage, InboxSeverity};

        let long_summary = (1..=10)
            .map(|i| format!("- Completed subtask {i}: {}", "details ".repeat(10)))
            .collect::<Vec<_>>()
            .join("\n");
        let msg = InboxMessage {
            id: "msg-long".to_string(),
            bot_id: "bot-1".to_string(),
            source: "session_event".to_string(),
            event_type: "session_finished".to_string(),
            severity: InboxSeverity::Info,
            title: "Session finished: Big Refactor".to_string(),
            body: format!(
                "Session 'Big Refactor' (id: s1) completed its turn.\nSummary:\n{long_summary}"
            ),
            metadata_json: "{}".to_string(),
            created_at: Utc::now(),
            notified_at: None,
            acked_at: None,
        };

        let prompt = format_coalesced_wakeup(&[msg], true);
        let parsed = parse_event_notification(&prompt).expect("should parse long digest");
        assert!(parsed.kind.is_bot_inbox());
        // Full content (>600 chars) is preserved in parsed.body
        assert!(parsed.body.contains("Completed subtask 10"));
        assert!(parsed.body.chars().count() > 600);

        // Compact 1-line summary row extracted cleanly
        assert_eq!(
            parsed.bot_inbox_items,
            vec![BotInboxSummaryItem {
                severity: "INFO".to_string(),
                event_type: "session_finished".to_string(),
                key_param: Some("Big Refactor".to_string()),
            }]
        );
    }

    #[test]
    fn bot_inbox_summary_items_cover_all_event_types_and_multi_event_digests() {
        use horsie_server::bot_inbox_tool::format_coalesced_wakeup;
        use chrono::Utc;
        use horsie_core::{InboxMessage, InboxSeverity};

        let make_msg = |id: &str, event_type: &str, severity: InboxSeverity, title: &str, body: &str| {
            InboxMessage {
                id: id.to_string(),
                bot_id: "bot-1".to_string(),
                source: "test".to_string(),
                event_type: event_type.to_string(),
                severity,
                title: title.to_string(),
                body: body.to_string(),
                metadata_json: "{}".to_string(),
                created_at: Utc::now(),
                notified_at: None,
                acked_at: None,
            }
        };

        let messages = vec![
            make_msg(
                "m1",
                "session_finished",
                InboxSeverity::Info,
                "Session finished: Fix login race",
                "1. [FAKE][ignored] indented numbered line inside body\nDone.",
            ),
            make_msg(
                "m2",
                "session_created",
                InboxSeverity::Low,
                "Session created: Implement dark mode",
                "New coding session.",
            ),
            make_msg(
                "m3",
                "issue_created",
                InboxSeverity::Info,
                "Issue #44 created: Simplify Bot Inbox notifications",
                "Created in Todo.",
            ),
            make_msg(
                "m4",
                "issue_updated",
                InboxSeverity::Info,
                "Issue #44 updated: Simplify Bot Inbox notifications",
                "Updated description.",
            ),
            make_msg(
                "m5",
                "issue_moved",
                InboxSeverity::Warning,
                "Issue #44 moved to In Progress: Simplify Bot Inbox notifications",
                "Moved from Todo to In Progress.",
            ),
            make_msg(
                "m6",
                "issue_reordered",
                InboxSeverity::Info,
                "Issue #44 reordered in Todo: Simplify Bot Inbox notifications",
                "Moved from position 2 to 0.",
            ),
            make_msg(
                "m7",
                "issue_deleted",
                InboxSeverity::Info,
                "Issue #12 deleted: Obsolete task",
                "Deleted from Todo.",
            ),
            make_msg(
                "m8",
                "schedule_fired",
                InboxSeverity::Urgent,
                "Backlog Watcher",
                "Check Todo column for high-priority issues.",
            ),
            make_msg(
                "m9",
                "app_started",
                InboxSeverity::Urgent,
                "Horsie started (v0.1.0)",
                "Horsie v0.1.0 started.",
            ),
            make_msg(
                "m10",
                "app_started",
                InboxSeverity::Urgent,
                "Ti Agent started (v0.1.0 (abc1234))", // legacy pre-rebrand title
                "Ti Agent v0.1.0 (abc1234) started.",
            ),
            make_msg(
                "m11",
                "custom_webhook",
                InboxSeverity::Warning,
                "Deploy succeeded on staging (eu-west-1)",
                "All health checks passed.",
            ),
        ];

        let digest_prompt = format_coalesced_wakeup(&messages, true);
        let parsed_digest =
            parse_event_notification(&digest_prompt).expect("should parse multi-event digest");
        assert_eq!(parsed_digest.kind, EventNotificationKind::BotInboxDigest);
        assert_eq!(
            parsed_digest.bot_inbox_items,
            vec![
                BotInboxSummaryItem {
                    severity: "INFO".to_string(),
                    event_type: "session_finished".to_string(),
                    key_param: Some("Fix login race".to_string()),
                },
                BotInboxSummaryItem {
                    severity: "LOW".to_string(),
                    event_type: "session_created".to_string(),
                    key_param: Some("Implement dark mode".to_string()),
                },
                BotInboxSummaryItem {
                    severity: "INFO".to_string(),
                    event_type: "issue_created".to_string(),
                    key_param: Some("#44 Simplify Bot Inbox notifications".to_string()),
                },
                BotInboxSummaryItem {
                    severity: "INFO".to_string(),
                    event_type: "issue_updated".to_string(),
                    key_param: Some("#44 Simplify Bot Inbox notifications".to_string()),
                },
                BotInboxSummaryItem {
                    severity: "WARNING".to_string(),
                    event_type: "issue_moved".to_string(),
                    key_param: Some("#44 → In Progress: Simplify Bot Inbox notifications".to_string()),
                },
                BotInboxSummaryItem {
                    severity: "INFO".to_string(),
                    event_type: "issue_reordered".to_string(),
                    key_param: Some("#44 Simplify Bot Inbox notifications".to_string()),
                },
                BotInboxSummaryItem {
                    severity: "INFO".to_string(),
                    event_type: "issue_deleted".to_string(),
                    key_param: Some("#12 Obsolete task".to_string()),
                },
                BotInboxSummaryItem {
                    severity: "URGENT".to_string(),
                    event_type: "schedule_fired".to_string(),
                    key_param: Some("Backlog Watcher".to_string()),
                },
                BotInboxSummaryItem {
                    severity: "URGENT".to_string(),
                    event_type: "app_started".to_string(),
                    key_param: Some("Horsie v0.1.0".to_string()),
                },
                BotInboxSummaryItem {
                    severity: "URGENT".to_string(),
                    event_type: "app_started".to_string(),
                    key_param: Some("Horsie v0.1.0 (abc1234)".to_string()),
                },
                BotInboxSummaryItem {
                    severity: "WARNING".to_string(),
                    event_type: "custom_webhook".to_string(),
                    key_param: Some("Deploy succeeded on staging (eu-west-1)".to_string()),
                },
            ]
        );

        // Urgent wake-up format parses identically
        let urgent_prompt = format_coalesced_wakeup(&messages[7..9], false);
        let parsed_urgent =
            parse_event_notification(&urgent_prompt).expect("should parse urgent wake-up");
        assert_eq!(parsed_urgent.kind, EventNotificationKind::BotInboxUrgent);
        assert_eq!(parsed_urgent.bot_inbox_items.len(), 2);
        assert_eq!(parsed_urgent.bot_inbox_items[0].event_type, "schedule_fired");
        assert_eq!(
            parsed_urgent.bot_inbox_items[0].key_param.as_deref(),
            Some("Backlog Watcher")
        );
        assert_eq!(parsed_urgent.bot_inbox_items[1].event_type, "app_started");
        assert_eq!(
            parsed_urgent.bot_inbox_items[1].key_param.as_deref(),
            Some("Horsie v0.1.0")
        );
    }

    #[test]
    fn parse_bot_inbox_summary_items_formats_bot_resumed_compactly() {
        use horsie_server::bot_inbox_tool::format_coalesced_wakeup;
        use horsie_core::{InboxMessage, InboxSeverity};

        let now = Utc::now();
        let make_msg = |id: &str, title: &str| InboxMessage {
            id: id.to_string(),
            bot_id: "bot-1".to_string(),
            source: "system".to_string(),
            event_type: "bot_resumed".to_string(),
            severity: InboxSeverity::Urgent,
            title: title.to_string(),
            body: "Bot resumed body.".to_string(),
            metadata_json: "{}".to_string(),
            created_at: now,
            notified_at: None,
            acked_at: None,
        };

        let messages = vec![
            make_msg("r1", "Bot resumed: Default Maintainer (manual)"),
            make_msg("r2", "Bot resumed: Default Maintainer (working hours)"),
            make_msg("r3", "Bot resumed: Default Maintainer"),
        ];

        let prompt = format_coalesced_wakeup(&messages, false);
        let parsed =
            parse_event_notification(&prompt).expect("should parse bot_resumed urgent wake-up");
        assert_eq!(parsed.kind, EventNotificationKind::BotInboxUrgent);
        assert_eq!(
            parsed.bot_inbox_items,
            vec![
                BotInboxSummaryItem {
                    severity: "URGENT".to_string(),
                    event_type: "bot_resumed".to_string(),
                    key_param: Some("Default Maintainer (manual)".to_string()),
                },
                BotInboxSummaryItem {
                    severity: "URGENT".to_string(),
                    event_type: "bot_resumed".to_string(),
                    key_param: Some("Default Maintainer (working hours)".to_string()),
                },
                BotInboxSummaryItem {
                    severity: "URGENT".to_string(),
                    event_type: "bot_resumed".to_string(),
                    key_param: Some("Default Maintainer".to_string()),
                },
            ]
        );
    }

    #[test]
    fn build_timeline_propagates_created_at() {
        let user_msg = Message::user_text("hello");
        let asst_msg = Message::assistant(vec![ContentBlock::Text {
            text: "hi there".to_string(),
        }]);
        let expected_user_ts = user_msg.created_at;
        let expected_asst_ts = asst_msg.created_at;

        let items = build_timeline(
            &[user_msg, asst_msg],
            "",
            "streaming...",
            None,
            None,
            &[],
            &[],
        );

        assert_eq!(items.len(), 3);
        match &items[0] {
            TimelineItem::UserMessage { created_at, .. } => {
                assert_eq!(*created_at, expected_user_ts);
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }
        match &items[1] {
            TimelineItem::AssistantText { created_at, .. } => {
                assert_eq!(*created_at, Some(expected_asst_ts));
            }
            other => panic!("expected AssistantText, got {other:?}"),
        }
        match &items[2] {
            TimelineItem::AssistantText {
                message_id,
                created_at,
                ..
            } => {
                assert!(message_id.is_none());
                assert!(created_at.is_none());
            }
            other => panic!("expected live AssistantText, got {other:?}"),
        }
    }

    #[test]
    fn consecutive_user_messages_render_as_separate_timeline_items() {
        let wakeup = Message::user_text(
            "[Scheduled wake-up: Backlog Watcher (550e8400-e29b-41d4-a716-446655440000)]\nReview open issues.",
        );
        let user_msg = Message::user_text("Can you also check issue #30?");
        let inbox = Message::user_text(
            "[Bot Inbox Digest: 1 new notification]\nSession finished successfully.",
        );
        let assistant = Message::assistant(vec![ContentBlock::Text {
            text: "Sure, checking all three now.".to_string(),
        }]);

        let wakeup_id = wakeup.id.clone();
        let user_id = user_msg.id.clone();
        let inbox_id = inbox.id.clone();

        let items = build_timeline(
            &[wakeup, user_msg, inbox, assistant],
            "",
            "",
            None,
            None,
            &[],
            &[],
        );

        assert_eq!(items.len(), 4);

        // 1. Scheduled wake-up card
        match &items[0] {
            TimelineItem::UserMessage {
                message_id,
                text,
                pending,
                ..
            } => {
                assert_eq!(message_id, &wakeup_id);
                assert!(!pending);
                let parsed =
                    parse_event_notification(text).expect("wakeup should parse as event card");
                assert_eq!(parsed.kind, EventNotificationKind::ScheduledWakeup);
                assert_eq!(parsed.title, "⏰ Scheduled wake-up: Backlog Watcher");
            }
            other => panic!("expected scheduled wake-up UserMessage, got {other:?}"),
        }

        // 2. Normal user message bubble
        match &items[1] {
            TimelineItem::UserMessage {
                message_id,
                text,
                pending,
                ..
            } => {
                assert_eq!(message_id, &user_id);
                assert!(!pending);
                assert_eq!(text, "Can you also check issue #30?");
                assert_eq!(parse_event_notification(text), None);
            }
            other => panic!("expected regular UserMessage, got {other:?}"),
        }

        // 3. Bot Inbox Digest card
        match &items[2] {
            TimelineItem::UserMessage {
                message_id,
                text,
                pending,
                ..
            } => {
                assert_eq!(message_id, &inbox_id);
                assert!(!pending);
                let parsed =
                    parse_event_notification(text).expect("inbox digest should parse as event card");
                assert_eq!(parsed.kind, EventNotificationKind::BotInboxDigest);
                assert_eq!(parsed.title, "📬 Bot Inbox Digest: 1 new notification");
            }
            other => panic!("expected inbox digest UserMessage, got {other:?}"),
        }

        // 4. Single assistant response
        assert!(matches!(items[3], TimelineItem::AssistantText { .. }));
    }

    #[test]
    fn is_long_message_respects_line_and_char_thresholds() {
        assert!(!is_long_message(""));
        assert!(!is_long_message("   \n\n  "));

        let twelve_lines = (1..=MESSAGE_COLLAPSE_MAX_LINES)
            .map(|i| format!("Line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!is_long_message(&twelve_lines));

        // Leading/trailing whitespace should be trimmed before counting lines/chars.
        let twelve_lines_padded = format!("\n\n{twelve_lines}\n\n");
        assert!(!is_long_message(&twelve_lines_padded));

        let thirteen_lines = (1..=MESSAGE_COLLAPSE_MAX_LINES + 1)
            .map(|i| format!("Line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(is_long_message(&thirteen_lines));

        let exact_chars = "a".repeat(MESSAGE_COLLAPSE_MAX_CHARS);
        assert!(!is_long_message(&exact_chars));

        let over_chars = "a".repeat(MESSAGE_COLLAPSE_MAX_CHARS + 1);
        assert!(is_long_message(&over_chars));
    }

    #[test]
    fn message_default_expanded_state_collapses_long_user_and_older_assistant() {
        // Short messages are always expanded by default.
        assert!(is_message_expanded_by_default(false, false, false));
        assert!(is_message_expanded_by_default(false, true, false));
        assert!(is_message_expanded_by_default(false, false, true));

        // Long user messages & older long assistant messages collapse by default.
        assert!(!is_message_expanded_by_default(true, false, false));

        // Latest assistant message and streaming reply stay expanded by default.
        assert!(is_message_expanded_by_default(true, true, false));
        assert!(is_message_expanded_by_default(true, false, true));
        assert!(is_message_expanded_by_default(true, true, true));
    }

    #[test]
    fn resolve_message_expanded_applies_manual_overrides() {
        let mut overrides = HashMap::new();

        // Older long message starts collapsed; toggling expands it, toggling again collapses it.
        assert!(!resolve_message_expanded(
            "older-msg",
            true,
            false,
            false,
            &overrides
        ));
        assert!(toggle_message_collapse_override(
            &mut overrides,
            "older-msg".to_string(),
            false
        ));
        assert!(resolve_message_expanded(
            "older-msg",
            true,
            false,
            false,
            &overrides
        ));
        assert!(!toggle_message_collapse_override(
            &mut overrides,
            "older-msg".to_string(),
            true
        ));
        assert!(!resolve_message_expanded(
            "older-msg",
            true,
            false,
            false,
            &overrides
        ));

        // Latest long assistant message starts expanded; user can still collapse it manually.
        assert!(resolve_message_expanded(
            "latest-asst",
            true,
            true,
            false,
            &overrides
        ));
        assert!(!toggle_message_collapse_override(
            &mut overrides,
            "latest-asst".to_string(),
            true
        ));
        assert!(!resolve_message_expanded(
            "latest-asst",
            true,
            true,
            false,
            &overrides
        ));

        // Short messages always resolve to expanded even if an override entry exists.
        overrides.insert("short-msg".to_string(), false);
        assert!(resolve_message_expanded(
            "short-msg",
            false,
            false,
            false,
            &overrides
        ));
    }

    #[test]
    fn build_message_preview_balances_markdown_code_fences() {
        assert!(build_message_preview("Short message").is_none());

        let long_code_msg = [
            "Here is the snippet:",
            "```rust",
            "fn main() {",
            "    println!(\"line 1\");",
            "    println!(\"line 2\");",
            "    println!(\"line 3\");",
            "    println!(\"line 4\");",
            "    println!(\"line 5\");",
            "    println!(\"line 6\");",
            "    println!(\"line 7\");",
            "    println!(\"line 8\");",
            "    println!(\"line 9\");",
            "}",
            "```",
            "Trailing notes.",
        ]
        .join("\n");

        let preview =
            build_message_preview(&long_code_msg).expect("long message should produce preview");
        let fence_count = preview
            .lines()
            .filter(|l| l.trim_start().starts_with("```"))
            .count();
        assert_eq!(fence_count % 2, 0, "preview code fences must be balanced");
        assert!(preview.contains("```rust"));
        assert!(preview.ends_with('…'));
    }

    #[test]
    fn is_long_issue_description_respects_line_and_char_thresholds() {
        assert!(!is_long_issue_description(""));
        assert!(!is_long_issue_description("   \n\n  "));

        let fifteen_lines = (1..=ISSUE_DESCRIPTION_COLLAPSE_MAX_LINES)
            .map(|i| format!("Line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!is_long_issue_description(&fifteen_lines));

        let sixteen_lines = (1..=ISSUE_DESCRIPTION_COLLAPSE_MAX_LINES + 1)
            .map(|i| format!("Line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(is_long_issue_description(&sixteen_lines));

        let exact_chars = "a".repeat(ISSUE_DESCRIPTION_COLLAPSE_MAX_CHARS);
        assert!(!is_long_issue_description(&exact_chars));

        let over_chars = "a".repeat(ISSUE_DESCRIPTION_COLLAPSE_MAX_CHARS + 1);
        assert!(is_long_issue_description(&over_chars));
    }

    #[test]
    fn build_issue_description_preview_balances_code_fences_and_skips_short() {
        assert!(build_issue_description_preview("Short issue description").is_none());

        let long_desc = [
            "## Goal",
            "Implement collapsible descriptions.",
            "```rust",
            "fn step_1() {}",
            "fn step_2() {}",
            "fn step_3() {}",
            "fn step_4() {}",
            "fn step_5() {}",
            "fn step_6() {}",
            "fn step_7() {}",
            "fn step_8() {}",
            "fn step_9() {}",
            "fn step_10() {}",
            "fn step_11() {}",
            "fn step_12() {}",
            "```",
            "Done.",
        ]
        .join("\n");

        let preview = build_issue_description_preview(&long_desc)
            .expect("long description should produce preview");
        let fence_count = preview
            .lines()
            .filter(|l| l.trim_start().starts_with("```"))
            .count();
        assert_eq!(fence_count % 2, 0, "preview code fences must be balanced");
        assert!(preview.contains("```rust"));
        assert!(preview.ends_with('…'));
    }

    #[test]
    fn build_single_line_preview_collapses_newlines_and_whitespace() {
        assert_eq!(
            build_single_line_preview("  ## Heading\n\n  Line two\t\twith   spaces  "),
            "## Heading Line two with spaces"
        );
    }

    #[test]
    fn standalone_pending_question_renders_when_tool_call_not_in_messages() {
        let history = vec![Message::user_text("Ask me something")];
        let pq = QuestionRequest {
            id: "q-1".to_string(),
            session_id: "sess-1".to_string(),
            tool_call_id: "mcp-123".to_string(),
            prompt: "Which color do you prefer?".to_string(),
            options: vec![
                QuestionOption {
                    id: "red".to_string(),
                    label: "Red".to_string(),
                    description: None,
                },
                QuestionOption {
                    id: "blue".to_string(),
                    label: "Blue".to_string(),
                    description: Some("Sky blue".to_string()),
                },
            ],
            allow_multiple: false,
            allow_freeform: true,
        };

        let items = build_timeline(&history, "", "", None, Some(&pq), &[], &[]);
        let ask_items: Vec<_> = items
            .iter()
            .filter(|i| matches!(i, TimelineItem::AskUser { .. }))
            .collect();
        assert_eq!(ask_items.len(), 1);
        match ask_items[0] {
            TimelineItem::AskUser {
                id,
                prompt,
                options,
                allow_multiple,
                allow_freeform,
                status,
            } => {
                assert_eq!(id, "ask-mcp-123");
                assert_eq!(prompt, "Which color do you prefer?");
                assert_eq!(options.len(), 2);
                assert!(!allow_multiple);
                assert!(allow_freeform);
                assert_eq!(*status, AskUserStatus::Pending);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn matched_pending_question_renders_inline_once_without_duplicate() {
        let history = vec![Message::assistant(vec![ContentBlock::ToolCall(ToolCall {
            id: "tc-ask-1".to_string(),
            name: "ask_user".to_string(),
            arguments: serde_json::json!({
                "prompt": "Original prompt",
                "options": [{"id": "a", "label": "A"}],
            }),
            provider_meta: Default::default(),
        })])];
        let pq = QuestionRequest {
            id: "q-2".to_string(),
            session_id: "sess-1".to_string(),
            tool_call_id: "tc-ask-1".to_string(),
            prompt: "Updated prompt from pending".to_string(),
            options: vec![
                QuestionOption {
                    id: "a".to_string(),
                    label: "Alpha".to_string(),
                    description: None,
                },
                QuestionOption {
                    id: "b".to_string(),
                    label: "Beta".to_string(),
                    description: None,
                },
            ],
            allow_multiple: true,
            allow_freeform: false,
        };

        let items = build_timeline(&history, "", "", None, Some(&pq), &[], &[]);
        let ask_items: Vec<_> = items
            .iter()
            .filter(|i| matches!(i, TimelineItem::AskUser { .. }))
            .collect();
        assert_eq!(ask_items.len(), 1, "must not duplicate matched pending question");
        match ask_items[0] {
            TimelineItem::AskUser {
                id,
                prompt,
                options,
                allow_multiple,
                allow_freeform,
                status,
            } => {
                assert_eq!(id, "ask-tc-ask-1");
                assert_eq!(prompt, "Updated prompt from pending");
                assert_eq!(options.len(), 2);
                assert!(*allow_multiple);
                assert!(!allow_freeform);
                assert_eq!(*status, AskUserStatus::Pending);
            }
            _ => unreachable!(),
        }
    }
}
