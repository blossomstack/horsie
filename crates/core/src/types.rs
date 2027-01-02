use chrono::{DateTime, Datelike, Local, Timelike, Utc};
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

pub const RUNTIME_NATIVE: &str = "native";
pub const RUNTIME_CLAUDE_CODE: &str = "claude_code";
pub const RUNTIME_PI: &str = "pi";
pub const RUNTIME_AGY: &str = "agy";

/// Strongly typed sum-type representing which agent runtime & model executes a session or bot.
///
/// Using an enum instead of loose `runtime_id` + `provider_id` + `model_id` strings makes
/// impossible combinations unrepresentable at compile time and drives the UI 1-to-1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentTarget {
    Native {
        provider_id: String,
        model_id: String,
    },
    ClaudeCode {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    Pi {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// Antigravity CLI (`agy acp`), driven over the Agent Client Protocol.
    Agy {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
}

impl Default for AgentTarget {
    fn default() -> Self {
        Self::Native {
            provider_id: String::new(),
            model_id: String::new(),
        }
    }
}

impl AgentTarget {
    pub fn native(provider_id: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self::Native {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
        }
    }

    pub fn claude_code(model: Option<String>) -> Self {
        Self::ClaudeCode {
            model: model.and_then(|m| {
                let t = m.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            }),
        }
    }

    pub fn pi(model: Option<String>) -> Self {
        Self::Pi {
            model: model.and_then(|m| {
                let t = m.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            }),
        }
    }

    pub fn agy(model: Option<String>) -> Self {
        Self::Agy {
            model: model.and_then(|m| {
                let t = m.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            }),
        }
    }

    /// Canonical runtime identifier for `RuntimeRegistry` lookup.
    pub fn runtime_id(&self) -> &'static str {
        match self {
            Self::Native { .. } => RUNTIME_NATIVE,
            Self::ClaudeCode { .. } => RUNTIME_CLAUDE_CODE,
            Self::Pi { .. } => RUNTIME_PI,
            Self::Agy { .. } => RUNTIME_AGY,
        }
    }

    /// Human-readable runtime name for UI badges and pickers.
    pub fn runtime_label(&self) -> &'static str {
        match self {
            Self::Native { .. } => "Native",
            Self::ClaudeCode { .. } => "Claude Code",
            Self::Pi { .. } => "Pi",
            Self::Agy { .. } => "Antigravity",
        }
    }

    pub fn is_native(&self) -> bool {
        matches!(self, Self::Native { .. })
    }

    /// Returns `(provider_id, model_id)` if this target is `AgentTarget::Native`.
    pub fn native_provider_model(&self) -> Option<(&str, &str)> {
        match self {
            Self::Native {
                provider_id,
                model_id,
            } => Some((provider_id.as_str(), model_id.as_str())),
            _ => None,
        }
    }

    /// Returns a legacy `(provider_id, model_id)` pair kept synchronized in SQLite
    /// and legacy API fields for backward compatibility.
    pub fn legacy_provider_model(&self) -> (String, String) {
        match self {
            Self::Native {
                provider_id,
                model_id,
            } => (provider_id.clone(), model_id.clone()),
            Self::ClaudeCode { model } => (
                RUNTIME_CLAUDE_CODE.to_string(),
                model
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("default")
                    .to_string(),
            ),
            Self::Pi { model } => (
                RUNTIME_PI.to_string(),
                model
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("default")
                    .to_string(),
            ),
            Self::Agy { model } => (
                RUNTIME_AGY.to_string(),
                model
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("default")
                    .to_string(),
            ),
        }
    }

    /// Returns the configured model string, if any.
    pub fn model_label(&self) -> Option<&str> {
        match self {
            Self::Native { model_id, .. } if !model_id.trim().is_empty() => Some(model_id.as_str()),
            Self::ClaudeCode { model } | Self::Pi { model } | Self::Agy { model } => {
                model.as_deref().filter(|s| !s.trim().is_empty())
            }
            _ => None,
        }
    }

    /// Concise display label for headers, badges, and logs.
    pub fn display_label(&self) -> String {
        match self {
            Self::Native {
                provider_id,
                model_id,
            } => match (provider_id.trim().is_empty(), model_id.trim().is_empty()) {
                (false, false) => format!("{provider_id} / {model_id}"),
                (true, false) => model_id.clone(),
                (false, true) => provider_id.clone(),
                (true, true) => "Native".to_string(),
            },
            Self::ClaudeCode { model } => match model.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(m) => format!("Claude Code · {m}"),
                None => "Claude Code".to_string(),
            },
            Self::Pi { model } => match model.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(m) => format!("Pi · {m}"),
                None => "Pi".to_string(),
            },
            Self::Agy { model } => match model.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(m) => format!("Antigravity · {m}"),
                None => "Antigravity".to_string(),
            },
        }
    }

    /// Resolves a persisted target JSON string, falling back to `Native { provider_id, model_id }`.
    pub fn from_json_or_legacy(
        target_json: Option<&str>,
        provider_id: &str,
        model_id: &str,
    ) -> Self {
        if let Some(raw) = target_json {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                if let Ok(parsed) = serde_json::from_str::<Self>(trimmed) {
                    return parsed;
                }
            }
        }
        Self::Native {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
        }
    }
}

/// Configuration for a single external CLI agent runtime (e.g. Claude Code or Pi).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalAgentConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub binary_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_thinking_level: Option<ThinkingLevel>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
    /// Claude Code only: how long a CLI that is idle with background tasks still running is kept
    /// alive before it is stopped. `None` means [`DEFAULT_BACKGROUND_TASK_TIMEOUT_SECS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_task_timeout_secs: Option<u64>,
}

/// Fallback model IDs when `agy models` is unavailable (e.g. before sign-in).
pub const AGY_STANDARD_MODELS: &[&str] = &[
    "gemini-4-neon-high",
    "gemini-4-neon-medium",
    "gemini-4-neon-low",
    "gemini-helium-high",
    "gemini-helium-medium",
    "gemini-4-carbon-high",
    "gemini-4-carbon-medium",
    "gemini-4-hydrogen-high",
    "gemini-4-hydrogen-medium",
];

/// Default for [`ExternalAgentConfig::background_task_timeout_secs`]: 2 hours.
pub const DEFAULT_BACKGROUND_TASK_TIMEOUT_SECS: u64 = 2 * 60 * 60;

impl ExternalAgentConfig {
    pub fn background_task_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.background_task_timeout_secs
                .unwrap_or(DEFAULT_BACKGROUND_TASK_TIMEOUT_SECS),
        )
    }

    pub fn default_claude_code() -> Self {
        Self {
            enabled: false,
            binary_path: "claude".to_string(),
            default_model: Some("sonnet".to_string()),
            default_thinking_level: None,
            models: vec![
                "sonnet".to_string(),
                "opus".to_string(),
                "haiku".to_string(),
            ],
            extra_args: Vec::new(),
            background_task_timeout_secs: None,
        }
    }

    pub fn default_pi() -> Self {
        Self {
            enabled: false,
            binary_path: "pi".to_string(),
            default_model: None,
            default_thinking_level: None,
            models: Vec::new(),
            extra_args: Vec::new(),
            background_task_timeout_secs: None,
        }
    }

    pub fn default_agy() -> Self {
        Self {
            enabled: false,
            binary_path: "agy".to_string(),
            default_model: None,
            default_thinking_level: None,
            models: Vec::new(),
            extra_args: Vec::new(),
            background_task_timeout_secs: None,
        }
    }

    /// Returns the user's curated candidate models when non-empty; otherwise falls back to
    /// `discovered`. Always includes `active_model` (if non-empty and not `"default"`) so an
    /// active session/bot's model remains visible even if outside the curated list.
    pub fn curated_or_discovered_models(
        &self,
        discovered: &[String],
        active_model: Option<&str>,
    ) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();

        for m in &self.models {
            let trimmed = m.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                out.push(trimmed.to_string());
            }
        }

        if out.is_empty() {
            for m in discovered {
                let trimmed = m.trim();
                if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                    out.push(trimmed.to_string());
                }
            }
        }

        if let Some(active) = active_model.map(str::trim)
            && !active.is_empty()
            && !active.eq_ignore_ascii_case("default")
            && seen.insert(active.to_string())
        {
            out.push(active.to_string());
        }

        out
    }

    /// Case-insensitive substring filter over deduplicated model names.
    pub fn filter_discovered_models(discovered: &[String], query: &str) -> Vec<String> {
        let needle = query.trim().to_ascii_lowercase();
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for m in discovered {
            let trimmed = m.trim();
            if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
                continue;
            }
            if needle.is_empty() || trimmed.to_ascii_lowercase().contains(&needle) {
                out.push(trimmed.to_string());
            }
        }
        out
    }

    /// Toggles `model` in the curated `models` list (preserving order on insert).
    pub fn toggle_candidate_model(&mut self, model: &str) {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(pos) = self.models.iter().position(|m| m.trim() == trimmed) {
            self.models.remove(pos);
        } else {
            self.models.push(trimmed.to_string());
        }
    }
}

impl Default for ExternalAgentConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            binary_path: String::new(),
            default_model: None,
            default_thinking_level: None,
            models: Vec::new(),
            extra_args: Vec::new(),
            background_task_timeout_secs: None,
        }
    }
}

/// Grouped settings for all external agent runtimes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalAgentsConfig {
    #[serde(default = "ExternalAgentConfig::default_claude_code")]
    pub claude_code: ExternalAgentConfig,
    #[serde(default = "ExternalAgentConfig::default_pi")]
    pub pi: ExternalAgentConfig,
    #[serde(default = "ExternalAgentConfig::default_agy")]
    pub agy: ExternalAgentConfig,
}

impl Default for ExternalAgentsConfig {
    fn default() -> Self {
        Self {
            claude_code: ExternalAgentConfig::default_claude_code(),
            pi: ExternalAgentConfig::default_pi(),
            agy: ExternalAgentConfig::default_agy(),
        }
    }
}

/// Optional utility model override used for generating session and space titles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TitleModelConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
}

impl TitleModelConfig {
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

/// Controls how Horsie gates tool execution before running a tool call.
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

impl Usage {
    /// Returns `true` when all token counters are zero (e.g. an empty placeholder SSE usage chunk).
    pub fn is_empty(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.cache_read_tokens.unwrap_or(0) == 0
            && self.cache_write_tokens.unwrap_or(0) == 0
    }

    /// Merge a later streaming `Usage` update into `self` without clobbering non-zero
    /// values with zeros from partial SSE chunks.
    pub fn merge(&mut self, other: Usage) {
        if other.input_tokens > 0 {
            self.input_tokens = other.input_tokens;
        }
        if other.output_tokens > 0 {
            self.output_tokens = other.output_tokens;
        }
        if let Some(cr) = other.cache_read_tokens.filter(|&v| v > 0) {
            self.cache_read_tokens = Some(cr);
        }
        if let Some(cw) = other.cache_write_tokens.filter(|&v| v > 0) {
            self.cache_write_tokens = Some(cw);
        }
    }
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

/// Message originated directly from an attended human user request (HTTP/UI).
pub const MESSAGE_ORIGIN_HUMAN: &str = "human";

/// Message was delegated to a coding session by a Space Maintainer bot.
pub const MESSAGE_ORIGIN_BOT_DELEGATED: &str = "bot_delegated";

/// Message was injected by the server for a Bot Inbox wake-up, digest, or scheduled task.
pub const MESSAGE_ORIGIN_SYSTEM_INBOX: &str = "system_inbox";

/// Message is a synthetic history-compaction summary generated by session compaction.
pub const MESSAGE_ORIGIN_COMPACTION: &str = "compaction";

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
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
            origin: None,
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

/// Id of the root space: the space of the built-in Horsie root bot, which runs the whole server.
///
/// The root space is a full space: it has a workspace folder, space memory, an issues board,
/// coding sessions and a bot inbox like any other space, and the Horsie root bot is its maintainer.
/// What sets it apart:
/// - it always exists: it is created at startup and cannot be renamed or deleted;
/// - its maintainer (the Horsie root bot) also gets the server-wide `ti_*` tools, which no other bot has;
/// - it is listed first and flagged with [`SpaceMeta::is_root`], and does not count as a
///   "user space" (for example, deleting the last user space is still refused).
pub const ROOT_SPACE_ID: &str = "__horsie_root__";

/// Legacy root space identifier from pre-rebrand Ti Agent databases.
pub const LEGACY_ROOT_SPACE_ID: &str = "__ti_root__";

/// Display name of the root space, used in issue references (`#Horsie/N`).
pub const ROOT_SPACE_NAME: &str = "Horsie";

/// Legacy root space display name from pre-rebrand Ti Agent databases.
pub const LEGACY_ROOT_SPACE_NAME: &str = "Ti";

/// Returns `true` if `space_id` is either the canonical root space ID (`__horsie_root__`)
/// or the legacy pre-rebrand root space ID (`__ti_root__`).
pub fn is_root_space_id(space_id: &str) -> bool {
    space_id == ROOT_SPACE_ID || space_id == LEGACY_ROOT_SPACE_ID
}

/// Returns [`ROOT_SPACE_ID`] if `space_id` is either [`ROOT_SPACE_ID`] or [`LEGACY_ROOT_SPACE_ID`],
/// otherwise returns `space_id` unchanged.
pub fn canonical_space_id(space_id: &str) -> &str {
    if is_root_space_id(space_id) {
        ROOT_SPACE_ID
    } else {
        space_id
    }
}

/// The built-in Horsie bot: the maintainer of the root space ([`ROOT_SPACE_ID`]).
pub const BUILTIN_HORSIE_BOT_ID: &str = "horsie-root-bot";
/// Session ID of the built-in Horsie bot.
pub const BUILTIN_HORSIE_SESSION_ID: &str = "bot-horsie-root-bot";
/// Legacy pre-rebrand root bot ID (`ti-root-bot`).
pub const LEGACY_TI_BOT_ID: &str = "ti-root-bot";
/// Legacy pre-rebrand root bot session ID (`bot-ti-root-bot`).
pub const LEGACY_TI_SESSION_ID: &str = "bot-ti-root-bot";
/// Backwards-compatible alias for [`BUILTIN_HORSIE_BOT_ID`].
pub const BUILTIN_TI_BOT_ID: &str = BUILTIN_HORSIE_BOT_ID;
/// Backwards-compatible alias for [`BUILTIN_HORSIE_SESSION_ID`].
pub const BUILTIN_TI_SESSION_ID: &str = BUILTIN_HORSIE_SESSION_ID;

/// Returns `true` if `bot_id` is either [`BUILTIN_HORSIE_BOT_ID`] or [`LEGACY_TI_BOT_ID`].
pub fn is_builtin_root_bot_id(bot_id: &str) -> bool {
    bot_id == BUILTIN_HORSIE_BOT_ID || bot_id == LEGACY_TI_BOT_ID
}

/// Returns `true` if `session_id` is either [`BUILTIN_HORSIE_SESSION_ID`] or
/// [`LEGACY_TI_SESSION_ID`].
pub fn is_builtin_root_session_id(session_id: &str) -> bool {
    session_id == BUILTIN_HORSIE_SESSION_ID || session_id == LEGACY_TI_SESSION_ID
}

/// Returns [`BUILTIN_HORSIE_SESSION_ID`] if `session_id` is either [`BUILTIN_HORSIE_SESSION_ID`]
/// or [`LEGACY_TI_SESSION_ID`], otherwise returns `session_id` unchanged.
pub fn canonical_session_id(session_id: &str) -> &str {
    if is_builtin_root_session_id(session_id) {
        BUILTIN_HORSIE_SESSION_ID
    } else {
        session_id
    }
}

/// Top-level role of a parent session that spawned a subagent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParentSessionRole {
    /// The built-in Horsie root bot (`BUILTIN_HORSIE_SESSION_ID` / `LEGACY_TI_SESSION_ID`).
    BuiltinRootBot { bot_id: String },
    /// A non-root space's designated maintainer bot (DB-backed).
    SpaceMaintainer { space_id: String, bot_id: String },
    /// A legacy or extra non-maintainer bot (including extra bots in `ROOT_SPACE_ID`).
    LegacyBot { space_id: String, bot_id: String },
    /// A regular coding session in `space_id`.
    CodingSession { space_id: String },
}

/// Exact DB-backed role of a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRole {
    /// The built-in Horsie root bot (maintainer of `ROOT_SPACE_ID`).
    BuiltinRootBot { bot_id: String },
    /// A non-root space's designated maintainer bot (DB-backed).
    SpaceMaintainer { space_id: String, bot_id: String },
    /// A legacy or extra non-maintainer bot (including extra bots in `ROOT_SPACE_ID`).
    LegacyBot { space_id: String, bot_id: String },
    /// A regular top-level coding session in `space_id`.
    CodingSession { space_id: String },
    /// A subagent session spawned by `parent_session_id`, carrying the resolved top-level
    /// ancestor role `parent_role`.
    Subagent {
        parent_session_id: SessionId,
        parent_role: ParentSessionRole,
    },
}

/// Exhaustive authorization scope derived from [`SessionIdentity`].
///
/// Tools, hooks, and routes match exhaustively on `CallerScope` rather than inspecting
/// session ID prefixes or raw `is_bot` / `space_id` fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallerScope {
    /// The built-in Horsie root bot ONLY (never extra bots in `ROOT_SPACE_ID`, never subagents).
    RootAdmin { bot_id: String },
    /// A non-root space's designated maintainer bot (never subagents).
    SpaceMaintainer { space_id: String, bot_id: String },
    /// A coding session (or subagent of a coding session / maintainer / root bot) scoped to
    /// `space_id`. Subagents of a `LegacyBot` NEVER map here.
    SpaceCoding { space_id: String },
    /// A legacy non-maintainer bot (or a subagent spawned by one): strictly isolated to its own
    /// `bot:<bot_id>` profile, with no space tools, no root-admin privileges, and no space-scoped
    /// issues/pages/inbox/secrets access.
    LegacyBotOnly { space_id: String, bot_id: String },
}

/// Owner of the plugin profile (skills, agents, hooks, `.mcp.json`) a session loads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginProfileOwner {
    /// `bot:<bot_id>` profile.
    Bot { bot_id: String },
    /// `space:<space_id>` profile.
    Space { space_id: String },
}

/// Single DB-backed session identity resolved from `SessionStore`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionIdentity {
    /// Canonical session ID (`LEGACY_TI_SESSION_ID` is canonicalized to
    /// [`BUILTIN_HORSIE_SESSION_ID`]).
    pub session_id: SessionId,
    /// Canonical space ID (`LEGACY_ROOT_SPACE_ID` is canonicalized to [`ROOT_SPACE_ID`]).
    pub space_id: String,
    /// Exact resolved role of this session.
    pub role: SessionRole,
}

impl SessionIdentity {
    /// Exhaustively maps this session's role to its authorization [`CallerScope`].
    pub fn caller_scope(&self) -> CallerScope {
        match &self.role {
            SessionRole::BuiltinRootBot { bot_id } => CallerScope::RootAdmin {
                bot_id: bot_id.clone(),
            },
            SessionRole::SpaceMaintainer { space_id, bot_id } => CallerScope::SpaceMaintainer {
                space_id: space_id.clone(),
                bot_id: bot_id.clone(),
            },
            SessionRole::LegacyBot { space_id, bot_id } => CallerScope::LegacyBotOnly {
                space_id: space_id.clone(),
                bot_id: bot_id.clone(),
            },
            SessionRole::CodingSession { space_id } => CallerScope::SpaceCoding {
                space_id: space_id.clone(),
            },
            SessionRole::Subagent { parent_role, .. } => match parent_role {
                ParentSessionRole::BuiltinRootBot { .. } => CallerScope::SpaceCoding {
                    space_id: ROOT_SPACE_ID.to_string(),
                },
                ParentSessionRole::SpaceMaintainer { space_id, .. }
                | ParentSessionRole::CodingSession { space_id } => CallerScope::SpaceCoding {
                    space_id: space_id.clone(),
                },
                ParentSessionRole::LegacyBot { space_id, bot_id } => CallerScope::LegacyBotOnly {
                    space_id: space_id.clone(),
                    bot_id: bot_id.clone(),
                },
            },
        }
    }

    /// Plugin profile owner with strict bot vs. space isolation: bot backing sessions and
    /// subagents of any bot load `bot:<bot_id>`; coding sessions and their subagents load
    /// `space:<space_id>`. A legacy-bot subagent NEVER resolves to its row's (root) space.
    pub fn plugin_profile_owner(&self) -> PluginProfileOwner {
        match &self.role {
            SessionRole::BuiltinRootBot { bot_id }
            | SessionRole::SpaceMaintainer { bot_id, .. }
            | SessionRole::LegacyBot { bot_id, .. }
            | SessionRole::Subagent {
                parent_role:
                    ParentSessionRole::BuiltinRootBot { bot_id }
                    | ParentSessionRole::SpaceMaintainer { bot_id, .. }
                    | ParentSessionRole::LegacyBot { bot_id, .. },
                ..
            } => PluginProfileOwner::Bot {
                bot_id: bot_id.clone(),
            },
            SessionRole::CodingSession { space_id }
            | SessionRole::Subagent {
                parent_role: ParentSessionRole::CodingSession { space_id },
                ..
            } => PluginProfileOwner::Space {
                space_id: space_id.clone(),
            },
        }
    }

    /// True ONLY for the built-in Horsie root bot (never extra bots in `ROOT_SPACE_ID`,
    /// never subagents).
    pub fn is_root_admin(&self) -> bool {
        matches!(self.role, SessionRole::BuiltinRootBot { .. })
    }

    /// True for any space maintainer bot, including the built-in Horsie root bot (which
    /// maintains `ROOT_SPACE_ID`). False for legacy/extra bots, coding sessions, and subagents.
    pub fn is_maintainer(&self) -> bool {
        matches!(
            self.role,
            SessionRole::BuiltinRootBot { .. } | SessionRole::SpaceMaintainer { .. }
        )
    }

    /// True for ANY bot's backing session (built-in root bot, space maintainer, or legacy bot).
    /// False for coding sessions and subagents.
    pub fn is_any_bot(&self) -> bool {
        matches!(
            self.role,
            SessionRole::BuiltinRootBot { .. }
                | SessionRole::SpaceMaintainer { .. }
                | SessionRole::LegacyBot { .. }
        )
    }

    /// True if this session is a subagent (`parent_session_id.is_some()`).
    pub fn is_subagent(&self) -> bool {
        matches!(self.role, SessionRole::Subagent { .. })
    }

    /// Returns the bot ID if this session IS a bot's backing session.
    pub fn bot_id(&self) -> Option<&str> {
        match &self.role {
            SessionRole::BuiltinRootBot { bot_id }
            | SessionRole::SpaceMaintainer { bot_id, .. }
            | SessionRole::LegacyBot { bot_id, .. } => Some(bot_id.as_str()),
            SessionRole::CodingSession { .. } | SessionRole::Subagent { .. } => None,
        }
    }
}

/// Maximum length (in Unicode characters) of a single space tag.
pub const MAX_SPACE_TAG_CHARS: usize = 32;

/// Maximum number of tags allowed on a single space.
pub const MAX_SPACE_TAGS: usize = 20;

/// Normalize and validate a list of user-defined space tags.
///
/// Each tag is trimmed, checked for control characters and emptiness, lowercased,
/// collapsed across internal whitespace runs, length-capped (`<= 32` chars), and
/// deduplicated case-insensitively while preserving first-seen order. The total
/// count of unique tags is capped at [`MAX_SPACE_TAGS`] (`<= 20`).
pub fn normalize_space_tags(tags: &[String]) -> std::result::Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(tags.len().min(MAX_SPACE_TAGS));
    for raw in tags {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("Space tag cannot be empty".to_string());
        }
        if trimmed.chars().any(char::is_control) {
            return Err(format!(
                "Space tag '{trimmed}' contains invalid control characters"
            ));
        }
        let normalized = trimmed
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        if normalized.chars().count() > MAX_SPACE_TAG_CHARS {
            return Err(format!(
                "Space tag '{normalized}' exceeds maximum length of {MAX_SPACE_TAG_CHARS} characters"
            ));
        }
        if !out.contains(&normalized) {
            if out.len() >= MAX_SPACE_TAGS {
                return Err(format!(
                    "A space can have at most {MAX_SPACE_TAGS} tags"
                ));
            }
            out.push(normalized);
        }
    }
    Ok(out)
}

/// Space index row persisted in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceMeta {
    pub id: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_target: Option<AgentTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_thinking_level: Option<ThinkingLevel>,
    /// Optional per-space grant for the `computer_control` tool (off by default).
    #[serde(default)]
    pub computer_control_enabled: bool,
    /// Optional case-insensitive app name substrings restricting `computer_control` (empty = all apps).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub computer_control_allowed_apps: Vec<String>,
    /// Optional user-defined tags for grouping and filtering spaces.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// `<data_dir>/workspaces/<id>`: the cwd of every session and bot in the space. Derived, never stored.
    pub workspace_dir: PathBuf,
}

impl SpaceMeta {
    /// True for the root space (see [`ROOT_SPACE_ID`] and [`LEGACY_ROOT_SPACE_ID`]).
    pub fn is_root(&self) -> bool {
        is_root_space_id(&self.id)
    }
}

/// Session index row persisted in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: SessionId,
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<ToolCallId>,
    pub title: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub provider_id: String,
    pub model_id: String,
    #[serde(default)]
    pub target: AgentTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_session_id: Option<String>,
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
    /// Append-only compaction boundary recorded without truncating earlier JSONL lines.
    /// UI transcript loading keeps all earlier `Message` entries intact, while LLM context
    /// loading starts from the latest `Compaction` boundary (summary + `keep_recent` messages
    /// immediately preceding the boundary + all messages appended after it).
    Compaction {
        #[serde(default)]
        id: String,
        created_at: DateTime<Utc>,
        #[serde(default)]
        summary: String,
        #[serde(default)]
        compacted_count: usize,
        #[serde(default)]
        keep_recent: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cutoff_message_id: Option<String>,
    },
}

fn default_working_hours_start() -> String {
    "09:00".to_string()
}

fn default_working_hours_end() -> String {
    "18:00".to_string()
}

fn default_working_days() -> Vec<u8> {
    vec![1, 2, 3, 4, 5, 6, 7]
}

/// Opt-in recurring local working-hours schedule that keeps a bot active during
/// the configured window and automatically pauses it outside working hours.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotWorkingHours {
    /// Strictly opt-in (defaults to `false`).
    #[serde(default)]
    pub enabled: bool,
    /// Local 24-hour start time (`"HH:MM"`, e.g. `"09:00"`). Inclusive boundary.
    #[serde(default = "default_working_hours_start")]
    pub start_at: String,
    /// Local 24-hour end time (`"HH:MM"`, e.g. `"18:00"`). Exclusive boundary.
    #[serde(default = "default_working_hours_end")]
    pub end_at: String,
    /// Days of week `1..=7` (`1 = Mon .. 7 = Sun`) when the working window starts.
    #[serde(default = "default_working_days")]
    pub days: Vec<u8>,
}

impl Default for BotWorkingHours {
    fn default() -> Self {
        Self {
            enabled: false,
            start_at: default_working_hours_start(),
            end_at: default_working_hours_end(),
            days: default_working_days(),
        }
    }
}

/// Parses a 24-hour `"HH:MM"` local time string (`00:00..=23:59`) into minute-of-day (`0..=1439`).
pub fn parse_hhmm(raw: &str) -> std::result::Result<u16, String> {
    let trimmed = raw.trim();
    let Some((h_str, m_str)) = trimmed.split_once(':') else {
        return Err(format!(
            "Invalid time \"{trimmed}\": expected 24-hour HH:MM (e.g. 09:00)."
        ));
    };
    if h_str.len() != 2
        || m_str.len() != 2
        || !h_str.bytes().all(|b| b.is_ascii_digit())
        || !m_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(format!(
            "Invalid time \"{trimmed}\": expected 24-hour HH:MM (e.g. 09:00)."
        ));
    }
    let hours: u16 = h_str
        .parse()
        .map_err(|_| format!("Invalid hour in \"{trimmed}\"."))?;
    let minutes: u16 = m_str
        .parse()
        .map_err(|_| format!("Invalid minute in \"{trimmed}\"."))?;
    if hours > 23 || minutes > 59 {
        return Err(format!(
            "Invalid time \"{trimmed}\": hours must be 00–23 and minutes 00–59."
        ));
    }
    Ok(hours * 60 + minutes)
}

impl BotWorkingHours {
    /// Returns a normalized copy with trimmed time strings and sorted, deduplicated days (`1..=7`).
    pub fn normalized(&self) -> Self {
        let mut days: Vec<u8> = self
            .days
            .iter()
            .copied()
            .filter(|d| (1..=7).contains(d))
            .collect();
        days.sort_unstable();
        days.dedup();
        Self {
            enabled: self.enabled,
            start_at: self.start_at.trim().to_string(),
            end_at: self.end_at.trim().to_string(),
            days,
        }
    }

    /// Validates `start_at`, `end_at`, non-equal window bounds, and `days`.
    pub fn validate(&self) -> std::result::Result<(), String> {
        let start_min =
            parse_hhmm(&self.start_at).map_err(|e| format!("Invalid Start time — {e}"))?;
        let end_min = parse_hhmm(&self.end_at).map_err(|e| format!("Invalid End time — {e}"))?;
        if start_min == end_min {
            return Err("Start time and End time cannot be the same.".to_string());
        }
        if self.days.is_empty() {
            return Err("Select at least one day of the week.".to_string());
        }
        if self.days.iter().any(|d| !(1..=7).contains(d)) {
            return Err("Days must be between 1 (Mon) and 7 (Sun).".to_string());
        }
        Ok(())
    }

    /// Short human-readable summary of selected days (e.g. `"Daily"`, `"Weekdays"`, `"Mon, Wed, Fri"`).
    pub fn days_summary(&self) -> String {
        let norm = self.normalized();
        match norm.days.as_slice() {
            [1, 2, 3, 4, 5, 6, 7] => "Daily".to_string(),
            [1, 2, 3, 4, 5] => "Weekdays".to_string(),
            [6, 7] => "Weekends".to_string(),
            [] => "No days".to_string(),
            days => days
                .iter()
                .map(|d| match d {
                    1 => "Mon",
                    2 => "Tue",
                    3 => "Wed",
                    4 => "Thu",
                    5 => "Fri",
                    6 => "Sat",
                    7 => "Sun",
                    _ => "?",
                })
                .collect::<Vec<_>>()
                .join(", "),
        }
    }
}

/// Pure deterministic check of whether `(weekday, minute_of_day)` falls inside `schedule`'s
/// local working-hours window.
///
/// - `weekday`: `1..=7` (`1 = Mon .. 7 = Sun`)
/// - `minute_of_day`: `0..=1439`
/// - `start_at` is **inclusive**, `end_at` is **exclusive**.
/// - For overnight working shifts (`start_at > end_at`, e.g. `22:00 -> 06:00`), early-morning
///   minutes (`00:00..end_at`) belong to the **previous** weekday's shift.
pub fn is_in_working_hours_at(schedule: &BotWorkingHours, weekday: u8, minute_of_day: u16) -> bool {
    if !schedule.enabled || !(1..=7).contains(&weekday) || minute_of_day >= 24 * 60 {
        return false;
    }
    if schedule.validate().is_err() {
        return false;
    }
    let Ok(start_min) = parse_hhmm(&schedule.start_at) else {
        return false;
    };
    let Ok(end_min) = parse_hhmm(&schedule.end_at) else {
        return false;
    };

    if start_min < end_min {
        // Same-day working hours (e.g. 09:00 -> 18:00)
        schedule.days.contains(&weekday)
            && minute_of_day >= start_min
            && minute_of_day < end_min
    } else {
        // Overnight working shift (e.g. 22:00 -> 06:00)
        let prev_day = if weekday == 1 { 7 } else { weekday - 1 };
        let evening_part = minute_of_day >= start_min && schedule.days.contains(&weekday);
        let morning_part = minute_of_day < end_min && schedule.days.contains(&prev_day);
        evening_part || morning_part
    }
}

/// Checks whether `local_dt` falls inside `schedule`'s configured local working hours.
pub fn is_in_working_hours(schedule: &BotWorkingHours, local_dt: DateTime<Local>) -> bool {
    let weekday = local_dt.weekday().number_from_monday() as u8;
    let minute_of_day = (local_dt.hour() * 60 + local_dt.minute()) as u16;
    is_in_working_hours_at(schedule, weekday, minute_of_day)
}

/// Automatic pause/resume transition decision emitted by [`evaluate_working_hours_transition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkingHoursTransition {
    NoChange,
    Pause,
    Resume,
}

/// Evaluates whether a bot should automatically pause or resume on a periodic tick
/// according to its working hours, respecting manual user overrides mid-window.
///
/// - When `schedule.enabled` is `false`, clears `last_in_working_hours` and returns `NoChange`.
/// - On first evaluation (`*last_in_working_hours == None`, e.g. app startup or after saving):
///   if currently **outside** working hours and not paused, returns `Pause`.
/// - On boundary crossing `true -> false` (leaving working hours): if not paused, returns `Pause`.
/// - On boundary crossing `false -> true` (entering working hours): if paused, returns `Resume`.
/// - While staying on the same side of the boundary (`true -> true` or `false -> false`),
///   returns `NoChange` so manual `Pause`/`Resume` clicks are never immediately reverted.
pub fn evaluate_working_hours_transition(
    schedule: &BotWorkingHours,
    is_paused: bool,
    in_working_hours: bool,
    last_in_working_hours: &mut Option<bool>,
) -> WorkingHoursTransition {
    if !schedule.enabled {
        *last_in_working_hours = None;
        return WorkingHoursTransition::NoChange;
    }

    let prev = *last_in_working_hours;
    *last_in_working_hours = Some(in_working_hours);

    match (prev, in_working_hours) {
        (None, false) if !is_paused => WorkingHoursTransition::Pause,
        (Some(true), false) if !is_paused => WorkingHoursTransition::Pause,
        (Some(false), true) if is_paused => WorkingHoursTransition::Resume,
        _ => WorkingHoursTransition::NoChange,
    }
}

/// Persistent background bot persisted in SQLite with its own local folder (`agent.md`, `memory/index.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotMeta {
    pub id: String,
    pub space_id: String,
    pub session_id: SessionId,
    pub name: String,
    pub icon: String,
    /// `None` follows the space default, then the global default, resolved at each run.
    #[serde(default)]
    pub target: Option<AgentTarget>,
    pub thinking_level: ThinkingLevel,
    pub bot_dir: PathBuf,
    pub auto_compact_threshold: usize,
    pub paused: bool,
    #[serde(default)]
    pub working_hours: BotWorkingHours,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Content hash (first 16 hex chars of SHA-256) of the bot's custom avatar image, if set.
    #[serde(default)]
    pub avatar_version: Option<String>,
}

impl BotMeta {
    /// Returns the cache-busted HTTP path for this bot's custom avatar when one is set.
    pub fn avatar_url(&self) -> Option<String> {
        let version = self
            .avatar_version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())?;
        Some(format!("/api/v1/bots/{}/avatar?v={version}", self.id))
    }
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

    /// Strict parse of `todo` / `in_progress` / `review` / `done` (also `in-progress`,
    /// `inprogress`), case-insensitive.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "todo" => Some(Self::Todo),
            "in_progress" | "in-progress" | "inprogress" => Some(Self::InProgress),
            "review" => Some(Self::Review),
            "done" => Some(Self::Done),
            _ => None,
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
    /// Labels attached to the issue, sorted by name (case-insensitive).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<IssueLabel>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl IssueMeta {
    /// Whether the issue carries a label named `name` (case-insensitive).
    pub fn has_label(&self, name: &str) -> bool {
        let name = name.trim();
        self.labels.iter().any(|l| l.name.eq_ignore_ascii_case(name))
    }

    pub fn label_names(&self) -> Vec<String> {
        self.labels.iter().map(|l| l.name.clone()).collect()
    }
}

/// A label that can be attached to issues. Labels belong to a space and their names are
/// unique within it, compared case-insensitively.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueLabel {
    pub id: String,
    pub space_id: String,
    pub name: String,
    /// `#rrggbb`.
    pub color: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub created_at: DateTime<Utc>,
}

/// Longest accepted label name, in characters.
pub const MAX_ISSUE_LABEL_NAME_CHARS: usize = 50;

/// Palette for automatically assigned label colors.
const ISSUE_LABEL_PALETTE: [&str; 12] = [
    "#d73a4a", "#e99695", "#f9a03f", "#e4c441", "#7bc96f", "#2da44e", "#1abc9c", "#0e8a96",
    "#1d76db", "#5b6ee1", "#8250df", "#c25ab8",
];

/// Trims a label name and collapses inner whitespace. Rejects empty names, names longer than
/// [`MAX_ISSUE_LABEL_NAME_CHARS`], and names containing a comma (filters take comma-separated
/// label lists).
pub fn normalize_issue_label_name(raw: &str) -> std::result::Result<String, String> {
    let name = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return Err("label name cannot be empty".to_string());
    }
    if name.contains(',') {
        return Err(format!("label name '{name}' cannot contain a comma"));
    }
    if name.chars().count() > MAX_ISSUE_LABEL_NAME_CHARS {
        return Err(format!(
            "label name '{name}' is longer than {MAX_ISSUE_LABEL_NAME_CHARS} characters"
        ));
    }
    Ok(name)
}

/// Normalizes a label color to lowercase `#rrggbb`. Accepts `rrggbb`, `#rrggbb` and `#rgb`.
pub fn normalize_issue_label_color(raw: &str) -> Option<String> {
    let hex = raw.trim().trim_start_matches('#');
    if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let full: String = match hex.len() {
        6 => hex.to_string(),
        3 => hex.chars().flat_map(|c| [c, c]).collect(),
        _ => return None,
    };
    Some(format!("#{}", full.to_ascii_lowercase()))
}

/// Color for a label created without one: picked from a fixed palette by an FNV-1a hash of
/// the lowercased name, so a name always gets the same color.
pub fn default_issue_label_color(name: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in name.trim().to_lowercase().bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    ISSUE_LABEL_PALETTE[(hash as usize) % ISSUE_LABEL_PALETTE.len()].to_string()
}

/// How an issue filter matches its label list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelMatch {
    /// The issue has at least one of the labels.
    #[default]
    Any,
    /// The issue has every label.
    All,
}

impl LabelMatch {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "any" | "or" => Some(Self::Any),
            "all" | "and" => Some(Self::All),
            _ => None,
        }
    }
}

/// Filter for issue lists. Empty fields don't filter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IssueFilter {
    /// Keep issues in any of these states.
    pub statuses: Vec<IssueStatus>,
    /// Label names, compared case-insensitively.
    pub labels: Vec<String>,
    pub label_match: LabelMatch,
    /// Case-insensitive substring of the title or description, or the issue number
    /// (`12` or `#12`).
    pub query: Option<String>,
}

impl IssueFilter {
    pub fn is_empty(&self) -> bool {
        self.statuses.is_empty()
            && self.labels.is_empty()
            && self.query.as_deref().is_none_or(|q| q.trim().is_empty())
    }

    pub fn matches(&self, issue: &IssueMeta) -> bool {
        if !self.statuses.is_empty() && !self.statuses.contains(&issue.status) {
            return false;
        }
        if !self.labels.is_empty() {
            let ok = match self.label_match {
                LabelMatch::Any => self.labels.iter().any(|l| issue.has_label(l)),
                LabelMatch::All => self.labels.iter().all(|l| issue.has_label(l)),
            };
            if !ok {
                return false;
            }
        }
        if let Some(q) = self.query.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
            if q.trim_start_matches('#').parse::<i64>().ok() == Some(issue.number) {
                return true;
            }
            let q = q.to_lowercase();
            return issue.title.to_lowercase().contains(&q)
                || issue.description.to_lowercase().contains(&q);
        }
        true
    }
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

/// Automatic or explicit link between a Kanban issue and a session (or specific message).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueSessionLink {
    pub id: String,
    pub issue_id: String,
    pub session_id: String,
    pub is_bot: bool,
    pub session_title: String,
    pub session_archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// Link source: `"title"`, `"message"`, or `"send_to_bot"`.
    pub source_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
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
    /// Event category, e.g. `"app_started" | "schedule_fired" | "session_created" | "session_finished" | "session_failed" | "session_interrupted" | "message"`.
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

/// Event types that always trigger an immediate wake-up (when un-muted and `severity > Low`),
/// regardless of `immediate_min_severity`:
/// - `session_finished`: Space Maintainers react right away when coding or review sessions finish.
/// - Communication events (`space_message`, `delegated_task`, `delegation_finished`,
///   `delegation_failed`, `escalation`, `maintainer_report`, `user_inbox_resolved`): peer
///   messages, delegations, escalations/reports, and user inbox resolutions are delivered
///   immediately rather than waiting for the periodic digest. This includes pull-only bots
///   (`digest_interval_secs == 0`); mute the event type to opt out.
///
/// `space_message_loop_blocked` is deliberately left out: every refused send enqueues a fresh,
/// un-deduplicated alert, so it waits for the digest (or its own severity threshold).
const IMMEDIATE_WAKE_EVENT_TYPES: &[&str] = &[
    "session_finished",
    "space_message",
    "delegated_task",
    "delegation_finished",
    "delegation_failed",
    "escalation",
    "maintainer_report",
    "user_inbox_resolved",
];

/// Per-bot self-configurable inbox notification & wake-up settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotInboxSettings {
    pub bot_id: String,
    /// Un-muted events with `severity >= immediate_min_severity` trigger an immediate wake-up.
    /// Un-muted `session_finished` and communication events (above `Low`) also wake immediately by
    /// default unless muted in `muted_event_types`. `Low` events never trigger a wake-up on their
    /// own (see [`Self::can_trigger_wakeup`]).
    pub immediate_min_severity: InboxSeverity,
    /// Periodic digest interval in seconds (`0` = pull-only / no automatic digest). Pull-only
    /// bots still wake for un-muted `session_finished` and communication events.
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
            muted_event_types: vec![
                "session_created".to_string(),
                "issue_reordered".to_string(),
            ],
            last_digest_at: None,
        }
    }

    pub fn is_event_muted(&self, event_type: &str) -> bool {
        self.muted_event_types
            .iter()
            .any(|m| m.eq_ignore_ascii_case(event_type))
    }

    /// Whether an event may cause a wake-up at all, immediate or digest. Muted and `Low` events
    /// never do; they only ride along in a digest something else triggered, or wait for the bot
    /// to read its inbox.
    pub fn can_trigger_wakeup(&self, event_type: &str, severity: InboxSeverity) -> bool {
        severity > InboxSeverity::Low && !self.is_event_muted(event_type)
    }

    /// Whether `event_type` is an immediate-delivery event class (`session_finished` or a
    /// communication event such as `space_message`, delegations, escalations, or user inbox
    /// resolutions).
    pub fn is_immediate_event_type(event_type: &str) -> bool {
        IMMEDIATE_WAKE_EVENT_TYPES
            .iter()
            .any(|t| t.eq_ignore_ascii_case(event_type))
    }

    /// Whether an event should trigger an immediate wake-up rather than waiting for the digest.
    ///
    /// Un-muted events with `severity >= immediate_min_severity` wake immediately, and un-muted
    /// `session_finished` and communication events (above `Low`) also wake immediately by default
    /// so Space Maintainers and the root bot react right away to finished sessions and peer/user
    /// communications.
    pub fn should_wake_immediately(&self, event_type: &str, severity: InboxSeverity) -> bool {
        self.can_trigger_wakeup(event_type, severity)
            && (severity >= self.immediate_min_severity
                || Self::is_immediate_event_type(event_type))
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
        assert!(settings.is_event_muted("issue_reordered"));
        assert!(!settings.can_trigger_wakeup("issue_updated", InboxSeverity::Low));
        assert!(settings.can_trigger_wakeup("issue_created", InboxSeverity::Info));
        assert!(!settings.is_event_muted("session_finished"));

        assert!(!settings.should_wake_immediately("session_created", InboxSeverity::Urgent));
        assert!(!settings.should_wake_immediately("issue_reordered", InboxSeverity::Urgent));
        assert!(!settings.should_wake_immediately("issue_created", InboxSeverity::Info));
        assert!(settings.should_wake_immediately("session_finished", InboxSeverity::Info));
        assert!(!settings.should_wake_immediately("session_finished", InboxSeverity::Low));
        assert!(settings.should_wake_immediately("session_failed", InboxSeverity::Urgent));
        assert!(settings.should_wake_immediately("app_started", InboxSeverity::Urgent));

        // All communication events (above Low) wake immediately even when immediate_min_severity is Urgent.
        for comm_event in [
            "space_message",
            "delegated_task",
            "delegation_finished",
            "delegation_failed",
            "escalation",
            "maintainer_report",
            "user_inbox_resolved",
        ] {
            assert!(
                settings.should_wake_immediately(comm_event, InboxSeverity::Info),
                "{comm_event} at Info should wake immediately"
            );
            assert!(
                settings.should_wake_immediately(comm_event, InboxSeverity::Warning),
                "{comm_event} at Warning should wake immediately"
            );
            assert!(
                settings.should_wake_immediately(comm_event, InboxSeverity::Urgent),
                "{comm_event} at Urgent should wake immediately"
            );
            assert!(
                !settings.should_wake_immediately(comm_event, InboxSeverity::Low),
                "{comm_event} at Low must not wake immediately"
            );
        }

        // Loop-guard alerts are not deduplicated, so they keep waiting for the digest.
        assert!(!settings.should_wake_immediately("space_message_loop_blocked", InboxSeverity::Warning));

        // Explicitly muting a communication event disables its immediate wake-up.
        let mut muted_comm = settings.clone();
        muted_comm
            .muted_event_types
            .push("space_message".to_string());
        assert!(!muted_comm.should_wake_immediately("space_message", InboxSeverity::Info));
        assert!(!muted_comm.should_wake_immediately("space_message", InboxSeverity::Urgent));

        // Explicitly muting session_finished disables its immediate wake-up.
        let mut muted_finished = settings.clone();
        muted_finished
            .muted_event_types
            .push("session_finished".to_string());
        assert!(!muted_finished.should_wake_immediately("session_finished", InboxSeverity::Info));
        assert!(!muted_finished.can_trigger_wakeup("session_finished", InboxSeverity::Urgent));

        // Low never wakes the bot, even with the immediate threshold lowered to Low.
        let mut eager = settings.clone();
        eager.immediate_min_severity = InboxSeverity::Low;
        assert!(!eager.should_wake_immediately("issue_updated", InboxSeverity::Low));
        assert!(eager.should_wake_immediately("issue_created", InboxSeverity::Info));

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

    #[test]
    fn bot_working_hours_validation() {
        let mut sched = BotWorkingHours::default();
        assert!(!sched.enabled);
        assert_eq!(sched.start_at, "09:00");
        assert_eq!(sched.end_at, "18:00");
        assert_eq!(sched.days, vec![1, 2, 3, 4, 5, 6, 7]);
        assert!(sched.validate().is_ok());

        // Bounds on HH:MM
        assert_eq!(parse_hhmm("00:00"), Ok(0));
        assert_eq!(parse_hhmm("23:59"), Ok(23 * 60 + 59));
        assert!(parse_hhmm("24:00").is_err());
        assert!(parse_hhmm("12:60").is_err());
        assert!(parse_hhmm("9:00").is_err());
        assert!(parse_hhmm("bad").is_err());

        // Equal times rejected
        sched.start_at = "09:00".to_string();
        sched.end_at = "09:00".to_string();
        assert!(sched.validate().is_err());

        // Empty days rejected
        sched.end_at = "18:00".to_string();
        sched.days.clear();
        assert!(sched.validate().is_err());

        // Out-of-range weekday rejected
        sched.days = vec![0, 8];
        assert!(sched.validate().is_err());
    }

    #[test]
    fn bot_working_hours_same_day_and_boundaries() {
        let sched = BotWorkingHours {
            enabled: true,
            start_at: "09:00".to_string(),
            end_at: "18:00".to_string(),
            days: vec![1, 3, 5], // Mon, Wed, Fri
        };

        // Monday (1): start_at inclusive, end_at exclusive
        assert!(!is_in_working_hours_at(&sched, 1, 8 * 60 + 59));
        assert!(is_in_working_hours_at(&sched, 1, 9 * 60));
        assert!(is_in_working_hours_at(&sched, 1, 12 * 60 + 30));
        assert!(is_in_working_hours_at(&sched, 1, 17 * 60 + 59));
        assert!(!is_in_working_hours_at(&sched, 1, 18 * 60));

        // Tuesday (2) not in days
        assert!(!is_in_working_hours_at(&sched, 2, 12 * 60));

        // Disabled schedule returns false
        let mut disabled = sched.clone();
        disabled.enabled = false;
        assert!(!is_in_working_hours_at(&disabled, 1, 12 * 60));
    }

    #[test]
    fn bot_working_hours_overnight_shift_and_weekday_rollover() {
        let sched = BotWorkingHours {
            enabled: true,
            start_at: "22:00".to_string(),
            end_at: "06:00".to_string(),
            days: vec![1, 7], // Monday night -> Tuesday morning, Sunday night -> Monday morning
        };

        // Monday 21:59 -> false, Monday 22:00 -> true, Monday 23:59 -> true
        assert!(!is_in_working_hours_at(&sched, 1, 21 * 60 + 59));
        assert!(is_in_working_hours_at(&sched, 1, 22 * 60));
        assert!(is_in_working_hours_at(&sched, 1, 23 * 60 + 59));

        // Tuesday 00:00..05:59 belongs to Monday's overnight working shift
        assert!(is_in_working_hours_at(&sched, 2, 0));
        assert!(is_in_working_hours_at(&sched, 2, 2 * 60));
        assert!(is_in_working_hours_at(&sched, 2, 5 * 60 + 59));
        // Tuesday 06:00 is exclusive -> false
        assert!(!is_in_working_hours_at(&sched, 2, 6 * 60));
        // Tuesday 22:00 is NOT in days -> false
        assert!(!is_in_working_hours_at(&sched, 2, 22 * 60));
        // Wednesday 02:00 belongs to Tuesday (not in days) -> false
        assert!(!is_in_working_hours_at(&sched, 3, 2 * 60));

        // Sunday (7) night -> Monday (1) morning rollover
        assert!(is_in_working_hours_at(&sched, 7, 22 * 60));
        assert!(is_in_working_hours_at(&sched, 1, 2 * 60));
        assert!(!is_in_working_hours_at(&sched, 1, 6 * 60));
    }

    #[test]
    fn working_hours_transition_state_machine_respects_manual_overrides() {
        let sched = BotWorkingHours {
            enabled: true,
            start_at: "09:00".to_string(),
            end_at: "18:00".to_string(),
            days: vec![1, 2, 3, 4, 5],
        };
        let mut last: Option<bool> = None;

        // 1. Startup outside working hours while bot is active -> auto-pause
        assert_eq!(
            evaluate_working_hours_transition(&sched, false, false, &mut last),
            WorkingHoursTransition::Pause
        );
        assert_eq!(last, Some(false));

        // 2. User manually clicks Resume while STILL outside working hours -> must NOT re-pause!
        assert_eq!(
            evaluate_working_hours_transition(&sched, false, false, &mut last),
            WorkingHoursTransition::NoChange
        );
        assert_eq!(last, Some(false));

        // 3. Working hours start (false -> true) while bot is already active -> NoChange
        assert_eq!(
            evaluate_working_hours_transition(&sched, false, true, &mut last),
            WorkingHoursTransition::NoChange
        );
        assert_eq!(last, Some(true));

        // 4. User manually clicks Pause during working hours -> must NOT auto-resume!
        assert_eq!(
            evaluate_working_hours_transition(&sched, true, true, &mut last),
            WorkingHoursTransition::NoChange
        );
        assert_eq!(last, Some(true));

        // 5. Working hours end (true -> false) while already paused -> NoChange
        assert_eq!(
            evaluate_working_hours_transition(&sched, true, false, &mut last),
            WorkingHoursTransition::NoChange
        );
        assert_eq!(last, Some(false));

        // 6. Next morning working hours start (false -> true) while paused -> auto-resume!
        assert_eq!(
            evaluate_working_hours_transition(&sched, true, true, &mut last),
            WorkingHoursTransition::Resume
        );
        assert_eq!(last, Some(true));

        // 7. Working hours end (true -> false) while active -> auto-pause!
        assert_eq!(
            evaluate_working_hours_transition(&sched, false, false, &mut last),
            WorkingHoursTransition::Pause
        );
        assert_eq!(last, Some(false));

        // 8. Disabling working hours clears tracked state and emits NoChange
        let mut disabled = sched.clone();
        disabled.enabled = false;
        assert_eq!(
            evaluate_working_hours_transition(&disabled, true, true, &mut last),
            WorkingHoursTransition::NoChange
        );
        assert_eq!(last, None);
    }

    #[test]
    fn usage_is_empty_and_merge_preserves_nonzero_fields() {
        let zero = Usage::default();
        assert!(zero.is_empty());

        let mut u = Usage {
            input_tokens: 42_000,
            output_tokens: 0,
            cache_read_tokens: Some(30_000),
            cache_write_tokens: None,
        };
        assert!(!u.is_empty());

        // Partial later chunk omits input_tokens and cache_read_tokens (sends 0 / None)
        u.merge(Usage {
            input_tokens: 0,
            output_tokens: 850,
            cache_read_tokens: None,
            cache_write_tokens: Some(1_200),
        });
        assert_eq!(u.input_tokens, 42_000);
        assert_eq!(u.output_tokens, 850);
        assert_eq!(u.cache_read_tokens, Some(30_000));
        assert_eq!(u.cache_write_tokens, Some(1_200));

        // Empty chunk does not clobber anything
        u.merge(Usage::default());
        assert_eq!(u.input_tokens, 42_000);
        assert_eq!(u.output_tokens, 850);
    }

    #[test]
    fn agent_target_serde_and_helpers_roundtrip() {
        let native = AgentTarget::native("vertex", "gemini-2.5-pro");
        let native_json = serde_json::to_value(&native).unwrap();
        assert_eq!(
            native_json,
            serde_json::json!({
                "type": "native",
                "provider_id": "vertex",
                "model_id": "gemini-2.5-pro"
            })
        );
        assert_eq!(
            serde_json::from_value::<AgentTarget>(native_json).unwrap(),
            native
        );
        assert_eq!(native.runtime_id(), RUNTIME_NATIVE);
        assert!(native.is_native());
        assert_eq!(
            native.native_provider_model(),
            Some(("vertex", "gemini-2.5-pro"))
        );
        assert_eq!(native.display_label(), "vertex / gemini-2.5-pro");

        let cc = AgentTarget::claude_code(Some("sonnet".to_string()));
        let cc_json = serde_json::to_value(&cc).unwrap();
        assert_eq!(
            cc_json,
            serde_json::json!({
                "type": "claude_code",
                "model": "sonnet"
            })
        );
        assert_eq!(serde_json::from_value::<AgentTarget>(cc_json).unwrap(), cc);
        assert_eq!(cc.runtime_id(), RUNTIME_CLAUDE_CODE);
        assert!(!cc.is_native());
        assert_eq!(cc.native_provider_model(), None);
        assert_eq!(cc.display_label(), "Claude Code · sonnet");
        assert_eq!(
            cc.legacy_provider_model(),
            ("claude_code".to_string(), "sonnet".to_string())
        );

        let pi = AgentTarget::pi(None);
        let pi_json = serde_json::to_value(&pi).unwrap();
        assert_eq!(pi_json, serde_json::json!({ "type": "pi" }));
        assert_eq!(serde_json::from_value::<AgentTarget>(pi_json).unwrap(), pi);
        assert_eq!(pi.runtime_id(), RUNTIME_PI);
        assert_eq!(pi.display_label(), "Pi");
        assert_eq!(
            pi.legacy_provider_model(),
            ("pi".to_string(), "default".to_string())
        );

        // Fallback from legacy columns when target_json is missing or invalid
        let fallback = AgentTarget::from_json_or_legacy(None, "anthropic", "claude-sonnet-4-5");
        assert_eq!(
            fallback,
            AgentTarget::native("anthropic", "claude-sonnet-4-5")
        );
    }

    #[test]
    fn external_agent_config_default_thinking_level_and_candidate_curation() {
        // Legacy JSON without default_thinking_level deserializes cleanly.
        let legacy: ExternalAgentConfig = serde_json::from_str(
            r#"{"enabled":true,"binary_path":"pi","default_model":"openai/gpt-5","models":["openai/gpt-5"]}"#,
        )
        .expect("deserialize legacy ExternalAgentConfig");
        assert_eq!(legacy.default_thinking_level, None);

        // Round-trip with default_thinking_level set.
        let mut cfg = ExternalAgentConfig::default_pi();
        cfg.enabled = true;
        cfg.default_model = Some("anthropic/claude-opus-4-6".to_string());
        cfg.default_thinking_level = Some(ThinkingLevel::High);
        cfg.toggle_candidate_model("anthropic/claude-opus-4-6");
        cfg.toggle_candidate_model("openai/gpt-5");
        let json = serde_json::to_string(&cfg).expect("serialize");
        let parsed: ExternalAgentConfig = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, cfg);
        assert_eq!(parsed.default_thinking_level, Some(ThinkingLevel::High));

        // Curated models take precedence over discovered models, while preserving active_model.
        let discovered = vec![
            "anthropic/claude-opus-4-6".to_string(),
            "anthropic/claude-sonnet-4-6".to_string(),
            "openai/gpt-5".to_string(),
            "google/gemini-2.5-pro".to_string(),
        ];
        assert_eq!(
            cfg.curated_or_discovered_models(&discovered, None),
            vec!["anthropic/claude-opus-4-6", "openai/gpt-5"]
        );
        assert_eq!(
            cfg.curated_or_discovered_models(&discovered, Some("google/gemini-2.5-pro")),
            vec![
                "anthropic/claude-opus-4-6",
                "openai/gpt-5",
                "google/gemini-2.5-pro"
            ]
        );

        // Toggling off both curated models falls back to discovered list.
        cfg.toggle_candidate_model("anthropic/claude-opus-4-6");
        cfg.toggle_candidate_model("openai/gpt-5");
        assert!(cfg.models.is_empty());
        assert_eq!(
            cfg.curated_or_discovered_models(&discovered, None),
            discovered
        );

        // Case-insensitive substring filter over discovered models.
        assert_eq!(
            ExternalAgentConfig::filter_discovered_models(&discovered, "OPUS"),
            vec!["anthropic/claude-opus-4-6"]
        );
        assert_eq!(
            ExternalAgentConfig::filter_discovered_models(&discovered, "claude"),
            vec!["anthropic/claude-opus-4-6", "anthropic/claude-sonnet-4-6"]
        );
    }

    #[test]
    fn agy_standard_models_use_expected_helium_ids() {
        assert!(AGY_STANDARD_MODELS.contains(&"gemini-helium-high"));
        assert!(AGY_STANDARD_MODELS.contains(&"gemini-helium-medium"));
        assert!(!AGY_STANDARD_MODELS.contains(&"gemini-4-helium-high"));
        assert!(!AGY_STANDARD_MODELS.contains(&"gemini-4-helium-medium"));
    }
}

#[cfg(test)]
mod issue_label_tests {
    use super::*;

    fn issue(number: i64, status: IssueStatus, labels: &[&str]) -> IssueMeta {
        let now = Utc::now();
        IssueMeta {
            id: format!("i{number}"),
            space_id: "s".into(),
            number,
            title: format!("Issue {number}"),
            description: "Fix the Login flow".into(),
            status,
            position: 0,
            assigned_bot_id: None,
            image_paths: vec![],
            labels: labels
                .iter()
                .map(|n| IssueLabel {
                    id: format!("l-{n}"),
                    space_id: "s".into(),
                    name: (*n).to_string(),
                    color: default_issue_label_color(n),
                    description: String::new(),
                    created_at: now,
                })
                .collect(),
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn label_name_and_color_normalization() {
        assert_eq!(normalize_issue_label_name("  user   request ").unwrap(), "user request");
        assert!(normalize_issue_label_name("   ").is_err());
        assert!(normalize_issue_label_name("a,b").is_err());
        assert!(normalize_issue_label_name(&"x".repeat(51)).is_err());
        assert_eq!(normalize_issue_label_color("ABCDEF").as_deref(), Some("#abcdef"));
        assert_eq!(normalize_issue_label_color("#0aF").as_deref(), Some("#00aaff"));
        assert_eq!(normalize_issue_label_color("#12345"), None);
        assert_eq!(normalize_issue_label_color("red"), None);
    }

    #[test]
    fn default_label_color_is_stable_and_case_insensitive() {
        assert_eq!(default_issue_label_color("bug"), default_issue_label_color(" BUG "));
        let c = default_issue_label_color("server");
        assert!(ISSUE_LABEL_PALETTE.contains(&c.as_str()));
        assert_eq!(default_issue_label_color("server"), c);
    }

    #[test]
    fn issue_filter_matches_status_labels_and_query() {
        let a = issue(1, IssueStatus::Todo, &["bug", "ios"]);
        let b = issue(2, IssueStatus::Review, &["bug"]);
        let c = issue(3, IssueStatus::Done, &[]);

        assert!(IssueFilter::default().is_empty());
        assert!(IssueFilter::default().matches(&c));

        let any = IssueFilter { labels: vec!["IOS".into(), "server".into()], ..Default::default() };
        assert!(any.matches(&a) && !any.matches(&b) && !any.matches(&c));

        let all = IssueFilter {
            labels: vec!["bug".into(), "ios".into()],
            label_match: LabelMatch::All,
            ..Default::default()
        };
        assert!(all.matches(&a) && !all.matches(&b));

        let st = IssueFilter {
            statuses: vec![IssueStatus::Review, IssueStatus::Done],
            labels: vec!["bug".into()],
            ..Default::default()
        };
        assert!(!st.matches(&a) && st.matches(&b) && !st.matches(&c));

        let q = IssueFilter { query: Some("login".into()), ..Default::default() };
        assert!(q.matches(&a));
        let num = IssueFilter { query: Some("#2".into()), ..Default::default() };
        assert!(!num.matches(&a) && num.matches(&b));

        assert_eq!(LabelMatch::parse("ALL"), Some(LabelMatch::All));
        assert_eq!(LabelMatch::parse("x"), None);
        assert_eq!(IssueStatus::parse("In-Progress"), Some(IssueStatus::InProgress));
        assert_eq!(IssueStatus::parse("blocked"), None);
    }

    #[test]
    fn normalize_space_tags_validates_and_deduplicates() {
        let input: Vec<String> = vec![
            "  Work ".into(),
            "iOS  App".into(),
            "work".into(),
            "IOS app".into(),
            "Rust".into(),
        ];
        assert_eq!(
            normalize_space_tags(&input).unwrap(),
            vec!["work", "ios app", "rust"]
        );

        assert!(normalize_space_tags(&[]).unwrap().is_empty());
        assert!(normalize_space_tags(&["   ".into()]).is_err());
        assert!(normalize_space_tags(&["bad\ntag".into()]).is_err());
        assert!(normalize_space_tags(&["bad\ttag".into()]).is_err());
        assert!(normalize_space_tags(&["bad\0tag".into()]).is_err());

        let exact_max = "a".repeat(MAX_SPACE_TAG_CHARS);
        assert_eq!(
            normalize_space_tags(&[exact_max.clone()]).unwrap(),
            vec![exact_max]
        );
        let too_long = "a".repeat(MAX_SPACE_TAG_CHARS + 1);
        assert!(normalize_space_tags(&[too_long]).is_err());

        let at_limit: Vec<String> = (0..MAX_SPACE_TAGS).map(|i| format!("tag-{i}")).collect();
        assert_eq!(normalize_space_tags(&at_limit).unwrap().len(), MAX_SPACE_TAGS);

        let mut dup_at_limit = at_limit.clone();
        dup_at_limit.push("TAG-0".into());
        assert_eq!(
            normalize_space_tags(&dup_at_limit).unwrap().len(),
            MAX_SPACE_TAGS
        );

        let mut over_limit = at_limit;
        over_limit.push("one-too-many".into());
        assert!(normalize_space_tags(&over_limit).is_err());
    }
}
