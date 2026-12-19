use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use uuid::Uuid;

pub type SessionId = String;
pub type MessageId = String;
pub type ToolCallId = String;

pub fn new_id() -> String {
    Uuid::new_v4().to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingLevel {
    Off,
    Low,
    #[default]
    Medium,
    High,
}

impl ThinkingLevel {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
        }
    }

    pub fn all() -> [Self; 4] {
        [Self::Off, Self::Low, Self::Medium, Self::High]
    }
}

/// Controls how Jarvis gates tool execution before running a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Prompt the user before running mutating or high-risk tools.
    Ask,
    /// Deterministic rules + isolated LLM safety classifier; escalates risky actions.
    #[default]
    Auto,
    /// Read-only mode: blocks all mutating and high-risk tools.
    Plan,
    /// Bypass all permission checks (unattended full autonomy).
    FullAuto,
}

impl PermissionMode {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::Auto => "Auto",
            Self::Plan => "Plan",
            Self::FullAuto => "Full Auto",
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Ask => "Confirm before edits and commands",
            Self::Auto => "Auto-approve safe actions; check risky ones",
            Self::Plan => "Read-only; no file edits or commands",
            Self::FullAuto => "Run all tools without confirmation",
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Auto => "auto",
            Self::Plan => "plan",
            Self::FullAuto => "full_auto",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(Self::Ask),
            "auto" => Some(Self::Auto),
            "plan" => Some(Self::Plan),
            "full_auto" | "fullauto" | "full-auto" => Some(Self::FullAuto),
            _ => None,
        }
    }

    pub fn all() -> [Self; 4] {
        [Self::Auto, Self::Ask, Self::Plan, Self::FullAuto]
    }
}

/// Configuration for the Tier-2 LLM safety classifier used in `PermissionMode::Auto`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassifierConfig {
    /// Optional provider ID override for the classifier (defaults to the turn's provider).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    /// Optional model ID override for the classifier (defaults to the turn's model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Maximum seconds to wait for a classifier verdict before failing closed.
    #[serde(default = "default_classifier_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_classifier_timeout_secs() -> u64 {
    8
}

impl Default for ClassifierConfig {
    fn default() -> Self {
        Self {
            provider_id: None,
            model_id: None,
            timeout_secs: default_classifier_timeout_secs(),
        }
    }
}

impl ClassifierConfig {
    /// Returns `true` when an explicit classifier provider and model are configured.
    pub fn is_configured(&self) -> bool {
        self.provider_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            && self
                .model_id
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyDecisionSource {
    Rule,
    Classifier,
    User,
    CircuitBreaker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyVerdict {
    Allow,
    AskUser,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub id: String,
    pub session_id: SessionId,
    pub tool_call_id: ToolCallId,
    pub tool_name: String,
    pub arguments: Value,
    pub reason: String,
    pub source: PolicyDecisionSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce,
    AllowForSession,
    Deny(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Interrupted,
    Error,
    Other(String),
}

/// Token usage reported for a single model turn.
///
/// `input_tokens` represents total input tokens (including any cached read/write tokens)
/// across all providers so context-window utilization and cache-hit ratios are uniform.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    pub id: String,
    pub media_type: String,
    pub data_base64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<PathBuf>,
}

impl ImageAttachment {
    pub fn from_file(path: &std::path::Path) -> std::io::Result<Self> {
        use base64::Engine;
        let bytes = std::fs::read(path)?;
        let media_type = guess_media_type(path);
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned());
        Ok(Self {
            id: new_id(),
            media_type,
            data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
            filename,
            source_path: Some(path.to_path_buf()),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileAttachment {
    pub id: String,
    pub filename: String,
    pub media_type: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
}

impl FileAttachment {
    pub fn from_file(path: &std::path::Path) -> std::io::Result<Self> {
        use base64::Engine;
        let bytes = std::fs::read(path)?;
        let size_bytes = bytes.len() as u64;
        let media_type = guess_media_type(path);
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "attachment".to_string());

        let (text_content, data_base64) = match String::from_utf8(bytes.clone()) {
            Ok(text) => (Some(text), None),
            Err(_) => (
                None,
                Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
            ),
        };

        Ok(Self {
            id: new_id(),
            filename,
            media_type,
            size_bytes,
            source_path: Some(path.to_path_buf()),
            text_content,
            data_base64,
        })
    }
}

pub fn is_image_path(path: &std::path::Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp")
    )
}

pub fn guess_media_type(path: &std::path::Path) -> String {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
        Some("md") => "text/markdown",
        Some("rs") => "text/x-rust",
        Some("py") => "text/x-python",
        Some("ts" | "tsx") => "text/typescript",
        Some("js" | "jsx") => "text/javascript",
        Some("txt" | "log" | "toml" | "yaml" | "yml") => "text/plain",
        _ => "application/octet-stream",
    }
    .to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: ToolCallId,
    pub name: String,
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_meta: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub tool_call_id: ToolCallId,
    pub tool_name: String,
    pub content: Vec<ContentBlock>,
    #[serde(default)]
    pub is_error: bool,
}

impl ToolResult {
    pub fn text(tool_call_id: impl Into<String>, tool_name: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            tool_call_id: tool_call_id.into(),
            tool_name: tool_name.into(),
            content: vec![ContentBlock::Text { text: text.into() }],
            is_error: false,
        }
    }

    pub fn error(tool_call_id: impl Into<String>, tool_name: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            tool_call_id: tool_call_id.into(),
            tool_name: tool_name.into(),
            content: vec![ContentBlock::Text { text: text.into() }],
            is_error: true,
        }
    }

    pub fn text_summary(&self) -> String {
        self.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionRequest {
    pub id: String,
    #[serde(default)]
    pub session_id: SessionId,
    #[serde(default)]
    pub tool_call_id: ToolCallId,
    pub prompt: String,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub allow_multiple: bool,
    #[serde(default = "default_true")]
    pub allow_freeform: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    pub question_id: String,
    #[serde(default)]
    pub selected_options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeform_text: Option<String>,
    #[serde(default)]
    pub declined: bool,
}

impl QuestionAnswer {
    pub fn declined(question_id: impl Into<String>) -> Self {
        Self {
            question_id: question_id.into(),
            selected_options: Vec::new(),
            freeform_text: None,
            declined: true,
        }
    }

    pub fn display_text(&self) -> String {
        if self.declined {
            return "(declined)".to_string();
        }
        let mut parts = Vec::new();
        if !self.selected_options.is_empty() {
            parts.push(self.selected_options.join(", "));
        }
        if let Some(text) = &self.freeform_text {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed.to_string());
            }
        }
        if parts.is_empty() {
            "(no response)".to_string()
        } else {
            parts.join(" — ")
        }
    }
}

/// Provider-agnostic content block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    Image(ImageAttachment),
    File(FileAttachment),
    ToolCall(ToolCall),
    ToolResult(ToolResult),
    Question(QuestionRequest),
    QuestionAnswer(QuestionAnswer),
}

/// Generic message model shared across all providers and stored in JSONL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: MessageId,
    pub role: Role,
    pub content: Vec<ContentBlock>,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_meta: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
}

impl Message {
    pub fn new(role: Role, content: Vec<ContentBlock>) -> Self {
        Self {
            id: new_id(),
            role,
            content,
            created_at: Utc::now(),
            provider_meta: BTreeMap::new(),
            usage: None,
            stop_reason: None,
        }
    }

    pub fn user_text(text: impl Into<String>) -> Self {
        Self::new(Role::User, vec![ContentBlock::Text { text: text.into() }])
    }

    pub fn assistant(content: Vec<ContentBlock>) -> Self {
        Self::new(Role::Assistant, content)
    }

    pub fn tool_result(result: ToolResult) -> Self {
        Self::new(Role::Tool, vec![ContentBlock::ToolResult(result)])
    }

    pub fn plain_text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Space index row persisted in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceMeta {
    pub id: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_thinking_level: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_project_id: Option<String>,
    /// Optional per-space grant for the `computer_control` tool (off by default).
    #[serde(default)]
    pub computer_control_enabled: bool,
    /// Optional case-insensitive app name substrings restricting `computer_control` (empty = all apps).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub computer_control_allowed_apps: Vec<String>,
}

/// Local folder project persisted in SQLite (decoupled from sessions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMeta {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    pub created_at: DateTime<Utc>,
}

/// Session index row persisted in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: SessionId,
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<ToolCallId>,
    pub title: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub provider_id: String,
    pub model_id: String,
    pub working_dir: PathBuf,
    pub jsonl_path: PathBuf,
    pub message_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<DateTime<Utc>>,
}

/// One JSONL record appended to a session's local `.jsonl` file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionEntry {
    SessionCreated {
        id: SessionId,
        title: String,
        provider_id: String,
        model_id: String,
        working_dir: PathBuf,
        created_at: DateTime<Utc>,
    },
    Message {
        message: Message,
    },
    MetaUpdated {
        title: Option<String>,
        provider_id: Option<String>,
        model_id: Option<String>,
        updated_at: DateTime<Utc>,
    },
    Interrupted {
        at: DateTime<Utc>,
    },
    Error {
        message: String,
        at: DateTime<Utc>,
    },
    TurnStopped {
        stop_reason: StopReason,
        at: DateTime<Utc>,
    },
    Compacted {
        summary: String,
        compacted_messages: usize,
        at: DateTime<Utc>,
    },
}

/// Persistent background bot persisted in SQLite with its own local folder (`agent.md`, `memory/index.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotMeta {
    pub id: String,
    pub space_id: String,
    pub session_id: SessionId,
    pub name: String,
    pub icon: String,
    pub provider_id: String,
    pub model_id: String,
    pub thinking_level: ThinkingLevel,
    pub working_dir: PathBuf,
    pub bot_dir: PathBuf,
    pub auto_compact_threshold: usize,
    pub paused: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Kanban column status for space issues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IssueStatus {
    #[default]
    Todo,
    InProgress,
    Review,
    Done,
}

impl IssueStatus {
    pub fn all() -> [Self; 4] {
        [Self::Todo, Self::InProgress, Self::Review, Self::Done]
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Todo => "Todo",
            Self::InProgress => "In Progress",
            Self::Review => "Review",
            Self::Done => "Done",
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::InProgress => "in_progress",
            Self::Review => "review",
            Self::Done => "done",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "in_progress" => Self::InProgress,
            "review" => Self::Review,
            "done" => Self::Done,
            _ => Self::Todo,
        }
    }

    pub fn prev(&self) -> Option<Self> {
        match self {
            Self::Todo => None,
            Self::InProgress => Some(Self::Todo),
            Self::Review => Some(Self::InProgress),
            Self::Done => Some(Self::Review),
        }
    }

    pub fn next(&self) -> Option<Self> {
        match self {
            Self::Todo => Some(Self::InProgress),
            Self::InProgress => Some(Self::Review),
            Self::Review => Some(Self::Done),
            Self::Done => None,
        }
    }
}

/// Issue card persisted in SQLite, scoped to a space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueMeta {
    pub id: String,
    pub space_id: String,
    pub number: i64,
    pub title: String,
    pub description: String,
    pub status: IssueStatus,
    #[serde(default)]
    pub position: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_paths: Vec<PathBuf>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Persistent comment attached to an issue card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueComment {
    pub id: String,
    pub issue_id: String,
    /// Author category: `"user"`, `"session"`, or `"bot"`.
    pub author_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_id: Option<String>,
    pub author_name: String,
    pub body: String,
    pub created_at: DateTime<Utc>,
}

/// Severity level for messages in a bot's inbox.
///
/// Ordered from lowest (`Low`) to highest (`Urgent`) so threshold comparisons
/// such as `severity >= settings.immediate_min_severity` work directly.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum InboxSeverity {
    Low,
    #[default]
    Info,
    Warning,
    Urgent,
}

impl InboxSeverity {
    pub fn all() -> [Self; 4] {
        [Self::Low, Self::Info, Self::Warning, Self::Urgent]
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Urgent => "urgent",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "info" => Some(Self::Info),
            "warning" | "warn" => Some(Self::Warning),
            "urgent" => Some(Self::Urgent),
            _ => None,
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        Self::parse(s).unwrap_or(Self::Info)
    }
}

/// A message queued in a bot's persistent inbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxMessage {
    pub id: String,
    pub bot_id: String,
    /// Origin of the message: `"session_event" | "issue_event" | "schedule" | "user" | "bot" | "system"`.
    pub source: String,
    /// Event category: `"app_started" | "schedule_fired" | "session_created" | "session_finished" | "session_failed" | "message"`.
    pub event_type: String,
    pub severity: InboxSeverity,
    pub title: String,
    pub body: String,
    pub metadata_json: String,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acked_at: Option<DateTime<Utc>>,
}

/// Per-bot self-configurable inbox notification & wake-up settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotInboxSettings {
    pub bot_id: String,
    /// Un-muted events with `severity >= immediate_min_severity` trigger an immediate wake-up.
    pub immediate_min_severity: InboxSeverity,
    /// Periodic digest interval in seconds (`0` = pull-only / no automatic digest).
    pub digest_interval_secs: u64,
    /// Event types ignored for automatic wake-ups (still stored and queryable via `bot_inbox`).
    pub muted_event_types: Vec<String>,
    /// Timestamp of the last delivered digest, used for digest pacing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_digest_at: Option<DateTime<Utc>>,
}

impl BotInboxSettings {
    pub fn default_for(bot_id: impl Into<String>) -> Self {
        Self {
            bot_id: bot_id.into(),
            immediate_min_severity: InboxSeverity::Urgent,
            digest_interval_secs: 60,
            muted_event_types: vec!["session_created".to_string()],
            last_digest_at: None,
        }
    }

    pub fn is_event_muted(&self, event_type: &str) -> bool {
        self.muted_event_types
            .iter()
            .any(|m| m.eq_ignore_ascii_case(event_type))
    }

    pub fn should_wake_immediately(&self, event_type: &str, severity: InboxSeverity) -> bool {
        !self.is_event_muted(event_type) && severity >= self.immediate_min_severity
    }

    /// Returns `true` when a digest wake-up is due given the oldest un-notified un-muted message
    /// timestamp and the current time.
    pub fn is_digest_due(&self, oldest_unnotified_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        if self.digest_interval_secs == 0 {
            return false;
        }
        let anchor = self
            .last_digest_at
            .map_or(oldest_unnotified_at, |last| last.max(oldest_unnotified_at));
        now.signed_duration_since(anchor)
            >= chrono::Duration::seconds(self.digest_interval_secs as i64)
    }
}

#[cfg(test)]
mod inbox_tests {
    use super::*;

    #[test]
    fn inbox_severity_ordering_and_parsing() {
        assert!(InboxSeverity::Low < InboxSeverity::Info);
        assert!(InboxSeverity::Info < InboxSeverity::Warning);
        assert!(InboxSeverity::Warning < InboxSeverity::Urgent);

        assert_eq!(InboxSeverity::parse("low"), Some(InboxSeverity::Low));
        assert_eq!(InboxSeverity::parse("INFO"), Some(InboxSeverity::Info));
        assert_eq!(InboxSeverity::parse("warn"), Some(InboxSeverity::Warning));
        assert_eq!(InboxSeverity::parse("urgent"), Some(InboxSeverity::Urgent));
        assert_eq!(InboxSeverity::parse("invalid"), None);
    }

    #[test]
    fn bot_inbox_settings_defaults_and_evaluation() {
        let mut settings = BotInboxSettings::default_for("bot-1");
        assert_eq!(settings.immediate_min_severity, InboxSeverity::Urgent);
        assert_eq!(settings.digest_interval_secs, 60);
        assert!(settings.is_event_muted("session_created"));
        assert!(!settings.is_event_muted("session_finished"));

        assert!(!settings.should_wake_immediately("session_created", InboxSeverity::Urgent));
        assert!(!settings.should_wake_immediately("session_finished", InboxSeverity::Info));
        assert!(settings.should_wake_immediately("session_failed", InboxSeverity::Urgent));
        assert!(settings.should_wake_immediately("app_started", InboxSeverity::Urgent));

        let t0 = Utc::now();
        assert!(!settings.is_digest_due(t0, t0 + chrono::Duration::seconds(59)));
        assert!(settings.is_digest_due(t0, t0 + chrono::Duration::seconds(60)));

        // Pacing respects last_digest_at if it is newer than oldest_unnotified_at
        settings.last_digest_at = Some(t0 + chrono::Duration::seconds(30));
        assert!(!settings.is_digest_due(t0, t0 + chrono::Duration::seconds(89)));
        assert!(settings.is_digest_due(t0, t0 + chrono::Duration::seconds(90)));

        // Pull-only mode (0) never triggers digest
        settings.digest_interval_secs = 0;
        assert!(!settings.is_digest_due(t0, t0 + chrono::Duration::seconds(9999)));
    }
}
