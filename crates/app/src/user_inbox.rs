use std::collections::{HashMap, HashSet};
use chrono::{DateTime, Utc};
use horsie_api::user_inbox::{UserInboxItem, UserInboxKind, UserInboxStatus, UserInboxUrgency};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UserInboxStatusFilter {
    #[default]
    Open,
    Resolved,
}

impl UserInboxStatusFilter {
    #[cfg(test)]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Resolved => "resolved",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Resolved => "Resolved",
        }
    }

    pub fn matches(&self, status: &UserInboxStatus) -> bool {
        match self {
            Self::Open => matches!(status, UserInboxStatus::Open),
            Self::Resolved => matches!(status, UserInboxStatus::Done | UserInboxStatus::Dismissed),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrgencyTone {
    Red,
    Amber,
    Subtle,
    Muted,
}

#[derive(Debug, Clone, Default)]
pub struct UserInboxState {
    pub items: Vec<UserInboxItem>,
    pub open_count: u64,
    pub status_filter: UserInboxStatusFilter,
    pub space_filter: Option<String>,
    pub loading: bool,
    pub error: Option<String>,
    /// Active item ID whose inline note composer is currently expanded.
    pub active_note_item_id: Option<String>,
    /// Draft resolution notes keyed by inbox item ID.
    pub note_drafts: HashMap<String, String>,
    /// Item ID currently being mutated (resolve/reopen).
    pub busy_item_id: Option<String>,
    /// Approval item IDs whose command/arguments preview is expanded.
    pub expanded_approval_ids: HashSet<String>,
    /// Selected option IDs keyed by question inbox item ID.
    pub selected_question_options: HashMap<String, HashSet<String>>,
    /// Free-text draft answers keyed by question inbox item ID.
    pub question_drafts: HashMap<String, String>,
    /// Active question item ID currently bound to the shared free-text `InputState`.
    pub active_question_item_id: Option<String>,
    /// Question item ID whose saved draft is currently loaded into `user_inbox_question_input`.
    pub synced_question_input_item_id: Option<String>,
    /// Item IDs with an in-flight inline approval or question submission.
    pub submitting_item_ids: HashSet<String>,
}

impl UserInboxState {
    pub fn replace_items(&mut self, items: Vec<UserInboxItem>, open_count: u64) {
        let live_ids: HashSet<String> = items
            .iter()
            .filter(|item| {
                matches!(item.status, UserInboxStatus::Open)
                    && (item.pending_approval.is_some() || item.pending_question.is_some())
            })
            .map(|item| item.id.clone())
            .collect();
        self.expanded_approval_ids.retain(|id| live_ids.contains(id));
        self.selected_question_options
            .retain(|id, _| live_ids.contains(id));
        self.question_drafts.retain(|id, _| live_ids.contains(id));
        self.submitting_item_ids.retain(|id| live_ids.contains(id));
        self.items = items;
        self.open_count = open_count;
        self.loading = false;
        self.error = None;
        self.sync_active_question_item();
    }

    pub fn set_open_count(&mut self, open_count: u64) {
        self.open_count = open_count;
    }

    pub fn upsert_item(&mut self, updated: UserInboxItem) {
        let still_live = matches!(updated.status, UserInboxStatus::Open)
            && (updated.pending_approval.is_some() || updated.pending_question.is_some());
        let updated_id = updated.id.clone();
        if let Some(slot) = self.items.iter_mut().find(|item| item.id == updated.id) {
            *slot = updated;
        } else {
            self.items.push(updated);
        }
        if !still_live {
            self.clear_item_ephemeral_state(&updated_id);
        }
        self.open_count = self
            .items
            .iter()
            .filter(|item| matches!(item.status, UserInboxStatus::Open))
            .count() as u64;
        self.busy_item_id = None;
        self.error = None;
        self.sync_active_question_item();
    }

    pub fn clear_item_ephemeral_state(&mut self, item_id: &str) {
        self.expanded_approval_ids.remove(item_id);
        self.selected_question_options.remove(item_id);
        self.question_drafts.remove(item_id);
        self.submitting_item_ids.remove(item_id);
        self.note_drafts.remove(item_id);
        if self.active_note_item_id.as_deref() == Some(item_id) {
            self.active_note_item_id = None;
        }
        if self.active_question_item_id.as_deref() == Some(item_id) {
            self.active_question_item_id = None;
        }
        if self.synced_question_input_item_id.as_deref() == Some(item_id) {
            self.synced_question_input_item_id = None;
        }
    }

    pub fn sync_active_question_item(&mut self) {
        let is_valid = self
            .active_question_item_id
            .as_deref()
            .is_some_and(|active_id| {
                self.items.iter().any(|item| {
                    item.id == active_id
                        && matches!(item.status, UserInboxStatus::Open)
                        && item
                            .pending_question
                            .as_ref()
                            .is_some_and(|q| q.allow_freeform || q.options.is_empty())
                })
            });
        if !is_valid {
            self.active_question_item_id = self
                .items
                .iter()
                .find(|item| {
                    matches!(item.status, UserInboxStatus::Open)
                        && item
                            .pending_question
                            .as_ref()
                            .is_some_and(|q| q.allow_freeform || q.options.is_empty())
                })
                .map(|item| item.id.clone());
        }
    }

    pub fn toggle_approval_expanded(&mut self, item_id: &str) {
        if !self.expanded_approval_ids.remove(item_id) {
            self.expanded_approval_ids.insert(item_id.to_string());
        }
    }

    pub fn click_question_option(&mut self, item_id: &str, option_id: &str, allow_multiple: bool) {
        let selected = self
            .selected_question_options
            .entry(item_id.to_string())
            .or_default();
        if allow_multiple {
            if !selected.remove(option_id) {
                selected.insert(option_id.to_string());
            }
        } else if selected.contains(option_id) {
            selected.remove(option_id);
        } else {
            selected.clear();
            selected.insert(option_id.to_string());
        }
    }

    pub fn set_question_draft(&mut self, item_id: &str, text: String) {
        if text.is_empty() {
            self.question_drafts.remove(item_id);
        } else {
            self.question_drafts.insert(item_id.to_string(), text);
        }
    }

    pub fn question_draft(&self, item_id: &str) -> &str {
        self.question_drafts
            .get(item_id)
            .map(String::as_str)
            .unwrap_or("")
    }

    pub fn take_question_submission(&self, item_id: &str) -> (Vec<String>, Option<String>) {
        let selected: Vec<String> = self
            .selected_question_options
            .get(item_id)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();
        let freeform = self
            .question_drafts
            .get(item_id)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        (selected, freeform)
    }

    pub fn has_open_expiring_items(&self) -> bool {
        self.items.iter().any(|item| {
            matches!(item.status, UserInboxStatus::Open)
                && item.pending_approval.is_some()
                && item.expires_at.as_deref().is_some_and(|s| !s.trim().is_empty())
        })
    }

    pub fn set_note_draft(&mut self, item_id: &str, text: String) {
        if text.is_empty() {
            self.note_drafts.remove(item_id);
        } else {
            self.note_drafts.insert(item_id.to_string(), text);
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn take_note_draft(&mut self, item_id: &str) -> Option<String> {
        let draft = self.note_drafts.remove(item_id)?;
        let trimmed = draft.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    }

    /// Returns the trimmed note to submit for `item_id` **without** removing the draft, so a
    /// failed resolve keeps what the user typed.
    pub fn peek_note_submission(&self, item_id: &str) -> Option<String> {
        self.note_drafts
            .get(item_id)
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
    }

    /// Applies the outcome of resolving `item_id` with a note. Drops the draft and closes
    /// the editor on success. Keeps both on failure so the user can retry.
    pub fn finish_note_submission(&mut self, item_id: &str, succeeded: bool) {
        if !succeeded {
            return;
        }
        self.note_drafts.remove(item_id);
        if self.active_note_item_id.as_deref() == Some(item_id) {
            self.active_note_item_id = None;
        }
    }

    pub fn clear_space_filter_if_missing(&mut self, valid_space_ids: &[String]) -> bool {
        if let Some(ref fid) = self.space_filter {
            if !valid_space_ids.iter().any(|id| id == fid) {
                self.space_filter = None;
                return true;
            }
        }
        false
    }

    pub fn visible_items(&self) -> Vec<&UserInboxItem> {
        let mut out: Vec<&UserInboxItem> = self
            .items
            .iter()
            .filter(|item| self.status_filter.matches(&item.status))
            .filter(|item| match self.space_filter.as_deref() {
                None => true,
                Some(space_id) => item.space_id == space_id,
            })
            .collect();
        match self.status_filter {
            UserInboxStatusFilter::Open => {
                out.sort_by(|a, b| {
                    urgency_rank(&b.urgency)
                        .cmp(&urgency_rank(&a.urgency))
                        .then_with(|| b.created_at.cmp(&a.created_at))
                });
            }
            UserInboxStatusFilter::Resolved => {
                out.sort_by(|a, b| {
                    let a_ts = a.resolved_at.as_deref().unwrap_or(&a.updated_at);
                    let b_ts = b.resolved_at.as_deref().unwrap_or(&b.updated_at);
                    b_ts.cmp(a_ts)
                });
            }
        }
        out
    }

    pub fn has_open_urgent(&self) -> bool {
        self.items.iter().any(|item| {
            matches!(item.status, UserInboxStatus::Open)
                && matches!(item.urgency, UserInboxUrgency::Urgent)
        })
    }

    pub fn count_for_filter(&self, filter: UserInboxStatusFilter) -> usize {
        self.items
            .iter()
            .filter(|item| filter.matches(&item.status))
            .filter(|item| match self.space_filter.as_deref() {
                None => true,
                Some(space_id) => item.space_id == space_id,
            })
            .count()
    }
}

pub fn urgency_rank(urgency: &UserInboxUrgency) -> u8 {
    match urgency {
        UserInboxUrgency::Urgent => 3,
        UserInboxUrgency::High => 2,
        UserInboxUrgency::Normal => 1,
        UserInboxUrgency::Low => 0,
    }
}

pub fn urgency_label(urgency: &UserInboxUrgency) -> &'static str {
    match urgency {
        UserInboxUrgency::Urgent => "Urgent",
        UserInboxUrgency::High => "High",
        UserInboxUrgency::Normal => "Normal",
        UserInboxUrgency::Low => "Low",
    }
}

pub fn should_show_urgency_pill(urgency: &UserInboxUrgency) -> bool {
    matches!(urgency, UserInboxUrgency::Urgent | UserInboxUrgency::High)
}

pub fn urgency_tone(urgency: &UserInboxUrgency) -> UrgencyTone {
    match urgency {
        UserInboxUrgency::Urgent => UrgencyTone::Red,
        UserInboxUrgency::High => UrgencyTone::Amber,
        UserInboxUrgency::Normal => UrgencyTone::Subtle,
        UserInboxUrgency::Low => UrgencyTone::Muted,
    }
}

pub fn kind_label(kind: &UserInboxKind) -> &'static str {
    match kind {
        UserInboxKind::Decision => "Decision",
        UserInboxKind::Approval => "Approval",
        UserInboxKind::Credentials => "Credentials",
        UserInboxKind::Review => "Review",
        UserInboxKind::Action => "Action",
    }
}

pub fn status_label(status: &UserInboxStatus) -> &'static str {
    match status {
        UserInboxStatus::Open => "Open",
        UserInboxStatus::Done => "Done",
        UserInboxStatus::Dismissed => "Dismissed",
    }
}

pub fn link_button_label(link: &str) -> &'static str {
    let trimmed = link.trim();
    if trimmed.starts_with("horsie://page/") || trimmed.starts_with("ti://page/") {
        "Open Page"
    } else if trimmed.starts_with("horsie://issue/") || trimmed.starts_with("ti://issue/") {
        "Open Issue"
    } else if trimmed.starts_with("horsie://session/") || trimmed.starts_with("ti://session/") {
        "Open Chat"
    } else if trimmed.starts_with("horsie://space/") || trimmed.starts_with("ti://space/") {
        "Open Space"
    } else {
        "Open Link"
    }
}

/// Formats an RFC 3339 expiration timestamp as a compact live countdown label
/// (e.g. `"8m 42s left"`, `"42s left"`, or `"Timed out"` when elapsed).
pub fn format_remaining_countdown(expires_at: &str, now: DateTime<Utc>) -> Option<String> {
    let expires = DateTime::parse_from_rfc3339(expires_at.trim()).ok()?;
    let remaining_secs = (expires.with_timezone(&Utc) - now).num_seconds();
    if remaining_secs <= 0 {
        return Some("Timed out".to_string());
    }
    if remaining_secs < 60 {
        return Some(format!("{remaining_secs}s left"));
    }
    let mins = remaining_secs / 60;
    let secs = remaining_secs % 60;
    Some(format!("{mins}m {secs:02}s left"))
}

pub fn format_approval_args_preview(tool_name: &str, arguments: &serde_json::Value) -> String {
    if tool_name == "bash" {
        arguments
            .get("command")
            .and_then(|v| v.as_str())
            .map(|c| format!("$ {c}"))
            .unwrap_or_else(|| arguments.to_string())
    } else {
        serde_json::to_string_pretty(arguments).unwrap_or_else(|_| arguments.to_string())
    }
}

pub fn truncate_preview(text: &str, max_chars: usize) -> (String, bool) {
    let count = text.chars().count();
    if count <= max_chars {
        (text.to_string(), false)
    } else {
        let mut s: String = text.chars().take(max_chars).collect();
        s.push('…');
        (s, true)
    }
}

pub fn is_timed_out_note(note: Option<&str>) -> bool {
    matches!(note.map(str::trim), Some("Timed out"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_item(
        id: &str,
        space_id: &str,
        urgency: UserInboxUrgency,
        kind: UserInboxKind,
        status: UserInboxStatus,
        created_at: &str,
    ) -> UserInboxItem {
        UserInboxItem::new(
            id.to_string(),
            space_id.to_string(),
            Some("Test Space".to_string()),
            Some("🧪".to_string()),
            Some("bot-1".to_string()),
            Some("sess-1".to_string()),
            format!("Title {id}"),
            format!("Summary {id}"),
            kind,
            urgency,
            status,
            Some("ti://page/p1".to_string()),
            None,
            None,
            created_at.to_string(),
            created_at.to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
    }

    #[test]
    fn visible_items_filters_by_status_and_space_and_sorts_by_urgency() {
        let mut state = UserInboxState::default();
        state.replace_items(
            vec![
                sample_item(
                    "low",
                    "sp-a",
                    UserInboxUrgency::Low,
                    UserInboxKind::Action,
                    UserInboxStatus::Open,
                    "2026-12-29T10:00:00Z",
                ),
                sample_item(
                    "urgent",
                    "sp-b",
                    UserInboxUrgency::Urgent,
                    UserInboxKind::Approval,
                    UserInboxStatus::Open,
                    "2026-12-29T09:00:00Z",
                ),
                sample_item(
                    "high-older",
                    "sp-a",
                    UserInboxUrgency::High,
                    UserInboxKind::Decision,
                    UserInboxStatus::Open,
                    "2026-12-29T08:00:00Z",
                ),
                sample_item(
                    "done",
                    "sp-a",
                    UserInboxUrgency::Normal,
                    UserInboxKind::Review,
                    UserInboxStatus::Done,
                    "2026-12-29T11:00:00Z",
                ),
                sample_item(
                    "dismissed",
                    "sp-b",
                    UserInboxUrgency::Low,
                    UserInboxKind::Credentials,
                    UserInboxStatus::Dismissed,
                    "2026-12-29T12:00:00Z",
                ),
            ],
            3,
        );

        let open_ids: Vec<&str> = state.visible_items().iter().map(|i| i.id.as_str()).collect();
        assert_eq!(open_ids, vec!["urgent", "high-older", "low"]);

        state.space_filter = Some("sp-a".to_string());
        let sp_a_ids: Vec<&str> = state.visible_items().iter().map(|i| i.id.as_str()).collect();
        assert_eq!(sp_a_ids, vec!["high-older", "low"]);
        assert_eq!(state.count_for_filter(UserInboxStatusFilter::Open), 2);
        assert_eq!(state.count_for_filter(UserInboxStatusFilter::Resolved), 1);

        state.space_filter = None;
        state.status_filter = UserInboxStatusFilter::Resolved;
        let resolved_ids: Vec<&str> = state.visible_items().iter().map(|i| i.id.as_str()).collect();
        assert_eq!(resolved_ids, vec!["dismissed", "done"]);
    }

    #[test]
    fn badge_and_label_helpers_return_expected_values() {
        assert_eq!(urgency_label(&UserInboxUrgency::Urgent), "Urgent");
        assert_eq!(urgency_tone(&UserInboxUrgency::Urgent), UrgencyTone::Red);
        assert_eq!(urgency_label(&UserInboxUrgency::High), "High");
        assert_eq!(urgency_tone(&UserInboxUrgency::High), UrgencyTone::Amber);
        assert_eq!(urgency_label(&UserInboxUrgency::Normal), "Normal");
        assert_eq!(urgency_tone(&UserInboxUrgency::Normal), UrgencyTone::Subtle);
        assert_eq!(urgency_label(&UserInboxUrgency::Low), "Low");
        assert_eq!(urgency_tone(&UserInboxUrgency::Low), UrgencyTone::Muted);

        assert_eq!(kind_label(&UserInboxKind::Decision), "Decision");
        assert_eq!(kind_label(&UserInboxKind::Approval), "Approval");
        assert_eq!(kind_label(&UserInboxKind::Credentials), "Credentials");
        assert_eq!(kind_label(&UserInboxKind::Review), "Review");
        assert_eq!(kind_label(&UserInboxKind::Action), "Action");

        assert_eq!(status_label(&UserInboxStatus::Open), "Open");
        assert_eq!(status_label(&UserInboxStatus::Done), "Done");
        assert_eq!(status_label(&UserInboxStatus::Dismissed), "Dismissed");

        assert_eq!(link_button_label("horsie://page/abc-123"), "Open Page");
        assert_eq!(link_button_label("horsie://issue/HorsieDev/120"), "Open Issue");
        assert_eq!(link_button_label("horsie://session/sess-1"), "Open Chat");
        assert_eq!(link_button_label("horsie://space/sp-1"), "Open Space");
        // Legacy ti:// links also map cleanly
        assert_eq!(link_button_label("ti://page/abc-123"), "Open Page");
        assert_eq!(link_button_label("ti://issue/HorsieDev/120"), "Open Issue");
        assert_eq!(link_button_label("ti://session/sess-1"), "Open Chat");
        assert_eq!(link_button_label("ti://space/sp-1"), "Open Space");
        assert_eq!(link_button_label("https://example.com"), "Open Link");
    }

    #[test]
    fn upsert_item_and_note_draft_updates_state() {
        let mut state = UserInboxState::default();
        let item = sample_item(
            "a",
            "sp-a",
            UserInboxUrgency::High,
            UserInboxKind::Decision,
            UserInboxStatus::Open,
            "2026-12-29T10:00:00Z",
        );
        state.replace_items(vec![item.clone()], 1);
        assert_eq!(state.open_count, 1);

        state.set_note_draft("a", "  Ship it!  ".to_string());
        assert_eq!(state.take_note_draft("a"), Some("Ship it!".to_string()));
        assert_eq!(state.take_note_draft("a"), None);

        state.set_note_draft("a", "   ".to_string());
        assert_eq!(state.take_note_draft("a"), None);

        let mut resolved = item;
        resolved.status = UserInboxStatus::Done;
        resolved.resolution_note = Some("Ship it!".to_string());
        resolved.resolved_at = Some("2026-12-29T10:05:00Z".to_string());
        state.upsert_item(resolved);
        assert_eq!(state.open_count, 0);
        assert!(state.visible_items().is_empty());

        state.status_filter = UserInboxStatusFilter::Resolved;
        assert_eq!(state.visible_items().len(), 1);
        assert_eq!(
            state.visible_items()[0].resolution_note.as_deref(),
            Some("Ship it!")
        );

        assert_eq!(UserInboxStatusFilter::Open.as_str(), "open");
        assert_eq!(UserInboxStatusFilter::Resolved.as_str(), "resolved");
    }

    #[test]
    fn note_draft_survives_failed_resolve_and_clears_on_success() {
        let mut state = UserInboxState::default();
        state.active_note_item_id = Some("i1".into());
        state.set_note_draft("i1", "  ship it  ".into());

        assert_eq!(state.peek_note_submission("i1").as_deref(), Some("ship it"));
        // Peeking must not consume the draft.
        assert_eq!(state.peek_note_submission("i1").as_deref(), Some("ship it"));

        state.finish_note_submission("i1", false);
        assert_eq!(state.note_drafts.get("i1").map(String::as_str), Some("  ship it  "));
        assert_eq!(state.active_note_item_id.as_deref(), Some("i1"));

        state.finish_note_submission("i1", true);
        assert!(state.note_drafts.get("i1").is_none());
        assert!(state.active_note_item_id.is_none());

        state.set_note_draft("i2", "   ".into());
        assert_eq!(state.peek_note_submission("i2"), None);
    }

    #[test]
    fn clear_space_filter_if_missing_resets_stale_filter() {
        let mut state = UserInboxState::default();
        state.space_filter = Some("deleted".to_string());
        assert!(state.clear_space_filter_if_missing(&["sp-1".to_string()]));
        assert_eq!(state.space_filter, None);

        state.space_filter = Some("sp-1".to_string());
        assert!(!state.clear_space_filter_if_missing(&["sp-1".to_string()]));
        assert_eq!(state.space_filter.as_deref(), Some("sp-1"));
    }

    #[test]
    fn has_open_urgent_checks_only_open_urgent_items() {
        let mut state = UserInboxState::default();
        assert!(!state.has_open_urgent());

        state.replace_items(
            vec![
                sample_item(
                    "high",
                    "sp-a",
                    UserInboxUrgency::High,
                    UserInboxKind::Decision,
                    UserInboxStatus::Open,
                    "2026-12-29T10:00:00Z",
                ),
                sample_item(
                    "resolved-urgent",
                    "sp-a",
                    UserInboxUrgency::Urgent,
                    UserInboxKind::Approval,
                    UserInboxStatus::Done,
                    "2026-12-29T10:01:00Z",
                ),
            ],
            1,
        );
        assert!(!state.has_open_urgent());

        state.upsert_item(sample_item(
            "open-urgent",
            "sp-a",
            UserInboxUrgency::Urgent,
            UserInboxKind::Action,
            UserInboxStatus::Open,
            "2026-12-29T10:02:00Z",
        ));
        assert!(state.has_open_urgent());
    }

    #[test]
    fn should_show_urgency_pill_only_for_urgent_and_high() {
        assert!(should_show_urgency_pill(&UserInboxUrgency::Urgent));
        assert!(should_show_urgency_pill(&UserInboxUrgency::High));
        assert!(!should_show_urgency_pill(&UserInboxUrgency::Normal));
        assert!(!should_show_urgency_pill(&UserInboxUrgency::Low));
    }

    #[test]
    fn format_remaining_countdown_handles_minutes_seconds_and_expired() {
        let now = DateTime::parse_from_rfc3339("2026-12-30T19:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        assert_eq!(
            format_remaining_countdown("2026-12-30T19:08:42Z", now).as_deref(),
            Some("8m 42s left")
        );
        assert_eq!(
            format_remaining_countdown("2026-12-30T19:01:05Z", now).as_deref(),
            Some("1m 05s left")
        );
        assert_eq!(
            format_remaining_countdown("2026-12-30T19:00:42Z", now).as_deref(),
            Some("42s left")
        );
        assert_eq!(
            format_remaining_countdown("2026-12-30T19:00:00Z", now).as_deref(),
            Some("Timed out")
        );
        assert_eq!(
            format_remaining_countdown("2026-12-30T18:59:10Z", now).as_deref(),
            Some("Timed out")
        );
        assert_eq!(format_remaining_countdown("not-a-timestamp", now), None);
    }

    #[test]
    fn approval_preview_and_timed_out_note_helpers() {
        assert_eq!(
            format_approval_args_preview("bash", &serde_json::json!({"command": "echo hi"})),
            "$ echo hi"
        );
        assert_eq!(
            format_approval_args_preview("write_file", &serde_json::json!({"path": "a.txt"})),
            "{\n  \"path\": \"a.txt\"\n}"
        );
        assert_eq!(truncate_preview("short", 10), ("short".to_string(), false));
        assert_eq!(truncate_preview("abcdef", 3), ("abc…".to_string(), true));
        assert!(is_timed_out_note(Some("Timed out")));
        assert!(is_timed_out_note(Some("  Timed out  ")));
        assert!(!is_timed_out_note(Some("Approved later")));
        assert!(!is_timed_out_note(None));
    }

    #[test]
    fn inline_question_and_approval_ephemeral_state_clears_on_dismiss() {
        let mut state = UserInboxState::default();
        let mut item = sample_item(
            "q1",
            "sp-a",
            UserInboxUrgency::High,
            UserInboxKind::Decision,
            UserInboxStatus::Open,
            "2026-12-30T19:00:00Z",
        );
        item.pending_question = Some(horsie_api::sessions::QuestionRequest::new(
            "req-q1".to_string(),
            "sess-1".to_string(),
            "tc-1".to_string(),
            "Pick one".to_string(),
            vec![],
            false,
            true,
        ));
        state.replace_items(vec![item.clone()], 1);
        assert_eq!(state.active_question_item_id.as_deref(), Some("q1"));

        state.click_question_option("q1", "opt-a", false);
        state.click_question_option("q1", "opt-b", false);
        assert_eq!(state.take_question_submission("q1").0, vec!["opt-b".to_string()]);

        state.click_question_option("q1", "opt-a", true);
        let (multi, _) = state.take_question_submission("q1");
        assert_eq!(multi.len(), 2);

        state.set_question_draft("q1", "  custom answer  ".to_string());
        assert_eq!(
            state.take_question_submission("q1").1,
            Some("custom answer".to_string())
        );

        state.toggle_approval_expanded("q1");
        assert!(state.expanded_approval_ids.contains("q1"));
        state.submitting_item_ids.insert("q1".to_string());

        item.status = UserInboxStatus::Dismissed;
        item.pending_question = None;
        item.resolution_note = Some("Answered".to_string());
        state.upsert_item(item);

        assert!(!state.expanded_approval_ids.contains("q1"));
        assert!(!state.selected_question_options.contains_key("q1"));
        assert!(!state.question_drafts.contains_key("q1"));
        assert!(!state.submitting_item_ids.contains("q1"));
        assert_eq!(state.active_question_item_id, None);
    }

    #[test]
    fn active_question_shifts_and_preserves_next_draft_on_dismiss() {
        let mut state = UserInboxState::default();
        let make_q = |id: &str, created_at: &str| {
            let mut item = sample_item(
                id,
                "sp-a",
                UserInboxUrgency::High,
                UserInboxKind::Decision,
                UserInboxStatus::Open,
                created_at,
            );
            item.pending_question = Some(horsie_api::sessions::QuestionRequest::new(
                format!("req-{id}"),
                "sess-1".to_string(),
                format!("tc-{id}"),
                format!("Prompt {id}"),
                vec![],
                false,
                true,
            ));
            item
        };

        let mut q1 = make_q("q1", "2026-12-30T19:00:00Z");
        let q2 = make_q("q2", "2026-12-30T19:01:00Z");
        state.replace_items(vec![q1.clone(), q2], 2);
        assert_eq!(state.active_question_item_id.as_deref(), Some("q1"));

        state.synced_question_input_item_id = Some("q1".to_string());
        state.set_question_draft("q1", "draft for q1".to_string());
        state.set_question_draft("q2", "draft for q2".to_string());

        q1.status = UserInboxStatus::Dismissed;
        q1.pending_question = None;
        state.upsert_item(q1);

        assert_eq!(state.active_question_item_id.as_deref(), Some("q2"));
        assert_eq!(state.synced_question_input_item_id, None);
        assert_eq!(state.question_draft("q1"), "");
        assert_eq!(state.question_draft("q2"), "draft for q2");
    }
}
