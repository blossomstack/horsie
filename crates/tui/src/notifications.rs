#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventNotificationKind {
    ScheduledWakeup,
    BotInboxDigest,
    BotInboxUrgent,
    BotInboxOther,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotInboxSummaryItem {
    pub severity: String,
    pub event_type: String,
    pub key_param: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEventNotification {
    pub kind: EventNotificationKind,
    pub title: String,
    pub body: String,
    pub bot_inbox_items: Vec<BotInboxSummaryItem>,
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn strip_trailing_id_at_metadata(s: &str) -> &str {
    let trimmed = s.trim();
    if let Some(without_paren) = trimmed.strip_suffix(')')
        && let Some((head, tail)) = without_paren.rsplit_once(" (")
        && (tail.contains("id:") || tail.contains("at:"))
    {
        return head.trim();
    }
    trimmed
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
        "app_started" => strip_prefix_ignore_ascii_case(clean, "Ti Agent started (")
            .and_then(|s| s.strip_suffix(')'))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|ver| format!("Ti Agent {ver}")),
        "bot_resumed" => strip_prefix_ignore_ascii_case(clean, "Bot resumed:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    };

    Some(extracted.unwrap_or_else(|| clean.to_string()))
}

fn parse_bot_inbox_summary_items(body: &str) -> Vec<BotInboxSummaryItem> {
    let mut items = Vec::new();
    for line in body.lines() {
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
/// matching Desktop and iOS, and extracts a concise title + parsed summary items.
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
            "Scheduled wake-up".to_string()
        } else if let Some(stripped_end) = inner.strip_suffix(')') {
            if let Some((label_part, id_part)) = stripped_end.rsplit_once(" (") {
                let label = label_part.trim();
                let id_part = id_part.trim();
                if !label.is_empty()
                    && !id_part.is_empty()
                    && !id_part.chars().any(char::is_whitespace)
                {
                    format!("Scheduled wake-up: {label}")
                } else if looks_like_uuid(inner) {
                    "Scheduled wake-up".to_string()
                } else {
                    format!("Scheduled wake-up: {inner}")
                }
            } else if looks_like_uuid(inner) {
                "Scheduled wake-up".to_string()
            } else {
                format!("Scheduled wake-up: {inner}")
            }
        } else if looks_like_uuid(inner) {
            "Scheduled wake-up".to_string()
        } else {
            format!("Scheduled wake-up: {inner}")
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
            "Bot Inbox Digest".to_string()
        } else {
            format!("Bot Inbox Digest: {detail}")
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
            "Bot Inbox Urgent".to_string()
        } else {
            format!("Bot Inbox Urgent: {detail}")
        };
        let bot_inbox_items = parse_bot_inbox_summary_items(&body);
        return Some(ParsedEventNotification {
            kind: EventNotificationKind::BotInboxUrgent,
            title,
            body,
            bot_inbox_items,
        });
    }

    if let Some(after_prefix) = bracket_inner.strip_prefix("Bot Inbox")
        && (after_prefix.starts_with(':') || after_prefix.starts_with(' '))
        && after_prefix.contains(':')
    {
        let bot_inbox_items = parse_bot_inbox_summary_items(&body);
        return Some(ParsedEventNotification {
            kind: EventNotificationKind::BotInboxOther,
            title: bracket_inner.trim().to_string(),
            body,
            bot_inbox_items,
        });
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_scheduled_wakeup_and_strips_schedule_id() {
        let raw = "[Scheduled wake-up: Morning check-in (sched-123)]\nCheck active issues.";
        let parsed = parse_event_notification(raw).expect("scheduled wakeup");
        assert_eq!(parsed.kind, EventNotificationKind::ScheduledWakeup);
        assert_eq!(parsed.title, "Scheduled wake-up: Morning check-in");
        assert_eq!(parsed.body, "Check active issues.");
    }

    #[test]
    fn parses_bot_inbox_digest_items() {
        let raw = "[Bot Inbox Digest: 2 items]\n1. [INFO][issue_moved] Issue #82 moved to Review: Pages Phase 2 (id: abc, at: 2026-12-29)\n   extra detail\n2. [URGENT][session_finished] Session finished: ti-agent-ios#37 (id: def, at: 2026-12-29)";
        let parsed = parse_event_notification(raw).expect("digest");
        assert_eq!(parsed.kind, EventNotificationKind::BotInboxDigest);
        assert_eq!(parsed.bot_inbox_items.len(), 2);
        assert_eq!(parsed.bot_inbox_items[0].event_type, "issue_moved");
        assert_eq!(
            parsed.bot_inbox_items[0].key_param.as_deref(),
            Some("#82 → Review: Pages Phase 2")
        );
        assert_eq!(parsed.bot_inbox_items[1].severity, "URGENT");
        assert_eq!(
            parsed.bot_inbox_items[1].key_param.as_deref(),
            Some("ti-agent-ios#37")
        );
    }

    #[test]
    fn ignores_regular_user_messages() {
        assert!(parse_event_notification("Hello maintainer").is_none());
        assert!(parse_event_notification("[random tag] not a system event").is_none());
    }
}
