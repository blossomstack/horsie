use std::collections::HashMap;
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
}

impl UserInboxState {
    pub fn replace_items(&mut self, items: Vec<UserInboxItem>, open_count: u64) {
        self.items = items;
        self.open_count = open_count;
        self.loading = false;
        self.error = None;
    }

    pub fn set_open_count(&mut self, open_count: u64) {
        self.open_count = open_count;
    }

    pub fn upsert_item(&mut self, updated: UserInboxItem) {
        if let Some(slot) = self.items.iter_mut().find(|item| item.id == updated.id) {
            *slot = updated;
        } else {
            self.items.push(updated);
        }
        self.open_count = self
            .items
            .iter()
            .filter(|item| matches!(item.status, UserInboxStatus::Open))
            .count() as u64;
        self.busy_item_id = None;
        self.error = None;
    }

    pub fn set_note_draft(&mut self, item_id: &str, text: String) {
        if text.is_empty() {
            self.note_drafts.remove(item_id);
        } else {
            self.note_drafts.insert(item_id.to_string(), text);
        }
    }

    pub fn take_note_draft(&mut self, item_id: &str) -> Option<String> {
        let draft = self.note_drafts.remove(item_id)?;
        let trimmed = draft.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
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
        assert_eq!(link_button_label("horsie://issue/TiAgent/120"), "Open Issue");
        assert_eq!(link_button_label("horsie://session/sess-1"), "Open Chat");
        assert_eq!(link_button_label("horsie://space/sp-1"), "Open Space");
        // Legacy ti:// links also map cleanly
        assert_eq!(link_button_label("ti://page/abc-123"), "Open Page");
        assert_eq!(link_button_label("ti://issue/TiAgent/120"), "Open Issue");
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
}
