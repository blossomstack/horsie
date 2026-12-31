use crate::protocol::{
    IssueSnapshot, SessionSnapshot, SpaceSnapshot, StateSnapshot, UserInboxSnapshot, ViewKind,
};
use chrono::Utc;
use std::collections::HashMap;
use horsie_api::bots::BotSummary;
use horsie_api::common::Role;
use horsie_api::events::ServerEvent;
use horsie_api::issues::{Issue, IssueDetail, IssueStatus};
use horsie_api::pages::{
    ChoiceBlock, ChoiceKind, Page, PageBlock, PageBlockResponse, PageResponseEntry, PageSection,
    PageSummary,
};
use horsie_api::sessions::{
    ApprovalRequest, ContentBlock, Message, QuestionRequest, Session, SessionUsageSummary,
    SessionViewResponse, TextBlock,
};
use horsie_api::spaces::{Space, SpaceViewResponse};
use horsie_api::user_inbox::{UserInboxItem, UserInboxStatus, UserInboxUrgency};
use horsie_client::ConnectionState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IssueStatusFilter {
    #[default]
    All,
    Todo,
    InProgress,
    Review,
    Done,
}

impl IssueStatusFilter {
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Todo,
            Self::Todo => Self::InProgress,
            Self::InProgress => Self::Review,
            Self::Review => Self::Done,
            Self::Done => Self::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Todo => "Todo",
            Self::InProgress => "In Progress",
            Self::Review => "Review",
            Self::Done => "Done",
        }
    }

    pub fn matches(self, status: &IssueStatus) -> bool {
        match self {
            Self::All => true,
            Self::Todo => matches!(status, IssueStatus::Todo),
            Self::InProgress => matches!(status, IssueStatus::InProgress),
            Self::Review => matches!(status, IssueStatus::Review),
            Self::Done => matches!(status, IssueStatus::Done),
        }
    }
}

pub fn next_issue_status(status: &IssueStatus) -> IssueStatus {
    match status {
        IssueStatus::Todo => IssueStatus::InProgress,
        IssueStatus::InProgress => IssueStatus::Review,
        IssueStatus::Review => IssueStatus::Done,
        IssueStatus::Done => IssueStatus::Todo,
    }
}

pub fn issue_status_label(status: &IssueStatus) -> &'static str {
    match status {
        IssueStatus::Todo => "todo",
        IssueStatus::InProgress => "in progress",
        IssueStatus::Review => "review",
        IssueStatus::Done => "done",
    }
}

#[derive(Debug, Clone, Default)]
pub struct CachedSpace {
    pub bots: Vec<BotSummary>,
    pub sessions: Vec<Session>,
    pub issues: Vec<Issue>,
    pub open_issue_count: u64,
    pub issues_loaded: bool,
    pub pages: Vec<PageSummary>,
    pub pages_loaded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InboxFilter {
    #[default]
    Open,
    Resolved,
    All,
}

impl InboxFilter {
    pub fn next(self) -> Self {
        match self {
            Self::Open => Self::Resolved,
            Self::Resolved => Self::All,
            Self::All => Self::Open,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Resolved => "Resolved",
            Self::All => "All",
        }
    }

    pub fn matches(self, status: &UserInboxStatus) -> bool {
        match self {
            Self::Open => matches!(status, UserInboxStatus::Open),
            Self::Resolved => matches!(status, UserInboxStatus::Done | UserInboxStatus::Dismissed),
            Self::All => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Normal,
    Compose,
    CommandBar,
    NewSessionPrompt,
    NewIssuePrompt,
    QuestionPrompt,
    PageTextPrompt,
    InboxNotePrompt,
}

/// Follow-up work requested by the SSE reducer (executed asynchronously by the runtime).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseFollowUp {
    None,
    RefreshSpaces,
    RefreshSpace(String),
    RefreshIssues(String),
    RefreshPages(String),
    RefreshUserInbox,
    RefreshActiveSession,
}

pub struct AppState {
    pub server_url: String,
    pub connection: ConnectionState,
    pub active_view: ViewKind,

    pub spaces: Vec<Space>,
    pub space_cache: HashMap<String, CachedSpace>,

    pub active_space_id: Option<String>,
    pub active_session_id: Option<String>,
    pub active_session_is_maintainer: bool,

    pub active_session: Option<Session>,
    pub messages: Vec<Message>,
    pub usage: Option<SessionUsageSummary>,
    pub pending_question: Option<QuestionRequest>,
    pub selected_question_options: Vec<String>,
    pub pending_approval: Option<ApprovalRequest>,
    pub active_session_running: bool,

    pub streaming_text: String,
    pub streaming_thinking: String,
    pub active_tool_calls: Vec<String>,
    pub show_thinking: bool,
    pub show_help: bool,
    pub spinner_frame: usize,

    pub selected_index: usize,
    pub scroll_from_bottom: u16,

    // Issues detail & filter state
    pub issue_filter: IssueStatusFilter,
    pub active_issue_detail: Option<IssueDetail>,
    pub detail_scroll: u16,

    // Sessions archive filter
    pub show_archived_sessions: bool,

    // Pages viewer state
    pub pages_unavailable: bool,
    pub pages_return_view: ViewKind,
    pub active_page: Option<Page>,
    pub page_section_index: usize,
    pub page_selected_choice: usize,
    pub page_drafts: HashMap<String, PageBlockResponse>,
    pub page_scroll: u16,
    pub page_text_target_block_id: Option<String>,
    pub page_text_is_note: bool,

    // User Inbox ("For Me") state
    pub user_inbox_items: Vec<UserInboxItem>,
    pub user_inbox_open_count: u64,
    pub inbox_filter: InboxFilter,
    pub inbox_space_only: bool,
    pub inbox_unavailable: bool,
    pub inbox_note_target_id: Option<String>,

    pub input_mode: InputMode,
    pub input_buffer: String,
    /// Character index (not byte index) within `input_buffer`.
    pub input_cursor: usize,
    pub status_notice: Option<String>,
    pub updated_at: String,
}

impl AppState {
    pub fn new(server_url: String) -> Self {
        Self {
            server_url,
            connection: ConnectionState::Reconnecting {
                attempt: 0,
                reason: "connecting".to_string(),
            },
            active_view: ViewKind::SpacesList,
            spaces: Vec::new(),
            space_cache: HashMap::new(),
            active_space_id: None,
            active_session_id: None,
            active_session_is_maintainer: false,
            active_session: None,
            messages: Vec::new(),
            usage: None,
            pending_question: None,
            selected_question_options: Vec::new(),
            pending_approval: None,
            active_session_running: false,
            streaming_text: String::new(),
            streaming_thinking: String::new(),
            active_tool_calls: Vec::new(),
            show_thinking: false,
            show_help: false,
            spinner_frame: 0,
            selected_index: 0,
            scroll_from_bottom: 0,
            issue_filter: IssueStatusFilter::All,
            active_issue_detail: None,
            detail_scroll: 0,
            show_archived_sessions: false,
            pages_unavailable: false,
            pages_return_view: ViewKind::SpacesList,
            active_page: None,
            page_section_index: 0,
            page_selected_choice: 0,
            page_drafts: HashMap::new(),
            page_scroll: 0,
            page_text_target_block_id: None,
            page_text_is_note: false,
            user_inbox_items: Vec::new(),
            user_inbox_open_count: 0,
            inbox_filter: InboxFilter::Open,
            inbox_space_only: false,
            inbox_unavailable: false,
            inbox_note_target_id: None,
            input_mode: InputMode::Normal,
            input_buffer: String::new(),
            input_cursor: 0,
            status_notice: None,
            updated_at: Utc::now().to_rfc3339(),
        }
    }

    pub fn touch(&mut self) {
        self.updated_at = Utc::now().to_rfc3339();
    }

    pub fn set_notice(&mut self, msg: impl Into<String>) {
        self.status_notice = Some(msg.into());
        self.touch();
    }

    pub fn set_connection(&mut self, conn: ConnectionState) {
        self.connection = conn;
        self.touch();
    }

    // -------------------------------------------------------------------------
    // UTF-8 safe composer / prompt editing helpers
    // -------------------------------------------------------------------------

    fn char_to_byte_idx(&self, char_idx: usize) -> usize {
        self.input_buffer
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.input_buffer.len())
    }

    pub fn input_char_len(&self) -> usize {
        self.input_buffer.chars().count()
    }

    pub fn clear_input(&mut self) {
        self.input_buffer.clear();
        self.input_cursor = 0;
    }

    pub fn set_input(&mut self, text: String) {
        self.input_cursor = text.chars().count();
        self.input_buffer = text;
    }

    pub fn input_insert_char(&mut self, c: char) {
        let byte_idx = self.char_to_byte_idx(self.input_cursor);
        self.input_buffer.insert(byte_idx, c);
        self.input_cursor += 1;
    }

    pub fn input_backspace(&mut self) {
        if self.input_cursor == 0 {
            return;
        }
        let end = self.char_to_byte_idx(self.input_cursor);
        let start = self.char_to_byte_idx(self.input_cursor - 1);
        self.input_buffer.replace_range(start..end, "");
        self.input_cursor -= 1;
    }

    pub fn input_delete(&mut self) {
        let len = self.input_char_len();
        if self.input_cursor >= len {
            return;
        }
        let start = self.char_to_byte_idx(self.input_cursor);
        let end = self.char_to_byte_idx(self.input_cursor + 1);
        self.input_buffer.replace_range(start..end, "");
    }

    pub fn input_delete_word(&mut self) {
        if self.input_cursor == 0 {
            return;
        }
        let chars: Vec<char> = self.input_buffer.chars().collect();
        let mut target = self.input_cursor;
        while target > 0 && chars[target - 1].is_whitespace() {
            target -= 1;
        }
        while target > 0 && !chars[target - 1].is_whitespace() {
            target -= 1;
        }
        let start = self.char_to_byte_idx(target);
        let end = self.char_to_byte_idx(self.input_cursor);
        self.input_buffer.replace_range(start..end, "");
        self.input_cursor = target;
    }

    pub fn input_move_left(&mut self) {
        self.input_cursor = self.input_cursor.saturating_sub(1);
    }

    pub fn input_move_right(&mut self) {
        let len = self.input_char_len();
        if self.input_cursor < len {
            self.input_cursor += 1;
        }
    }

    pub fn input_move_home(&mut self) {
        self.input_cursor = 0;
    }

    pub fn input_move_end(&mut self) {
        self.input_cursor = self.input_char_len();
    }

    pub fn toggle_question_option(&mut self, option_id: &str) {
        if let Some(pos) = self
            .selected_question_options
            .iter()
            .position(|id| id == option_id)
        {
            self.selected_question_options.remove(pos);
        } else {
            self.selected_question_options.push(option_id.to_string());
        }
        self.touch();
    }

    // -------------------------------------------------------------------------
    // Optimistic message helpers
    // -------------------------------------------------------------------------

    pub fn push_optimistic_user_message(&mut self, id: String, text: String) {
        if self.messages.iter().any(|m| m.id == id) {
            return;
        }
        let msg = Message::new(
            id,
            Role::User,
            vec![ContentBlock::Text(TextBlock::new(text))],
            Utc::now().to_rfc3339(),
            None,
            None,
        );
        self.messages.push(msg);
        self.scroll_from_bottom = 0;
        self.touch();
    }

    pub fn remove_message_by_id(&mut self, id: &str) {
        self.messages.retain(|m| m.id != id);
        self.touch();
    }

    // -------------------------------------------------------------------------
    // Server state reducers
    // -------------------------------------------------------------------------

    pub fn apply_spaces(&mut self, spaces: Vec<Space>) {
        self.spaces = spaces;
        if self.active_space_id.is_none()
            && let Some(first) = self.spaces.first()
        {
            self.active_space_id = Some(first.id.clone());
        }
        self.touch();
    }

    pub fn apply_space_view(&mut self, view: SpaceViewResponse) {
        self.spaces = view.spaces;
        let entry = self
            .space_cache
            .entry(view.active_space_id.clone())
            .or_default();
        entry.bots = view.bots;
        entry.sessions = view.sessions;
        entry.open_issue_count = view.open_issue_count;
        self.touch();
    }

    pub fn apply_space_issues(&mut self, space_id: &str, issues: Vec<Issue>) {
        let open_count = issues
            .iter()
            .filter(|i| i.status != horsie_api::issues::IssueStatus::Done)
            .count() as u64;
        let entry = self.space_cache.entry(space_id.to_string()).or_default();
        entry.issues = issues;
        entry.open_issue_count = open_count;
        entry.issues_loaded = true;
        self.touch();
    }

    pub fn apply_session_view(&mut self, view: SessionViewResponse, is_maintainer: bool) {
        self.active_session_id = Some(view.session.id.clone());
        self.active_space_id = Some(view.session.space_id.clone());
        self.active_session_is_maintainer = is_maintainer;
        self.active_session_running = view.session.is_running;
        self.active_session = Some(view.session);
        self.messages = view.messages;
        self.usage = Some(view.usage);
        self.pending_question = view.pending_question;
        self.selected_question_options.clear();
        self.pending_approval = view.pending_approval;
        self.streaming_text.clear();
        self.streaming_thinking.clear();
        self.active_tool_calls.clear();
        self.scroll_from_bottom = 0;
        self.active_view = if is_maintainer {
            ViewKind::MaintainerSession
        } else {
            ViewKind::RegularSession
        };
        self.touch();
    }

    /// Resolve a space query by exact ID, exact case-insensitive name, or prefix.
    pub fn resolve_space_id(&self, query: &str) -> Option<String> {
        let q = query.trim();
        if q.is_empty() {
            return self.active_space_id.clone();
        }
        if let Some(s) = self.spaces.iter().find(|s| s.id == q) {
            return Some(s.id.clone());
        }
        let lower = q.to_lowercase();
        if let Some(s) = self.spaces.iter().find(|s| s.name.to_lowercase() == lower) {
            return Some(s.id.clone());
        }
        if let Some(s) = self
            .spaces
            .iter()
            .find(|s| s.name.to_lowercase().starts_with(&lower) || s.id.starts_with(q))
        {
            return Some(s.id.clone());
        }
        self.spaces
            .iter()
            .find(|s| s.name.to_lowercase().contains(&lower))
            .map(|s| s.id.clone())
    }

    pub fn active_space(&self) -> Option<&Space> {
        let id = self.active_space_id.as_deref()?;
        self.spaces.iter().find(|s| s.id == id)
    }

    pub fn maintainer_bot_for(&self, space_id: &str) -> Option<&BotSummary> {
        self.space_cache.get(space_id)?.bots.first()
    }

    pub fn is_maintainer_session(&self, session_id: &str) -> bool {
        self.space_cache.values().any(|cached| {
            cached
                .bots
                .iter()
                .any(|b| b.bot.session_id == session_id)
        })
    }

    pub fn active_space_sessions(&self) -> &[Session] {
        self.active_space_id
            .as_deref()
            .and_then(|id| self.space_cache.get(id))
            .map(|c| c.sessions.as_slice())
            .unwrap_or(&[])
    }

    pub fn active_space_issues(&self) -> &[Issue] {
        self.active_space_id
            .as_deref()
            .and_then(|id| self.space_cache.get(id))
            .map(|c| c.issues.as_slice())
            .unwrap_or(&[])
    }

    pub fn filtered_issues(&self) -> Vec<&Issue> {
        self.active_space_issues()
            .iter()
            .filter(|i| self.issue_filter.matches(&i.status))
            .collect()
    }

    pub fn cycle_issue_filter(&mut self) -> IssueStatusFilter {
        self.issue_filter = self.issue_filter.next();
        self.selected_index = 0;
        self.touch();
        self.issue_filter
    }

    pub fn visible_sessions(&self) -> Vec<&Session> {
        self.active_space_sessions()
            .iter()
            .filter(|s| self.show_archived_sessions || s.archived_at.is_none())
            .collect()
    }

    pub fn apply_space_pages(&mut self, space_id: &str, pages: Vec<PageSummary>) {
        let entry = self.space_cache.entry(space_id.to_string()).or_default();
        entry.pages = pages;
        entry.pages_loaded = true;
        self.touch();
    }

    pub fn active_space_pages(&self) -> &[PageSummary] {
        self.active_space_id
            .as_deref()
            .and_then(|id| self.space_cache.get(id))
            .map(|c| c.pages.as_slice())
            .unwrap_or(&[])
    }

    pub fn apply_active_page(&mut self, page: Page) {
        let same_page = self
            .active_page
            .as_ref()
            .is_some_and(|p| p.id == page.id);
        let mut drafts = HashMap::new();
        for entry in &page.responses {
            drafts.insert(entry.block_id.clone(), entry.response.clone());
        }
        self.page_drafts = drafts;
        if !same_page {
            self.page_section_index = 0;
            self.page_selected_choice = 0;
            self.page_scroll = 0;
        } else {
            let max_sec = page.sections.len().saturating_sub(1);
            self.page_section_index = self.page_section_index.min(max_sec);
            let choice_count = page
                .sections
                .get(self.page_section_index)
                .map(|s| {
                    s.blocks
                        .iter()
                        .filter(|b| matches!(b, PageBlock::Choice(_)))
                        .count()
                })
                .unwrap_or(0);
            self.page_selected_choice = if choice_count == 0 {
                0
            } else {
                self.page_selected_choice.min(choice_count - 1)
            };
        }
        self.active_page = Some(page);
        self.touch();
    }

    pub fn current_page_section(&self) -> Option<&PageSection> {
        let page = self.active_page.as_ref()?;
        page.sections.get(self.page_section_index)
    }

    pub fn current_section_choice_blocks(&self) -> Vec<&ChoiceBlock> {
        let Some(section) = self.current_page_section() else {
            return Vec::new();
        };
        section
            .blocks
            .iter()
            .filter_map(|b| match b {
                PageBlock::Choice(c) => Some(c),
                _ => None,
            })
            .collect()
    }

    pub fn selected_choice_block(&self) -> Option<&ChoiceBlock> {
        let choices = self.current_section_choice_blocks();
        choices.get(self.page_selected_choice).copied()
    }

    fn is_choice_answered(resp: Option<&PageBlockResponse>, kind: &ChoiceKind) -> bool {
        let Some(r) = resp else {
            return false;
        };
        match kind {
            ChoiceKind::Single | ChoiceKind::Multi => {
                r.selected.as_ref().is_some_and(|v| !v.is_empty())
            }
            ChoiceKind::Confirm => r.confirmed.is_some(),
            ChoiceKind::Text => r.text.as_deref().is_some_and(|t| !t.trim().is_empty()),
        }
    }

    pub fn page_set_single_option(&mut self, block_id: &str, option_id: &str) {
        let entry = self
            .page_drafts
            .entry(block_id.to_string())
            .or_insert_with(|| PageBlockResponse::new(None, None, None, None, None));
        entry.selected = Some(vec![option_id.to_string()]);
        entry.updated_at = Some(Utc::now().to_rfc3339());
        self.touch();
    }

    pub fn page_toggle_multi_option(&mut self, block_id: &str, option_id: &str) {
        let entry = self
            .page_drafts
            .entry(block_id.to_string())
            .or_insert_with(|| PageBlockResponse::new(None, None, None, None, None));
        let mut selected = entry.selected.take().unwrap_or_default();
        if let Some(pos) = selected.iter().position(|id| id == option_id) {
            selected.remove(pos);
        } else {
            selected.push(option_id.to_string());
        }
        entry.selected = if selected.is_empty() {
            None
        } else {
            Some(selected)
        };
        entry.updated_at = Some(Utc::now().to_rfc3339());
        self.touch();
    }

    pub fn page_set_confirm(&mut self, block_id: &str, value: bool) {
        let entry = self
            .page_drafts
            .entry(block_id.to_string())
            .or_insert_with(|| PageBlockResponse::new(None, None, None, None, None));
        entry.confirmed = Some(value);
        entry.updated_at = Some(Utc::now().to_rfc3339());
        self.touch();
    }

    pub fn page_set_text(&mut self, block_id: &str, text: String) {
        let entry = self
            .page_drafts
            .entry(block_id.to_string())
            .or_insert_with(|| PageBlockResponse::new(None, None, None, None, None));
        entry.text = if text.trim().is_empty() {
            None
        } else {
            Some(text)
        };
        entry.updated_at = Some(Utc::now().to_rfc3339());
        self.touch();
    }

    pub fn page_set_note(&mut self, block_id: &str, note: String) {
        let entry = self
            .page_drafts
            .entry(block_id.to_string())
            .or_insert_with(|| PageBlockResponse::new(None, None, None, None, None));
        entry.note = if note.trim().is_empty() {
            None
        } else {
            Some(note)
        };
        entry.updated_at = Some(Utc::now().to_rfc3339());
        self.touch();
    }

    /// Fill unanswered choice blocks across all sections using their default options.
    /// Does not overwrite existing draft answers and does not auto-submit.
    pub fn page_use_defaults(&mut self) -> usize {
        let Some(page) = self.active_page.as_ref() else {
            return 0;
        };
        let mut to_fill: Vec<(String, Vec<String>)> = Vec::new();
        for section in &page.sections {
            for block in &section.blocks {
                if let PageBlock::Choice(choice) = block {
                    let existing = self.page_drafts.get(&choice.id);
                    if Self::is_choice_answered(existing, &choice.kind) {
                        continue;
                    }
                    let defaults: Vec<String> = choice
                        .options
                        .iter()
                        .filter(|o| o.default)
                        .map(|o| o.id.clone())
                        .collect();
                    match choice.kind {
                        ChoiceKind::Single => {
                            if let Some(first) = defaults.into_iter().next() {
                                to_fill.push((choice.id.clone(), vec![first]));
                            }
                        }
                        ChoiceKind::Multi => {
                            if !defaults.is_empty() {
                                to_fill.push((choice.id.clone(), defaults));
                            }
                        }
                        ChoiceKind::Confirm | ChoiceKind::Text => {}
                    }
                }
            }
        }
        let count = to_fill.len();
        let now = Utc::now().to_rfc3339();
        for (block_id, selected) in to_fill {
            let entry = self
                .page_drafts
                .entry(block_id)
                .or_insert_with(|| PageBlockResponse::new(None, None, None, None, None));
            entry.selected = Some(selected);
            entry.updated_at = Some(now.clone());
        }
        if count > 0 {
            self.touch();
        }
        count
    }

    pub fn page_draft_entries(&self) -> Vec<PageResponseEntry> {
        let mut entries: Vec<PageResponseEntry> = self
            .page_drafts
            .iter()
            .map(|(block_id, resp)| PageResponseEntry::new(block_id.clone(), resp.clone()))
            .collect();
        entries.sort_by(|a, b| a.block_id.cmp(&b.block_id));
        entries
    }

    pub fn apply_sse_event(&mut self, event: ServerEvent) -> SseFollowUp {
        let is_active = |sid: &str, active: &Option<String>| {
            active.as_deref().is_some_and(|a| a == sid)
        };

        let follow_up = match event {
            ServerEvent::TurnStart(ev) => {
                if is_active(&ev.session_id, &self.active_session_id) {
                    self.active_session_running = true;
                    self.streaming_text.clear();
                    self.streaming_thinking.clear();
                    self.active_tool_calls.clear();
                }
                self.mark_session_running(&ev.session_id, true);
                SseFollowUp::None
            }
            ServerEvent::TextDelta(ev) => {
                if is_active(&ev.session_id, &self.active_session_id) {
                    self.streaming_text.push_str(&ev.delta);
                }
                SseFollowUp::None
            }
            ServerEvent::ThinkingDelta(ev) => {
                if is_active(&ev.session_id, &self.active_session_id) {
                    self.streaming_thinking.push_str(&ev.delta);
                }
                SseFollowUp::None
            }
            ServerEvent::ToolCallStarted(ev) => {
                if is_active(&ev.session_id, &self.active_session_id) {
                    self.active_tool_calls.push(ev.call.name);
                }
                SseFollowUp::None
            }
            ServerEvent::ToolCallFinished(ev) => {
                if is_active(&ev.session_id, &self.active_session_id)
                    && let Some(pos) = self
                        .active_tool_calls
                        .iter()
                        .position(|n| n == &ev.result.tool_name)
                {
                    self.active_tool_calls.remove(pos);
                }
                SseFollowUp::None
            }
            ServerEvent::MessageAdded(ev) => {
                if is_active(&ev.session_id, &self.active_session_id) {
                    if let Some(existing) =
                        self.messages.iter_mut().find(|m| m.id == ev.message.id)
                    {
                        *existing = ev.message;
                    } else {
                        self.messages.push(ev.message);
                    }
                    self.streaming_text.clear();
                    self.streaming_thinking.clear();
                }
                SseFollowUp::None
            }
            ServerEvent::QuestionAsked(ev) => {
                if is_active(&ev.request.session_id, &self.active_session_id) {
                    let allow_freeform = ev.request.allow_freeform;
                    self.pending_question = Some(ev.request);
                    self.selected_question_options.clear();
                    let notice = if allow_freeform {
                        "Agent is asking a question — press 1-9 or 'a' to answer"
                    } else {
                        "Agent is asking a question — press 1-9 to answer"
                    };
                    self.set_notice(notice);
                }
                SseFollowUp::None
            }
            ServerEvent::QuestionAnswered(ev) => {
                if is_active(&ev.session_id, &self.active_session_id) {
                    self.pending_question = None;
                    self.selected_question_options.clear();
                }
                SseFollowUp::None
            }
            ServerEvent::ApprovalRequested(ev) => {
                if is_active(&ev.request.session_id, &self.active_session_id) {
                    self.pending_approval = Some(ev.request);
                    self.set_notice(
                        "Tool approval needed — y: allow once, s: allow session, n: deny",
                    );
                }
                SseFollowUp::None
            }
            ServerEvent::ApprovalResolved(ev) => {
                if is_active(&ev.session_id, &self.active_session_id) {
                    self.pending_approval = None;
                }
                SseFollowUp::None
            }
            ServerEvent::Interrupted(ev) => {
                if is_active(&ev.session_id, &self.active_session_id) {
                    self.active_session_running = false;
                    self.streaming_text.clear();
                    self.streaming_thinking.clear();
                    self.active_tool_calls.clear();
                    self.set_notice("Turn interrupted");
                }
                self.mark_session_running(&ev.session_id, false);
                SseFollowUp::None
            }
            ServerEvent::TurnEnd(ev) => {
                let active_match = is_active(&ev.session_id, &self.active_session_id);
                if active_match {
                    self.active_session_running = false;
                    self.streaming_text.clear();
                    self.streaming_thinking.clear();
                    self.active_tool_calls.clear();
                }
                self.mark_session_running(&ev.session_id, false);
                if active_match {
                    SseFollowUp::RefreshActiveSession
                } else {
                    SseFollowUp::None
                }
            }
            ServerEvent::Error(ev) => {
                if is_active(&ev.session_id, &self.active_session_id) {
                    self.active_session_running = false;
                    self.set_notice(format!("Agent error: {}", ev.message));
                }
                self.mark_session_running(&ev.session_id, false);
                SseFollowUp::None
            }
            ServerEvent::SpacesUpdated(_) => SseFollowUp::RefreshSpaces,
            ServerEvent::SessionsUpdated(p) => {
                match p.space_id.or_else(|| self.active_space_id.clone()) {
                    Some(sid) => SseFollowUp::RefreshSpace(sid),
                    None => SseFollowUp::RefreshSpaces,
                }
            }
            ServerEvent::SessionUpdated(ev) => {
                let entry = self
                    .space_cache
                    .entry(ev.session.space_id.clone())
                    .or_default();
                if let Some(existing) = entry.sessions.iter_mut().find(|s| s.id == ev.session.id) {
                    *existing = ev.session.clone();
                } else {
                    entry.sessions.insert(0, ev.session.clone());
                }
                if is_active(&ev.session.id, &self.active_session_id) {
                    self.active_session_running = ev.session.is_running;
                    self.active_session = Some(ev.session);
                }
                SseFollowUp::None
            }
            ServerEvent::SessionDeleted(ev) => {
                if let Some(entry) = self.space_cache.get_mut(&ev.space_id) {
                    entry.sessions.retain(|s| s.id != ev.session_id);
                }
                SseFollowUp::None
            }
            ServerEvent::IssuesUpdated(p) => {
                match p.space_id.or_else(|| self.active_space_id.clone()) {
                    Some(sid) => SseFollowUp::RefreshIssues(sid),
                    None => SseFollowUp::None,
                }
            }
            ServerEvent::IssueUpdated(ev) => {
                if let Some(ref mut detail) = self.active_issue_detail
                    && detail.issue.id == ev.issue.id
                {
                    detail.issue = ev.issue.clone();
                }
                let entry = self
                    .space_cache
                    .entry(ev.issue.space_id.clone())
                    .or_default();
                if let Some(existing) = entry.issues.iter_mut().find(|i| i.id == ev.issue.id) {
                    *existing = ev.issue;
                } else {
                    entry.issues.insert(0, ev.issue);
                }
                entry.open_issue_count = entry
                    .issues
                    .iter()
                    .filter(|i| i.status != horsie_api::issues::IssueStatus::Done)
                    .count() as u64;
                if self.active_view == ViewKind::IssuesList {
                    let max_idx = self.filtered_issues().len().saturating_sub(1);
                    self.selected_index = self.selected_index.min(max_idx);
                }
                SseFollowUp::None
            }
            ServerEvent::IssueDeleted(ev) => {
                let closed_open_detail = self
                    .active_issue_detail
                    .as_ref()
                    .is_some_and(|d| d.issue.id == ev.issue_id);
                if closed_open_detail {
                    self.active_issue_detail = None;
                    if self.active_view == ViewKind::IssueDetail {
                        self.active_view = ViewKind::IssuesList;
                        self.detail_scroll = 0;
                        self.status_notice = Some("Issue was deleted".to_string());
                    }
                }
                if let Some(entry) = self.space_cache.get_mut(&ev.space_id) {
                    entry.issues.retain(|i| i.id != ev.issue_id);
                    entry.open_issue_count = entry
                        .issues
                        .iter()
                        .filter(|i| i.status != horsie_api::issues::IssueStatus::Done)
                        .count() as u64;
                }
                if self.active_view == ViewKind::IssuesList {
                    let max_idx = self.filtered_issues().len().saturating_sub(1);
                    self.selected_index = self.selected_index.min(max_idx);
                }
                SseFollowUp::None
            }
            ServerEvent::PagesUpdated(p) => {
                match p.space_id.or_else(|| self.active_space_id.clone()) {
                    Some(sid) => SseFollowUp::RefreshPages(sid),
                    None => SseFollowUp::None,
                }
            }
            ServerEvent::PageDeleted(ev) => {
                if let Some(entry) = self.space_cache.get_mut(&ev.space_id) {
                    entry.pages.retain(|p| p.id != ev.page_id);
                }
                if self
                    .active_page
                    .as_ref()
                    .is_some_and(|p| p.id == ev.page_id)
                {
                    self.active_page = None;
                    self.page_drafts.clear();
                    if self.active_view == ViewKind::PageViewer {
                        self.active_view = ViewKind::PagesList;
                        self.page_scroll = 0;
                        self.status_notice = Some("Page was deleted".to_string());
                    }
                }
                if self.active_view == ViewKind::PagesList {
                    let max_idx = self.active_space_pages().len().saturating_sub(1);
                    self.selected_index = self.selected_index.min(max_idx);
                }
                SseFollowUp::None
            }
            ServerEvent::BotsUpdated(p) => {
                match p.space_id.or_else(|| self.active_space_id.clone()) {
                    Some(sid) => SseFollowUp::RefreshSpace(sid),
                    None => SseFollowUp::RefreshSpaces,
                }
            }
            ServerEvent::BotUpdated(ev) => {
                let entry = self
                    .space_cache
                    .entry(ev.bot.space_id.clone())
                    .or_default();
                if let Some(existing) = entry.bots.iter_mut().find(|b| b.bot.id == ev.bot.id) {
                    existing.bot = ev.bot;
                    existing.unread_inbox_count = ev.unread_inbox_count;
                    existing.is_running = ev.is_running;
                }
                SseFollowUp::None
            }
            ServerEvent::BotDeleted(ev) => {
                if let Some(entry) = self.space_cache.get_mut(&ev.space_id) {
                    entry.bots.retain(|b| b.bot.id != ev.bot_id);
                }
                SseFollowUp::None
            }
            ServerEvent::BotInboxUpdated(ev) => {
                if let Some(entry) = self.space_cache.get_mut(&ev.space_id)
                    && let Some(bot) = entry.bots.iter_mut().find(|b| b.bot.id == ev.bot_id)
                {
                    bot.unread_inbox_count = ev.unread_count;
                }
                SseFollowUp::None
            }
            ServerEvent::UserInboxUpdated(ev) => {
                self.user_inbox_open_count = ev.open_count;
                SseFollowUp::RefreshUserInbox
            }
            _ => SseFollowUp::None,
        };

        self.touch();
        follow_up
    }

    fn mark_session_running(&mut self, session_id: &str, running: bool) {
        for cached in self.space_cache.values_mut() {
            for s in &mut cached.sessions {
                if s.id == session_id {
                    s.is_running = running;
                }
            }
            for b in &mut cached.bots {
                if b.bot.session_id == session_id {
                    b.is_running = running;
                }
            }
        }
    }

    pub fn snapshot(&self) -> StateSnapshot {
        let (connected, connection_status) = match &self.connection {
            ConnectionState::Connected => (true, "connected".to_string()),
            ConnectionState::Reconnecting { attempt, reason } => {
                (false, format!("reconnecting (#{attempt}): {reason}"))
            }
            ConnectionState::Disconnected { reason } => {
                (false, format!("disconnected: {reason}"))
            }
        };

        let spaces = self
            .spaces
            .iter()
            .map(|sp| {
                let cached = self.space_cache.get(&sp.id);
                let maintainer = cached.and_then(|c| c.bots.first());
                SpaceSnapshot {
                    id: sp.id.clone(),
                    name: sp.name.clone(),
                    is_root: sp.is_root.unwrap_or(false),
                    workspace_dir: sp.workspace_dir.clone(),
                    maintainer_bot_id: maintainer.map(|b| b.bot.id.clone()),
                    maintainer_bot_name: maintainer.map(|b| b.bot.name.clone()),
                    maintainer_session_id: maintainer.map(|b| b.bot.session_id.clone()),
                    maintainer_running: maintainer.map(|b| b.is_running).unwrap_or(false),
                    unread_inbox_count: maintainer.map(|b| b.unread_inbox_count).unwrap_or(0),
                    open_issue_count: cached.map(|c| c.open_issue_count).unwrap_or(0),
                    session_count: cached.map(|c| c.sessions.len()).unwrap_or(0),
                }
            })
            .collect();

        let sessions = self
            .active_space_sessions()
            .iter()
            .map(|s| SessionSnapshot {
                id: s.id.clone(),
                space_id: s.space_id.clone(),
                title: s.title.clone(),
                is_running: s.is_running,
                message_count: s.message_count,
                updated_at: s.updated_at.clone(),
            })
            .collect();

        let issues = self
            .active_space_issues()
            .iter()
            .map(|i| IssueSnapshot {
                id: i.id.clone(),
                space_id: i.space_id.clone(),
                number: i.number,
                title: i.title.clone(),
                status: i.status.clone(),
                updated_at: i.updated_at.clone(),
            })
            .collect();

        let user_inbox = self
            .filtered_inbox_items()
            .into_iter()
            .map(|item| UserInboxSnapshot {
                id: item.id.clone(),
                space_id: item.space_id.clone(),
                space_name: item.space_name.clone(),
                session_id: item.session_id.clone(),
                title: item.title.clone(),
                summary: item.summary.clone(),
                kind: item.kind.clone(),
                urgency: item.urgency.clone(),
                status: item.status.clone(),
                link: item.link.clone(),
                updated_at: item.updated_at.clone(),
            })
            .collect();

        let active_space_name = self.active_space().map(|s| s.name.clone());
        let active_session_title = self.active_session.as_ref().map(|s| s.title.clone());

        StateSnapshot {
            connected,
            connection_status,
            server_url: self.server_url.clone(),
            active_view: self.active_view,
            active_space_id: self.active_space_id.clone(),
            active_space_name,
            active_session_id: self.active_session_id.clone(),
            active_session_title,
            active_session_is_maintainer: self.active_session_is_maintainer,
            active_session_running: self.active_session_running,
            spaces,
            sessions,
            issues,
            user_inbox_open_count: self.user_inbox_open_count,
            user_inbox,
            updated_at: self.updated_at.clone(),
        }
    }

    pub fn apply_user_inbox(&mut self, items: Vec<UserInboxItem>, open_count: u64) {
        self.user_inbox_items = items;
        self.user_inbox_open_count = open_count;
        self.inbox_unavailable = false;
        if self.active_view == ViewKind::Inbox {
            let max_idx = self.filtered_inbox_items().len().saturating_sub(1);
            self.selected_index = self.selected_index.min(max_idx);
        }
        self.touch();
    }

    pub fn upsert_user_inbox_item(&mut self, updated: UserInboxItem) {
        if let Some(slot) = self
            .user_inbox_items
            .iter_mut()
            .find(|item| item.id == updated.id)
        {
            *slot = updated;
        } else {
            self.user_inbox_items.push(updated);
        }
        self.user_inbox_open_count = self
            .user_inbox_items
            .iter()
            .filter(|i| matches!(i.status, UserInboxStatus::Open))
            .count() as u64;
        if self.active_view == ViewKind::Inbox {
            let max_idx = self.filtered_inbox_items().len().saturating_sub(1);
            self.selected_index = self.selected_index.min(max_idx);
        }
        self.touch();
    }

    pub fn filtered_inbox_items(&self) -> Vec<&UserInboxItem> {
        let mut items: Vec<&UserInboxItem> = self
            .user_inbox_items
            .iter()
            .filter(|item| self.inbox_filter.matches(&item.status))
            .filter(|item| {
                if !self.inbox_space_only {
                    return true;
                }
                match self.active_space_id.as_deref() {
                    Some(sid) => item.space_id == sid,
                    None => true,
                }
            })
            .collect();
        items.sort_by(|a, b| {
            let rank = |u: &UserInboxUrgency| match u {
                UserInboxUrgency::Urgent => 0,
                UserInboxUrgency::High => 1,
                UserInboxUrgency::Normal => 2,
                UserInboxUrgency::Low => 3,
            };
            rank(&a.urgency)
                .cmp(&rank(&b.urgency))
                .then_with(|| b.created_at.cmp(&a.created_at))
        });
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use horsie_api::events::{MessageAddedEvent, TextDeltaEvent, TurnStartEvent};

    fn make_space(id: &str, name: &str, is_root: bool) -> Space {
        Space::new(
            id.to_string(),
            name.to_string(),
            "2026-01-01T00:00:00Z".to_string(),
            None,
            None,
            false,
            vec![],
            format!("/tmp/{id}"),
            Some(is_root),
            None,
        )
    }

    #[test]
    fn resolves_spaces_by_id_name_and_prefix() {
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.apply_spaces(vec![
            make_space("__ti_root__", "Ti Root", true),
            make_space("6vvbj9vo", "TiAgent", false),
        ]);

        assert_eq!(state.resolve_space_id("6vvbj9vo").as_deref(), Some("6vvbj9vo"));
        assert_eq!(state.resolve_space_id("tiagent").as_deref(), Some("6vvbj9vo"));
        assert_eq!(state.resolve_space_id("tiag").as_deref(), Some("6vvbj9vo"));
        assert_eq!(state.resolve_space_id("root").as_deref(), Some("__ti_root__"));
    }

    #[test]
    fn streams_text_delta_only_for_active_session() {
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_session_id = Some("sess-1".into());

        state.apply_sse_event(ServerEvent::TurnStart(TurnStartEvent::new(
            "sess-1".into(),
            None,
        )));
        assert!(state.active_session_running);

        state.apply_sse_event(ServerEvent::TextDelta(TextDeltaEvent::new(
            "sess-1".into(),
            None,
            "hello ".into(),
        )));
        state.apply_sse_event(ServerEvent::TextDelta(TextDeltaEvent::new(
            "other".into(),
            None,
            "ignored".into(),
        )));
        assert_eq!(state.streaming_text, "hello ");
    }

    #[test]
    fn utf8_input_editing_and_optimistic_message_dedup() {
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_session_id = Some("sess-1".into());
        state.set_input("hello 世界".into());
        state.input_move_left();
        state.input_insert_char('!');
        assert_eq!(state.input_buffer, "hello 世!界");
        state.input_backspace();
        assert_eq!(state.input_buffer, "hello 世界");
        state.input_move_end();
        state.input_delete_word();
        assert_eq!(state.input_buffer, "hello ");

        state.push_optimistic_user_message("msg-1".into(), "hi".into());
        assert_eq!(state.messages.len(), 1);
        let server_echo = Message::new(
            "msg-1".into(),
            Role::User,
            vec![ContentBlock::Text(TextBlock::new("hi".into()))],
            "2026-01-01T00:00:00Z".into(),
            None,
            None,
        );
        state.apply_sse_event(ServerEvent::MessageAdded(MessageAddedEvent::new(
            "sess-1".into(),
            None,
            server_echo,
        )));
        assert_eq!(state.messages.len(), 1);
    }

    #[test]
    fn issue_filter_cycling_and_filtered_issues() {
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_space_id = Some("s1".into());
        let mk_issue = |id: &str, num: i64, status: IssueStatus| Issue {
            id: id.into(),
            space_id: "s1".into(),
            number: num,
            title: format!("Issue {num}"),
            description: String::new(),
            status,
            position: num,
            assigned_bot_id: None,
            image_paths: vec![],
            created_at: "2026-12-29T00:00:00Z".into(),
            updated_at: "2026-12-29T00:00:00Z".into(),
            labels: None,
        };
        state.apply_space_issues(
            "s1",
            vec![
                mk_issue("i1", 1, IssueStatus::Todo),
                mk_issue("i2", 2, IssueStatus::InProgress),
                mk_issue("i3", 3, IssueStatus::Review),
                mk_issue("i4", 4, IssueStatus::Done),
            ],
        );

        assert_eq!(state.filtered_issues().len(), 4);
        assert_eq!(state.cycle_issue_filter(), IssueStatusFilter::Todo);
        assert_eq!(state.filtered_issues().len(), 1);
        assert_eq!(state.filtered_issues()[0].number, 1);

        assert_eq!(state.cycle_issue_filter(), IssueStatusFilter::InProgress);
        assert_eq!(state.filtered_issues()[0].number, 2);

        assert_eq!(state.cycle_issue_filter(), IssueStatusFilter::Review);
        assert_eq!(state.filtered_issues()[0].number, 3);

        assert_eq!(state.cycle_issue_filter(), IssueStatusFilter::Done);
        assert_eq!(state.filtered_issues()[0].number, 4);

        assert_eq!(state.cycle_issue_filter(), IssueStatusFilter::All);
        assert_eq!(state.filtered_issues().len(), 4);
    }

    #[test]
    fn pages_camel_case_deserialization_and_use_defaults_and_submit_payload() {
        let json = serde_json::json!({
            "id": "pg-1",
            "spaceId": "s1",
            "sessionId": "sess-1",
            "title": "Design Review",
            "summary": "Review UX decisions",
            "status": "Open",
            "version": 1,
            "sections": [
                {
                    "id": "sec-1",
                    "title": "Overview",
                    "blocks": [
                        {
                            "type": "Markdown",
                            "value": { "id": "b-md", "content": "## Hello\n**World**" }
                        },
                        {
                            "type": "Callout",
                            "value": { "id": "b-co", "tone": "Tip", "title": "Heads up", "content": "Check this carefully" }
                        },
                        {
                            "type": "Metrics",
                            "value": {
                                "id": "b-mt",
                                "items": [
                                    { "label": "PRs", "value": "3", "caption": "stacked" },
                                    { "label": "Tests", "value": "24" }
                                ]
                            }
                        },
                        {
                            "type": "Choice",
                            "value": {
                                "id": "b-ch-single",
                                "title": "Layout",
                                "description": "Pick one",
                                "kind": "Single",
                                "options": [
                                    { "id": "opt-a", "label": "Compact", "default": true },
                                    { "id": "opt-b", "label": "Spacious", "default": false }
                                ],
                                "allowNote": true,
                                "required": true
                            }
                        },
                        {
                            "type": "Choice",
                            "value": {
                                "id": "b-ch-multi",
                                "title": "Platforms",
                                "kind": "Multi",
                                "options": [
                                    { "id": "m-1", "label": "macOS", "default": true },
                                    { "id": "m-2", "label": "Linux", "default": true },
                                    { "id": "m-3", "label": "iOS", "default": false }
                                ],
                                "allowNote": false,
                                "required": false
                            }
                        }
                    ]
                }
            ],
            "responses": [],
            "createdAt": "2026-12-29T00:00:00Z",
            "updatedAt": "2026-12-29T00:00:00Z"
        });

        let page: Page = serde_json::from_value(json).expect("deserialize Page");
        assert_eq!(page.space_id, "s1");
        assert_eq!(page.sections[0].blocks.len(), 5);

        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.apply_active_page(page);

        // Pre-answer single choice with opt-b; Use defaults must NOT overwrite it.
        state.page_set_single_option("b-ch-single", "opt-b");
        let filled = state.page_use_defaults();
        assert_eq!(filled, 1);

        let entries = state.page_draft_entries();
        let single = entries
            .iter()
            .find(|e| e.block_id == "b-ch-single")
            .expect("single response");
        assert_eq!(single.response.selected.as_deref(), Some(&["opt-b".to_string()][..]));

        let multi = entries
            .iter()
            .find(|e| e.block_id == "b-ch-multi")
            .expect("multi response");
        assert_eq!(
            multi.response.selected.as_deref(),
            Some(&["m-1".to_string(), "m-2".to_string()][..])
        );
    }

    #[test]
    fn sse_issue_deleted_exits_detail_and_clamps_selected_index() {
        let mut state = AppState::new("http://127.0.0.1:7420".into());
        state.active_space_id = Some("s1".into());
        let mk_issue = |id: &str, num: i64| Issue {
            id: id.into(),
            space_id: "s1".into(),
            number: num,
            title: format!("Issue {num}"),
            description: String::new(),
            status: IssueStatus::Todo,
            position: num,
            assigned_bot_id: None,
            image_paths: vec![],
            created_at: "2026-12-29T00:00:00Z".into(),
            updated_at: "2026-12-29T00:00:00Z".into(),
            labels: None,
        };
        let i1 = mk_issue("i1", 1);
        let i2 = mk_issue("i2", 2);
        state.apply_space_issues("s1", vec![i1.clone(), i2.clone()]);
        state.selected_index = 1;
        state.active_view = ViewKind::IssueDetail;
        state.active_issue_detail = Some(IssueDetail::new(i2, vec![], vec![]));

        state.apply_sse_event(ServerEvent::IssueDeleted(
            horsie_api::events::IssueDeletedEvent::new("s1".into(), "i2".into()),
        ));
        assert_eq!(state.active_view, ViewKind::IssuesList);
        assert!(state.active_issue_detail.is_none());
        assert_eq!(state.status_notice.as_deref(), Some("Issue was deleted"));
        assert_eq!(state.selected_index, 0);
    }
}

#[cfg(test)]
mod inbox_tests {
    use super::*;
    use horsie_api::user_inbox::UserInboxKind;

    pub(crate) fn make_item(
        id: &str,
        space: &str,
        urgency: UserInboxUrgency,
        status: UserInboxStatus,
        created_at: &str,
    ) -> UserInboxItem {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "spaceId": space,
            "spaceName": format!("Space {space}"),
            "sessionId": format!("sess-{id}"),
            "title": format!("Item {id}"),
            "summary": "Please decide\nsecond line",
            "kind": serde_json::to_value(UserInboxKind::Decision).unwrap(),
            "urgency": serde_json::to_value(urgency).unwrap(),
            "status": serde_json::to_value(status).unwrap(),
            "createdAt": created_at,
            "updatedAt": created_at,
        }))
        .expect("inbox item json")
    }

    #[test]
    fn filters_sorts_and_scopes_inbox_items() {
        let mut state = AppState::new("http://127.0.0.1:7421".into());
        state.active_space_id = Some("s1".into());
        state.apply_user_inbox(
            vec![
                make_item("a", "s1", UserInboxUrgency::Normal, UserInboxStatus::Open, "2026-12-30T10:00:00Z"),
                make_item("b", "s2", UserInboxUrgency::Urgent, UserInboxStatus::Open, "2026-12-30T09:00:00Z"),
                make_item("c", "s1", UserInboxUrgency::High, UserInboxStatus::Done, "2026-12-30T11:00:00Z"),
                make_item("d", "s1", UserInboxUrgency::Normal, UserInboxStatus::Open, "2026-12-30T12:00:00Z"),
            ],
            3,
        );

        let ids: Vec<_> = state.filtered_inbox_items().iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["b", "d", "a"], "urgent first, then newest");

        state.inbox_space_only = true;
        let ids: Vec<_> = state.filtered_inbox_items().iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["d", "a"]);

        state.inbox_space_only = false;
        state.inbox_filter = InboxFilter::Resolved;
        let ids: Vec<_> = state.filtered_inbox_items().iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["c"]);
        assert_eq!(state.inbox_filter.next(), InboxFilter::All);
    }

    #[test]
    fn upsert_recomputes_open_count_and_sse_requests_refresh() {
        let mut state = AppState::new("http://127.0.0.1:7421".into());
        state.apply_user_inbox(
            vec![make_item("a", "s1", UserInboxUrgency::Normal, UserInboxStatus::Open, "2026-12-30T10:00:00Z")],
            1,
        );
        state.upsert_user_inbox_item(make_item(
            "a",
            "s1",
            UserInboxUrgency::Normal,
            UserInboxStatus::Done,
            "2026-12-30T10:00:00Z",
        ));
        assert_eq!(state.user_inbox_open_count, 0);

        let follow = state.apply_sse_event(ServerEvent::UserInboxUpdated(
            horsie_api::events::UserInboxUpdatedEvent::new(Some("z".into()), Some("s1".into()), 4),
        ));
        assert_eq!(follow, SseFollowUp::RefreshUserInbox);
        assert_eq!(state.user_inbox_open_count, 4);
    }
}
