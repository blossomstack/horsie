//! SQLite-backed **User Inbox ("For Me")** cross-space action backlog.

use crate::session_store::{SessionStore, write_tx};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use horsie_core::{AgentError, new_id};

/// Default maximum rows returned by [`SessionStore::list_user_inbox_items`].
pub const DEFAULT_USER_INBOX_LIST_LIMIT: usize = 200;
/// Hard ceiling for `limit` in [`SessionStore::list_user_inbox_items`].
pub const MAX_USER_INBOX_LIST_LIMIT: usize = 500;
/// `dedup_key` prefixes reserved for system-managed interactive prompts (`ApprovalBroker` /
/// `QuestionBroker`). Agent-created `horsie_user_inbox` calls must not use these prefixes.
/// One-time migration enforcing "at most one **open** item per `(space_id, dedup_key)`" in the
/// database, not just in `upsert_user_inbox_item`'s lookup.
pub(crate) const USER_INBOX_OPEN_DEDUP_UNIQUE_MIGRATION: &str = "user_inbox_open_dedup_unique";
/// Existing duplicates (open rows sharing a key) would make the index creation fail, so they
/// are resolved first: the most recently updated row (ties: the later insert) stays open and
/// the older copies are dismissed with a note, never deleted.
pub(crate) const USER_INBOX_OPEN_DEDUP_UNIQUE_SCHEMA: &str = "
    UPDATE user_inbox_items
       SET status = 'dismissed',
           resolution_note = COALESCE(
               resolution_note,
               'Dismissed as a duplicate of a newer open item with the same dedup key'
           ),
           resolved_at = COALESCE(resolved_at, strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now'))
     WHERE status = 'open'
       AND dedup_key IS NOT NULL
       AND EXISTS (
           SELECT 1 FROM user_inbox_items newer
            WHERE newer.space_id = user_inbox_items.space_id
              AND newer.dedup_key = user_inbox_items.dedup_key
              AND newer.status = 'open'
              AND (newer.updated_at > user_inbox_items.updated_at
                   OR (newer.updated_at = user_inbox_items.updated_at
                       AND newer.rowid > user_inbox_items.rowid))
       );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_user_inbox_open_dedup
        ON user_inbox_items(space_id, dedup_key)
        WHERE status = 'open';
";

pub const RESERVED_TRANSIENT_USER_INBOX_DEDUP_PREFIXES: &[&str] = &["approval:", "question:"];

/// Returns `true` if `dedup_key` starts with a reserved transient interactive-prompt prefix
/// (`approval:` or `question:`, matched case-insensitively after trimming).
pub fn is_reserved_transient_dedup_key(dedup_key: &str) -> bool {
    let lower = dedup_key.trim().to_ascii_lowercase();
    RESERVED_TRANSIENT_USER_INBOX_DEDUP_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

/// Errors returned by user inbox validation and storage operations.
#[derive(Debug, thiserror::Error)]
pub enum UserInboxError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotFound(String),
    #[error(transparent)]
    Storage(#[from] AgentError),
}

/// Category of a user inbox action item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserInboxKind {
    Decision,
    Approval,
    Credentials,
    Review,
    Action,
}

impl Default for UserInboxKind {
    fn default() -> Self {
        Self::Action
    }
}

impl UserInboxKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Approval => "approval",
            Self::Credentials => "credentials",
            Self::Review => "review",
            Self::Action => "action",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "decision" => Some(Self::Decision),
            "approval" => Some(Self::Approval),
            "credentials" => Some(Self::Credentials),
            "review" => Some(Self::Review),
            "action" => Some(Self::Action),
            _ => None,
        }
    }
}

/// Priority/urgency level of a user inbox action item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserInboxUrgency {
    Low,
    Normal,
    High,
    Urgent,
}

impl Default for UserInboxUrgency {
    fn default() -> Self {
        Self::Normal
    }
}

impl UserInboxUrgency {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::High => "high",
            Self::Urgent => "urgent",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "normal" => Some(Self::Normal),
            "high" => Some(Self::High),
            "urgent" => Some(Self::Urgent),
            _ => None,
        }
    }

    pub fn is_high_priority(&self) -> bool {
        matches!(self, Self::High | Self::Urgent)
    }
}

/// Lifecycle status of a user inbox action item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserInboxStatus {
    Open,
    Done,
    Dismissed,
}

impl Default for UserInboxStatus {
    fn default() -> Self {
        Self::Open
    }
}

impl UserInboxStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Done => "done",
            Self::Dismissed => "dismissed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Some(Self::Open),
            "done" => Some(Self::Done),
            "dismissed" => Some(Self::Dismissed),
            _ => None,
        }
    }
}

/// Inbox v2 item type: informational (`fyi`, acknowledged with "Got it") or a `question` item
/// carrying one or more structured questions with options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserInboxItemType {
    Fyi,
    Question,
}

impl UserInboxItemType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Fyi => "fyi",
            Self::Question => "question",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fyi" => Some(Self::Fyi),
            "question" => Some(Self::Question),
            _ => None,
        }
    }
}

/// One selectable option of a [`UserInboxQuestion`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInboxOption {
    #[serde(default)]
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

fn default_true() -> bool {
    true
}

/// One structured question of a `question` inbox item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInboxQuestion {
    #[serde(default)]
    pub id: String,
    pub prompt: String,
    #[serde(default)]
    pub options: Vec<UserInboxOption>,
    /// Multi-select (default `false`).
    #[serde(default)]
    pub multi: bool,
    /// Whether a free-text "Other…" answer is accepted (default `true`).
    #[serde(default = "default_true")]
    pub allow_other: bool,
    /// Option ids pre-selected by the creator (at most one unless `multi`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default: Vec<String>,
}

/// Stored answer to one question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInboxAnswer {
    pub question_id: String,
    #[serde(default)]
    pub option_ids: Vec<String>,
    /// Labels of `option_ids` at answer time (same order).
    #[serde(default)]
    pub option_labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_text: Option<String>,
    #[serde(default)]
    pub answered_at: String,
}

/// User-submitted answer to one question (see [`SessionStore::answer_user_inbox_item`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInboxAnswerInput {
    pub question_id: String,
    #[serde(default)]
    pub option_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_text: Option<String>,
}

/// v2 content for [`SessionStore::upsert_user_inbox_item_with_content`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserInboxContent {
    pub item_type: UserInboxItemType,
    pub questions: Vec<UserInboxQuestion>,
    /// System-managed prompts (approvals, `ask_user`) skip the 2–6 option limits, since their
    /// options come from the waiting turn.
    pub system: bool,
}

/// Question id used for the computed question of legacy items (no stored `item_type`).
pub const LEGACY_QUESTION_ID: &str = "status";
/// Legacy option meaning "resolve as done".
pub const LEGACY_OPTION_DONE: &str = "done";
/// Legacy option meaning "dismiss".
pub const LEGACY_OPTION_NOT_NOW: &str = "not_now";
/// Question id of the system question stored on `approval:*` items.
pub const APPROVAL_QUESTION_ID: &str = "decision";
pub const APPROVAL_OPTION_ALLOW_ONCE: &str = "allow_once";
pub const APPROVAL_OPTION_ALLOW_SESSION: &str = "allow_session";
pub const APPROVAL_OPTION_DENY: &str = "deny";
/// Question id of the system question stored on `question:*` (`ask_user`) items.
pub const ASK_USER_QUESTION_ID: &str = "answer";

/// Limits for creator-supplied questions.
pub const MAX_USER_INBOX_QUESTIONS: usize = 10;
pub const MIN_USER_INBOX_OPTIONS: usize = 2;
pub const MAX_USER_INBOX_OPTIONS: usize = 6;
const MAX_USER_INBOX_ID_CHARS: usize = 64;
const MAX_USER_INBOX_LABEL_CHARS: usize = 120;
const MAX_USER_INBOX_PROMPT_CHARS: usize = 1000;
const MAX_USER_INBOX_OTHER_TEXT_CHARS: usize = 4000;

/// The computed question every legacy item (stored without `item_type`) maps to.
pub fn legacy_user_inbox_question() -> UserInboxQuestion {
    UserInboxQuestion {
        id: LEGACY_QUESTION_ID.to_string(),
        prompt: "Is this done?".to_string(),
        options: vec![
            UserInboxOption {
                id: LEGACY_OPTION_DONE.to_string(),
                label: "Done".to_string(),
                description: None,
            },
            UserInboxOption {
                id: LEGACY_OPTION_NOT_NOW.to_string(),
                label: "Not now".to_string(),
                description: None,
            },
        ],
        multi: false,
        allow_other: false,
        default: Vec::new(),
    }
}

/// The system question stored on tool-approval (`approval:*`) items.
pub fn approval_user_inbox_question(prompt: &str) -> UserInboxQuestion {
    let option = |id: &str, label: &str| UserInboxOption {
        id: id.to_string(),
        label: label.to_string(),
        description: None,
    };
    UserInboxQuestion {
        id: APPROVAL_QUESTION_ID.to_string(),
        prompt: prompt.to_string(),
        options: vec![
            option(APPROVAL_OPTION_ALLOW_ONCE, "Allow once"),
            option(APPROVAL_OPTION_ALLOW_SESSION, "Allow for session"),
            option(APPROVAL_OPTION_DENY, "Deny"),
        ],
        multi: false,
        allow_other: false,
        default: Vec::new(),
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().count() <= MAX_USER_INBOX_ID_CHARS
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
}

/// Normalizes (trims, fills missing ids with `q1`/`o1`…) and validates v2 content.
pub fn normalize_user_inbox_content(
    content: UserInboxContent,
) -> Result<UserInboxContent, UserInboxError> {
    let invalid = |msg: String| Err(UserInboxError::Invalid(msg));
    match content.item_type {
        UserInboxItemType::Fyi => {
            if !content.questions.is_empty() {
                return invalid("type 'fyi' items must not have questions".to_string());
            }
            return Ok(content);
        }
        UserInboxItemType::Question => {}
    }
    if content.questions.is_empty() {
        return invalid("type 'question' items need at least one question".to_string());
    }
    if content.questions.len() > MAX_USER_INBOX_QUESTIONS {
        return invalid(format!(
            "too many questions ({}); at most {MAX_USER_INBOX_QUESTIONS} per item (one question per decision)",
            content.questions.len()
        ));
    }
    let mut seen_questions = std::collections::HashSet::new();
    let mut questions = Vec::with_capacity(content.questions.len());
    for (qi, q) in content.questions.into_iter().enumerate() {
        let id = match q.id.trim() {
            "" => format!("q{}", qi + 1),
            id => id.to_string(),
        };
        if !valid_id(&id) {
            return invalid(format!(
                "invalid question id '{id}': use 1–{MAX_USER_INBOX_ID_CHARS} chars of [A-Za-z0-9_.:-]"
            ));
        }
        if !seen_questions.insert(id.clone()) {
            return invalid(format!("duplicate question id '{id}'"));
        }
        let prompt = q.prompt.trim().to_string();
        if prompt.is_empty() {
            return invalid(format!("question '{id}': prompt must not be empty"));
        }
        if prompt.chars().count() > MAX_USER_INBOX_PROMPT_CHARS {
            return invalid(format!(
                "question '{id}': prompt longer than {MAX_USER_INBOX_PROMPT_CHARS} chars"
            ));
        }
        if !content.system {
            if q.options.len() > MAX_USER_INBOX_OPTIONS {
                return invalid(format!(
                    "question '{id}': {} options; at most {MAX_USER_INBOX_OPTIONS}",
                    q.options.len()
                ));
            }
            if q.options.len() < MIN_USER_INBOX_OPTIONS && !q.allow_other {
                return invalid(format!(
                    "question '{id}': needs {MIN_USER_INBOX_OPTIONS}–{MAX_USER_INBOX_OPTIONS} options (or allow_other for a free-text answer)"
                ));
            }
        } else if q.options.is_empty() && !q.allow_other {
            return invalid(format!("question '{id}': no options and no free-text answer"));
        }
        let mut seen_options = std::collections::HashSet::new();
        let mut options = Vec::with_capacity(q.options.len());
        for (oi, o) in q.options.into_iter().enumerate() {
            let oid = match o.id.as_str() {
                // A generated id would mean nothing to the waiting turn.
                raw if raw.trim().is_empty() && content.system => {
                    return invalid(format!("question '{id}': system option without an id"));
                }
                raw if raw.trim().is_empty() => format!("o{}", oi + 1),
                raw if content.system => raw.to_string(),
                raw => raw.trim().to_string(),
            };
            // System prompts keep the agent's option ids verbatim (they go back to the turn).
            if !content.system && !valid_id(&oid) {
                return invalid(format!(
                    "question '{id}': invalid option id '{oid}': use 1–{MAX_USER_INBOX_ID_CHARS} chars of [A-Za-z0-9_.:-]"
                ));
            }
            if !seen_options.insert(oid.clone()) {
                return invalid(format!("question '{id}': duplicate option id '{oid}'"));
            }
            let label = o.label.trim().to_string();
            if label.is_empty() {
                return invalid(format!("question '{id}': option '{oid}' has an empty label"));
            }
            if !content.system && label.chars().count() > MAX_USER_INBOX_LABEL_CHARS {
                return invalid(format!(
                    "question '{id}': option '{oid}' label longer than {MAX_USER_INBOX_LABEL_CHARS} chars"
                ));
            }
            options.push(UserInboxOption {
                id: oid,
                label,
                description: normalize_opt(o.description.as_deref()),
            });
        }
        let default: Vec<String> = q
            .default
            .iter()
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
            .collect();
        if default.len() > 1 && !q.multi {
            return invalid(format!(
                "question '{id}': single-select questions take at most one default"
            ));
        }
        if let Some(bad) = default.iter().find(|d| !seen_options.contains(*d)) {
            return invalid(format!("question '{id}': default '{bad}' is not an option id"));
        }
        questions.push(UserInboxQuestion {
            id,
            prompt,
            options,
            multi: q.multi,
            allow_other: q.allow_other,
            default,
        });
    }
    Ok(UserInboxContent {
        item_type: UserInboxItemType::Question,
        questions,
        system: content.system,
    })
}

/// Validates one answer against its question and fills in option labels.
/// `lenient` (system prompts answered elsewhere) keeps unknown option ids with the id as label.
fn build_answer(
    questions: &[UserInboxQuestion],
    input: &UserInboxAnswerInput,
    now: &str,
    lenient: bool,
) -> Result<UserInboxAnswer, UserInboxError> {
    let invalid = |msg: String| Err(UserInboxError::Invalid(msg));
    let qid = input.question_id.trim();
    let Some(question) = questions.iter().find(|q| q.id == qid) else {
        return invalid(format!("unknown question id '{qid}'"));
    };
    // Ids match exactly (system prompts keep the agent's ids verbatim, whitespace included).
    let mut option_ids: Vec<String> = Vec::new();
    for oid in &input.option_ids {
        if oid.trim().is_empty() || option_ids.contains(oid) {
            continue;
        }
        option_ids.push(oid.clone());
    }
    let other_text = normalize_opt(input.other_text.as_deref());
    let mut option_labels = Vec::with_capacity(option_ids.len());
    for oid in &option_ids {
        match question.options.iter().find(|o| &o.id == oid) {
            Some(o) => option_labels.push(o.label.clone()),
            None if lenient => option_labels.push(oid.clone()),
            None => return invalid(format!("question '{qid}': unknown option id '{oid}'")),
        }
    }
    if !lenient {
        if option_ids.len() > 1 && !question.multi {
            return invalid(format!("question '{qid}': single-select, pick one option"));
        }
        if other_text.is_some() && !question.allow_other {
            return invalid(format!("question '{qid}': free-text answers are not allowed"));
        }
        if option_ids.is_empty() && other_text.is_none() {
            return invalid(format!(
                "question '{qid}': pick an option{}",
                if question.allow_other { " or give other_text" } else { "" }
            ));
        }
        if other_text
            .as_ref()
            .is_some_and(|t| t.chars().count() > MAX_USER_INBOX_OTHER_TEXT_CHARS)
        {
            return invalid(format!(
                "question '{qid}': other_text longer than {MAX_USER_INBOX_OTHER_TEXT_CHARS} chars"
            ));
        }
    }
    Ok(UserInboxAnswer {
        question_id: question.id.clone(),
        option_ids,
        option_labels,
        other_text,
        answered_at: now.to_string(),
    })
}

/// Validates a user answer against `questions` (strict: known option ids, single-select,
/// `allow_other`) and returns it with labels filled in.
pub fn validate_user_inbox_answer(
    questions: &[UserInboxQuestion],
    input: &UserInboxAnswerInput,
) -> Result<UserInboxAnswer, UserInboxError> {
    build_answer(questions, input, &Utc::now().to_rfc3339(), false)
}

/// Persisted user inbox item enriched with space name and icon.
///
/// `item_type`, `questions` and `answers` are the **effective** v2 view: legacy rows (stored
/// without `item_type`) read as a `question` item with the single [`legacy_user_inbox_question`]
/// (Done / Not now), answered from their status (`done` → Done, `dismissed` → Not now).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInboxItemRecord {
    pub id: String,
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub title: String,
    pub summary: String,
    pub kind: UserInboxKind,
    pub urgency: UserInboxUrgency,
    pub status: UserInboxStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup_key: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    pub item_type: UserInboxItemType,
    #[serde(default)]
    pub questions: Vec<UserInboxQuestion>,
    #[serde(default)]
    pub answers: Vec<UserInboxAnswer>,
    /// `true` when the row has no stored `item_type` (pre-v2 / created without a type) and
    /// `questions`/`answers` are computed.
    #[serde(default)]
    pub legacy: bool,
    /// `true` when the stored `item_type` or questions `version` is unknown to this server
    /// (written by a newer one). Such items read as a `question` with no questions and can't
    /// be answered here; resolve/dismiss still work.
    #[serde(default)]
    pub unknown_format: bool,
}

impl UserInboxItemRecord {
    /// `true` when every question has an answer (never for unknown formats).
    pub fn all_questions_answered(&self) -> bool {
        !self.unknown_format && answers_complete(&self.questions, &self.answers)
    }

    /// `true` for system-managed approval / `ask_user` items.
    pub fn is_transient(&self) -> bool {
        self.dedup_key
            .as_deref()
            .is_some_and(|k| k.starts_with("approval:") || k.starts_with("question:"))
    }
}

/// Input parameters for [`SessionStore::upsert_user_inbox_item`].
#[derive(Debug, Clone)]
pub struct UpsertUserInboxItem {
    pub space_id: String,
    pub bot_id: Option<String>,
    pub session_id: Option<String>,
    pub title: String,
    pub summary: String,
    pub kind: UserInboxKind,
    pub urgency: UserInboxUrgency,
    pub link: Option<String>,
    pub dedup_key: Option<String>,
}

/// Patch parameters for [`SessionStore::update_user_inbox_item`].
#[derive(Debug, Clone, Default)]
pub struct UpdateUserInboxItem {
    pub title: Option<String>,
    pub summary: Option<String>,
    pub kind: Option<UserInboxKind>,
    pub urgency: Option<UserInboxUrgency>,
    /// `None` leaves `link` unchanged; `Some(None)` clears it; `Some(Some(v))` replaces it.
    pub link: Option<Option<String>>,
}

const SELECT_ENRICHED_COLS: &str = "
    u.id,
    u.space_id,
    s.name AS space_name,
    COALESCE(
        (SELECT b.icon FROM bots b WHERE b.id = u.bot_id),
        (SELECT b.icon FROM bots b WHERE b.space_id = u.space_id ORDER BY b.created_at ASC LIMIT 1)
    ) AS space_icon,
    u.bot_id,
    u.session_id,
    u.title,
    u.summary,
    u.kind,
    u.urgency,
    u.status,
    u.link,
    u.resolution_note,
    u.dedup_key,
    u.created_at,
    u.updated_at,
    u.resolved_at,
    COALESCE(
        (SELECT '/api/v1/bots/' || b.id || '/avatar?v=' || ap.avatar_version
         FROM bots b
         JOIN agent_profiles ap ON ap.id = COALESCE(b.agent_profile_id, 'bot:' || b.id)
         WHERE b.id = u.bot_id AND ap.avatar_version IS NOT NULL AND ap.avatar_version != ''),
        (SELECT '/api/v1/bots/' || b.id || '/avatar?v=' || ap.avatar_version
         FROM bots b
         JOIN agent_profiles ap ON ap.id = COALESCE(b.agent_profile_id, 'bot:' || b.id)
         WHERE b.space_id = u.space_id AND ap.avatar_version IS NOT NULL AND ap.avatar_version != ''
         ORDER BY b.created_at ASC LIMIT 1)
    ) AS avatar_url,
    u.item_type,
    u.questions_json,
    u.answers_json
";

fn row_to_record(row: &Row<'_>) -> rusqlite::Result<UserInboxItemRecord> {
    let kind_raw: String = row.get(8)?;
    let urgency_raw: String = row.get(9)?;
    let status_raw: String = row.get(10)?;
    let status = UserInboxStatus::parse(&status_raw).unwrap_or_default();
    let item_type_raw: Option<String> = row.get(18)?;
    let questions_raw: Option<String> = row.get(19)?;
    let answers_raw: Option<String> = row.get(20)?;
    // Formats written by a newer server (unknown `item_type` or questions `version`) are shown
    // but never answered here: guessing would record answers to questions we can't see.
    let mut unknown_format = false;
    let stored_type = match item_type_raw.as_deref() {
        None => None,
        Some(raw) => match UserInboxItemType::parse(raw) {
            Some(t) => Some(t),
            None => {
                unknown_format = true;
                Some(UserInboxItemType::Question)
            }
        },
    };
    let stored_questions = match stored_type {
        Some(UserInboxItemType::Question) if !unknown_format => {
            match parse_stored_questions(questions_raw.as_deref()) {
                StoredQuestions::Known(qs) => qs,
                StoredQuestions::UnknownVersion => {
                    unknown_format = true;
                    Vec::new()
                }
                StoredQuestions::Unreadable => Vec::new(),
            }
        }
        _ => Vec::new(),
    };
    // A `question` row whose questions are missing/unreadable falls back to the legacy view so
    // it can still be answered (Done / Not now) instead of getting stuck.
    let stored_type = match stored_type {
        Some(UserInboxItemType::Question) if stored_questions.is_empty() && !unknown_format => None,
        other => other,
    };
    let (item_type, questions, answers, legacy) = match stored_type {
        Some(t) => {
            let mut answers: Vec<UserInboxAnswer> = if unknown_format {
                Vec::new()
            } else {
                answers_raw
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_default()
            };
            // An OPEN item can't legitimately hold a complete answer set (completion resolves
            // it); one left by an older server's reopen is stale, so it reads as unanswered and
            // the next answer overwrites it.
            if status == UserInboxStatus::Open
                && !stored_questions.is_empty()
                && answers_complete(&stored_questions, &answers)
            {
                answers.clear();
            }
            (t, stored_questions, answers, false)
        }
        None => {
            // Legacy row: computed on read (no data migration), see `UserInboxItemRecord`.
            let question = legacy_user_inbox_question();
            let answered = match status {
                UserInboxStatus::Open => None,
                UserInboxStatus::Done => Some(&question.options[0]),
                UserInboxStatus::Dismissed => Some(&question.options[1]),
            };
            let answered_at: Option<String> = row.get(16)?;
            let answers = answered
                .map(|o| UserInboxAnswer {
                    question_id: LEGACY_QUESTION_ID.to_string(),
                    option_ids: vec![o.id.clone()],
                    option_labels: vec![o.label.clone()],
                    other_text: None,
                    answered_at: answered_at.clone().unwrap_or_default(),
                })
                .into_iter()
                .collect();
            (UserInboxItemType::Question, vec![question], answers, true)
        }
    };
    Ok(UserInboxItemRecord {
        id: row.get(0)?,
        space_id: row.get(1)?,
        space_name: row.get(2)?,
        space_icon: row.get(3)?,
        bot_id: row.get(4)?,
        session_id: row.get(5)?,
        title: row.get(6)?,
        summary: row.get(7)?,
        kind: UserInboxKind::parse(&kind_raw).unwrap_or_default(),
        urgency: UserInboxUrgency::parse(&urgency_raw).unwrap_or_default(),
        status,
        link: row.get(11)?,
        resolution_note: row.get(12)?,
        dedup_key: row.get(13)?,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
        resolved_at: row.get(16)?,
        avatar_url: row.get(17)?,
        item_type,
        questions,
        answers,
        legacy,
        unknown_format,
    })
}

/// The single completion rule: every question has an answer.
fn answers_complete(questions: &[UserInboxQuestion], answers: &[UserInboxAnswer]) -> bool {
    questions
        .iter()
        .all(|q| answers.iter().any(|a| a.question_id == q.id))
}

/// Current `questions_json` format version.
pub const USER_INBOX_QUESTIONS_VERSION: u32 = 1;

/// Versioned envelope stored in `questions_json`.
#[derive(Serialize)]
struct StoredQuestionsEnvelope<'a> {
    version: u32,
    questions: &'a [UserInboxQuestion],
}

enum StoredQuestions {
    Known(Vec<UserInboxQuestion>),
    UnknownVersion,
    Unreadable,
}

fn parse_stored_questions(raw: Option<&str>) -> StoredQuestions {
    let Some(value) = raw.and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok()) else {
        return StoredQuestions::Unreadable;
    };
    let questions = match value {
        // Bare array: written before the envelope existed; same schema as version 1.
        serde_json::Value::Array(_) => value,
        serde_json::Value::Object(mut obj) => {
            match obj.get("version").and_then(|v| v.as_u64()) {
                Some(v) if v == u64::from(USER_INBOX_QUESTIONS_VERSION) => {}
                Some(_) => return StoredQuestions::UnknownVersion,
                None => return StoredQuestions::Unreadable,
            }
            obj.remove("questions").unwrap_or_default()
        }
        _ => return StoredQuestions::Unreadable,
    };
    match serde_json::from_value(questions) {
        Ok(qs) => StoredQuestions::Known(qs),
        Err(_) => StoredQuestions::Unreadable,
    }
}

fn encode_questions(questions: &[UserInboxQuestion]) -> Result<String, UserInboxError> {
    to_json_string(&StoredQuestionsEnvelope {
        version: USER_INBOX_QUESTIONS_VERSION,
        questions,
    })
}

fn to_json_string<T: Serialize>(value: &T) -> Result<String, UserInboxError> {
    serde_json::to_string(value)
        .map_err(|e| UserInboxError::Storage(AgentError::Storage(format!("encode user_inbox json: {e}"))))
}

fn normalize_opt(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn get_by_id_conn(conn: &Connection, id: &str) -> Result<Option<UserInboxItemRecord>, UserInboxError> {
    let sql = format!(
        "SELECT {SELECT_ENRICHED_COLS}
         FROM user_inbox_items u
         LEFT JOIN spaces s ON s.id = u.space_id
         WHERE u.id = ?1"
    );
    conn.query_row(&sql, params![id], row_to_record)
        .optional()
        .map_err(|e| UserInboxError::Storage(AgentError::Storage(format!("get user inbox item: {e}"))))
}

impl SessionStore {
    /// Creates a new open user inbox item, or updates an existing open item in the same space
    /// when `dedup_key` is provided and matches an open item.
    pub fn upsert_user_inbox_item(
        &self,
        input: UpsertUserInboxItem,
    ) -> Result<UserInboxItemRecord, UserInboxError> {
        self.upsert_user_inbox_item_with_content(input, None)
    }

    /// [`Self::upsert_user_inbox_item`] with v2 content (`fyi` / `question` + questions).
    /// `None` creates a legacy item (read back as a Done / Not now question), and on a dedup
    /// update keeps the existing content and answers (e.g. a title-only refresh).
    ///
    /// A dedup update with content replaces it; saved answers are kept only when the type and
    /// questions are unchanged.
    pub fn upsert_user_inbox_item_with_content(
        &self,
        input: UpsertUserInboxItem,
        content: Option<UserInboxContent>,
    ) -> Result<UserInboxItemRecord, UserInboxError> {
        let content = content.map(normalize_user_inbox_content).transpose()?;
        let item_type = content.as_ref().map(|c| c.item_type.as_str());
        let questions_json = content
            .as_ref()
            .map(|c| encode_questions(&c.questions))
            .transpose()?;
        let title = input.title.trim().to_string();
        if title.is_empty() {
            return Err(UserInboxError::Invalid("title must not be empty".to_string()));
        }
        let summary = input.summary.trim().to_string();
        let bot_id = normalize_opt(input.bot_id.as_deref());
        let session_id = normalize_opt(input.session_id.as_deref());
        let link = normalize_opt(input.link.as_deref());
        let dedup_key = normalize_opt(input.dedup_key.as_deref());
        let now = Utc::now().to_rfc3339();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox upsert tx: {e}")))?;

        let space_exists: bool = tx
            .query_row(
                "SELECT 1 FROM spaces WHERE id = ?1",
                params![&input.space_id],
                |_| Ok(true),
            )
            .optional()
            .map_err(|e| AgentError::Storage(format!("check space exists: {e}")))?
            .unwrap_or(false);
        if !space_exists {
            return Err(UserInboxError::NotFound(format!(
                "space not found: {}",
                input.space_id
            )));
        }

        let existing_id: Option<String> = if let Some(ref key) = dedup_key {
            tx.query_row(
                "SELECT id FROM user_inbox_items
                 WHERE space_id = ?1 AND dedup_key = ?2 AND status = 'open'
                 ORDER BY updated_at DESC
                 LIMIT 1",
                params![&input.space_id, key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| AgentError::Storage(format!("lookup user_inbox dedup_key: {e}")))?
        } else {
            None
        };

        let item_id = if let Some(id) = existing_id {
            tx.execute(
                "UPDATE user_inbox_items
                 SET title = ?1,
                     summary = ?2,
                     kind = ?3,
                     urgency = ?4,
                     link = COALESCE(?5, link),
                     bot_id = COALESCE(?6, bot_id),
                     session_id = COALESCE(?7, session_id),
                     updated_at = ?8,
                     answers_json = CASE
                         WHEN ?10 IS NULL THEN answers_json
                         WHEN item_type IS ?10 AND questions_json IS ?11 THEN answers_json
                         ELSE NULL
                     END,
                     item_type = COALESCE(?10, item_type),
                     questions_json = CASE WHEN ?10 IS NULL THEN questions_json ELSE ?11 END
                 WHERE id = ?9",
                params![
                    title,
                    summary,
                    input.kind.as_str(),
                    input.urgency.as_str(),
                    link,
                    bot_id,
                    session_id,
                    now,
                    id,
                    item_type,
                    questions_json,
                ],
            )
            .map_err(|e| AgentError::Storage(format!("update dedup user_inbox item: {e}")))?;
            id
        } else {
            let id = new_id();
            tx.execute(
                "INSERT INTO user_inbox_items
                 (id, space_id, bot_id, session_id, title, summary, kind, urgency, status, link, resolution_note, dedup_key, created_at, updated_at, resolved_at, item_type, questions_json, answers_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'open', ?9, NULL, ?10, ?11, ?12, NULL, ?13, ?14, NULL)",
                params![
                    id,
                    input.space_id,
                    bot_id,
                    session_id,
                    title,
                    summary,
                    input.kind.as_str(),
                    input.urgency.as_str(),
                    link,
                    dedup_key,
                    now,
                    now,
                    item_type,
                    questions_json,
                ],
            )
            .map_err(|e| AgentError::Storage(format!("insert user_inbox item: {e}")))?;
            id
        };

        let record = get_by_id_conn(&tx, &item_id)?
            .ok_or_else(|| UserInboxError::NotFound(format!("user inbox item not found: {item_id}")))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox upsert: {e}")))?;
        Ok(record)
    }

    /// Updates mutable fields of an existing user inbox item.
    /// When `expected_space_id` is `Some`, returns `NotFound` if the item belongs to another space.
    pub fn update_user_inbox_item(
        &self,
        id: &str,
        expected_space_id: Option<&str>,
        patch: UpdateUserInboxItem,
    ) -> Result<UserInboxItemRecord, UserInboxError> {
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox update tx: {e}")))?;

        let existing = get_by_id_conn(&tx, id)?
            .ok_or_else(|| UserInboxError::NotFound(format!("user inbox item not found: {id}")))?;
        if let Some(space_id) = expected_space_id {
            if existing.space_id != space_id {
                return Err(UserInboxError::NotFound(format!(
                    "user inbox item not found: {id}"
                )));
            }
        }

        let title = match patch.title {
            Some(t) => {
                let trimmed = t.trim().to_string();
                if trimmed.is_empty() {
                    return Err(UserInboxError::Invalid("title must not be empty".to_string()));
                }
                trimmed
            }
            None => existing.title,
        };
        let summary = match patch.summary {
            Some(s) => s.trim().to_string(),
            None => existing.summary,
        };
        let kind = patch.kind.unwrap_or(existing.kind);
        let urgency = patch.urgency.unwrap_or(existing.urgency);
        let link = match patch.link {
            Some(opt) => normalize_opt(opt.as_deref()),
            None => existing.link,
        };
        let now = Utc::now().to_rfc3339();

        tx.execute(
            "UPDATE user_inbox_items
             SET title = ?1,
                 summary = ?2,
                 kind = ?3,
                 urgency = ?4,
                 link = ?5,
                 updated_at = ?6
             WHERE id = ?7",
            params![
                title,
                summary,
                kind.as_str(),
                urgency.as_str(),
                link,
                now,
                id,
            ],
        )
        .map_err(|e| AgentError::Storage(format!("update user_inbox item: {e}")))?;

        let record = get_by_id_conn(&tx, id)?
            .ok_or_else(|| UserInboxError::NotFound(format!("user inbox item not found: {id}")))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox update: {e}")))?;
        Ok(record)
    }

    /// Fetches a single user inbox item by ID, enriched with space name and icon.
    pub fn get_user_inbox_item(&self, id: &str) -> Result<Option<UserInboxItemRecord>, UserInboxError> {
        let conn = self.lock_db();
        get_by_id_conn(&conn, id)
    }

    /// Lists user inbox items matching optional filters, ordered by urgency DESC then `updated_at DESC`.
    pub fn list_user_inbox_items(
        &self,
        status: Option<UserInboxStatus>,
        space_id: Option<&str>,
        urgency: Option<UserInboxUrgency>,
        limit: Option<usize>,
    ) -> Result<Vec<UserInboxItemRecord>, UserInboxError> {
        let limit = limit
            .unwrap_or(DEFAULT_USER_INBOX_LIST_LIMIT)
            .clamp(1, MAX_USER_INBOX_LIST_LIMIT) as i64;
        let status_str = status.map(|s| s.as_str().to_string());
        let space_str = space_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let urgency_str = urgency.map(|u| u.as_str().to_string());

        let sql = format!(
            "SELECT {SELECT_ENRICHED_COLS}
             FROM user_inbox_items u
             LEFT JOIN spaces s ON s.id = u.space_id
             WHERE (?1 IS NULL OR u.status = ?1)
               AND (?2 IS NULL OR u.space_id = ?2)
               AND (?3 IS NULL OR u.urgency = ?3)
             ORDER BY
               CASE u.urgency
                   WHEN 'urgent' THEN 4
                   WHEN 'high' THEN 3
                   WHEN 'normal' THEN 2
                   WHEN 'low' THEN 1
                   ELSE 0
               END DESC,
               u.updated_at DESC,
               u.created_at DESC
             LIMIT ?4"
        );

        let conn = self.lock_db();
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| AgentError::Storage(format!("prepare list_user_inbox_items: {e}")))?;
        let rows = stmt
            .query_map(params![status_str, space_str, urgency_str, limit], row_to_record)
            .map_err(|e| AgentError::Storage(format!("query list_user_inbox_items: {e}")))?;

        let mut items = Vec::new();
        for row in rows {
            items.push(
                row.map_err(|e| AgentError::Storage(format!("read user_inbox row: {e}")))?,
            );
        }
        Ok(items)
    }

    /// Counts open user inbox items (globally or within a single space).
    pub fn count_open_user_inbox_items(&self, space_id: Option<&str>) -> Result<u64, UserInboxError> {
        let space_str = space_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let conn = self.lock_db();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM user_inbox_items
                 WHERE status = 'open' AND (?1 IS NULL OR space_id = ?1)",
                params![space_str],
                |row| row.get(0),
            )
            .map_err(|e| AgentError::Storage(format!("count open user_inbox items: {e}")))?;
        Ok(count.max(0) as u64)
    }

    /// Marks an item `done` or `dismissed` with an optional resolution note.
    pub fn resolve_user_inbox_item(
        &self,
        id: &str,
        expected_space_id: Option<&str>,
        status: UserInboxStatus,
        note: Option<&str>,
    ) -> Result<UserInboxItemRecord, UserInboxError> {
        self.resolve_user_inbox_item_with_transition(id, expected_space_id, status, note)
            .map(|(record, _was_open)| record)
    }

    /// Marks an item `done` or `dismissed` and reports whether it transitioned from `open`.
    pub fn resolve_user_inbox_item_with_transition(
        &self,
        id: &str,
        expected_space_id: Option<&str>,
        status: UserInboxStatus,
        note: Option<&str>,
    ) -> Result<(UserInboxItemRecord, bool), UserInboxError> {
        if !matches!(status, UserInboxStatus::Done | UserInboxStatus::Dismissed) {
            return Err(UserInboxError::Invalid(
                "resolve status must be 'done' or 'dismissed'".to_string(),
            ));
        }

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox resolve tx: {e}")))?;

        let existing = get_by_id_conn(&tx, id)?
            .ok_or_else(|| UserInboxError::NotFound(format!("user inbox item not found: {id}")))?;
        if let Some(space_id) = expected_space_id {
            if existing.space_id != space_id {
                return Err(UserInboxError::NotFound(format!(
                    "user inbox item not found: {id}"
                )));
            }
        }
        let was_open = existing.status == UserInboxStatus::Open;

        let note = normalize_opt(note);
        let now = Utc::now().to_rfc3339();
        // Resolving an open v2 item persists its read view of the answers, so stale answers
        // hidden by `row_to_record` are really cleared instead of resurfacing once resolved.
        let answers_json = if was_open && !existing.legacy && !existing.unknown_format {
            Some(to_json_string(&existing.answers)?)
        } else {
            None
        };
        tx.execute(
            // Keep a note saved with partial answers when resolving without a new note.
            "UPDATE user_inbox_items
             SET status = ?1,
                 resolution_note = COALESCE(?2, resolution_note),
                 resolved_at = ?3,
                 updated_at = ?4,
                 answers_json = COALESCE(?6, answers_json)
             WHERE id = ?5",
            params![status.as_str(), note, now, now, id, answers_json],
        )
        .map_err(|e| AgentError::Storage(format!("resolve user_inbox item: {e}")))?;

        let record = get_by_id_conn(&tx, id)?
            .ok_or_else(|| UserInboxError::NotFound(format!("user inbox item not found: {id}")))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox resolve: {e}")))?;
        Ok((record, was_open))
    }

    /// Saves the user's answers to one or more questions of an open `question` item (answers to
    /// the same question replace earlier ones). The item resolves (`done`) once every question
    /// is answered; otherwise the partial answers are saved and it stays `open`. `note` is the
    /// optional item-level note (stored in `resolution_note`).
    ///
    /// Legacy items take the computed `status` question: `done` resolves the item as done,
    /// `not_now` dismisses it. `fyi` items take [`Self::resolve_user_inbox_item`] (acknowledge)
    /// instead; system approval / `ask_user` items are answered through their broker.
    ///
    /// Returns the record and whether it transitioned from `open` to resolved.
    pub fn answer_user_inbox_item(
        &self,
        id: &str,
        expected_space_id: Option<&str>,
        answers: &[UserInboxAnswerInput],
        note: Option<&str>,
    ) -> Result<(UserInboxItemRecord, bool), UserInboxError> {
        if answers.is_empty() {
            return Err(UserInboxError::Invalid("answers must not be empty".to_string()));
        }
        let note = normalize_opt(note);
        let now = Utc::now().to_rfc3339();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox answer tx: {e}")))?;

        let existing = get_by_id_conn(&tx, id)?
            .ok_or_else(|| UserInboxError::NotFound(format!("user inbox item not found: {id}")))?;
        if let Some(space_id) = expected_space_id
            && existing.space_id != space_id
        {
            return Err(UserInboxError::NotFound(format!("user inbox item not found: {id}")));
        }
        if existing.status != UserInboxStatus::Open {
            return Err(UserInboxError::Invalid(format!(
                "item is {}; reopen it to change answers",
                existing.status.as_str()
            )));
        }
        if existing.is_transient() {
            return Err(UserInboxError::Invalid(
                "system approval/question items are answered through their pending prompt".to_string(),
            ));
        }
        if existing.unknown_format {
            return Err(UserInboxError::Invalid(
                "this item was created by a newer Horsie version and can't be answered here; resolve or dismiss it instead".to_string(),
            ));
        }
        if existing.item_type == UserInboxItemType::Fyi {
            return Err(UserInboxError::Invalid(
                "'fyi' items have no questions; acknowledge them instead".to_string(),
            ));
        }

        let mut merged = existing.answers.clone();
        for input in answers {
            let answer = build_answer(&existing.questions, input, &now, false)?;
            merged.retain(|a| a.question_id != answer.question_id);
            merged.push(answer);
        }

        if existing.legacy {
            let chosen = merged
                .iter()
                .find(|a| a.question_id == LEGACY_QUESTION_ID)
                .and_then(|a| a.option_ids.first())
                .cloned()
                .unwrap_or_default();
            let status = if chosen == LEGACY_OPTION_NOT_NOW {
                UserInboxStatus::Dismissed
            } else {
                UserInboxStatus::Done
            };
            tx.execute(
                "UPDATE user_inbox_items
                 SET status = ?1, resolution_note = ?2, resolved_at = ?3, updated_at = ?3
                 WHERE id = ?4",
                params![status.as_str(), note, now, id],
            )
            .map_err(|e| AgentError::Storage(format!("answer legacy user_inbox item: {e}")))?;
        } else {
            // Keep the stored order = question order.
            merged.sort_by_key(|a| {
                existing
                    .questions
                    .iter()
                    .position(|q| q.id == a.question_id)
                    .unwrap_or(usize::MAX)
            });
            let complete = answers_complete(&existing.questions, &merged);
            let answers_json = to_json_string(&merged)?;
            tx.execute(
                "UPDATE user_inbox_items
                 SET answers_json = ?1,
                     resolution_note = COALESCE(?2, resolution_note),
                     status = CASE WHEN ?3 THEN 'done' ELSE status END,
                     resolved_at = CASE WHEN ?3 THEN ?4 ELSE resolved_at END,
                     updated_at = ?4
                 WHERE id = ?5",
                params![answers_json, note, complete, now, id],
            )
            .map_err(|e| AgentError::Storage(format!("answer user_inbox item: {e}")))?;
        }

        let record = get_by_id_conn(&tx, id)?
            .ok_or_else(|| UserInboxError::NotFound(format!("user inbox item not found: {id}")))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox answer: {e}")))?;
        let resolved = record.status != UserInboxStatus::Open;
        Ok((record, resolved))
    }

    /// Closes the open system approval / `ask_user` item with `dedup_key` after its prompt was
    /// answered (from the inbox or the session view), recording the structured `answers`
    /// (labels looked up leniently from the stored system question). Status and `note` match
    /// [`Self::dismiss_user_inbox_by_dedup_key`], which this replaces for answered prompts, so
    /// old clients see no change. Returns the newly closed records.
    pub fn close_transient_user_inbox_item_with_answers(
        &self,
        dedup_key: &str,
        answers: &[UserInboxAnswerInput],
        note: Option<&str>,
    ) -> Result<Vec<UserInboxItemRecord>, UserInboxError> {
        let trimmed = dedup_key.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let note = normalize_opt(note);
        let now = Utc::now().to_rfc3339();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox transient answer tx: {e}")))?;
        let ids: Vec<String> = {
            let mut stmt = tx
                .prepare("SELECT id FROM user_inbox_items WHERE status = 'open' AND dedup_key = ?1")
                .map_err(|e| AgentError::Storage(format!("prepare transient answer lookup: {e}")))?;
            let rows = stmt
                .query_map(params![trimmed], |row| row.get::<_, String>(0))
                .map_err(|e| AgentError::Storage(format!("query transient answer lookup: {e}")))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| AgentError::Storage(format!("read transient answer id: {e}")))?
        };

        let mut closed = Vec::with_capacity(ids.len());
        for id in &ids {
            let Some(existing) = get_by_id_conn(&tx, id)? else {
                continue;
            };
            // Legacy (pre-v2) transient rows have no stored system question: keep answers empty.
            let stored: Vec<UserInboxAnswer> = if existing.legacy {
                Vec::new()
            } else {
                answers
                    .iter()
                    .filter_map(|a| build_answer(&existing.questions, a, &now, true).ok())
                    .collect()
            };
            let answers_json = if existing.legacy {
                None
            } else {
                Some(to_json_string(&stored)?)
            };
            tx.execute(
                "UPDATE user_inbox_items
                 SET status = 'dismissed',
                     -- Only OPEN rows get here. An open system prompt never holds valid answers
                     -- (the inbox route records + dismisses in one write), so anything stored
                     -- is stale and counts as none: overwrite with the real decision.
                     answers_json = COALESCE(?1, answers_json),
                     resolution_note = COALESCE(resolution_note, ?2),
                     resolved_at = ?3,
                     updated_at = ?3
                 WHERE id = ?4 AND status = 'open'",
                params![answers_json, note, now, id],
            )
            .map_err(|e| AgentError::Storage(format!("close transient user_inbox item: {e}")))?;
            if let Some(rec) = get_by_id_conn(&tx, id)? {
                closed.push(rec);
            }
        }
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox transient answer: {e}")))?;
        Ok(closed)
    }

    /// Records the answer the broker ACCEPTED for a system approval / `ask_user` item answered
    /// from the inbox, overwriting any less precise answer the event loop's
    /// [`Self::close_transient_user_inbox_item_with_answers`] already wrote (the two race).
    /// Closes the item like that method if it is still open. Returns `None` for non-system or
    /// legacy items.
    pub fn record_transient_user_inbox_answer(
        &self,
        id: &str,
        answer: &UserInboxAnswerInput,
        note: Option<&str>,
    ) -> Result<Option<UserInboxItemRecord>, UserInboxError> {
        let note = normalize_opt(note);
        let now = Utc::now().to_rfc3339();
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox record answer tx: {e}")))?;
        let Some(existing) = get_by_id_conn(&tx, id)? else {
            return Ok(None);
        };
        if !existing.is_transient() || existing.legacy || existing.unknown_format {
            return Ok(None);
        }
        let stored = build_answer(&existing.questions, answer, &now, true)?;
        let answers_json = to_json_string(&vec![stored])?;
        tx.execute(
            "UPDATE user_inbox_items
             SET answers_json = ?1,
                 status = CASE WHEN status = 'open' THEN 'dismissed' ELSE status END,
                 -- The broker accepted this answer: its note replaces one written by a racing
                 -- closer (orphan sweep 'No longer pending', timeout heuristics).
                 resolution_note = COALESCE(?2, resolution_note),
                 resolved_at = COALESCE(resolved_at, ?3),
                 updated_at = ?3
             WHERE id = ?4",
            params![answers_json, note, now, id],
        )
        .map_err(|e| AgentError::Storage(format!("record transient user_inbox answer: {e}")))?;
        let record = get_by_id_conn(&tx, id)?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox record answer: {e}")))?;
        Ok(record)
    }

    /// Reopens a resolved or dismissed item back to `open`.
    pub fn reopen_user_inbox_item(
        &self,
        id: &str,
        expected_space_id: Option<&str>,
    ) -> Result<UserInboxItemRecord, UserInboxError> {
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox reopen tx: {e}")))?;

        let existing = get_by_id_conn(&tx, id)?
            .ok_or_else(|| UserInboxError::NotFound(format!("user inbox item not found: {id}")))?;
        if let Some(space_id) = expected_space_id {
            if existing.space_id != space_id {
                return Err(UserInboxError::NotFound(format!(
                    "user inbox item not found: {id}"
                )));
            }
        }

        // Only one open item may hold a dedup key (enforced by `idx_user_inbox_open_dedup`).
        if existing.status != UserInboxStatus::Open
            && let Some(key) = existing.dedup_key.as_deref()
        {
            let other_open: Option<String> = tx
                .query_row(
                    "SELECT id FROM user_inbox_items
                     WHERE space_id = ?1 AND dedup_key = ?2 AND status = 'open' AND id != ?3
                     LIMIT 1",
                    params![&existing.space_id, key, id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| AgentError::Storage(format!("lookup user_inbox dedup_key: {e}")))?;
            if let Some(other) = other_open {
                return Err(UserInboxError::Invalid(format!(
                    "cannot reopen: open item {other} already uses dedup key '{key}'; update or resolve that item instead"
                )));
            }
        }

        let now = Utc::now().to_rfc3339();
        tx.execute(
            "UPDATE user_inbox_items
             SET status = 'open',
                 resolution_note = NULL,
                 resolved_at = NULL,
                 answers_json = NULL,
                 updated_at = ?1
             WHERE id = ?2",
            params![now, id],
        )
        .map_err(|e| AgentError::Storage(format!("reopen user_inbox item: {e}")))?;

        let record = get_by_id_conn(&tx, id)?
            .ok_or_else(|| UserInboxError::NotFound(format!("user inbox item not found: {id}")))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox reopen: {e}")))?;
        Ok(record)
    }

    /// Auto-resolves any `open` user inbox items whose `link` matches `link` (or `link#...`).
    /// Returns the newly resolved records.
    pub fn auto_resolve_user_inbox_items_by_link(
        &self,
        link: &str,
        note: Option<&str>,
    ) -> Result<Vec<UserInboxItemRecord>, UserInboxError> {
        let trimmed = link.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let prefix_pattern = format!("{trimmed}#%");
        let note = normalize_opt(note);
        let now = Utc::now().to_rfc3339();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox auto_resolve tx: {e}")))?;

        let ids: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id FROM user_inbox_items
                     WHERE status = 'open'
                       AND (link = ?1 OR link LIKE ?2)",
                )
                .map_err(|e| AgentError::Storage(format!("prepare auto_resolve lookup: {e}")))?;
            let rows = stmt
                .query_map(params![trimmed, prefix_pattern], |row| row.get::<_, String>(0))
                .map_err(|e| AgentError::Storage(format!("query auto_resolve lookup: {e}")))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| AgentError::Storage(format!("read auto_resolve id: {e}")))?);
            }
            out
        };

        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut resolved = Vec::with_capacity(ids.len());
        for id in &ids {
            tx.execute(
                "UPDATE user_inbox_items
                 SET status = 'done',
                     resolution_note = COALESCE(resolution_note, ?1),
                     resolved_at = ?2,
                     updated_at = ?3
                 WHERE id = ?4",
                params![note, now, now, id],
            )
            .map_err(|e| AgentError::Storage(format!("auto_resolve user_inbox item: {e}")))?;
            if let Some(rec) = get_by_id_conn(&tx, id)? {
                resolved.push(rec);
            }
        }

        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox auto_resolve: {e}")))?;
        Ok(resolved)
    }

    /// Marks any `open` user inbox items with an exact `dedup_key` match as `dismissed`.
    /// Returns the newly dismissed records.
    pub fn dismiss_user_inbox_by_dedup_key(
        &self,
        dedup_key: &str,
        note: Option<&str>,
    ) -> Result<Vec<UserInboxItemRecord>, UserInboxError> {
        let trimmed = dedup_key.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let note = normalize_opt(note);
        let now = Utc::now().to_rfc3339();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox dismiss_by_dedup tx: {e}")))?;

        let ids: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id FROM user_inbox_items
                     WHERE status = 'open' AND dedup_key = ?1",
                )
                .map_err(|e| AgentError::Storage(format!("prepare dismiss_by_dedup lookup: {e}")))?;
            let rows = stmt
                .query_map(params![trimmed], |row| row.get::<_, String>(0))
                .map_err(|e| AgentError::Storage(format!("query dismiss_by_dedup lookup: {e}")))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(
                    r.map_err(|e| AgentError::Storage(format!("read dismiss_by_dedup id: {e}")))?,
                );
            }
            out
        };

        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut dismissed = Vec::with_capacity(ids.len());
        for id in &ids {
            tx.execute(
                "UPDATE user_inbox_items
                 SET status = 'dismissed',
                     resolution_note = COALESCE(resolution_note, ?1),
                     resolved_at = ?2,
                     updated_at = ?3
                 WHERE id = ?4",
                params![note, now, now, id],
            )
            .map_err(|e| AgentError::Storage(format!("dismiss_by_dedup user_inbox item: {e}")))?;
            if let Some(rec) = get_by_id_conn(&tx, id)? {
                dismissed.push(rec);
            }
        }

        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox dismiss_by_dedup: {e}")))?;
        Ok(dismissed)
    }

    /// Returns `(id, dedup_key)` pairs for all currently `open` transient `approval:*` or
    /// `question:*` user inbox items (optionally filtered to `space_id`).
    pub fn list_open_transient_user_inbox_items(
        &self,
        space_id: Option<&str>,
    ) -> Result<Vec<(String, String)>, UserInboxError> {
        let conn = self.lock_db();
        let space_filter = normalize_opt(space_id);
        let mut stmt = conn
            .prepare(
                "SELECT id, dedup_key FROM user_inbox_items
                 WHERE status = 'open'
                   AND (?1 IS NULL OR space_id = ?1)
                   AND (dedup_key GLOB 'approval:*' OR dedup_key GLOB 'question:*')",
            )
            .map_err(|e| {
                AgentError::Storage(format!("prepare open transient user_inbox lookup: {e}"))
            })?;
        let rows = stmt
            .query_map(params![space_filter], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| {
                AgentError::Storage(format!("query open transient user_inbox lookup: {e}"))
            })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| {
                AgentError::Storage(format!("read open transient user_inbox row: {e}"))
            })?);
        }
        Ok(out)
    }

    /// Marks any still-`open` user inbox items whose `id` is in `ids` as `dismissed` in a single
    /// `IMMEDIATE` transaction. Returns only the rows that actually transitioned from `open` to
    /// `dismissed`.
    pub fn dismiss_open_user_inbox_items_by_ids(
        &self,
        ids: &[String],
        note: Option<&str>,
    ) -> Result<Vec<UserInboxItemRecord>, UserInboxError> {
        let unique_ids: Vec<&str> = {
            let mut seen = std::collections::HashSet::with_capacity(ids.len());
            ids.iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty() && seen.insert(*s))
                .collect()
        };
        if unique_ids.is_empty() {
            return Ok(Vec::new());
        }

        let note = normalize_opt(note);
        let now = Utc::now().to_rfc3339();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox batch dismiss tx: {e}")))?;

        let mut dismissed = Vec::new();
        for id in unique_ids {
            let updated = tx
                .execute(
                    "UPDATE user_inbox_items
                     SET status = 'dismissed',
                         resolution_note = COALESCE(resolution_note, ?1),
                         resolved_at = ?2,
                         updated_at = ?3
                     WHERE id = ?4 AND status = 'open'",
                    params![note, now, now, id],
                )
                .map_err(|e| {
                    AgentError::Storage(format!("batch dismiss user_inbox item: {e}"))
                })?;
            if updated > 0 {
                if let Some(rec) = get_by_id_conn(&tx, id)? {
                    dismissed.push(rec);
                }
            }
        }

        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox batch dismiss: {e}")))?;
        Ok(dismissed)
    }

    /// Auto-dismisses any still-open transient `approval:*` or `question:*` user inbox items
    /// belonging to `session_id` (e.g. when a turn ends or is interrupted without emitting
    /// `ApprovalResolved`/`QuestionAnswered`). Returns the newly dismissed records so callers
    /// can broadcast `UserInboxUpdated`. Never touches normal user inbox items.
    pub fn dismiss_open_transient_user_inbox_items_for_session(
        &self,
        session_id: &str,
        note: Option<&str>,
    ) -> Result<Vec<UserInboxItemRecord>, UserInboxError> {
        let trimmed = session_id.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let note = normalize_opt(note);
        let now = Utc::now().to_rfc3339();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn).map_err(|e| {
            AgentError::Storage(format!(
                "begin user_inbox session transient cleanup tx: {e}"
            ))
        })?;

        let ids: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id FROM user_inbox_items
                     WHERE status = 'open'
                       AND session_id = ?1
                       AND (dedup_key GLOB 'approval:*' OR dedup_key GLOB 'question:*')",
                )
                .map_err(|e| {
                    AgentError::Storage(format!("prepare session transient cleanup lookup: {e}"))
                })?;
            let rows = stmt
                .query_map(params![trimmed], |row| row.get::<_, String>(0))
                .map_err(|e| {
                    AgentError::Storage(format!("query session transient cleanup lookup: {e}"))
                })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| {
                    AgentError::Storage(format!("read session transient cleanup id: {e}"))
                })?);
            }
            out
        };

        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut dismissed = Vec::with_capacity(ids.len());
        for id in &ids {
            tx.execute(
                "UPDATE user_inbox_items
                 SET status = 'dismissed',
                     resolution_note = COALESCE(resolution_note, ?1),
                     resolved_at = ?2,
                     updated_at = ?3
                 WHERE id = ?4",
                params![note, now, now, id],
            )
            .map_err(|e| {
                AgentError::Storage(format!("dismiss transient user_inbox item: {e}"))
            })?;
            if let Some(rec) = get_by_id_conn(&tx, id)? {
                dismissed.push(rec);
            }
        }

        tx.commit().map_err(|e| {
            AgentError::Storage(format!(
                "commit user_inbox session transient cleanup: {e}"
            ))
        })?;
        Ok(dismissed)
    }

    /// Auto-dismisses any stale `open` user inbox items whose `dedup_key` starts with
    /// `approval:` or `question:` (used on server startup because in-memory approval and
    /// question brokers do not persist across restarts). Never touches normal user inbox items.
    pub fn dismiss_open_approval_user_inbox_items(
        &self,
        note: Option<&str>,
    ) -> Result<usize, UserInboxError> {
        let note = normalize_opt(note);
        let now = Utc::now().to_rfc3339();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn).map_err(|e| {
            AgentError::Storage(format!("begin user_inbox startup interactive cleanup tx: {e}"))
        })?;
        let count = tx
            .execute(
                "UPDATE user_inbox_items
                 SET status = 'dismissed',
                     resolution_note = COALESCE(resolution_note, ?1),
                     resolved_at = ?2,
                     updated_at = ?3
                 WHERE status = 'open'
                   AND (dedup_key GLOB 'approval:*' OR dedup_key GLOB 'question:*')",
                params![note, now, now],
            )
            .map_err(|e| {
                AgentError::Storage(format!("dismiss open interactive user_inbox items: {e}"))
            })?;
        tx.commit().map_err(|e| {
            AgentError::Storage(format!("commit user_inbox startup interactive cleanup: {e}"))
        })?;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;
    use horsie_core::ThinkingLevel;

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_store(name: &str) -> (TempDir, Arc<SessionStore>) {
        let dir = std::env::temp_dir().join(format!("ti-user-inbox-{name}-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir).unwrap();
        (TempDir(dir), store)
    }

    #[test]
    fn upsert_dedup_sorting_resolve_reopen_and_auto_resolve() {
        let (_dir, store) = temp_store("crud");
        let space_a = store.create_space("Alpha").unwrap();
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
            .unwrap();
        let space_b = store.create_space("Beta").unwrap();

        // Upsert with dedup_key creates an open item enriched with space name & icon
        let first = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space_a.id.clone(),
                bot_id: Some(bot_a.id.clone()),
                session_id: Some(bot_a.session_id.clone()),
                title: "Approve release".to_string(),
                summary: "v1.0 ready".to_string(),
                kind: UserInboxKind::Approval,
                urgency: UserInboxUrgency::Normal,
                link: Some("ti://page/page-1".to_string()),
                dedup_key: Some("release-v1".to_string()),
            })
            .unwrap();
        assert_eq!(first.status, UserInboxStatus::Open);
        assert_eq!(first.space_name.as_deref(), Some("Alpha"));
        assert_eq!(first.space_icon.as_deref(), Some(bot_a.icon.as_str()));

        // Re-upserting with same (space_id, dedup_key) while open updates in place
        let updated = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space_a.id.clone(),
                bot_id: None,
                session_id: None,
                title: "Approve release v1.0.1".to_string(),
                summary: "Updated checklist".to_string(),
                kind: UserInboxKind::Approval,
                urgency: UserInboxUrgency::High,
                link: None,
                dedup_key: Some("release-v1".to_string()),
            })
            .unwrap();
        assert_eq!(updated.id, first.id);
        assert_eq!(updated.title, "Approve release v1.0.1");
        assert_eq!(updated.urgency, UserInboxUrgency::High);
        assert_eq!(updated.link.as_deref(), Some("ti://page/page-1"));
        assert_eq!(updated.bot_id.as_deref(), Some(bot_a.id.as_str()));

        // Same dedup_key in another space creates a separate item
        let urgent_b = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space_b.id.clone(),
                bot_id: None,
                session_id: None,
                title: "Rotate API key".to_string(),
                summary: "Expired".to_string(),
                kind: UserInboxKind::Credentials,
                urgency: UserInboxUrgency::Urgent,
                link: None,
                dedup_key: Some("release-v1".to_string()),
            })
            .unwrap();
        assert_ne!(urgent_b.id, first.id);

        let low_a = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space_a.id.clone(),
                bot_id: Some(bot_a.id.clone()),
                session_id: None,
                title: "Low priority review".to_string(),
                summary: "".to_string(),
                kind: UserInboxKind::Review,
                urgency: UserInboxUrgency::Low,
                link: None,
                dedup_key: None,
            })
            .unwrap();

        // Urgency DESC ordering: Urgent -> High -> Low
        let open = store
            .list_user_inbox_items(Some(UserInboxStatus::Open), None, None, None)
            .unwrap();
        assert_eq!(open.len(), 3);
        assert_eq!(open[0].id, urgent_b.id);
        assert_eq!(open[1].id, first.id);
        assert_eq!(open[2].id, low_a.id);
        assert_eq!(store.count_open_user_inbox_items(None).unwrap(), 3);
        assert_eq!(
            store.count_open_user_inbox_items(Some(&space_a.id)).unwrap(),
            2
        );

        // Auto-resolve by link
        let auto = store
            .auto_resolve_user_inbox_items_by_link("ti://page/page-1", Some("Page submitted"))
            .unwrap();
        assert_eq!(auto.len(), 1);
        assert_eq!(auto[0].id, first.id);
        assert_eq!(auto[0].status, UserInboxStatus::Done);
        assert_eq!(auto[0].resolution_note.as_deref(), Some("Page submitted"));
        assert_eq!(store.count_open_user_inbox_items(None).unwrap(), 2);

        // Reopen restores open status and clears resolution_note/resolved_at
        let reopened = store.reopen_user_inbox_item(&first.id, None).unwrap();
        assert_eq!(reopened.status, UserInboxStatus::Open);
        assert!(reopened.resolution_note.is_none());
        assert!(reopened.resolved_at.is_none());
        assert_eq!(store.count_open_user_inbox_items(None).unwrap(), 3);

        // Resolve as dismissed with note
        let dismissed = store
            .resolve_user_inbox_item(
                &low_a.id,
                Some(&space_a.id),
                UserInboxStatus::Dismissed,
                Some("Not needed"),
            )
            .unwrap();
        assert_eq!(dismissed.status, UserInboxStatus::Dismissed);
        assert_eq!(dismissed.resolution_note.as_deref(), Some("Not needed"));
        assert!(dismissed.resolved_at.is_some());

        // Cross-space update/resolve rejected
        assert!(matches!(
            store.resolve_user_inbox_item(
                &urgent_b.id,
                Some(&space_a.id),
                UserInboxStatus::Done,
                None,
            ),
            Err(UserInboxError::NotFound(_))
        ));
    }

    #[test]
    fn dismiss_by_dedup_key_and_startup_approval_cleanup() {
        let (_dir, store) = temp_store("approval-cleanup");
        let space = store.create_space("Dev").unwrap();

        let normal = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: None,
                title: "Review PR".to_string(),
                summary: "Needs human look".to_string(),
                kind: UserInboxKind::Review,
                urgency: UserInboxUrgency::Normal,
                link: Some("horsie://page/p1".to_string()),
                dedup_key: Some("pr:42".to_string()),
            })
            .unwrap();

        let appr_1 = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-1".to_string()),
                title: "Approval needed: bash".to_string(),
                summary: "ls -la".to_string(),
                kind: UserInboxKind::Approval,
                urgency: UserInboxUrgency::High,
                link: Some("horsie://session/sess-1".to_string()),
                dedup_key: Some("approval:req-1".to_string()),
            })
            .unwrap();

        let appr_2 = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-2".to_string()),
                title: "Approval needed: write_file".to_string(),
                summary: "Cargo.toml".to_string(),
                kind: UserInboxKind::Approval,
                urgency: UserInboxUrgency::High,
                link: Some("horsie://session/sess-2".to_string()),
                dedup_key: Some("approval:req-2".to_string()),
            })
            .unwrap();

        let quest_1 = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-3".to_string()),
                title: "Question: Pick strategy".to_string(),
                summary: "Which approach?".to_string(),
                kind: UserInboxKind::Decision,
                urgency: UserInboxUrgency::High,
                link: Some("horsie://session/sess-3".to_string()),
                dedup_key: Some("question:q-1".to_string()),
            })
            .unwrap();

        let dismissed = store
            .dismiss_user_inbox_by_dedup_key("approval:req-1", Some("Approval resolved"))
            .unwrap();
        assert_eq!(dismissed.len(), 1);
        assert_eq!(dismissed[0].id, appr_1.id);
        assert_eq!(dismissed[0].status, UserInboxStatus::Dismissed);
        assert_eq!(
            dismissed[0].resolution_note.as_deref(),
            Some("Approval resolved")
        );
        assert!(dismissed[0].resolved_at.is_some());

        // Calling again on an already-dismissed key is a no-op
        assert!(
            store
                .dismiss_user_inbox_by_dedup_key("approval:req-1", Some("Again"))
                .unwrap()
                .is_empty()
        );

        // Normal item, appr_2, and quest_1 are still open
        assert_eq!(store.count_open_user_inbox_items(None).unwrap(), 3);

        // Startup cleanup dismisses open approval:* and question:* items
        let cleaned = store
            .dismiss_open_approval_user_inbox_items(Some("Expired on server restart"))
            .unwrap();
        assert_eq!(cleaned, 2);

        let appr_2_after = store.get_user_inbox_item(&appr_2.id).unwrap().unwrap();
        assert_eq!(appr_2_after.status, UserInboxStatus::Dismissed);
        assert_eq!(
            appr_2_after.resolution_note.as_deref(),
            Some("Expired on server restart")
        );

        let quest_1_after = store.get_user_inbox_item(&quest_1.id).unwrap().unwrap();
        assert_eq!(quest_1_after.status, UserInboxStatus::Dismissed);
        assert_eq!(
            quest_1_after.resolution_note.as_deref(),
            Some("Expired on server restart")
        );

        let normal_after = store.get_user_inbox_item(&normal.id).unwrap().unwrap();
        assert_eq!(normal_after.status, UserInboxStatus::Open);
        assert!(normal_after.resolved_at.is_none());
        assert_eq!(store.count_open_user_inbox_items(None).unwrap(), 1);
    }

    #[test]
    fn dismiss_open_transient_for_session_scopes_to_session_and_kind() {
        let (_dir, store) = temp_store("session-transient-cleanup");
        let space = store.create_space("Dev").unwrap();

        let sess_a_appr = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-a".to_string()),
                title: "Approval needed".to_string(),
                summary: "Run bash".to_string(),
                kind: UserInboxKind::Approval,
                urgency: UserInboxUrgency::Urgent,
                link: Some("horsie://session/sess-a".to_string()),
                dedup_key: Some("approval:a-1".to_string()),
            })
            .unwrap();
        let sess_a_q = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-a".to_string()),
                title: "Question".to_string(),
                summary: "Pick one".to_string(),
                kind: UserInboxKind::Decision,
                urgency: UserInboxUrgency::High,
                link: Some("horsie://session/sess-a".to_string()),
                dedup_key: Some("question:a-2".to_string()),
            })
            .unwrap();
        let sess_a_normal = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-a".to_string()),
                title: "Follow up on PR".to_string(),
                summary: "Normal item".to_string(),
                kind: UserInboxKind::Review,
                urgency: UserInboxUrgency::Normal,
                link: None,
                dedup_key: Some("pr:99".to_string()),
            })
            .unwrap();
        let sess_b_q = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-b".to_string()),
                title: "Other session question".to_string(),
                summary: "Keep open".to_string(),
                kind: UserInboxKind::Decision,
                urgency: UserInboxUrgency::High,
                link: Some("horsie://session/sess-b".to_string()),
                dedup_key: Some("question:b-1".to_string()),
            })
            .unwrap();

        let dismissed = store
            .dismiss_open_transient_user_inbox_items_for_session(
                "sess-a",
                Some("Session turn ended"),
            )
            .unwrap();
        assert_eq!(dismissed.len(), 2);
        for rec in &dismissed {
            assert_eq!(rec.status, UserInboxStatus::Dismissed);
            assert_eq!(rec.resolution_note.as_deref(), Some("Session turn ended"));
            assert!(rec.resolved_at.is_some());
        }

        // Idempotent on second call
        assert!(
            store
                .dismiss_open_transient_user_inbox_items_for_session(
                    "sess-a",
                    Some("Session turn ended"),
                )
                .unwrap()
                .is_empty()
        );
        // Empty session_id is a no-op
        assert!(
            store
                .dismiss_open_transient_user_inbox_items_for_session("   ", Some("x"))
                .unwrap()
                .is_empty()
        );

        assert_eq!(
            store
                .get_user_inbox_item(&sess_a_appr.id)
                .unwrap()
                .unwrap()
                .status,
            UserInboxStatus::Dismissed
        );
        assert_eq!(
            store
                .get_user_inbox_item(&sess_a_q.id)
                .unwrap()
                .unwrap()
                .status,
            UserInboxStatus::Dismissed
        );
        assert_eq!(
            store
                .get_user_inbox_item(&sess_a_normal.id)
                .unwrap()
                .unwrap()
                .status,
            UserInboxStatus::Open
        );
        assert_eq!(
            store
                .get_user_inbox_item(&sess_b_q.id)
                .unwrap()
                .unwrap()
                .status,
            UserInboxStatus::Open
        );
    }

    #[test]
    fn transient_prefix_matching_is_case_sensitive_and_batch_dismiss_by_ids_works() {
        let (_dir, store) = temp_store("transient-glob-batch");
        let space = store.create_space("GlobSpace").unwrap();

        let exact_appr = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-1".to_string()),
                title: "Exact approval".to_string(),
                summary: "Transient".to_string(),
                kind: UserInboxKind::Approval,
                urgency: UserInboxUrgency::Urgent,
                link: None,
                dedup_key: Some("approval:abc".to_string()),
            })
            .unwrap();
        let exact_q = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-1".to_string()),
                title: "Exact question".to_string(),
                summary: "Transient".to_string(),
                kind: UserInboxKind::Decision,
                urgency: UserInboxUrgency::High,
                link: None,
                dedup_key: Some("question:xyz".to_string()),
            })
            .unwrap();
        let upper_appr = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-1".to_string()),
                title: "Capitalized Approval key".to_string(),
                summary: "Must not match case-sensitive GLOB".to_string(),
                kind: UserInboxKind::Approval,
                urgency: UserInboxUrgency::Normal,
                link: None,
                dedup_key: Some("Approval:deploy-prod".to_string()),
            })
            .unwrap();
        let upper_q = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-1".to_string()),
                title: "Capitalized Question key".to_string(),
                summary: "Must not match case-sensitive GLOB".to_string(),
                kind: UserInboxKind::Decision,
                urgency: UserInboxUrgency::Normal,
                link: None,
                dedup_key: Some("QUESTION:api-design".to_string()),
            })
            .unwrap();

        // list_open_transient_user_inbox_items only returns exact lowercase approval:/question:
        let transients = store
            .list_open_transient_user_inbox_items(Some(&space.id))
            .unwrap();
        assert_eq!(transients.len(), 2);
        let transient_ids: Vec<String> = transients.into_iter().map(|(id, _)| id).collect();
        assert!(transient_ids.contains(&exact_appr.id));
        assert!(transient_ids.contains(&exact_q.id));

        // Batch dismiss by IDs transitions both in a single tx and is idempotent.
        let dismissed = store
            .dismiss_open_user_inbox_items_by_ids(
                &[exact_appr.id.clone(), exact_q.id.clone(), exact_appr.id.clone()],
                Some("No longer pending"),
            )
            .unwrap();
        assert_eq!(dismissed.len(), 2);
        assert!(
            store
                .dismiss_open_user_inbox_items_by_ids(
                    &[exact_appr.id.clone(), exact_q.id.clone()],
                    Some("No longer pending"),
                )
                .unwrap()
                .is_empty()
        );

        // Session cleanup and startup cleanup must NOT touch capitalized legacy keys.
        assert!(
            store
                .dismiss_open_transient_user_inbox_items_for_session("sess-1", Some("Turn ended"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .dismiss_open_approval_user_inbox_items(Some("Restart"))
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .get_user_inbox_item(&upper_appr.id)
                .unwrap()
                .unwrap()
                .status,
            UserInboxStatus::Open
        );
        assert_eq!(
            store
                .get_user_inbox_item(&upper_q.id)
                .unwrap()
                .unwrap()
                .status,
            UserInboxStatus::Open
        );

        // Reserved prefix check is case-insensitive for tool validation.
        assert!(is_reserved_transient_dedup_key("approval:1"));
        assert!(is_reserved_transient_dedup_key("question:1"));
        assert!(is_reserved_transient_dedup_key("Approval:deploy"));
        assert!(is_reserved_transient_dedup_key("  QUESTION:design  "));
        assert!(!is_reserved_transient_dedup_key("deploy-approval:prod"));
        assert!(!is_reserved_transient_dedup_key("decision:api"));
    }

    fn v2_input(space_id: &str, title: &str, dedup_key: Option<&str>) -> UpsertUserInboxItem {
        UpsertUserInboxItem {
            space_id: space_id.to_string(),
            bot_id: None,
            session_id: None,
            title: title.to_string(),
            summary: String::new(),
            kind: UserInboxKind::Decision,
            urgency: UserInboxUrgency::Normal,
            link: None,
            dedup_key: dedup_key.map(str::to_string),
        }
    }

    fn opt(id: &str, label: &str) -> UserInboxOption {
        UserInboxOption {
            id: id.to_string(),
            label: label.to_string(),
            description: None,
        }
    }

    fn q(id: &str, options: &[(&str, &str)], multi: bool, allow_other: bool) -> UserInboxQuestion {
        UserInboxQuestion {
            id: id.to_string(),
            prompt: format!("Prompt {id}?"),
            options: options.iter().map(|(i, l)| opt(i, l)).collect(),
            multi,
            allow_other,
            default: Vec::new(),
        }
    }

    fn question_content(questions: Vec<UserInboxQuestion>) -> Option<UserInboxContent> {
        Some(UserInboxContent {
            item_type: UserInboxItemType::Question,
            questions,
            system: false,
        })
    }

    fn ans(question_id: &str, option_ids: &[&str], other: Option<&str>) -> UserInboxAnswerInput {
        UserInboxAnswerInput {
            question_id: question_id.to_string(),
            option_ids: option_ids.iter().map(|s| s.to_string()).collect(),
            other_text: other.map(str::to_string),
        }
    }

    #[test]
    fn v2_question_partial_answers_then_resolves_with_single_multi_and_other() {
        let (_dir, store) = temp_store("v2-question");
        let space = store.create_space("Matrical").unwrap();
        let item = store
            .upsert_user_inbox_item_with_content(
                v2_input(&space.id, "Matrical: 3 decisions", Some("matrical")),
                question_content(vec![
                    q("db", &[("pg", "Postgres"), ("sqlite", "SQLite")], false, false),
                    q("targets", &[("mac", "macOS"), ("win", "Windows"), ("linux", "Linux")], true, false),
                    q("name", &[("a", "Alpha"), ("b", "Beta")], false, true),
                ]),
            )
            .unwrap();
        assert_eq!(item.item_type, UserInboxItemType::Question);
        assert!(!item.legacy);
        assert_eq!(item.questions.len(), 3);
        assert!(item.answers.is_empty());

        // Partial answer is saved, item stays open.
        let (partial, resolved) = store
            .answer_user_inbox_item(&item.id, None, &[ans("db", &["pg"], None)], None)
            .unwrap();
        assert!(!resolved);
        assert_eq!(partial.status, UserInboxStatus::Open);
        assert_eq!(partial.answers.len(), 1);
        assert_eq!(partial.answers[0].option_labels, vec!["Postgres"]);
        assert!(!partial.all_questions_answered());

        // Re-answering a question replaces the earlier answer.
        let (partial, _) = store
            .answer_user_inbox_item(&item.id, None, &[ans("db", &["sqlite"], None)], None)
            .unwrap();
        assert_eq!(partial.answers.len(), 1);
        assert_eq!(partial.answers[0].option_ids, vec!["sqlite"]);

        // Validation: unknown question / option, multi on single-select, other not allowed, empty.
        for bad in [
            ans("nope", &["pg"], None),
            ans("db", &["mysql"], None),
            ans("db", &["pg", "sqlite"], None),
            ans("db", &[], Some("MySQL")),
            ans("targets", &[], None),
        ] {
            let err = store
                .answer_user_inbox_item(&item.id, None, &[bad.clone()], None)
                .unwrap_err();
            assert!(matches!(err, UserInboxError::Invalid(_)), "{bad:?} → {err:?}");
        }
        // A bad answer in a batch saves nothing.
        assert!(
            store
                .answer_user_inbox_item(
                    &item.id,
                    None,
                    &[ans("targets", &["mac"], None), ans("db", &["x"], None)],
                    None,
                )
                .is_err()
        );
        assert_eq!(store.get_user_inbox_item(&item.id).unwrap().unwrap().answers.len(), 1);

        // Remaining answers at once (multi + other) resolve the item, answers in question order.
        let (done, resolved) = store
            .answer_user_inbox_item(
                &item.id,
                None,
                &[
                    ans("name", &[], Some("Gamma")),
                    ans("targets", &["mac", "linux", "mac"], None),
                ],
                Some("thanks"),
            )
            .unwrap();
        assert!(resolved);
        assert_eq!(done.status, UserInboxStatus::Done);
        assert!(done.resolved_at.is_some());
        assert_eq!(done.resolution_note.as_deref(), Some("thanks"));
        let ids: Vec<&str> = done.answers.iter().map(|a| a.question_id.as_str()).collect();
        assert_eq!(ids, vec!["db", "targets", "name"]);
        assert_eq!(done.answers[1].option_ids, vec!["mac", "linux"]);
        assert_eq!(done.answers[1].option_labels, vec!["macOS", "Linux"]);
        assert_eq!(done.answers[2].other_text.as_deref(), Some("Gamma"));
        assert!(done.answers[2].option_ids.is_empty());

        // Resolved items can't be answered; reopen clears the answers.
        assert!(matches!(
            store.answer_user_inbox_item(&item.id, None, &[ans("db", &["pg"], None)], None),
            Err(UserInboxError::Invalid(_))
        ));
        let reopened = store.reopen_user_inbox_item(&item.id, None).unwrap();
        assert!(reopened.answers.is_empty());
        assert_eq!(reopened.questions.len(), 3);
    }

    #[test]
    fn v2_dedup_upsert_keeps_answers_only_for_unchanged_questions() {
        let (_dir, store) = temp_store("v2-dedup");
        let space = store.create_space("Dev").unwrap();
        let questions = vec![
            q("a", &[("y", "Yes"), ("n", "No")], false, false),
            q("b", &[("y", "Yes"), ("n", "No")], false, false),
        ];
        let item = store
            .upsert_user_inbox_item_with_content(
                v2_input(&space.id, "Two", Some("two")),
                question_content(questions.clone()),
            )
            .unwrap();
        store
            .answer_user_inbox_item(&item.id, None, &[ans("a", &["y"], None)], None)
            .unwrap();

        let same = store
            .upsert_user_inbox_item_with_content(
                v2_input(&space.id, "Two (retitled)", Some("two")),
                question_content(questions.clone()),
            )
            .unwrap();
        assert_eq!(same.id, item.id);
        assert_eq!(same.answers.len(), 1, "unchanged questions keep answers");

        // A content-less (title-only) dedup upsert keeps the v2 content and answers.
        let title_only = store
            .upsert_user_inbox_item(v2_input(&space.id, "Two (bumped)", Some("two")))
            .unwrap();
        assert_eq!(title_only.title, "Two (bumped)");
        assert!(!title_only.legacy);
        assert_eq!(title_only.questions.len(), 2);
        assert_eq!(title_only.answers.len(), 1);

        // A partial-answer note survives a later resolve without a note.
        store
            .answer_user_inbox_item(&item.id, None, &[ans("a", &["n"], None)], Some("prefer no"))
            .unwrap();
        let dismissed = store
            .resolve_user_inbox_item(&item.id, None, UserInboxStatus::Dismissed, None)
            .unwrap();
        assert_eq!(dismissed.resolution_note.as_deref(), Some("prefer no"));
        assert_eq!(dismissed.answers.len(), 1, "partial answers kept on dismiss");
        let item = store.reopen_user_inbox_item(&item.id, None).unwrap();

        let mut changed = questions;
        changed[1].options.push(opt("m", "Maybe"));
        let changed = store
            .upsert_user_inbox_item_with_content(
                v2_input(&space.id, "Two", Some("two")),
                question_content(changed),
            )
            .unwrap();
        assert!(changed.answers.is_empty(), "changed questions clear answers");
        assert_eq!(changed.questions[1].options.len(), 3);

        // Switching to fyi via dedup replaces the content.
        let fyi = store
            .upsert_user_inbox_item_with_content(
                v2_input(&space.id, "Two", Some("two")),
                Some(UserInboxContent {
                    item_type: UserInboxItemType::Fyi,
                    questions: Vec::new(),
                    system: false,
                }),
            )
            .unwrap();
        assert_eq!(fyi.id, item.id);
        assert_eq!(fyi.item_type, UserInboxItemType::Fyi);
        assert!(fyi.questions.is_empty());
    }

    #[test]
    fn v2_fyi_is_acknowledged_not_answered() {
        let (_dir, store) = temp_store("v2-fyi");
        let space = store.create_space("Dev").unwrap();
        let fyi = store
            .upsert_user_inbox_item_with_content(
                v2_input(&space.id, "Deployed v1.2", None),
                Some(UserInboxContent {
                    item_type: UserInboxItemType::Fyi,
                    questions: Vec::new(),
                    system: false,
                }),
            )
            .unwrap();
        assert_eq!(fyi.item_type, UserInboxItemType::Fyi);
        assert!(!fyi.legacy && fyi.questions.is_empty() && fyi.answers.is_empty());
        assert!(fyi.all_questions_answered());
        assert!(matches!(
            store.answer_user_inbox_item(&fyi.id, None, &[ans("x", &["y"], None)], None),
            Err(UserInboxError::Invalid(_))
        ));
        let done = store
            .resolve_user_inbox_item(&fyi.id, None, UserInboxStatus::Done, None)
            .unwrap();
        assert_eq!(done.status, UserInboxStatus::Done);
        assert!(done.answers.is_empty());
    }

    #[test]
    fn v2_legacy_items_read_as_done_not_now_question() {
        let (_dir, store) = temp_store("v2-legacy");
        let space = store.create_space("Dev").unwrap();
        let a = store
            .upsert_user_inbox_item(v2_input(&space.id, "Legacy A", None))
            .unwrap();
        let b = store
            .upsert_user_inbox_item(v2_input(&space.id, "Legacy B", None))
            .unwrap();
        let c = store
            .upsert_user_inbox_item(v2_input(&space.id, "Legacy C", None))
            .unwrap();
        assert!(a.legacy);
        assert_eq!(a.item_type, UserInboxItemType::Question);
        assert_eq!(a.questions, vec![legacy_user_inbox_question()]);
        let labels: Vec<&str> = a.questions[0].options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(labels, vec!["Done", "Not now"]);
        assert!(a.answers.is_empty());

        // Legacy resolve (done / dismissed) reads back as the matching answer.
        let a = store
            .resolve_user_inbox_item(&a.id, None, UserInboxStatus::Done, None)
            .unwrap();
        assert_eq!(a.answers.len(), 1);
        assert_eq!(a.answers[0].option_ids, vec![LEGACY_OPTION_DONE]);
        let b = store
            .resolve_user_inbox_item(&b.id, None, UserInboxStatus::Dismissed, None)
            .unwrap();
        assert_eq!(b.answers[0].option_labels, vec!["Not now"]);

        // Answering the computed question: Not now dismisses, Done resolves.
        assert!(
            store
                .answer_user_inbox_item(&c.id, None, &[ans(LEGACY_QUESTION_ID, &["maybe"], None)], None)
                .is_err()
        );
        let (c_after, resolved) = store
            .answer_user_inbox_item(
                &c.id,
                None,
                &[ans(LEGACY_QUESTION_ID, &[LEGACY_OPTION_NOT_NOW], None)],
                Some("later"),
            )
            .unwrap();
        assert!(resolved);
        assert_eq!(c_after.status, UserInboxStatus::Dismissed);
        assert_eq!(c_after.resolution_note.as_deref(), Some("later"));
        assert!(c_after.legacy);
        let c_reopened = store.reopen_user_inbox_item(&c.id, None).unwrap();
        let (c_done, _) = store
            .answer_user_inbox_item(
                &c_reopened.id,
                None,
                &[ans(LEGACY_QUESTION_ID, &[LEGACY_OPTION_DONE], None)],
                None,
            )
            .unwrap();
        assert_eq!(c_done.status, UserInboxStatus::Done);
    }

    #[test]
    fn v2_content_validation_errors() {
        let (_dir, store) = temp_store("v2-validation");
        let space = store.create_space("Dev").unwrap();
        let two = [("a", "A"), ("b", "B")];
        let mut with_default = q("x", &two, false, false);
        with_default.default = vec!["a".into(), "b".into()];
        let mut bad_default = q("x", &two, false, false);
        bad_default.default = vec!["zzz".into()];
        let mut empty_prompt = q("x", &two, false, false);
        empty_prompt.prompt = "  ".into();
        let cases: Vec<(&str, UserInboxContent)> = vec![
            (
                "fyi with questions",
                UserInboxContent {
                    item_type: UserInboxItemType::Fyi,
                    questions: vec![q("x", &two, false, false)],
                    system: false,
                },
            ),
            ("question without questions", question_content(vec![]).unwrap()),
            (
                "duplicate question ids",
                question_content(vec![q("x", &two, false, false), q("x", &two, false, false)]).unwrap(),
            ),
            (
                "duplicate option ids",
                question_content(vec![q("x", &[("a", "A"), ("a", "B")], false, false)]).unwrap(),
            ),
            ("one option, no other", question_content(vec![q("x", &[("a", "A")], false, false)]).unwrap()),
            (
                "seven options",
                question_content(vec![q(
                    "x",
                    &[("1", "1"), ("2", "2"), ("3", "3"), ("4", "4"), ("5", "5"), ("6", "6"), ("7", "7")],
                    false,
                    true,
                )])
                .unwrap(),
            ),
            ("empty label", question_content(vec![q("x", &[("a", "A"), ("b", " ")], false, false)]).unwrap()),
            ("bad id", question_content(vec![q("has space", &two, false, false)]).unwrap()),
            ("two defaults on single", question_content(vec![with_default]).unwrap()),
            ("unknown default", question_content(vec![bad_default]).unwrap()),
            ("empty prompt", question_content(vec![empty_prompt]).unwrap()),
            (
                "eleven questions",
                question_content((0..11).map(|i| q(&format!("q{i}"), &two, false, false)).collect())
                    .unwrap(),
            ),
        ];
        for (name, content) in cases {
            let err = store
                .upsert_user_inbox_item_with_content(v2_input(&space.id, name, None), Some(content))
                .unwrap_err();
            assert!(matches!(err, UserInboxError::Invalid(_)), "{name}: {err:?}");
        }
        assert_eq!(store.count_open_user_inbox_items(None).unwrap(), 0);

        // Allowed edge cases: free-text-only question, missing ids are generated.
        let free_text = store
            .upsert_user_inbox_item_with_content(
                v2_input(&space.id, "Free text", None),
                question_content(vec![
                    UserInboxQuestion {
                        id: String::new(),
                        prompt: "What name?".into(),
                        options: vec![],
                        multi: false,
                        allow_other: true,
                        default: vec![],
                    },
                    UserInboxQuestion {
                        id: String::new(),
                        prompt: "Which?".into(),
                        options: vec![opt("", "One"), opt("", "Two")],
                        multi: false,
                        allow_other: false,
                        default: vec!["o2".into()],
                    },
                ]),
            )
            .unwrap();
        assert_eq!(free_text.questions[0].id, "q1");
        assert_eq!(free_text.questions[1].id, "q2");
        assert_eq!(free_text.questions[1].options[1].id, "o2");
        assert_eq!(free_text.questions[1].default, vec!["o2"]);
    }

    #[test]
    fn v2_transient_items_close_with_structured_answers() {
        let (_dir, store) = temp_store("v2-transient");
        let space = store.create_space("Dev").unwrap();
        let mut input = v2_input(&space.id, "Approval needed: bash", Some("approval:a1"));
        input.session_id = Some("sess-1".into());
        let approval = store
            .upsert_user_inbox_item_with_content(
                input,
                Some(UserInboxContent {
                    item_type: UserInboxItemType::Question,
                    questions: vec![approval_user_inbox_question("Allow bash?")],
                    system: true,
                }),
            )
            .unwrap();
        assert!(approval.is_transient());
        assert_eq!(approval.questions[0].options.len(), 3);
        // The inbox answer endpoint must go through the broker, not the store.
        assert!(matches!(
            store.answer_user_inbox_item(
                &approval.id,
                None,
                &[ans(APPROVAL_QUESTION_ID, &[APPROVAL_OPTION_ALLOW_ONCE], None)],
                None,
            ),
            Err(UserInboxError::Invalid(_))
        ));

        // System questions skip the 2–6 option limit (ask_user can have 1 or 8 options).
        let mut ask = v2_input(&space.id, "Question: pick", Some("question:q1"));
        ask.session_id = Some("sess-1".into());
        let many: Vec<(String, String)> =
            (0..8).map(|i| (format!("opt {i}"), format!("Option {i}"))).collect();
        let ask_item = store
            .upsert_user_inbox_item_with_content(
                ask,
                Some(UserInboxContent {
                    item_type: UserInboxItemType::Question,
                    questions: vec![UserInboxQuestion {
                        id: ASK_USER_QUESTION_ID.into(),
                        prompt: "Pick".into(),
                        options: many.iter().map(|(i, l)| opt(i, l)).collect(),
                        multi: true,
                        allow_other: true,
                        default: vec![],
                    }],
                    system: true,
                }),
            )
            .unwrap();
        assert_eq!(ask_item.questions[0].options[3].id, "opt 3", "system ids kept verbatim");

        let closed = store
            .close_transient_user_inbox_item_with_answers(
                "approval:a1",
                &[ans(APPROVAL_QUESTION_ID, &[APPROVAL_OPTION_DENY], None)],
                Some("Approval resolved"),
            )
            .unwrap();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].status, UserInboxStatus::Dismissed, "status unchanged for old clients");
        assert_eq!(closed[0].resolution_note.as_deref(), Some("Approval resolved"));
        assert_eq!(closed[0].answers[0].option_labels, vec!["Deny"]);
        // Idempotent: a second close (event loop after the inbox route) is a no-op.
        assert!(
            store
                .close_transient_user_inbox_item_with_answers("approval:a1", &[], Some("x"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.get_user_inbox_item(&approval.id).unwrap().unwrap().answers.len(),
            1
        );

        let closed = store
            .close_transient_user_inbox_item_with_answers(
                "question:q1",
                &[ans(ASK_USER_QUESTION_ID, &["opt 1", "unknown"], Some("and more"))],
                Some("Question answered"),
            )
            .unwrap();
        let a = &closed[0].answers[0];
        assert_eq!(a.option_labels, vec!["Option 1", "unknown"], "lenient labels");
        assert_eq!(a.other_text.as_deref(), Some("and more"));
    }

    fn approval_item(store: &SessionStore, space_id: &str, key: &str) -> UserInboxItemRecord {
        let mut input = v2_input(space_id, "Approval needed: bash", Some(key));
        input.session_id = Some("sess-1".into());
        store
            .upsert_user_inbox_item_with_content(
                input,
                Some(UserInboxContent {
                    item_type: UserInboxItemType::Question,
                    questions: vec![approval_user_inbox_question("Allow bash?")],
                    system: true,
                }),
            )
            .unwrap()
    }

    #[test]
    fn v2_transient_answer_ordering_is_deterministic_either_way() {
        let (_dir, store) = temp_store("v2-transient-race");
        let space = store.create_space("Dev").unwrap();

        // Event loop closes first (imprecise deny), then the inbox route records the accepted
        // answer with the deny note: the precise answer wins.
        let a = approval_item(&store, &space.id, "approval:el-first");
        store
            .close_transient_user_inbox_item_with_answers(
                "approval:el-first",
                &[ans(APPROVAL_QUESTION_ID, &[APPROVAL_OPTION_DENY], None)],
                Some("Approval resolved"),
            )
            .unwrap();
        let rec = store
            .record_transient_user_inbox_answer(
                &a.id,
                &ans(APPROVAL_QUESTION_ID, &[APPROVAL_OPTION_DENY], Some("use staging")),
                Some("Approval resolved"),
            )
            .unwrap()
            .unwrap();
        assert_eq!(rec.status, UserInboxStatus::Dismissed);
        assert_eq!(rec.resolution_note.as_deref(), Some("Approval resolved"));
        assert_eq!(rec.answers.len(), 1);
        assert_eq!(rec.answers[0].other_text.as_deref(), Some("use staging"));

        // Route records first, then the event loop's close: a no-op that keeps the answer.
        let b = approval_item(&store, &space.id, "approval:route-first");
        store
            .record_transient_user_inbox_answer(
                &b.id,
                &ans(APPROVAL_QUESTION_ID, &[APPROVAL_OPTION_ALLOW_SESSION], None),
                Some("Approval resolved"),
            )
            .unwrap();
        assert!(
            store
                .close_transient_user_inbox_item_with_answers(
                    "approval:route-first",
                    &[ans(APPROVAL_QUESTION_ID, &[APPROVAL_OPTION_DENY], None)],
                    Some("Approval resolved"),
                )
                .unwrap()
                .is_empty()
        );
        let b = store.get_user_inbox_item(&b.id).unwrap().unwrap();
        assert_eq!(b.answers[0].option_ids, vec![APPROVAL_OPTION_ALLOW_SESSION]);

        // The accepted answer's note replaces a racing orphan-sweep note.
        let c = approval_item(&store, &space.id, "approval:swept");
        store
            .dismiss_open_user_inbox_items_by_ids(&[c.id.clone()], Some("No longer pending"))
            .unwrap();
        let c = store
            .record_transient_user_inbox_answer(
                &c.id,
                &ans(APPROVAL_QUESTION_ID, &[APPROVAL_OPTION_ALLOW_ONCE], None),
                Some("Approval resolved"),
            )
            .unwrap()
            .unwrap();
        assert_eq!(c.resolution_note.as_deref(), Some("Approval resolved"));
        assert_eq!(c.answers[0].option_ids, vec![APPROVAL_OPTION_ALLOW_ONCE]);

        // Stale answers on an OPEN system prompt count as none: the real decision overwrites.
        let d = approval_item(&store, &space.id, "approval:stale");
        {
            let conn = store.lock_db();
            conn.execute(
                "UPDATE user_inbox_items SET answers_json = ?1 WHERE id = ?2",
                params![
                    r#"[{"question_id":"decision","option_ids":["allow_once"],"option_labels":["Allow once"]}]"#,
                    &d.id
                ],
            )
            .unwrap();
        }
        let closed = store
            .close_transient_user_inbox_item_with_answers(
                "approval:stale",
                &[ans(APPROVAL_QUESTION_ID, &[APPROVAL_OPTION_DENY], None)],
                Some("Approval resolved"),
            )
            .unwrap();
        assert_eq!(closed[0].answers[0].option_ids, vec![APPROVAL_OPTION_DENY]);

        // Non-system items are never touched by the recorder.
        let plain = store
            .upsert_user_inbox_item(v2_input(&space.id, "Plain", None))
            .unwrap();
        assert!(
            store
                .record_transient_user_inbox_answer(&plain.id, &ans("status", &["done"], None), None)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.get_user_inbox_item(&plain.id).unwrap().unwrap().status,
            UserInboxStatus::Open
        );
    }

    #[test]
    fn v2_questions_are_versioned_and_unknown_formats_are_not_answerable() {
        let dir = std::env::temp_dir().join(format!("ti-user-inbox-v2-version-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = TempDir(dir.clone());
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Dev").unwrap();
        let item = store
            .upsert_user_inbox_item_with_content(
                v2_input(&space.id, "Versioned", None),
                question_content(vec![q("a", &[("y", "Yes"), ("n", "No")], false, false)]),
            )
            .unwrap();
        let conn = Connection::open(horsie_core::resolve_db_path(&dir)).unwrap();
        let raw: String = conn
            .query_row(
                "SELECT questions_json FROM user_inbox_items WHERE id = ?1",
                params![&item.id],
                |r| r.get(0),
            )
            .unwrap();
        let raw: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(raw["version"], USER_INBOX_QUESTIONS_VERSION);
        assert_eq!(raw["questions"][0]["id"], "a");

        // A bare array (pre-envelope) still reads as version 1.
        let set = |id: &str, item_type: &str, questions: &str| {
            conn.execute(
                "UPDATE user_inbox_items SET item_type = ?1, questions_json = ?2 WHERE id = ?3",
                params![item_type, questions, id],
            )
            .unwrap();
        };
        set(&item.id, "question", r#"[{"id":"a","prompt":"A?","options":[{"id":"y","label":"Yes"},{"id":"n","label":"No"}]}]"#);
        let bare = store.get_user_inbox_item(&item.id).unwrap().unwrap();
        assert!(!bare.unknown_format && !bare.legacy);
        assert_eq!(bare.questions[0].options.len(), 2);

        // Unknown questions version or item_type: shown, not answerable, still resolvable.
        for (item_type, questions) in [
            ("question", r#"{"version":2,"questions":[{"id":"a","prompt":"A?","shape":"slider"}]}"#),
            ("poll", r#"{"version":1,"questions":[]}"#),
        ] {
            set(&item.id, item_type, questions);
            let rec = store.get_user_inbox_item(&item.id).unwrap().unwrap();
            assert!(rec.unknown_format, "{item_type}");
            assert!(!rec.legacy, "not treated as legacy");
            assert_eq!(rec.item_type, UserInboxItemType::Question);
            assert!(rec.questions.is_empty() && rec.answers.is_empty());
            assert!(!rec.all_questions_answered());
            let err = store
                .answer_user_inbox_item(&item.id, None, &[ans("a", &["y"], None)], None)
                .unwrap_err();
            assert!(
                matches!(&err, UserInboxError::Invalid(m) if m.contains("newer")),
                "{err:?}"
            );
            let err = store
                .answer_user_inbox_item(&item.id, None, &[ans(LEGACY_QUESTION_ID, &[LEGACY_OPTION_DONE], None)], None)
                .unwrap_err();
            assert!(matches!(err, UserInboxError::Invalid(_)), "no legacy fallback");
        }
        let done = store
            .resolve_user_inbox_item(&item.id, None, UserInboxStatus::Done, None)
            .unwrap();
        assert_eq!(done.status, UserInboxStatus::Done);
    }

    #[test]
    fn v2_open_item_with_complete_stale_answers_reads_unanswered() {
        let dir = std::env::temp_dir().join(format!("ti-user-inbox-v2-stale-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = TempDir(dir.clone());
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Dev").unwrap();
        let item = store
            .upsert_user_inbox_item_with_content(
                v2_input(&space.id, "Two", None),
                question_content(vec![
                    q("a", &[("y", "Yes"), ("n", "No")], false, false),
                    q("b", &[("y", "Yes"), ("n", "No")], false, false),
                ]),
            )
            .unwrap();
        let (done, _) = store
            .answer_user_inbox_item(
                &item.id,
                None,
                &[ans("a", &["y"], None), ans("b", &["n"], None)],
                None,
            )
            .unwrap();
        assert_eq!(done.status, UserInboxStatus::Done);
        // An older server's reopen flips status but leaves answers_json behind.
        let conn = Connection::open(horsie_core::resolve_db_path(&dir)).unwrap();
        conn.execute(
            "UPDATE user_inbox_items SET status = 'open', resolved_at = NULL WHERE id = ?1",
            params![&item.id],
        )
        .unwrap();
        let stale = store.get_user_inbox_item(&item.id).unwrap().unwrap();
        assert_eq!(stale.status, UserInboxStatus::Open);
        assert!(stale.answers.is_empty(), "complete answers on an open item are stale");

        // Resolving without answering really clears them (they don't resurface once closed).
        let dismissed = store
            .resolve_user_inbox_item(&item.id, None, UserInboxStatus::Dismissed, None)
            .unwrap();
        assert!(dismissed.answers.is_empty());
        let stored: Option<String> = conn
            .query_row(
                "SELECT answers_json FROM user_inbox_items WHERE id = ?1",
                params![&item.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored.as_deref(), Some("[]"));
        // Back to the stale state for the answer-path check below.
        conn.execute(
            "UPDATE user_inbox_items SET status = 'open', resolved_at = NULL,
                 answers_json = '[{\"question_id\":\"a\",\"option_ids\":[\"y\"]},{\"question_id\":\"b\",\"option_ids\":[\"n\"]}]'
             WHERE id = ?1",
            params![&item.id],
        )
        .unwrap();

        // Answering one question overwrites the stale set instead of resolving at once.
        let (partial, resolved) = store
            .answer_user_inbox_item(&item.id, None, &[ans("a", &["n"], None)], None)
            .unwrap();
        assert!(!resolved);
        assert_eq!(partial.status, UserInboxStatus::Open);
        assert_eq!(partial.answers.len(), 1);
        assert_eq!(partial.answers[0].option_ids, vec!["n"]);
    }

    #[test]
    fn v2_columns_are_added_to_existing_databases() {
        let dir = std::env::temp_dir().join(format!("ti-user-inbox-v2-mig-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = TempDir(dir.clone());
        let space_id = {
            let store = SessionStore::open(&dir).unwrap();
            store.create_space("Alpha").unwrap().id
        };
        // Simulate a pre-v2 database: drop the new columns and insert an old-style row.
        {
            let conn = Connection::open(horsie_core::resolve_db_path(&dir)).unwrap();
            conn.execute_batch(
                "ALTER TABLE user_inbox_items DROP COLUMN item_type;
                 ALTER TABLE user_inbox_items DROP COLUMN questions_json;
                 ALTER TABLE user_inbox_items DROP COLUMN answers_json;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO user_inbox_items (id, space_id, title, kind, status, created_at, updated_at)
                 VALUES ('old', ?1, 'Old item', 'review', 'open', 'x', 'x')",
                params![&space_id],
            )
            .unwrap();
        }
        let store = SessionStore::open(&dir).unwrap();
        let old = store.get_user_inbox_item("old").unwrap().unwrap();
        assert!(old.legacy);
        // An unreadable `questions_json` on a question row falls back to the legacy view.
        {
            let conn = Connection::open(horsie_core::resolve_db_path(&dir)).unwrap();
            conn.execute(
                "INSERT INTO user_inbox_items (id, space_id, title, status, created_at, updated_at, item_type, questions_json)
                 VALUES ('broken', ?1, 'Broken', 'open', 'x', 'x', 'question', '{not json')",
                params![&space_id],
            )
            .unwrap();
        }
        let broken = store.get_user_inbox_item("broken").unwrap().unwrap();
        assert!(broken.legacy);
        assert_eq!(broken.questions[0].id, LEGACY_QUESTION_ID);
        assert_eq!(old.item_type, UserInboxItemType::Question);
        assert_eq!(old.kind, UserInboxKind::Review);
        let fyi = store
            .upsert_user_inbox_item_with_content(
                v2_input(&space_id, "New", None),
                Some(UserInboxContent {
                    item_type: UserInboxItemType::Fyi,
                    questions: vec![],
                    system: false,
                }),
            )
            .unwrap();
        assert_eq!(fyi.item_type, UserInboxItemType::Fyi);
    }

    #[test]
    fn open_dedup_unique_migration_resolves_existing_duplicates_and_enforces_uniqueness() {
        let dir = std::env::temp_dir().join(format!("ti-user-inbox-dedup-mig-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = TempDir(dir.clone());
        let space_id = {
            let store = SessionStore::open(&dir).unwrap();
            store.create_space("Alpha").unwrap().id
        };

        // Simulate a database from before the migration that already holds duplicate open rows.
        {
            let conn = Connection::open(horsie_core::resolve_db_path(&dir)).unwrap();
            conn.execute_batch(&format!(
                "DROP INDEX idx_user_inbox_open_dedup;
                 DELETE FROM migrations WHERE name = '{USER_INBOX_OPEN_DEDUP_UNIQUE_MIGRATION}';"
            ))
            .unwrap();
            let insert = |id: &str, key: Option<&str>, status: &str, updated_at: &str| {
                conn.execute(
                    "INSERT INTO user_inbox_items
                     (id, space_id, title, status, dedup_key, created_at, updated_at)
                     VALUES (?1, ?2, ?1, ?3, ?4, ?5, ?5)",
                    params![id, &space_id, status, key, updated_at],
                )
                .unwrap();
            };
            insert("old", Some("pr:1"), "open", "2026-01-01T00:00:00+00:00");
            insert("newest", Some("pr:1"), "open", "2026-01-03T00:00:00+00:00");
            insert("middle", Some("pr:1"), "open", "2026-01-02T00:00:00+00:00");
            insert("done", Some("pr:1"), "done", "2026-01-04T00:00:00+00:00");
            insert("tie-a", Some("pr:2"), "open", "2026-01-01T00:00:00+00:00");
            insert("tie-b", Some("pr:2"), "open", "2026-01-01T00:00:00+00:00");
            insert("nokey-1", None, "open", "2026-01-01T00:00:00+00:00");
            insert("nokey-2", None, "open", "2026-01-01T00:00:00+00:00");
        }

        // Reopening runs the migration: it must succeed despite the duplicates.
        let store = SessionStore::open(&dir).unwrap();
        let status = |id: &str| store.get_user_inbox_item(id).unwrap().unwrap().status;
        assert_eq!(status("newest"), UserInboxStatus::Open);
        assert_eq!(status("old"), UserInboxStatus::Dismissed);
        assert_eq!(status("middle"), UserInboxStatus::Dismissed);
        assert_eq!(status("done"), UserInboxStatus::Done);
        assert_eq!(status("tie-b"), UserInboxStatus::Open, "ties keep the later insert");
        assert_eq!(status("tie-a"), UserInboxStatus::Dismissed);
        assert_eq!(status("nokey-1"), UserInboxStatus::Open);
        assert_eq!(status("nokey-2"), UserInboxStatus::Open);
        let dismissed = store.get_user_inbox_item("old").unwrap().unwrap();
        assert!(
            dismissed
                .resolution_note
                .as_deref()
                .is_some_and(|n| n.contains("duplicate"))
        );

        // The database itself now rejects a second open row for the same key...
        {
            let conn = Connection::open(horsie_core::resolve_db_path(&dir)).unwrap();
            let dup = conn.execute(
                "INSERT INTO user_inbox_items
                 (id, space_id, title, status, dedup_key, created_at, updated_at)
                 VALUES ('dup', ?1, 'dup', 'open', 'pr:1', 'x', 'x')",
                params![&space_id],
            );
            assert!(dup.is_err(), "unique index must reject duplicate open dedup keys");
        }

        // ...and reopening a resolved copy while another is open is refused cleanly.
        let err = store.reopen_user_inbox_item("old", None).unwrap_err();
        assert!(matches!(err, UserInboxError::Invalid(_)), "got {err:?}");
        store
            .resolve_user_inbox_item("newest", None, UserInboxStatus::Done, None)
            .unwrap();
        assert_eq!(
            store.reopen_user_inbox_item("old", None).unwrap().status,
            UserInboxStatus::Open
        );
    }
}
