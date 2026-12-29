use chrono::{DateTime, Local, Utc};
use ti_api::comms::{InterSpaceMessage, InterSpaceMessageKind};

/// In-memory state for the read-only Inter-Space Comms Feed view.
#[derive(Debug, Clone, Default)]
pub struct CommsFeedState {
    pub messages: Vec<InterSpaceMessage>,
    pub space_filter: Option<String>,
    pub thread_filter: Option<String>,
    pub loading: bool,
    pub error: Option<String>,
}

impl CommsFeedState {
    /// Replace the cached messages with a fresh server response, deduplicating by ID
    /// while preserving the server's order (`DESC` for global feed, `ASC` for a thread).
    pub fn replace_messages(&mut self, incoming: Vec<InterSpaceMessage>) {
        let mut seen = std::collections::HashSet::with_capacity(incoming.len());
        self.messages = incoming
            .into_iter()
            .filter(|m| seen.insert(m.id.clone()))
            .collect();
        self.loading = false;
        self.error = None;
    }

    /// Apply a live `InterSpaceMessageCreated` event.
    ///
    /// Returns `true` when the message matched the active filters, was not a duplicate,
    /// and was inserted into `self.messages`.
    pub fn apply_live_message(&mut self, message: InterSpaceMessage) -> bool {
        if !message_matches_filters(
            &message,
            self.space_filter.as_deref(),
            self.thread_filter.as_deref(),
        ) {
            return false;
        }
        if self.messages.iter().any(|existing| existing.id == message.id) {
            return false;
        }
        if self.thread_filter.is_some() {
            self.messages.push(message);
        } else {
            self.messages.insert(0, message);
        }
        true
    }

    /// Return messages that match the currently active space and thread filters.
    pub fn visible_messages(&self) -> Vec<&InterSpaceMessage> {
        self.messages
            .iter()
            .filter(|m| {
                message_matches_filters(
                    m,
                    self.space_filter.as_deref(),
                    self.thread_filter.as_deref(),
                )
            })
            .collect()
    }
}

/// Check whether an inter-space message matches the optional space and thread filters.
pub fn message_matches_filters(
    message: &InterSpaceMessage,
    space_filter: Option<&str>,
    thread_filter: Option<&str>,
) -> bool {
    if let Some(space_id) = space_filter.map(str::trim).filter(|s| !s.is_empty())
        && message.from_space_id != space_id
        && message.to_space_id != space_id
    {
        return false;
    }
    if let Some(thread_id) = thread_filter.map(str::trim).filter(|s| !s.is_empty())
        && message.thread_id != thread_id
    {
        return false;
    }
    true
}

/// Human-readable lowercase pill label for an inter-space message kind.
pub fn comms_kind_label(kind: &InterSpaceMessageKind) -> &'static str {
    match kind {
        InterSpaceMessageKind::Request => "request",
        InterSpaceMessageKind::Reply => "reply",
        InterSpaceMessageKind::Info => "info",
        InterSpaceMessageKind::Delegation => "delegation",
        InterSpaceMessageKind::Escalation => "escalation",
        InterSpaceMessageKind::Report => "report",
    }
}

/// Accent color (RGB hex) for each inter-space message kind pill.
pub fn comms_kind_color(kind: &InterSpaceMessageKind) -> u32 {
    match kind {
        InterSpaceMessageKind::Request => 0x58a6ff,
        InterSpaceMessageKind::Reply => 0x3fb950,
        InterSpaceMessageKind::Info => 0x8b949e,
        InterSpaceMessageKind::Delegation => 0xa371f7,
        InterSpaceMessageKind::Escalation => 0xd29922,
        InterSpaceMessageKind::Report => 0x39c5cf,
    }
}

/// Short display label for a thread ID badge.
pub fn short_thread_id(thread_id: &str) -> String {
    let trimmed = thread_id.trim();
    if trimmed.chars().count() <= 8 {
        trimmed.to_string()
    } else {
        trimmed.chars().take(8).collect()
    }
}

/// Format a space badge label using its icon and name, falling back to `fallback_id`.
pub fn space_badge_label(icon: &str, name: &str, fallback_id: &str) -> String {
    let display_name = if name.trim().is_empty() {
        fallback_id
    } else {
        name.trim()
    };
    let icon = icon.trim();
    if icon.is_empty() {
        display_name.to_string()
    } else {
        format!("{icon} {display_name}")
    }
}

/// Format an RFC 3339 timestamp for the Comms Feed as a compact relative time when recent,
/// or a local date/time string otherwise.
pub fn format_comms_timestamp(created_at: &str) -> String {
    let Ok(parsed) = DateTime::parse_from_rfc3339(created_at.trim()) else {
        return created_at.to_string();
    };
    let now = Utc::now();
    let elapsed_secs = now.signed_duration_since(parsed.with_timezone(&Utc)).num_seconds();
    if elapsed_secs < 0 {
        return parsed.with_timezone(&Local).format("%b %d, %H:%M").to_string();
    }
    if elapsed_secs < 60 {
        "just now".to_string()
    } else if elapsed_secs < 3600 {
        format!("{}m ago", elapsed_secs / 60)
    } else if elapsed_secs < 86_400 {
        format!("{}h ago", elapsed_secs / 3600)
    } else if elapsed_secs < 7 * 86_400 {
        format!("{}d ago", elapsed_secs / 86_400)
    } else {
        parsed.with_timezone(&Local).format("%b %d, %H:%M").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_message(
        id: &str,
        thread_id: &str,
        from_space_id: &str,
        to_space_id: &str,
        kind: InterSpaceMessageKind,
        hop_count: i64,
    ) -> InterSpaceMessage {
        InterSpaceMessage {
            id: id.to_string(),
            thread_id: thread_id.to_string(),
            from_space_id: from_space_id.to_string(),
            from_space_name: format!("Space {from_space_id}"),
            from_space_icon: "🚀".to_string(),
            from_bot_id: Some(format!("bot-{from_space_id}")),
            to_space_id: to_space_id.to_string(),
            to_space_name: format!("Space {to_space_id}"),
            to_space_icon: "🛠️".to_string(),
            to_bot_id: Some(format!("bot-{to_space_id}")),
            kind,
            subject: format!("Subject {id}"),
            body: format!("Body {id}"),
            hop_count,
            created_at: Utc::now().to_rfc3339(),
        }
    }

    #[test]
    fn space_filter_matches_either_endpoint() {
        let msg = sample_message("m1", "t1", "alpha", "beta", InterSpaceMessageKind::Request, 1);
        assert!(message_matches_filters(&msg, None, None));
        assert!(message_matches_filters(&msg, Some(""), None));
        assert!(message_matches_filters(&msg, Some("alpha"), None));
        assert!(message_matches_filters(&msg, Some("beta"), None));
        assert!(!message_matches_filters(&msg, Some("gamma"), None));
    }

    #[test]
    fn thread_filter_and_combined_filter() {
        let msg = sample_message(
            "m1",
            "thread-abc-123",
            "alpha",
            "beta",
            InterSpaceMessageKind::Reply,
            2,
        );
        assert!(message_matches_filters(&msg, None, Some("thread-abc-123")));
        assert!(!message_matches_filters(&msg, None, Some("other-thread")));
        assert!(message_matches_filters(
            &msg,
            Some("beta"),
            Some("thread-abc-123")
        ));
        assert!(!message_matches_filters(
            &msg,
            Some("gamma"),
            Some("thread-abc-123")
        ));
    }

    #[test]
    fn live_message_prepends_in_global_feed_and_dedups() {
        let mut state = CommsFeedState::default();
        let m1 = sample_message("m1", "t1", "a", "b", InterSpaceMessageKind::Request, 1);
        let m2 = sample_message("m2", "t2", "b", "c", InterSpaceMessageKind::Delegation, 1);

        assert!(state.apply_live_message(m1.clone()));
        assert!(!state.apply_live_message(m1));
        assert!(state.apply_live_message(m2));

        let ids: Vec<&str> = state.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m2", "m1"]);
    }

    #[test]
    fn live_message_appends_in_thread_view_and_respects_filters() {
        let mut state = CommsFeedState {
            space_filter: Some("alpha".to_string()),
            thread_filter: Some("t1".to_string()),
            ..Default::default()
        };
        let m1 = sample_message("m1", "t1", "alpha", "beta", InterSpaceMessageKind::Request, 1);
        let wrong_thread =
            sample_message("m2", "t2", "alpha", "beta", InterSpaceMessageKind::Info, 1);
        let wrong_space =
            sample_message("m3", "t1", "beta", "gamma", InterSpaceMessageKind::Reply, 2);
        let m4 = sample_message("m4", "t1", "beta", "alpha", InterSpaceMessageKind::Report, 2);

        assert!(state.apply_live_message(m1));
        assert!(!state.apply_live_message(wrong_thread));
        assert!(!state.apply_live_message(wrong_space));
        assert!(state.apply_live_message(m4));

        let ids: Vec<&str> = state.visible_messages().into_iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m1", "m4"]);
    }

    #[test]
    fn replace_messages_dedups_and_preserves_order() {
        let mut state = CommsFeedState {
            loading: true,
            error: Some("stale".to_string()),
            ..Default::default()
        };
        let m1 = sample_message("m1", "t1", "a", "b", InterSpaceMessageKind::Request, 1);
        let m2 = sample_message("m2", "t1", "b", "a", InterSpaceMessageKind::Reply, 2);

        state.replace_messages(vec![m2.clone(), m1.clone(), m2]);
        assert!(!state.loading);
        assert!(state.error.is_none());
        let ids: Vec<&str> = state.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m2", "m1"]);
    }

    #[test]
    fn kind_labels_and_formatting_helpers() {
        assert_eq!(comms_kind_label(&InterSpaceMessageKind::Request), "request");
        assert_eq!(comms_kind_label(&InterSpaceMessageKind::Reply), "reply");
        assert_eq!(comms_kind_label(&InterSpaceMessageKind::Info), "info");
        assert_eq!(
            comms_kind_label(&InterSpaceMessageKind::Delegation),
            "delegation"
        );
        assert_eq!(
            comms_kind_label(&InterSpaceMessageKind::Escalation),
            "escalation"
        );
        assert_eq!(comms_kind_label(&InterSpaceMessageKind::Report), "report");
        assert_eq!(short_thread_id("abcdef123456"), "abcdef12");
        assert_eq!(short_thread_id("short"), "short");
        assert_eq!(space_badge_label("🚀", "Launch", "sp1"), "🚀 Launch");
        assert_eq!(space_badge_label("", "", "sp1"), "sp1");
    }
}
