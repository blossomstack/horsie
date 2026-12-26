use crate::bot_inbox_tool::{
    AppStartedMetadata, BotInboxWakeup, BotInboxWakeupMode, claim_bot_inbox_wakeup,
    claim_due_digest_wakeups, enqueue_app_started_events, enqueue_bot_resumed_event,
    enqueue_bot_schedule_fired, enqueue_issue_created, enqueue_issue_deleted, enqueue_issue_moved,
    enqueue_issue_reordered, enqueue_issue_updated, enqueue_space_session_event,
};
use crate::issue_autocomplete::{
    IssueAutocompleteCandidate, IssueAutocompleteTrigger, MAX_AUTOCOMPLETE_RESULTS,
    detect_issue_autocomplete_trigger, filter_and_rank_issue_candidates, truncate_issue_title,
};
use crate::jarvis_tools::JarvisStateChange;
use crate::quick_switcher::{
    QuickSettingsTab, QuickSwitchItem, QuickSwitchKind, QuickSwitchTarget, QuickSwitcherWindow,
    register_keybindings as register_quick_switcher_keybindings,
};
use crate::settings::AppSettings;
use crate::stats_view::{StatsViewCallbacks, render_stats_view};
use crate::system_tray::{
    GlobalHotkeyPreset, TrayCommand, activate_app_only, allow_quit, hide_main_windows,
    mark_allow_quit, show_main_windows, update_global_hotkey, update_running_sessions,
};
use crate::timeline::{
    ActivityEntry, AskUserStatus, ParsedEventNotification, TimelineItem,
    build_issue_description_preview, build_message_preview, build_notification_preview,
    build_single_line_preview, build_timeline, format_message_local_timestamp,
    parse_event_notification, resolve_message_expanded, toggle_message_collapse_override,
    tool_call_brief,
};
use crate::usage::{
    BOT_AUTOCOMPACT_KEEP_RECENT, BotAutoCompactInput, BotAutoCompactReason, SessionUsageSummary,
    decide_bot_autocompact, format_token_count, format_usd, summarize_session_usage,
};
use base64::Engine as _;
use chrono::{DateTime, Local, Utc};
use futures::StreamExt;
use futures::channel::mpsc as futures_mpsc;
use gpui::{
    AnyElement, AnyWindowHandle, App, Bounds, ClipboardEntry, ClipboardItem, Context, Entity,
    FocusHandle, ImageFormat, KeyBinding, ListAlignment, ListOffset, ListState, Menu,
    MenuItem, MouseButton, MouseMoveEvent, ObjectFit, PathPromptOptions, Pixels, ScrollHandle,
    SharedString, Subscription, Window, WindowBounds, WindowKind, WindowOptions, actions, div, img,
    list, prelude::*, px, rgb, rgba, size,
};

actions!(
    jarvis,
    [
        QuitApp,
        OpenSettings,
        NewSession,
        CloseWindow,
        MinimizeWindow,
        ZoomWindow,
        ToggleFullScreen,
        NextSpace,
        PrevSpace,
        SwitchSpace1,
        SwitchSpace2,
        SwitchSpace3,
        SwitchSpace4,
        SwitchSpace5,
        SwitchSpace6,
        SwitchSpace7,
        SwitchSpace8,
        SwitchSpace9,
        DismissIssueOverlay,
    ]
);
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::group_box::{GroupBox, GroupBoxVariants as _};
use gpui_kit::component::input::{
    Enter, Escape, IndentInline, Input, InputEvent, InputState, MoveDown, MoveUp, Paste, Textarea,
    TextareaState,
};
use gpui_kit::component::menu::AppMenuBar;
use gpui_kit::component::notification::{Notification, NotificationType};
use gpui_kit::component::select::{SearchableVec, Select, SelectEvent, SelectItem, SelectState};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, IndexPath, Sizable as _, Theme, ThemeMode,
    TitleBar, WindowExt as _,
};
use jarvis_core::{
    Agent, AgentEvent, AgentRunConfig, ApprovalDecision, ApprovalRequest, BotInboxSettings,
    BotMeta, BotWorkingHours, ClassifierConfig, ContentBlock, FileAttachment, ImageAttachment,
    InboxMessage, InboxSeverity, IssueComment, IssueMeta, IssueRef, IssueSessionLink, IssueStatus,
    JarvisLink,
    Message, PermissionMode, PolicyDecisionSource, PolicyVerdict, ProjectMeta, ProviderRegistry,
    QuestionAnswer, QuestionOption, QuestionRequest, Role, SUBAGENT_TOOL_NAME, SessionMeta,
    SpaceMeta, StopReason, ThinkingLevel, TitleKind, ToolCall, ToolResult, WorkingHoursTransition,
    evaluate_working_hours_transition, generate_title, is_image_path, is_in_working_hours,
};
use jarvis_extensions::{
    ComputerControlPermissions, DiscoveredPlugin, EnableComputerControlOutcome,
    MACOS_ACCESSIBILITY_SETTINGS_URL, MACOS_SCREEN_RECORDING_SETTINGS_URL, McpManager,
    McpServerSnapshot, McpServerStatus, ScheduleKind, ScheduledTask, SessionStore,
    check_computer_control_permissions, discover_plugins, enable_space_computer_control,
    install_plugin_from_source, mcp_bot_scope_id, mcp_space_scope_id,
    open_macos_privacy_settings, set_plugin_enabled,
};
use jarvis_providers::{
    AnthropicProvider, OpenAiCompatibleProvider, OpenAiConfig, VertexProvider, detect_adc_status,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const VERTEX_CATALOG: &[&str] = &[
    "gemini-2.5-pro",
    "gemini-2.5-flash",
    "gemini-2.5-flash-lite",
    "gemini-2.0-flash",
    "gemini-2.0-flash-lite",
];

const OPENAI_CATALOG: &[&str] = &["gpt-4o", "gpt-4o-mini", "o3-mini", "o1"];

const ANTHROPIC_CATALOG: &[&str] = &[
    "claude-sonnet-4-20250514",
    "claude-3-7-sonnet-20250219",
    "claude-3-5-haiku-20241022",
];

fn brain_icon() -> Icon {
    Icon::default().path("icons/brain.svg")
}

/// Returns true if a user message contains any non-empty text or attachment blocks.
fn message_has_content(msg: &Message) -> bool {
    msg.content.iter().any(|block| match block {
        ContentBlock::Text { text } => !text.trim().is_empty(),
        _ => true,
    })
}

fn model_supports_thinking(provider_id: &str, model_id: &str) -> bool {
    let m = model_id.to_ascii_lowercase();
    match provider_id {
        "vertex" => {
            m.contains("2.5")
                || m.contains("gemini-3")
                || m.contains("gemini-4")
                || m.contains("thinking")
                || (m.contains("gemini-")
                    && !m.contains("gemini-1.")
                    && !m.contains("gemini-2.0")
                    && !m.contains("gemini-pro")
                    && !m.contains("gemini-ultra"))
        }
        "anthropic" => {
            m.contains("3-7")
                || m.contains("3.7")
                || m.contains("sonnet-4")
                || m.contains("opus-4")
                || m.contains("4-")
        }
        id if id == "openai" || id.starts_with("openai-") => {
            m.starts_with("o1")
                || m.starts_with("o3")
                || m.starts_with("o4")
                || m.contains("r1")
                || m.contains("reasoner")
                || m.contains("thinking")
        }
        _ => false,
    }
}

fn matches_filter(candidate: &str, query: &str) -> bool {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return true;
    }
    let hay = candidate.to_ascii_lowercase();
    q.split_whitespace().all(|term| hay.contains(term))
}

fn preview_one_line(s: &str, max_chars: usize) -> String {
    let first = s
        .lines()
        .map(|l| {
            let plain = markdown_to_plain_text(l.trim());
            plain
                .trim()
                .trim_start_matches(|c| matches!(c, '*' | '#' | '>' | '`' | '~'))
                .trim_end_matches(|c| matches!(c, '*' | '`' | '~'))
                .trim()
                .to_string()
        })
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let mut out: String = first.chars().take(max_chars).collect();
    if first.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// Converts markdown text into clean plain text for the "Copy as Text" action.
fn markdown_to_plain_text(md: &str) -> String {
    fn strip_inline(input: &str) -> String {
        let chars: Vec<char> = input.chars().collect();
        let len = chars.len();
        let mut out = String::with_capacity(input.len());
        let mut i = 0;

        while i < len {
            // Backslash escape
            if chars[i] == '\\' && i + 1 < len {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }

            // Inline code: `...` or ``...``
            if chars[i] == '`' {
                let mut tick_count = 0;
                while i + tick_count < len && chars[i + tick_count] == '`' {
                    tick_count += 1;
                }
                let start = i + tick_count;
                let mut j = start;
                let mut found = None;
                while j + tick_count <= len {
                    if (0..tick_count).all(|k| chars[j + k] == '`') {
                        found = Some(j);
                        break;
                    }
                    j += 1;
                }
                if let Some(end) = found {
                    let inner: String = chars[start..end].iter().collect();
                    out.push_str(inner.trim());
                    i = end + tick_count;
                    continue;
                }
            }

            // Image ![alt](url) or Link [label](url)
            if (chars[i] == '!' && i + 1 < len && chars[i + 1] == '[') || chars[i] == '[' {
                let is_img = chars[i] == '!';
                let bracket_start = if is_img { i + 1 } else { i };
                let mut j = bracket_start + 1;
                while j < len && chars[j] != ']' {
                    j += 1;
                }
                if j < len && j + 1 < len && chars[j + 1] == '(' {
                    let mut k = j + 2;
                    let mut depth = 1usize;
                    while k < len && depth > 0 {
                        if chars[k] == '(' {
                            depth += 1;
                        } else if chars[k] == ')' {
                            depth -= 1;
                        }
                        if depth > 0 {
                            k += 1;
                        }
                    }
                    if depth == 0 {
                        let label: String = chars[bracket_start + 1..j].iter().collect();
                        out.push_str(&strip_inline(&label));
                        i = k + 1;
                        continue;
                    }
                }
            }

            // Double-char emphasis / strikethrough: **, __, ~~
            if i + 1 < len
                && ((chars[i] == '*' && chars[i + 1] == '*')
                    || (chars[i] == '_' && chars[i + 1] == '_')
                    || (chars[i] == '~' && chars[i + 1] == '~'))
            {
                let marker = chars[i];
                let mut j = i + 2;
                let mut found = None;
                while j + 1 < len {
                    if chars[j] == marker && chars[j + 1] == marker {
                        found = Some(j);
                        break;
                    }
                    j += 1;
                }
                if let Some(end) = found {
                    let inner: String = chars[i + 2..end].iter().collect();
                    out.push_str(&strip_inline(&inner));
                    i = end + 2;
                    continue;
                }
            }

            // Single-char emphasis: *text* or _text_ (avoid stripping snake_case underscores)
            if chars[i] == '*' || chars[i] == '_' {
                let marker = chars[i];
                let prev_alnum = i > 0 && chars[i - 1].is_alphanumeric();
                let next_ws = i + 1 < len && chars[i + 1].is_whitespace();
                if !(marker == '_' && prev_alnum) && !next_ws {
                    let mut j = i + 1;
                    let mut found = None;
                    while j < len {
                        if chars[j] == marker {
                            let after_alnum = j + 1 < len && chars[j + 1].is_alphanumeric();
                            if !(marker == '_' && after_alnum) && j > i + 1 {
                                found = Some(j);
                                break;
                            }
                        }
                        j += 1;
                    }
                    if let Some(end) = found {
                        let inner: String = chars[i + 1..end].iter().collect();
                        out.push_str(&strip_inline(&inner));
                        i = end + 1;
                        continue;
                    }
                }
            }

            out.push(chars[i]);
            i += 1;
        }

        out
    }

    let normalized = md.replace("\r\n", "\n");
    let mut out_lines: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';

    for line in normalized.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let ch = trimmed.chars().next().unwrap_or('`');
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                continue;
            } else if ch == fence_char {
                in_fence = false;
                continue;
            }
        }

        if in_fence {
            out_lines.push(line.to_string());
            continue;
        }

        // Skip thematic breaks (---, ***, ___)
        if trimmed.len() >= 3
            && (trimmed.chars().all(|c| c == '-' || c == ' ')
                || trimmed.chars().all(|c| c == '*' || c == ' ')
                || trimmed.chars().all(|c| c == '_' || c == ' '))
            && trimmed.chars().filter(|c| !c.is_whitespace()).count() >= 3
        {
            continue;
        }

        // Strip leading blockquote markers
        let mut s = line;
        while let Some(rest) = s.trim_start().strip_prefix('>') {
            s = rest.strip_prefix(' ').unwrap_or(rest);
        }

        // Strip ATX heading markers (# .. ######)
        let s_trim = s.trim_start();
        let hash_count = s_trim.chars().take_while(|&c| c == '#').count();
        if (1..=6).contains(&hash_count) {
            let rest = &s_trim[hash_count..];
            if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
                s = rest.trim_start();
            }
        }

        // Normalize unordered list bullets while preserving indentation
        let leading_ws_len = s.len() - s.trim_start().len();
        let leading_ws = &s[..leading_ws_len];
        let body = &s[leading_ws_len..];
        let cleaned = if let Some(rest) = body
            .strip_prefix("- ")
            .or_else(|| body.strip_prefix("* "))
            .or_else(|| body.strip_prefix("+ "))
        {
            format!("{leading_ws}- {}", strip_inline(rest))
        } else {
            format!("{leading_ws}{}", strip_inline(body))
        };

        out_lines.push(cleaned.trim_end().to_string());
    }

    // Collapse runs of more than 1 consecutive blank line
    let mut collapsed: Vec<String> = Vec::with_capacity(out_lines.len());
    let mut prev_blank = false;
    for line in out_lines {
        let is_blank = line.trim().is_empty();
        if is_blank && prev_blank {
            continue;
        }
        prev_blank = is_blank;
        collapsed.push(line);
    }

    collapsed.join("\n").trim().to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ModelOption {
    value: (String, String), // (provider_id, model_id)
    label: SharedString,
}

impl ModelOption {
    fn new(provider_id: impl Into<String>, model_id: impl Into<String>) -> Self {
        let p = provider_id.into();
        let m = model_id.into();
        let label = SharedString::from(format!("{m}  ({p})"));
        Self {
            value: (p, m),
            label,
        }
    }

    fn new_with_label(
        provider_id: impl Into<String>,
        provider_label: &str,
        model_id: impl Into<String>,
    ) -> Self {
        let p = provider_id.into();
        let m = model_id.into();
        let shown = if provider_label.trim().is_empty() {
            p.as_str()
        } else {
            provider_label.trim()
        };
        let label = SharedString::from(format!("{m}  ({shown})"));
        Self {
            value: (p, m),
            label,
        }
    }
}

impl SelectItem for ModelOption {
    type Value = (String, String);

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }

    fn matches(&self, query: &str) -> bool {
        matches_filter(
            &format!("{} {} {}", self.value.0, self.value.1, self.label),
            query,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ThinkingOption {
    level: ThinkingLevel,
    label: SharedString,
}

impl ThinkingOption {
    fn new(level: ThinkingLevel) -> Self {
        Self {
            level,
            label: SharedString::from(format!("Thinking: {}", level.label())),
        }
    }
}

impl SelectItem for ThinkingOption {
    type Value = ThinkingLevel;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.level
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PermissionModeOption {
    mode: PermissionMode,
    label: SharedString,
}

impl PermissionModeOption {
    fn new(mode: PermissionMode) -> Self {
        Self {
            mode,
            label: SharedString::from(format!("Mode: {}", mode.label())),
        }
    }
}

impl SelectItem for PermissionModeOption {
    type Value = PermissionMode;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.mode
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ThemeOption {
    id: String,
    label: SharedString,
}

impl ThemeOption {
    fn new(id: &str, label: &str) -> Self {
        Self {
            id: id.to_string(),
            label: SharedString::from(label.to_string()),
        }
    }
}

impl SelectItem for ThemeOption {
    type Value = String;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.id
    }
}

#[derive(Debug, Clone)]
struct HotkeyOption {
    preset: GlobalHotkeyPreset,
    label: SharedString,
}

impl HotkeyOption {
    fn new(preset: GlobalHotkeyPreset) -> Self {
        Self {
            preset,
            label: SharedString::from(preset.display_label()),
        }
    }
}

impl SelectItem for HotkeyOption {
    type Value = GlobalHotkeyPreset;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.preset
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SpaceOption {
    id: String,
    label: SharedString,
}

impl SpaceOption {
    fn from_meta(meta: &SpaceMeta) -> Self {
        Self {
            id: meta.id.clone(),
            label: SharedString::from(meta.name.clone()),
        }
    }
}

impl SelectItem for SpaceOption {
    type Value = String;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.id
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectOption {
    id: String,
    label: SharedString,
}

impl ProjectOption {
    fn from_meta(meta: &ProjectMeta) -> Self {
        Self {
            id: meta.id.clone(),
            label: SharedString::from(format!("{}  ({})", meta.name, meta.path.display())),
        }
    }
}

impl SelectItem for ProjectOption {
    type Value = String;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.id
    }

    fn matches(&self, query: &str) -> bool {
        matches_filter(self.label.as_ref(), query)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveView {
    Chat,
    Bot,
    Issues,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SettingsTab {
    #[default]
    General,
    Models,
    SpacesAndProjects,
    Stats,
}

impl SettingsTab {
    const ALL: [Self; 4] = [
        Self::General,
        Self::Models,
        Self::SpacesAndProjects,
        Self::Stats,
    ];

    fn index(self) -> usize {
        match self {
            Self::General => 0,
            Self::Models => 1,
            Self::SpacesAndProjects => 2,
            Self::Stats => 3,
        }
    }

    fn from_index(ix: usize) -> Self {
        match ix {
            0 => Self::General,
            1 => Self::Models,
            2 => Self::SpacesAndProjects,
            _ => Self::Stats,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Models => "Models",
            Self::SpacesAndProjects => "Spaces & Projects",
            Self::Stats => "Stats",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum BotSettingsTab {
    #[default]
    General,
    Inbox,
    Schedules,
    InstructionsAndMemory,
    Plugins,
}

impl BotSettingsTab {
    fn index(self) -> usize {
        match self {
            Self::General => 0,
            Self::Inbox => 1,
            Self::Schedules => 2,
            Self::InstructionsAndMemory => 3,
            Self::Plugins => 4,
        }
    }

    fn from_index(ix: usize) -> Self {
        match ix {
            0 => Self::General,
            1 => Self::Inbox,
            2 => Self::Schedules,
            3 => Self::InstructionsAndMemory,
            _ => Self::Plugins,
        }
    }
}

fn bot_settings_tab_label(
    tab: BotSettingsTab,
    inbox_unread_count: usize,
    schedule_count: usize,
) -> String {
    match tab {
        BotSettingsTab::General => "General".to_string(),
        BotSettingsTab::Inbox => {
            if inbox_unread_count > 0 {
                format!("Inbox ({inbox_unread_count})")
            } else {
                "Inbox".to_string()
            }
        }
        BotSettingsTab::Schedules => {
            if schedule_count > 0 {
                format!("Schedules ({schedule_count})")
            } else {
                "Schedules".to_string()
            }
        }
        BotSettingsTab::InstructionsAndMemory => "Instructions & Memory".to_string(),
        BotSettingsTab::Plugins => "Plugins".to_string(),
    }
}

fn toggle_expanded_id(expanded: &mut HashSet<String>, id: &str) -> bool {
    if expanded.remove(id) {
        false
    } else {
        expanded.insert(id.to_string());
        true
    }
}

fn bot_agent_md_has_content(content: &str) -> bool {
    !content.trim().is_empty()
}

#[derive(Debug, Clone)]
enum PendingAttachment {
    Image(ImageAttachment),
    File(FileAttachment),
}

impl PendingAttachment {
    fn id(&self) -> &str {
        match self {
            Self::Image(i) => &i.id,
            Self::File(f) => &f.id,
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Image(i) => format!("🖼 {}", i.filename.as_deref().unwrap_or("image")),
            Self::File(f) => format!("📄 {}", f.filename),
        }
    }
}

#[derive(Default, Clone)]
struct SessionDraft {
    composer_text: String,
    pending_attachments: Vec<PendingAttachment>,
    question_text: String,
}

impl SessionDraft {
    fn is_empty(&self) -> bool {
        self.composer_text.is_empty()
            && self.pending_attachments.is_empty()
            && self.question_text.is_empty()
    }
}

#[derive(Default, Clone)]
struct SpaceDraft {
    new_issue_title: String,
    last_active_session_id: Option<String>,
    last_active_bot_id: Option<String>,
}

#[derive(Default)]
struct SessionRunState {
    is_running: bool,
    cancel_token: Option<CancellationToken>,
    live_thinking: String,
    live_text: String,
    live_running_tool: Option<ToolCall>,
    notices: Vec<(String, bool)>,
    pending_question: Option<QuestionRequest>,
    pending_approval: Option<ApprovalRequest>,
    selected_question_options: HashSet<String>,
    pending_messages: Vec<Message>,
    /// Number of cancelled turns whose stale `Interrupted`/`TurnEnd` events should be ignored
    /// (e.g. when the user sends a new message to dismiss a pending `ask_user` prompt).
    suppressed_interrupts: usize,
}

impl SessionRunState {
    fn is_idle(&self) -> bool {
        !self.is_running
            && self.cancel_token.is_none()
            && self.live_thinking.is_empty()
            && self.live_text.is_empty()
            && self.live_running_tool.is_none()
            && self.notices.is_empty()
            && self.pending_question.is_none()
            && self.pending_approval.is_none()
            && self.pending_messages.is_empty()
            && self.suppressed_interrupts == 0
    }
}

enum CachedTimelineItem {
    UserMessage {
        id: String,
        message_id: String,
        text: String,
        images: Vec<ImageAttachment>,
        files: Vec<FileAttachment>,
        pending: bool,
        created_at: DateTime<Utc>,
    },
    ActivityGroup {
        id: String,
        entries: Vec<ActivityEntry>,
        in_progress: bool,
        live_status: Option<String>,
    },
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

impl CachedTimelineItem {
    fn unchanged_key(&self) -> (&str, usize, bool) {
        match self {
            Self::UserMessage {
                id, text, pending, ..
            } => (id.as_str(), text.len(), *pending),
            Self::ActivityGroup {
                id,
                entries,
                in_progress,
                live_status,
            } => (
                id.as_str(),
                entries.len().wrapping_mul(31) + live_status.as_ref().map(|s| s.len()).unwrap_or(0),
                *in_progress,
            ),
            Self::AskUser { id, status, .. } => (
                id.as_str(),
                match status {
                    AskUserStatus::Pending => 0,
                    AskUserStatus::Declined => 1,
                    AskUserStatus::Answered(a) => 2 + a.len(),
                },
                matches!(status, AskUserStatus::Pending),
            ),
            Self::AssistantText { id, text, .. } => (id.as_str(), text.len(), false),
            Self::Notice { id, text, is_error } => (id.as_str(), text.len(), *is_error),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct TimelineFingerprint {
    session_id: Option<String>,
    messages_len: usize,
    first_message_id: Option<String>,
    last_message_id: Option<String>,
    live_thinking_len: usize,
    live_text_len: usize,
    live_tool_id: Option<String>,
    pending_question_id: Option<String>,
    notices_len: usize,
    pending_messages_len: usize,
    last_pending_id: Option<String>,
}

#[derive(Clone, Debug)]
enum PendingDelete {
    Model {
        provider_id: String,
        model_id: String,
    },
    CustomProvider {
        provider_id: String,
        provider_name: String,
    },
    Space {
        space_id: String,
        space_name: String,
    },
    Project {
        project_id: String,
        project_name: String,
    },
    Session {
        session_id: String,
        session_title: String,
    },
    Issue {
        issue_id: String,
        issue_number: i64,
        issue_title: String,
    },
}

impl PendingDelete {
    fn title(&self) -> &'static str {
        match self {
            Self::Model { .. } => "Remove Model",
            Self::CustomProvider { .. } => "Remove Provider",
            Self::Space { .. } => "Delete Space",
            Self::Project { .. } => "Remove Project",
            Self::Session { .. } => "Delete Session",
            Self::Issue { .. } => "Delete Issue",
        }
    }

    fn description(&self) -> String {
        match self {
            Self::Model {
                provider_id,
                model_id,
            } => {
                let provider_label = match provider_id.as_str() {
                    "vertex" => "Vertex AI",
                    "openai" => "OpenAI",
                    "anthropic" => "Anthropic",
                    other => other,
                };
                format!(
                    "Remove \"{model_id}\" from {provider_label} candidate models? You can add it back anytime."
                )
            }
            Self::CustomProvider { provider_name, .. } => format!(
                "Remove provider \"{provider_name}\"? Its endpoint configuration and API key will be deleted from settings."
            ),
            Self::Space { space_name, .. } => format!(
                "Delete space \"{space_name}\"? All sessions, bots, and issues in this space will be permanently deleted. This action cannot be undone."
            ),
            Self::Project { project_name, .. } => format!(
                "Remove project \"{project_name}\" from Jarvis? Your local folder and files on disk will not be deleted."
            ),
            Self::Session { session_title, .. } => format!(
                "Delete session \"{session_title}\"? It will be archived and automatically purged after the retention period."
            ),
            Self::Issue {
                issue_number,
                issue_title,
                ..
            } => format!(
                "Delete issue #{issue_number} \"{issue_title}\"? This action cannot be undone."
            ),
        }
    }

    fn confirm_label(&self) -> &'static str {
        match self {
            Self::Model { .. } | Self::Project { .. } | Self::CustomProvider { .. } => "Remove",
            Self::Space { .. } | Self::Session { .. } | Self::Issue { .. } => "Delete",
        }
    }
}

struct CustomOpenAiEntry {
    id: String,
    provider: Arc<OpenAiCompatibleProvider>,
    name_input: Entity<InputState>,
    base_url_input: Entity<InputState>,
    api_key_input: Entity<InputState>,
    model_select: Entity<SelectState<SearchableVec<ModelOption>>>,
    discovered_models: Vec<String>,
    discovery_started: bool,
    test_status: Option<(String, bool)>,
    _model_sub: Subscription,
}

#[derive(Clone, Debug)]
struct DraggedIssue {
    issue_id: String,
    number: i64,
    title: String,
    source_status: IssueStatus,
    source_index: usize,
}

struct DraggedIssuePreview {
    number: i64,
    title: String,
}

impl Render for DraggedIssuePreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px_2p5()
            .py_2()
            .w(px(220.0))
            .rounded_md()
            .bg(theme.background)
            .border_1()
            .border_color(theme.primary)
            .shadow_md()
            .opacity(0.92)
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child(format!("#{}", self.number)),
            )
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(self.title.clone()),
            )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IssueAutocompleteTarget {
    /// Main composer shared by coding sessions (`ActiveView::Chat`) and Space Bots (`ActiveView::Bot`).
    MainComposer,
    /// Floating Jarvis assistant panel composer.
    JarvisComposer,
    /// Issue detail modal comment input.
    IssueComment,
}

#[derive(Default)]
struct IssueAutocompleteState {
    target: Option<IssueAutocompleteTarget>,
    trigger: Option<IssueAutocompleteTrigger>,
    candidates: Vec<IssueAutocompleteCandidate>,
    selected_idx: usize,
    pool: Vec<IssueAutocompleteCandidate>,
    dismissed_at: Option<(IssueAutocompleteTarget, usize)>,
}

pub struct JarvisApp {
    agent: Arc<Agent>,
    store: Arc<SessionStore>,
    metrics: Arc<dyn jarvis_core::MetricsStore>,
    data_dir: PathBuf,
    window_title: String,
    runtime: Arc<tokio::runtime::Runtime>,
    providers: Arc<ProviderRegistry>,
    vertex_provider: Arc<VertexProvider>,
    openai_provider: Arc<OpenAiCompatibleProvider>,
    custom_openai: Vec<CustomOpenAiEntry>,
    anthropic_provider: Arc<AnthropicProvider>,

    // Navigation & Appearance
    active_view: ActiveView,
    stats_time_range: jarvis_core::MetricsTimeRange,
    stats_space_id: Option<String>,
    stats_summary: jarvis_core::MetricsSummary,
    settings_tab: SettingsTab,
    revealed_providers: HashSet<&'static str>,
    theme_mode: String, // "dark" | "light"
    thinking_level: ThinkingLevel,
    permission_mode: PermissionMode,
    classifier: ClassifierConfig,
    archive_retention_days: u32,
    max_subagents_per_session: usize,

    // Spaces, Projects & Session state
    spaces: Vec<SpaceMeta>,
    active_space_id: String,
    space_select: Entity<SelectState<Vec<SpaceOption>>>,
    projects: Vec<ProjectMeta>,
    sessions: Vec<SessionMeta>,
    active_session: Option<SessionMeta>,
    messages: Vec<Message>,

    // Read-only right sidebar for inspecting a subagent session
    active_subagent_session: Option<SessionMeta>,
    subagent_messages: Vec<Message>,
    subagent_scroll_handle: ScrollHandle,
    subagent_panel_width: f32,
    resizing_subagent_panel: bool,

    // Bots (persistent background agents scoped to a space)
    bots: Vec<BotMeta>,
    active_bot: Option<BotMeta>,
    sessions_section_collapsed: bool,
    bot_settings_open: bool,
    bot_settings_tab: BotSettingsTab,
    bot_edit_name_input: Entity<InputState>,
    bot_edit_icon: String,
    bot_working_hours_enabled: bool,
    bot_working_hours_start_input: Entity<InputState>,
    bot_working_hours_end_input: Entity<InputState>,
    bot_working_hours_days: Vec<u8>,
    bot_working_hours_state: HashMap<String, bool>,
    known_paused_bots: HashSet<String>,
    bot_edit_agent_md_input: Entity<TextareaState>,
    bot_agent_md_content: String,
    bot_agent_md_editing: bool,
    bot_memory_files: Vec<String>,
    bot_settings_feedback: Option<String>,
    bot_schedules: Vec<ScheduledTask>,
    bot_schedule_expanded_ids: HashSet<String>,
    bot_inbox_messages: Vec<InboxMessage>,
    bot_inbox_unread_count: usize,
    bot_inbox_settings: Option<BotInboxSettings>,
    bot_inbox_show_acked: bool,
    bot_inbox_expanded_ids: HashSet<String>,
    bot_plugins: Vec<DiscoveredPlugin>,
    bot_plugin_install_input: Entity<InputState>,
    bot_mcp_servers: Vec<McpServerSnapshot>,
    bot_mcp_loading: bool,

    // Space-scoped plugins (strictly isolated per space)
    space_plugins: Vec<DiscoveredPlugin>,
    space_plugin_install_input: Entity<InputState>,
    space_plugin_feedback: Option<String>,
    space_mcp_servers: Vec<McpServerSnapshot>,
    space_mcp_loading: bool,
    mcp_manager: Arc<McpManager>,

    // Built-in floating Jarvis root bot (lives in hidden root space)
    jarvis_bot: BotMeta,
    jarvis_panel_open: bool,
    jarvis_messages: Vec<Message>,
    jarvis_scroll_handle: ScrollHandle,
    jarvis_composer_input: Entity<TextareaState>,
    jarvis_model_select: Entity<SelectState<SearchableVec<ModelOption>>>,
    jarvis_question_input: Entity<InputState>,

    // Issues + Kanban board (scoped to a space)
    issues: Vec<IssueMeta>,
    /// Cached `(space_name, issue_numbers)` across all non-root spaces (longest name first)
    /// for cross-space `<SpaceName>#N` Markdown auto-linking without per-frame DB queries.
    all_space_issue_numbers: Vec<(String, HashSet<i64>)>,
    selected_issue_id: Option<String>,
    selected_issue_comments: Vec<IssueComment>,
    selected_issue_links: Vec<IssueSessionLink>,
    issue_show_bot_mentions: bool,
    issue_desc_expanded: bool,
    issue_comment_expanded_ids: HashSet<String>,
    issue_link_expanded_ids: HashSet<String>,
    issue_editing: bool,
    issue_overlay_focus_handle: FocusHandle,
    new_issue_title_input: Entity<InputState>,
    issue_edit_title_input: Entity<InputState>,
    issue_edit_desc_input: Entity<TextareaState>,
    issue_comment_input: Entity<TextareaState>,

    // Active session inline settings selectors (shown in empty chat view so users can adjust defaults)
    session_project_select: Entity<SelectState<SearchableVec<ProjectOption>>>,
    session_model_select: Entity<SelectState<SearchableVec<ModelOption>>>,
    session_thinking_select: Entity<SelectState<Vec<ThinkingOption>>>,

    // New Bot draft selectors (defaulted from active space)
    new_session_project_select: Entity<SelectState<SearchableVec<ProjectOption>>>,
    new_session_model_select: Entity<SelectState<SearchableVec<ModelOption>>>,

    // Per-space default selectors (in Settings -> Spaces & Projects)
    space_default_project_select: Entity<SelectState<SearchableVec<ProjectOption>>>,
    space_default_model_select: Entity<SelectState<SearchableVec<ModelOption>>>,
    space_default_thinking_select: Entity<SelectState<Vec<ThinkingOption>>>,
    space_computer_control_apps_input: Entity<InputState>,
    computer_control_permissions: ComputerControlPermissions,
    computer_control_permission_prompt_open: bool,

    // Per-session live run & interactive question state (supports background runs)
    session_runs: HashMap<String, SessionRunState>,
    question_input: Entity<InputState>,

    // Collapsible activity groups AND nested thought/tool panels (collapsed by default)
    expanded_groups: HashSet<String>,
    expanded_items: HashSet<String>,
    // Event notification messages (scheduled wake-ups, Bot Inbox digests/alerts) expanded by message_id
    expanded_event_notifications: HashSet<String>,
    // Per-message manual expand/collapse overrides for long user & assistant messages (true = expanded)
    message_collapse_overrides: HashMap<String, bool>,
    // Focus + timeline caching + copy feedback
    app_menu_bar: Entity<AppMenuBar>,
    app_focus_handle: FocusHandle,
    chat_list_state: ListState,
    cached_timeline: Vec<CachedTimelineItem>,
    cached_timeline_fingerprint: TimelineFingerprint,
    pending_scroll_to_bottom: bool,
    pending_scroll_to_message_id: Option<String>,
    highlighted_message_id: Option<String>,
    highlight_generation: u64,
    copied_session_id: bool,
    usage_dropdown_open: bool,
    copied_message: Option<(String, &'static str)>, // (timeline_item_id, "text" | "markdown")

    // Composer state (3-line default TextareaState + inline narrow Select dropdowns)
    composer_input: Entity<TextareaState>,
    issue_autocomplete: IssueAutocompleteState,
    pending_attachments: Vec<PendingAttachment>,
    session_drafts: HashMap<String, SessionDraft>,
    space_drafts: HashMap<String, SpaceDraft>,
    model_select: Entity<SelectState<SearchableVec<ModelOption>>>,
    thinking_select: Entity<SelectState<Vec<ThinkingOption>>>,
    permission_mode_select: Entity<SelectState<Vec<PermissionModeOption>>>,
    classifier_model_select: Entity<SelectState<SearchableVec<ModelOption>>>,
    vertex_discovered_models: Vec<String>,
    vertex_discovery_started: bool,
    openai_discovered_models: Vec<String>,
    openai_discovery_started: bool,

    // Settings page controls (narrow Select dropdowns instead of redundant Add Model inputs)
    theme_select: Entity<SelectState<Vec<ThemeOption>>>,
    global_hotkey: GlobalHotkeyPreset,
    global_hotkey_select: Entity<SelectState<Vec<HotkeyOption>>>,
    vertex_model_select: Entity<SelectState<SearchableVec<ModelOption>>>,
    openai_model_select: Entity<SelectState<SearchableVec<ModelOption>>>,
    anthropic_model_select: Entity<SelectState<SearchableVec<ModelOption>>>,

    vertex_project_input: Entity<InputState>,
    vertex_location_input: Entity<InputState>,
    vertex_adc_test_status: Option<(String, bool)>,

    openai_base_url_input: Entity<InputState>,
    openai_api_key_input: Entity<InputState>,
    openai_test_status: Option<(String, bool)>,

    anthropic_base_url_input: Entity<InputState>,
    anthropic_api_key_input: Entity<InputState>,

    new_space_input: Entity<InputState>,
    renaming_space_id: Option<String>,
    rename_space_input: Entity<InputState>,
    archive_retention_days_input: Entity<InputState>,
    max_subagents_per_session_input: Entity<InputState>,
    settings_feedback: Option<String>,

    // Floating Quick Switcher (Global Hotkey / Menu Bar)
    floating_quick_switcher_window: Option<AnyWindowHandle>,
    quick_switcher_select_tx: futures_mpsc::UnboundedSender<QuickSwitchTarget>,
    last_tray_running_count: usize,

    _subscriptions: Vec<Subscription>,
}

impl JarvisApp {
    pub fn register_keybindings(cx: &mut App) {
        #[cfg(target_os = "macos")]
        const SPACE_KEYS: [&str; 9] = [
            "cmd-1", "cmd-2", "cmd-3", "cmd-4", "cmd-5", "cmd-6", "cmd-7", "cmd-8", "cmd-9",
        ];
        #[cfg(not(target_os = "macos"))]
        const SPACE_KEYS: [&str; 9] = [
            "ctrl-1", "ctrl-2", "ctrl-3", "ctrl-4", "ctrl-5", "ctrl-6", "ctrl-7", "ctrl-8",
            "ctrl-9",
        ];
        #[cfg(target_os = "macos")]
        let app_keys = [
            KeyBinding::new("cmd-q", QuitApp, None),
            KeyBinding::new("cmd-,", OpenSettings, None),
            KeyBinding::new("cmd-n", NewSession, None),
            KeyBinding::new("cmd-w", CloseWindow, None),
            KeyBinding::new("cmd-m", MinimizeWindow, None),
            KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, None),
        ];
        #[cfg(not(target_os = "macos"))]
        let app_keys = [
            KeyBinding::new("ctrl-q", QuitApp, None),
            KeyBinding::new("ctrl-,", OpenSettings, None),
            KeyBinding::new("ctrl-n", NewSession, None),
            KeyBinding::new("ctrl-w", CloseWindow, None),
            KeyBinding::new("alt-f9", MinimizeWindow, None),
            KeyBinding::new("f11", ToggleFullScreen, None),
        ];
        cx.bind_keys(app_keys);
        cx.bind_keys([
            KeyBinding::new("ctrl-tab", NextSpace, None),
            KeyBinding::new("ctrl-shift-tab", PrevSpace, None),
            KeyBinding::new(SPACE_KEYS[0], SwitchSpace1, None),
            KeyBinding::new(SPACE_KEYS[1], SwitchSpace2, None),
            KeyBinding::new(SPACE_KEYS[2], SwitchSpace3, None),
            KeyBinding::new(SPACE_KEYS[3], SwitchSpace4, None),
            KeyBinding::new(SPACE_KEYS[4], SwitchSpace5, None),
            KeyBinding::new(SPACE_KEYS[5], SwitchSpace6, None),
            KeyBinding::new(SPACE_KEYS[6], SwitchSpace7, None),
            KeyBinding::new(SPACE_KEYS[7], SwitchSpace8, None),
            KeyBinding::new(SPACE_KEYS[8], SwitchSpace9, None),
            KeyBinding::new("escape", DismissIssueOverlay, Some("IssueDetailOverlay")),
            KeyBinding::new(
                "escape",
                DismissIssueOverlay,
                Some("IssueDetailOverlay && Input"),
            ),
            KeyBinding::new(
                "escape",
                DismissIssueOverlay,
                Some("IssueDetailOverlay && Textarea"),
            ),
        ]);
        register_quick_switcher_keybindings(cx);
    }

    pub fn register_menus(cx: &mut App) {
        cx.on_action(|_: &QuitApp, cx| {
            jarvis_core::remove_pid_file(&jarvis_core::data_dir(), std::process::id());
            mark_allow_quit();
            cx.quit();
        });
        cx.set_menus(vec![
            Menu::new("Jarvis").items([
                MenuItem::action("Settings…", OpenSettings),
                MenuItem::separator(),
                MenuItem::action("Quit Jarvis", QuitApp),
            ]),
            Menu::new("File").items([
                MenuItem::action("New Session", NewSession),
                MenuItem::separator(),
                MenuItem::action("Close Window", CloseWindow),
            ]),
            Menu::new("View").items([
                MenuItem::action("Toggle Full Screen", ToggleFullScreen),
                MenuItem::separator(),
                MenuItem::action("Next Space", NextSpace),
                MenuItem::action("Previous Space", PrevSpace),
            ]),
            Menu::new("Window").items([
                MenuItem::action("Minimize", MinimizeWindow),
                MenuItem::action("Zoom / Maximize", ZoomWindow),
            ]),
        ]);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        agent: Arc<Agent>,
        store: Arc<SessionStore>,
        mcp_manager: Arc<McpManager>,
        metrics: Arc<dyn jarvis_core::MetricsStore>,
        data_dir: PathBuf,
        window_title: String,
        runtime: Arc<tokio::runtime::Runtime>,
        providers: Arc<ProviderRegistry>,
        vertex_provider: Arc<VertexProvider>,
        openai_provider: Arc<OpenAiCompatibleProvider>,
        custom_openai_providers: Vec<Arc<OpenAiCompatibleProvider>>,
        anthropic_provider: Arc<AnthropicProvider>,
        state_changes_tx: tokio::sync::broadcast::Sender<JarvisStateChange>,
        initial_theme: String,
        initial_thinking: ThinkingLevel,
        initial_permission_mode: PermissionMode,
        initial_classifier: ClassifierConfig,
        initial_space_id: Option<String>,
        initial_archive_retention_days: u32,
        initial_max_subagents_per_session: usize,
        initial_global_hotkey: GlobalHotkeyPreset,
        mut tray_rx: futures_mpsc::UnboundedReceiver<TrayCommand>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // 3 lines tall by default, grows up to 8 lines
        let composer_input = cx.new(|cx| TextareaState::new(window, cx).auto_grow(3, 8));
        composer_input.update(cx, |s, cx| s.focus(window, cx));

        let question_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Or type a custom answer and press Enter…")
        });

        // Load spaces, projects, and sessions in the active space (reopening the last used space if it still exists)
        let spaces = store.list_spaces().unwrap_or_default();
        let active_space_ix = initial_space_id
            .as_deref()
            .and_then(|id| spaces.iter().position(|s| s.id == id))
            .unwrap_or(0);
        let active_space_id = spaces
            .get(active_space_ix)
            .or_else(|| spaces.first())
            .map(|s| s.id.clone())
            .unwrap_or_else(|| "default".to_string());
        let space_opts: Vec<SpaceOption> = spaces.iter().map(SpaceOption::from_meta).collect();
        let selected_space_ix = if space_opts.is_empty() {
            None
        } else {
            Some(IndexPath::new(active_space_ix))
        };
        let space_select = cx.new(|cx| {
            SelectState::new(space_opts, selected_space_ix, window, cx)
        });

        let projects = store.list_projects().unwrap_or_default();
        let initial_candidate_models = Self::build_candidate_model_options(
            &vertex_provider,
            &openai_provider,
            &[],
            &anthropic_provider,
        );
        let (init_def_provider, init_def_model) = initial_candidate_models
            .first()
            .map(|o| o.value.clone())
            .unwrap_or_else(|| ("vertex".to_string(), "gemini-2.5-pro".to_string()));
        let default_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        for sp in &spaces {
            let _ = store.ensure_space_bot(
                &sp.id,
                init_def_provider.clone(),
                init_def_model.clone(),
                initial_thinking,
                default_cwd.clone(),
            );
        }
        let sessions = store
            .list_sessions_in_space(&active_space_id)
            .unwrap_or_default();
        let bots = store
            .list_bots_in_space(&active_space_id)
            .unwrap_or_default();
        let issues = store
            .list_issues_in_space(&active_space_id)
            .unwrap_or_default();
        let initial_space_bot = bots.first().cloned();
        let initial_bot_session = initial_space_bot
            .as_ref()
            .and_then(|b| store.get_session(&b.session_id).ok().flatten());
        let (initial_view, active_bot, active_session) =
            if let (Some(bot), Some(bot_sess)) = (initial_space_bot, initial_bot_session) {
                (ActiveView::Bot, Some(bot), Some(bot_sess))
            } else {
                (ActiveView::Chat, None, sessions.first().cloned())
            };
        let messages = active_session
            .as_ref()
            .and_then(|s| store.load_messages(&s.id).ok())
            .unwrap_or_default();

        let new_space_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("New space name (e.g. Work, Personal)")
        });
        let rename_space_input = cx.new(|cx| InputState::new(window, cx).placeholder("Space name"));
        let bot_edit_name_input = cx.new(|cx| InputState::new(window, cx).placeholder("Bot name"));
        let bot_working_hours_start_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("09:00");
            input.set_value("09:00".to_string(), window, cx);
            input
        });
        let bot_working_hours_end_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("18:00");
            input.set_value("18:00".to_string(), window, cx);
            input
        });
        let bot_plugin_install_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Local folder path or Git URL...")
        });
        let space_plugin_install_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Local folder path or Git URL...")
        });
        let initial_space_plugins =
            discover_plugins(&store.space_plugins_dir(&active_space_id), false);
        let bot_edit_agent_md_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(6, 18)
                .placeholder("Write bot instructions in Markdown (agent.md)…")
        });
        let new_issue_title_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Add a new issue title and press Enter…")
        });
        let issue_edit_title_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Issue title"));
        let issue_edit_desc_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(6, 18)
                .placeholder("Write issue description in Markdown (headings, lists, code blocks, links)…")
        });
        let issue_comment_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 6)
                .placeholder("Add a comment (Markdown supported)…")
        });

        let custom_openai: Vec<CustomOpenAiEntry> = custom_openai_providers
            .into_iter()
            .map(|p| Self::build_custom_openai_entry(p, window, cx))
            .collect();

        // Build provider catalog options (for Settings) vs curated Candidate Models (for Sessions)
        let v_catalog = Self::build_vertex_options(&vertex_provider, &[]);
        let oa_catalog = Self::build_openai_options(&openai_provider, &[]);
        let an_catalog = Self::build_anthropic_options(&anthropic_provider);
        let candidate_models = Self::build_candidate_model_options(
            &vertex_provider,
            &openai_provider,
            &custom_openai,
            &anthropic_provider,
        );

        let active_model_ix = active_session.as_ref().and_then(|s| {
            candidate_models
                .iter()
                .position(|o| o.value.0 == s.provider_id && o.value.1 == s.model_id)
                .map(IndexPath::new)
        });
        let default_model_ix = if candidate_models.is_empty() {
            None
        } else {
            Some(IndexPath::new(0))
        };
        let model_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(candidate_models.clone()),
                active_model_ix.or(default_model_ix),
                window,
                cx,
            )
            .searchable(true)
        });

        let project_opts: Vec<ProjectOption> =
            projects.iter().map(ProjectOption::from_meta).collect();
        let thinking_opts: Vec<ThinkingOption> = ThinkingLevel::all()
            .into_iter()
            .map(ThinkingOption::new)
            .collect();

        let session_project_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(project_opts.clone()),
                None,
                window,
                cx,
            )
            .searchable(true)
        });
        let session_model_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(candidate_models.clone()),
                active_model_ix.or(default_model_ix),
                window,
                cx,
            )
            .searchable(true)
        });

        let new_session_project_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(project_opts.clone()),
                if project_opts.is_empty() {
                    None
                } else {
                    Some(IndexPath::new(0))
                },
                window,
                cx,
            )
            .searchable(true)
        });
        let new_session_model_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(candidate_models.clone()),
                default_model_ix,
                window,
                cx,
            )
            .searchable(true)
        });

        let space_default_project_select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(project_opts), None, window, cx).searchable(true)
        });
        let mut classifier_model_opts = vec![ModelOption {
            value: (String::new(), String::new()),
            label: SharedString::from("None (disabled)"),
        }];
        classifier_model_opts.extend(candidate_models.iter().cloned());
        let classifier_model_ix = match (
            initial_classifier.provider_id.as_deref(),
            initial_classifier.model_id.as_deref(),
        ) {
            (Some(pid), Some(mid)) if !pid.is_empty() && !mid.is_empty() => classifier_model_opts
                .iter()
                .position(|o| o.value.0 == pid && o.value.1 == mid)
                .map(IndexPath::new)
                .or(Some(IndexPath::new(0))),
            _ => Some(IndexPath::new(0)),
        };
        let classifier_model_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(classifier_model_opts),
                classifier_model_ix,
                window,
                cx,
            )
            .searchable(true)
        });

        let classifier_configured = initial_classifier.is_configured();
        let initial_permission_mode = if !classifier_configured
            && initial_permission_mode == PermissionMode::Auto
        {
            PermissionMode::Ask
        } else {
            initial_permission_mode
        };
        let permission_mode_opts = Self::build_permission_mode_options(classifier_configured);
        let initial_perm_ix = permission_mode_opts
            .iter()
            .position(|o| o.mode == initial_permission_mode)
            .unwrap_or(0);
        let permission_mode_select = cx.new(|cx| {
            SelectState::new(
                permission_mode_opts,
                Some(IndexPath::new(initial_perm_ix)),
                window,
                cx,
            )
        });

        let space_default_model_select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(candidate_models), None, window, cx)
                .searchable(true)
        });
        let space_default_thinking_select =
            cx.new(|cx| SelectState::new(thinking_opts.clone(), None, window, cx));
        let space_computer_control_apps_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("e.g. Jarvis, Safari (empty = all apps)")
        });

        let thinking_ix = thinking_opts
            .iter()
            .position(|o| o.level == initial_thinking)
            .map(IndexPath::new)
            .or(Some(IndexPath::new(2)));
        let thinking_select =
            cx.new(|cx| SelectState::new(thinking_opts.clone(), thinking_ix, window, cx));
        let session_thinking_select =
            cx.new(|cx| SelectState::new(thinking_opts, thinking_ix, window, cx));

        let theme_opts = vec![
            ThemeOption::new("dark", "Dark"),
            ThemeOption::new("light", "Light"),
        ];
        let theme_ix = if initial_theme == "light" {
            Some(IndexPath::new(1))
        } else {
            Some(IndexPath::new(0))
        };
        let theme_select = cx.new(|cx| SelectState::new(theme_opts, theme_ix, window, cx));

        let hotkey_opts: Vec<HotkeyOption> = GlobalHotkeyPreset::ALL
            .into_iter()
            .map(HotkeyOption::new)
            .collect();
        let hotkey_ix = Some(IndexPath::new(initial_global_hotkey.to_index()));
        let global_hotkey_select =
            cx.new(|cx| SelectState::new(hotkey_opts, hotkey_ix, window, cx));

        let vertex_model_select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(v_catalog), None, window, cx).searchable(true)
        });
        let openai_model_select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(oa_catalog), None, window, cx).searchable(true)
        });
        let anthropic_model_select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(an_catalog), None, window, cx).searchable(true)
        });

        // Vertex settings inputs
        let v_cfg = vertex_provider.current_config();
        let vertex_project_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("GCP Project ID (e.g. my-gcp-project)");
            s.set_value(v_cfg.project_id, window, cx);
            s
        });
        let vertex_location_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("Location (e.g. global, us-central1)");
            s.set_value(v_cfg.location, window, cx);
            s
        });

        // OpenAI settings inputs
        let oa_cfg = openai_provider.current_config();
        let openai_base_url_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("Base URL (e.g. https://api.openai.com/v1)");
            s.set_value(oa_cfg.base_url, window, cx);
            s
        });
        let openai_api_key_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .masked(true)
                .placeholder("API Key (optional for Ollama/oMLX)");
            if let Some(k) = oa_cfg.api_key {
                s.set_value(k, window, cx);
            }
            s
        });

        // Anthropic settings inputs
        let an_cfg = anthropic_provider.current_config();
        let anthropic_base_url_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("Base URL (https://api.anthropic.com)");
            s.set_value(an_cfg.base_url, window, cx);
            s
        });
        let anthropic_api_key_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .masked(true)
                .placeholder("Anthropic API Key");
            if let Some(k) = an_cfg.api_key {
                s.set_value(k, window, cx);
            }
            s
        });

        let archive_retention_days_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("30");
            s.set_value(initial_archive_retention_days.to_string(), window, cx);
            s
        });

        let sub_archive_retention = cx.subscribe_in(
            &archive_retention_days_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    this.persist_all_settings(cx);
                }
            },
        );

        let max_subagents_per_session_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("4");
            s.set_value(initial_max_subagents_per_session.to_string(), window, cx);
            s
        });

        let sub_max_subagents = cx.subscribe_in(
            &max_subagents_per_session_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    this.persist_all_settings(cx);
                }
            },
        );

        let sub_q = cx.subscribe_in(&question_input, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit_question_answer(window, cx);
            }
        });

        let sub_model = cx.subscribe_in(
            &model_select,
            window,
            |this, _, event: &SelectEvent<SearchableVec<ModelOption>>, window, cx| {
                if let SelectEvent::Confirm(Some((pid, mid))) = event {
                    if pid == "vertex" {
                        this.vertex_provider.add_model(mid.clone());
                        this.persist_all_settings(cx);
                    }
                    this.switch_provider_and_model(pid, Some(mid.clone()), cx);
                    this.sync_model_select(window, cx);
                }
            },
        );

        let sub_thinking = cx.subscribe_in(
            &thinking_select,
            window,
            |this, _, event: &SelectEvent<Vec<ThinkingOption>>, window, cx| {
                if let SelectEvent::Confirm(Some(level)) = event {
                    this.thinking_level = *level;
                    this.persist_all_settings(cx);
                    this.sync_thinking_selects(window, cx);
                }
            },
        );

        let sub_session_project = cx.subscribe_in(
            &session_project_select,
            window,
            |this, _, event: &SelectEvent<SearchableVec<ProjectOption>>, _window, cx| {
                if let SelectEvent::Confirm(Some(project_id)) = event {
                    this.update_active_session_project(project_id.clone(), cx);
                }
            },
        );

        let sub_session_model = cx.subscribe_in(
            &session_model_select,
            window,
            |this, _, event: &SelectEvent<SearchableVec<ModelOption>>, window, cx| {
                if let SelectEvent::Confirm(Some((pid, mid))) = event {
                    if pid == "vertex" {
                        this.vertex_provider.add_model(mid.clone());
                        this.persist_all_settings(cx);
                    }
                    this.switch_provider_and_model(pid, Some(mid.clone()), cx);
                    this.sync_model_select(window, cx);
                }
            },
        );

        let sub_session_thinking = cx.subscribe_in(
            &session_thinking_select,
            window,
            |this, _, event: &SelectEvent<Vec<ThinkingOption>>, window, cx| {
                if let SelectEvent::Confirm(Some(level)) = event {
                    this.thinking_level = *level;
                    this.persist_all_settings(cx);
                    this.sync_thinking_selects(window, cx);
                }
            },
        );

        let sub_permission_mode = cx.subscribe_in(
            &permission_mode_select,
            window,
            |this, _, event: &SelectEvent<Vec<PermissionModeOption>>, window, cx| {
                if let SelectEvent::Confirm(Some(mode)) = event {
                    let next_mode = if *mode == PermissionMode::Auto
                        && !this.classifier.is_configured()
                    {
                        PermissionMode::Ask
                    } else {
                        *mode
                    };
                    this.permission_mode = next_mode;
                    if next_mode != *mode {
                        this.sync_permission_mode_select(window, cx);
                    }
                    this.persist_all_settings(cx);
                }
            },
        );

        let sub_classifier_model = cx.subscribe_in(
            &classifier_model_select,
            window,
            |this, _, event: &SelectEvent<SearchableVec<ModelOption>>, window, cx| {
                if let SelectEvent::Confirm(Some((pid, mid))) = event {
                    if pid.is_empty() || mid.is_empty() {
                        this.classifier.provider_id = None;
                        this.classifier.model_id = None;
                        if this.permission_mode == PermissionMode::Auto {
                            this.permission_mode = PermissionMode::Ask;
                        }
                    } else {
                        this.classifier.provider_id = Some(pid.clone());
                        this.classifier.model_id = Some(mid.clone());
                    }
                    this.sync_permission_mode_select(window, cx);
                    this.persist_all_settings(cx);
                }
            },
        );

        let sub_theme = cx.subscribe_in(
            &theme_select,
            window,
            |this, _, event: &SelectEvent<Vec<ThemeOption>>, window, cx| {
                if let SelectEvent::Confirm(Some(theme_id)) = event {
                    this.theme_mode = theme_id.clone();
                    let mode = if theme_id == "light" {
                        ThemeMode::Light
                    } else {
                        ThemeMode::Dark
                    };
                    Theme::change(mode, Some(window), cx);
                    this.persist_all_settings(cx);
                }
            },
        );

        let sub_global_hotkey = cx.subscribe_in(
            &global_hotkey_select,
            window,
            |this, _, event: &SelectEvent<Vec<HotkeyOption>>, _, cx| {
                if let SelectEvent::Confirm(Some(preset)) = event {
                    this.global_hotkey = *preset;
                    update_global_hotkey(*preset);
                    this.persist_all_settings(cx);
                }
            },
        );

        let sub_v_model = cx.subscribe_in(
            &vertex_model_select,
            window,
            |this, _, event: &SelectEvent<SearchableVec<ModelOption>>, window, cx| {
                if let SelectEvent::Confirm(Some((_, mid))) = event {
                    this.vertex_provider.add_model(mid.clone());
                    this.persist_all_settings(cx);
                    this.sync_model_select(window, cx);
                }
            },
        );

        let sub_oa_model = cx.subscribe_in(
            &openai_model_select,
            window,
            |this, _, event: &SelectEvent<SearchableVec<ModelOption>>, window, cx| {
                if let SelectEvent::Confirm(Some((_, mid))) = event {
                    this.openai_provider.add_model(mid.clone());
                    this.persist_all_settings(cx);
                    this.sync_model_select(window, cx);
                }
            },
        );

        let sub_an_model = cx.subscribe_in(
            &anthropic_model_select,
            window,
            |this, _, event: &SelectEvent<SearchableVec<ModelOption>>, window, cx| {
                if let SelectEvent::Confirm(Some((_, mid))) = event {
                    this.anthropic_provider.add_model(mid.clone());
                    this.persist_all_settings(cx);
                    this.sync_model_select(window, cx);
                }
            },
        );

        let sub_sp_def_proj = cx.subscribe_in(
            &space_default_project_select,
            window,
            |this, _, event: &SelectEvent<SearchableVec<ProjectOption>>, _window, cx| {
                if matches!(event, SelectEvent::Confirm(_)) {
                    this.save_active_space_defaults(cx);
                }
            },
        );

        let sub_sp_def_model = cx.subscribe_in(
            &space_default_model_select,
            window,
            |this, _, event: &SelectEvent<SearchableVec<ModelOption>>, _window, cx| {
                if matches!(event, SelectEvent::Confirm(_)) {
                    this.save_active_space_defaults(cx);
                }
            },
        );

        let sub_sp_def_thinking = cx.subscribe_in(
            &space_default_thinking_select,
            window,
            |this, _, event: &SelectEvent<Vec<ThinkingOption>>, _window, cx| {
                if matches!(event, SelectEvent::Confirm(_)) {
                    this.save_active_space_defaults(cx);
                }
            },
        );

        let sub_ns_model = cx.subscribe(
            &new_session_model_select,
            |_this, _, event: &SelectEvent<SearchableVec<ModelOption>>, cx| {
                if matches!(event, SelectEvent::Confirm(_)) {
                    cx.notify();
                }
            },
        );

        let sub_space = cx.subscribe_in(
            &space_select,
            window,
            |this, _, event: &SelectEvent<Vec<SpaceOption>>, window, cx| {
                if let SelectEvent::Confirm(Some(space_id)) = event {
                    this.switch_space(space_id.clone(), window, cx);
                }
            },
        );

        let sub_new_space = cx.subscribe_in(
            &new_space_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.create_space_from_input(window, cx);
                }
            },
        );

        let sub_rename_space = cx.subscribe_in(
            &rename_space_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.commit_rename_space(window, cx);
                }
            },
        );

        // Bridge broadcast AgentEvents from Tokio -> GPUI foreground executor
        let (ev_tx, mut ev_rx) = futures_mpsc::unbounded::<AgentEvent>();
        let mut broadcast_rx = agent.subscribe();
        runtime.spawn(async move {
            loop {
                match broadcast_rx.recv().await {
                    Ok(ev) => {
                        if ev_tx.unbounded_send(ev).is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        cx.spawn(async move |this, cx| {
            while let Some(ev) = ev_rx.next().await {
                let _ = this.update(cx, |app, cx| {
                    app.handle_agent_event(ev, cx);
                });
            }
        })
        .detach();

        let mut initial_session_runs = HashMap::new();
        if let Some(ref s) = active_session {
            let pending = store.list_pending_messages(&s.id).unwrap_or_default();
            if !pending.is_empty() {
                initial_session_runs.insert(
                    s.id.clone(),
                    SessionRunState {
                        pending_messages: pending,
                        ..Default::default()
                    },
                );
            }
        }

        // Initialize the built-in Jarvis bot in the hidden root space
        let jarvis_candidate_models = Self::build_candidate_model_options(
            &vertex_provider,
            &openai_provider,
            &custom_openai,
            &anthropic_provider,
        );
        let (jarvis_def_provider, jarvis_def_model) = jarvis_candidate_models
            .first()
            .map(|o| o.value.clone())
            .unwrap_or_else(|| ("vertex".to_string(), "gemini-2.5-pro".to_string()));
        let jarvis_bot = store
            .ensure_builtin_jarvis_bot(
                jarvis_def_provider,
                jarvis_def_model,
                initial_thinking,
                data_dir.clone(),
            )
            .expect("failed to initialize built-in Jarvis bot");
        let jarvis_messages = store
            .load_messages(&jarvis_bot.session_id)
            .unwrap_or_default();
        let jarvis_composer_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 6)
                .placeholder("Ask Jarvis to manage spaces, models, bots, settings…")
        });
        let jarvis_question_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Type an answer and press Enter…")
        });
        let jarvis_model_ix = jarvis_candidate_models
            .iter()
            .position(|o| o.value.0 == jarvis_bot.provider_id && o.value.1 == jarvis_bot.model_id)
            .map(IndexPath::new)
            .or_else(|| {
                if jarvis_candidate_models.is_empty() {
                    None
                } else {
                    Some(IndexPath::new(0))
                }
            });
        let jarvis_model_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(jarvis_candidate_models),
                jarvis_model_ix,
                window,
                cx,
            )
        });

        let sub_jarvis_model = cx.subscribe_in(
            &jarvis_model_select,
            window,
            |this, _, event: &SelectEvent<SearchableVec<ModelOption>>, _window, cx| {
                if let SelectEvent::Confirm(Some((provider_id, model_id))) = event {
                    this.jarvis_bot.provider_id = provider_id.clone();
                    this.jarvis_bot.model_id = model_id.clone();
                    let _ = this.store.update_bot(&this.jarvis_bot);
                    cx.notify();
                }
            },
        );
        let sub_jarvis_q = cx.subscribe_in(
            &jarvis_question_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_jarvis_question_answer(window, cx);
                }
            },
        );

        // Subscribe to live state-change notifications from Jarvis admin tools
        let mut state_rx = state_changes_tx.subscribe();
        let (sc_tx, mut sc_rx) = futures_mpsc::unbounded::<JarvisStateChange>();
        runtime.spawn(async move {
            loop {
                match state_rx.recv().await {
                    Ok(change) => {
                        if sc_tx.unbounded_send(change).is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            while let Some(change) = sc_rx.next().await {
                let _ = this.update_in(cx, |app, window, cx| {
                    app.handle_jarvis_state_change(change, window, cx);
                });
            }
        })
        .detach();

        // Floating quick switcher selection loop (reveals main window only after user picks an item)
        let (quick_switcher_select_tx, mut quick_switcher_select_rx) =
            futures_mpsc::unbounded::<QuickSwitchTarget>();
        cx.spawn_in(window, async move |this, cx| {
            while let Some(target) = quick_switcher_select_rx.next().await {
                let _ = this.update_in(cx, |app, window, cx| {
                    app.floating_quick_switcher_window = None;
                    app.navigate_to_quick_switch_target(target, window, cx);
                    show_main_windows();
                });
            }
        })
        .detach();

        // System tray & global hotkey command loop
        cx.spawn_in(window, async move |this, cx| {
            while let Some(cmd) = tray_rx.next().await {
                let _ = this.update_in(cx, |app, window, cx| match cmd {
                    TrayCommand::ShowWindow => {
                        show_main_windows();
                    }
                    TrayCommand::OpenQuickSwitcher => {
                        app.open_floating_quick_switcher(cx);
                    }
                    TrayCommand::NewSession => {
                        app.open_new_session_view(window, cx);
                        show_main_windows();
                    }
                    TrayCommand::OpenSettings => {
                        app.active_view = ActiveView::Settings;
                        if app.settings_tab == SettingsTab::Stats {
                            app.refresh_stats_summary();
                        }
                        cx.notify();
                        show_main_windows();
                    }
                    TrayCommand::Quit => {
                        jarvis_core::remove_pid_file(&app.data_dir, std::process::id());
                        mark_allow_quit();
                        cx.quit();
                    }
                });
            }
        })
        .detach();

        // Background scheduler, bot inbox digest, idle bot auto-compaction, and graceful shutdown loop:
        // polls due one-shot, interval, and cron wake-ups every second,
        // checks `<data_dir>/jarvis.shutdown` every second,
        // checks due bot inbox digests every 5 seconds,
        // and checks idle bot sessions for auto-compaction every 60 seconds.
        let sched_store = store.clone();
        let shutdown_data_dir = data_dir.clone();
        let (sched_tx, mut sched_rx) = futures_mpsc::unbounded::<ScheduledTask>();
        let (inbox_tx, mut inbox_rx) = futures_mpsc::unbounded::<BotInboxWakeup>();
        let (pause_sched_tx, mut pause_sched_rx) = futures_mpsc::unbounded::<()>();
        let (autocompact_tx, mut autocompact_rx) = futures_mpsc::unbounded::<()>();
        let (shutdown_tx, mut shutdown_rx) = futures_mpsc::unbounded::<()>();
        runtime.spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut tick_count: u64 = 0;
            let current_pid = std::process::id();
            loop {
                ticker.tick().await;
                tick_count = tick_count.wrapping_add(1);
                if jarvis_core::has_graceful_shutdown_request(&shutdown_data_dir, current_pid)
                    && shutdown_tx.unbounded_send(()).is_err()
                {
                    return;
                }
                if (tick_count == 1 || tick_count % 5 == 0)
                    && pause_sched_tx.unbounded_send(()).is_err()
                {
                    return;
                }
                let now = chrono::Utc::now();
                if let Ok(due) = sched_store.claim_due_schedules(now) {
                    for task in due {
                        if sched_tx.unbounded_send(task).is_err() {
                            return;
                        }
                    }
                }
                if tick_count % 5 == 0 {
                    for wakeup in claim_due_digest_wakeups(&sched_store, now) {
                        if inbox_tx.unbounded_send(wakeup).is_err() {
                            return;
                        }
                    }
                }
                if tick_count % 60 == 0 && autocompact_tx.unbounded_send(()).is_err() {
                    return;
                }
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            while shutdown_rx.next().await.is_some() {
                let _ = this.update_in(cx, |app, _window, cx| {
                    let running_count = app
                        .session_runs
                        .values()
                        .filter(|r| r.is_running)
                        .count();
                    if running_count == 0 {
                        tracing::info!(
                            data_dir = %app.data_dir.display(),
                            "graceful shutdown requested and no active turns running; exiting"
                        );
                        jarvis_core::clear_graceful_shutdown_request(&app.data_dir);
                        jarvis_core::remove_pid_file(&app.data_dir, std::process::id());
                        mark_allow_quit();
                        cx.quit();
                    } else {
                        tracing::debug!(
                            running_count,
                            "graceful shutdown requested; waiting for active turns to finish"
                        );
                    }
                });
            }
        })
        .detach();
        cx.spawn_in(window, async move |this, cx| {
            while let Some(task) = sched_rx.next().await {
                let _ = this.update_in(cx, |app, _window, cx| {
                    app.handle_scheduled_wakeup(task, cx);
                });
            }
        })
        .detach();
        cx.spawn_in(window, async move |this, cx| {
            while let Some(wakeup) = inbox_rx.next().await {
                let _ = this.update_in(cx, |app, _window, cx| {
                    app.deliver_bot_inbox_wakeup(wakeup, cx);
                });
            }
        })
        .detach();
        cx.spawn_in(window, async move |this, cx| {
            while pause_sched_rx.next().await.is_some() {
                let _ = this.update_in(cx, |app, _window, cx| {
                    app.check_bot_working_hours(cx);
                });
            }
        })
        .detach();
        cx.spawn_in(window, async move |this, cx| {
            while autocompact_rx.next().await.is_some() {
                let _ = this.update_in(cx, |app, _window, cx| {
                    app.check_idle_bots_autocompact(cx);
                });
            }
        })
        .detach();

        let sub_new_issue = cx.subscribe_in(
            &new_issue_title_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.create_issue_from_input(window, cx);
                }
            },
        );

        let sub_composer_autocomplete = cx.subscribe_in(
            &composer_input,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => {
                    this.refresh_issue_autocomplete(IssueAutocompleteTarget::MainComposer, cx);
                }
                InputEvent::Blur => {
                    if this.issue_autocomplete.target
                        == Some(IssueAutocompleteTarget::MainComposer)
                    {
                        this.close_issue_autocomplete(false, cx);
                    }
                }
                _ => {}
            },
        );

        let sub_jarvis_composer_autocomplete = cx.subscribe_in(
            &jarvis_composer_input,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => {
                    this.refresh_issue_autocomplete(IssueAutocompleteTarget::JarvisComposer, cx);
                }
                InputEvent::Blur => {
                    if this.issue_autocomplete.target
                        == Some(IssueAutocompleteTarget::JarvisComposer)
                    {
                        this.close_issue_autocomplete(false, cx);
                    }
                }
                _ => {}
            },
        );

        let sub_issue_comment_autocomplete = cx.subscribe_in(
            &issue_comment_input,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => {
                    this.refresh_issue_autocomplete(IssueAutocompleteTarget::IssueComment, cx);
                }
                InputEvent::Blur => {
                    if this.issue_autocomplete.target
                        == Some(IssueAutocompleteTarget::IssueComment)
                    {
                        this.close_issue_autocomplete(false, cx);
                    }
                }
                _ => {}
            },
        );

        let app_menu_bar = AppMenuBar::new(cx);
        let sub_bounds = cx.observe_window_bounds(window, |_, _, cx| cx.notify());
        let known_paused_bots: HashSet<String> = store
            .list_all_bots()
            .unwrap_or_default()
            .into_iter()
            .filter(|b| b.paused)
            .map(|b| b.id)
            .collect();

        let all_space_issue_numbers = store.list_all_space_issue_numbers().unwrap_or_default();

        let mut app = Self {
            agent,
            store,
            metrics,
            data_dir,
            window_title,
            runtime,
            providers,
            vertex_provider,
            openai_provider,
            custom_openai,
            anthropic_provider,
            active_view: initial_view,
            stats_time_range: jarvis_core::MetricsTimeRange::Last7d,
            stats_space_id: None,
            stats_summary: jarvis_core::MetricsSummary::default(),
            settings_tab: SettingsTab::default(),
            revealed_providers: HashSet::new(),
            theme_mode: initial_theme,
            thinking_level: initial_thinking,
            permission_mode: initial_permission_mode,
            classifier: initial_classifier,
            archive_retention_days: initial_archive_retention_days,
            max_subagents_per_session: initial_max_subagents_per_session,
            spaces,
            active_space_id,
            space_select,
            projects,
            sessions,
            active_session,
            messages,
            active_subagent_session: None,
            subagent_messages: Vec::new(),
            subagent_scroll_handle: ScrollHandle::new(),
            subagent_panel_width: 460.0,
            resizing_subagent_panel: false,
            bots,
            active_bot,
            sessions_section_collapsed: false,
            bot_settings_open: false,
            bot_settings_tab: BotSettingsTab::General,
            bot_edit_name_input,
            bot_edit_icon: "🤖".to_string(),
            bot_working_hours_enabled: false,
            bot_working_hours_start_input,
            bot_working_hours_end_input,
            bot_working_hours_days: vec![1, 2, 3, 4, 5, 6, 7],
            bot_working_hours_state: HashMap::new(),
            known_paused_bots,
            bot_edit_agent_md_input,
            bot_agent_md_content: String::new(),
            bot_agent_md_editing: false,
            bot_memory_files: Vec::new(),
            bot_settings_feedback: None,
            bot_schedules: Vec::new(),
            bot_schedule_expanded_ids: HashSet::new(),
            bot_inbox_messages: Vec::new(),
            bot_inbox_unread_count: 0,
            bot_inbox_settings: None,
            bot_inbox_show_acked: false,
            bot_inbox_expanded_ids: HashSet::new(),
            bot_plugins: Vec::new(),
            bot_plugin_install_input,
            bot_mcp_servers: Vec::new(),
            bot_mcp_loading: false,
            space_plugins: initial_space_plugins,
            space_plugin_install_input,
            space_plugin_feedback: None,
            space_mcp_servers: Vec::new(),
            space_mcp_loading: false,
            mcp_manager,
            jarvis_bot,
            jarvis_panel_open: false,
            jarvis_messages,
            jarvis_scroll_handle: ScrollHandle::new(),
            jarvis_composer_input,
            jarvis_model_select,
            jarvis_question_input,
            issues,
            all_space_issue_numbers,
            selected_issue_id: None,
            selected_issue_comments: Vec::new(),
            selected_issue_links: Vec::new(),
            issue_show_bot_mentions: true,
            issue_desc_expanded: false,
            issue_comment_expanded_ids: HashSet::new(),
            issue_link_expanded_ids: HashSet::new(),
            issue_editing: false,
            issue_overlay_focus_handle: cx.focus_handle(),
            new_issue_title_input,
            issue_edit_title_input,
            issue_edit_desc_input,
            issue_comment_input,
            session_project_select,
            session_model_select,
            session_thinking_select,
            new_session_project_select,
            new_session_model_select,
            space_default_project_select,
            space_default_model_select,
            space_default_thinking_select,
            space_computer_control_apps_input,
            computer_control_permissions: check_computer_control_permissions(),
            computer_control_permission_prompt_open: false,
            session_runs: initial_session_runs,
            question_input,
            expanded_groups: HashSet::new(),
            expanded_items: HashSet::new(),
            expanded_event_notifications: HashSet::new(),
            message_collapse_overrides: HashMap::new(),
            app_menu_bar,
            app_focus_handle: cx.focus_handle(),
            chat_list_state: ListState::new(0, ListAlignment::Top, px(300.0)),
            cached_timeline: Vec::new(),
            cached_timeline_fingerprint: TimelineFingerprint::default(),
            pending_scroll_to_bottom: false,
            pending_scroll_to_message_id: None,
            highlighted_message_id: None,
            highlight_generation: 0,
            copied_session_id: false,
            usage_dropdown_open: false,
            copied_message: None,
            composer_input,
            issue_autocomplete: IssueAutocompleteState::default(),
            pending_attachments: Vec::new(),
            session_drafts: HashMap::new(),
            space_drafts: HashMap::new(),
            model_select,
            thinking_select,
            permission_mode_select,
            classifier_model_select,
            vertex_discovered_models: Vec::new(),
            vertex_discovery_started: false,
            openai_discovered_models: Vec::new(),
            openai_discovery_started: false,
            theme_select,
            global_hotkey: initial_global_hotkey,
            global_hotkey_select,
            vertex_model_select,
            openai_model_select,
            anthropic_model_select,
            vertex_project_input,
            vertex_location_input,
            vertex_adc_test_status: None,
            openai_base_url_input,
            openai_api_key_input,
            openai_test_status: None,
            anthropic_base_url_input,
            anthropic_api_key_input,
            new_space_input,
            renaming_space_id: None,
            rename_space_input,
            archive_retention_days_input,
            max_subagents_per_session_input,
            settings_feedback: None,
            floating_quick_switcher_window: None,
            quick_switcher_select_tx,
            last_tray_running_count: 0,
            _subscriptions: vec![
                sub_bounds,
                sub_q,
                sub_composer_autocomplete,
                sub_jarvis_composer_autocomplete,
                sub_issue_comment_autocomplete,
                sub_archive_retention,
                sub_max_subagents,
                sub_model,
                sub_thinking,
                sub_session_project,
                sub_session_model,
                sub_session_thinking,
                sub_permission_mode,
                sub_classifier_model,
                sub_theme,
                sub_global_hotkey,
                sub_v_model,
                sub_oa_model,
                sub_an_model,
                sub_space,
                sub_new_space,
                sub_rename_space,
                sub_sp_def_proj,
                sub_sp_def_model,
                sub_sp_def_thinking,
                sub_ns_model,
                sub_new_issue,
                sub_jarvis_model,
                sub_jarvis_q,
            ],
        };

        app.sync_space_defaults_ui(window, cx);
        app.sync_session_project_select(window, cx);
        app.maybe_start_vertex_discovery(window, cx);
        app.maybe_start_openai_discovery(window, cx);
        app.maybe_start_custom_openai_discovery(window, cx);
        app.emit_app_started_events(cx);
        app.refresh_active_bot_schedules();
        app.refresh_active_bot_inbox();
        app
    }

    fn build_vertex_options(
        vertex_provider: &VertexProvider,
        discovered: &[String],
    ) -> Vec<ModelOption> {
        let mut names = vertex_provider.current_config().models;
        for preset in VERTEX_CATALOG {
            let s = (*preset).to_string();
            if !names.contains(&s) {
                names.push(s);
            }
        }
        for m in discovered {
            if !names.contains(m) {
                names.push(m.clone());
            }
        }
        names
            .into_iter()
            .map(|m| ModelOption::new("vertex", m))
            .collect()
    }

    fn build_openai_options(
        openai_provider: &OpenAiCompatibleProvider,
        discovered: &[String],
    ) -> Vec<ModelOption> {
        let mut names = openai_provider.current_config().models;
        if discovered.is_empty() {
            for preset in OPENAI_CATALOG {
                let s = (*preset).to_string();
                if !names.contains(&s) {
                    names.push(s);
                }
            }
        } else {
            for m in discovered {
                if !names.contains(m) {
                    names.push(m.clone());
                }
            }
        }
        names
            .into_iter()
            .map(|m| ModelOption::new("openai", m))
            .collect()
    }

    fn build_anthropic_options(anthropic_provider: &AnthropicProvider) -> Vec<ModelOption> {
        let mut names = anthropic_provider.current_config().models;
        for preset in ANTHROPIC_CATALOG {
            let s = (*preset).to_string();
            if !names.contains(&s) {
                names.push(s);
            }
        }
        names
            .into_iter()
            .map(|m| ModelOption::new("anthropic", m))
            .collect()
    }

    fn build_custom_openai_options(
        provider: &OpenAiCompatibleProvider,
        discovered: &[String],
    ) -> Vec<ModelOption> {
        let cfg = provider.current_config();
        let mut names = cfg.models;
        for m in discovered {
            if !names.contains(m) {
                names.push(m.clone());
            }
        }
        names
            .into_iter()
            .map(|m| ModelOption::new_with_label(cfg.id.clone(), &cfg.name, m))
            .collect()
    }

    fn build_custom_openai_entry(
        provider: Arc<OpenAiCompatibleProvider>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> CustomOpenAiEntry {
        let cfg = provider.current_config();
        let id = cfg.id.clone();

        let name_input = cx.new(|cx| {
            let mut st = InputState::new(window, cx)
                .placeholder("Provider Name (e.g. Ollama, OpenRouter, oMLX)");
            st.set_value(cfg.name.clone(), window, cx);
            st
        });
        let base_url_input = cx.new(|cx| {
            let mut st = InputState::new(window, cx)
                .placeholder("Base URL (e.g. http://localhost:11434/v1)");
            st.set_value(cfg.base_url.clone(), window, cx);
            st
        });
        let api_key_input = cx.new(|cx| {
            let mut st = InputState::new(window, cx)
                .placeholder("API Key (optional for local servers)")
                .masked(true);
            if let Some(k) = &cfg.api_key {
                st.set_value(k.clone(), window, cx);
            }
            st
        });

        let catalog = Self::build_custom_openai_options(&provider, &[]);
        let model_select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(catalog), None, window, cx).searchable(true)
        });

        let pid_for_sub = id.clone();
        let model_sub = cx.subscribe_in(
            &model_select,
            window,
            move |this, _, event: &SelectEvent<SearchableVec<ModelOption>>, window, cx| {
                if let SelectEvent::Confirm(Some((_, mid))) = event {
                    if let Some(entry) = this.custom_openai.iter().find(|e| e.id == pid_for_sub) {
                        entry.provider.add_model(mid.clone());
                    }
                    this.persist_all_settings(cx);
                    this.sync_model_select(window, cx);
                }
            },
        );

        CustomOpenAiEntry {
            id,
            provider,
            name_input,
            base_url_input,
            api_key_input,
            model_select,
            discovered_models: Vec::new(),
            discovery_started: false,
            test_status: None,
            _model_sub: model_sub,
        }
    }

    fn is_custom_openai_config_ready(cfg: &OpenAiConfig) -> bool {
        !cfg.base_url.trim().is_empty()
    }

    /// Returns ONLY the specific candidate models added by the user across providers.
    fn build_candidate_model_options(
        vertex_provider: &VertexProvider,
        openai_provider: &OpenAiCompatibleProvider,
        custom_openai: &[CustomOpenAiEntry],
        anthropic_provider: &AnthropicProvider,
    ) -> Vec<ModelOption> {
        let v_cfg = vertex_provider.current_config();
        let oa_cfg = openai_provider.current_config();
        let an_cfg = anthropic_provider.current_config();

        let v_ready = !v_cfg.project_id.trim().is_empty();
        let oa_ready = oa_cfg
            .api_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty())
            || (!oa_cfg.base_url.trim().is_empty()
                && oa_cfg.base_url.trim().trim_end_matches('/') != "https://api.openai.com/v1");
        let an_ready = an_cfg
            .api_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty())
            || (!an_cfg.base_url.trim().is_empty()
                && an_cfg.base_url.trim().trim_end_matches('/') != "https://api.anthropic.com");
        let custom_cfgs: Vec<OpenAiConfig> = custom_openai
            .iter()
            .map(|e| e.provider.current_config())
            .collect();
        let any_custom_ready = custom_cfgs.iter().any(Self::is_custom_openai_config_ready);
        let any_ready = v_ready || oa_ready || an_ready || any_custom_ready;

        let mut all = Vec::new();
        if !any_ready || v_ready {
            for m in v_cfg.models {
                all.push(ModelOption::new("vertex", m));
            }
        }
        if !any_ready || oa_ready {
            for m in oa_cfg.models {
                all.push(ModelOption::new("openai", m));
            }
        }
        for cfg in custom_cfgs {
            if !any_ready || Self::is_custom_openai_config_ready(&cfg) {
                for m in cfg.models {
                    all.push(ModelOption::new_with_label(cfg.id.clone(), &cfg.name, m));
                }
            }
        }
        if !any_ready || an_ready {
            for m in an_cfg.models {
                all.push(ModelOption::new("anthropic", m));
            }
        }
        all
    }

    fn sync_model_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let v_catalog =
            Self::build_vertex_options(&self.vertex_provider, &self.vertex_discovered_models);
        let oa_catalog =
            Self::build_openai_options(&self.openai_provider, &self.openai_discovered_models);
        let an_catalog = Self::build_anthropic_options(&self.anthropic_provider);
        let candidate_models = Self::build_candidate_model_options(
            &self.vertex_provider,
            &self.openai_provider,
            &self.custom_openai,
            &self.anthropic_provider,
        );

        let selected_ix = self.active_session.as_ref().and_then(|s| {
            candidate_models
                .iter()
                .position(|o| o.value.0 == s.provider_id && o.value.1 == s.model_id)
                .map(IndexPath::new)
        });

        self.model_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(candidate_models.clone()), window, cx);
            if let Some(ix) = selected_ix {
                state.set_selected_index(Some(ix), window, cx);
            }
        });
        self.session_model_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(candidate_models.clone()), window, cx);
            if let Some(ix) = selected_ix {
                state.set_selected_index(Some(ix), window, cx);
            }
        });
        self.new_session_model_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(candidate_models.clone()), window, cx);
        });
        let jarvis_selected_ix = candidate_models
            .iter()
            .position(|o| {
                o.value.0 == self.jarvis_bot.provider_id && o.value.1 == self.jarvis_bot.model_id
            })
            .map(IndexPath::new);
        self.jarvis_model_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(candidate_models.clone()), window, cx);
            if let Some(ix) = jarvis_selected_ix {
                state.set_selected_index(Some(ix), window, cx);
            }
        });
        self.space_default_model_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(candidate_models.clone()), window, cx);
        });
        let mut classifier_model_opts = vec![ModelOption {
            value: (String::new(), String::new()),
            label: SharedString::from("None (disabled)"),
        }];
        classifier_model_opts.extend(candidate_models.iter().cloned());
        let classifier_model_ix = match (
            self.classifier.provider_id.as_deref(),
            self.classifier.model_id.as_deref(),
        ) {
            (Some(pid), Some(mid)) if !pid.is_empty() && !mid.is_empty() => classifier_model_opts
                .iter()
                .position(|o| o.value.0 == pid && o.value.1 == mid)
                .map(IndexPath::new)
                .or(Some(IndexPath::new(0))),
            _ => Some(IndexPath::new(0)),
        };
        self.classifier_model_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(classifier_model_opts), window, cx);
            state.set_selected_index(classifier_model_ix, window, cx);
        });
        self.sync_permission_mode_select(window, cx);
        self.vertex_model_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(v_catalog), window, cx);
        });
        self.openai_model_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(oa_catalog), window, cx);
        });
        for entry in &self.custom_openai {
            let custom_catalog =
                Self::build_custom_openai_options(&entry.provider, &entry.discovered_models);
            entry.model_select.update(cx, |state, cx| {
                state.set_items(SearchableVec::new(custom_catalog), window, cx);
            });
        }
        self.anthropic_model_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(an_catalog), window, cx);
        });
        self.sync_space_defaults_ui(window, cx);
    }

    fn sync_project_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_projects();
        let opts: Vec<ProjectOption> = self.projects.iter().map(ProjectOption::from_meta).collect();
        self.session_project_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(opts.clone()), window, cx);
        });
        self.new_session_project_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(opts.clone()), window, cx);
        });
        self.space_default_project_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(opts), window, cx);
        });
        self.sync_space_defaults_ui(window, cx);
        self.sync_session_project_select(window, cx);
    }

    fn sync_session_project_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected_ix = self.active_session.as_ref().and_then(|session| {
            session
                .project_id
                .as_ref()
                .and_then(|pid| self.projects.iter().position(|p| &p.id == pid))
                .or_else(|| {
                    self.projects
                        .iter()
                        .position(|p| p.path == session.working_dir)
                })
                .map(IndexPath::new)
        });
        self.session_project_select.update(cx, |state, cx| {
            state.set_selected_index(selected_ix, window, cx);
        });
    }

    fn sync_thinking_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let thinking_ix = ThinkingLevel::all()
            .iter()
            .position(|t| *t == self.thinking_level)
            .map(IndexPath::new);
        self.thinking_select.update(cx, |state, cx| {
            state.set_selected_index(thinking_ix, window, cx);
        });
        self.session_thinking_select.update(cx, |state, cx| {
            state.set_selected_index(thinking_ix, window, cx);
        });
    }

    fn update_active_session_project(&mut self, project_id: String, cx: &mut Context<Self>) {
        let Some(project) = self.projects.iter().find(|p| p.id == project_id).cloned() else {
            return;
        };
        if let Some(session) = &mut self.active_session {
            session.project_id = Some(project.id.clone());
            session.working_dir = project.path.clone();
            let _ = self.store.update_session_project(
                &session.id,
                Some(&project.id),
                &project.path,
            );
            self.refresh_sessions();
        }
        cx.notify();
    }

    fn active_space(&self) -> Option<&SpaceMeta> {
        self.spaces.iter().find(|s| s.id == self.active_space_id)
    }

    fn sync_space_defaults_ui(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(space) = self.active_space().cloned() else {
            return;
        };
        let candidates = Self::build_candidate_model_options(
            &self.vertex_provider,
            &self.openai_provider,
            &self.custom_openai,
            &self.anthropic_provider,
        );

        let proj_ix = space.default_project_id.as_ref().and_then(|pid| {
            self.projects
                .iter()
                .position(|p| &p.id == pid)
                .map(IndexPath::new)
        });
        self.space_default_project_select.update(cx, |state, cx| {
            state.set_selected_index(proj_ix, window, cx);
        });

        let model_ix = match (&space.default_provider_id, &space.default_model_id) {
            (Some(p), Some(m)) => candidates
                .iter()
                .position(|o| &o.value.0 == p && &o.value.1 == m)
                .map(IndexPath::new),
            _ => None,
        };
        self.space_default_model_select.update(cx, |state, cx| {
            state.set_selected_index(model_ix, window, cx);
        });

        let thinking_ix = space.default_thinking_level.and_then(|lvl| {
            ThinkingLevel::all()
                .iter()
                .position(|t| *t == lvl)
                .map(IndexPath::new)
        });
        self.space_default_thinking_select.update(cx, |state, cx| {
            state.set_selected_index(thinking_ix, window, cx);
        });
        let allowed_apps_text = space.computer_control_allowed_apps.join(", ");
        self.space_computer_control_apps_input
            .update(cx, |input, cx| {
                input.set_value(allowed_apps_text, window, cx);
            });
        self.computer_control_permissions = check_computer_control_permissions();
        self.computer_control_permission_prompt_open = false;
    }

    fn save_active_space_defaults(&mut self, cx: &mut Context<Self>) {
        let default_project_id = self
            .space_default_project_select
            .read(cx)
            .selected_value()
            .cloned();
        let (default_provider_id, default_model_id) = match self
            .space_default_model_select
            .read(cx)
            .selected_value()
            .cloned()
        {
            Some((p, m)) => (Some(p), Some(m)),
            None => (None, None),
        };
        let default_thinking_level = self
            .space_default_thinking_select
            .read(cx)
            .selected_value()
            .copied();

        let _ = self.store.update_space_defaults(
            &self.active_space_id,
            default_provider_id,
            default_model_id,
            default_thinking_level,
            default_project_id,
        );
        self.spaces = self.store.list_spaces().unwrap_or_default();
        self.settings_feedback = Some("Updated space defaults".to_string());
        cx.notify();
    }

    fn refresh_computer_control_permissions(&mut self, cx: &mut Context<Self>) {
        self.computer_control_permissions = check_computer_control_permissions();
        if self.computer_control_permissions.all_granted() {
            self.computer_control_permission_prompt_open = false;
        }
        cx.notify();
    }

    fn toggle_active_space_computer_control(&mut self, cx: &mut Context<Self>) {
        let current = self
            .active_space()
            .map(|s| s.computer_control_enabled)
            .unwrap_or(false);
        if current {
            match self
                .store
                .set_space_computer_control(&self.active_space_id, false)
            {
                Ok(_) => {
                    self.spaces = self.store.list_spaces().unwrap_or_default();
                    self.computer_control_permission_prompt_open = false;
                    self.settings_feedback =
                        Some("Disabled Computer Control for this space".to_string());
                }
                Err(err) => {
                    self.settings_feedback =
                        Some(format!("Failed to update Computer Control setting: {err}"));
                }
            }
            cx.notify();
            return;
        }

        // Enabling Computer Control: verify live macOS permissions first.
        // Never leave the space enabled unless both Screen Recording & Accessibility pass.
        match enable_space_computer_control(&self.store, &self.active_space_id, true) {
            Ok(EnableComputerControlOutcome::Enabled { permissions }) => {
                self.computer_control_permissions = permissions;
                self.computer_control_permission_prompt_open = false;
                self.spaces = self.store.list_spaces().unwrap_or_default();
                self.settings_feedback =
                    Some("Enabled Computer Control for this space".to_string());
            }
            Ok(EnableComputerControlOutcome::DeniedMissingPermissions { permissions, .. }) => {
                self.computer_control_permissions = permissions;
                self.computer_control_permission_prompt_open = true;
                self.spaces = self.store.list_spaces().unwrap_or_default();
                self.settings_feedback = Some(if !permissions.supported {
                    "Computer Control is currently supported only on macOS.".to_string()
                } else {
                    format!(
                        "Computer Control kept disabled: missing macOS {} permission.",
                        permissions.missing_labels().join(" & ")
                    )
                });
            }
            Err(err) => {
                self.settings_feedback =
                    Some(format!("Failed to update Computer Control setting: {err}"));
            }
        }
        cx.notify();
    }

    fn recheck_and_enable_active_space_computer_control(&mut self, cx: &mut Context<Self>) {
        match enable_space_computer_control(&self.store, &self.active_space_id, false) {
            Ok(EnableComputerControlOutcome::Enabled { permissions }) => {
                self.computer_control_permissions = permissions;
                self.computer_control_permission_prompt_open = false;
                self.spaces = self.store.list_spaces().unwrap_or_default();
                self.settings_feedback = Some(
                    "Permissions verified — enabled Computer Control for this space".to_string(),
                );
            }
            Ok(EnableComputerControlOutcome::DeniedMissingPermissions { permissions, .. }) => {
                self.computer_control_permissions = permissions;
                self.computer_control_permission_prompt_open = true;
                self.spaces = self.store.list_spaces().unwrap_or_default();
                self.settings_feedback = Some(if !permissions.supported {
                    "Computer Control is currently supported only on macOS.".to_string()
                } else {
                    format!(
                        "Still missing macOS {} permission. Grant access in System Settings (and restart Jarvis if you just enabled Screen Recording).",
                        permissions.missing_labels().join(" & ")
                    )
                });
            }
            Err(err) => {
                self.settings_feedback =
                    Some(format!("Failed to verify Computer Control permissions: {err}"));
            }
        }
        cx.notify();
    }

    fn dismiss_computer_control_permission_prompt(&mut self, cx: &mut Context<Self>) {
        self.computer_control_permission_prompt_open = false;
        cx.notify();
    }

    fn restart_jarvis(&mut self, cx: &mut Context<Self>) {
        if let Ok(exe) = std::env::current_exe() {
            let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
            #[cfg(target_os = "macos")]
            {
                // If running inside a macOS .app bundle with no custom CLI args, relaunch via
                // LaunchServices (`open -n`) so macOS refreshes TCC permission tokens cleanly.
                let bundle_path = exe
                    .parent()
                    .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("MacOS"))
                    .and_then(|p| p.parent())
                    .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("Contents"))
                    .and_then(|p| p.parent())
                    .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("app"));
                if let Some(bundle) = bundle_path
                    && args.is_empty()
                {
                    let _ = std::process::Command::new("open")
                        .arg("-n")
                        .arg(bundle)
                        .spawn();
                    cx.quit();
                    return;
                }
            }
            let _ = std::process::Command::new(&exe).args(&args).spawn();
        }
        cx.quit();
    }

    fn save_active_space_computer_control_apps(&mut self, cx: &mut Context<Self>) {
        let raw = self
            .space_computer_control_apps_input
            .read(cx)
            .value()
            .to_string();
        let apps: Vec<String> = raw
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        match self
            .store
            .set_space_computer_control_allowed_apps(&self.active_space_id, apps.clone())
        {
            Ok(_) => {
                self.spaces = self.store.list_spaces().unwrap_or_default();
                self.settings_feedback = Some(if apps.is_empty() {
                    "Computer Control app allowlist cleared (all apps permitted)".to_string()
                } else {
                    format!(
                        "Restricted Computer Control to apps matching: {}",
                        apps.join(", ")
                    )
                });
            }
            Err(err) => {
                self.settings_feedback =
                    Some(format!("Failed to save Computer Control allowlist: {err}"));
            }
        }
        cx.notify();
    }

    fn open_new_session_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.create_session_with_space_defaults(
            self.active_space_id.clone(),
            String::new(),
            Vec::new(),
            window,
            cx,
        );
    }

    fn open_image_preview(
        &mut self,
        path: PathBuf,
        filename: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title(filename.clone())
                .max_w(px(980.0))
                .overlay_closable(true)
                .child(
                    div().flex().items_center().justify_center().child(
                        img(path.clone())
                            .max_w(px(920.0))
                            .max_h(px(620.0))
                            .object_fit(ObjectFit::Contain),
                    ),
                )
        });
    }

    fn request_delete(
        &mut self,
        action: PendingDelete,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = action.title().to_string();
        let description = action.description();
        let confirm_label = action.confirm_label().to_string();
        let view = cx.entity().clone();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let action = action.clone();
            let view = view.clone();
            dialog
                .confirm()
                .title(title.clone())
                .description(description.clone())
                .ok_text(confirm_label.clone())
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("Cancel")
                .on_ok(move |_, window, cx| {
                    view.update(cx, |this, cx| {
                        this.execute_delete(action.clone(), window, cx);
                    });
                    true
                })
        });
    }

    fn execute_delete(
        &mut self,
        action: PendingDelete,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            PendingDelete::Model {
                provider_id,
                model_id,
            } => self.remove_candidate_model(&provider_id, &model_id, window, cx),
            PendingDelete::CustomProvider { provider_id, .. } => {
                self.delete_custom_openai_provider(&provider_id, window, cx)
            }
            PendingDelete::Space { space_id, .. } => self.delete_space(space_id, window, cx),
            PendingDelete::Project { project_id, .. } => {
                self.delete_project(&project_id, window, cx)
            }
            PendingDelete::Session { session_id, .. } => self.delete_session(session_id, window, cx),
            PendingDelete::Issue { issue_id, .. } => self.delete_issue(issue_id, cx),
        }
    }

    fn remove_candidate_model(
        &mut self,
        provider_id: &str,
        model_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match provider_id {
            "vertex" => self.vertex_provider.remove_model(model_id),
            "openai" => self.openai_provider.remove_model(model_id),
            "anthropic" => self.anthropic_provider.remove_model(model_id),
            other => {
                if let Some(entry) = self.custom_openai.iter().find(|e| e.id == other) {
                    entry.provider.remove_model(model_id);
                }
            }
        }
        self.persist_all_settings(cx);
        self.sync_model_select(window, cx);
    }

    fn add_custom_openai_provider(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut n = self.custom_openai.len() + 2;
        let mut id = format!("openai-custom-{n}");
        while self.custom_openai.iter().any(|e| e.id == id) {
            n += 1;
            id = format!("openai-custom-{n}");
        }
        let cfg = OpenAiConfig {
            id: id.clone(),
            name: format!("OpenAI Compatible {n}"),
            base_url: String::new(),
            api_key: None,
            models: Vec::new(),
        };
        let provider = Arc::new(OpenAiCompatibleProvider::new(cfg));
        self.providers.register(provider.clone());
        let entry = Self::build_custom_openai_entry(provider, window, cx);
        self.custom_openai.push(entry);
        self.persist_all_settings(cx);
        self.sync_model_select(window, cx);
        cx.notify();
    }

    fn delete_custom_openai_provider(
        &mut self,
        provider_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.providers.unregister(provider_id);
        self.custom_openai.retain(|e| e.id != provider_id);
        self.persist_all_settings(cx);
        self.sync_model_select(window, cx);
        cx.notify();
    }

    fn maybe_start_vertex_discovery(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.vertex_discovery_started {
            return;
        }
        let cfg = self.vertex_provider.current_config();
        if cfg.project_id.trim().is_empty() {
            return;
        }
        self.vertex_discovery_started = true;

        let (tx, mut rx) = futures_mpsc::unbounded::<Vec<String>>();
        let provider = self.vertex_provider.clone();
        self.runtime.spawn(async move {
            if let Ok(models) = provider.fetch_available_models().await {
                let _ = tx.unbounded_send(models);
            }
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Some(models) = rx.next().await {
                let _ = this.update_in(cx, |app, window, cx| {
                    app.vertex_discovered_models = models;
                    app.sync_model_select(window, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn maybe_start_openai_discovery(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.openai_discovery_started || !self.is_openai_configured() {
            return;
        }
        self.openai_discovery_started = true;

        let (tx, mut rx) = futures_mpsc::unbounded::<Vec<String>>();
        let provider = self.openai_provider.clone();
        self.runtime.spawn(async move {
            if let Ok(models) = provider.fetch_available_models().await {
                if !models.is_empty() {
                    let _ = tx.unbounded_send(models);
                }
            }
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Some(models) = rx.next().await {
                let _ = this.update_in(cx, |app, window, cx| {
                    app.openai_discovered_models = models;
                    app.sync_model_select(window, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn maybe_start_custom_openai_discovery(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut to_fetch: Vec<(String, Arc<OpenAiCompatibleProvider>)> = Vec::new();
        for entry in &mut self.custom_openai {
            if entry.discovery_started {
                continue;
            }
            let cfg = entry.provider.current_config();
            if !Self::is_custom_openai_config_ready(&cfg) {
                continue;
            }
            entry.discovery_started = true;
            to_fetch.push((entry.id.clone(), entry.provider.clone()));
        }

        for (pid, provider) in to_fetch {
            let (tx, mut rx) = futures_mpsc::unbounded::<Vec<String>>();
            self.runtime.spawn(async move {
                if let Ok(models) = provider.fetch_available_models().await {
                    if !models.is_empty() {
                        let _ = tx.unbounded_send(models);
                    }
                }
            });

            cx.spawn_in(window, async move |this, cx| {
                if let Some(models) = rx.next().await {
                    let _ = this.update_in(cx, |app, window, cx| {
                        if let Some(entry) = app.custom_openai.iter_mut().find(|e| e.id == pid) {
                            entry.discovered_models = models;
                        }
                        app.sync_model_select(window, cx);
                        cx.notify();
                    });
                }
            })
            .detach();
        }
    }

    fn refresh_sessions(&mut self) {
        self.sessions = self
            .store
            .list_sessions_in_space(&self.active_space_id)
            .unwrap_or_default();
        if let Some(active) = &self.active_session {
            if let Some(updated) = self.sessions.iter().find(|s| s.id == active.id) {
                self.active_session = Some(updated.clone());
            } else if self
                .active_bot
                .as_ref()
                .map(|b| b.session_id.as_str())
                == Some(active.id.as_str())
                || active.id.starts_with("bot-")
            {
                if let Ok(Some(updated)) = self.store.get_session(&active.id) {
                    self.active_session = Some(updated);
                }
            } else {
                self.active_session = self.sessions.first().cloned();
            }
        }
    }

    fn refresh_projects(&mut self) {
        self.projects = self.store.list_projects().unwrap_or_default();
    }

    fn sync_space_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.spaces = self.store.list_spaces().unwrap_or_default();
        let opts: Vec<SpaceOption> = self.spaces.iter().map(SpaceOption::from_meta).collect();
        let ix = self
            .spaces
            .iter()
            .position(|s| s.id == self.active_space_id)
            .map(IndexPath::new)
            .or(Some(IndexPath::new(0)));
        self.space_select.update(cx, |state, cx| {
            state.set_items(opts, window, cx);
            state.set_selected_index(ix, window, cx);
        });
    }

    fn persist_last_space(&self) {
        let mut settings = AppSettings::load(&self.data_dir);
        settings.last_space_id = Some(self.active_space_id.clone());
        let _ = settings.save(&self.data_dir);
    }

    fn save_active_session_draft(&mut self, cx: &Context<Self>) {
        let Some(session_id) = self.active_session.as_ref().map(|s| s.id.clone()) else {
            return;
        };
        let draft = SessionDraft {
            composer_text: self.composer_input.read(cx).value().to_string(),
            pending_attachments: self.pending_attachments.clone(),
            question_text: self.question_input.read(cx).value().to_string(),
        };
        if draft.is_empty() {
            self.session_drafts.remove(&session_id);
        } else {
            self.session_drafts.insert(session_id, draft);
        }
    }

    fn load_active_session_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let draft = self
            .active_session
            .as_ref()
            .and_then(|s| self.session_drafts.get(&s.id))
            .cloned()
            .unwrap_or_default();
        self.composer_input
            .update(cx, |s, cx| s.set_value(draft.composer_text, window, cx));
        self.pending_attachments = draft.pending_attachments;
        self.question_input
            .update(cx, |s, cx| s.set_value(draft.question_text, window, cx));
    }

    fn save_active_space_draft(&mut self, cx: &Context<Self>) {
        let draft = SpaceDraft {
            new_issue_title: self.new_issue_title_input.read(cx).value().to_string(),
            last_active_bot_id: self.active_bot.as_ref().map(|b| b.id.clone()),
            last_active_session_id: if self.active_bot.is_none() {
                self.active_session.as_ref().map(|s| s.id.clone())
            } else {
                None
            },
        };
        self.space_drafts.insert(self.active_space_id.clone(), draft);
    }

    fn load_active_space_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let draft = self
            .space_drafts
            .get(&self.active_space_id)
            .cloned()
            .unwrap_or_default();
        self.new_issue_title_input
            .update(cx, |s, cx| s.set_value(draft.new_issue_title, window, cx));
    }

    fn ensure_space_bot_for(&self, space_id: &str) -> Option<BotMeta> {
        let (provider_id, model_id) = self.resolve_space_default_model(space_id);
        let default_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        self.store
            .ensure_space_bot(
                space_id,
                provider_id,
                model_id,
                self.thinking_level,
                default_cwd,
            )
            .ok()
    }

    fn switch_space(&mut self, space_id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_space_id == space_id {
            return;
        }
        self.save_active_session_draft(cx);
        self.save_active_space_draft(cx);

        self.active_space_id = space_id;
        self.persist_last_space();
        self.space_plugin_feedback = None;
        self.refresh_active_space_plugins(false, cx);
        let _ = self.ensure_space_bot_for(&self.active_space_id);
        self.sessions = self
            .store
            .list_sessions_in_space(&self.active_space_id)
            .unwrap_or_default();
        self.bots = self
            .store
            .list_bots_in_space(&self.active_space_id)
            .unwrap_or_default();
        self.issues = self
            .store
            .list_issues_in_space(&self.active_space_id)
            .unwrap_or_default();
        self.reset_bot_settings_state();
        self.bot_schedules.clear();
        self.clear_active_bot_inbox();
        self.selected_issue_id = None;
        self.selected_issue_comments.clear();
        self.selected_issue_links.clear();
        self.reset_issue_overlay_ui_state();
        self.issue_editing = false;

        // Restore the last active bot or session in this space if it still exists;
        // otherwise default to the space's manager bot.
        let saved_space_draft = self.space_drafts.get(&self.active_space_id).cloned();
        let restored_bot = saved_space_draft
            .as_ref()
            .and_then(|d| d.last_active_bot_id.as_deref())
            .and_then(|bid| self.bots.iter().find(|b| b.id == bid).cloned())
            .or_else(|| {
                let has_saved_session = saved_space_draft
                    .as_ref()
                    .and_then(|d| d.last_active_session_id.as_deref())
                    .map(|sid| self.sessions.iter().any(|s| s.id == sid))
                    .unwrap_or(false);
                if !has_saved_session {
                    self.bots.first().cloned()
                } else {
                    None
                }
            })
            .and_then(|bot| {
                self.store
                    .get_session(&bot.session_id)
                    .ok()
                    .flatten()
                    .map(|sess| (bot, sess))
            });

        if let Some((bot, sess)) = restored_bot {
            self.active_bot = Some(bot);
            self.active_session = Some(sess);
            self.refresh_active_bot_schedules();
            self.refresh_active_bot_inbox();
            if self.active_view == ActiveView::Chat {
                self.active_view = ActiveView::Bot;
            }
        } else {
            self.active_bot = None;
            self.active_session = saved_space_draft
                .as_ref()
                .and_then(|d| d.last_active_session_id.as_deref())
                .and_then(|sid| self.sessions.iter().find(|s| s.id == sid).cloned())
                .or_else(|| self.sessions.first().cloned());
            if self.active_view == ActiveView::Bot {
                self.active_view = ActiveView::Chat;
            }
        }

        self.messages = self
            .active_session
            .as_ref()
            .and_then(|s| self.store.load_messages(&s.id).ok())
            .unwrap_or_default();
        self.expanded_groups.clear();
        self.expanded_items.clear();
        self.message_collapse_overrides.clear();
        self.load_active_space_draft(window, cx);
        self.load_active_session_draft(window, cx);
        self.sync_model_select(window, cx);
        self.sync_space_select(window, cx);
        self.sync_space_defaults_ui(window, cx);
        self.sync_session_project_select(window, cx);
        self.scroll_chat_to_bottom();
        cx.notify();
    }

    fn switch_space_by_offset(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let len = self.spaces.len();
        if len <= 1 {
            return;
        }
        let current_ix = self
            .spaces
            .iter()
            .position(|s| s.id == self.active_space_id)
            .unwrap_or(0);
        let next_ix = (current_ix as isize + delta).rem_euclid(len as isize) as usize;
        if let Some(target) = self.spaces.get(next_ix) {
            self.switch_space(target.id.clone(), window, cx);
        }
    }

    fn switch_space_by_index(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = self.spaces.get(index) {
            self.switch_space(target.id.clone(), window, cx);
        }
    }

    fn create_space_from_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.new_space_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            return;
        }
        if let Ok(space) = self.store.create_space(name) {
            self.new_space_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            let _ = self.ensure_space_bot_for(&space.id);
            self.save_active_session_draft(cx);
            self.save_active_space_draft(cx);
            self.active_space_id = space.id.clone();
            self.persist_last_space();
            self.sync_space_select(window, cx);
            self.sync_space_defaults_ui(window, cx);
            self.sessions = self
                .store
                .list_sessions_in_space(&self.active_space_id)
                .unwrap_or_default();
            self.bots = self
                .store
                .list_bots_in_space(&self.active_space_id)
                .unwrap_or_default();
            self.issues = self
                .store
                .list_issues_in_space(&self.active_space_id)
                .unwrap_or_default();
            self.selected_issue_id = None;
            self.selected_issue_comments.clear();
            self.selected_issue_links.clear();
            self.reset_issue_overlay_ui_state();
            self.issue_editing = false;
            if let Some(space_bot) = self.bots.first().cloned() {
                self.active_bot = Some(space_bot.clone());
                self.active_session = self.store.get_session(&space_bot.session_id).ok().flatten();
                self.active_view = ActiveView::Bot;
            } else {
                self.active_bot = None;
                self.active_session = self.sessions.first().cloned();
            }
            self.messages.clear();
            self.load_active_space_draft(window, cx);
            self.load_active_session_draft(window, cx);
            self.settings_feedback = Some(format!("Created space \"{}\"", space.name));
            cx.notify();
        }
    }

    fn start_rename_space(
        &mut self,
        space_id: String,
        current_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.renaming_space_id = Some(space_id);
        self.rename_space_input.update(cx, |s, cx| {
            s.set_value(current_name, window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    fn cancel_rename_space(&mut self, cx: &mut Context<Self>) {
        self.renaming_space_id = None;
        cx.notify();
    }

    fn commit_rename_space(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(space_id) = self.renaming_space_id.clone() else {
            return;
        };
        let name = self.rename_space_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.settings_feedback = Some("Space name cannot be empty".to_string());
            cx.notify();
            return;
        }
        match self.store.rename_space(&space_id, name) {
            Ok(space) => {
                self.renaming_space_id = None;
                self.sync_space_select(window, cx);
                self.settings_feedback = Some(format!("Renamed space to \"{}\"", space.name));
                cx.notify();
            }
            Err(err) => {
                self.settings_feedback = Some(err.to_string());
                cx.notify();
            }
        }
    }

    fn delete_space(&mut self, space_id: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(err) = self.store.delete_space(&space_id) {
            self.settings_feedback = Some(err.to_string());
            cx.notify();
            return;
        }
        if self.renaming_space_id.as_deref() == Some(space_id.as_str()) {
            self.renaming_space_id = None;
        }
        self.space_drafts.remove(&space_id);
        self.spaces = self.store.list_spaces().unwrap_or_default();
        if self.active_space_id == space_id {
            if let Some(first) = self.spaces.first() {
                self.active_space_id = first.id.clone();
            }
            self.persist_last_space();
            self.sessions = self
                .store
                .list_sessions_in_space(&self.active_space_id)
                .unwrap_or_default();
            self.bots = self
                .store
                .list_bots_in_space(&self.active_space_id)
                .unwrap_or_default();
            self.issues = self
                .store
                .list_issues_in_space(&self.active_space_id)
                .unwrap_or_default();
            self.active_bot = None;
            self.selected_issue_id = None;
            self.selected_issue_comments.clear();
            self.selected_issue_links.clear();
            self.reset_issue_overlay_ui_state();
            self.issue_editing = false;
            self.active_session = self.sessions.first().cloned();
            self.messages = self
                .active_session
                .as_ref()
                .and_then(|s| self.store.load_messages(&s.id).ok())
                .unwrap_or_default();
            self.load_active_space_draft(window, cx);
            self.load_active_session_draft(window, cx);
            self.scroll_chat_to_bottom();
        }
        self.sync_space_select(window, cx);
        self.sync_space_defaults_ui(window, cx);
        cx.notify();
    }

    fn pick_new_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select a local project folder".into()),
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await {
                if let Some(dir) = paths.into_iter().next() {
                    let _ = this.update_in(cx, |app, window, cx| {
                        if let Ok(proj) = app.store.create_project(None, dir) {
                            app.sync_project_selects(window, cx);
                            if let Some(ix) = app.projects.iter().position(|p| p.id == proj.id) {
                                app.new_session_project_select.update(cx, |s, cx| {
                                    s.set_selected_index(Some(IndexPath::new(ix)), window, cx);
                                });
                                if app.active_view == ActiveView::Chat
                                    && app.active_session.is_some()
                                {
                                    app.session_project_select.update(cx, |s, cx| {
                                        s.set_selected_index(Some(IndexPath::new(ix)), window, cx);
                                    });
                                    app.update_active_session_project(proj.id.clone(), cx);
                                }
                            }
                            app.settings_feedback = Some(format!(
                                "Added project \"{}\" ({})",
                                proj.name,
                                proj.path.display()
                            ));
                            cx.notify();
                        }
                    });
                }
            }
        })
        .detach();
    }

    fn delete_project(&mut self, project_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.store.delete_project(project_id);
        self.spaces = self.store.list_spaces().unwrap_or_default();
        self.sync_project_selects(window, cx);
        cx.notify();
    }

    fn select_session(&mut self, session_id: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Ok(Some(meta)) = self.store.get_session(&session_id) {
            let switching_session = self
                .active_session
                .as_ref()
                .map(|s| s.id.as_str())
                != Some(meta.id.as_str());
            if switching_session {
                self.save_active_session_draft(cx);
            }
            self.messages = self.store.load_messages(&session_id).unwrap_or_default();
            let pending = self
                .store
                .list_pending_messages(&session_id)
                .unwrap_or_default();
            let trailing_notices = self
                .store
                .load_trailing_notices(&session_id)
                .unwrap_or_default();
            if !pending.is_empty()
                || !trailing_notices.is_empty()
                || self.session_runs.contains_key(&session_id)
            {
                let run = self.session_runs.entry(session_id.clone()).or_default();
                run.pending_messages = pending;
                if !run.is_running && run.notices.is_empty() && !trailing_notices.is_empty() {
                    run.notices = trailing_notices;
                }
            }
            self.active_bot = None;
            self.reset_bot_settings_state();
            self.bot_schedules.clear();
            self.clear_active_bot_inbox();
            if self
                .active_subagent_session
                .as_ref()
                .and_then(|s| s.parent_session_id.as_deref())
                != Some(meta.id.as_str())
            {
                self.active_subagent_session = None;
                self.subagent_messages.clear();
            }
            self.active_session = Some(meta);
            self.active_view = ActiveView::Chat;
            self.usage_dropdown_open = false;
            self.expanded_groups.clear();
            self.expanded_items.clear();
            self.message_collapse_overrides.clear();
            self.prune_idle_session_runs();
            if switching_session {
                self.load_active_session_draft(window, cx);
            }
            self.sync_model_select(window, cx);
            self.sync_session_project_select(window, cx);
            self.pending_scroll_to_message_id = None;
            self.highlighted_message_id = None;
            self.scroll_chat_to_bottom();
            cx.notify();
        }
    }

    fn delete_session(&mut self, session_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let deleting_active = self
            .active_session
            .as_ref()
            .map(|s| s.id == session_id)
            .unwrap_or(false);
        if self.is_session_running(&session_id) || self.session_runs.contains_key(&session_id) {
            self.interrupt_session_by_id(&session_id, cx);
        } else {
            self.agent.subagents.cancel_parent_subagents(&session_id);
        }
        self.session_runs.remove(&session_id);
        self.session_drafts.remove(&session_id);
        let _ = self.store.drain_pending_messages(&session_id);
        let _ = self.store.archive_session(&session_id);
        self.refresh_sessions();
        if deleting_active {
            self.active_session = None;
            if let Some(first) = self.sessions.first().cloned() {
                self.select_session(first.id, window, cx);
            } else {
                self.messages.clear();
                self.load_active_session_draft(window, cx);
                cx.notify();
            }
        } else {
            cx.notify();
        }
    }

    fn fork_session_from_message(
        &mut self,
        message_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_view == ActiveView::Bot || self.active_bot.is_some() {
            return;
        }
        let Some(source_session_id) = self.active_session.as_ref().map(|s| s.id.clone()) else {
            return;
        };
        if source_session_id == self.jarvis_bot.session_id
            || self
                .store
                .get_bot_by_session_id(&source_session_id)
                .ok()
                .flatten()
                .is_some()
        {
            return;
        }
        match self
            .store
            .fork_session_from_message(&source_session_id, &message_id)
        {
            Ok(forked_meta) => {
                self.notify_space_session_created(&forked_meta, cx);
                self.refresh_sessions();
                self.select_session(forked_meta.id, window, cx);
                self.composer_input.update(cx, |s, cx| s.focus(window, cx));
            }
            Err(err) => {
                let run = self
                    .session_runs
                    .entry(source_session_id)
                    .or_default();
                run.notices
                    .push((format!("Failed to fork session: {err}"), true));
                cx.notify();
            }
        }
    }

    // ---- Bots & Issues Methods ----

    fn refresh_bots(&mut self) {
        self.bots = self
            .store
            .list_bots_in_space(&self.active_space_id)
            .unwrap_or_default();
        if let Some(ref active) = self.active_bot {
            self.active_bot = self.bots.iter().find(|b| b.id == active.id).cloned();
        }
    }

    fn refresh_issues(&mut self) {
        self.issues = self
            .store
            .list_issues_in_space(&self.active_space_id)
            .unwrap_or_default();
        self.all_space_issue_numbers = self
            .store
            .list_all_space_issue_numbers()
            .unwrap_or_default();
        if let Some(ref sel) = self.selected_issue_id {
            if !self.issues.iter().any(|i| &i.id == sel) {
                self.selected_issue_id = None;
                self.selected_issue_comments.clear();
                self.selected_issue_links.clear();
                self.reset_issue_overlay_ui_state();
                self.issue_editing = false;
            }
        }
        self.refresh_selected_issue_comments();
        self.refresh_selected_issue_links();
    }

    fn autocomplete_input_entity(
        &self,
        target: IssueAutocompleteTarget,
    ) -> &Entity<TextareaState> {
        match target {
            IssueAutocompleteTarget::MainComposer => &self.composer_input,
            IssueAutocompleteTarget::JarvisComposer => &self.jarvis_composer_input,
            IssueAutocompleteTarget::IssueComment => &self.issue_comment_input,
        }
    }

    fn is_issue_autocomplete_open(&self) -> bool {
        self.issue_autocomplete.target.is_some()
            && self.issue_autocomplete.trigger.is_some()
            && !self.issue_autocomplete.candidates.is_empty()
    }

    fn is_issue_autocomplete_open_for(&self, target: IssueAutocompleteTarget) -> bool {
        self.issue_autocomplete.target == Some(target)
            && self.issue_autocomplete.trigger.is_some()
            && !self.issue_autocomplete.candidates.is_empty()
    }

    fn load_issue_autocomplete_pool(&mut self) {
        let spaces = self
            .store
            .list_spaces()
            .unwrap_or_else(|_| self.spaces.clone());
        let mut pool = Vec::new();
        for space in spaces {
            let space_issues = self
                .store
                .list_issues_in_space(&space.id)
                .unwrap_or_default();
            for issue in space_issues {
                pool.push(IssueAutocompleteCandidate {
                    issue_id: issue.id,
                    space_id: space.id.clone(),
                    space_name: space.name.clone(),
                    number: issue.number,
                    title: issue.title,
                    status: issue.status,
                    updated_at: issue.updated_at.to_rfc3339(),
                });
            }
        }
        self.issue_autocomplete.pool = pool;
    }

    fn refresh_issue_autocomplete(
        &mut self,
        target: IssueAutocompleteTarget,
        cx: &mut Context<Self>,
    ) {
        let (text, cursor, has_selection) = {
            let state = self.autocomplete_input_entity(target).read(cx);
            (
                state.value().to_string(),
                state.cursor(),
                !state.selected_range().is_empty(),
            )
        };

        if has_selection {
            if self.issue_autocomplete.target == Some(target) {
                self.close_issue_autocomplete(false, cx);
            }
            return;
        }

        let Some(trigger) = detect_issue_autocomplete_trigger(&text, cursor) else {
            let was_open = self.issue_autocomplete.target == Some(target);
            if was_open || self.issue_autocomplete.dismissed_at.map(|(t, _)| t) == Some(target) {
                self.close_issue_autocomplete(false, cx);
            }
            return;
        };

        if self.issue_autocomplete.dismissed_at == Some((target, trigger.start)) {
            return;
        }
        self.issue_autocomplete.dismissed_at = None;

        // Refresh the cross-space issue pool whenever the popup transitions to open
        // (or switches composer target) so newly created issues appear without per-keystroke DB queries.
        if self.issue_autocomplete.target != Some(target) {
            self.load_issue_autocomplete_pool();
        }

        let prev_selected_id = self
            .issue_autocomplete
            .candidates
            .get(self.issue_autocomplete.selected_idx)
            .map(|c| c.issue_id.clone());

        let candidates = filter_and_rank_issue_candidates(
            &self.issue_autocomplete.pool,
            &trigger.query,
            &self.active_space_id,
            MAX_AUTOCOMPLETE_RESULTS,
        );

        let selected_idx = prev_selected_id
            .and_then(|id| candidates.iter().position(|c| c.issue_id == id))
            .unwrap_or(0);

        self.issue_autocomplete.target = Some(target);
        self.issue_autocomplete.trigger = Some(trigger);
        self.issue_autocomplete.candidates = candidates;
        self.issue_autocomplete.selected_idx = selected_idx;
        cx.notify();
    }

    fn close_issue_autocomplete(&mut self, remember_dismiss: bool, cx: &mut Context<Self>) {
        if remember_dismiss {
            self.issue_autocomplete.dismissed_at = self
                .issue_autocomplete
                .target
                .zip(self.issue_autocomplete.trigger.as_ref().map(|t| t.start));
        } else {
            self.issue_autocomplete.dismissed_at = None;
        }
        self.issue_autocomplete.target = None;
        self.issue_autocomplete.trigger = None;
        self.issue_autocomplete.candidates.clear();
        self.issue_autocomplete.selected_idx = 0;
        cx.notify();
    }

    fn move_issue_autocomplete_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.issue_autocomplete.candidates.len();
        if len == 0 {
            return;
        }
        let next = (self.issue_autocomplete.selected_idx as isize + delta).rem_euclid(len as isize);
        self.issue_autocomplete.selected_idx = next as usize;
        cx.notify();
    }

    fn accept_issue_autocomplete_at(
        &mut self,
        target: IssueAutocompleteTarget,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.issue_autocomplete.target != Some(target) {
            return false;
        }
        let Some(trigger) = self.issue_autocomplete.trigger.clone() else {
            return false;
        };
        let Some(candidate) = self.issue_autocomplete.candidates.get(idx).cloned() else {
            return false;
        };

        let replacement = candidate.insertion_text();
        let input = self.autocomplete_input_entity(target).clone();
        self.close_issue_autocomplete(false, cx);
        input.update(cx, |state, cx| {
            state.set_selections(vec![(trigger.start..trigger.end, false)], cx);
            state.replace(replacement, window, cx);
            state.focus(window, cx);
        });
        true
    }

    fn handle_issue_autocomplete_key_down(
        &mut self,
        target: IssueAutocompleteTarget,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.is_issue_autocomplete_open_for(target) {
            return false;
        }
        let ks = &event.keystroke;
        let key = ks.key.as_str();
        let m = &ks.modifiers;

        if (key == "up" && !m.platform && !m.alt && !m.control)
            || (key == "p" && m.control && !m.platform && !m.alt && !m.shift)
        {
            self.move_issue_autocomplete_selection(-1, cx);
            return true;
        }
        if (key == "down" && !m.platform && !m.alt && !m.control)
            || (key == "n" && m.control && !m.platform && !m.alt && !m.shift)
        {
            self.move_issue_autocomplete_selection(1, cx);
            return true;
        }
        if (key == "enter" || key == "tab") && !m.shift && !m.platform && !m.control && !m.alt {
            let idx = self.issue_autocomplete.selected_idx;
            return self.accept_issue_autocomplete_at(target, idx, window, cx);
        }
        if key == "escape" && !m.platform && !m.control && !m.alt {
            self.close_issue_autocomplete(true, cx);
            return true;
        }
        false
    }

    fn attach_issue_autocomplete_handlers(
        &self,
        el: gpui::Div,
        target: IssueAutocompleteTarget,
        cx: &Context<Self>,
    ) -> gpui::Div {
        el.capture_action(cx.listener(move |this, _: &MoveUp, _, cx| {
            if this.is_issue_autocomplete_open_for(target) {
                this.move_issue_autocomplete_selection(-1, cx);
                cx.stop_propagation();
            }
        }))
        .capture_action(cx.listener(move |this, _: &MoveDown, _, cx| {
            if this.is_issue_autocomplete_open_for(target) {
                this.move_issue_autocomplete_selection(1, cx);
                cx.stop_propagation();
            }
        }))
        .capture_action(cx.listener(move |this, _: &IndentInline, window, cx| {
            if this.is_issue_autocomplete_open_for(target) {
                let idx = this.issue_autocomplete.selected_idx;
                this.accept_issue_autocomplete_at(target, idx, window, cx);
                cx.stop_propagation();
            }
        }))
        .capture_action(cx.listener(move |this, _: &Escape, _, cx| {
            if this.is_issue_autocomplete_open_for(target) {
                this.close_issue_autocomplete(true, cx);
                cx.stop_propagation();
            }
        }))
        .capture_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
            if this.handle_issue_autocomplete_key_down(target, event, window, cx) {
                cx.stop_propagation();
            }
        }))
    }

    fn render_issue_autocomplete_popup(
        &self,
        target: IssueAutocompleteTarget,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if !self.is_issue_autocomplete_open_for(target) {
            return None;
        }
        let theme = cx.theme().clone();
        let selected_idx = self.issue_autocomplete.selected_idx;
        let popup_id = match target {
            IssueAutocompleteTarget::MainComposer => "issue-autocomplete-main",
            IssueAutocompleteTarget::JarvisComposer => "issue-autocomplete-jarvis",
            IssueAutocompleteTarget::IssueComment => "issue-autocomplete-comment",
        };

        let rows: Vec<AnyElement> = self
            .issue_autocomplete
            .candidates
            .iter()
            .enumerate()
            .map(|(idx, candidate)| {
                let is_selected = idx == selected_idx;
                let ref_label = candidate.canonical_ref();
                let title_label = truncate_issue_title(&candidate.title, 64);
                let status_label = candidate.status.label();
                let status_color = match candidate.status {
                    IssueStatus::Todo => theme.muted_foreground,
                    IssueStatus::InProgress => rgb(0x58a6ff).into(),
                    IssueStatus::Review => rgb(0xd29922).into(),
                    IssueStatus::Done => rgb(0x3fb950).into(),
                };

                div()
                    .id(SharedString::from(format!("{popup_id}-row-{idx}")))
                    .px_3()
                    .py_1p5()
                    .flex()
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .border_l_2()
                    .border_color(if is_selected {
                        theme.primary
                    } else {
                        gpui::transparent_black()
                    })
                    .when(is_selected, |el| el.bg(theme.secondary))
                    .hover(|s| s.bg(theme.secondary))
                    .on_mouse_move(cx.listener(move |this, _, _, cx| {
                        if this.issue_autocomplete.selected_idx != idx {
                            this.issue_autocomplete.selected_idx = idx;
                            cx.notify();
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.accept_issue_autocomplete_at(target, idx, window, cx);
                        }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.primary)
                            .child(ref_label),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(theme.foreground)
                            .child(title_label),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_1p5()
                            .py_0p5()
                            .rounded_full()
                            .bg(theme.background)
                            .border_1()
                            .border_color(theme.border)
                            .text_size(px(10.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(status_color)
                            .child(status_label),
                    )
                    .into_any_element()
            })
            .collect();

        Some(
            gpui::deferred(
                div()
                    .id(popup_id)
                    .absolute()
                    .bottom(gpui::relative(1.0))
                    .left_0()
                    .right_0()
                    .mb(px(6.0))
                    .rounded_lg()
                    .bg(theme.popover)
                    .border_1()
                    .border_color(theme.border)
                    .shadow_lg()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .px_3()
                            .py_1()
                            .border_b_1()
                            .border_color(theme.border)
                            .bg(theme.sidebar)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.muted_foreground)
                                    .child("Issue References"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(theme.muted_foreground)
                                    .child("↑↓ navigate · ↵/Tab insert · Esc close"),
                            ),
                    )
                    .child(div().flex().flex_col().py_0p5().children(rows)),
            )
            .with_priority(10)
            .into_any_element(),
        )
    }

    fn refresh_selected_issue_comments(&mut self) {
        self.selected_issue_comments = self
            .selected_issue_id
            .as_deref()
            .and_then(|id| self.store.list_issue_comments(id).ok())
            .unwrap_or_default();
    }

    fn refresh_selected_issue_links(&mut self) {
        self.selected_issue_links = self
            .selected_issue_id
            .as_deref()
            .and_then(|id| self.store.list_issue_session_links(id).ok())
            .unwrap_or_default();
    }

    fn refresh_active_bot_schedules(&mut self) {
        self.bot_schedules = self
            .active_bot
            .as_ref()
            .and_then(|bot| self.store.list_schedules(&bot.session_id, true).ok())
            .unwrap_or_default();
    }

    fn clear_active_bot_inbox(&mut self) {
        self.bot_inbox_messages.clear();
        self.bot_inbox_unread_count = 0;
        self.bot_inbox_settings = None;
        self.bot_inbox_show_acked = false;
        self.bot_inbox_expanded_ids.clear();
    }

    fn refresh_active_bot_inbox(&mut self) {
        let Some(bot_id) = self.active_bot.as_ref().map(|b| b.id.clone()) else {
            self.clear_active_bot_inbox();
            return;
        };
        self.bot_inbox_settings = self.store.get_bot_inbox_settings(&bot_id).ok();
        let unread = self
            .store
            .list_bot_inbox_messages(&bot_id, true, 100)
            .unwrap_or_default();
        self.bot_inbox_unread_count = unread.len();
        self.bot_inbox_messages = if self.bot_inbox_show_acked {
            self.store
                .list_bot_inbox_messages(&bot_id, false, 100)
                .unwrap_or_default()
        } else {
            unread
        };
        let valid_ids: HashSet<&str> = self
            .bot_inbox_messages
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        self.bot_inbox_expanded_ids
            .retain(|id| valid_ids.contains(id.as_str()));
    }

    fn refresh_bot_inbox_if_active(&mut self, bot_id: &str) -> bool {
        if self.active_bot.as_ref().map(|b| b.id.as_str()) == Some(bot_id) {
            self.refresh_active_bot_inbox();
            true
        } else {
            false
        }
    }

    fn ack_bot_inbox_message_ui(&mut self, message_id: String, cx: &mut Context<Self>) {
        let Some(bot_id) = self.active_bot.as_ref().map(|b| b.id.clone()) else {
            return;
        };
        let _ = self.store.ack_bot_inbox_message(&bot_id, &message_id);
        self.refresh_active_bot_inbox();
        cx.notify();
    }

    fn ack_all_bot_inbox_messages_ui(&mut self, cx: &mut Context<Self>) {
        let Some(bot_id) = self.active_bot.as_ref().map(|b| b.id.clone()) else {
            return;
        };
        let _ = self.store.ack_all_bot_inbox_messages(&bot_id);
        self.refresh_active_bot_inbox();
        cx.notify();
    }

    fn toggle_bot_inbox_show_acked(&mut self, cx: &mut Context<Self>) {
        self.bot_inbox_show_acked = !self.bot_inbox_show_acked;
        self.refresh_active_bot_inbox();
        cx.notify();
    }

    fn toggle_bot_inbox_message_expanded(&mut self, message_id: String, cx: &mut Context<Self>) {
        if !self.bot_inbox_expanded_ids.remove(&message_id) {
            self.bot_inbox_expanded_ids.insert(message_id);
        }
        cx.notify();
    }

    fn reset_bot_settings_state(&mut self) {
        self.bot_settings_open = false;
        self.bot_settings_tab = BotSettingsTab::General;
        self.bot_agent_md_editing = false;
        self.bot_schedule_expanded_ids.clear();
        self.bot_settings_feedback = None;
    }

    fn refresh_active_bot_memory_files(&mut self) {
        let Some(bot) = self.active_bot.as_ref() else {
            self.bot_memory_files.clear();
            return;
        };
        self.bot_memory_files = self
            .store
            .list_bot_memory_files(&bot.id)
            .unwrap_or_default()
            .into_iter()
            .map(|p| p.display().to_string())
            .collect();
    }

    fn refresh_active_bot_plugins(&mut self, force_reload_mcp: bool, cx: &mut Context<Self>) {
        let Some(bot) = self.active_bot.as_ref() else {
            self.bot_plugins.clear();
            self.bot_mcp_servers.clear();
            self.bot_mcp_loading = false;
            return;
        };
        let dir = self.store.bot_plugins_dir(&bot.id);
        self.bot_plugins = discover_plugins(&dir, true);
        self.sync_bot_mcp_servers(force_reload_mcp, cx);
    }

    fn refresh_active_space_plugins(&mut self, force_reload_mcp: bool, cx: &mut Context<Self>) {
        let dir = self.store.space_plugins_dir(&self.active_space_id);
        self.space_plugins = discover_plugins(&dir, false);
        self.sync_space_mcp_servers(force_reload_mcp, cx);
    }

    fn sync_space_mcp_servers(&mut self, force_reload: bool, cx: &mut Context<Self>) {
        let space_id = self.active_space_id.clone();
        let scope_id = mcp_space_scope_id(&space_id);
        let dir = self.store.space_plugins_dir(&space_id);
        let manager = self.mcp_manager.clone();
        self.space_mcp_loading = true;

        let (tx, mut rx) = futures_mpsc::unbounded::<Vec<McpServerSnapshot>>();
        self.runtime.spawn(async move {
            let snapshots = if force_reload {
                manager.reload_scope(&scope_id, &dir).await
            } else {
                manager.ensure_scope_connected(&scope_id, &dir).await
            };
            let _ = tx.unbounded_send(snapshots);
        });

        cx.spawn(async move |this, cx| {
            if let Some(snapshots) = rx.next().await {
                let _ = this.update(cx, |app, cx| {
                    if app.active_space_id == space_id {
                        app.space_mcp_servers = snapshots;
                        app.space_mcp_loading = false;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn sync_bot_mcp_servers(&mut self, force_reload: bool, cx: &mut Context<Self>) {
        let Some(bot) = self.active_bot.as_ref() else {
            self.bot_mcp_servers.clear();
            self.bot_mcp_loading = false;
            return;
        };
        let bot_id = bot.id.clone();
        let scope_id = mcp_bot_scope_id(&bot_id);
        let dir = self.store.bot_plugins_dir(&bot_id);
        let manager = self.mcp_manager.clone();
        self.bot_mcp_loading = true;

        let (tx, mut rx) = futures_mpsc::unbounded::<Vec<McpServerSnapshot>>();
        self.runtime.spawn(async move {
            let snapshots = if force_reload {
                manager.reload_scope(&scope_id, &dir).await
            } else {
                manager.ensure_scope_connected(&scope_id, &dir).await
            };
            let _ = tx.unbounded_send(snapshots);
        });

        cx.spawn(async move |this, cx| {
            if let Some(snapshots) = rx.next().await {
                let _ = this.update(cx, |app, cx| {
                    if app.active_bot.as_ref().map(|b| b.id.as_str()) == Some(bot_id.as_str()) {
                        app.bot_mcp_servers = snapshots;
                        app.bot_mcp_loading = false;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn toggle_bot_plugin(&mut self, plugin_id: String, enabled: bool, cx: &mut Context<Self>) {
        let Some(bot) = self.active_bot.as_ref() else {
            return;
        };
        let dir = self.store.bot_plugins_dir(&bot.id);
        match set_plugin_enabled(&dir, &plugin_id, enabled) {
            Ok(_) => {
                self.refresh_active_bot_plugins(true, cx);
                self.bot_settings_feedback = Some(format!(
                    "{} plugin '{}'.",
                    if enabled { "Enabled" } else { "Disabled" },
                    plugin_id
                ));
            }
            Err(err) => {
                self.bot_settings_feedback = Some(format!("Failed to update plugin state: {err}"));
            }
        }
        cx.notify();
    }

    fn toggle_space_plugin(&mut self, plugin_id: String, enabled: bool, cx: &mut Context<Self>) {
        let dir = self.store.space_plugins_dir(&self.active_space_id);
        match set_plugin_enabled(&dir, &plugin_id, enabled) {
            Ok(_) => {
                self.refresh_active_space_plugins(true, cx);
                self.space_plugin_feedback = Some(format!(
                    "{} plugin '{}'.",
                    if enabled { "Enabled" } else { "Disabled" },
                    plugin_id
                ));
            }
            Err(err) => {
                self.space_plugin_feedback = Some(format!("Failed to update plugin state: {err}"));
            }
        }
        cx.notify();
    }

    fn install_bot_plugin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bot) = self.active_bot.as_ref() else {
            return;
        };
        let source = self.bot_plugin_install_input.read(cx).value().to_string();
        let dir = self.store.bot_plugins_dir(&bot.id);
        match install_plugin_from_source(&dir, &source) {
            Ok(name) => {
                self.bot_plugin_install_input
                    .update(cx, |s, cx| s.set_value(String::new(), window, cx));
                self.refresh_active_bot_plugins(true, cx);
                self.bot_settings_feedback = Some(format!("Installed plugin '{name}'."));
            }
            Err(err) => {
                self.bot_settings_feedback = Some(format!("Failed to install plugin: {err}"));
            }
        }
        cx.notify();
    }

    fn install_space_plugin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source = self.space_plugin_install_input.read(cx).value().to_string();
        let dir = self.store.space_plugins_dir(&self.active_space_id);
        match install_plugin_from_source(&dir, &source) {
            Ok(name) => {
                self.space_plugin_install_input
                    .update(cx, |s, cx| s.set_value(String::new(), window, cx));
                self.refresh_active_space_plugins(true, cx);
                self.space_plugin_feedback = Some(format!("Installed plugin '{name}'."));
            }
            Err(err) => {
                self.space_plugin_feedback = Some(format!("Failed to install plugin: {err}"));
            }
        }
        cx.notify();
    }

    fn toggle_bot_schedule_prompt_expanded(&mut self, schedule_id: String, cx: &mut Context<Self>) {
        toggle_expanded_id(&mut self.bot_schedule_expanded_ids, &schedule_id);
        cx.notify();
    }

    fn open_bot_settings(
        &mut self,
        tab: BotSettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(bot) = self.active_bot.clone() else {
            return;
        };
        let agent_md = self.store.read_bot_agent_md(&bot);
        self.bot_edit_name_input
            .update(cx, |s, cx| s.set_value(bot.name.clone(), window, cx));
        self.bot_edit_icon = bot.icon.clone();
        self.bot_working_hours_enabled = bot.working_hours.enabled;
        self.bot_working_hours_start_input.update(cx, |s, cx| {
            s.set_value(bot.working_hours.start_at.clone(), window, cx)
        });
        self.bot_working_hours_end_input.update(cx, |s, cx| {
            s.set_value(bot.working_hours.end_at.clone(), window, cx)
        });
        self.bot_working_hours_days = if bot.working_hours.days.is_empty() {
            vec![1, 2, 3, 4, 5, 6, 7]
        } else {
            bot.working_hours.days.clone()
        };
        self.bot_agent_md_content = agent_md.clone();
        self.bot_edit_agent_md_input
            .update(cx, |s, cx| s.set_value(agent_md, window, cx));
        self.bot_agent_md_editing = false;
        self.bot_schedule_expanded_ids.clear();
        self.bot_settings_feedback = None;
        self.bot_settings_tab = tab;
        self.usage_dropdown_open = false;
        self.refresh_active_bot_schedules();
        self.refresh_active_bot_inbox();
        self.refresh_active_bot_memory_files();
        self.refresh_active_bot_plugins(false, cx);
        self.bot_settings_open = true;
        cx.notify();
    }

    fn open_bot_settings_for_inbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.usage_dropdown_open = false;
        if !self.bot_settings_open {
            self.open_bot_settings(BotSettingsTab::Inbox, window, cx);
        } else {
            self.bot_settings_tab = BotSettingsTab::Inbox;
            self.bot_settings_feedback = None;
            self.refresh_active_bot_inbox();
            cx.notify();
        }
    }

    fn select_bot(&mut self, bot_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(Some(bot)) = self.store.get_bot(&bot_id) else {
            return;
        };
        let Ok(Some(sess)) = self.store.get_session(&bot.session_id) else {
            return;
        };
        let switching_session = self
            .active_session
            .as_ref()
            .map(|s| s.id.as_str())
            != Some(sess.id.as_str());
        if switching_session {
            self.save_active_session_draft(cx);
        }
        self.messages = self.store.load_messages(&sess.id).unwrap_or_default();
        let pending = self
            .store
            .list_pending_messages(&sess.id)
            .unwrap_or_default();
        let trailing_notices = self
            .store
            .load_trailing_notices(&sess.id)
            .unwrap_or_default();
        if !pending.is_empty()
            || !trailing_notices.is_empty()
            || self.session_runs.contains_key(&sess.id)
        {
            let run = self.session_runs.entry(sess.id.clone()).or_default();
            run.pending_messages = pending;
            if !run.is_running && run.notices.is_empty() && !trailing_notices.is_empty() {
                run.notices = trailing_notices;
            }
        }
        self.active_bot = Some(bot);
        self.active_session = Some(sess);
        self.reset_bot_settings_state();
        self.bot_inbox_show_acked = false;
        self.bot_inbox_expanded_ids.clear();
        self.refresh_active_bot_schedules();
        self.refresh_active_bot_inbox();
        self.refresh_active_bot_memory_files();
        self.active_view = ActiveView::Bot;
        self.usage_dropdown_open = false;
        self.expanded_groups.clear();
        self.expanded_items.clear();
        self.message_collapse_overrides.clear();
        if switching_session {
            self.load_active_session_draft(window, cx);
        }
        self.sync_model_select(window, cx);
        self.pending_scroll_to_message_id = None;
        self.highlighted_message_id = None;
        self.scroll_chat_to_bottom();
        self.composer_input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    fn apply_bot_pause_state(
        &mut self,
        bot_id: String,
        target_paused: bool,
        show_manual_feedback: bool,
        resume_reason: &str,
        cx: &mut Context<Self>,
    ) {
        let was_paused = self
            .store
            .get_bot(&bot_id)
            .ok()
            .flatten()
            .map(|b| b.paused)
            .unwrap_or(false);
        if let Ok(Some(bot)) = self
            .store
            .set_bot_paused(&bot_id, target_paused, chrono::Utc::now())
        {
            if bot.paused {
                self.known_paused_bots.insert(bot.id.clone());
                let _ = self.store.clear_pending_messages(&bot.session_id);
                if let Some(run) = self.session_runs.get_mut(&bot.session_id) {
                    run.pending_messages.clear();
                    if let Some(token) = &run.cancel_token {
                        token.cancel();
                    }
                }
            } else {
                self.known_paused_bots.remove(&bot.id);
                if was_paused {
                    if let Some(msg) = enqueue_bot_resumed_event(&self.store, &bot, resume_reason) {
                        self.maybe_trigger_immediate_bot_inbox_wakeup(&msg.bot_id, cx);
                    }
                }
                self.dispatch_pending_messages(&bot.session_id, cx);
                self.maybe_flush_bot_inbox_on_idle(&bot.session_id, cx);
            }
            self.refresh_bots();
            self.refresh_active_bot_schedules();
            self.refresh_active_bot_inbox();
            if show_manual_feedback
                && self.bot_settings_open
                && self.active_bot.as_ref().map(|b| b.id.as_str()) == Some(bot.id.as_str())
            {
                self.bot_settings_feedback = Some(if bot.paused {
                    "Bot paused. Background wake-ups, schedules, and auto-compaction suspended (direct messages allowed).".to_string()
                } else {
                    "Bot resumed.".to_string()
                });
            }
            cx.notify();
        }
    }

    fn toggle_bot_pause(&mut self, bot_id: String, cx: &mut Context<Self>) {
        let Ok(Some(current)) = self.store.get_bot(&bot_id) else {
            return;
        };
        let target_paused = !current.paused;
        self.apply_bot_pause_state(bot_id, target_paused, true, "manual", cx);
    }

    fn check_bot_working_hours(&mut self, cx: &mut Context<Self>) {
        let Ok(all_bots) = self.store.list_all_bots() else {
            return;
        };
        let now_local = chrono::Local::now();
        let live_ids: HashSet<String> = all_bots.iter().map(|b| b.id.clone()).collect();
        self.bot_working_hours_state
            .retain(|id, _| live_ids.contains(id));

        for bot in all_bots {
            if !bot.working_hours.enabled {
                self.bot_working_hours_state.remove(&bot.id);
                continue;
            }
            let in_working = is_in_working_hours(&bot.working_hours, now_local);
            let mut last_state = self.bot_working_hours_state.get(&bot.id).copied();
            let transition = evaluate_working_hours_transition(
                &bot.working_hours,
                bot.paused,
                in_working,
                &mut last_state,
            );
            if let Some(state) = last_state {
                self.bot_working_hours_state.insert(bot.id.clone(), state);
            } else {
                self.bot_working_hours_state.remove(&bot.id);
            }

            match transition {
                WorkingHoursTransition::Pause => {
                    tracing::info!(
                        bot_id = %bot.id,
                        bot_name = %bot.name,
                        start_at = %bot.working_hours.start_at,
                        end_at = %bot.working_hours.end_at,
                        "outside working hours; auto-pausing bot"
                    );
                    self.apply_bot_pause_state(bot.id, true, false, "working_hours", cx);
                }
                WorkingHoursTransition::Resume => {
                    tracing::info!(
                        bot_id = %bot.id,
                        bot_name = %bot.name,
                        start_at = %bot.working_hours.start_at,
                        end_at = %bot.working_hours.end_at,
                        "working hours started; auto-resuming bot"
                    );
                    self.apply_bot_pause_state(bot.id, false, false, "working_hours", cx);
                }
                WorkingHoursTransition::NoChange => {}
            }
        }
    }

    fn toggle_bot_working_day(&mut self, day: u8, cx: &mut Context<Self>) {
        if !(1..=7).contains(&day) {
            return;
        }
        if let Some(pos) = self.bot_working_hours_days.iter().position(|&d| d == day) {
            self.bot_working_hours_days.remove(pos);
        } else {
            self.bot_working_hours_days.push(day);
            self.bot_working_hours_days.sort_unstable();
        }
        cx.notify();
    }

    fn save_bot_working_hours(&mut self, cx: &mut Context<Self>) {
        let Some(bot) = self.active_bot.clone() else {
            return;
        };
        let start_at = self
            .bot_working_hours_start_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let end_at = self
            .bot_working_hours_end_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let schedule = BotWorkingHours {
            enabled: self.bot_working_hours_enabled,
            start_at,
            end_at,
            days: self.bot_working_hours_days.clone(),
        }
        .normalized();

        if schedule.enabled {
            if let Err(err) = schedule.validate() {
                self.bot_settings_feedback = Some(format!("Invalid schedule: {err}"));
                cx.notify();
                return;
            }
        }

        match self.store.set_bot_working_hours(&bot.id, &schedule) {
            Ok(updated) => {
                // Reset tracked window state so the newly saved working hours evaluate cleanly immediately.
                self.bot_working_hours_state.remove(&updated.id);
                self.bot_working_hours_enabled = updated.working_hours.enabled;
                self.bot_working_hours_days = if updated.working_hours.days.is_empty() {
                    vec![1, 2, 3, 4, 5, 6, 7]
                } else {
                    updated.working_hours.days.clone()
                };
                self.active_bot = Some(updated.clone());
                self.refresh_bots();
                self.check_bot_working_hours(cx);
                self.bot_settings_feedback = Some(if updated.working_hours.enabled {
                    let in_working =
                        is_in_working_hours(&updated.working_hours, chrono::Local::now());
                    let state_label = if in_working {
                        "Active now"
                    } else {
                        "Outside working hours (paused)"
                    };
                    format!(
                        "Saved working hours: {} – {} local ({}) · {}",
                        updated.working_hours.start_at,
                        updated.working_hours.end_at,
                        updated.working_hours.days_summary(),
                        state_label,
                    )
                } else {
                    "Working hours disabled.".to_string()
                });
            }
            Err(err) => {
                self.bot_settings_feedback = Some(format!("Failed to save working hours: {err}"));
            }
        }
        cx.notify();
    }

    fn compact_bot_now(&mut self, bot_id: String, cx: &mut Context<Self>) {
        let Ok(Some(bot)) = self.store.get_bot(&bot_id) else {
            return;
        };
        let is_active_bot_settings = self.bot_settings_open
            && self.active_bot.as_ref().map(|b| b.id.as_str()) == Some(bot.id.as_str());
        match self.store.compact_session_history(&bot.session_id, 8, None) {
            Ok(0) => {
                let msg = "History is already compact (nothing to compact yet).".to_string();
                let run = self.session_runs.entry(bot.session_id.clone()).or_default();
                run.notices.push((msg.clone(), false));
                if is_active_bot_settings {
                    self.bot_settings_feedback = Some(msg);
                }
            }
            Ok(compacted) => {
                if self
                    .active_session
                    .as_ref()
                    .map(|s| s.id == bot.session_id)
                    .unwrap_or(false)
                {
                    self.messages = self
                        .store
                        .load_messages(&bot.session_id)
                        .unwrap_or_default();
                }
                let msg = format!("Compacted {compacted} older messages.");
                let run = self.session_runs.entry(bot.session_id.clone()).or_default();
                run.notices.push((msg.clone(), false));
                if is_active_bot_settings {
                    self.bot_settings_feedback = Some(msg);
                }
            }
            Err(err) => {
                let msg = format!("Compaction failed: {err}");
                let run = self.session_runs.entry(bot.session_id.clone()).or_default();
                run.notices.push((msg.clone(), true));
                if is_active_bot_settings {
                    self.bot_settings_feedback = Some(msg);
                }
            }
        }
        cx.notify();
    }

    fn lookup_model_context_window(&self, provider_id: &str, model_id: &str) -> Option<usize> {
        self.providers.get(provider_id).ok().and_then(|p| {
            let models = p.models();
            models
                .iter()
                .find(|m| m.id == model_id)
                .and_then(|m| m.context_window)
        })
    }

    fn evaluate_and_compact_bot(
        &mut self,
        bot: &BotMeta,
        is_idle: bool,
        now: DateTime<Utc>,
    ) -> bool {
        if !should_allow_bot_autocompact(bot.paused) {
            return false;
        }
        let session_id = bot.session_id.as_str();
        let Ok(Some(sess)) = self.store.get_session(session_id) else {
            return false;
        };
        let Ok(messages) = self.store.load_messages(session_id) else {
            return false;
        };
        if messages.len() <= BOT_AUTOCOMPACT_KEEP_RECENT {
            return false;
        }

        let context_window = self.lookup_model_context_window(&sess.provider_id, &sess.model_id);
        let summary =
            summarize_session_usage(&messages, &sess.provider_id, &sess.model_id, context_window);
        let context_ratio = summary
            .has_usage()
            .then(|| summary.context_ratio())
            .flatten();

        let idle_duration_secs = if is_idle {
            let last_activity = messages
                .last()
                .map(|m| m.created_at.max(sess.updated_at))
                .unwrap_or(sess.updated_at);
            Some((now - last_activity).num_seconds().max(0))
        } else {
            None
        };

        let Some(reason) = decide_bot_autocompact(BotAutoCompactInput {
            context_ratio,
            message_count: messages.len(),
            fallback_message_threshold: bot.auto_compact_threshold,
            is_idle,
            idle_duration_secs,
        }) else {
            return false;
        };

        let Ok(compacted) =
            self.store
                .compact_session_history(session_id, BOT_AUTOCOMPACT_KEEP_RECENT, None)
        else {
            return false;
        };
        if compacted == 0 {
            return false;
        }

        if self
            .active_session
            .as_ref()
            .map(|s| s.id == session_id)
            .unwrap_or(false)
        {
            self.messages = self.store.load_messages(session_id).unwrap_or_default();
        }
        if session_id == self.jarvis_bot.session_id {
            self.jarvis_messages = self.store.load_messages(session_id).unwrap_or_default();
        }

        let notice = match reason {
            BotAutoCompactReason::ActiveContextThreshold { context_ratio } => format!(
                "Auto-compacted {compacted} earlier messages (context at {}%).",
                (context_ratio * 100.0).round() as u64
            ),
            BotAutoCompactReason::IdleContextThreshold { context_ratio } => format!(
                "Auto-compacted {compacted} earlier messages while idle (context at {}%).",
                (context_ratio * 100.0).round() as u64
            ),
            BotAutoCompactReason::FallbackMessageCount { .. } => {
                format!("Auto-compacted {compacted} earlier messages.")
            }
        };
        let run = self
            .session_runs
            .entry(session_id.to_string())
            .or_default();
        run.notices.push((notice, false));
        true
    }

    fn maybe_autocompact_bot(&mut self, session_id: &str) {
        let Ok(Some(bot)) = self.store.get_bot_by_session_id(session_id) else {
            return;
        };
        self.evaluate_and_compact_bot(&bot, false, Utc::now());
    }

    fn check_idle_bots_autocompact(&mut self, cx: &mut Context<Self>) {
        let Ok(bots) = self.store.list_all_bots() else {
            return;
        };
        let now = Utc::now();
        let mut any_compacted = false;
        for bot in &bots {
            if !self.is_bot_idle(&bot.session_id) {
                continue;
            }
            if self.evaluate_and_compact_bot(bot, true, now) {
                any_compacted = true;
            }
        }
        if any_compacted {
            self.refresh_sessions();
            cx.notify();
        }
    }

    fn toggle_bot_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.usage_dropdown_open = false;
        if self.bot_settings_open {
            self.reset_bot_settings_state();
            cx.notify();
            return;
        }
        self.open_bot_settings(BotSettingsTab::General, window, cx);
    }

    fn save_bot_settings(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.active_bot.as_ref() else {
            return;
        };
        let Ok(Some(mut bot)) = self.store.get_bot(&active.id) else {
            return;
        };
        let new_name = self.bot_edit_name_input.read(cx).value().trim().to_string();
        if !new_name.is_empty() {
            bot.name = new_name;
        }
        bot.icon = self.bot_edit_icon.clone();

        if let Err(err) = self.store.update_bot(&bot) {
            self.bot_settings_feedback = Some(format!("Failed to save bot: {err}"));
            cx.notify();
            return;
        }
        self.refresh_bots();
        if let Ok(Some(sess)) = self.store.get_session(&bot.session_id) {
            self.active_session = Some(sess);
        }
        self.bot_settings_feedback = Some("Saved bot identity.".to_string());
        cx.notify();
    }

    fn start_editing_bot_agent_md(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bot) = self.active_bot.clone() else {
            return;
        };
        let agent_md = self.store.read_bot_agent_md(&bot);
        self.bot_agent_md_content = agent_md.clone();
        self.bot_edit_agent_md_input.update(cx, |s, cx| {
            s.set_value(agent_md, window, cx);
            s.focus(window, cx);
        });
        self.bot_agent_md_editing = true;
        self.bot_settings_feedback = None;
        cx.notify();
    }

    fn save_bot_agent_md(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.active_bot.as_ref() else {
            return;
        };
        let Ok(Some(bot)) = self.store.get_bot(&active.id) else {
            return;
        };
        let agent_md = self.bot_edit_agent_md_input.read(cx).value().to_string();
        if let Err(err) = self.store.write_bot_agent_md(&bot, &agent_md) {
            self.bot_settings_feedback = Some(format!("Failed to save agent.md: {err}"));
            cx.notify();
            return;
        }
        self.bot_agent_md_content = agent_md;
        self.bot_agent_md_editing = false;
        self.bot_settings_feedback = Some("Saved agent.md.".to_string());
        cx.notify();
    }

    fn cancel_editing_bot_agent_md(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let restored = self.bot_agent_md_content.clone();
        self.bot_edit_agent_md_input
            .update(cx, |s, cx| s.set_value(restored, window, cx));
        self.bot_agent_md_editing = false;
        self.bot_settings_feedback = None;
        cx.notify();
    }

    // ---- Issues (Kanban) Methods ----

    fn open_issues_view(&mut self, cx: &mut Context<Self>) {
        self.refresh_issues();
        self.usage_dropdown_open = false;
        self.active_view = ActiveView::Issues;
        cx.notify();
    }

    // ---- Stats & Analytics Methods ----

    fn open_stats_view(&mut self, cx: &mut Context<Self>) {
        self.refresh_stats_summary();
        self.usage_dropdown_open = false;
        self.settings_tab = SettingsTab::Stats;
        self.active_view = ActiveView::Settings;
        cx.notify();
    }

    fn refresh_stats_summary(&mut self) {
        let query = jarvis_core::MetricsQuery::new(
            self.stats_time_range,
            self.stats_space_id.clone(),
        );
        match self.metrics.query_summary(&query) {
            Ok(summary) => {
                self.stats_summary = summary;
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to query metrics summary");
            }
        }
    }

    fn render_stats_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.entity().downgrade();
        let on_select_range = {
            let view = view.clone();
            std::rc::Rc::new(move |range: jarvis_core::MetricsTimeRange, cx: &mut App| {
                let _ = view.update(cx, |this, cx| {
                    this.stats_time_range = range;
                    this.refresh_stats_summary();
                    cx.notify();
                });
            })
        };
        let on_select_space = {
            let view = view.clone();
            std::rc::Rc::new(move |space_id: Option<String>, cx: &mut App| {
                let _ = view.update(cx, |this, cx| {
                    this.stats_space_id = space_id;
                    this.refresh_stats_summary();
                    cx.notify();
                });
            })
        };
        let on_refresh = {
            let view = view.clone();
            std::rc::Rc::new(move |cx: &mut App| {
                let _ = view.update(cx, |this, cx| {
                    this.refresh_stats_summary();
                    cx.notify();
                });
            })
        };

        render_stats_view(
            &self.stats_summary,
            self.stats_time_range,
            self.stats_space_id.as_deref(),
            &self.spaces,
            StatsViewCallbacks {
                on_select_range,
                on_select_space,
                on_refresh,
            },
            cx,
        )
    }

    fn create_issue_from_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = self
            .new_issue_title_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if title.is_empty() {
            return;
        }
        if let Ok(issue) = self.store.create_issue(
            self.active_space_id.clone(),
            title,
            "",
            IssueStatus::Todo,
            None,
        ) {
            self.new_issue_title_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.refresh_issues();
            self.notify_space_issue_created(&issue, cx);
            self.select_issue(issue.id, window, cx);
        }
    }

    fn select_issue(&mut self, issue_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(issue) = self.issues.iter().find(|i| i.id == issue_id).cloned() else {
            return;
        };
        let switching_issue = self.selected_issue_id.as_deref() != Some(issue.id.as_str());
        self.selected_issue_id = Some(issue.id.clone());
        self.issue_editing = false;
        self.issue_edit_title_input
            .update(cx, |s, cx| s.set_value(issue.title.clone(), window, cx));
        self.issue_edit_desc_input
            .update(cx, |s, cx| s.set_value(issue.description.clone(), window, cx));
        if switching_issue {
            self.issue_comment_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.reset_issue_overlay_ui_state();
        }
        self.refresh_selected_issue_comments();
        self.refresh_selected_issue_links();
        self.issue_overlay_focus_handle.focus(window, cx);
        cx.notify();
    }

    fn add_comment_to_selected_issue(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(issue_id) = self.selected_issue_id.clone() else {
            return;
        };
        let body = self.issue_comment_input.read(cx).value().trim().to_string();
        if body.is_empty() {
            return;
        }
        if self
            .store
            .add_issue_comment(&issue_id, "user", None, "You", body)
            .is_ok()
        {
            self.issue_comment_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.refresh_selected_issue_comments();
            cx.notify();
        }
    }

    fn start_editing_selected_issue(
        &mut self,
        focus_description: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(sel_id) = self.selected_issue_id.clone() else {
            return;
        };
        let Some(issue) = self.issues.iter().find(|i| i.id == sel_id).cloned() else {
            return;
        };
        self.issue_edit_title_input
            .update(cx, |s, cx| s.set_value(issue.title.clone(), window, cx));
        self.issue_edit_desc_input
            .update(cx, |s, cx| s.set_value(issue.description.clone(), window, cx));
        self.issue_editing = true;
        if focus_description {
            self.issue_edit_desc_input
                .update(cx, |s, cx| s.focus(window, cx));
        } else {
            self.issue_edit_title_input
                .update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    fn cancel_issue_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(sel_id) = self.selected_issue_id.clone() {
            if let Some(issue) = self.issues.iter().find(|i| i.id == sel_id).cloned() {
                self.issue_edit_title_input
                    .update(cx, |s, cx| s.set_value(issue.title.clone(), window, cx));
                self.issue_edit_desc_input
                    .update(cx, |s, cx| s.set_value(issue.description.clone(), window, cx));
            }
        }
        self.issue_editing = false;
        self.issue_overlay_focus_handle.focus(window, cx);
        cx.notify();
    }

    fn reset_issue_overlay_ui_state(&mut self) {
        self.issue_desc_expanded = false;
        self.issue_comment_expanded_ids.clear();
        self.issue_link_expanded_ids.clear();
        self.issue_show_bot_mentions = true;
    }

    fn close_issue_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.selected_issue_id = None;
        self.selected_issue_comments.clear();
        self.selected_issue_links.clear();
        self.reset_issue_overlay_ui_state();
        self.issue_editing = false;
        self.app_focus_handle.focus(window, cx);
        cx.notify();
    }

    fn handle_issue_overlay_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match issue_overlay_escape_outcome(self.selected_issue_id.is_some(), self.issue_editing) {
            IssueOverlayEscapeOutcome::CancelEdit => self.cancel_issue_edit(window, cx),
            IssueOverlayEscapeOutcome::CloseOverlay => self.close_issue_overlay(window, cx),
            IssueOverlayEscapeOutcome::None => {}
        }
    }

    fn move_issue(&mut self, issue_id: String, status: IssueStatus, cx: &mut Context<Self>) {
        let prev_status = self
            .issues
            .iter()
            .find(|i| i.id == issue_id)
            .map(|i| i.status)
            .or_else(|| {
                self.store
                    .get_issue(&issue_id)
                    .ok()
                    .flatten()
                    .map(|i| i.status)
            });
        if let Ok(updated) = self.store.move_issue_to_position(&issue_id, status, None) {
            self.refresh_issues();
            if let Some(from_status) = prev_status {
                if from_status != updated.status {
                    self.notify_space_issue_moved(&updated, from_status, cx);
                }
            }
        } else {
            self.refresh_issues();
        }
        cx.notify();
    }

    fn move_issue_to_position(
        &mut self,
        issue_id: String,
        status: IssueStatus,
        position: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let prev = self
            .issues
            .iter()
            .find(|i| i.id == issue_id)
            .cloned()
            .or_else(|| self.store.get_issue(&issue_id).ok().flatten());
        if let Ok(updated) = self
            .store
            .move_issue_to_position(&issue_id, status, position)
        {
            self.refresh_issues();
            if let Some(prev) = prev {
                if prev.status != updated.status {
                    self.notify_space_issue_moved(&updated, prev.status, cx);
                } else if prev.position != updated.position {
                    self.notify_space_issue_reordered(&updated, prev.position, cx);
                }
            }
        } else {
            self.refresh_issues();
        }
        cx.notify();
    }

    fn assign_issue_bot(
        &mut self,
        issue_id: String,
        bot_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(mut issue) = self.issues.iter().find(|i| i.id == issue_id).cloned() else {
            return;
        };
        issue.assigned_bot_id = bot_id;
        let _ = self.store.update_issue(&issue);
        self.refresh_issues();
        cx.notify();
    }

    fn save_selected_issue(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sel_id) = self.selected_issue_id.clone() else {
            return;
        };
        let Some(mut issue) = self.issues.iter().find(|i| i.id == sel_id).cloned() else {
            return;
        };
        let title = self
            .issue_edit_title_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let mut changed_fields: Vec<&str> = Vec::new();
        if !title.is_empty() && title != issue.title {
            issue.title = title;
            changed_fields.push("title");
        }
        let new_description = self.issue_edit_desc_input.read(cx).value().to_string();
        if new_description != issue.description {
            issue.description = new_description;
            changed_fields.push("description");
        }
        let updated_ok = self.store.update_issue(&issue).is_ok();
        self.issue_editing = false;
        self.refresh_issues();
        if updated_ok && !changed_fields.is_empty() {
            self.notify_space_issue_updated(&issue, &changed_fields, cx);
        }
        self.issue_overlay_focus_handle.focus(window, cx);
        cx.notify();
    }

    // ---- Deep Links (jarvis://) & Markdown Rendering ----

    /// Builds a Markdown `TextView` that intercepts `jarvis://` links in-app,
    /// auto-links unambiguous `<SpaceName>#N` Kanban issue references across all
    /// spaces, and passes standard external URLs (`https://`, `http://`, `mailto:`, etc.)
    /// to the OS.
    fn markdown_view(
        &self,
        id: impl Into<gpui::ElementId>,
        markdown: impl Into<SharedString>,
        cx: &Context<Self>,
    ) -> TextView {
        let raw: SharedString = markdown.into();
        let processed: SharedString =
            if raw.contains('#') && !self.all_space_issue_numbers.is_empty() {
                let rewritten = autolink_issue_refs_markdown_multi(
                    raw.as_ref(),
                    &self.all_space_issue_numbers,
                );
                if rewritten == raw.as_ref() {
                    raw
                } else {
                    SharedString::from(rewritten)
                }
            } else {
                raw
            };
        let weak = cx.entity().downgrade();
        TextView::markdown(id, processed).on_link_click(move |url, event, window, cx| {
            let is_primary_click = match event {
                gpui::ClickEvent::Mouse(click) => {
                    matches!(click.up.button, gpui::MouseButton::Left | gpui::MouseButton::Middle)
                }
                gpui::ClickEvent::Keyboard(_) => true,
                gpui::ClickEvent::Touch(click) => !click.long_press,
            };
            if !is_primary_click {
                return;
            }
            let url_str = url.to_string();
            if !JarvisLink::is_jarvis_uri(&url_str) {
                cx.open_url(&url_str);
                return;
            }
            let _ = weak.update(cx, |this, cx| {
                this.handle_jarvis_link_url(&url_str, window, cx);
            });
        })
    }

    fn push_toast(
        &self,
        kind: NotificationType,
        message: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.push_notification(Notification::new().with_type(kind).message(message), cx);
    }

    fn open_jarvis_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.jarvis_panel_open = true;
        self.jarvis_messages = self
            .store
            .load_messages(&self.jarvis_bot.session_id)
            .unwrap_or_default();
        self.jarvis_scroll_handle.scroll_to_bottom();
        self.jarvis_composer_input
            .update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    fn resolve_space_by_id_or_name(&self, space_ref: &str) -> Option<SpaceMeta> {
        if let Ok(Some(space)) = self.store.get_space(space_ref) {
            return Some(space);
        }
        let spaces = self.store.list_spaces().unwrap_or_default();
        if let Some(exact_name) = spaces
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(space_ref))
        {
            return Some(exact_name.clone());
        }
        // Fallback: unambiguous UUID prefix match (at least 4 chars).
        if space_ref.len() >= 4 {
            let needle = space_ref.to_ascii_lowercase();
            let matches: Vec<_> = spaces
                .into_iter()
                .filter(|s| s.id.to_ascii_lowercase().starts_with(&needle))
                .collect();
            if matches.len() == 1 {
                return matches.into_iter().next();
            }
        }
        None
    }

    fn resolve_issue_by_ref(&self, issue_ref: &IssueRef) -> Result<IssueMeta, String> {
        match issue_ref {
            IssueRef::Id(id) => {
                if let Ok(Some(issue)) = self.store.get_issue(id) {
                    return Ok(issue);
                }
                if id.len() >= 4 {
                    let needle = id.to_ascii_lowercase();
                    let mut matches = Vec::new();
                    for space in self.store.list_spaces().unwrap_or_default() {
                        for issue in self
                            .store
                            .list_issues_in_space(&space.id)
                            .unwrap_or_default()
                        {
                            if issue.id.to_ascii_lowercase().starts_with(&needle) {
                                matches.push(issue);
                            }
                        }
                    }
                    if matches.len() == 1 {
                        return Ok(matches.remove(0));
                    }
                    if matches.len() > 1 {
                        return Err(format!(
                            "Multiple issues match prefix '{id}'. Use a full issue ID or space/number link."
                        ));
                    }
                }
                Err(format!("Issue not found: {id}"))
            }
            IssueRef::SpaceNumber { space, number } => {
                let Some(resolved_space) = self.resolve_space_by_id_or_name(space) else {
                    return Err(format!("Space not found: {space}"));
                };
                match self.store.get_issue_by_number(&resolved_space.id, *number) {
                    Ok(Some(issue)) => Ok(issue),
                    _ => Err(format!(
                        "Issue #{number} not found in space \"{}\"",
                        resolved_space.name
                    )),
                }
            }
        }
    }

    fn handle_jarvis_link_url(
        &mut self,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match JarvisLink::parse(url) {
            Ok(link) => self.navigate_jarvis_link(link, window, cx),
            Err(err) => {
                self.push_toast(
                    NotificationType::Warning,
                    format!("Invalid Jarvis link: {err}"),
                    window,
                    cx,
                );
            }
        }
    }

    fn navigate_jarvis_link(
        &mut self,
        link: JarvisLink,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match link {
            JarvisLink::Space(space_ref) => {
                let Some(space) = self.resolve_space_by_id_or_name(&space_ref) else {
                    self.push_toast(
                        NotificationType::Warning,
                        format!("Space not found: {space_ref}"),
                        window,
                        cx,
                    );
                    return;
                };
                if !self.spaces.iter().any(|s| s.id == space.id) {
                    self.spaces = self.store.list_spaces().unwrap_or_default();
                }
                if self.active_space_id != space.id {
                    self.switch_space(space.id, window, cx);
                } else if self.active_view == ActiveView::Settings {
                    self.active_view = if self.active_bot.is_some() {
                        ActiveView::Bot
                    } else {
                        ActiveView::Chat
                    };
                    cx.notify();
                }
            }

            JarvisLink::Issue(issue_ref) => match self.resolve_issue_by_ref(&issue_ref) {
                Ok(issue) => {
                    if !self.spaces.iter().any(|s| s.id == issue.space_id) {
                        self.spaces = self.store.list_spaces().unwrap_or_default();
                    }
                    if self.active_space_id != issue.space_id {
                        self.switch_space(issue.space_id.clone(), window, cx);
                    }
                    // Close the floating Jarvis panel if open so it doesn't obscure the right-side issue drawer.
                    self.jarvis_panel_open = false;
                    self.open_issues_view(cx);
                    self.select_issue(issue.id, window, cx);
                }
                Err(msg) => {
                    self.push_toast(NotificationType::Warning, msg, window, cx);
                }
            },

            JarvisLink::Session(session_id) => {
                // If this session belongs to a bot, focus that bot's view directly.
                if session_id == self.jarvis_bot.session_id {
                    self.open_jarvis_panel(window, cx);
                    return;
                }
                if let Ok(Some(bot)) = self.store.get_bot_by_session_id(&session_id) {
                    if bot.id == self.jarvis_bot.id {
                        self.open_jarvis_panel(window, cx);
                        return;
                    }
                    if !self.spaces.iter().any(|s| s.id == bot.space_id) {
                        self.spaces = self.store.list_spaces().unwrap_or_default();
                    }
                    if self.active_space_id != bot.space_id {
                        self.switch_space(bot.space_id.clone(), window, cx);
                    }
                    self.select_bot(bot.id, window, cx);
                    return;
                }

                let Ok(Some(meta)) = self.store.get_session(&session_id) else {
                    self.push_toast(
                        NotificationType::Warning,
                        format!("Session not found: {session_id}"),
                        window,
                        cx,
                    );
                    return;
                };

                if !meta.space_id.is_empty() {
                    if !self.spaces.iter().any(|s| s.id == meta.space_id) {
                        self.spaces = self.store.list_spaces().unwrap_or_default();
                    }
                    if self.spaces.iter().any(|s| s.id == meta.space_id)
                        && self.active_space_id != meta.space_id
                    {
                        self.switch_space(meta.space_id.clone(), window, cx);
                    }
                }

                // If this is a subagent session with a parent tool call, focus the parent session and subagent drawer.
                if let (Some(parent_sid), Some(tc_id)) = (
                    meta.parent_session_id.as_deref(),
                    meta.parent_tool_call_id.as_deref(),
                ) {
                    if self.store.get_session(parent_sid).ok().flatten().is_some() {
                        self.select_session(parent_sid.to_string(), window, cx);
                        self.open_subagent_panel_for_tool_call(tc_id, cx);
                        return;
                    }
                }

                let is_archived = meta.archived_at.is_some();
                let title = meta.title.clone();
                self.select_session(meta.id, window, cx);
                if is_archived {
                    self.push_toast(
                        NotificationType::Info,
                        format!("Viewing archived session \"{title}\""),
                        window,
                        cx,
                    );
                }
            }

            JarvisLink::Bot(bot_id) => {
                if bot_id == self.jarvis_bot.id || bot_id.eq_ignore_ascii_case("jarvis") {
                    self.open_jarvis_panel(window, cx);
                    return;
                }
                let Ok(Some(bot)) = self.store.get_bot(&bot_id) else {
                    self.push_toast(
                        NotificationType::Warning,
                        format!("Bot not found: {bot_id}"),
                        window,
                        cx,
                    );
                    return;
                };
                if bot.id == self.jarvis_bot.id {
                    self.open_jarvis_panel(window, cx);
                    return;
                }
                if !self.spaces.iter().any(|s| s.id == bot.space_id) {
                    self.spaces = self.store.list_spaces().unwrap_or_default();
                }
                if self.active_space_id != bot.space_id {
                    self.switch_space(bot.space_id.clone(), window, cx);
                }
                self.select_bot(bot.id, window, cx);
            }
        }
    }

    fn jump_to_session_message(
        &mut self,
        session_id: String,
        message_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_issue_overlay(window, cx);

        // Open the target session (bot, Jarvis panel, subagent, or coding session).
        if session_id == self.jarvis_bot.session_id {
            self.open_jarvis_panel(window, cx);
            return;
        }
        if let Ok(Some(bot)) = self.store.get_bot_by_session_id(&session_id) {
            if bot.id == self.jarvis_bot.id {
                self.open_jarvis_panel(window, cx);
                return;
            }
            if !self.spaces.iter().any(|s| s.id == bot.space_id) {
                self.spaces = self.store.list_spaces().unwrap_or_default();
            }
            if self.active_space_id != bot.space_id {
                self.switch_space(bot.space_id.clone(), window, cx);
            }
            self.select_bot(bot.id, window, cx);
        } else {
            let Ok(Some(meta)) = self.store.get_session(&session_id) else {
                self.push_toast(
                    NotificationType::Warning,
                    format!("Session not found: {session_id}"),
                    window,
                    cx,
                );
                return;
            };
            if !meta.space_id.is_empty() {
                if !self.spaces.iter().any(|s| s.id == meta.space_id) {
                    self.spaces = self.store.list_spaces().unwrap_or_default();
                }
                if self.spaces.iter().any(|s| s.id == meta.space_id)
                    && self.active_space_id != meta.space_id
                {
                    self.switch_space(meta.space_id.clone(), window, cx);
                }
            }
            if let (Some(parent_sid), Some(tc_id)) = (
                meta.parent_session_id.as_deref(),
                meta.parent_tool_call_id.as_deref(),
            ) {
                if self.store.get_session(parent_sid).ok().flatten().is_some() {
                    self.select_session(parent_sid.to_string(), window, cx);
                    self.open_subagent_panel_for_tool_call(tc_id, cx);
                    return;
                }
            }
            let is_archived = meta.archived_at.is_some();
            let title = meta.title.clone();
            self.select_session(meta.id, window, cx);
            if is_archived {
                self.push_toast(
                    NotificationType::Info,
                    format!("Viewing archived session \"{title}\""),
                    window,
                    cx,
                );
            }
        }

        if let Some(mid) = message_id {
            self.pending_scroll_to_bottom = false;
            self.pending_scroll_to_message_id = Some(mid.clone());
            self.highlighted_message_id = Some(mid);
            self.highlight_generation = self.highlight_generation.wrapping_add(1);
            let generation = self.highlight_generation;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(6))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.highlight_generation == generation {
                        this.highlighted_message_id = None;
                        cx.notify();
                    }
                });
            })
            .detach();
            cx.notify();
        }
    }

    fn delete_issue(&mut self, issue_id: String, cx: &mut Context<Self>) {
        let deleted = self
            .issues
            .iter()
            .find(|i| i.id == issue_id)
            .cloned()
            .or_else(|| self.store.get_issue(&issue_id).ok().flatten());
        let deleted_ok = self.store.delete_issue(&issue_id).is_ok();
        if self.selected_issue_id.as_deref() == Some(issue_id.as_str()) {
            self.selected_issue_id = None;
            self.selected_issue_comments.clear();
            self.selected_issue_links.clear();
            self.reset_issue_overlay_ui_state();
            self.issue_editing = false;
        }
        self.refresh_issues();
        if deleted_ok {
            if let Some(issue) = deleted {
                self.notify_space_issue_deleted(&issue, cx);
            }
        }
        cx.notify();
    }

    fn send_issue_to_bot(&mut self, issue_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut issue) = self.issues.iter().find(|i| i.id == issue_id).cloned() else {
            return;
        };
        let bot = issue
            .assigned_bot_id
            .as_deref()
            .and_then(|bid| self.store.get_bot(bid).ok().flatten())
            .or_else(|| self.bots.first().cloned())
            .or_else(|| self.ensure_space_bot_for(&self.active_space_id));
        let Some(bot) = bot else {
            return;
        };
        if issue.assigned_bot_id.as_deref() != Some(bot.id.as_str()) {
            issue.assigned_bot_id = Some(bot.id.clone());
            let _ = self.store.update_issue(&issue);
            self.refresh_issues();
        }
        if issue.status == IssueStatus::Todo {
            let _ = self.store.move_issue(&issue.id, IssueStatus::InProgress);
            self.refresh_issues();
        }
        let _ = self.store.link_issue_to_session(
            &issue.id,
            &bot.session_id,
            None,
            "send_to_bot",
            Some(&issue.title),
        );
        let space_name = self
            .spaces
            .iter()
            .find(|s| s.id == issue.space_id)
            .map(|s| s.name.as_str())
            .unwrap_or(&issue.space_id);
        let issue_ref = format!("#{space_name}/{}", issue.number);
        let prompt = if issue.description.trim().is_empty() {
            format!("Please work on issue {issue_ref}:\n\n**{}**", issue.title)
        } else {
            format!(
                "Please work on issue {issue_ref}:\n\n**{}**\n\n{}",
                issue.title,
                issue.description.trim()
            )
        };
        self.select_bot(bot.id.clone(), window, cx);
        let mut content = vec![ContentBlock::Text { text: prompt }];
        for path in &issue.image_paths {
            if let Ok(img_att) = ImageAttachment::from_file(path) {
                content.push(ContentBlock::Image(img_att));
            }
        }
        if self.is_session_running(&bot.session_id) {
            let msg = Message::new(Role::User, content);
            if self.store.enqueue_pending_message(&bot.session_id, &msg).is_ok() {
                self.session_runs
                    .entry(bot.session_id.clone())
                    .or_default()
                    .pending_messages
                    .push(msg);
            }
        } else {
            self.start_turn_for_session(&bot.session_id, content, cx);
        }
        cx.notify();
    }

    fn switch_provider_and_model(
        &mut self,
        provider_id: &str,
        model_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let resolved_model = model_id.unwrap_or_else(|| match provider_id {
            "vertex" => "gemini-2.5-pro".to_string(),
            "openai" => "gpt-4o".to_string(),
            "anthropic" => "claude-sonnet-4-20250514".to_string(),
            _ => String::new(),
        });

        if let Some(session) = &mut self.active_session {
            session.provider_id = provider_id.to_string();
            session.model_id = resolved_model.clone();
            let _ = self
                .store
                .update_session_model(&session.id, provider_id, &resolved_model);
            self.refresh_sessions();
        }
        cx.notify();
    }

    fn persist_all_settings(&mut self, cx: &mut Context<Self>) {
        let mut v_cfg = self.vertex_provider.current_config();
        v_cfg.project_id = self.vertex_project_input.read(cx).value().trim().to_string();
        let loc = self.vertex_location_input.read(cx).value().trim().to_string();
        v_cfg.location = if loc.is_empty() {
            "global".to_string()
        } else {
            loc
        };
        self.vertex_provider.update_config(v_cfg.clone());

        let mut oa_cfg = self.openai_provider.current_config();
        let oa_url = self.openai_base_url_input.read(cx).value().trim().to_string();
        if !oa_url.is_empty() {
            oa_cfg.base_url = oa_url;
        }
        let oa_key = self.openai_api_key_input.read(cx).value().trim().to_string();
        oa_cfg.api_key = if oa_key.is_empty() { None } else { Some(oa_key) };
        self.openai_provider.set_config(oa_cfg.clone());

        let mut custom_openai_cfgs = Vec::with_capacity(self.custom_openai.len());
        for entry in &self.custom_openai {
            let mut cfg = entry.provider.current_config();
            let name = entry.name_input.read(cx).value().trim().to_string();
            if !name.is_empty() {
                cfg.name = name;
            }
            cfg.base_url = entry.base_url_input.read(cx).value().trim().to_string();
            let key = entry.api_key_input.read(cx).value().trim().to_string();
            cfg.api_key = if key.is_empty() { None } else { Some(key) };
            entry.provider.set_config(cfg.clone());
            custom_openai_cfgs.push(cfg);
        }

        let mut an_cfg = self.anthropic_provider.current_config();
        let an_url = self
            .anthropic_base_url_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if !an_url.is_empty() {
            an_cfg.base_url = an_url;
        }
        let an_key = self
            .anthropic_api_key_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        an_cfg.api_key = if an_key.is_empty() { None } else { Some(an_key) };
        self.anthropic_provider.set_config(an_cfg.clone());

        let retention_raw = self
            .archive_retention_days_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if let Ok(days) = retention_raw.parse::<u32>() {
            self.archive_retention_days = days;
        }

        let max_subagents_raw = self
            .max_subagents_per_session_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if let Ok(limit) = max_subagents_raw.parse::<usize>() {
            self.max_subagents_per_session = limit;
        }

        let settings = AppSettings {
            theme: self.theme_mode.clone(),
            thinking_level: self.thinking_level,
            permission_mode: self.permission_mode,
            classifier: self.classifier.clone(),
            last_space_id: Some(self.active_space_id.clone()),
            archive_retention_days: self.archive_retention_days,
            max_subagents_per_session: self.max_subagents_per_session,
            global_hotkey: self.global_hotkey,
            vertex: v_cfg,
            openai: oa_cfg,
            custom_openai: custom_openai_cfgs,
            anthropic: an_cfg,
        };
        let _ = self
            .store
            .purge_expired_archived_sessions(self.archive_retention_days);
        match settings.save(&self.data_dir) {
            Ok(()) => {
                self.settings_feedback = Some(format!(
                    "Saved to {}",
                    AppSettings::file_path(&self.data_dir).display()
                ));
            }
            Err(e) => {
                self.settings_feedback = Some(format!("Failed to save settings: {e}"));
            }
        }
        cx.notify();
    }

    fn test_vertex_adc(&mut self, cx: &mut Context<Self>) {
        self.vertex_adc_test_status = Some(("Testing ADC token acquisition…".to_string(), false));
        cx.notify();

        let (tx, mut rx) = futures_mpsc::unbounded::<(String, bool)>();
        let provider = self.vertex_provider.clone();
        self.runtime.spawn(async move {
            let result = match provider.resolve_adc_token().await {
                Ok((token, quota)) => {
                    let preview: String = token.chars().take(12).collect();
                    let qp = quota.unwrap_or_else(|| "(none)".to_string());
                    (
                        format!("ADC OK — acquired token ({preview}…), quota project: {qp}"),
                        false,
                    )
                }
                Err(err) => (format!("ADC Error: {err}"), true),
            };
            let _ = tx.unbounded_send(result);
        });

        cx.spawn(async move |this, cx| {
            if let Some(status) = rx.next().await {
                let _ = this.update(cx, |app, cx| {
                    app.vertex_adc_test_status = Some(status);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn test_and_fetch_openai_models(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let base_url = self.openai_base_url_input.read(cx).value().trim().to_string();
        let api_key_raw = self.openai_api_key_input.read(cx).value().trim().to_string();
        let api_key = if api_key_raw.is_empty() {
            None
        } else {
            Some(api_key_raw)
        };

        if base_url.is_empty() {
            self.openai_test_status = Some(("Please enter a Base URL first.".to_string(), true));
            cx.notify();
            return;
        }

        self.openai_test_status = Some((
            format!("Testing {}/models…", base_url.trim_end_matches('/')),
            false,
        ));
        cx.notify();

        let (tx, mut rx) = futures_mpsc::unbounded::<std::result::Result<Vec<String>, String>>();
        let provider = self.openai_provider.clone();
        self.runtime.spawn(async move {
            let res = provider
                .fetch_models_from(&base_url, api_key.as_deref())
                .await
                .map_err(|e| e.to_string());
            let _ = tx.unbounded_send(res);
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Some(res) = rx.next().await {
                let _ = this.update_in(cx, |app, window, cx| {
                    match res {
                        Ok(models) => {
                            let count = models.len();
                            app.openai_discovered_models = models.clone();
                            app.openai_discovery_started = true;

                            // If the configured session models are empty or still the untouched
                            // hardcoded defaults that don't exist on this remote endpoint,
                            // seed them from the fetched remote models.
                            if !models.is_empty() {
                                let current = app.openai_provider.current_config().models;
                                let default_models =
                                    jarvis_providers::OpenAiConfig::default().models;
                                let is_stale_default = current.is_empty()
                                    || (current == default_models
                                        && !current.iter().any(|m| models.contains(m)));
                                if is_stale_default {
                                    let seeded: Vec<String> =
                                        models.iter().take(3).cloned().collect();
                                    app.openai_provider.replace_models(seeded);
                                }
                            }

                            app.openai_test_status = Some((
                                if count == 0 {
                                    "Connected — endpoint returned 0 models".to_string()
                                } else {
                                    format!(
                                        "Connected — fetched {count} model{} from remote",
                                        if count == 1 { "" } else { "s" }
                                    )
                                },
                                false,
                            ));
                            app.sync_model_select(window, cx);
                        }
                        Err(err) => {
                            app.openai_test_status =
                                Some((format!("Connection failed: {err}"), true));
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn test_and_fetch_custom_openai_models(
        &mut self,
        provider_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.custom_openai.iter_mut().find(|e| e.id == provider_id) else {
            return;
        };
        let base_url = entry.base_url_input.read(cx).value().trim().to_string();
        let api_key_raw = entry.api_key_input.read(cx).value().trim().to_string();
        let api_key = if api_key_raw.is_empty() {
            None
        } else {
            Some(api_key_raw)
        };

        if base_url.is_empty() {
            entry.test_status = Some(("Please enter a Base URL first.".to_string(), true));
            cx.notify();
            return;
        }

        entry.test_status = Some((
            format!("Testing {}/models…", base_url.trim_end_matches('/')),
            false,
        ));
        let provider = entry.provider.clone();
        cx.notify();

        let (tx, mut rx) = futures_mpsc::unbounded::<std::result::Result<Vec<String>, String>>();
        self.runtime.spawn(async move {
            let res = provider
                .fetch_models_from(&base_url, api_key.as_deref())
                .await
                .map_err(|e| e.to_string());
            let _ = tx.unbounded_send(res);
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Some(res) = rx.next().await {
                let _ = this.update_in(cx, |app, window, cx| {
                    if let Some(entry) = app.custom_openai.iter_mut().find(|e| e.id == provider_id)
                    {
                        match res {
                            Ok(models) => {
                                let count = models.len();
                                entry.discovered_models = models.clone();
                                entry.discovery_started = true;
                                if !models.is_empty()
                                    && entry.provider.current_config().models.is_empty()
                                {
                                    let seeded: Vec<String> =
                                        models.iter().take(3).cloned().collect();
                                    entry.provider.replace_models(seeded);
                                }
                                entry.test_status = Some((
                                    if count == 0 {
                                        "Connected — endpoint returned 0 models".to_string()
                                    } else {
                                        format!(
                                            "Connected — fetched {count} model{} from remote",
                                            if count == 1 { "" } else { "s" }
                                        )
                                    },
                                    false,
                                ));
                                app.sync_model_select(window, cx);
                            }
                            Err(err) => {
                                entry.test_status =
                                    Some((format!("Connection failed: {err}"), true));
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn pick_attachments(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach images or files".into()),
        });

        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await {
                let _ = this.update(cx, |app, cx| {
                    for path in paths {
                        if is_image_path(&path) {
                            if let Ok(img_att) = ImageAttachment::from_file(&path) {
                                app.pending_attachments
                                    .push(PendingAttachment::Image(img_att));
                            }
                        } else if let Ok(file_att) = FileAttachment::from_file(&path) {
                            app.pending_attachments
                                .push(PendingAttachment::File(file_att));
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn remove_attachment(&mut self, id: &str, cx: &mut Context<Self>) {
        self.pending_attachments.retain(|a| a.id() != id);
        cx.notify();
    }

    fn try_paste_image_from_clipboard(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(item) = cx.read_from_clipboard() else {
            return false;
        };
        let mut attached = false;
        for entry in item.entries() {
            if let ClipboardEntry::Image(clip_img) = entry {
                let bytes = clip_img.bytes();
                if bytes.is_empty() {
                    continue;
                }
                let (ext, media_type) = match clip_img.format() {
                    ImageFormat::Png => ("png", "image/png"),
                    ImageFormat::Jpeg => ("jpg", "image/jpeg"),
                    ImageFormat::Webp => ("webp", "image/webp"),
                    ImageFormat::Gif => ("gif", "image/gif"),
                    ImageFormat::Bmp => ("bmp", "image/bmp"),
                    ImageFormat::Tiff => ("tiff", "image/tiff"),
                    ImageFormat::Svg => ("svg", "image/svg+xml"),
                    ImageFormat::Ico => ("ico", "image/x-icon"),
                    ImageFormat::Pnm => ("pnm", "image/x-portable-anymap"),
                };
                let id = jarvis_core::new_id();
                let filename = format!("pasted-{}.{ext}", &id[..8]);
                let attachments_dir = self.data_dir.join("attachments");
                let source_path = if std::fs::create_dir_all(&attachments_dir).is_ok() {
                    let p = attachments_dir.join(&filename);
                    if std::fs::write(&p, bytes).is_ok() {
                        Some(p)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let img_att = ImageAttachment {
                    id,
                    media_type: media_type.to_string(),
                    data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
                    filename: Some(filename),
                    source_path,
                };
                self.pending_attachments
                    .push(PendingAttachment::Image(img_att));
                attached = true;
            }
        }
        if attached {
            cx.notify();
        }
        attached
    }

    fn active_session_id(&self) -> Option<&str> {
        self.active_session.as_ref().map(|s| s.id.as_str())
    }

    fn active_run(&self) -> Option<&SessionRunState> {
        self.active_session_id()
            .and_then(|id| self.session_runs.get(id))
    }

    fn is_session_running(&self, session_id: &str) -> bool {
        self.session_runs
            .get(session_id)
            .map(|r| r.is_running)
            .unwrap_or(false)
    }

    fn scroll_chat_to_bottom(&mut self) {
        self.pending_scroll_to_bottom = true;
    }

    fn scroll_chat_to_bottom_if_sticky(&mut self) {
        let max_y = self.chat_list_state.max_offset_for_scrollbar().y;
        let cur_y = -self.chat_list_state.scroll_px_offset_for_scrollbar().y;
        if max_y <= px(0.0) || (max_y - cur_y) <= px(48.0) {
            self.pending_scroll_to_bottom = true;
        }
    }

    fn prune_idle_session_runs(&mut self) {
        let active_id = self.active_session.as_ref().map(|s| s.id.as_str());
        let active_sub_id = self.active_subagent_session.as_ref().map(|s| s.id.as_str());
        self.session_runs.retain(|id, run| {
            Some(id.as_str()) == active_id
                || Some(id.as_str()) == active_sub_id
                || !run.is_idle()
        });
    }

    fn compute_timeline_fingerprint(&self) -> TimelineFingerprint {
        let active_run = self.active_run();
        TimelineFingerprint {
            session_id: self.active_session.as_ref().map(|s| s.id.clone()),
            messages_len: self.messages.len(),
            first_message_id: self.messages.first().map(|m| m.id.clone()),
            last_message_id: self.messages.last().map(|m| m.id.clone()),
            live_thinking_len: active_run.map(|r| r.live_thinking.len()).unwrap_or(0),
            live_text_len: active_run.map(|r| r.live_text.len()).unwrap_or(0),
            live_tool_id: active_run
                .and_then(|r| r.live_running_tool.as_ref())
                .map(|t| t.id.clone()),
            pending_question_id: active_run
                .and_then(|r| r.pending_question.as_ref())
                .map(|q| q.id.clone()),
            notices_len: active_run.map(|r| r.notices.len()).unwrap_or(0),
            pending_messages_len: active_run.map(|r| r.pending_messages.len()).unwrap_or(0),
            last_pending_id: active_run
                .and_then(|r| r.pending_messages.last())
                .map(|m| m.id.clone()),
        }
    }

    fn ensure_timeline_fresh(&mut self) {
        let fingerprint = self.compute_timeline_fingerprint();
        if fingerprint != self.cached_timeline_fingerprint {
            let session_changed =
                fingerprint.session_id != self.cached_timeline_fingerprint.session_id;

            let active_run = self.active_run();
            let live_thinking = active_run.map(|r| r.live_thinking.as_str()).unwrap_or("");
            let live_text = active_run.map(|r| r.live_text.as_str()).unwrap_or("");
            let live_running_tool = active_run.and_then(|r| r.live_running_tool.as_ref());
            let empty_notices: &[(String, bool)] = &[];
            let notices = active_run
                .map(|r| r.notices.as_slice())
                .unwrap_or(empty_notices);
            let empty_pending: &[Message] = &[];
            let pending_messages = active_run
                .map(|r| r.pending_messages.as_slice())
                .unwrap_or(empty_pending);
            let pending_question = active_run.and_then(|r| r.pending_question.as_ref());

            let raw_timeline = build_timeline(
                &self.messages,
                live_thinking,
                live_text,
                live_running_tool,
                pending_question,
                notices,
                pending_messages,
            );

            let mut new_items = Vec::with_capacity(raw_timeline.len());
            for item in raw_timeline {
                match item {
                    TimelineItem::UserMessage {
                        id,
                        message_id,
                        text,
                        images,
                        files,
                        pending,
                        created_at,
                    } => {
                        new_items.push(CachedTimelineItem::UserMessage {
                            id,
                            message_id,
                            text,
                            images,
                            files,
                            pending,
                            created_at,
                        });
                    }
                    TimelineItem::ActivityGroup {
                        id,
                        entries,
                        in_progress,
                        live_status,
                    } => {
                        new_items.push(CachedTimelineItem::ActivityGroup {
                            id,
                            entries,
                            in_progress,
                            live_status,
                        });
                    }
                    TimelineItem::AskUser {
                        id,
                        prompt,
                        options,
                        allow_multiple,
                        allow_freeform,
                        status,
                    } => {
                        new_items.push(CachedTimelineItem::AskUser {
                            id,
                            prompt,
                            options,
                            allow_multiple,
                            allow_freeform,
                            status,
                        });
                    }
                    TimelineItem::AssistantText {
                        id,
                        message_id,
                        text,
                        created_at,
                    } => {
                        new_items.push(CachedTimelineItem::AssistantText {
                            id,
                            message_id,
                            text,
                            created_at,
                        });
                    }
                    TimelineItem::Notice { id, text, is_error } => {
                        new_items.push(CachedTimelineItem::Notice { id, text, is_error });
                    }
                }
            }

            if session_changed {
                self.chat_list_state.reset(new_items.len());
            } else {
                let old_len = self.cached_timeline.len();
                let new_len = new_items.len();
                let common_prefix = self
                    .cached_timeline
                    .iter()
                    .zip(new_items.iter())
                    .take_while(|(a, b)| a.unchanged_key() == b.unchanged_key())
                    .count();
                if common_prefix < old_len || common_prefix < new_len {
                    self.chat_list_state
                        .splice(common_prefix..old_len, new_len - common_prefix);
                }
            }

            self.cached_timeline = new_items;
            self.cached_timeline_fingerprint = fingerprint;
        }

        if let Some(target_mid) = self.pending_scroll_to_message_id.take() {
            self.pending_scroll_to_bottom = false;
            let found_ix = self.cached_timeline.iter().position(|item| match item {
                CachedTimelineItem::UserMessage { message_id, .. } => message_id == &target_mid,
                CachedTimelineItem::AssistantText { message_id, .. } => {
                    message_id.as_deref() == Some(target_mid.as_str())
                }
                _ => false,
            });
            if let Some(item_ix) = found_ix {
                self.chat_list_state.scroll_to(ListOffset {
                    item_ix,
                    offset_in_item: px(0.),
                });
            }
        } else if self.pending_scroll_to_bottom {
            self.pending_scroll_to_bottom = false;
            let count = self.chat_list_state.item_count();
            self.chat_list_state.scroll_to(ListOffset {
                item_ix: count,
                offset_in_item: px(0.),
            });
        }
    }

    fn start_turn_for_session(
        &mut self,
        session_id: &str,
        content: Vec<ContentBlock>,
        cx: &mut Context<Self>,
    ) {
        self.start_turn_for_session_inner(
            session_id,
            vec![Message::new(Role::User, content)],
            false,
            cx,
        );
    }

    fn start_turn_for_session_messages(
        &mut self,
        session_id: &str,
        user_messages: Vec<Message>,
        cx: &mut Context<Self>,
    ) {
        self.start_turn_for_session_inner(session_id, user_messages, false, cx);
    }

    fn start_turn_for_session_inner(
        &mut self,
        session_id: &str,
        user_messages: Vec<Message>,
        unattended: bool,
        cx: &mut Context<Self>,
    ) {
        if user_messages.is_empty() {
            return;
        }
        let Some(session) = self
            .store
            .get_session(session_id)
            .ok()
            .flatten()
            .or_else(|| {
                self.active_session
                    .as_ref()
                    .filter(|s| s.id == session_id)
                    .cloned()
            })
        else {
            return;
        };
        if session.archived_at.is_some() {
            return;
        }

        let mut bot_meta = self.store.get_bot_by_session_id(&session.id).ok().flatten();
        if let Some(ref bot) = bot_meta {
            if !should_allow_bot_turn(bot.paused, unattended) {
                return;
            }
            if let Some(resumed) = maybe_auto_resume_bot_for_turn(&self.store, bot, unattended) {
                self.known_paused_bots.remove(&resumed.id);
                self.refresh_bots();
                self.refresh_active_bot_schedules();
                self.refresh_active_bot_inbox();
                cx.notify();
                bot_meta = Some(resumed);
            }
        }

        let cancel = CancellationToken::new();
        let run = self.session_runs.entry(session.id.clone()).or_default();
        run.notices.clear();
        run.live_thinking.clear();
        run.live_text.clear();
        run.live_running_tool = None;
        run.pending_question = None;
        run.pending_approval = None;
        run.selected_question_options.clear();
        run.is_running = true;
        run.cancel_token = Some(cancel.clone());

        let effective_thinking = bot_meta
            .as_ref()
            .map(|b| b.thinking_level)
            .unwrap_or(self.thinking_level);
        let thinking_level = if model_supports_thinking(&session.provider_id, &session.model_id) {
            Some(effective_thinking)
        } else {
            None
        };

        let config = AgentRunConfig {
            session_id: session.id.clone(),
            provider_id: session.provider_id.clone(),
            model_id: session.model_id.clone(),
            working_dir: session.working_dir.clone(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level,
            max_subagents: self.max_subagents_per_session,
            permission_mode: self.effective_permission_mode(),
            unattended,
            classifier: self.classifier.clone(),
            allowed_tools: None,
        };

        let agent = self.agent.clone();
        let mut history = self.store.load_messages(&session.id).unwrap_or_else(|_| {
            if self
                .active_session
                .as_ref()
                .map(|s| s.id == session.id)
                .unwrap_or(false)
            {
                self.messages.clone()
            } else {
                Vec::new()
            }
        });
        self.runtime.spawn(async move {
            let _ = agent
                .run_turn_with_messages(&config, &mut history, user_messages, cancel)
                .await;
        });

        if self
            .active_session
            .as_ref()
            .map(|s| s.id == session.id)
            .unwrap_or(false)
        {
            self.scroll_chat_to_bottom();
        }
        cx.notify();
    }

    fn dispatch_pending_messages(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if self.is_session_running(session_id) {
            return;
        }
        let mut pending = self
            .store
            .drain_pending_messages(session_id)
            .unwrap_or_default();
        if pending.is_empty() {
            return;
        }
        self.session_runs
            .entry(session_id.to_string())
            .or_default()
            .pending_messages
            .clear();
        pending.retain(message_has_content);
        if !pending.is_empty() {
            self.start_turn_for_session_messages(session_id, pending, cx);
        }
    }

    fn handle_scheduled_wakeup(&mut self, task: ScheduledTask, cx: &mut Context<Self>) {
        let Ok(Some(session)) = self.store.get_session(&task.session_id) else {
            return;
        };
        if session.archived_at.is_some() {
            return;
        }
        if let Ok(Some(bot)) = self.store.get_bot_by_session_id(&session.id) {
            if self
                .active_bot
                .as_ref()
                .map(|b| b.session_id.as_str())
                == Some(session.id.as_str())
            {
                self.refresh_active_bot_schedules();
                cx.notify();
            }
            if bot.paused {
                return;
            }
            if let Some(msg) = enqueue_bot_schedule_fired(&self.store, &task) {
                if self.refresh_bot_inbox_if_active(&msg.bot_id) {
                    cx.notify();
                }
                self.maybe_trigger_immediate_bot_inbox_wakeup(&msg.bot_id, cx);
            }
            return;
        }

        let header = match task.label.as_deref() {
            Some(label) => format!("[Scheduled wake-up: {label} ({})]", task.id),
            None => format!("[Scheduled wake-up: {}]", task.id),
        };
        let text = format!("{header}\n{}", task.prompt);
        let blocks = vec![ContentBlock::Text { text }];

        if self.is_session_running(&session.id) {
            let queued_msg = Message::new(Role::User, blocks);
            if self
                .store
                .enqueue_pending_message(&session.id, &queued_msg)
                .is_ok()
            {
                self.session_runs
                    .entry(session.id)
                    .or_default()
                    .pending_messages
                    .push(queued_msg);
                cx.notify();
            }
        } else {
            self.start_turn_for_session_inner(
                &session.id,
                vec![Message::new(Role::User, blocks)],
                true,
                cx,
            );
        }
    }

    fn handle_async_subagent_finished(
        &mut self,
        parent_session_id: &str,
        subagent_id: &str,
        title: &str,
        summary: &str,
        stop_reason: &StopReason,
        steps: usize,
        cx: &mut Context<Self>,
    ) {
        let session = self.store.get_session(parent_session_id).ok().flatten();
        let parent_exists = session.is_some();
        let parent_archived = session
            .as_ref()
            .map(|s| s.archived_at.is_some())
            .unwrap_or(false);
        let parent_running = self.is_session_running(parent_session_id);

        let route = decide_async_subagent_parent_route(
            parent_exists,
            parent_archived,
            stop_reason,
            parent_running,
        );
        if route == AsyncSubagentParentRoute::Ignore {
            return;
        }
        let Some(session) = session else {
            return;
        };

        let text =
            format_subagent_completion_message(subagent_id, title, stop_reason, steps, summary);
        let blocks = vec![ContentBlock::Text { text }];

        match route {
            AsyncSubagentParentRoute::Ignore => {}
            AsyncSubagentParentRoute::EnqueuePending => {
                let queued_msg = Message::new(Role::User, blocks);
                if self
                    .store
                    .enqueue_pending_message(&session.id, &queued_msg)
                    .is_ok()
                {
                    self.session_runs
                        .entry(session.id)
                        .or_default()
                        .pending_messages
                        .push(queued_msg);
                    cx.notify();
                }
            }
            AsyncSubagentParentRoute::StartImmediateTurn => {
                self.start_turn_for_session_inner(
                    &session.id,
                    vec![Message::new(Role::User, blocks)],
                    true,
                    cx,
                );
            }
        }
    }

    fn deliver_bot_inbox_wakeup(&mut self, wakeup: BotInboxWakeup, cx: &mut Context<Self>) {
        let Ok(Some(session)) = self.store.get_session(&wakeup.bot.session_id) else {
            return;
        };
        if session.archived_at.is_some() {
            return;
        }
        if let Ok(Some(bot)) = self.store.get_bot(&wakeup.bot.id) {
            if bot.paused {
                return;
            }
        }

        let blocks = vec![ContentBlock::Text {
            text: wakeup.prompt,
        }];
        if self.is_session_running(&session.id) {
            let queued_msg = Message::new(Role::User, blocks);
            if self
                .store
                .enqueue_pending_message(&session.id, &queued_msg)
                .is_ok()
            {
                self.session_runs
                    .entry(session.id)
                    .or_default()
                    .pending_messages
                    .push(queued_msg);
                cx.notify();
            }
        } else {
            self.start_turn_for_session_inner(
                &session.id,
                vec![Message::new(Role::User, blocks)],
                true,
                cx,
            );
        }
        if self.refresh_bot_inbox_if_active(&wakeup.bot.id) {
            cx.notify();
        }
    }

    fn emit_app_started_events(&mut self, cx: &mut Context<Self>) {
        let meta = AppStartedMetadata::current();
        let messages = enqueue_app_started_events(&self.store, &meta);
        tracing::info!(
            count = messages.len(),
            pid = meta.pid,
            version = %meta.version,
            "emitted app_started inbox events to space manager bots"
        );
        for msg in messages {
            self.maybe_trigger_immediate_bot_inbox_wakeup(&msg.bot_id, cx);
        }
    }

    fn is_bot_idle(&self, bot_session_id: &str) -> bool {
        if self.is_session_running(bot_session_id) {
            return false;
        }
        let has_in_memory_pending = self
            .session_runs
            .get(bot_session_id)
            .map(|r| !r.pending_messages.is_empty())
            .unwrap_or(false);
        if has_in_memory_pending {
            return false;
        }
        let has_stored_pending = self
            .store
            .list_pending_messages(bot_session_id)
            .map(|msgs| !msgs.is_empty())
            .unwrap_or(false);
        !has_stored_pending
    }

    fn maybe_flush_bot_inbox_on_idle(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if !self.is_bot_idle(session_id) {
            return;
        }
        if let Ok(Some(bot)) = self.store.get_bot_by_session_id(session_id) {
            self.maybe_trigger_immediate_bot_inbox_wakeup(&bot.id, cx);
        }
    }

    fn maybe_trigger_immediate_bot_inbox_wakeup(
        &mut self,
        bot_id: &str,
        cx: &mut Context<Self>,
    ) {
        let bot_is_idle = self
            .store
            .get_bot(bot_id)
            .ok()
            .flatten()
            .map(|bot| self.is_bot_idle(&bot.session_id))
            .unwrap_or(false);
        if let Ok(Some(wakeup)) = claim_bot_inbox_wakeup(
            &self.store,
            bot_id,
            BotInboxWakeupMode::Immediate,
            bot_is_idle,
            chrono::Utc::now(),
        ) {
            self.deliver_bot_inbox_wakeup(wakeup, cx);
        } else if self.refresh_bot_inbox_if_active(bot_id) {
            cx.notify();
        }
    }

    fn notify_space_session_created(&mut self, session: &SessionMeta, cx: &mut Context<Self>) {
        if let Some(msg) = enqueue_space_session_event(
            &self.store,
            session,
            "session_created",
            jarvis_core::InboxSeverity::Info,
            &format!("Session created: {}", session.title),
            &format!(
                "New coding session '{}' (id: {}) was created in this space.",
                session.title, session.id
            ),
            serde_json::json!({}),
        ) {
            self.maybe_trigger_immediate_bot_inbox_wakeup(&msg.bot_id, cx);
        }
    }

    fn extract_session_finish_snippet(&self, session_id: &str) -> String {
        let messages = if self.active_session.as_ref().map(|s| s.id.as_str()) == Some(session_id) {
            self.messages.clone()
        } else {
            self.store.load_messages(session_id).unwrap_or_default()
        };

        extract_session_finish_snippet_from_messages(&messages)
    }

    fn notify_space_session_finished(&mut self, session_id: &str, cx: &mut Context<Self>) {
        let Ok(Some(session)) = self.store.get_session(session_id) else {
            return;
        };
        let snippet = self.extract_session_finish_snippet(session_id);
        let body = format_session_finish_body(&session.title, &session.id, &snippet);
        if let Some(msg) = enqueue_space_session_event(
            &self.store,
            &session,
            "session_finished",
            jarvis_core::InboxSeverity::Info,
            &format!("Session finished: {}", session.title),
            &body,
            serde_json::json!({ "summary": snippet }),
        ) {
            self.maybe_trigger_immediate_bot_inbox_wakeup(&msg.bot_id, cx);
        }
    }

    fn notify_space_session_failed(
        &mut self,
        session_id: &str,
        error_message: &str,
        cx: &mut Context<Self>,
    ) {
        let Ok(Some(session)) = self.store.get_session(session_id) else {
            return;
        };
        let body = format!(
            "Session '{}' (id: {}) failed with an error:\n{}",
            session.title, session.id, error_message
        );
        if let Some(msg) = enqueue_space_session_event(
            &self.store,
            &session,
            "session_failed",
            jarvis_core::InboxSeverity::Urgent,
            &format!("Session failed: {}", session.title),
            &body,
            serde_json::json!({ "error": error_message }),
        ) {
            self.maybe_trigger_immediate_bot_inbox_wakeup(&msg.bot_id, cx);
        }
    }

    fn notify_space_issue_created(&mut self, issue: &IssueMeta, cx: &mut Context<Self>) {
        if let Some(msg) = enqueue_issue_created(&self.store, issue) {
            self.maybe_trigger_immediate_bot_inbox_wakeup(&msg.bot_id, cx);
        }
    }

    fn notify_space_issue_updated(
        &mut self,
        issue: &IssueMeta,
        changed_fields: &[&str],
        cx: &mut Context<Self>,
    ) {
        if let Some(msg) = enqueue_issue_updated(&self.store, issue, changed_fields) {
            self.maybe_trigger_immediate_bot_inbox_wakeup(&msg.bot_id, cx);
        }
    }

    fn notify_space_issue_moved(
        &mut self,
        issue: &IssueMeta,
        from_status: IssueStatus,
        cx: &mut Context<Self>,
    ) {
        if let Some(msg) = enqueue_issue_moved(&self.store, issue, from_status) {
            self.maybe_trigger_immediate_bot_inbox_wakeup(&msg.bot_id, cx);
        }
    }

    fn notify_space_issue_reordered(
        &mut self,
        issue: &IssueMeta,
        from_position: i64,
        cx: &mut Context<Self>,
    ) {
        if let Some(msg) = enqueue_issue_reordered(&self.store, issue, from_position) {
            self.maybe_trigger_immediate_bot_inbox_wakeup(&msg.bot_id, cx);
        }
    }

    fn notify_space_issue_deleted(&mut self, issue: &IssueMeta, cx: &mut Context<Self>) {
        if let Some(msg) = enqueue_issue_deleted(&self.store, issue) {
            self.maybe_trigger_immediate_bot_inbox_wakeup(&msg.bot_id, cx);
        }
    }

    fn remove_pending_message(
        &mut self,
        session_id: &str,
        message_id: &str,
        cx: &mut Context<Self>,
    ) {
        let _ = self.store.remove_pending_message(message_id);
        if let Some(run) = self.session_runs.get_mut(session_id) {
            run.pending_messages.retain(|m| m.id != message_id);
        }
        cx.notify();
    }

    fn send_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.active_session.clone() else {
            return;
        };
        let text = self.composer_input.read(cx).value().trim().to_string();
        if text.is_empty() && self.pending_attachments.is_empty() {
            if !self.is_session_running(&session.id) {
                self.dispatch_pending_messages(&session.id, cx);
            }
            return;
        }

        let title_prompt = (session.title == "New Session" && !text.is_empty())
            .then(|| text.clone());

        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(ContentBlock::Text { text });
        }
        for att in self.pending_attachments.drain(..) {
            match att {
                PendingAttachment::Image(i) => content.push(ContentBlock::Image(i)),
                PendingAttachment::File(f) => content.push(ContentBlock::File(f)),
            }
        }

        self.composer_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        if let Some(draft) = self.session_drafts.get_mut(&session.id) {
            draft.composer_text.clear();
            draft.pending_attachments.clear();
            if draft.is_empty() {
                self.session_drafts.remove(&session.id);
            }
        }

        // If the agent is currently paused waiting on an `ask_user` prompt, sending a new
        // message dismisses/declines that question, collapses it, records a matching ToolResult
        // so provider history stays valid, and immediately starts a new turn with the user's message.
        self.dispatch_user_content_to_active_session(
            &session.id,
            content,
            title_prompt,
            window,
            cx,
        );
    }

    fn dispatch_user_content_to_active_session(
        &mut self,
        session_id: &str,
        content: Vec<ContentBlock>,
        title_prompt: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if content.is_empty() {
            return;
        }

        let dismissed_question = self
            .session_runs
            .get_mut(session_id)
            .and_then(|r| r.pending_question.take());
        if let Some(req) = dismissed_question {
            if let Some(run) = self.session_runs.get_mut(session_id) {
                if let Some(token) = run.cancel_token.take() {
                    token.cancel();
                }
                run.suppressed_interrupts += 1;
                run.is_running = false;
                run.live_running_tool = None;
                run.selected_question_options.clear();
            }
            self.question_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.agent.question_broker.cancel_session(session_id);

            if !req.tool_call_id.is_empty() {
                let already_has_result = self.messages.iter().any(|m| {
                    m.role == Role::Tool
                        && m.content.iter().any(|b| {
                            matches!(b, ContentBlock::ToolResult(r) if r.tool_call_id == req.tool_call_id)
                        })
                });
                if !already_has_result {
                    let declined_msg = Message::tool_result(ToolResult::text(
                        &req.tool_call_id,
                        "ask_user",
                        "User declined to answer.",
                    ));
                    let _ = self.store.append_message(session_id, &declined_msg);
                    self.messages.push(declined_msg);
                }
            }

            let mut queued = self
                .store
                .drain_pending_messages(session_id)
                .unwrap_or_default();
            if let Some(run) = self.session_runs.get_mut(session_id) {
                run.pending_messages.clear();
            }
            queued.retain(message_has_content);
            queued.push(Message::new(Role::User, content));
            self.start_turn_for_session_messages(session_id, queued, cx);
            return;
        }

        let is_running = self.is_session_running(session_id);
        let has_pending = !self
            .session_runs
            .get(session_id)
            .map(|r| r.pending_messages.is_empty())
            .unwrap_or(true);

        if is_running || has_pending {
            let pending_msg = Message::new(Role::User, content);
            let _ = self.store.enqueue_pending_message(session_id, &pending_msg);
            self.session_runs
                .entry(session_id.to_string())
                .or_default()
                .pending_messages
                .push(pending_msg);
            if !is_running {
                self.dispatch_pending_messages(session_id, cx);
            } else {
                self.scroll_chat_to_bottom();
                cx.notify();
            }
        } else {
            self.start_turn_for_session(session_id, content, cx);
        }

        if let Some(prompt) = title_prompt {
            self.spawn_session_title_generation(session_id.to_string(), prompt, cx);
        }
    }

    fn interrupt_session_by_id(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if let Some(run) = self.session_runs.get_mut(session_id) {
            if let Some(token) = run.cancel_token.take() {
                token.cancel();
            }
            run.is_running = false;
            run.live_running_tool = None;
            run.pending_question = None;
            run.pending_approval = None;
            run.selected_question_options.clear();
        }
        self.agent.question_broker.cancel_session(session_id);
        self.agent.approval_broker.cancel_session(session_id);
        self.agent.subagents.cancel_parent_subagents(session_id);
        cx.notify();
    }

    fn interrupt_session(&mut self, cx: &mut Context<Self>) {
        if let Some(session_id) = self.active_session.as_ref().map(|s| s.id.clone()) {
            self.interrupt_session_by_id(&session_id, cx);
        }
    }

    fn click_question_option(
        &mut self,
        opt_id: String,
        allow_multiple: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session_id) = self.active_session.as_ref().map(|s| s.id.clone()) else {
            return;
        };
        let freeform_empty = self.question_input.read(cx).value().trim().is_empty();
        {
            let Some(run) = self.session_runs.get_mut(&session_id) else {
                return;
            };
            if allow_multiple {
                if !run.selected_question_options.remove(&opt_id) {
                    run.selected_question_options.insert(opt_id);
                }
            } else if !freeform_empty && run.selected_question_options.contains(&opt_id) {
                run.selected_question_options.remove(&opt_id);
            } else {
                run.selected_question_options.clear();
                run.selected_question_options.insert(opt_id);
            }
        }
        // Hybrid single-choice UX: if single-select and freeform input is empty, submit immediately.
        if !allow_multiple && freeform_empty {
            self.submit_question_answer(window, cx);
        } else {
            cx.notify();
        }
    }

    fn decline_question(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session_id) = self.active_session.as_ref().map(|s| s.id.clone()) else {
            return;
        };
        let req = {
            let Some(run) = self.session_runs.get_mut(&session_id) else {
                return;
            };
            run.selected_question_options.clear();
            run.pending_question.take()
        };
        let Some(req) = req else {
            return;
        };
        self.question_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.agent
            .question_broker
            .submit_answer(QuestionAnswer::declined(req.id));
        cx.notify();
    }

    fn submit_approval(
        &mut self,
        session_id: &str,
        decision: ApprovalDecision,
        cx: &mut Context<Self>,
    ) {
        let Some(req) = self
            .session_runs
            .get_mut(session_id)
            .and_then(|run| run.pending_approval.take())
        else {
            return;
        };
        self.agent.approval_broker.submit(&req.id, decision);
        cx.notify();
    }

    fn submit_question_answer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session_id) = self.active_session.as_ref().map(|s| s.id.clone()) else {
            return;
        };
        let (req, selected) = {
            let Some(run) = self.session_runs.get_mut(&session_id) else {
                return;
            };
            let Some(req) = run.pending_question.take() else {
                return;
            };
            let selected: Vec<String> = run.selected_question_options.drain().collect();
            (req, selected)
        };
        let freeform = self.question_input.read(cx).value().trim().to_string();
        self.question_input
            .update(cx, |s, cx| s.set_value("", window, cx));

        let answer = QuestionAnswer {
            question_id: req.id,
            selected_options: selected,
            freeform_text: if freeform.is_empty() {
                None
            } else {
                Some(freeform)
            },
            declined: false,
        };
        self.agent.question_broker.submit_answer(answer);
        cx.notify();
    }

    fn copy_active_session_id(&mut self, cx: &mut Context<Self>) {
        let Some(sess) = &self.active_session else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(sess.id.clone()));
        self.copied_session_id = true;
        cx.notify();

        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(1500))
                .await;
            let _ = this.update(cx, |app, cx| {
                app.copied_session_id = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn copy_message(
        &mut self,
        msg_id: String,
        format: &'static str,
        content: String,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(content));
        self.copied_message = Some((msg_id.clone(), format));
        cx.notify();

        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(1500))
                .await;
            let _ = this.update(cx, |app, cx| {
                if app
                    .copied_message
                    .as_ref()
                    .map(|(id, fmt)| id == &msg_id && *fmt == format)
                    .unwrap_or(false)
                {
                    app.copied_message = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    fn render_message_copy_bar(
        &self,
        msg_id: &str,
        fork_message_id: Option<String>,
        group_name: SharedString,
        raw_text: &str,
        created_at: Option<DateTime<Utc>>,
        align_end: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let has_text = !raw_text.trim().is_empty();
        let copied_text = self
            .copied_message
            .as_ref()
            .map(|(id, fmt)| id == msg_id && *fmt == "text")
            .unwrap_or(false);
        let copied_md = self
            .copied_message
            .as_ref()
            .map(|(id, fmt)| id == msg_id && *fmt == "markdown")
            .unwrap_or(false);
        let any_copied = copied_text || copied_md;

        let id_for_text = msg_id.to_string();
        let raw_for_text = raw_text.to_string();
        let id_for_md = msg_id.to_string();
        let raw_for_md = raw_text.to_string();
        let fork_btn_id = SharedString::from(format!("fork-msg-{msg_id}"));
        let timestamp_label = created_at
            .map(|ts| format_message_local_timestamp(ts.with_timezone(&Local), Local::now()));

        div()
            .w_full()
            .flex()
            .items_center()
            .when(align_end, |el| el.justify_end())
            .when(!align_end, |el| el.justify_start())
            .gap_1()
            .opacity(if any_copied { 1.0 } else { 0.0 })
            .group_hover(group_name, |s| s.opacity(1.0))
            .when(has_text, |el| {
                el.child(
                    Button::new(SharedString::from(format!("copy-text-{msg_id}")))
                        .ghost()
                        .xsmall()
                        .icon(if copied_text {
                            Icon::new(IconName::Check).text_color(rgb(0x3fb950))
                        } else {
                            Icon::new(IconName::Copy)
                        })
                        .label(if copied_text { "Copied" } else { "Text" })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let plain = markdown_to_plain_text(&raw_for_text);
                            this.copy_message(id_for_text.clone(), "text", plain, cx);
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("copy-md-{msg_id}")))
                        .ghost()
                        .xsmall()
                        .icon(if copied_md {
                            Icon::new(IconName::Check).text_color(rgb(0x3fb950))
                        } else {
                            Icon::new(IconName::Copy)
                        })
                        .label(if copied_md { "Copied" } else { "Markdown" })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.copy_message(
                                id_for_md.clone(),
                                "markdown",
                                raw_for_md.clone(),
                                cx,
                            );
                        })),
                )
            })
            .when_some(fork_message_id, |el, target_msg_id| {
                el.child(
                    Button::new(fork_btn_id)
                        .ghost()
                        .xsmall()
                        .icon(Icon::new(IconName::Redo2))
                        .label("Fork")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.fork_session_from_message(target_msg_id.clone(), window, cx);
                        })),
                )
            })
            .when_some(timestamp_label, |el, ts| {
                el.child(
                    div()
                        .when(!align_end, |el| el.ml_auto())
                        .pl_2()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(ts),
                )
            })
    }

    fn toggle_group(&mut self, group_id: String, cx: &mut Context<Self>) {
        if !self.expanded_groups.remove(&group_id) {
            self.expanded_groups.insert(group_id);
        }
        cx.notify();
    }

    fn toggle_item(&mut self, item_id: String, cx: &mut Context<Self>) {
        if !self.expanded_items.remove(&item_id) {
            self.expanded_items.insert(item_id);
        }
        cx.notify();
    }

    fn toggle_event_notification(&mut self, message_id: String, cx: &mut Context<Self>) {
        if !self.expanded_event_notifications.remove(&message_id) {
            self.expanded_event_notifications.insert(message_id);
        }
        cx.notify();
    }

    fn toggle_message_collapse(
        &mut self,
        override_key: String,
        currently_expanded: bool,
        cx: &mut Context<Self>,
    ) {
        toggle_message_collapse_override(
            &mut self.message_collapse_overrides,
            override_key,
            currently_expanded,
        );
        cx.notify();
    }

    fn render_message_collapse_toggle(
        &self,
        btn_id: SharedString,
        override_key: String,
        is_expanded: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .mt_1()
            .flex()
            .items_center()
            .justify_start()
            .child(
                Button::new(btn_id)
                    .ghost()
                    .xsmall()
                    .icon(Icon::new(if is_expanded {
                        IconName::ChevronUp
                    } else {
                        IconName::ChevronDown
                    }))
                    .label(if is_expanded {
                        "Show less"
                    } else {
                        "Show more"
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_message_collapse(override_key.clone(), is_expanded, cx);
                    })),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_event_notification(
        &self,
        dom_id_prefix: &str,
        id: &str,
        message_id: &str,
        parsed: ParsedEventNotification,
        pending: bool,
        pending_session_id: Option<String>,
        is_running: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let is_structured_bot_inbox =
            parsed.kind.is_bot_inbox() && !parsed.bot_inbox_items.is_empty();
        let is_collapsible = !parsed.body.is_empty();
        let expanded = is_collapsible && self.expanded_event_notifications.contains(message_id);
        let toggle_key = message_id.to_string();

        let header_content = if is_structured_bot_inbox {
            let mut rows = div()
                .id(SharedString::from(format!("{dom_id_prefix}-evt-{id}")))
                .flex_1()
                .min_w_0()
                .px_2p5()
                .py_1p5()
                .when(is_collapsible, |el| {
                    let header_toggle_key = toggle_key.clone();
                    el.cursor_pointer()
                        .hover(|s| s.bg(theme.secondary))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_event_notification(header_toggle_key.clone(), cx);
                        }))
                })
                .flex()
                .flex_col()
                .gap_1();

            for (idx, item) in parsed.bot_inbox_items.iter().enumerate() {
                let severity_color = match item.severity.as_str() {
                    "URGENT" => gpui::Hsla::from(rgb(0xf85149)),
                    "WARNING" => gpui::Hsla::from(rgb(0xd29922)),
                    "INFO" => gpui::Hsla::from(rgb(0x58a6ff)),
                    _ => theme.muted_foreground,
                };
                let mut row = div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_1p5()
                            .py_0p5()
                            .rounded_full()
                            .bg(theme.background)
                            .border_1()
                            .border_color(severity_color.opacity(0.35))
                            .text_size(px(10.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(severity_color)
                            .child(item.severity.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(theme.background)
                            .text_size(px(10.0))
                            .text_color(theme.muted_foreground)
                            .child(item.event_type.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.foreground)
                            .truncate()
                            .child(item.key_param.clone().unwrap_or_default()),
                    );

                if idx == 0 && is_collapsible {
                    let toggle_icon = if expanded {
                        IconName::ChevronUp
                    } else {
                        IconName::ChevronDown
                    };
                    row = row.child(
                        div()
                            .flex_shrink_0()
                            .ml_1()
                            .flex()
                            .items_center()
                            .gap_0p5()
                            .text_size(px(11.0))
                            .text_color(theme.muted_foreground)
                            .child(if expanded { "Hide" } else { "Details" })
                            .child(
                                Icon::new(toggle_icon)
                                    .xsmall()
                                    .text_color(theme.muted_foreground),
                            ),
                    );
                }

                rows = rows.child(row);
            }

            rows.into_any_element()
        } else if is_collapsible {
            let chevron = if expanded {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            };
            let header_toggle_key = toggle_key.clone();
            div()
                .id(SharedString::from(format!("{dom_id_prefix}-evt-{id}")))
                .flex_1()
                .min_w_0()
                .px_2p5()
                .py_1p5()
                .cursor_pointer()
                .hover(|s| s.bg(theme.secondary))
                .flex()
                .items_center()
                .gap_2()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_event_notification(header_toggle_key.clone(), cx);
                }))
                .child(
                    Icon::new(chevron)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(parsed.title),
                )
                .into_any_element()
        } else {
            div()
                .id(SharedString::from(format!("{dom_id_prefix}-evt-{id}")))
                .flex_1()
                .min_w_0()
                .px_2p5()
                .py_1p5()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(parsed.title),
                )
                .into_any_element()
        };

        let mut header_row = div()
            .w_full()
            .min_w_0()
            .flex()
            .items_center()
            .child(header_content);

        if pending {
            let mut pending_controls = div()
                .pr_2()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(gpui::Hsla::from(rgb(0xd29922)))
                        .child("◌ Pending"),
                );

            if let Some(sid) = pending_session_id {
                if !is_running {
                    let sid_send = sid.clone();
                    pending_controls = pending_controls.child(
                        Button::new(SharedString::from(format!(
                            "{dom_id_prefix}-send-pending-{id}"
                        )))
                        .ghost()
                        .xsmall()
                        .label("Send now")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.dispatch_pending_messages(&sid_send, cx);
                        })),
                    );
                }
                let mid_rm = message_id.to_string();
                pending_controls = pending_controls.child(
                    Button::new(SharedString::from(format!(
                        "{dom_id_prefix}-rm-pending-{id}"
                    )))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.remove_pending_message(&sid, &mid_rm, cx);
                    })),
                );
            }

            header_row = header_row.child(pending_controls);
        }

        let mut card = div()
            .w_full()
            .flex_shrink_0()
            .rounded_md()
            .overflow_hidden()
            .bg(theme.secondary.opacity(0.55))
            .border_1()
            .border_color(if pending {
                gpui::Hsla::from(rgb(0xd29922))
            } else {
                theme.border
            })
            .flex()
            .flex_col()
            .child(header_row);

        if expanded && !parsed.body.is_empty() {
            card = card.child(
                div()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_left()
                    .text_color(theme.foreground)
                    .child(
                        self.markdown_view(
                            SharedString::from(format!("{dom_id_prefix}-evt-md-{id}")),
                            parsed.body,
                            cx,
                        )
                        .w_full()
                        .text_left()
                        .selectable(true),
                    ),
            );
        }

        card.into_any_element()
    }

    fn open_subagent_panel_for_tool_call(&mut self, tool_call_id: &str, cx: &mut Context<Self>) {
        if let Ok(Some(sub_meta)) = self.store.get_subagent_session_by_tool_call(tool_call_id) {
            let messages = self.store.load_messages(&sub_meta.id).unwrap_or_default();
            let trailing_notices = self
                .store
                .load_trailing_notices(&sub_meta.id)
                .unwrap_or_default();
            if !trailing_notices.is_empty() {
                let run = self.session_runs.entry(sub_meta.id.clone()).or_default();
                if !run.is_running && run.notices.is_empty() {
                    run.notices = trailing_notices;
                }
            }
            self.active_subagent_session = Some(sub_meta);
            self.subagent_messages = messages;
            self.subagent_scroll_handle.scroll_to_bottom();
            cx.notify();
        }
    }

    fn close_subagent_panel(&mut self, cx: &mut Context<Self>) {
        self.active_subagent_session = None;
        self.subagent_messages.clear();
        self.resizing_subagent_panel = false;
        self.prune_idle_session_runs();
        cx.notify();
    }

    fn handle_agent_event(&mut self, event: AgentEvent, cx: &mut Context<Self>) {
        let active_id = self.active_session.as_ref().map(|s| s.id.clone());
        let active_sub_id = self
            .active_subagent_session
            .as_ref()
            .map(|s| s.id.clone());
        let jarvis_session_id = self.jarvis_bot.session_id.clone();
        let mut should_auto_scroll = false;
        let mut should_auto_scroll_subagent = false;
        let mut should_auto_scroll_jarvis = false;

        match event {
            AgentEvent::TurnStart { session_id } => {
                let run = self.session_runs.entry(session_id).or_default();
                run.is_running = true;
            }
            AgentEvent::MessageAdded {
                session_id,
                message,
            } => {
                if let Some(run) = self.session_runs.get_mut(&session_id) {
                    run.live_thinking.clear();
                    run.live_text.clear();
                    if message.role == Role::User {
                        run.pending_messages.retain(|m| m.id != message.id);
                    }
                }
                if active_id.as_deref() == Some(session_id.as_str()) {
                    if !self.messages.iter().any(|m| m.id == message.id) {
                        self.messages.push(message.clone());
                    }
                    should_auto_scroll = true;
                }
                if jarvis_session_id == session_id {
                    if !self.jarvis_messages.iter().any(|m| m.id == message.id) {
                        self.jarvis_messages.push(message.clone());
                    }
                    should_auto_scroll_jarvis = true;
                }
                if active_sub_id.as_deref() == Some(session_id.as_str()) {
                    if !self.subagent_messages.iter().any(|m| m.id == message.id) {
                        self.subagent_messages.push(message);
                    }
                    should_auto_scroll_subagent = true;
                }
                self.refresh_sessions();
            }
            AgentEvent::ThinkingDelta { session_id, delta } => {
                if active_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll = true;
                }
                if jarvis_session_id == session_id {
                    should_auto_scroll_jarvis = true;
                }
                if active_sub_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll_subagent = true;
                }
                let run = self.session_runs.entry(session_id).or_default();
                run.live_thinking.push_str(&delta);
            }
            AgentEvent::TextDelta { session_id, delta } => {
                if active_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll = true;
                }
                if jarvis_session_id == session_id {
                    should_auto_scroll_jarvis = true;
                }
                if active_sub_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll_subagent = true;
                }
                let run = self.session_runs.entry(session_id).or_default();
                run.live_text.push_str(&delta);
            }
            AgentEvent::ToolCallStarted { session_id, call } => {
                if active_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll = true;
                }
                if jarvis_session_id == session_id {
                    should_auto_scroll_jarvis = true;
                }
                if active_sub_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll_subagent = true;
                }
                let run = self.session_runs.entry(session_id).or_default();
                run.live_running_tool = Some(call);
            }
            AgentEvent::ToolCallFinished { session_id, result } => {
                if active_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll = true;
                }
                if active_sub_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll_subagent = true;
                }
                if let Some(run) = self.session_runs.get_mut(&session_id) {
                    run.live_running_tool = None;
                }
                if result.tool_name == crate::bot_inbox_tool::BOT_INBOX_TOOL_NAME
                    && self
                        .active_bot
                        .as_ref()
                        .map(|b| b.session_id.as_str())
                        == Some(session_id.as_str())
                {
                    self.refresh_active_bot_inbox();
                }
            }
            AgentEvent::SubagentStarted { session_id, .. } => {
                if active_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll = true;
                }
            }
            AgentEvent::SubagentFinished {
                session_id,
                subagent_id,
                title,
                summary,
                stop_reason,
                steps,
                is_async,
                ..
            } => {
                if active_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll = true;
                }
                if is_async {
                    self.handle_async_subagent_finished(
                        &session_id,
                        &subagent_id,
                        &title,
                        &summary,
                        &stop_reason,
                        steps,
                        cx,
                    );
                }
            }
            AgentEvent::QuestionAsked { request } => {
                if active_id.as_deref() == Some(request.session_id.as_str()) {
                    should_auto_scroll = true;
                }
                let run = self
                    .session_runs
                    .entry(request.session_id.clone())
                    .or_default();
                run.pending_question = Some(request);
                run.selected_question_options.clear();
            }
            AgentEvent::QuestionAnswered { session_id, .. } => {
                if let Some(run) = self.session_runs.get_mut(&session_id) {
                    run.pending_question = None;
                    run.selected_question_options.clear();
                }
            }
            AgentEvent::ApprovalRequested { request } => {
                if active_id.as_deref() == Some(request.session_id.as_str()) {
                    should_auto_scroll = true;
                }
                let run = self
                    .session_runs
                    .entry(request.session_id.clone())
                    .or_default();
                run.pending_approval = Some(request);
            }
            AgentEvent::ApprovalResolved { session_id, .. } => {
                if let Some(run) = self.session_runs.get_mut(&session_id) {
                    run.pending_approval = None;
                }
            }
            AgentEvent::ToolPolicyEvaluated {
                session_id,
                tool_name,
                source,
                verdict,
                reason,
                ..
            } => {
                if verdict == PolicyVerdict::Deny {
                    let src_label = match source {
                        PolicyDecisionSource::Rule => "Policy",
                        PolicyDecisionSource::Classifier => "Safety classifier",
                        PolicyDecisionSource::User => "User",
                        PolicyDecisionSource::CircuitBreaker => "Circuit breaker",
                    };
                    let run = self.session_runs.entry(session_id).or_default();
                    run.notices
                        .push((format!("{src_label} blocked `{tool_name}`: {reason}"), true));
                }
            }
            AgentEvent::Interrupted { session_id } => {
                if let Some(run) = self.session_runs.get(&session_id) {
                    if run.suppressed_interrupts > 0 {
                        return;
                    }
                }
                if active_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll = true;
                }
                let run = self.session_runs.entry(session_id).or_default();
                run.notices
                    .push(("Session interrupted by user.".to_string(), false));
                run.is_running = false;
                run.cancel_token = None;
                run.live_running_tool = None;
                run.pending_question = None;
                run.pending_approval = None;
                run.selected_question_options.clear();
            }
            AgentEvent::TurnEnd {
                session_id,
                stop_reason,
            } => {
                if stop_reason == StopReason::Interrupted {
                    if let Some(run) = self.session_runs.get_mut(&session_id) {
                        if run.suppressed_interrupts > 0 {
                            run.suppressed_interrupts -= 1;
                            return;
                        }
                    }
                }
                let stop_notice = turn_end_failure_notice(&stop_reason);
                let failure_to_notify = stop_notice.clone();
                if let Some(notice) = stop_notice {
                    if active_id.as_deref() == Some(session_id.as_str()) {
                        should_auto_scroll = true;
                    }
                    let run = self.session_runs.entry(session_id.clone()).or_default();
                    run.notices.push((notice, true));
                    run.is_running = false;
                    run.cancel_token = None;
                    run.live_running_tool = None;
                } else if let Some(run) = self.session_runs.get_mut(&session_id) {
                    run.is_running = false;
                    run.cancel_token = None;
                    run.live_running_tool = None;
                }
                if self
                    .active_bot
                    .as_ref()
                    .map(|b| b.session_id.as_str())
                    == Some(session_id.as_str())
                {
                    self.refresh_active_bot_schedules();
                    self.refresh_active_bot_inbox();
                }
                self.refresh_sessions();
                if self.active_view == ActiveView::Settings
                    && self.settings_tab == SettingsTab::Stats
                {
                    self.refresh_stats_summary();
                }
                if let Some(failure_msg) = failure_to_notify {
                    self.notify_space_session_failed(&session_id, &failure_msg, cx);
                } else if !matches!(
                    stop_reason,
                    StopReason::Interrupted
                        | StopReason::Error
                        | StopReason::MaxTokens
                        | StopReason::Other(_)
                ) {
                    self.maybe_autocompact_bot(&session_id);
                    self.notify_space_session_finished(&session_id, cx);
                    self.dispatch_pending_messages(&session_id, cx);
                    self.maybe_flush_bot_inbox_on_idle(&session_id, cx);
                }
                self.prune_idle_session_runs();
            }
            AgentEvent::Error {
                session_id,
                message,
            } => {
                if active_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll = true;
                }
                if jarvis_session_id == session_id {
                    should_auto_scroll_jarvis = true;
                }
                let error_copy = message.clone();
                let run = self.session_runs.entry(session_id.clone()).or_default();
                run.notices.push((message, true));
                run.is_running = false;
                run.cancel_token = None;
                run.live_running_tool = None;
                self.notify_space_session_failed(&session_id, &error_copy, cx);
            }
        }
        if should_auto_scroll {
            self.scroll_chat_to_bottom_if_sticky();
        }
        if should_auto_scroll_subagent {
            self.subagent_scroll_handle.scroll_to_bottom();
        }
        if should_auto_scroll_jarvis {
            self.jarvis_scroll_handle.scroll_to_bottom();
        }
        cx.notify();
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_id = self.active_session.as_ref().map(|s| s.id.clone());
        let active_bot_id = self.active_bot.as_ref().map(|b| b.id.clone());
        let in_settings = self.active_view == ActiveView::Settings;
        let in_issues = self.active_view == ActiveView::Issues;
        let in_bot = self.active_view == ActiveView::Bot;
        let open_issues_count = self
            .issues
            .iter()
            .filter(|i| i.status != IssueStatus::Done)
            .count();
        let theme = cx.theme();

        div()
            .w(px(260.0))
            .h_full()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.border)
            .child(
                div()
                    .p_3()
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(theme.foreground)
                            .child("JARVIS"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new("new-project-btn")
                                    .ghost()
                                    .small()
                                    .icon(IconName::FolderOpen)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.pick_new_project(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("new-session-btn")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Plus)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_new_session_view(window, cx);
                                    })),
                            ),
                    ),
            )
            // Pinned Space Manager Bot & Issues entries
            .child(
                div()
                    .px_2()
                    .pt_2()
                    .pb_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(self.bots.iter().take(1).map(|bot| {
                        let is_active =
                            in_bot && active_bot_id.as_deref() == Some(bot.id.as_str());
                        let bid = bot.id.clone();
                        let run_state = self.session_runs.get(&bot.session_id);
                        let is_running = run_state.map(|r| r.is_running).unwrap_or(false);
                        let has_q = run_state
                            .map(|r| r.pending_question.is_some())
                            .unwrap_or(false);
                        let active_status = if has_q {
                            Some((gpui::Hsla::from(rgb(0xd29922)), "● Input"))
                        } else if is_running {
                            Some((gpui::Hsla::from(rgb(0x3fb950)), "● Running"))
                        } else if bot.paused {
                            Some((theme.muted_foreground, "Paused"))
                        } else {
                            None
                        };

                        div()
                            .id(SharedString::from(format!("bot-{}", bot.id)))
                            .px_2()
                            .py_1p5()
                            .rounded_md()
                            .bg(if is_active {
                                theme.secondary
                            } else {
                                theme.sidebar
                            })
                            .border_1()
                            .border_color(if is_active {
                                theme.border
                            } else {
                                theme.sidebar
                            })
                            .hover(|s| s.bg(theme.secondary).border_color(theme.border))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_bot(bid.clone(), window, cx);
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .overflow_hidden()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child(bot.icon.clone())
                                    .child(div().truncate().child(bot.name.clone())),
                            )
                            .when_some(active_status, |el, (dot_color, label)| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .text_color(dot_color)
                                        .child(label),
                                )
                            })
                    }))
                    .child(
                        div()
                            .id("sidebar-issues-entry")
                            .px_2()
                            .py_1p5()
                            .rounded_md()
                            .bg(if in_issues {
                                theme.secondary
                            } else {
                                theme.sidebar
                            })
                            .border_1()
                            .border_color(if in_issues {
                                theme.border
                            } else {
                                theme.sidebar
                            })
                            .hover(|s| s.bg(theme.secondary).border_color(theme.border))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_between()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_issues_view(cx);
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child("📋")
                                    .child("Issues"),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .py(px(1.0))
                                    .rounded_sm()
                                    .bg(theme.secondary)
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("{open_issues_count}")),
                            ),
                    ),
            )
            // Collapsible SESSIONS section (flex-1 scrollable)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .border_t_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px_3()
                            .pt_2()
                            .pb_1()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .id("toggle-sessions-section")
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.muted_foreground)
                                    .hover(|s| s.text_color(theme.foreground))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.sessions_section_collapsed =
                                            !this.sessions_section_collapsed;
                                        cx.notify();
                                    }))
                                    .child(if self.sessions_section_collapsed {
                                        "▸"
                                    } else {
                                        "▾"
                                    })
                                    .child(format!("SESSIONS ({})", self.sessions.len())),
                            )
                            .child(
                                Button::new("new-session-section-btn")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_new_session_view(window, cx);
                                    })),
                            ),
                    )
                    .when(!self.sessions_section_collapsed, |el| {
                        el.child(
                            div()
                                .id("session-list")
                                .flex_1()
                                .min_h_0()
                                .overflow_y_scroll()
                                .px_2()
                                .pb_2()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .children(self.sessions.iter().map(|sess| {
                                    let is_active = !in_settings
                                        && !in_issues
                                        && !in_bot
                                        && active_id.as_deref() == Some(sess.id.as_str());
                                    let sid = sess.id.clone();
                                    let sid_del = sess.id.clone();
                                    let title = sess.title.clone();
                                    let title_del = sess.title.clone();
                                    let run_state = self.session_runs.get(&sess.id);
                                    let is_sess_running =
                                        run_state.map(|r| r.is_running).unwrap_or(false);
                                    let has_pending_question = run_state
                                        .map(|r| r.pending_question.is_some())
                                        .unwrap_or(false);
                                    let status_label: Option<&'static str> = if has_pending_question {
                                        Some("Waiting for input")
                                    } else if is_sess_running {
                                        Some("Running…")
                                    } else {
                                        None
                                    };
                                    let group_name =
                                        SharedString::from(format!("sess-item-{}", sess.id));

                                    div()
                                        .id(SharedString::from(format!("sess-{}", sess.id)))
                                        .group(group_name.clone())
                                        .px_2()
                                        .py_2()
                                        .rounded_md()
                                        .bg(if is_active {
                                            theme.secondary
                                        } else {
                                            theme.sidebar
                                        })
                                        .border_1()
                                        .border_color(if is_active {
                                            theme.primary
                                        } else {
                                            theme.sidebar
                                        })
                                        .hover(|s| {
                                            s.bg(theme.secondary).border_color(theme.border)
                                        })
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_1()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.select_session(sid.clone(), window, cx);
                                        }))
                                        .child(
                                            div()
                                                .flex_1()
                                                .overflow_hidden()
                                                .flex()
                                                .flex_col()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.foreground)
                                                        .child(title),
                                                )
                                                .when_some(status_label, |el, label| {
                                                    el.child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(gpui::Hsla::from(rgb(
                                                                0xd29922,
                                                            )))
                                                            .child(label),
                                                    )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!("del-{}", sess.id)))
                                                .px_1()
                                                .rounded_sm()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .opacity(0.0)
                                                .group_hover(group_name, |s| s.opacity(1.0))
                                                .hover(|s| s.text_color(rgb(0xf85149)))
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        cx.stop_propagation();
                                                        this.request_delete(
                                                            PendingDelete::Session {
                                                                session_id: sid_del.clone(),
                                                                session_title: title_del.clone(),
                                                            },
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                ))
                                                .child(Icon::new(IconName::Close).xsmall()),
                                        )
                                })),
                        )
                    }),
            )
            .child(
                // Sidebar bottom: Space dropdown + Settings icon button
                div()
                    .p_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div().flex_1().min_w_0().child(
                            Select::new(&self.space_select)
                                .small()
                                .menu_width(px(210.0)),
                        ),
                    )
                    .child(
                        Button::new("toggle-settings-page-btn")
                            .ghost()
                            .small()
                            .icon(if in_settings {
                                IconName::ArrowLeft
                            } else {
                                IconName::Settings
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.active_view = if this.active_view == ActiveView::Settings {
                                    ActiveView::Chat
                                } else {
                                    this.maybe_start_vertex_discovery(window, cx);
                                    this.maybe_start_openai_discovery(window, cx);
                                    this.maybe_start_custom_openai_discovery(window, cx);
                                    this.refresh_projects();
                                    this.sync_space_select(window, cx);
                                    if this.settings_tab == SettingsTab::Stats {
                                        this.refresh_stats_summary();
                                    } else if this.settings_tab == SettingsTab::SpacesAndProjects {
                                        this.refresh_active_space_plugins(false, cx);
                                    }
                                    ActiveView::Settings
                                };
                                this.settings_feedback = None;
                                cx.notify();
                            })),
                    ),
            )
    }

    fn is_vertex_configured(&self) -> bool {
        !self
            .vertex_provider
            .current_config()
            .project_id
            .trim()
            .is_empty()
    }

    fn is_openai_configured(&self) -> bool {
        let cfg = self.openai_provider.current_config();
        let has_key = cfg
            .api_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty());
        let custom_url = !cfg.base_url.trim().is_empty()
            && cfg.base_url.trim().trim_end_matches('/') != "https://api.openai.com/v1";
        has_key || custom_url
    }

    fn is_anthropic_configured(&self) -> bool {
        let cfg = self.anthropic_provider.current_config();
        let has_key = cfg
            .api_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty());
        let custom_url = !cfg.base_url.trim().is_empty()
            && cfg.base_url.trim().trim_end_matches('/') != "https://api.anthropic.com";
        has_key || custom_url
    }

    fn render_settings_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let selected_tab_ix = self.settings_tab.index();
        let theme = cx.theme();

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .px_6()
                    .pt_4()
                    .pb_3()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(theme.foreground)
                                    .child("Settings"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(match self.settings_tab {
                                        SettingsTab::General => {
                                            "Appearance, session archiving, and subagent limits"
                                        }
                                        SettingsTab::Models => {
                                            "Manage AI providers, credentials, and available session models"
                                        }
                                        SettingsTab::SpacesAndProjects => {
                                            "Organize workspaces, default models, and local project folders"
                                        }
                                        SettingsTab::Stats => {
                                            "Token usage, estimated cost, and session/issue productivity metrics"
                                        }
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(self.settings_tab != SettingsTab::Stats, |el| {
                                el.child(
                                    Button::new("save-all-settings-btn")
                                        .primary()
                                        .small()
                                        .label("Save")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.persist_all_settings(cx);
                                        })),
                                )
                            })
                            .child(
                                Button::new("back-to-chat-btn")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Close)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.active_view = ActiveView::Chat;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .px_6()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        TabBar::new("settings-tab-bar")
                            .underline()
                            .selected_index(selected_tab_ix)
                            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                                this.settings_tab = SettingsTab::from_index(*ix);
                                match this.settings_tab {
                                    SettingsTab::SpacesAndProjects => {
                                        this.computer_control_permissions =
                                            check_computer_control_permissions();
                                        this.refresh_active_space_plugins(false, cx);
                                    }
                                    SettingsTab::Stats => {
                                        this.refresh_stats_summary();
                                    }
                                    SettingsTab::General | SettingsTab::Models => {}
                                }
                                cx.notify();
                            }))
                            .children(
                                SettingsTab::ALL
                                    .into_iter()
                                    .map(|tab| Tab::new().label(tab.label())),
                            ),
                    ),
            )
            .when_some(self.settings_feedback.clone(), |el, msg| {
                el.child(
                    div()
                        .mx_6()
                        .mt_3()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .bg(theme.secondary)
                        .border_1()
                        .border_color(theme.primary)
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(msg),
                )
            })
            .child(if self.settings_tab == SettingsTab::Stats {
                self.render_stats_page(cx)
            } else {
                div()
                    .id("settings-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_6()
                    .py_5()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(match self.settings_tab {
                        SettingsTab::General => self.render_general_settings(cx).into_any_element(),
                        SettingsTab::Models => self.render_models_settings(cx).into_any_element(),
                        SettingsTab::SpacesAndProjects => self
                            .render_spaces_and_projects_settings(cx)
                            .into_any_element(),
                        SettingsTab::Stats => unreachable!(),
                    })
                    .into_any_element()
            })
    }

    fn render_provider_header(
        &self,
        provider_id: &'static str,
        title: &'static str,
        subtitle: &'static str,
        configured: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(8.0))
                            .h(px(8.0))
                            .rounded_full()
                            .bg(if configured {
                                gpui::Hsla::from(rgb(0x3fb950))
                            } else {
                                theme.muted_foreground.opacity(0.4)
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(subtitle),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_full()
                            .bg(if configured {
                                gpui::Hsla::from(rgb(0x3fb950)).opacity(0.14)
                            } else {
                                theme.secondary
                            })
                            .text_xs()
                            .text_color(if configured {
                                gpui::Hsla::from(rgb(0x3fb950))
                            } else {
                                theme.muted_foreground
                            })
                            .child(if configured {
                                "Configured"
                            } else {
                                "Not set up"
                            }),
                    )
                    .when(!configured, |el| {
                        el.child(
                            Button::new(SharedString::from(format!("hide-provider-{provider_id}")))
                                .ghost()
                                .xsmall()
                                .label("Hide")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.revealed_providers.remove(provider_id);
                                    cx.notify();
                                })),
                        )
                    }),
            )
    }

    fn render_models_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let vertex_configured = self.is_vertex_configured();
        let openai_configured = self.is_openai_configured();
        let anthropic_configured = self.is_anthropic_configured();

        let show_vertex = vertex_configured || self.revealed_providers.contains("vertex");
        let show_openai = openai_configured || self.revealed_providers.contains("openai");
        let show_anthropic = anthropic_configured || self.revealed_providers.contains("anthropic");
        let any_shown =
            show_vertex || show_openai || show_anthropic || !self.custom_openai.is_empty();

        let hidden_providers: Vec<(&'static str, &'static str, &'static str)> = [
            (
                !show_vertex,
                "vertex",
                "Google Vertex AI",
                "Gemini & Claude via GCP ADC",
            ),
            (
                !show_openai,
                "openai",
                "OpenAI Compatible",
                "OpenAI, Ollama, oMLX, OpenRouter",
            ),
            (
                !show_anthropic,
                "anthropic",
                "Anthropic",
                "Direct Anthropic API key",
            ),
        ]
        .into_iter()
        .filter_map(|(hidden, id, name, desc)| hidden.then_some((id, name, desc)))
        .collect();

        let custom_openai_cards: Vec<_> = self
            .custom_openai
            .iter()
            .map(|entry| self.render_custom_openai_settings(entry, cx).into_any_element())
            .collect();

        div()
            .max_w(px(760.0))
            .w_full()
            .flex()
            .flex_col()
            .gap_4()
            .when(!any_shown, |el| {
                el.child(
                    GroupBox::new().outline().child(
                        div()
                            .py_3()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child("No AI providers configured yet"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Pick a provider below to enter your credentials and select models for your sessions."),
                            ),
                    ),
                )
            })
            .when(show_vertex, |el| {
                el.child(self.render_vertex_settings(vertex_configured, cx))
            })
            .when(show_openai, |el| {
                el.child(self.render_openai_settings(openai_configured, cx))
            })
            .children(custom_openai_cards)
            .when(show_anthropic, |el| {
                el.child(self.render_anthropic_settings(anthropic_configured, cx))
            })
            .child(
                GroupBox::new()
                    .outline()
                    .title("Add Provider")
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .children(hidden_providers.into_iter().map(|(id, name, desc)| {
                                Button::new(SharedString::from(format!("add-provider-{id}")))
                                    .outline()
                                    .small()
                                    .icon(IconName::Plus)
                                    .label(format!("{name} · {desc}"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.revealed_providers.insert(id);
                                        cx.notify();
                                    }))
                            }))
                            .when(show_openai, |el| {
                                el.child(
                                    Button::new("add-custom-openai-provider-btn")
                                        .outline()
                                        .small()
                                        .icon(IconName::Plus)
                                        .label("OpenAI Compatible · Add another endpoint")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.add_custom_openai_provider(window, cx);
                                        })),
                                )
                            }),
                    ),
            )
            .child(
                GroupBox::new()
                    .outline()
                    .title("Auto Mode Safety Classifier")
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .child("Classifier model"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("Optional fast model used for Auto mode safety classification and generating session/issue titles. Auto mode is disabled when unset."),
                                    ),
                            )
                            .child(
                                div().w(px(260.0)).flex_shrink_0().child(
                                    Select::new(&self.classifier_model_select)
                                        .small()
                                        .menu_width(px(260.0)),
                                ),
                            ),
                    ),
            )
    }

    fn render_vertex_settings(
        &self,
        configured: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let adc_status = detect_adc_status();
        let theme = cx.theme().clone();

        GroupBox::new().outline().child(
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(self.render_provider_header(
                    "vertex",
                    "Google Vertex AI",
                    "Application Default Credentials (ADC)",
                    configured,
                    cx,
                ))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("Google Cloud Project ID"),
                                )
                                .child(Input::new(&self.vertex_project_input).small()),
                        )
                        .child(
                            div()
                                .w(px(200.0))
                                .flex_shrink_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("Location"),
                                )
                                .child(Input::new(&self.vertex_location_input).small()),
                        ),
                )
                .child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .bg(theme.secondary)
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .truncate()
                                        .child(adc_status),
                                )
                                .child(
                                    div().flex_shrink_0().child(
                                        Button::new("test-adc-btn")
                                            .outline()
                                            .xsmall()
                                            .label("Test ADC")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.test_vertex_adc(cx);
                                            })),
                                    ),
                                ),
                        )
                        .when_some(self.vertex_adc_test_status.clone(), |el, (msg, is_err)| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(if is_err {
                                        gpui::Hsla::from(rgb(0xf85149))
                                    } else {
                                        gpui::Hsla::from(rgb(0x3fb950))
                                    })
                                    .child(msg),
                            )
                        }),
                )
                .child(
                    div()
                        .pt_1()
                        .border_t_1()
                        .border_color(theme.border)
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child("Session Models"),
                                )
                                .child(
                                    div().w(px(280.0)).flex_shrink_0().child(
                                        Select::new(&self.vertex_model_select)
                                            .small()
                                            .menu_width(px(280.0)),
                                    ),
                                ),
                        )
                        .child(self.render_candidate_model_chips(
                            "vertex",
                            self.vertex_provider.current_config().models,
                            cx,
                        )),
                ),
        )
    }

    fn render_openai_settings(
        &self,
        configured: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();

        GroupBox::new().outline().child(
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(self.render_provider_header(
                    "openai",
                    "OpenAI Compatible",
                    "OpenAI, Ollama, oMLX, OpenRouter, or custom endpoint",
                    configured,
                    cx,
                ))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("Base URL"),
                                )
                                .child(Input::new(&self.openai_base_url_input).small()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("API Key"),
                                )
                                .child(
                                    Input::new(&self.openai_api_key_input)
                                        .small()
                                        .mask_toggle(),
                                ),
                        ),
                )
                .child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .bg(theme.secondary)
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .truncate()
                                        .child(if self.openai_discovered_models.is_empty() {
                                            "Verify endpoint & pull models from GET /models"
                                                .to_string()
                                        } else {
                                            format!(
                                                "{} remote model{} loaded from endpoint",
                                                self.openai_discovered_models.len(),
                                                if self.openai_discovered_models.len() == 1 {
                                                    ""
                                                } else {
                                                    "s"
                                                }
                                            )
                                        }),
                                )
                                .child(
                                    div().flex_shrink_0().child(
                                        Button::new("test-openai-btn")
                                            .outline()
                                            .xsmall()
                                            .label("Test & Fetch Models")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.test_and_fetch_openai_models(window, cx);
                                            })),
                                    ),
                                ),
                        )
                        .when_some(self.openai_test_status.clone(), |el, (msg, is_err)| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(if is_err {
                                        gpui::Hsla::from(rgb(0xf85149))
                                    } else {
                                        gpui::Hsla::from(rgb(0x3fb950))
                                    })
                                    .child(msg),
                            )
                        }),
                )
                .child(
                    div()
                        .pt_1()
                        .border_t_1()
                        .border_color(theme.border)
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child("Session Models"),
                                )
                                .child(
                                    div().w(px(280.0)).flex_shrink_0().child(
                                        Select::new(&self.openai_model_select)
                                            .small()
                                            .menu_width(px(280.0)),
                                    ),
                                ),
                        )
                        .child(self.render_candidate_model_chips(
                            "openai",
                            self.openai_provider.current_config().models,
                            cx,
                        )),
                ),
        )
    }

    fn render_custom_openai_settings(
        &self,
        entry: &CustomOpenAiEntry,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let cfg = entry.provider.current_config();
        let configured = Self::is_custom_openai_config_ready(&cfg);
        let pid_test = entry.id.clone();
        let pid_delete = entry.id.clone();
        let display_name = {
            let live = entry.name_input.read(cx).value().trim().to_string();
            if live.is_empty() {
                cfg.name.clone()
            } else {
                live
            }
        };
        let name_for_delete = display_name.clone();

        GroupBox::new().outline().child(
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .w(px(8.0))
                                        .h(px(8.0))
                                        .rounded_full()
                                        .bg(if configured {
                                            gpui::Hsla::from(rgb(0x3fb950))
                                        } else {
                                            theme.muted_foreground.opacity(0.4)
                                        }),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(theme.foreground)
                                                .truncate()
                                                .child(display_name),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child("Custom OpenAI-compatible endpoint"),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_full()
                                        .bg(if configured {
                                            gpui::Hsla::from(rgb(0x3fb950)).opacity(0.14)
                                        } else {
                                            theme.secondary
                                        })
                                        .text_xs()
                                        .text_color(if configured {
                                            gpui::Hsla::from(rgb(0x3fb950))
                                        } else {
                                            theme.muted_foreground
                                        })
                                        .child(if configured {
                                            "Configured"
                                        } else {
                                            "Not set up"
                                        }),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "remove-custom-provider-{}",
                                        entry.id
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .label("Remove")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.request_delete(
                                            PendingDelete::CustomProvider {
                                                provider_id: pid_delete.clone(),
                                                provider_name: name_for_delete.clone(),
                                            },
                                            window,
                                            cx,
                                        );
                                    })),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Provider Name"),
                        )
                        .child(Input::new(&entry.name_input).small()),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("Base URL"),
                                )
                                .child(Input::new(&entry.base_url_input).small()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("API Key"),
                                )
                                .child(Input::new(&entry.api_key_input).small().mask_toggle()),
                        ),
                )
                .child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .bg(theme.secondary)
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .truncate()
                                        .child(if entry.discovered_models.is_empty() {
                                            "Verify endpoint & pull models from GET /models"
                                                .to_string()
                                        } else {
                                            format!(
                                                "{} remote model{} loaded from endpoint",
                                                entry.discovered_models.len(),
                                                if entry.discovered_models.len() == 1 {
                                                    ""
                                                } else {
                                                    "s"
                                                }
                                            )
                                        }),
                                )
                                .child(
                                    div().flex_shrink_0().child(
                                        Button::new(SharedString::from(format!(
                                            "test-custom-openai-{}",
                                            entry.id
                                        )))
                                        .outline()
                                        .xsmall()
                                        .label("Test & Fetch Models")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.test_and_fetch_custom_openai_models(
                                                pid_test.clone(),
                                                window,
                                                cx,
                                            );
                                        })),
                                    ),
                                ),
                        )
                        .when_some(entry.test_status.clone(), |el, (msg, is_err)| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(if is_err {
                                        gpui::Hsla::from(rgb(0xf85149))
                                    } else {
                                        gpui::Hsla::from(rgb(0x3fb950))
                                    })
                                    .child(msg),
                            )
                        }),
                )
                .child(
                    div()
                        .pt_1()
                        .border_t_1()
                        .border_color(theme.border)
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child("Session Models"),
                                )
                                .child(
                                    div().w(px(280.0)).flex_shrink_0().child(
                                        Select::new(&entry.model_select)
                                            .small()
                                            .menu_width(px(280.0)),
                                    ),
                                ),
                        )
                        .child(self.render_candidate_model_chips(
                            entry.id.clone(),
                            cfg.models,
                            cx,
                        )),
                ),
        )
    }

    fn render_anthropic_settings(
        &self,
        configured: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();

        GroupBox::new().outline().child(
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(self.render_provider_header(
                    "anthropic",
                    "Anthropic",
                    "Direct Claude API endpoint and key",
                    configured,
                    cx,
                ))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("Base URL"),
                                )
                                .child(Input::new(&self.anthropic_base_url_input).small()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("API Key"),
                                )
                                .child(
                                    Input::new(&self.anthropic_api_key_input)
                                        .small()
                                        .mask_toggle(),
                                ),
                        ),
                )
                .child(
                    div()
                        .pt_1()
                        .border_t_1()
                        .border_color(theme.border)
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child("Session Models"),
                                )
                                .child(
                                    div().w(px(280.0)).flex_shrink_0().child(
                                        Select::new(&self.anthropic_model_select)
                                            .small()
                                            .menu_width(px(280.0)),
                                    ),
                                ),
                        )
                        .child(self.render_candidate_model_chips(
                            "anthropic",
                            self.anthropic_provider.current_config().models,
                            cx,
                        )),
                ),
        )
    }

    fn render_candidate_model_chips(
        &self,
        provider_id: impl Into<String>,
        models: Vec<String>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let provider_id = provider_id.into();
        let theme = cx.theme();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .when(models.is_empty(), |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("No models selected — pick one from the dropdown to enable it in sessions."),
                )
            })
            .when(!models.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .children(models.into_iter().map(|m| {
                            let m_rm = m.clone();
                            let pid_rm = provider_id.clone();
                            div()
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .bg(theme.secondary)
                                .border_1()
                                .border_color(theme.border)
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_xs()
                                .text_color(theme.foreground)
                                .child(m.clone())
                                .child(
                                    div()
                                        .id(SharedString::from(format!("rm-cand-{provider_id}-{m}")))
                                        .cursor_pointer()
                                        .text_color(theme.muted_foreground)
                                        .hover(|s| s.text_color(rgb(0xf85149)))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.request_delete(
                                                PendingDelete::Model {
                                                    provider_id: pid_rm.clone(),
                                                    model_id: m_rm.clone(),
                                                },
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(Icon::new(IconName::Close).xsmall()),
                                )
                        })),
                )
            })
    }

    fn render_spaces_and_projects_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let can_delete_space = self.spaces.len() > 1;
        let active_space_name = self
            .active_space()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "Default".to_string());
        let active_space_computer_control_enabled = self
            .active_space()
            .map(|s| s.computer_control_enabled)
            .unwrap_or(false);
        let cc_perms = self.computer_control_permissions;
        let cc_prompt_open = self.computer_control_permission_prompt_open;
        let cc_missing_while_enabled =
            active_space_computer_control_enabled && !cc_perms.all_granted();
        let show_cc_permission_banner = cc_prompt_open || cc_missing_while_enabled;
        let cc_granted_color = gpui::Hsla::from(rgb(0x3fb950));
        let cc_missing_color = gpui::Hsla::from(rgb(0xf85149));
        let cc_warn_color = gpui::Hsla::from(rgb(0xd29922));
        let active_space_memory_dir = self.store.space_memory_dir(&self.active_space_id);
        let active_space_memory_index = self.store.space_memory_index_path(&self.active_space_id);
        let active_space_memory_index_display = active_space_memory_index.display().to_string();
        let active_space_memory_dir_open = active_space_memory_dir.clone();
        let active_space_id_for_mem = self.active_space_id.clone();
        let active_space_name_for_mem = active_space_name.clone();

        div()
            .max_w(px(640.0))
            .w_full()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                // Active Space Defaults (default project, default model, default thinking level)
                div()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(format!("Defaults for Space \"{active_space_name}\"")),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Default Project"),
                            )
                            .child(
                                div().w(px(300.0)).flex_shrink_0().child(
                                    Select::new(&self.space_default_project_select)
                                        .small()
                                        .menu_width(px(300.0)),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Default Model"),
                            )
                            .child(
                                div().w(px(300.0)).flex_shrink_0().child(
                                    Select::new(&self.space_default_model_select)
                                        .small()
                                        .menu_width(px(300.0)),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Default Thinking Level"),
                            )
                            .child(
                                div().w(px(300.0)).flex_shrink_0().child(
                                    Select::new(&self.space_default_thinking_select)
                                        .small()
                                        .menu_width(px(300.0)),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("Space Memory Index"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.foreground)
                                            .truncate()
                                            .child(active_space_memory_index_display),
                                    ),
                            )
                            .child(
                                div().flex_shrink_0().child(
                                    Button::new("open-space-memory-dir")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::FolderOpen)
                                        .label("Open Folder")
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            let _ = this.store.ensure_space_memory(
                                                &active_space_id_for_mem,
                                                &active_space_name_for_mem,
                                            );
                                            open_folder_in_os(&active_space_memory_dir_open);
                                        })),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .pt_2()
                            .border_t_1()
                            .border_color(theme.border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .child("Computer Control (macOS)"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(
                                                "Allow sessions and bots in this space to capture screenshots, focus windows, and send mouse/keyboard input. Requires macOS Screen Recording & Accessibility permissions in System Settings → Privacy & Security.",
                                            ),
                                    ),
                            )
                            .child(
                                div().flex_shrink_0().child({
                                    let btn = Button::new("toggle-space-computer-control")
                                        .xsmall()
                                        .label(if active_space_computer_control_enabled {
                                            "Enabled"
                                        } else {
                                            "Disabled"
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_active_space_computer_control(cx);
                                        }));
                                    if active_space_computer_control_enabled {
                                        btn.primary()
                                    } else {
                                        btn.outline()
                                    }
                                }),
                            ),
                    )
                    .child(
                        // Live macOS permission status strip
                        div()
                            .w_full()
                            .p_2()
                            .rounded_md()
                            .bg(theme.background)
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.muted_foreground)
                                            .child("macOS Permission Status"),
                                    )
                                    .child(
                                        Button::new("refresh-cc-permissions")
                                            .outline()
                                            .xsmall()
                                            .label("Refresh")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.refresh_computer_control_permissions(cx);
                                            })),
                                    ),
                            )
                            .when(!cc_perms.supported, |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("Computer Control is currently supported on macOS only."),
                                )
                            })
                            .when(cc_perms.supported, |el| {
                                el.child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .min_w_0()
                                                .child(
                                                    div()
                                                        .size(px(7.0))
                                                        .rounded_full()
                                                        .bg(if cc_perms.screen_recording {
                                                            cc_granted_color
                                                        } else {
                                                            cc_missing_color
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.foreground)
                                                        .child("Screen Recording"),
                                                )
                                                .child(
                                                    div()
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .rounded_sm()
                                                        .text_xs()
                                                        .bg(if cc_perms.screen_recording {
                                                            cc_granted_color.opacity(0.14)
                                                        } else {
                                                            cc_missing_color.opacity(0.14)
                                                        })
                                                        .text_color(if cc_perms.screen_recording {
                                                            cc_granted_color
                                                        } else {
                                                            cc_missing_color
                                                        })
                                                        .child(if cc_perms.screen_recording {
                                                            "Granted"
                                                        } else {
                                                            "Not Granted"
                                                        }),
                                                ),
                                        )
                                        .child(
                                            Button::new("open-cc-screen-recording-settings")
                                                .outline()
                                                .xsmall()
                                                .label("Open Settings")
                                                .on_click(cx.listener(|_, _, _, _| {
                                                    open_macos_privacy_settings(
                                                        MACOS_SCREEN_RECORDING_SETTINGS_URL,
                                                    );
                                                })),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .min_w_0()
                                                .child(
                                                    div()
                                                        .size(px(7.0))
                                                        .rounded_full()
                                                        .bg(if cc_perms.accessibility {
                                                            cc_granted_color
                                                        } else {
                                                            cc_missing_color
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.foreground)
                                                        .child("Accessibility"),
                                                )
                                                .child(
                                                    div()
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .rounded_sm()
                                                        .text_xs()
                                                        .bg(if cc_perms.accessibility {
                                                            cc_granted_color.opacity(0.14)
                                                        } else {
                                                            cc_missing_color.opacity(0.14)
                                                        })
                                                        .text_color(if cc_perms.accessibility {
                                                            cc_granted_color
                                                        } else {
                                                            cc_missing_color
                                                        })
                                                        .child(if cc_perms.accessibility {
                                                            "Granted"
                                                        } else {
                                                            "Not Granted"
                                                        }),
                                                ),
                                        )
                                        .child(
                                            Button::new("open-cc-accessibility-settings")
                                                .outline()
                                                .xsmall()
                                                .label("Open Settings")
                                                .on_click(cx.listener(|_, _, _, _| {
                                                    open_macos_privacy_settings(
                                                        MACOS_ACCESSIBILITY_SETTINGS_URL,
                                                    );
                                                })),
                                        ),
                                )
                            }),
                    )
                    .when(show_cc_permission_banner, |el| {
                        let missing = cc_perms.missing_labels();
                        let banner_title = if cc_prompt_open {
                            "macOS Permissions Required to Enable Computer Control"
                        } else {
                            "Computer Control Permissions Missing or Revoked"
                        };
                        let banner_desc = if !cc_perms.supported {
                            "Computer Control is only available on macOS and remains disabled on this platform.".to_string()
                        } else if cc_prompt_open {
                            format!(
                                "Computer Control remains disabled until both permissions are granted. Missing: {}.",
                                missing.join(" and ")
                            )
                        } else {
                            format!(
                                "Computer Control is enabled for this space, but macOS {} permission is not currently granted. Desktop actions will fail until granted.",
                                missing.join(" and ")
                            )
                        };
                        el.child(
                            div()
                                .w_full()
                                .p_2p5()
                                .rounded_md()
                                .bg(cc_warn_color.opacity(0.10))
                                .border_1()
                                .border_color(cc_warn_color.opacity(0.45))
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(cc_warn_color)
                                        .child(banner_title),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.foreground)
                                        .child(banner_desc),
                                )
                                .when(cc_perms.supported && !cc_perms.screen_recording, |b| {
                                    b.child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("Note: macOS requires restarting Jarvis after enabling Screen Recording for the permission to take effect."),
                                    )
                                })
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_1p5()
                                        .when(cc_perms.supported && !cc_perms.screen_recording, |row| {
                                            row.child(
                                                Button::new("prompt-open-screen-recording")
                                                    .outline()
                                                    .xsmall()
                                                    .label("Open Screen Recording Settings")
                                                    .on_click(cx.listener(|_, _, _, _| {
                                                        open_macos_privacy_settings(
                                                            MACOS_SCREEN_RECORDING_SETTINGS_URL,
                                                        );
                                                    })),
                                            )
                                        })
                                        .when(cc_perms.supported && !cc_perms.accessibility, |row| {
                                            row.child(
                                                Button::new("prompt-open-accessibility")
                                                    .outline()
                                                    .xsmall()
                                                    .label("Open Accessibility Settings")
                                                    .on_click(cx.listener(|_, _, _, _| {
                                                        open_macos_privacy_settings(
                                                            MACOS_ACCESSIBILITY_SETTINGS_URL,
                                                        );
                                                    })),
                                            )
                                        })
                                        .when(cc_perms.supported, |row| {
                                            row.child(
                                                Button::new("prompt-recheck-enable-cc")
                                                    .primary()
                                                    .xsmall()
                                                    .label(if active_space_computer_control_enabled {
                                                        "Re-check"
                                                    } else {
                                                        "Re-check & Enable"
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if this
                                                            .active_space()
                                                            .is_some_and(|s| s.computer_control_enabled)
                                                        {
                                                            this.refresh_computer_control_permissions(cx);
                                                        } else {
                                                            this.recheck_and_enable_active_space_computer_control(cx);
                                                        }
                                                    })),
                                            )
                                            .child(
                                                Button::new("prompt-restart-jarvis")
                                                    .outline()
                                                    .xsmall()
                                                    .label("Restart Jarvis")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.restart_jarvis(cx);
                                                    })),
                                            )
                                        })
                                        .when(cc_prompt_open, |row| {
                                            row.child(
                                                Button::new("prompt-dismiss-cc")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Dismiss")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.dismiss_computer_control_permission_prompt(cx);
                                                    })),
                                            )
                                        }),
                                ),
                        )
                    })
                    .when(active_space_computer_control_enabled, |el| {
                        el.child(
                            div()
                                .w_full()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("Allowed Apps (optional, comma-separated substrings; empty allows all apps)"),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div().flex_1().min_w_0().child(
                                                Input::new(&self.space_computer_control_apps_input)
                                                    .xsmall(),
                                            ),
                                        )
                                        .child(
                                            Button::new("save-space-computer-control-apps")
                                                .outline()
                                                .xsmall()
                                                .label("Save")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.save_active_space_computer_control_apps(cx);
                                                })),
                                        ),
                                ),
                        )
                    }),
            )
            .child(
                // Plugins for the active space (isolated per space)
                self.render_plugins_card(
                    &format!("Plugins for Space \"{active_space_name}\""),
                    "Skills, custom subagents (agents/*.md), lifecycle hooks (hooks/hooks.json), and MCP servers (.mcp.json) scoped to coding sessions in this space.",
                    &self.store.space_plugins_dir(&self.active_space_id),
                    &self.space_plugins,
                    &self.space_mcp_servers,
                    self.space_mcp_loading,
                    &self.space_plugin_install_input,
                    self.space_plugin_feedback.as_deref(),
                    false,
                    cx,
                ),
            )
            .child(
                // Spaces management
                div()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child("Spaces"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(if cfg!(target_os = "macos") {
                                        "Ctrl+Tab / Ctrl+Shift+Tab · ⌘1–⌘9"
                                    } else {
                                        "Ctrl+Tab / Ctrl+Shift+Tab · Ctrl+1–Ctrl+9"
                                    }),
                            ),
                    )
                    .children(self.spaces.iter().map(|sp| {
                        let is_active = sp.id == self.active_space_id;
                        let is_renaming =
                            self.renaming_space_id.as_deref() == Some(sp.id.as_str());
                        if is_renaming {
                            return div()
                                .id(SharedString::from(format!("rename-sp-row-{}", sp.id)))
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .bg(theme.background)
                                .border_1()
                                .border_color(theme.primary)
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(Input::new(&self.rename_space_input).xsmall()),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "save-rename-sp-{}",
                                        sp.id
                                    )))
                                    .primary()
                                    .xsmall()
                                    .icon(IconName::Check)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.commit_rename_space(window, cx);
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "cancel-rename-sp-{}",
                                        sp.id
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_rename_space(cx);
                                    })),
                                )
                                .into_any_element();
                        }

                        let sp_id_select = sp.id.clone();
                        let sp_id_rename = sp.id.clone();
                        let sp_name_rename = sp.name.clone();
                        let sp_id_del = sp.id.clone();
                        let sp_name_del = sp.name.clone();
                        let label = if is_active {
                            format!("{} (active)", sp.name)
                        } else {
                            sp.name.clone()
                        };
                        div()
                            .id(SharedString::from(format!("sel-sp-{}", sp.id)))
                            .px_3()
                            .py_2()
                            .rounded_sm()
                            .cursor_pointer()
                            .bg(theme.background)
                            .border_1()
                            .border_color(if is_active {
                                theme.primary
                            } else {
                                theme.border
                            })
                            .hover(|s| s.border_color(theme.primary))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.switch_space(sp_id_select.clone(), window, cx);
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.foreground)
                                    .child(label),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "rename-sp-{}",
                                            sp.id
                                        )))
                                        .ghost()
                                        .xsmall()
                                        .label("Rename")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.start_rename_space(
                                                sp_id_rename.clone(),
                                                sp_name_rename.clone(),
                                                window,
                                                cx,
                                            );
                                        })),
                                    )
                                    .when(can_delete_space, |el| {
                                        el.child(
                                            Button::new(SharedString::from(format!(
                                                "del-sp-{}",
                                                sp.id
                                            )))
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Delete)
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.request_delete(
                                                    PendingDelete::Space {
                                                        space_id: sp_id_del.clone(),
                                                        space_name: sp_name_del.clone(),
                                                    },
                                                    window,
                                                    cx,
                                                );
                                            })),
                                        )
                                    }),
                            )
                            .into_any_element()
                    }))
                    .child(
                        div()
                            .mt_1()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&self.new_space_input).small()),
                            )
                            .child(
                                div().flex_shrink_0().child(
                                    Button::new("add-space-btn")
                                        .primary()
                                        .small()
                                        .icon(IconName::Plus)
                                        .label("Add Space")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.create_space_from_input(window, cx);
                                        })),
                                ),
                            ),
                    ),
            )
            .child(
                // Projects management (decoupled from sessions)
                div()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child("Projects (Local Folders)"),
                            )
                            .child(
                                div().flex_shrink_0().child(
                                    Button::new("settings-add-project-btn")
                                        .primary()
                                        .xsmall()
                                        .icon(IconName::FolderOpen)
                                        .label("Add Project")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.pick_new_project(window, cx);
                                        })),
                                ),
                            ),
                    )
                    .when(self.projects.is_empty(), |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("No projects registered yet. Add a local folder to start creating sessions."),
                        )
                    })
                    .children(self.projects.iter().map(|proj| {
                        let proj_id = proj.id.clone();
                        let name = proj.name.clone();
                        let proj_name_del = proj.name.clone();
                        let path_str = proj.path.display().to_string();
                        div()
                            .px_3()
                            .py_2()
                            .rounded_sm()
                            .bg(theme.background)
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .text_xs()
                                            .text_color(theme.foreground)
                                            .child(Icon::new(IconName::Folder).xsmall())
                                            .child(div().flex_1().min_w_0().truncate().child(name)),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .truncate()
                                            .child(path_str),
                                    ),
                            )
                            .child(
                                div().flex_shrink_0().child(
                                    Button::new(SharedString::from(format!("del-proj-{}", proj.id)))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Delete)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.request_delete(
                                                PendingDelete::Project {
                                                    project_id: proj_id.clone(),
                                                    project_name: proj_name_del.clone(),
                                                },
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                            )
                    })),
            )
    }

    fn render_general_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let extensions = self.agent.extensions.extension_names();
        let db_path = self.data_dir.join("jarvis.db");
        let jsonl_dir = self.data_dir.join("sessions");
        let settings_path = AppSettings::file_path(&self.data_dir);
        let archived_count = self
            .store
            .list_archived_sessions()
            .map(|v| v.len())
            .unwrap_or(0);
        let theme = cx.theme();

        div()
            .max_w(px(640.0))
            .w_full()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child("Appearance"),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(Icon::new(if self.theme_mode == "light" {
                                        IconName::Sun
                                    } else {
                                        IconName::Moon
                                    }).xsmall())
                                    .child("Theme Mode"),
                            )
                            .child(
                                div().w(px(160.0)).flex_shrink_0().child(
                                    Select::new(&self.theme_select)
                                        .small()
                                        .menu_width(px(160.0)),
                                ),
                            ),
                    ),
            )
            .child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child("Quick Switcher & Menu Bar"),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.foreground)
                                            .child("Global Quick Switcher Hotkey"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(
                                                "Open the floating Quick Switcher from anywhere to search spaces, sessions, bots, and settings.",
                                            ),
                                    ),
                            )
                            .child(
                                div().w(px(210.0)).flex_shrink_0().child(
                                    Select::new(&self.global_hotkey_select)
                                        .small()
                                        .menu_width(px(210.0)),
                                ),
                            ),
                    )
                    .when(cfg!(target_os = "macos"), |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(
                                    "Closing the window hides Jarvis to the macOS menu bar while active sessions keep running. Use ⌘Q or “Quit Jarvis” in the menu bar to exit.",
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child("Session Archive"),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.foreground)
                                            .child("Delete archived sessions after (days)"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(format!(
                                                "Deleted sessions are archived instead of immediately removed ({archived_count} currently archived)."
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(96.0))
                                    .flex_shrink_0()
                                    .child(Input::new(&self.archive_retention_days_input).small()),
                            ),
                    ),
            )
            .child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child("Subagents"),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.foreground)
                                            .child("Max subagents per session"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("Maximum number of subagents the assistant can spawn in a single session (0 disables subagents)."),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(96.0))
                                    .flex_shrink_0()
                                    .child(Input::new(&self.max_subagents_per_session_input).small()),
                            ),
                    ),
            )
            .child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child("Local Storage"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("SQLite Session Index: {}", db_path.display())),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("JSONL Session Data: {}", jsonl_dir.display())),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("Settings File: {}", settings_path.display())),
                    ),
            )
            .child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child("Loaded Extensions"),
                    )
                    .children(extensions.into_iter().map(|ext| {
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("• {ext}"))
                    })),
            )
    }

    /// Renders a chronologically ordered ActivityGroup using semantic icons (no expand chevrons).
    fn render_activity_group(
        &self,
        id: String,
        entries: &[ActivityEntry],
        in_progress: bool,
        live_status: Option<&str>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let expanded = self.expanded_groups.contains(&id);
        let summary = TimelineItem::activity_summary(entries, in_progress, live_status);
        let toggle_id = id.clone();
        let theme = cx.theme().clone();

        let thoughts_only = !entries.is_empty()
            && entries
                .iter()
                .all(|e| matches!(e, ActivityEntry::Thought { .. }));

        let group_icon = if in_progress {
            Icon::new(IconName::LoaderCircle)
                .xsmall()
                .text_color(rgb(0xd29922))
        } else if thoughts_only {
            brain_icon()
                .xsmall()
                .text_color(theme.muted_foreground)
        } else {
            Icon::new(IconName::Bot)
                .xsmall()
                .text_color(theme.muted_foreground)
        };

        let mut card = div()
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .id(SharedString::from(format!("toggle-{id}")))
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.secondary))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_group(toggle_id.clone(), cx);
                    }))
                    .child(group_icon)
                    .child(summary),
            );

        if expanded {
            let mut body = div()
                .pl_4()
                .pt_1()
                .pb_1()
                .flex()
                .flex_col()
                .gap_1();

            for entry in entries {
                match entry {
                    ActivityEntry::Thought {
                        id: thought_key,
                        text: thought,
                    } => {
                        let thought_open = self.expanded_items.contains(thought_key);
                        let toggle_key = thought_key.clone();
                        let preview = preview_one_line(thought, 76);

                        let mut t_box = div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .id(SharedString::from(format!("hdr-{thought_key}")))
                                    .px_1()
                                    .py_1()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.secondary))
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_item(toggle_key.clone(), cx);
                                    }))
                                    .child(
                                        brain_icon()
                                            .xsmall()
                                            .text_color(theme.muted_foreground),
                                    )
                                    .child(preview),
                            );

                        if thought_open {
                            t_box = t_box.child(
                                div()
                                    .pl_5()
                                    .py_1()
                                    .text_xs()
                                    .child(
                                        self.markdown_view(
                                            SharedString::from(format!("tv-{thought_key}")),
                                            thought.clone(),
                                            cx,
                                        )
                                        .h_auto()
                                        .w_full()
                                        .selectable(true),
                                    ),
                            );
                        }
                        body = body.child(t_box);
                    }
                    ActivityEntry::ToolCall(tc) => {
                        let tool_icon_name = match tc.name.as_str() {
                            "bash" | "bash_output" | "bash_stop" => IconName::SquareTerminal,
                            "read" | "write" | "edit" => IconName::File,
                            "ask_user" => IconName::Info,
                            "subagent" => IconName::Bot,
                            "schedule" => IconName::Calendar,
                            _ => IconName::Settings2,
                        };
                        let (icon_name, icon_color) = if tc.running {
                            (IconName::LoaderCircle, gpui::Hsla::from(rgb(0xd29922)))
                        } else if tc.is_error {
                            (tool_icon_name, gpui::Hsla::from(rgb(0xf85149)))
                        } else {
                            (tool_icon_name, theme.muted_foreground)
                        };

                        let tc_key = format!("tc-{}", tc.id);
                        let tc_open = self.expanded_items.contains(&tc_key);
                        let tc_toggle = tc_key.clone();
                        let brief = tool_call_brief(&tc.name, &tc.arguments);
                        let is_subagent_call = tc.name == SUBAGENT_TOOL_NAME
                            && serde_json::from_str::<serde_json::Value>(&tc.arguments)
                                .ok()
                                .and_then(|v| {
                                    v.get("action")
                                        .and_then(|a| a.as_str())
                                        .map(|a| a.eq_ignore_ascii_case("spawn"))
                                })
                                .unwrap_or(true);
                        let subagent_tc_id = tc.id.clone();

                        let mut tc_box = div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .id(SharedString::from(format!("hdr-{tc_key}")))
                                    .px_1()
                                    .py_1()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.secondary))
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .overflow_hidden()
                                    .text_xs()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_item(tc_toggle.clone(), cx);
                                    }))
                                    .child(Icon::new(icon_name).xsmall().text_color(icon_color))
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child(tc.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .text_color(theme.muted_foreground)
                                            .child(brief),
                                    )
                                    .when(is_subagent_call, |el| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "open-subagent-{subagent_tc_id}"
                                                )))
                                                .flex_shrink_0()
                                                .px_2()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(theme.secondary)
                                                .border_1()
                                                .border_color(theme.border)
                                                .text_xs()
                                                .text_color(theme.foreground)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.accent))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.open_subagent_panel_for_tool_call(
                                                            &subagent_tc_id,
                                                            cx,
                                                        );
                                                    }),
                                                )
                                                .child("View session"),
                                        )
                                    }),
                            );

                        if tc_open {
                            let fenced_in = format!("```json\n{}\n```", tc.arguments);
                            let mut details = div()
                                .pl_5()
                                .py_1()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("Input"),
                                )
                                .child(
                                    div().text_xs().child(
                                        self.markdown_view(
                                            SharedString::from(format!("tv-in-{tc_key}")),
                                            fenced_in,
                                            cx,
                                        )
                                        .h_auto()
                                        .w_full()
                                        .selectable(true),
                                    ),
                                );

                            if let Some(output) = &tc.output {
                                let preview: String = output.chars().take(6000).collect();
                                let fenced_out = format!("```\n{preview}\n```");
                                details = details
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(if tc.is_error {
                                                gpui::Hsla::from(rgb(0xf85149))
                                            } else {
                                                theme.muted_foreground
                                            })
                                            .child(if tc.is_error {
                                                "Error Output"
                                            } else {
                                                "Output"
                                            }),
                                    )
                                    .child(
                                        div().text_xs().child(
                                            self.markdown_view(
                                                SharedString::from(format!("tv-out-{tc_key}")),
                                                fenced_out,
                                                cx,
                                            )
                                            .h_auto()
                                            .w_full()
                                            .selectable(true),
                                        ),
                                    );
                            }

                            tc_box = tc_box.child(details);
                        }

                        body = body.child(tc_box);
                    }
                }
            }

            card = card.child(body);
        }

        card
    }

    fn render_ask_user_item(
        &self,
        id: String,
        prompt: &str,
        options: &[QuestionOption],
        allow_multiple: bool,
        allow_freeform: bool,
        status: &AskUserStatus,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();

        if *status == AskUserStatus::Pending {
            let show_submit = allow_multiple || options.is_empty() || allow_freeform;
            let hint = if !options.is_empty() {
                if allow_multiple {
                    "Select one or more"
                } else {
                    "Click an option to answer"
                }
            } else {
                "Type a response"
            };

            return div()
                .w_full()
                .min_w_0()
                .flex_shrink_0()
                .my_1()
                .p_3()
                .rounded_md()
                .bg(theme.secondary)
                .border_1()
                .border_color(theme.primary)
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    Icon::new(IconName::Info)
                                        .xsmall()
                                        .text_color(theme.primary),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.foreground)
                                        .child("Question"),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(hint),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_sm()
                        .text_color(theme.foreground)
                        .child(
                            self.markdown_view(
                                SharedString::from(format!("tv-ask-pending-{id}")),
                                prompt.to_string(),
                                cx,
                            )
                            .h_auto()
                            .w_full()
                            .text_left()
                            .selectable(true),
                        ),
                )
                .when(!options.is_empty(), |el| {
                    el.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .children(options.iter().enumerate().map(|(idx, opt)| {
                                let selected = self
                                    .active_run()
                                    .map(|r| r.selected_question_options.contains(&opt.id))
                                    .unwrap_or(false);
                                let opt_id = opt.id.clone();
                                let label = opt.label.clone();
                                let description = opt.description.clone();
                                div()
                                    .id(SharedString::from(format!("qopt-{id}-{idx}-{}", opt.id)))
                                    .w_full()
                                    .min_w_0()
                                    .px_2p5()
                                    .py_2()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(if selected {
                                        theme.primary.opacity(0.15)
                                    } else {
                                        theme.background
                                    })
                                    .border_1()
                                    .border_color(if selected {
                                        theme.primary
                                    } else {
                                        theme.border
                                    })
                                    .hover(|s| s.border_color(theme.primary))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.click_question_option(
                                            opt_id.clone(),
                                            allow_multiple,
                                            window,
                                            cx,
                                        );
                                    }))
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .child(label),
                                    )
                                    .when_some(description, |d, desc| {
                                        d.child(
                                            div()
                                                .w_full()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(
                                                    self.markdown_view(
                                                        SharedString::from(format!(
                                                            "tv-ask-opt-{id}-{idx}-{}",
                                                            opt.id
                                                        )),
                                                        desc,
                                                        cx,
                                                    )
                                                    .h_auto()
                                                    .w_full()
                                                    .text_left()
                                                    .selectable(false),
                                                ),
                                        )
                                    })
                            })),
                    )
                })
                .when(allow_freeform, |el| {
                    el.child(Input::new(&self.question_input).small())
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new(SharedString::from(format!("decline-q-{id}")))
                                .ghost()
                                .small()
                                .label("Skip")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.decline_question(window, cx);
                                })),
                        )
                        .when(show_submit, |el| {
                            el.child(
                                Button::new(SharedString::from(format!("submit-q-{id}")))
                                    .primary()
                                    .small()
                                    .label("Submit")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_question_answer(window, cx);
                                    })),
                            )
                        }),
                );
        }

        // Answered or Declined: collapsed by default, clickable to expand details.
        let expanded = self.expanded_items.contains(&id);
        let toggle_id = id.clone();
        let prompt_preview = preview_one_line(prompt, 64);

        let (status_icon, status_summary, is_declined) = match status {
            AskUserStatus::Answered(ans) => (
                Icon::new(IconName::CircleCheck)
                    .xsmall()
                    .text_color(rgb(0x3fb950)),
                preview_one_line(ans, 56),
                false,
            ),
            AskUserStatus::Declined | AskUserStatus::Pending => (
                Icon::new(IconName::CircleX)
                    .xsmall()
                    .text_color(theme.muted_foreground),
                "Declined".to_string(),
                true,
            ),
        };

        let mut card = div()
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .id(SharedString::from(format!("toggle-ask-{id}")))
                    .px_1()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.secondary))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_item(toggle_id.clone(), cx);
                    }))
                    .child(status_icon)
                    .child(
                        div()
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(prompt_preview),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(if is_declined {
                                theme.muted_foreground
                            } else {
                                theme.foreground
                            })
                            .child(format!("· {status_summary}")),
                    ),
            );

        if expanded {
            let answer_detail = match status {
                AskUserStatus::Answered(ans) => format!("Answer: {ans}"),
                AskUserStatus::Declined | AskUserStatus::Pending => {
                    "Declined to answer.".to_string()
                }
            };
            card = card.child(
                div()
                    .ml_4()
                    .mt_1()
                    .mb_1()
                    .min_w_0()
                    .p_2p5()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.foreground)
                            .child(
                                self.markdown_view(
                                    SharedString::from(format!("tv-ask-answered-{id}")),
                                    prompt.to_string(),
                                    cx,
                                )
                                .h_auto()
                                .w_full()
                                .text_left()
                                .selectable(true),
                            ),
                    )
                    .when(!options.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_1()
                                .children(options.iter().map(|opt| {
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(theme.background)
                                        .border_1()
                                        .border_color(theme.border)
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(opt.label.clone())
                                })),
                        )
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(if is_declined {
                                theme.muted_foreground
                            } else {
                                theme.foreground
                            })
                            .child(answer_detail),
                    ),
            );
        }

        card
    }

    fn render_bot_view(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let Some(bot) = self.active_bot.clone() else {
            return div()
                .flex_1()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Select a bot from the sidebar or create a new one.")
                .into_any_element();
        };

        let run_state = self.session_runs.get(&bot.session_id);
        let is_running = run_state.map(|r| r.is_running).unwrap_or(false);
        let has_q = run_state
            .map(|r| r.pending_question.is_some())
            .unwrap_or(false);
        let (status_color, status_text) = if has_q {
            (gpui::Hsla::from(rgb(0xd29922)), "Waiting for input")
        } else if is_running {
            (gpui::Hsla::from(rgb(0x3fb950)), "Running in background")
        } else if bot.paused {
            (
                theme.muted_foreground,
                "Paused · Background wake-ups & schedules suspended (direct messages allowed)",
            )
        } else {
            (theme.muted_foreground, "Idle · Auto-compact enabled")
        };

        let (usage_provider_id, usage_model_id) = match self.active_session.as_ref() {
            Some(s) if s.id == bot.session_id => (s.provider_id.clone(), s.model_id.clone()),
            _ => (bot.provider_id.clone(), bot.model_id.clone()),
        };
        let bot_context_window =
            self.lookup_model_context_window(&usage_provider_id, &usage_model_id);
        let bot_usage = summarize_session_usage(
            &self.messages,
            &usage_provider_id,
            &usage_model_id,
            bot_context_window,
        );

        div()
            .flex_1()
            .h_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            // Dedicated Bot Header Bar
            .child(
                div()
                    .flex_shrink_0()
                    .px_4()
                    .py_2()
                    .bg(theme.sidebar)
                    .border_b_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap_2()
                            .overflow_hidden()
                            .child(div().flex_shrink_0().text_base().child(bot.icon.clone()))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui::FontWeight::BOLD)
                                                    .text_color(theme.foreground)
                                                    .truncate()
                                                    .child(bot.name.clone()),
                                            )
                                            .when(bot.paused, |el| {
                                                el.child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .rounded_full()
                                                        .bg(theme.secondary)
                                                        .border_1()
                                                        .border_color(theme.border)
                                                        .text_size(px(10.0))
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(gpui::Hsla::from(rgb(0xd29922)))
                                                        .child("Paused"),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(status_color)
                                            .truncate()
                                            .child(format!(
                                                "{status_text} · Space manager (read-only project)"
                                            )),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(self.render_session_usage_pill(
                                usage_provider_id,
                                usage_model_id,
                                bot_usage,
                                "bot-usage-btn",
                                "bot-usage-dropdown",
                                cx,
                            ))
                            .when(self.bot_inbox_unread_count > 0, |el| {
                                let highest_unread_severity = self
                                    .bot_inbox_messages
                                    .iter()
                                    .filter(|m| m.acked_at.is_none())
                                    .map(|m| m.severity)
                                    .max();
                                let badge_color = match highest_unread_severity {
                                    Some(InboxSeverity::Urgent) => gpui::Hsla::from(rgb(0xf85149)),
                                    Some(InboxSeverity::Warning) => gpui::Hsla::from(rgb(0xd29922)),
                                    _ => gpui::Hsla::from(rgb(0x58a6ff)),
                                };
                                el.child(
                                    div()
                                        .id("bot-header-inbox-badge")
                                        .cursor_pointer()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_full()
                                        .bg(theme.secondary)
                                        .border_1()
                                        .border_color(theme.border)
                                        .hover(|s| s.border_color(badge_color))
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(badge_color)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_bot_settings_for_inbox(window, cx);
                                        }))
                                        .child(format!(
                                            "Inbox ({})",
                                            self.bot_inbox_unread_count
                                        )),
                                )
                            })
                            .child(
                                Button::new("bot-settings-btn")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Settings2)
                                    .label(if self.bot_settings_open {
                                        "Back to Chat"
                                    } else {
                                        "Settings"
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_bot_settings(window, cx);
                                    })),
                            ),
                    ),
            )
            // Either Bot Settings panel OR the reused Chat View
            .child(if self.bot_settings_open {
                self.render_bot_settings_panel(&bot, status_color, status_text, cx)
            } else {
                self.render_chat_view(window, cx).into_any_element()
            })
            .into_any_element()
    }

    fn render_bot_settings_panel(
        &self,
        bot: &BotMeta,
        status_color: gpui::Hsla,
        status_text: &str,
        cx: &Context<Self>,
    ) -> AnyElement {
        let inbox_unread = self.bot_inbox_unread_count;
        let schedule_count = self.bot_schedules.len();
        let selected_tab_ix = self.bot_settings_tab.index();

        let tab_content = match self.bot_settings_tab {
            BotSettingsTab::General => {
                self.render_bot_settings_general_tab(bot, status_color, status_text, cx)
            }
            BotSettingsTab::Inbox => self.render_bot_inbox_section(bot, cx),
            BotSettingsTab::Schedules => self.render_bot_settings_schedules_tab(cx),
            BotSettingsTab::InstructionsAndMemory => {
                self.render_bot_settings_instructions_tab(bot, cx)
            }
            BotSettingsTab::Plugins => self.render_bot_settings_plugins_tab(bot, cx),
        };

        let theme = cx.theme();

        div()
            .id("bot-settings-panel")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            // Horizontal tab bar
            .child(
                div()
                    .flex_shrink_0()
                    .px_5()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        TabBar::new("bot-settings-tab-bar")
                            .underline()
                            .selected_index(selected_tab_ix)
                            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                                let next_tab = BotSettingsTab::from_index(*ix);
                                if this.bot_settings_tab != next_tab {
                                    this.bot_settings_tab = next_tab;
                                    this.bot_settings_feedback = None;
                                    match next_tab {
                                        BotSettingsTab::Inbox => {
                                            this.refresh_active_bot_inbox();
                                        }
                                        BotSettingsTab::Schedules => {
                                            this.refresh_active_bot_schedules();
                                        }
                                        BotSettingsTab::InstructionsAndMemory => {
                                            if !this.bot_agent_md_editing {
                                                if let Some(active) = this.active_bot.as_ref() {
                                                    this.bot_agent_md_content =
                                                        this.store.read_bot_agent_md(active);
                                                }
                                            }
                                            this.refresh_active_bot_memory_files();
                                        }
                                        BotSettingsTab::Plugins => {
                                            this.refresh_active_bot_plugins(false, cx);
                                        }
                                        BotSettingsTab::General => {}
                                    }
                                    cx.notify();
                                }
                            }))
                            .child(Tab::new().label(bot_settings_tab_label(
                                BotSettingsTab::General,
                                inbox_unread,
                                schedule_count,
                            )))
                            .child(Tab::new().label(bot_settings_tab_label(
                                BotSettingsTab::Inbox,
                                inbox_unread,
                                schedule_count,
                            )))
                            .child(Tab::new().label(bot_settings_tab_label(
                                BotSettingsTab::Schedules,
                                inbox_unread,
                                schedule_count,
                            )))
                            .child(Tab::new().label(bot_settings_tab_label(
                                BotSettingsTab::InstructionsAndMemory,
                                inbox_unread,
                                schedule_count,
                            )))
                            .child(Tab::new().label(bot_settings_tab_label(
                                BotSettingsTab::Plugins,
                                inbox_unread,
                                schedule_count,
                            ))),
                    ),
            )
            // Optional feedback banner
            .when_some(self.bot_settings_feedback.clone(), |el, fb| {
                let is_err = fb.starts_with("Failed") || fb.starts_with("Invalid");
                let accent = if is_err {
                    gpui::Hsla::from(rgb(0xf85149))
                } else {
                    gpui::Hsla::from(rgb(0x3fb950))
                };
                el.child(
                    div()
                        .flex_shrink_0()
                        .mx_5()
                        .mt_3()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .bg(theme.secondary)
                        .border_1()
                        .border_color(accent)
                        .text_xs()
                        .text_color(accent)
                        .child(fb),
                )
            })
            // Per-tab scrollable content
            .child(
                div()
                    .id(SharedString::from(format!(
                        "bot-settings-tab-scroll-{selected_tab_ix}"
                    )))
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .max_w(px(760.0))
                            .w_full()
                            .min_w_0()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .gap_5()
                            .child(tab_content),
                    ),
            )
            .into_any_element()
    }

    fn render_bot_settings_plugins_tab(
        &self,
        bot: &BotMeta,
        cx: &Context<Self>,
    ) -> AnyElement {
        let plugins_dir = self.store.bot_plugins_dir(&bot.id);
        self.render_plugins_card(
            &format!("Plugins for Bot \"{}\"", bot.name),
            "Isolated to this bot only — bot plugins & MCP servers never leak into coding sessions or other bots.",
            &plugins_dir,
            &self.bot_plugins,
            &self.bot_mcp_servers,
            self.bot_mcp_loading,
            &self.bot_plugin_install_input,
            None,
            true,
            cx,
        )
        .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_plugins_card(
        &self,
        title: &str,
        subtitle: &str,
        plugins_dir: &PathBuf,
        plugins: &[DiscoveredPlugin],
        mcp_servers: &[McpServerSnapshot],
        mcp_loading: bool,
        install_input: &Entity<InputState>,
        feedback: Option<&str>,
        is_bot: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let scope_key = if is_bot { "bot" } else { "space" };
        let plugins_dir_open = plugins_dir.clone();
        let plugins_dir_display = plugins_dir.display().to_string();
        let enabled_color = gpui::Hsla::from(rgb(0x3fb950));
        let disabled_color = theme.muted_foreground;
        let err_color = gpui::Hsla::from(rgb(0xf85149));

        div()
            .p_3()
            .rounded_md()
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_3()
            // Header row: title + Open Folder + Refresh
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child(title.to_string()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(subtitle.to_string()),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new(SharedString::from(format!(
                                    "{scope_key}-plugins-open-folder"
                                )))
                                .ghost()
                                .xsmall()
                                .icon(IconName::FolderOpen)
                                .label("Open Folder")
                                .on_click(cx.listener(move |_, _, _, _| {
                                    let _ = std::fs::create_dir_all(&plugins_dir_open);
                                    open_folder_in_os(&plugins_dir_open);
                                })),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "{scope_key}-plugins-refresh"
                                )))
                                .outline()
                                .xsmall()
                                .icon(IconName::Redo2)
                                .label("Refresh")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if is_bot {
                                        this.refresh_active_bot_plugins(false, cx);
                                    } else {
                                        this.refresh_active_space_plugins(false, cx);
                                    }
                                    cx.notify();
                                })),
                            ),
                    ),
            )
            // Plugins directory path
            .child(
                div()
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(theme.background)
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .truncate()
                    .child(plugins_dir_display),
            )
            // Install from Local Folder / Git URL
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(install_input).xsmall()),
                    )
                    .child(
                        Button::new(SharedString::from(format!(
                            "{scope_key}-plugins-install"
                        )))
                        .primary()
                        .xsmall()
                        .icon(IconName::Plus)
                        .label("Install")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if is_bot {
                                this.install_bot_plugin(window, cx);
                            } else {
                                this.install_space_plugin(window, cx);
                            }
                        })),
                    ),
            )
            // Optional inline feedback banner (used by Space Settings; Bot Settings has top banner)
            .when_some(feedback.map(ToString::to_string), |el, fb| {
                let is_err = fb.starts_with("Failed");
                let accent = if is_err { err_color } else { enabled_color };
                el.child(
                    div()
                        .px_2p5()
                        .py_1p5()
                        .rounded_sm()
                        .bg(theme.background)
                        .border_1()
                        .border_color(accent)
                        .text_xs()
                        .text_color(accent)
                        .child(fb),
                )
            })
            // Discovered plugins list or empty state
            .child(if plugins.is_empty() {
                div()
                    .p_3()
                    .rounded_sm()
                    .bg(theme.background)
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(
                        "No plugins installed yet. Install a Claude Code-compatible bundle from a local folder or Git URL above, or place skills/, agents/*.md, or hooks/hooks.json in the plugins folder.",
                    )
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(plugins.iter().map(|plugin| {
                        let plugin_id = plugin.id.clone();
                        let next_enabled = !plugin.enabled;
                        let status_color = if plugin.enabled {
                            enabled_color
                        } else {
                            disabled_color
                        };
                        let skills_label = if plugin.skill_count == 1 {
                            "1 skill".to_string()
                        } else {
                            format!("{} skills", plugin.skill_count)
                        };
                        let agents_label = if plugin.subagent_count == 1 {
                            "1 subagent".to_string()
                        } else {
                            format!("{} subagents", plugin.subagent_count)
                        };
                        let hooks_label = if plugin.hook_count == 1 {
                            "1 hook".to_string()
                        } else {
                            format!("{} hooks", plugin.hook_count)
                        };

                        div()
                            .p_2p5()
                            .rounded_sm()
                            .bg(theme.background)
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .size(px(7.0))
                                                    .flex_shrink_0()
                                                    .rounded_full()
                                                    .bg(status_color),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(if plugin.enabled {
                                                        theme.foreground
                                                    } else {
                                                        theme.muted_foreground
                                                    })
                                                    .truncate()
                                                    .child(plugin.name.clone()),
                                            )
                                            .when(plugin.is_custom, |row| {
                                                row.child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .rounded_sm()
                                                        .bg(theme.secondary)
                                                        .border_1()
                                                        .border_color(theme.border)
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child("Built-in"),
                                                )
                                            })
                                            .when_some(plugin.version.clone(), |row, ver| {
                                                row.child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .rounded_sm()
                                                        .bg(theme.secondary)
                                                        .border_1()
                                                        .border_color(theme.border)
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(format!("v{ver}")),
                                                )
                                            })
                                            .when(!plugin.enabled, |row| {
                                                row.child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .rounded_sm()
                                                        .bg(theme.secondary)
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child("Disabled"),
                                                )
                                            }),
                                    )
                                    .child(
                                        div().flex_shrink_0().child(
                                            Button::new(SharedString::from(format!(
                                                "{scope_key}-plugin-toggle-{}",
                                                plugin.id
                                            )))
                                            .outline()
                                            .xsmall()
                                            .label(if plugin.enabled {
                                                "Disable"
                                            } else {
                                                "Enable"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if is_bot {
                                                    this.toggle_bot_plugin(
                                                        plugin_id.clone(),
                                                        next_enabled,
                                                        cx,
                                                    );
                                                } else {
                                                    this.toggle_space_plugin(
                                                        plugin_id.clone(),
                                                        next_enabled,
                                                        cx,
                                                    );
                                                }
                                            })),
                                        ),
                                    ),
                            )
                            .when_some(plugin.description.clone(), |card, desc| {
                                card.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(desc),
                                )
                            })
                            // Component counts + optional author
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm()
                                            .bg(theme.secondary)
                                            .text_xs()
                                            .text_color(theme.foreground)
                                            .child(skills_label),
                                    )
                                    .child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm()
                                            .bg(theme.secondary)
                                            .text_xs()
                                            .text_color(theme.foreground)
                                            .child(agents_label),
                                    )
                                    .child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm()
                                            .bg(theme.secondary)
                                            .text_xs()
                                            .text_color(theme.foreground)
                                            .child(hooks_label),
                                    )
                                    .when(plugin.mcp_server_count > 0, |row| {
                                        let mcp_label = if plugin.mcp_server_count == 1 {
                                            "1 MCP".to_string()
                                        } else {
                                            format!("{} MCP", plugin.mcp_server_count)
                                        };
                                        row.child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(theme.secondary)
                                                .text_xs()
                                                .text_color(theme.foreground)
                                                .child(mcp_label),
                                        )
                                    })
                                    .when_some(plugin.author.clone(), |row, author| {
                                        row.child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(format!("by {author}")),
                                        )
                                    }),
                            )
                    }))
                    .into_any_element()
            })
            // MCP Servers (`.mcp.json`) section
            .child(
                div()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child("MCP Servers (.mcp.json)"),
                                    )
                                    .when(mcp_loading, |row| {
                                        row.child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child("Connecting…"),
                                        )
                                    }),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "{scope_key}-mcp-reload"
                                )))
                                .outline()
                                .xsmall()
                                .icon(IconName::Redo2)
                                .label("Reload")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if is_bot {
                                        this.refresh_active_bot_plugins(true, cx);
                                    } else {
                                        this.refresh_active_space_plugins(true, cx);
                                    }
                                    cx.notify();
                                })),
                            ),
                    )
                    .child(if mcp_servers.is_empty() {
                        div()
                            .p_2p5()
                            .rounded_sm()
                            .bg(theme.background)
                            .border_1()
                            .border_color(theme.border)
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(
                                "No MCP servers configured. Add a standard mcpServers .mcp.json in the plugins folder, plugins/custom/, or any plugin bundle.",
                            )
                            .into_any_element()
                    } else {
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .children(mcp_servers.iter().map(|srv| {
                                let (status_text, status_color, error_detail) = match &srv.status {
                                    McpServerStatus::Connected => {
                                        ("Connected", enabled_color, None)
                                    }
                                    McpServerStatus::Stopped => {
                                        ("Stopped", disabled_color, None)
                                    }
                                    McpServerStatus::Error(msg) => {
                                        ("Error", err_color, Some(msg.clone()))
                                    }
                                };
                                let tools_label = if srv.tool_count == 1 {
                                    "1 tool".to_string()
                                } else {
                                    format!("{} tools", srv.tool_count)
                                };
                                let tools_preview = if srv.tool_names.is_empty() {
                                    None
                                } else {
                                    Some(srv.tool_names.join(", "))
                                };

                                div()
                                    .p_2()
                                    .rounded_sm()
                                    .bg(theme.background)
                                    .border_1()
                                    .border_color(theme.border)
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .w_full()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        div()
                                                            .size(px(7.0))
                                                            .flex_shrink_0()
                                                            .rounded_full()
                                                            .bg(status_color),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                                            .text_color(theme.foreground)
                                                            .truncate()
                                                            .child(srv.name.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .px_1p5()
                                                            .py_0p5()
                                                            .rounded_sm()
                                                            .bg(theme.secondary)
                                                            .border_1()
                                                            .border_color(theme.border)
                                                            .text_xs()
                                                            .text_color(theme.muted_foreground)
                                                            .child(srv.transport_kind),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        div()
                                                            .px_1p5()
                                                            .py_0p5()
                                                            .rounded_sm()
                                                            .bg(theme.secondary)
                                                            .text_xs()
                                                            .text_color(status_color)
                                                            .child(status_text),
                                                    )
                                                    .child(
                                                        div()
                                                            .px_1p5()
                                                            .py_0p5()
                                                            .rounded_sm()
                                                            .bg(theme.secondary)
                                                            .text_xs()
                                                            .text_color(theme.foreground)
                                                            .child(tools_label),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .truncate()
                                            .child(srv.transport_detail.clone()),
                                    )
                                    .when_some(tools_preview, |card, preview| {
                                        card.child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .truncate()
                                                .child(format!("Tools: {preview}")),
                                        )
                                    })
                                    .when_some(error_detail, |card, err_msg| {
                                        card.child(
                                            div()
                                                .text_xs()
                                                .text_color(err_color)
                                                .child(err_msg),
                                        )
                                    })
                            }))
                            .into_any_element()
                    }),
            )
    }

    fn render_bot_settings_general_tab(
        &self,
        bot: &BotMeta,
        status_color: gpui::Hsla,
        status_text: &str,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let bid_pause = bot.id.clone();
        let bid_compact = bot.id.clone();
        let icon_choices = ["🤖", "🔍", "🛠️", "📝", "⚡", "🧠", "🚀", "🛡️"];

        let pause_btn = {
            let btn = Button::new("bot-pause-btn")
                .small()
                .label(if bot.paused { "Resume" } else { "Pause" })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_bot_pause(bid_pause.clone(), cx);
                }));
            if bot.paused {
                btn.primary()
            } else {
                btn.outline()
            }
        };

        div()
            .min_w_0()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_5()
            // Actions / Lifecycle section
            .child(
                div()
                    .min_w_0()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child("Actions / Lifecycle"),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .p_3()
                            .rounded_md()
                            .bg(theme.secondary)
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .flex_wrap()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(status_color)
                                                    .child(format!("Status: {status_text}")),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground)
                                                    .child(if bot.paused {
                                                        "Background wake-ups, scheduled tasks, and auto-compaction are suspended until resumed. Direct user messages are still allowed."
                                                    } else {
                                                        "Pause to suspend background wake-ups, schedules, and auto-compaction (direct messages remain allowed), or compact older context now."
                                                    }),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(pause_btn)
                                    .child(
                                        Button::new("bot-compact-btn")
                                            .outline()
                                            .small()
                                            .label("Compact")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.compact_bot_now(bid_compact.clone(), cx);
                                            })),
                                    ),
                            )
                            // Working Hours sub-section
                            .child({
                                let draft_schedule = BotWorkingHours {
                                    enabled: self.bot_working_hours_enabled,
                                    start_at: self
                                        .bot_working_hours_start_input
                                        .read(cx)
                                        .value()
                                        .trim()
                                        .to_string(),
                                    end_at: self
                                        .bot_working_hours_end_input
                                        .read(cx)
                                        .value()
                                        .trim()
                                        .to_string(),
                                    days: self.bot_working_hours_days.clone(),
                                }
                                .normalized();
                                let schedule_summary = if draft_schedule.enabled {
                                    if draft_schedule.validate().is_ok() {
                                        let in_working = is_in_working_hours(
                                            &draft_schedule,
                                            chrono::Local::now(),
                                        );
                                        let live_state = if in_working {
                                            "Active now"
                                        } else {
                                            "Outside working hours (paused)"
                                        };
                                        format!(
                                            "Working hours: {} – {} local ({}) · {}",
                                            draft_schedule.start_at,
                                            draft_schedule.end_at,
                                            draft_schedule.days_summary(),
                                            live_state,
                                        )
                                    } else {
                                        "Enter valid 24h HH:MM times and at least one day to save."
                                            .to_string()
                                    }
                                } else {
                                    "Working hours are off. Enable to run this bot only during local working hours."
                                        .to_string()
                                };
                                let day_options: [(u8, &str); 7] = [
                                    (1, "Mon"),
                                    (2, "Tue"),
                                    (3, "Wed"),
                                    (4, "Thu"),
                                    (5, "Fri"),
                                    (6, "Sat"),
                                    (7, "Sun"),
                                ];
                                let toggle_btn = {
                                    let btn = Button::new("bot-working-hours-toggle-btn")
                                        .small()
                                        .label(if self.bot_working_hours_enabled {
                                            "Enabled"
                                        } else {
                                            "Off"
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.bot_working_hours_enabled =
                                                !this.bot_working_hours_enabled;
                                            cx.notify();
                                        }));
                                    if self.bot_working_hours_enabled {
                                        btn.primary()
                                    } else {
                                        btn.outline()
                                    }
                                };
                                let show_save_when_off =
                                    !self.bot_working_hours_enabled && bot.working_hours.enabled;

                                div()
                                    .min_w_0()
                                    .pt_3()
                                    .mt_1()
                                    .border_t_1()
                                    .border_color(theme.border)
                                    .flex()
                                    .flex_col()
                                    .gap_2p5()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .flex_wrap()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .flex()
                                                    .flex_col()
                                                    .gap_0p5()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                                            .text_color(theme.foreground)
                                                            .child("Working Hours"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(theme.muted_foreground)
                                                            .child(schedule_summary),
                                                    ),
                                            )
                                            .child(toggle_btn),
                                    )
                                    .when(self.bot_working_hours_enabled, |el| {
                                        el.child(
                                            div()
                                                .min_w_0()
                                                .flex()
                                                .items_end()
                                                .flex_wrap()
                                                .gap_3()
                                                .child(
                                                    div()
                                                        .w(px(120.0))
                                                        .flex()
                                                        .flex_col()
                                                        .gap_1()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                                .text_color(theme.muted_foreground)
                                                                .child("Start (local)"),
                                                        )
                                                        .child(
                                                            Input::new(
                                                                &self.bot_working_hours_start_input,
                                                            )
                                                            .small(),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .w(px(120.0))
                                                        .flex()
                                                        .flex_col()
                                                        .gap_1()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                                .text_color(theme.muted_foreground)
                                                                .child("End (local)"),
                                                        )
                                                        .child(
                                                            Input::new(
                                                                &self.bot_working_hours_end_input,
                                                            )
                                                            .small(),
                                                        ),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .gap_1()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(theme.muted_foreground)
                                                        .child("Days"),
                                                )
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .flex()
                                                        .items_center()
                                                        .flex_wrap()
                                                        .gap_1p5()
                                                        .children(day_options.iter().map(
                                                            |(day_num, label)| {
                                                                let day_val = *day_num;
                                                                let is_sel = self
                                                                    .bot_working_hours_days
                                                                    .contains(&day_val);
                                                                div()
                                                                    .id(SharedString::from(format!(
                                                                        "bot-working-day-{day_val}"
                                                                    )))
                                                                    .px_2()
                                                                    .py_1()
                                                                    .rounded_md()
                                                                    .cursor_pointer()
                                                                    .text_xs()
                                                                    .font_weight(if is_sel {
                                                                        gpui::FontWeight::SEMIBOLD
                                                                    } else {
                                                                        gpui::FontWeight::NORMAL
                                                                    })
                                                                    .bg(if is_sel {
                                                                        theme.background
                                                                    } else {
                                                                        theme.secondary
                                                                    })
                                                                    .text_color(if is_sel {
                                                                        theme.foreground
                                                                    } else {
                                                                        theme.muted_foreground
                                                                    })
                                                                    .border_1()
                                                                    .border_color(if is_sel {
                                                                        theme.primary
                                                                    } else {
                                                                        theme.border
                                                                    })
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            this.toggle_bot_working_day(
                                                                                day_val, cx,
                                                                            );
                                                                        },
                                                                    ))
                                                                    .child(*label)
                                                            },
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_end()
                                                .child(
                                                    Button::new("save-bot-working-hours-btn")
                                                        .primary()
                                                        .small()
                                                        .label("Save Schedule")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.save_bot_working_hours(cx);
                                                        })),
                                                ),
                                        )
                                    })
                                    .when(show_save_when_off, |el| {
                                        el.child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_end()
                                                .child(
                                                    Button::new("save-bot-working-hours-off-btn")
                                                        .primary()
                                                        .small()
                                                        .label("Save Schedule")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.save_bot_working_hours(cx);
                                                        })),
                                                ),
                                        )
                                    })
                            }),
                    ),
            )
            // Bot Identity (Name & Icon) section
            .child(
                div()
                    .min_w_0()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child("Bot Identity"),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .p_3()
                            .rounded_md()
                            .bg(theme.secondary)
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.muted_foreground)
                                            .child("Name"),
                                    )
                                    .child(Input::new(&self.bot_edit_name_input).small()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.muted_foreground)
                                            .child("Icon"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .gap_1p5()
                                            .children(icon_choices.iter().map(|ic| {
                                                let ic_str = (*ic).to_string();
                                                let is_sel = self.bot_edit_icon == ic_str;
                                                let ic_click = ic_str.clone();
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "edit-bot-icon-{ic_str}"
                                                    )))
                                                    .px_2()
                                                    .py_1()
                                                    .rounded_md()
                                                    .cursor_pointer()
                                                    .bg(if is_sel {
                                                        theme.background
                                                    } else {
                                                        theme.secondary
                                                    })
                                                    .border_1()
                                                    .border_color(if is_sel {
                                                        theme.primary
                                                    } else {
                                                        theme.border
                                                    })
                                                    .text_sm()
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.bot_edit_icon = ic_click.clone();
                                                        cx.notify();
                                                    }))
                                                    .child(ic_str)
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_end()
                                    .child(
                                        Button::new("save-bot-settings-btn")
                                            .primary()
                                            .small()
                                            .label("Save Changes")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.save_bot_settings(cx);
                                            })),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_bot_settings_schedules_tab(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let schedule_count = self.bot_schedules.len();
        let schedules_heading = if schedule_count > 0 {
            format!("Scheduled Tasks ({schedule_count})")
        } else {
            "Scheduled Tasks".to_string()
        };

        div()
            .min_w_0()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(schedules_heading),
                    )
                    .child(
                        Button::new("refresh-bot-schedules-btn")
                            .ghost()
                            .xsmall()
                            .label("Refresh")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_active_bot_schedules();
                                cx.notify();
                            })),
                    ),
            )
            .child(if self.bot_schedules.is_empty() {
                div()
                    .p_4()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("No scheduled tasks configured for this bot.")
                    .into_any_element()
            } else {
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .children(
                        self.bot_schedules
                            .iter()
                            .map(|task| self.render_bot_schedule_card(task, cx)),
                    )
                    .into_any_element()
            })
            .into_any_element()
    }

    fn render_bot_settings_instructions_tab(
        &self,
        bot: &BotMeta,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let is_editing = self.bot_agent_md_editing;
        let has_content = bot_agent_md_has_content(&self.bot_agent_md_content);
        let agent_md_path = bot.bot_dir.join("agent.md").display().to_string();

        let bot_memory_dir = self.store.bot_memory_dir(&bot.id);
        let bot_memory_dir_display = bot_memory_dir.display().to_string();
        let bot_memory_dir_open = bot_memory_dir.clone();
        let bot_id_for_mem = bot.id.clone();
        let bot_name_for_mem = bot.name.clone();

        div()
            .min_w_0()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_5()
            // agent.md section (Markdown by default, Edit / Save / Cancel toggle)
            .child(
                div()
                    .min_w_0()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child("Instructions (agent.md)"),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_size(px(11.0))
                                            .text_color(theme.muted_foreground)
                                            .truncate()
                                            .child(agent_md_path),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .when(!is_editing, |el| {
                                        el.child(
                                            Button::new("edit-bot-agent-md-btn")
                                                .outline()
                                                .xsmall()
                                                .label("Edit")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.start_editing_bot_agent_md(window, cx);
                                                })),
                                        )
                                    })
                                    .when(is_editing, |el| {
                                        el.child(
                                            Button::new("cancel-bot-agent-md-btn")
                                                .ghost()
                                                .xsmall()
                                                .label("Cancel")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.cancel_editing_bot_agent_md(window, cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("save-bot-agent-md-btn")
                                                .primary()
                                                .xsmall()
                                                .icon(IconName::Check)
                                                .label("Save")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.save_bot_agent_md(cx);
                                                })),
                                        )
                                    }),
                            ),
                    )
                    .child(if is_editing {
                        div()
                            .min_w_0()
                            .w_full()
                            .child(Textarea::new(&self.bot_edit_agent_md_input).small())
                            .into_any_element()
                    } else if has_content {
                        div()
                            .min_w_0()
                            .w_full()
                            .p_4()
                            .rounded_md()
                            .bg(theme.secondary)
                            .border_1()
                            .border_color(theme.border)
                            .text_sm()
                            .text_color(theme.foreground)
                            .child(
                                self.markdown_view(
                                    SharedString::from(format!("bot-agent-md-preview-{}", bot.id)),
                                    self.bot_agent_md_content.clone(),
                                    cx,
                                )
                                .h_auto()
                                .w_full()
                                .text_sm()
                                .text_left()
                                .selectable(true),
                            )
                            .into_any_element()
                    } else {
                        div()
                            .min_w_0()
                            .w_full()
                            .px_4()
                            .py_5()
                            .rounded_md()
                            .bg(theme.secondary)
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("No instructions in agent.md yet."),
                            )
                            .child(
                                Button::new("add-bot-agent-md-btn")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .label("Add instructions")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.start_editing_bot_agent_md(window, cx);
                                    })),
                            )
                            .into_any_element()
                    }),
            )
            // Bot Memory section (memory/ directory & files)
            .child(
                div()
                    .min_w_0()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child(if self.bot_memory_files.is_empty() {
                                        "Bot Memory".to_string()
                                    } else {
                                        format!("Bot Memory ({})", self.bot_memory_files.len())
                                    }),
                            )
                            .child(
                                Button::new("refresh-bot-memory-btn")
                                    .ghost()
                                    .xsmall()
                                    .label("Refresh")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_active_bot_memory_files();
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .p_3()
                            .rounded_md()
                            .bg(theme.secondary)
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .truncate()
                                            .child(bot_memory_dir_display),
                                    )
                                    .child(
                                        div().flex_shrink_0().child(
                                            Button::new("open-bot-memory-dir")
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::FolderOpen)
                                                .label("Open Folder")
                                                .on_click(cx.listener(move |this, _, _, _| {
                                                    let _ = this.store.ensure_bot_memory(
                                                        &bot_id_for_mem,
                                                        &bot_name_for_mem,
                                                    );
                                                    open_folder_in_os(&bot_memory_dir_open);
                                                })),
                                        ),
                                    ),
                            )
                            .child(if self.bot_memory_files.is_empty() {
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("No memory files created yet.")
                                    .into_any_element()
                            } else {
                                div()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .children(self.bot_memory_files.iter().map(|rel| {
                                        div()
                                            .min_w_0()
                                            .px_2()
                                            .py_1()
                                            .rounded_sm()
                                            .bg(theme.background)
                                            .border_1()
                                            .border_color(theme.border)
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                Icon::new(IconName::File)
                                                    .xsmall()
                                                    .text_color(theme.muted_foreground),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .text_xs()
                                                    .text_color(theme.foreground)
                                                    .truncate()
                                                    .child(rel.clone()),
                                            )
                                    }))
                                    .into_any_element()
                            }),
                    ),
            )
            .into_any_element()
    }

    fn render_bot_inbox_section(&self, bot: &BotMeta, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let settings = self
            .bot_inbox_settings
            .clone()
            .unwrap_or_else(|| BotInboxSettings::default_for(&bot.id));
        let bot_is_busy = !self.is_bot_idle(&bot.session_id);
        let unread_count = self.bot_inbox_unread_count;
        let heading = if unread_count > 0 {
            format!("Inbox Queue & Notification Settings ({unread_count} unread)")
        } else {
            "Inbox Queue & Notification Settings".to_string()
        };

        let immediate_label = format!(">= {}", settings.immediate_min_severity.as_str());
        let digest_label = format_inbox_digest_interval(settings.digest_interval_secs);
        let muted_label = format_inbox_muted_events(&settings.muted_event_types);
        let bot_state_color = if bot.paused {
            gpui::Hsla::from(rgb(0xd29922))
        } else {
            gpui::Hsla::from(rgb(0x3fb950))
        };
        let bot_state_label = if bot.paused { "Paused" } else { "Active" };

        let show_acked_btn = {
            let btn = Button::new("bot-inbox-show-acked-btn")
                .xsmall()
                .label(if self.bot_inbox_show_acked {
                    "Hide Acknowledged"
                } else {
                    "Show Acknowledged"
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_bot_inbox_show_acked(cx);
                }));
            if self.bot_inbox_show_acked {
                btn.outline()
            } else {
                btn.ghost()
            }
        };

        div()
            .min_w_0()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_2()
            // Section header + quick actions
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(heading),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .flex_wrap()
                            .gap_1()
                            .child(show_acked_btn)
                            .when(unread_count > 0, |el| {
                                el.child(
                                    Button::new("bot-inbox-ack-all-btn")
                                        .outline()
                                        .xsmall()
                                        .label("Ack All")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.ack_all_bot_inbox_messages_ui(cx);
                                        })),
                                )
                            })
                            .child(
                                Button::new("bot-inbox-refresh-btn")
                                    .ghost()
                                    .xsmall()
                                    .label("Refresh")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_active_bot_inbox();
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Delivery Policy Summary card
            .child(
                div()
                    .min_w_0()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child("Delivery Policy"),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_wrap()
                            .gap_x_4()
                            .gap_y_1()
                            .text_xs()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_color(theme.muted_foreground)
                                            .child("Immediate:"),
                                    )
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .child(immediate_label),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_color(theme.muted_foreground)
                                            .child("Digest:"),
                                    )
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .child(digest_label),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_color(theme.muted_foreground)
                                            .child("Muted:"),
                                    )
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .child(muted_label),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_color(theme.muted_foreground)
                                            .child("Bot:"),
                                    )
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(bot_state_color)
                                            .child(bot_state_label),
                                    ),
                            ),
                    ),
            )
            // Message queue list (or empty state)
            .child(if self.bot_inbox_messages.is_empty() {
                div()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(if self.bot_inbox_show_acked {
                        "No inbox messages recorded for this bot."
                    } else {
                        "No pending (unread) inbox messages."
                    })
                    .into_any_element()
            } else {
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(self.bot_inbox_messages.iter().map(|msg| {
                        self.render_bot_inbox_message_card(
                            msg,
                            &settings,
                            bot.paused,
                            bot_is_busy,
                            cx,
                        )
                    }))
                    .into_any_element()
            })
            .into_any_element()
    }

    fn render_bot_inbox_message_card(
        &self,
        msg: &InboxMessage,
        settings: &BotInboxSettings,
        bot_paused: bool,
        bot_is_busy: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let severity_color = match msg.severity {
            InboxSeverity::Urgent => gpui::Hsla::from(rgb(0xf85149)),
            InboxSeverity::Warning => gpui::Hsla::from(rgb(0xd29922)),
            InboxSeverity::Info => gpui::Hsla::from(rgb(0x58a6ff)),
            InboxSeverity::Low => theme.muted_foreground,
        };
        let reason = classify_inbox_waiting_reason(msg, settings, bot_paused, bot_is_busy);
        let reason_color = match reason {
            InboxWaitingReason::BotPaused | InboxWaitingReason::QueuedBotBusy => {
                gpui::Hsla::from(rgb(0xd29922))
            }
            InboxWaitingReason::DeliveredAwaitingAck | InboxWaitingReason::ReadyImmediate => {
                gpui::Hsla::from(rgb(0x3fb950))
            }
            InboxWaitingReason::QueuedForDigest => gpui::Hsla::from(rgb(0x58a6ff)),
            InboxWaitingReason::EventMuted
            | InboxWaitingReason::PullOnlyManualCheck
            | InboxWaitingReason::Acknowledged => theme.muted_foreground,
        };
        let timestamp = format_schedule_timestamp(Some(msg.created_at), "—");
        let is_unread = msg.acked_at.is_none();
        let msg_id_for_ack = msg.id.clone();

        let trimmed_body = msg.body.trim();
        let preview = inbox_message_body_preview(trimmed_body);
        let is_expanded = self.bot_inbox_expanded_ids.contains(&msg.id);
        let display_body = if is_expanded || !preview.is_truncated {
            trimmed_body.to_string()
        } else {
            preview.text.clone()
        };
        let msg_id_for_expand = msg.id.clone();
        let msg_id_for_toggle_btn = msg.id.clone();

        div()
            .min_w_0()
            .flex_shrink_0()
            .p_3()
            .rounded_md()
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_1p5()
            // Top row: severity badge, event_type, waiting-reason tag, timestamp, Ack button
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .flex_wrap()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(theme.background)
                                    .border_1()
                                    .border_color(theme.border)
                                    .text_size(px(10.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(severity_color)
                                    .child(msg.severity.as_str()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(theme.background)
                                    .text_size(px(10.0))
                                    .text_color(theme.muted_foreground)
                                    .child(msg.event_type.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(theme.background)
                                    .border_1()
                                    .border_color(theme.border)
                                    .text_size(px(10.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(reason_color)
                                    .child(reason.label()),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(theme.muted_foreground)
                                    .child(timestamp),
                            )
                            .when(is_unread, |el| {
                                el.child(
                                    Button::new(SharedString::from(format!(
                                        "bot-inbox-ack-{}",
                                        msg.id
                                    )))
                                    .outline()
                                    .xsmall()
                                    .label("Ack")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.ack_bot_inbox_message_ui(msg_id_for_ack.clone(), cx);
                                    })),
                                )
                            }),
                    ),
            )
            // Title
            .child(
                div()
                    .min_w_0()
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(if is_unread {
                        theme.foreground
                    } else {
                        theme.muted_foreground
                    })
                    .child(msg.title.clone()),
            )
            // Body preview / full content (expandable when truncated)
            .when(!display_body.is_empty(), |el| {
                let body_box = div()
                    .id(SharedString::from(format!("bot-inbox-body-{}", msg.id)))
                    .min_w_0()
                    .p_2()
                    .rounded_sm()
                    .bg(theme.background)
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .when(preview.is_truncated, |box_el| {
                        box_el
                            .cursor_pointer()
                            .hover(|s| s.border_color(theme.primary))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_bot_inbox_message_expanded(
                                    msg_id_for_expand.clone(),
                                    cx,
                                );
                            }))
                    })
                    .child(display_body);

                el.child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(body_box)
                        .when(preview.is_truncated, |wrap| {
                            wrap.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_end()
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "bot-inbox-expand-{}",
                                            msg.id
                                        )))
                                        .ghost()
                                        .xsmall()
                                        .label(if is_expanded {
                                            "Show less"
                                        } else {
                                            "Show more"
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_bot_inbox_message_expanded(
                                                msg_id_for_toggle_btn.clone(),
                                                cx,
                                            );
                                        })),
                                    ),
                            )
                        }),
                )
            })
            .into_any_element()
    }

    fn render_bot_schedule_card(&self, task: &ScheduledTask, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let title = schedule_display_title(task);
        let has_custom_label = task
            .label
            .as_deref()
            .map(|l| !l.trim().is_empty())
            .unwrap_or(false);
        let status = schedule_status(task);
        let status_color = match status {
            ScheduleDisplayStatus::Active => gpui::Hsla::from(rgb(0x3fb950)),
            ScheduleDisplayStatus::Paused => gpui::Hsla::from(rgb(0xd29922)),
            ScheduleDisplayStatus::Completed => theme.muted_foreground,
        };
        let severity_color = match task.severity {
            InboxSeverity::Urgent => gpui::Hsla::from(rgb(0xf85149)),
            InboxSeverity::Warning => gpui::Hsla::from(rgb(0xd29922)),
            InboxSeverity::Info => gpui::Hsla::from(rgb(0x58a6ff)),
            InboxSeverity::Low => theme.muted_foreground,
        };
        let cadence = format_schedule_cadence(&task.kind);
        let next_run = format_schedule_timestamp(task.next_run_at, "—");
        let last_run = format_schedule_timestamp(task.last_run_at, "Never");
        let runs = format_schedule_run_count(task.run_count, task.max_runs);
        let is_prompt_expanded = self.bot_schedule_expanded_ids.contains(&task.id);
        let task_id_for_toggle = task.id.clone();

        div()
            .min_w_0()
            .flex_shrink_0()
            .p_3()
            .rounded_md()
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_2()
            // Header row: label (or ID fallback) + status pill
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .overflow_hidden()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .truncate()
                                    .child(title),
                            )
                            .when(has_custom_label, |el| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(10.0))
                                        .text_color(theme.muted_foreground)
                                        .child(format!("({})", task.id)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(theme.background)
                                    .border_1()
                                    .border_color(theme.border)
                                    .text_size(px(10.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(severity_color)
                                    .child(task.severity.as_str()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(theme.background)
                                    .border_1()
                                    .border_color(theme.border)
                                    .text_size(px(10.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(status_color)
                                    .child(status.label()),
                            ),
                    ),
            )
            // Metadata rows: Cadence, Runs, Next run, Last run
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .gap_x_4()
                    .gap_y_1()
                    .text_xs()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().text_color(theme.muted_foreground).child("Cadence:"))
                            .child(div().text_color(theme.foreground).child(cadence)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().text_color(theme.muted_foreground).child("Runs:"))
                            .child(div().text_color(theme.foreground).child(runs)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().text_color(theme.muted_foreground).child("Next run:"))
                            .child(div().text_color(theme.foreground).child(next_run)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().text_color(theme.muted_foreground).child("Last run:"))
                            .child(div().text_color(theme.foreground).child(last_run)),
                    ),
            )
            // Wake-up prompt content (collapsed by default; expandable per schedule ID)
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "bot-sched-prompt-toggle-{}",
                                task.id
                            )))
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(theme.background)
                            .border_1()
                            .border_color(theme.border)
                            .hover(|s| s.border_color(theme.primary))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_bot_schedule_prompt_expanded(
                                    task_id_for_toggle.clone(),
                                    cx,
                                );
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        Icon::new(if is_prompt_expanded {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .xsmall()
                                        .text_color(theme.muted_foreground),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .child("Wake-up Prompt"),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.muted_foreground)
                                    .child(if is_prompt_expanded {
                                        "Hide prompt"
                                    } else {
                                        "Show prompt"
                                    }),
                            ),
                    )
                    .when(is_prompt_expanded, |el| {
                        el.child(
                            div()
                                .min_w_0()
                                .w_full()
                                .p_2p5()
                                .rounded_sm()
                                .bg(theme.background)
                                .border_1()
                                .border_color(theme.border)
                                .text_xs()
                                .text_color(theme.foreground)
                                .child(
                                    self.markdown_view(
                                        SharedString::from(format!(
                                            "bot-sched-prompt-{}",
                                            task.id
                                        )),
                                        task.prompt.clone(),
                                        cx,
                                    )
                                    .w_full()
                                    .h_auto()
                                    .text_xs()
                                    .text_left()
                                    .selectable(true),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_issues_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let space_name = self
            .active_space()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "Default".to_string());
        let selected_issue = self
            .selected_issue_id
            .as_ref()
            .and_then(|id| self.issues.iter().find(|i| &i.id == id))
            .cloned();

        div()
            .relative()
            .flex_1()
            .h_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            // Top Kanban Toolbar
            .child(
                div()
                    .px_4()
                    .py_3()
                    .bg(theme.sidebar)
                    .border_b_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(theme.foreground)
                                    .child(format!("📋 Issues · {space_name}")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("{} total", self.issues.len())),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .w(px(360.0))
                            .child(
                                div()
                                    .flex_1()
                                    .child(Input::new(&self.new_issue_title_input).small()),
                            )
                            .child(
                                Button::new("add-issue-btn")
                                    .primary()
                                    .small()
                                    .icon(IconName::Plus)
                                    .label("Add")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.create_issue_from_input(window, cx);
                                    })),
                            ),
                    ),
            )
            // Full-width Kanban Board (4 columns; issue details render as a floating overlay above)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .flex()
                    // 4 Kanban Columns
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .p_3()
                            .flex()
                            .gap_3()
                            .children(IssueStatus::all().into_iter().map(|col_status| {
                                let col_issues: Vec<IssueMeta> = self
                                    .issues
                                    .iter()
                                    .filter(|i| i.status == col_status)
                                    .cloned()
                                    .collect();
                                let col_count = col_issues.len();

                                div()
                                    .flex_1()
                                    .min_w(px(180.0))
                                    .h_full()
                                    .min_h_0()
                                    .rounded_lg()
                                    .bg(theme.sidebar)
                                    .border_1()
                                    .border_color(theme.border)
                                    .drag_over::<DraggedIssue>(move |style, _dragged, _window, cx| {
                                        style.border_color(cx.theme().primary)
                                    })
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .px_3()
                                            .py_2()
                                            .border_b_1()
                                            .border_color(theme.border)
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui::FontWeight::BOLD)
                                                    .text_color(theme.foreground)
                                                    .child(col_status.label()),
                                            )
                                            .child(
                                                div()
                                                    .px_1p5()
                                                    .rounded_sm()
                                                    .bg(theme.secondary)
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground)
                                                    .child(format!("{col_count}")),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "kanban-col-{}",
                                                col_status.as_str()
                                            )))
                                            .flex_1()
                                            .min_h_0()
                                            .overflow_y_scroll()
                                            .p_2()
                                            .flex()
                                            .flex_col()
                                            .gap_2()
                                            .on_drop(cx.listener(
                                                move |this, dragged: &DraggedIssue, _window, cx| {
                                                    if dragged.source_status == col_status
                                                        && dragged.source_index + 1 == col_count
                                                    {
                                                        return;
                                                    }
                                                    this.move_issue_to_position(
                                                        dragged.issue_id.clone(),
                                                        col_status,
                                                        Some(col_count),
                                                        cx,
                                                    );
                                                },
                                            ))
                                            .children(col_issues.into_iter().enumerate().map(|(idx, issue)| {
                                                let is_sel = self.selected_issue_id.as_deref()
                                                    == Some(issue.id.as_str());
                                                let iid = issue.id.clone();
                                                let iid_prev = issue.id.clone();
                                                let iid_next = issue.id.clone();
                                                let iid_drag_over = issue.id.clone();
                                                let iid_drop = issue.id.clone();
                                                let drag_payload = DraggedIssue {
                                                    issue_id: issue.id.clone(),
                                                    number: issue.number,
                                                    title: issue.title.clone(),
                                                    source_status: col_status,
                                                    source_index: idx,
                                                };
                                                let prev_st = issue.status.prev();
                                                let next_st = issue.status.next();
                                                let bot_badge =
                                                    issue.assigned_bot_id.as_ref().and_then(|bid| {
                                                        self.bots
                                                            .iter()
                                                            .find(|b| &b.id == bid)
                                                            .map(|b| format!("{} {}", b.icon, b.name))
                                                    });

                                                div()
                                                    .id(SharedString::from(format!(
                                                        "issue-card-{}",
                                                        issue.id
                                                    )))
                                                    .px_2p5()
                                                    .py_2()
                                                    .rounded_md()
                                                    .bg(theme.background)
                                                    .border_1()
                                                    .border_color(if is_sel {
                                                        theme.primary
                                                    } else {
                                                        theme.border
                                                    })
                                                    .hover(|s| s.border_color(theme.primary))
                                                    .cursor_pointer()
                                                    .flex()
                                                    .flex_col()
                                                    .gap_1p5()
                                                    .on_drag(
                                                        drag_payload,
                                                        |dragged, _offset, _window, cx| {
                                                            cx.new(|_| DraggedIssuePreview {
                                                                number: dragged.number,
                                                                title: dragged.title.clone(),
                                                            })
                                                        },
                                                    )
                                                    .drag_over::<DraggedIssue>(move |style, dragged, _window, cx| {
                                                        if dragged.issue_id == iid_drag_over {
                                                            return style;
                                                        }
                                                        let accent = cx.theme().primary;
                                                        if dragged.source_status == col_status
                                                            && dragged.source_index < idx
                                                        {
                                                            style.border_b_2().border_color(accent)
                                                        } else {
                                                            style.border_t_2().border_color(accent)
                                                        }
                                                    })
                                                    .on_drop(cx.listener(
                                                        move |this, dragged: &DraggedIssue, _window, cx| {
                                                            if dragged.issue_id == iid_drop {
                                                                return;
                                                            }
                                                            this.move_issue_to_position(
                                                                dragged.issue_id.clone(),
                                                                col_status,
                                                                Some(idx),
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.select_issue(
                                                                iid.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(gpui::FontWeight::MEDIUM)
                                                            .text_color(theme.muted_foreground)
                                                            .child(format!("#{}", issue.number)),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                                            .text_color(theme.foreground)
                                                            .child(issue.title.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .items_center()
                                                            .justify_between()
                                                            .gap_1()
                                                            .child(if let Some(badge) = bot_badge {
                                                                div()
                                                                    .px_1p5()
                                                                    .py(px(1.0))
                                                                    .rounded_sm()
                                                                    .bg(theme.secondary)
                                                                    .text_xs()
                                                                    .text_color(theme.foreground)
                                                                    .child(badge)
                                                            } else {
                                                                div()
                                                            })
                                                            .child(
                                                                div()
                                                                    .flex()
                                                                    .items_center()
                                                                    .gap_1()
                                                                    .when_some(
                                                                        prev_st,
                                                                        |el, st| {
                                                                            el.child(
                                                                                div()
                                                                                    .id(SharedString::from(format!(
                                                                                        "mv-prev-{}",
                                                                                        iid_prev
                                                                                    )))
                                                                                    .px_1()
                                                                                    .rounded_sm()
                                                                                    .bg(theme.secondary)
                                                                                    .text_xs()
                                                                                    .text_color(theme.muted_foreground)
                                                                                    .hover(|s| s.text_color(theme.foreground))
                                                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                                                        cx.stop_propagation();
                                                                                        this.move_issue(iid_prev.clone(), st, cx);
                                                                                    }))
                                                                                    .child("←"),
                                                                            )
                                                                        },
                                                                    )
                                                                    .when_some(
                                                                        next_st,
                                                                        |el, st| {
                                                                            el.child(
                                                                                div()
                                                                                    .id(SharedString::from(format!(
                                                                                        "mv-next-{}",
                                                                                        iid_next
                                                                                    )))
                                                                                    .px_1()
                                                                                    .rounded_sm()
                                                                                    .bg(theme.secondary)
                                                                                    .text_xs()
                                                                                    .text_color(theme.muted_foreground)
                                                                                    .hover(|s| s.text_color(theme.foreground))
                                                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                                                        cx.stop_propagation();
                                                                                        this.move_issue(iid_next.clone(), st, cx);
                                                                                    }))
                                                                                    .child("→"),
                                                                            )
                                                                        },
                                                                    ),
                                                            ),
                                                    )
                                            }))
                                            // Trailing drop zone for appending to the end of a column or dropping into an empty column
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "kanban-col-end-{}",
                                                        col_status.as_str()
                                                    )))
                                                    .flex_1()
                                                    .min_h(px(36.0))
                                                    .rounded_md()
                                                    .drag_over::<DraggedIssue>(move |style, dragged, _window, cx| {
                                                        if dragged.source_status == col_status
                                                            && dragged.source_index + 1 == col_count
                                                        {
                                                            return style;
                                                        }
                                                        let accent = cx.theme().primary;
                                                        if col_count == 0 {
                                                            style
                                                                .border_1()
                                                                .border_color(accent)
                                                                .bg(accent.opacity(0.08))
                                                        } else {
                                                            style
                                                                .border_t_2()
                                                                .border_color(accent)
                                                        }
                                                    })
                                                    .on_drop(cx.listener(
                                                        move |this, dragged: &DraggedIssue, _window, cx| {
                                                            if dragged.source_status == col_status
                                                                && dragged.source_index + 1 == col_count
                                                            {
                                                                return;
                                                            }
                                                            this.move_issue_to_position(
                                                                dragged.issue_id.clone(),
                                                                col_status,
                                                                Some(col_count),
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            ),
                                    )
                            })),
                    ),
            )
            // Floating Issue Detail Overlay above the full-width Kanban board
            .when_some(selected_issue, |el, issue| {
                el.child(self.render_issue_detail_overlay(issue, cx))
            })
    }

    fn render_issue_detail_overlay(
        &self,
        issue: IssueMeta,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let is_editing = self.issue_editing;
        let iid_del = issue.id.clone();
        let inum_del = issue.number;
        let ititle_del = issue.title.clone();
        let iid_send = issue.id.clone();
        let has_bot = !self.bots.is_empty();
        let timestamps_label = format_issue_local_timestamps(issue.created_at, issue.updated_at);
        let desc_has_content = !issue.description.trim().is_empty();
        let desc_preview = build_issue_description_preview(&issue.description);
        let desc_is_long = desc_preview.is_some();
        let desc_expanded = !desc_is_long || self.issue_desc_expanded;
        let preview_id = SharedString::from(format!(
            "issue-desc-md-{}-{}",
            issue.id,
            if desc_expanded { "full" } else { "preview" }
        ));
        let title_id = SharedString::from(format!("issue-title-view-{}", issue.id));

        // Dimmed backdrop covering the Kanban view; clicking backdrop dismisses the overlay.
        div()
            .id("issue-detail-overlay-backdrop")
            .absolute()
            .inset_0()
            .bg(rgba(0x00000066))
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .key_context("IssueDetailOverlay")
            .track_focus(&self.issue_overlay_focus_handle)
            .on_action(cx.listener(|this, _: &DismissIssueOverlay, window, cx| {
                this.handle_issue_overlay_escape(window, cx);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.close_issue_overlay(window, cx);
                }),
            )
            // Floating Modal Panel
            .child(
                div()
                    .id("issue-detail-overlay-panel")
                    .w(px(740.0))
                    .max_w_full()
                    .h(px(640.0))
                    .max_h_full()
                    .rounded_xl()
                    .bg(theme.background)
                    .border_1()
                    .border_color(theme.border)
                    .shadow_lg()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    // ---- Header: #N badge, timestamps, Edit/Save/Cancel, Delete, Close, Title, Status ----
                    .child(
                        div()
                            .px_5()
                            .py_4()
                            .bg(theme.sidebar)
                            .border_b_1()
                            .border_color(theme.border)
                            .flex()
                            .flex_col()
                            .gap_3()
                            // Row 1: Issue ref badge + timestamps + action buttons
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .px_2()
                                                    .py(px(2.0))
                                                    .rounded_md()
                                                    .bg(theme.secondary)
                                                    .border_1()
                                                    .border_color(theme.border)
                                                    .text_xs()
                                                    .font_weight(gpui::FontWeight::BOLD)
                                                    .text_color(theme.foreground)
                                                    .flex_shrink_0()
                                                    .child(format!("#{}", issue.number)),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground)
                                                    .truncate()
                                                    .child(timestamps_label),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .flex_shrink_0()
                                            .when(!is_editing, |el| {
                                                el.child(
                                                    Button::new("edit-issue-btn")
                                                        .ghost()
                                                        .small()
                                                        .label("Edit")
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.start_editing_selected_issue(
                                                                    false, window, cx,
                                                                );
                                                            },
                                                        )),
                                                )
                                            })
                                            .when(is_editing, |el| {
                                                el.child(
                                                    Button::new("cancel-issue-edit-btn")
                                                        .ghost()
                                                        .small()
                                                        .label("Cancel")
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.cancel_issue_edit(window, cx);
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    Button::new("save-issue-btn")
                                                        .primary()
                                                        .small()
                                                        .icon(IconName::Check)
                                                        .label("Save")
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.save_selected_issue(
                                                                    window, cx,
                                                                );
                                                            },
                                                        )),
                                                )
                                            })
                                            .child(
                                                Button::new("delete-issue-btn")
                                                    .ghost()
                                                    .small()
                                                    .icon(IconName::Delete)
                                                    .tooltip("Delete issue")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.request_delete(
                                                                PendingDelete::Issue {
                                                                    issue_id: iid_del.clone(),
                                                                    issue_number: inum_del,
                                                                    issue_title: ititle_del.clone(),
                                                                },
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new("close-issue-overlay")
                                                    .ghost()
                                                    .small()
                                                    .icon(IconName::Close)
                                                    .tooltip("Close (Esc)")
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            this.close_issue_overlay(window, cx);
                                                        },
                                                    )),
                                            ),
                                    ),
                            )
                            // Row 2: Title (selectable view mode vs Input in edit mode)
                            .child(if is_editing {
                                div()
                                    .w_full()
                                    .child(Input::new(&self.issue_edit_title_input))
                                    .into_any_element()
                            } else {
                                div()
                                    .w_full()
                                    .text_base()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child(
                                        self.markdown_view(
                                            title_id,
                                            escape_markdown_inline(&issue.title),
                                            cx,
                                        )
                                        .w_full()
                                        .text_left()
                                        .selectable(true),
                                    )
                                    .into_any_element()
                            })
                            // Row 3: Interactive Status Switcher
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.muted_foreground)
                                            .mr_1()
                                            .child("Status"),
                                    )
                                    .children(IssueStatus::all().into_iter().map(|st| {
                                        let active = issue.status == st;
                                        let iid = issue.id.clone();
                                        div()
                                            .id(SharedString::from(format!(
                                                "issue-st-{}",
                                                st.as_str()
                                            )))
                                            .px_2p5()
                                            .py_1()
                                            .rounded_md()
                                            .cursor_pointer()
                                            .bg(if active {
                                                theme.primary
                                            } else {
                                                theme.background
                                            })
                                            .border_1()
                                            .border_color(if active {
                                                theme.primary
                                            } else {
                                                theme.border
                                            })
                                            .text_xs()
                                            .font_weight(if active {
                                                gpui::FontWeight::SEMIBOLD
                                            } else {
                                                gpui::FontWeight::NORMAL
                                            })
                                            .text_color(if active {
                                                theme.primary_foreground
                                            } else {
                                                theme.foreground
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.move_issue(iid.clone(), st, cx);
                                            }))
                                            .child(st.label())
                                    })),
                            ),
                    )
                    // ---- Scrollable Body: Rendered Markdown / Edit Textarea + Attachments ----
                    .child(
                        div()
                            .id("issue-detail-body")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .px_5()
                            .py_4()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .child(if is_editing {
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.muted_foreground)
                                            .child("Description (Markdown)"),
                                    )
                                    .child(Textarea::new(&self.issue_edit_desc_input))
                                    .into_any_element()
                            } else if desc_has_content {
                                let rendered_desc = if desc_expanded {
                                    issue.description.clone()
                                } else {
                                    desc_preview
                                        .clone()
                                        .unwrap_or_else(|| issue.description.clone())
                                };
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_col()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .w_full()
                                            .text_sm()
                                            .text_color(theme.foreground)
                                            .child(
                                                self.markdown_view(
                                                    preview_id,
                                                    rendered_desc,
                                                    cx,
                                                )
                                                .h_auto()
                                                .w_full()
                                                .text_sm()
                                                .text_left()
                                                .selectable(true),
                                            ),
                                    )
                                    .when(desc_is_long, |el| {
                                        el.child(
                                            div()
                                                .w_full()
                                                .flex()
                                                .items_center()
                                                .justify_start()
                                                .child(
                                                    Button::new("issue-desc-collapse-toggle")
                                                        .ghost()
                                                        .xsmall()
                                                        .icon(Icon::new(if desc_expanded {
                                                            IconName::ChevronUp
                                                        } else {
                                                            IconName::ChevronDown
                                                        }))
                                                        .label(if desc_expanded {
                                                            "Show less"
                                                        } else {
                                                            "Show more"
                                                        })
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.issue_desc_expanded =
                                                                !this.issue_desc_expanded;
                                                            cx.notify();
                                                        })),
                                                ),
                                        )
                                    })
                                    .into_any_element()
                            } else {
                                div()
                                    .w_full()
                                    .px_4()
                                    .py_5()
                                    .rounded_lg()
                                    .bg(theme.sidebar)
                                    .border_1()
                                    .border_color(theme.border)
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(theme.muted_foreground)
                                            .child("No description yet."),
                                    )
                                    .child(
                                        Button::new("add-issue-desc-btn")
                                            .ghost()
                                            .small()
                                            .icon(IconName::Plus)
                                            .label("Add description")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.start_editing_selected_issue(
                                                    true, window, cx,
                                                );
                                            })),
                                    )
                                    .into_any_element()
                            })
                            .when(!issue.image_paths.is_empty(), |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .pt_2()
                                        .border_t_1()
                                        .border_color(theme.border)
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme.muted_foreground)
                                                .child(format!(
                                                    "Attachments ({})",
                                                    issue.image_paths.len()
                                                )),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_wrap()
                                                .gap_2()
                                                .children(issue.image_paths.iter().map(|path| {
                                                    div()
                                                        .rounded_md()
                                                        .overflow_hidden()
                                                        .border_1()
                                                        .border_color(theme.border)
                                                        .bg(theme.sidebar)
                                                        .child(
                                                            img(path.clone())
                                                                .w(px(120.0))
                                                                .h(px(90.0)),
                                                        )
                                                })),
                                        ),
                                )
                            })
                            // ---- Linked Mentions Section (Chronological Audit Order) ----
                            .child({
                                let links = self.selected_issue_links.clone();
                                let now_local = Local::now();
                                let bot_count = links.iter().filter(|l| l.is_bot).count();
                                let show_bots = self.issue_show_bot_mentions;
                                let visible_links: Vec<IssueSessionLink> = links
                                    .into_iter()
                                    .filter(|l| show_bots || !l.is_bot)
                                    .collect();
                                let visible_count = visible_links.len();
                                let heading = if visible_count == 0 {
                                    "Linked Mentions".to_string()
                                } else {
                                    format!("Linked Mentions ({visible_count})")
                                };

                                div()
                                    .id("issue-linked-sessions-section")
                                    .flex()
                                    .flex_col()
                                    .gap_2p5()
                                    .pt_4()
                                    .border_t_1()
                                    .border_color(theme.border)
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(theme.muted_foreground)
                                                    .child(heading),
                                            )
                                            .when(bot_count > 0, |el| {
                                                el.child(
                                                    Button::new("issue-bot-mentions-toggle")
                                                        .ghost()
                                                        .xsmall()
                                                        .label(if show_bots {
                                                            format!("Hide bot mentions ({bot_count})")
                                                        } else {
                                                            format!("Show bot mentions ({bot_count})")
                                                        })
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.issue_show_bot_mentions =
                                                                !this.issue_show_bot_mentions;
                                                            cx.notify();
                                                        })),
                                                )
                                            }),
                                    )
                                    .when(visible_links.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(if bot_count > 0 && !show_bots {
                                                    "No session mentions (bot mentions hidden)."
                                                } else {
                                                    "No linked mentions yet."
                                                }),
                                        )
                                    })
                                    .when(!visible_links.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap_2()
                                                .children(visible_links.into_iter().map(|link| {
                                                    let sid_jump = link.session_id.clone();
                                                    let mid_jump = link.message_id.clone();
                                                    let link_id = link.id.clone();
                                                    let card_id = SharedString::from(format!(
                                                        "issue-linked-entry-{}",
                                                        link.id
                                                    ));
                                                    let title_id = SharedString::from(format!(
                                                        "issue-linked-title-{}",
                                                        link.id
                                                    ));
                                                    let ts = format_issue_datetime(
                                                        link.created_at.with_timezone(&Local),
                                                        now_local,
                                                    );
                                                    let (kind_label, kind_bg, kind_fg) =
                                                        if link.is_bot {
                                                            (
                                                                "Bot",
                                                                theme.primary.opacity(0.16),
                                                                theme.primary,
                                                            )
                                                        } else {
                                                            (
                                                                "Session",
                                                                theme.secondary,
                                                                theme.foreground,
                                                            )
                                                        };
                                                    let is_message_link = link.message_id.is_some();
                                                    let message_body = if is_message_link {
                                                        link.snippet
                                                            .as_deref()
                                                            .map(str::trim)
                                                            .filter(|s| !s.is_empty())
                                                            .map(str::to_string)
                                                    } else {
                                                        None
                                                    };
                                                    let non_msg_badge = if !is_message_link {
                                                        if link.source_kind == "send_to_bot" {
                                                            Some("Sent to bot")
                                                        } else {
                                                            Some("Linked session")
                                                        }
                                                    } else {
                                                        None
                                                    };
                                                    let is_expanded = self
                                                        .issue_link_expanded_ids
                                                        .contains(&link.id);

                                                    div()
                                                        .id(card_id)
                                                        .w_full()
                                                        .px_3()
                                                        .py_2()
                                                        .rounded_lg()
                                                        .bg(theme.sidebar)
                                                        .border_1()
                                                        .border_color(theme.border)
                                                        .flex()
                                                        .flex_col()
                                                        .gap_1p5()
                                                        .child(
                                                            div()
                                                                .flex()
                                                                .items_center()
                                                                .justify_between()
                                                                .gap_2()
                                                                .child(
                                                                    div()
                                                                        .flex()
                                                                        .items_center()
                                                                        .gap_1p5()
                                                                        .min_w_0()
                                                                        .child(
                                                                            div()
                                                                                .px_1p5()
                                                                                .py(px(1.0))
                                                                                .rounded_sm()
                                                                                .bg(kind_bg)
                                                                                .border_1()
                                                                                .border_color(
                                                                                    theme.border,
                                                                                )
                                                                                .text_xs()
                                                                                .font_weight(
                                                                                    gpui::FontWeight::MEDIUM,
                                                                                )
                                                                                .text_color(kind_fg)
                                                                                .flex_shrink_0()
                                                                                .child(kind_label),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .id(title_id)
                                                                                .text_xs()
                                                                                .font_weight(
                                                                                    gpui::FontWeight::SEMIBOLD,
                                                                                )
                                                                                .text_color(
                                                                                    theme.link,
                                                                                )
                                                                                .cursor_pointer()
                                                                                .hover(|s| {
                                                                                    s.underline()
                                                                                })
                                                                                .truncate()
                                                                                .on_click(
                                                                                    cx.listener(
                                                                                        move |this, _, window, cx| {
                                                                                            this.jump_to_session_message(
                                                                                                sid_jump.clone(),
                                                                                                mid_jump.clone(),
                                                                                                window,
                                                                                                cx,
                                                                                            );
                                                                                        },
                                                                                    ),
                                                                                )
                                                                                .child(
                                                                                    link.session_title,
                                                                                ),
                                                                        )
                                                                        .when_some(
                                                                            non_msg_badge,
                                                                            |el, badge| {
                                                                                el.child(
                                                                                    div()
                                                                                        .px_1p5()
                                                                                        .py(px(1.0))
                                                                                        .rounded_sm()
                                                                                        .bg(theme.background)
                                                                                        .border_1()
                                                                                        .border_color(
                                                                                            theme.border,
                                                                                        )
                                                                                        .text_xs()
                                                                                        .text_color(
                                                                                            theme.muted_foreground,
                                                                                        )
                                                                                        .flex_shrink_0()
                                                                                        .child(badge),
                                                                                )
                                                                            },
                                                                        )
                                                                        .when(
                                                                            link.session_archived,
                                                                            |el| {
                                                                                el.child(
                                                                                    div()
                                                                                        .px_1p5()
                                                                                        .py(px(1.0))
                                                                                        .rounded_sm()
                                                                                        .bg(theme.background)
                                                                                        .border_1()
                                                                                        .border_color(
                                                                                            theme.border,
                                                                                        )
                                                                                        .text_xs()
                                                                                        .text_color(
                                                                                            theme.muted_foreground,
                                                                                        )
                                                                                        .flex_shrink_0()
                                                                                        .child("Archived"),
                                                                                )
                                                                            },
                                                                        ),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(
                                                                            theme.muted_foreground,
                                                                        )
                                                                        .flex_shrink_0()
                                                                        .child(ts),
                                                                ),
                                                        )
                                                        .when_some(message_body, |el, full_body| {
                                                            let toggle_id = SharedString::from(
                                                                format!(
                                                                    "issue-linked-toggle-{}",
                                                                    link_id
                                                                ),
                                                            );
                                                            let link_id_click = link_id.clone();
                                                            if !is_expanded {
                                                                let preview_line =
                                                                    build_single_line_preview(
                                                                        &full_body,
                                                                    );
                                                                el.child(
                                                                    div()
                                                                        .flex()
                                                                        .items_center()
                                                                        .justify_between()
                                                                        .gap_2()
                                                                        .min_w_0()
                                                                        .child(
                                                                            div()
                                                                                .min_w_0()
                                                                                .flex_1()
                                                                                .text_xs()
                                                                                .text_color(
                                                                                    theme.muted_foreground,
                                                                                )
                                                                                .truncate()
                                                                                .child(preview_line),
                                                                        )
                                                                        .child(
                                                                            Button::new(toggle_id)
                                                                                .ghost()
                                                                                .xsmall()
                                                                                .icon(Icon::new(
                                                                                    IconName::ChevronDown,
                                                                                ))
                                                                                .label("Show more")
                                                                                .on_click(cx.listener(
                                                                                    move |this, _, _, cx| {
                                                                                        this.issue_link_expanded_ids
                                                                                            .insert(link_id_click.clone());
                                                                                        cx.notify();
                                                                                    },
                                                                                )),
                                                                        ),
                                                                )
                                                            } else {
                                                                let md_id = SharedString::from(
                                                                    format!(
                                                                        "issue-linked-md-{}",
                                                                        link_id
                                                                    ),
                                                                );
                                                                el.child(
                                                                    div()
                                                                        .w_full()
                                                                        .pt_1p5()
                                                                        .border_t_1()
                                                                        .border_color(theme.border)
                                                                        .flex()
                                                                        .flex_col()
                                                                        .gap_1p5()
                                                                        .child(
                                                                            div()
                                                                                .w_full()
                                                                                .text_sm()
                                                                                .text_color(
                                                                                    theme.foreground,
                                                                                )
                                                                                .child(
                                                                                    self.markdown_view(
                                                                                        md_id,
                                                                                        full_body,
                                                                                        cx,
                                                                                    )
                                                                                    .h_auto()
                                                                                    .w_full()
                                                                                    .text_sm()
                                                                                    .text_left()
                                                                                    .selectable(true),
                                                                                ),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .w_full()
                                                                                .flex()
                                                                                .items_center()
                                                                                .justify_start()
                                                                                .child(
                                                                                    Button::new(
                                                                                        toggle_id,
                                                                                    )
                                                                                    .ghost()
                                                                                    .xsmall()
                                                                                    .icon(Icon::new(
                                                                                        IconName::ChevronUp,
                                                                                    ))
                                                                                    .label(
                                                                                        "Show less",
                                                                                    )
                                                                                    .on_click(
                                                                                        cx.listener(
                                                                                            move |this, _, _, cx| {
                                                                                                this.issue_link_expanded_ids
                                                                                                    .remove(&link_id_click);
                                                                                                cx.notify();
                                                                                            },
                                                                                        ),
                                                                                    ),
                                                                                ),
                                                                        ),
                                                                )
                                                            }
                                                        })
                                                })),
                                        )
                                    })
                            })
                            // ---- Comments Section ----
                            .child({
                                let comments = self.selected_issue_comments.clone();
                                let comment_count = comments.len();
                                let now_local = Local::now();
                                let comments_heading = if comment_count == 0 {
                                    "Comments".to_string()
                                } else {
                                    format!("Comments ({comment_count})")
                                };

                                div()
                                    .id("issue-comments-section")
                                    .flex()
                                    .flex_col()
                                    .gap_3()
                                    .pt_4()
                                    .border_t_1()
                                    .border_color(theme.border)
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.muted_foreground)
                                            .child(comments_heading),
                                    )
                                    .child(if comments.is_empty() {
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("No comments yet.")
                                            .into_any_element()
                                    } else {
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_2p5()
                                            .children(comments.into_iter().map(|c| {
                                                let (badge_label, badge_bg, badge_fg) =
                                                    match c.author_type.as_str() {
                                                        "bot" => (
                                                            "Bot",
                                                            theme.primary.opacity(0.16),
                                                            theme.primary,
                                                        ),
                                                        "session" => (
                                                            "Session",
                                                            theme.secondary,
                                                            theme.foreground,
                                                        ),
                                                        _ => (
                                                            "User",
                                                            theme.background,
                                                            theme.muted_foreground,
                                                        ),
                                                    };
                                                let author_link = resolve_comment_author_link(
                                                    &c.author_type,
                                                    c.author_id.as_deref(),
                                                    |sid| {
                                                        self.store
                                                            .get_session(sid)
                                                            .ok()
                                                            .flatten()
                                                            .is_some()
                                                    },
                                                    |bid| {
                                                        bid == self.jarvis_bot.id
                                                            || self
                                                                .store
                                                                .get_bot(bid)
                                                                .ok()
                                                                .flatten()
                                                                .is_some()
                                                    },
                                                );
                                                let author_name_el =
                                                    if let Some(link) = author_link {
                                                        let link_id = SharedString::from(format!(
                                                            "issue-comment-author-{}",
                                                            c.id
                                                        ));
                                                        div()
                                                            .id(link_id)
                                                            .text_xs()
                                                            .font_weight(
                                                                gpui::FontWeight::SEMIBOLD,
                                                            )
                                                            .text_color(theme.link)
                                                            .cursor_pointer()
                                                            .hover(|s| s.underline())
                                                            .truncate()
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.close_issue_overlay(
                                                                        window, cx,
                                                                    );
                                                                    this.navigate_jarvis_link(
                                                                        link.clone(),
                                                                        window,
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child(c.author_name)
                                                            .into_any_element()
                                                    } else {
                                                        let text_color =
                                                            if c.author_type == "user" {
                                                                theme.foreground
                                                            } else {
                                                                theme.muted_foreground
                                                            };
                                                        div()
                                                            .text_xs()
                                                            .font_weight(
                                                                gpui::FontWeight::SEMIBOLD,
                                                            )
                                                            .text_color(text_color)
                                                            .truncate()
                                                            .child(c.author_name)
                                                            .into_any_element()
                                                    };
                                                let ts = format_issue_datetime(
                                                    c.created_at.with_timezone(&Local),
                                                    now_local,
                                                );
                                                let comment_id = c.id.clone();
                                                let comment_preview = build_message_preview(&c.body);
                                                let comment_is_long = comment_preview.is_some();
                                                let comment_expanded = !comment_is_long
                                                    || self
                                                        .issue_comment_expanded_ids
                                                        .contains(&c.id);
                                                let rendered_comment_body = if comment_expanded {
                                                    c.body.clone()
                                                } else {
                                                    comment_preview
                                                        .unwrap_or_else(|| c.body.clone())
                                                };
                                                let md_id = SharedString::from(format!(
                                                    "issue-comment-md-{}-{}",
                                                    c.id,
                                                    if comment_expanded {
                                                        "full"
                                                    } else {
                                                        "preview"
                                                    }
                                                ));
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "issue-comment-{}",
                                                        c.id
                                                    )))
                                                    .w_full()
                                                    .px_3()
                                                    .py_2p5()
                                                    .rounded_lg()
                                                    .bg(theme.sidebar)
                                                    .border_1()
                                                    .border_color(theme.border)
                                                    .flex()
                                                    .flex_col()
                                                    .gap_1p5()
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .items_center()
                                                            .justify_between()
                                                            .gap_2()
                                                            .child(
                                                                div()
                                                                    .flex()
                                                                    .items_center()
                                                                    .gap_1p5()
                                                                    .min_w_0()
                                                                    .child(
                                                                        div()
                                                                            .px_1p5()
                                                                            .py(px(1.0))
                                                                            .rounded_sm()
                                                                            .bg(badge_bg)
                                                                            .border_1()
                                                                            .border_color(
                                                                                theme.border,
                                                                            )
                                                                            .text_xs()
                                                                            .font_weight(
                                                                                gpui::FontWeight::MEDIUM,
                                                                            )
                                                                            .text_color(badge_fg)
                                                                            .flex_shrink_0()
                                                                            .child(badge_label),
                                                                    )
                                                                    .child(author_name_el),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(
                                                                        theme.muted_foreground,
                                                                    )
                                                                    .flex_shrink_0()
                                                                    .child(ts),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .w_full()
                                                            .text_sm()
                                                            .text_color(theme.foreground)
                                                            .child(
                                                                self.markdown_view(
                                                                    md_id,
                                                                    rendered_comment_body,
                                                                    cx,
                                                                )
                                                                .h_auto()
                                                                .w_full()
                                                                .text_sm()
                                                                .text_left()
                                                                .selectable(true),
                                                            ),
                                                    )
                                                    .when(comment_is_long, |el| {
                                                        let toggle_id = SharedString::from(format!(
                                                            "issue-comment-toggle-{}",
                                                            comment_id
                                                        ));
                                                        let cid_click = comment_id.clone();
                                                        el.child(
                                                            div()
                                                                .w_full()
                                                                .flex()
                                                                .items_center()
                                                                .justify_start()
                                                                .child(
                                                                    Button::new(toggle_id)
                                                                        .ghost()
                                                                        .xsmall()
                                                                        .icon(Icon::new(
                                                                            if comment_expanded {
                                                                                IconName::ChevronUp
                                                                            } else {
                                                                                IconName::ChevronDown
                                                                            },
                                                                        ))
                                                                        .label(if comment_expanded {
                                                                            "Show less"
                                                                        } else {
                                                                            "Show more"
                                                                        })
                                                                        .on_click(cx.listener(
                                                                            move |this, _, _, cx| {
                                                                                if comment_expanded {
                                                                                    this.issue_comment_expanded_ids
                                                                                        .remove(&cid_click);
                                                                                } else {
                                                                                    this.issue_comment_expanded_ids
                                                                                        .insert(cid_click.clone());
                                                                                }
                                                                                cx.notify();
                                                                            },
                                                                        )),
                                                                ),
                                                        )
                                                    })
                                            }))
                                            .into_any_element()
                                    })
                                    .child(
                                        self.attach_issue_autocomplete_handlers(
                                            div()
                                                .relative()
                                                .flex()
                                                .flex_col()
                                                .gap_2()
                                                .pt_1(),
                                            IssueAutocompleteTarget::IssueComment,
                                            cx,
                                        )
                                        .capture_action(cx.listener(
                                            |this, action: &Enter, window, cx| {
                                                if !action.shift
                                                    && this.is_issue_autocomplete_open_for(
                                                        IssueAutocompleteTarget::IssueComment,
                                                    )
                                                {
                                                    let idx =
                                                        this.issue_autocomplete.selected_idx;
                                                    this.accept_issue_autocomplete_at(
                                                        IssueAutocompleteTarget::IssueComment,
                                                        idx,
                                                        window,
                                                        cx,
                                                    );
                                                    cx.stop_propagation();
                                                }
                                            },
                                        ))
                                        .children(self.render_issue_autocomplete_popup(
                                            IssueAutocompleteTarget::IssueComment,
                                            cx,
                                        ))
                                        .child(Textarea::new(&self.issue_comment_input))
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .justify_end()
                                                    .child(
                                                        Button::new("submit-issue-comment-btn")
                                                            .primary()
                                                            .small()
                                                            .label("Comment")
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.add_comment_to_selected_issue(
                                                                        window, cx,
                                                                    );
                                                                },
                                                            )),
                                                    ),
                                            ),
                                    )
                            }),
                    )
                    // ---- Footer: Assign Bot pills + Send to Space Bot ----
                    .child(
                        div()
                            .px_5()
                            .py_3()
                            .bg(theme.sidebar)
                            .border_t_1()
                            .border_color(theme.border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.muted_foreground)
                                            .mr_1()
                                            .child("Bot"),
                                    )
                                    .child({
                                        let none_active = issue.assigned_bot_id.is_none();
                                        let iid = issue.id.clone();
                                        div()
                                            .id("assign-bot-none")
                                            .px_2()
                                            .py_1()
                                            .rounded_md()
                                            .cursor_pointer()
                                            .bg(if none_active {
                                                theme.secondary
                                            } else {
                                                theme.background
                                            })
                                            .border_1()
                                            .border_color(if none_active {
                                                theme.primary
                                            } else {
                                                theme.border
                                            })
                                            .text_xs()
                                            .text_color(theme.foreground)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.assign_issue_bot(iid.clone(), None, cx);
                                            }))
                                            .child("Unassigned")
                                    })
                                    .children(self.bots.iter().map(|b| {
                                        let active = issue.assigned_bot_id.as_deref()
                                            == Some(b.id.as_str());
                                        let iid = issue.id.clone();
                                        let bid = b.id.clone();
                                        div()
                                            .id(SharedString::from(format!(
                                                "assign-bot-{}",
                                                b.id
                                            )))
                                            .px_2()
                                            .py_1()
                                            .rounded_md()
                                            .cursor_pointer()
                                            .bg(if active {
                                                theme.secondary
                                            } else {
                                                theme.background
                                            })
                                            .border_1()
                                            .border_color(if active {
                                                theme.primary
                                            } else {
                                                theme.border
                                            })
                                            .text_xs()
                                            .text_color(theme.foreground)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.assign_issue_bot(
                                                    iid.clone(),
                                                    Some(bid.clone()),
                                                    cx,
                                                );
                                            }))
                                            .child(format!("{} {}", b.icon, b.name))
                                    })),
                            )
                            .when(has_bot, |el| {
                                el.child(
                                    Button::new("send-issue-to-bot-btn")
                                        .primary()
                                        .small()
                                        .icon(IconName::Bot)
                                        .label("Send to Space Bot")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if this.issue_editing {
                                                this.save_selected_issue(window, cx);
                                            }
                                            this.send_issue_to_bot(iid_send.clone(), window, cx);
                                        })),
                                )
                            }),
                    ),
            )
    }

    fn render_timeline_item(
        &self,
        ix: usize,
        timeline_side_padding: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(item) = self.cached_timeline.get(ix) else {
            return div().into_any_element();
        };
        let is_first = ix == 0;
        let is_last = ix + 1 == self.cached_timeline.len();
        let latest_assistant_ix = self
            .cached_timeline
            .iter()
            .rposition(|it| matches!(it, CachedTimelineItem::AssistantText { .. }));
        let is_running = self.active_run().map(|r| r.is_running).unwrap_or(false);
        let active_session_id = self.active_session.as_ref().map(|s| s.id.clone());
        let is_bot_session_view = self.active_view == ActiveView::Bot
            || self.active_bot.is_some()
            || active_session_id.as_deref() == Some(self.jarvis_bot.session_id.as_str());
        let theme = cx.theme().clone();

        let content: AnyElement = match item {
            CachedTimelineItem::UserMessage {
                id,
                message_id,
                text,
                images,
                files,
                pending,
                created_at,
            } => {
                let pending = *pending;
                if images.is_empty() && files.is_empty() {
                    if let Some(parsed) = parse_event_notification(text) {
                        return div()
                            .w_full()
                            .px(timeline_side_padding)
                            .when(is_first, |el| el.pt_4())
                            .pb(if is_last { px(16.0) } else { px(12.0) })
                            .child(self.render_event_notification(
                                "main",
                                id,
                                message_id,
                                parsed,
                                pending,
                                active_session_id,
                                is_running,
                                cx,
                            ))
                            .into_any_element();
                    }
                }
                let has_text = !text.trim().is_empty();
                let preview = build_message_preview(text);
                let is_long = preview.is_some();
                let is_expanded = resolve_message_expanded(
                    id,
                    is_long,
                    false,
                    false,
                    &self.message_collapse_overrides,
                );
                let rendered_text = if is_expanded {
                    text.clone()
                } else {
                    preview.unwrap_or_else(|| text.clone())
                };
                let user_md_id = SharedString::from(format!(
                    "tv-user-{id}-{}",
                    if is_expanded { "full" } else { "preview" }
                ));
                let group_name = SharedString::from(format!("msg-group-{id}"));
                let sid_for_pending = active_session_id.clone();
                let mid_for_remove = message_id.clone();
                let sid_for_send = active_session_id.clone();
                let is_highlighted =
                    self.highlighted_message_id.as_deref() == Some(message_id.as_str());
                div()
                    .group(group_name.clone())
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_end()
                    .flex_shrink_0()
                    .pl(px(140.0))
                    .gap_1()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .justify_end()
                            .child(
                                div()
                                    .max_w_full()
                                    .min_w_0()
                                    .p_3()
                                    .rounded_lg()
                                    .bg(if is_highlighted {
                                        theme.primary.opacity(0.14)
                                    } else {
                                        theme.secondary
                                    })
                                    .when(is_highlighted, |el| {
                                        el.border_2().border_color(theme.primary)
                                    })
                                    .when(pending && !is_highlighted, |el| {
                                        el.border_1()
                                            .border_color(gpui::Hsla::from(rgb(0xd29922)))
                                            .opacity(0.9)
                                    })
                                    .when(pending, |el| {
                                        el.child(
                                            div()
                                                .mb_1()
                                                .flex()
                                                .items_center()
                                                .justify_end()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(gpui::Hsla::from(rgb(
                                                            0xd29922,
                                                        )))
                                                        .child("◌ Pending"),
                                                )
                                                .when(!is_running, |el| {
                                                    let sid = sid_for_send.clone();
                                                    el.child(
                                                        Button::new(SharedString::from(format!(
                                                            "send-pending-{id}"
                                                        )))
                                                        .ghost()
                                                        .xsmall()
                                                        .label("Send now")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                if let Some(ref s) = sid {
                                                                    this.dispatch_pending_messages(
                                                                        s, cx,
                                                                    );
                                                                }
                                                            },
                                                        )),
                                                    )
                                                })
                                                .child(
                                                    Button::new(SharedString::from(format!(
                                                        "rm-pending-{id}"
                                                    )))
                                                    .ghost()
                                                    .xsmall()
                                                    .icon(IconName::Close)
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            if let Some(ref s) = sid_for_pending {
                                                                this.remove_pending_message(
                                                                    s,
                                                                    &mid_for_remove,
                                                                    cx,
                                                                );
                                                            }
                                                        },
                                                    )),
                                                ),
                                        )
                                    })
                                    .when(!images.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .mb_2()
                                                .flex()
                                                .flex_wrap()
                                                .justify_end()
                                                .gap_2()
                                                .children(images.iter().map(|im| {
                                                    let label = im
                                                        .filename
                                                        .clone()
                                                        .unwrap_or_else(|| "image".into());
                                                    if let Some(ref path) = im.source_path {
                                                        let preview_path = path.clone();
                                                        let preview_label = label.clone();
                                                        div()
                                                            .id(SharedString::from(format!(
                                                                "msg-img-{}",
                                                                im.id
                                                            )))
                                                            .cursor_pointer()
                                                            .rounded_md()
                                                            .overflow_hidden()
                                                            .border_1()
                                                            .border_color(theme.border)
                                                            .hover(|s| {
                                                                s.border_color(theme.primary)
                                                            })
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.open_image_preview(
                                                                        preview_path.clone(),
                                                                        preview_label.clone(),
                                                                        window,
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child(
                                                                img(path.clone())
                                                                    .w(px(140.0))
                                                                    .h(px(100.0))
                                                                    .object_fit(ObjectFit::Cover),
                                                            )
                                                            .into_any_element()
                                                    } else {
                                                        div()
                                                            .px_2()
                                                            .py_1()
                                                            .rounded_sm()
                                                            .bg(theme.background)
                                                            .text_xs()
                                                            .child(format!("🖼 {label}"))
                                                            .into_any_element()
                                                    }
                                                })),
                                        )
                                    })
                                    .when(!files.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .mb_2()
                                                .flex()
                                                .flex_wrap()
                                                .justify_end()
                                                .gap_1()
                                                .children(files.iter().map(|f| {
                                                    div()
                                                        .px_2()
                                                        .py_1()
                                                        .rounded_sm()
                                                        .bg(theme.background)
                                                        .text_xs()
                                                        .text_color(theme.foreground)
                                                        .child(format!(
                                                            "📄 {} ({} B)",
                                                            f.filename, f.size_bytes
                                                        ))
                                                })),
                                        )
                                    })
                                    .when(has_text, |el| {
                                        el.child(
                                            self.markdown_view(user_md_id, rendered_text, cx)
                                                .w_full()
                                                .text_sm()
                                                .text_left()
                                                .selectable(true),
                                        )
                                    })
                                    .when(is_long, |el| {
                                        el.child(self.render_message_collapse_toggle(
                                            SharedString::from(format!("toggle-user-{id}")),
                                            id.clone(),
                                            is_expanded,
                                            cx,
                                        ))
                                    }),
                            ),
                    )
                    .child(self.render_message_copy_bar(
                        id,
                        (!is_bot_session_view && !pending).then(|| message_id.clone()),
                        group_name.clone(),
                        text,
                        Some(*created_at),
                        true,
                        cx,
                    ))
                    .into_any_element()
            }

            CachedTimelineItem::ActivityGroup {
                id,
                entries,
                in_progress,
                live_status,
            } => self
                .render_activity_group(
                    id.clone(),
                    entries,
                    *in_progress,
                    live_status.as_deref(),
                    window,
                    cx,
                )
                .into_any_element(),

            CachedTimelineItem::AskUser {
                id,
                prompt,
                options,
                allow_multiple,
                allow_freeform,
                status,
            } => self
                .render_ask_user_item(
                    id.clone(),
                    prompt,
                    options,
                    *allow_multiple,
                    *allow_freeform,
                    status,
                    cx,
                )
                .into_any_element(),

            CachedTimelineItem::AssistantText {
                id,
                message_id,
                text,
                created_at,
            } => {
                let has_text = !text.trim().is_empty();
                let is_streaming = message_id.is_none();
                let is_latest_assistant = latest_assistant_ix == Some(ix);
                let preview = build_message_preview(text);
                let is_long = preview.is_some();
                let is_expanded = resolve_message_expanded(
                    id,
                    is_long,
                    is_latest_assistant,
                    is_streaming,
                    &self.message_collapse_overrides,
                );
                let rendered_text = if is_expanded {
                    text.clone()
                } else {
                    preview.unwrap_or_else(|| text.clone())
                };
                let asst_md_id = SharedString::from(format!(
                    "tv-asst-{id}-{}",
                    if is_expanded { "full" } else { "preview" }
                ));
                let group_name = SharedString::from(format!("msg-group-{id}"));
                let is_highlighted = message_id.is_some()
                    && self.highlighted_message_id.as_deref() == message_id.as_deref();
                div()
                    .group(group_name.clone())
                    .w_full()
                    .flex_shrink_0()
                    .px_1()
                    .when(is_highlighted, |el| {
                        el.rounded_lg()
                            .px_3()
                            .py_2()
                            .bg(theme.primary.opacity(0.08))
                            .border_2()
                            .border_color(theme.primary)
                    })
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        self.markdown_view(asst_md_id, rendered_text, cx)
                            .w_full()
                            .text_sm()
                            .text_left()
                            .selectable(true)
                            .stream_fade(is_streaming),
                    )
                    .when(is_long, |el| {
                        el.child(self.render_message_collapse_toggle(
                            SharedString::from(format!("toggle-asst-{id}")),
                            id.clone(),
                            is_expanded,
                            cx,
                        ))
                    })
                    .when(has_text || message_id.is_some() || created_at.is_some(), |el| {
                        el.child(self.render_message_copy_bar(
                            id,
                            if is_bot_session_view {
                                None
                            } else {
                                message_id.clone()
                            },
                            group_name.clone(),
                            text,
                            *created_at,
                            false,
                            cx,
                        ))
                    })
                    .into_any_element()
            }

            CachedTimelineItem::Notice { id, text, is_error } => div()
                .w_full()
                .flex_shrink_0()
                .px_3()
                .py_2()
                .rounded_md()
                .bg(theme.secondary)
                .border_1()
                .border_color(if *is_error {
                    gpui::Hsla::from(rgb(0xf85149))
                } else {
                    theme.border
                })
                .text_xs()
                .text_color(if *is_error {
                    gpui::Hsla::from(rgb(0xf85149))
                } else {
                    theme.muted_foreground
                })
                .child(
                    self.markdown_view(
                        SharedString::from(format!("tv-{id}")),
                        text.clone(),
                        cx,
                    )
                    .h_auto()
                    .w_full()
                    .selectable(true),
                )
                .into_any_element(),
        };

        let item_pb = if is_last {
            px(16.0)
        } else {
            match item {
                CachedTimelineItem::AssistantText { .. } => px(2.0),
                CachedTimelineItem::ActivityGroup { .. } | CachedTimelineItem::AskUser { .. } => {
                    px(6.0)
                }
                CachedTimelineItem::UserMessage { .. } | CachedTimelineItem::Notice { .. } => {
                    px(12.0)
                }
            }
        };

        div()
            .w_full()
            .px(timeline_side_padding)
            .when(is_first, |el| el.pt_4())
            .pb(item_pb)
            .child(content)
            .into_any_element()
    }

    fn render_session_usage_pill(
        &self,
        provider_id: String,
        model_id: String,
        u: SessionUsageSummary,
        btn_id: &'static str,
        dropdown_id: &'static str,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let usage_dropdown_open = self.usage_dropdown_open;
        let ctx_pct_label = u.context_pct_label();
        let ctx_color = match u.context_ratio() {
            Some(r) if r >= 0.90 => gpui::Hsla::from(rgb(0xf85149)),
            Some(r) if r >= 0.70 => gpui::Hsla::from(rgb(0xd29922)),
            _ => theme.muted_foreground,
        };
        let bar_color = match u.context_ratio() {
            Some(r) if r >= 0.90 => gpui::Hsla::from(rgb(0xf85149)),
            Some(r) if r >= 0.70 => gpui::Hsla::from(rgb(0xd29922)),
            _ => gpui::Hsla::from(rgb(0x3fb950)),
        };
        let btn_label = match (ctx_pct_label.as_deref(), u.estimated_cost_usd) {
            (Some(pct), Some(cost)) if u.has_usage() => {
                format!("Ctx {pct} · {}", format_usd(cost))
            }
            (Some(pct), _) => format!("Ctx {pct}"),
            (None, Some(cost)) => format_usd(cost),
            (None, None) if u.has_usage() => {
                format!(
                    "{} tok",
                    format_token_count(u.total_input_tokens + u.total_output_tokens)
                )
            }
            (None, None) => "Usage".to_string(),
        };
        let ctx_detail = match u.context_window {
            Some(win) if u.has_usage() => {
                let pct = ctx_pct_label.as_deref().unwrap_or("0%");
                format!(
                    "{} / {} ({pct})",
                    format_token_count(u.context_used),
                    format_token_count(win)
                )
            }
            Some(win) => format!("0 / {} (0%)", format_token_count(win)),
            None => format_token_count(u.context_used),
        };
        let bar_width_pct = u
            .context_ratio()
            .map(|r| (r.clamp(0.0, 1.0) * 100.0) as f32)
            .unwrap_or(0.0);
        let cache_read_str = match u.cache_hit_pct() {
            Some(pct) => format!(
                "{} ({pct}%)",
                format_token_count(u.total_cache_read_tokens)
            ),
            None => format_token_count(u.total_cache_read_tokens),
        };
        let uncached_input = u.total_input_tokens.saturating_sub(
            u.total_cache_read_tokens
                .saturating_add(u.total_cache_write_tokens),
        );

        div()
            .relative()
            .flex_shrink_0()
            .when(usage_dropdown_open, |el| {
                el.on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.usage_dropdown_open = false;
                    cx.notify();
                }))
            })
            .child(
                div()
                    .id(btn_id)
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(theme.secondary)
                    .hover(|s| s.bg(theme.secondary_hover))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_xs()
                    .text_color(ctx_color)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.usage_dropdown_open = !this.usage_dropdown_open;
                        cx.notify();
                    }))
                    .child(btn_label)
                    .child(
                        Icon::new(if usage_dropdown_open {
                            IconName::ChevronUp
                        } else {
                            IconName::ChevronDown
                        })
                        .xsmall(),
                    ),
            )
            .when(usage_dropdown_open, |el| {
                el.child(
                    gpui::deferred(
                        div()
                            .id(dropdown_id)
                            .absolute()
                            .top(px(30.0))
                            .right_0()
                            .w(px(280.0))
                            .p_3()
                            .rounded_md()
                            .bg(theme.background)
                            .border_1()
                            .border_color(theme.border)
                            .shadow_lg()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            // Header: model & provider
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .truncate()
                                            .child(model_id),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(provider_id),
                                    ),
                            )
                            // Context window section + progress bar
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .text_xs()
                                            .child(
                                                div()
                                                    .text_color(theme.muted_foreground)
                                                    .child("Context"),
                                            )
                                            .child(div().text_color(ctx_color).child(ctx_detail)),
                                    )
                                    .when(u.context_window.is_some(), |el| {
                                        el.child(
                                            div()
                                                .w_full()
                                                .h(px(4.0))
                                                .rounded_full()
                                                .bg(theme.secondary)
                                                .overflow_hidden()
                                                .child(
                                                    div()
                                                        .h_full()
                                                        .w(gpui::relative(bar_width_pct / 100.0))
                                                        .bg(bar_color),
                                                ),
                                        )
                                    }),
                            )
                            // Divider
                            .child(div().w_full().h(px(1.0)).bg(theme.border))
                            // Token rows
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .text_xs()
                                    .child(
                                        div()
                                            .flex()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_color(theme.muted_foreground)
                                                    .child("Input tokens"),
                                            )
                                            .child(
                                                div()
                                                    .text_color(theme.foreground)
                                                    .child(format_token_count(u.total_input_tokens)),
                                            ),
                                    )
                                    .when(u.total_cache_read_tokens > 0, |el| {
                                        el.child(
                                            div()
                                                .flex()
                                                .justify_between()
                                                .child(
                                                    div()
                                                        .text_color(theme.muted_foreground)
                                                        .child("  Cached read"),
                                                )
                                                .child(
                                                    div()
                                                        .text_color(gpui::Hsla::from(rgb(0x3fb950)))
                                                        .child(cache_read_str),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .justify_between()
                                                .child(
                                                    div()
                                                        .text_color(theme.muted_foreground)
                                                        .child("  Uncached"),
                                                )
                                                .child(
                                                    div()
                                                        .text_color(theme.muted_foreground)
                                                        .child(format_token_count(uncached_input)),
                                                ),
                                        )
                                    })
                                    .when(u.total_cache_write_tokens > 0, |el| {
                                        el.child(
                                            div()
                                                .flex()
                                                .justify_between()
                                                .child(
                                                    div()
                                                        .text_color(theme.muted_foreground)
                                                        .child("  Cached write"),
                                                )
                                                .child(
                                                    div()
                                                        .text_color(theme.muted_foreground)
                                                        .child(format_token_count(
                                                            u.total_cache_write_tokens,
                                                        )),
                                                ),
                                        )
                                    })
                                    .child(
                                        div()
                                            .flex()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_color(theme.muted_foreground)
                                                    .child("Output tokens"),
                                            )
                                            .child(
                                                div()
                                                    .text_color(theme.foreground)
                                                    .child(format_token_count(
                                                        u.total_output_tokens,
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_color(theme.muted_foreground)
                                                    .child("Turns"),
                                            )
                                            .child(
                                                div()
                                                    .text_color(theme.muted_foreground)
                                                    .child(u.turns_with_usage.to_string()),
                                            ),
                                    ),
                            )
                            // Estimated cost section
                            .when_some(u.estimated_cost_usd, |el, cost| {
                                el.child(div().w_full().h(px(1.0)).bg(theme.border))
                                    .child(
                                        div()
                                            .flex()
                                            .justify_between()
                                            .text_xs()
                                            .child(
                                                div()
                                                    .text_color(theme.muted_foreground)
                                                    .child("Estimated cost"),
                                            )
                                            .child(
                                                div()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(theme.foreground)
                                                    .child(format_usd(cost)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("Estimate from list rates"),
                                    )
                            }),
                    )
                    .with_priority(1),
                )
            })
    }

    fn render_chat_view(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_running = self.active_run().map(|r| r.is_running).unwrap_or(false);
        let timeline_is_empty = self.cached_timeline.is_empty();

        let is_archived_session = self
            .active_session
            .as_ref()
            .and_then(|s| s.archived_at)
            .is_some();
        let header_title = self
            .active_session
            .as_ref()
            .map(|s| s.title.clone())
            .unwrap_or_else(|| "No Active Session".to_string());
        let header_meta = self
            .active_session
            .as_ref()
            .map(|s| s.working_dir.display().to_string())
            .unwrap_or_else(|| "Select a project with + to create a session in this space".to_string());

        let active_supports_thinking = self
            .active_session
            .as_ref()
            .map(|s| model_supports_thinking(&s.provider_id, &s.model_id))
            .unwrap_or(false);

        let session_usage = self.active_session.as_ref().map(|s| {
            let context_window = self.providers.get(&s.provider_id).ok().and_then(|p| {
                let models = p.models();
                models
                    .iter()
                    .find(|m| m.id == s.model_id)
                    .or_else(|| models.first())
                    .and_then(|m| m.context_window)
            });
            (
                s.provider_id.clone(),
                s.model_id.clone(),
                summarize_session_usage(&self.messages, &s.provider_id, &s.model_id, context_window),
            )
        });

        let theme = cx.theme().clone();
        let subagent_reserved = if self.active_subagent_session.is_some() {
            px(self.subagent_panel_width + 4.0)
        } else {
            px(0.0)
        };
        let timeline_width = window.viewport_size().width - px(260.0) - subagent_reserved;
        let timeline_side_padding = ((timeline_width - px(760.0)) / 2.0).max(px(24.0));

        div()
            .flex_1()
            .h_full()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .when(self.active_view != ActiveView::Bot, |el| {
                el.child(
                // Minimal Chat Top Bar
                div()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .group("session-title-bar")
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_sm()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child(header_title),
                                    )
                                    .when(is_archived_session, |el| {
                                        el.child(
                                            div()
                                                .flex_shrink_0()
                                                .px_1p5()
                                                .py(px(1.0))
                                                .rounded_sm()
                                                .bg(theme.secondary)
                                                .border_1()
                                                .border_color(theme.border)
                                                .text_xs()
                                                .text_color(rgb(0xd29922))
                                                .child("Archived"),
                                        )
                                    })
                                    .when(self.active_session.is_some(), |el| {
                                        el.child(
                                            div()
                                                .opacity(if self.copied_session_id {
                                                    1.0
                                                } else {
                                                    0.0
                                                })
                                                .group_hover("session-title-bar", |s| {
                                                    s.opacity(1.0)
                                                })
                                                .child(
                                                    Button::new("copy-session-id-btn")
                                                        .ghost()
                                                        .xsmall()
                                                        .icon(if self.copied_session_id {
                                                            Icon::new(IconName::Check)
                                                                .text_color(rgb(0x3fb950))
                                                        } else {
                                                            Icon::new(IconName::Copy)
                                                        })
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.copy_active_session_id(cx);
                                                        })),
                                                ),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(header_meta),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .flex_shrink_0()
                            .when_some(session_usage, |el, (provider_id, model_id, u)| {
                                el.child(self.render_session_usage_pill(
                                    provider_id,
                                    model_id,
                                    u,
                                    "session-usage-btn",
                                    "session-usage-dropdown",
                                    cx,
                                ))
                            })
                            .child(
                                div()
                                    .px_2()
                                    .py_1()
                                    .rounded_sm()
                                    .bg(theme.secondary)
                                    .text_xs()
                                    .text_color(if is_running {
                                        gpui::Hsla::from(rgb(0xd29922))
                                    } else {
                                        gpui::Hsla::from(rgb(0x3fb950))
                                    })
                                    .child(if is_running { "Running…" } else { "Ready" }),
                            ),
                    ),
                )
            })
            .child(
                // Scrollable Chat Timeline (virtualized via gpui::list)
                {
                    let view = cx.entity().clone();
                    let list_state = self.chat_list_state.clone();
                    div()
                        .id("chat-timeline")
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .flex()
                        .flex_col()
                        .when(self.active_session.is_none(), |el| {
                            el.px(timeline_side_padding).py_4().child(
                                div()
                                    .p_4()
                                    .rounded_md()
                                    .bg(theme.secondary)
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(theme.foreground)
                                            .child("No session in this space yet."),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("Add a local project folder (folder icon) and click + to create a new session in this space."),
                                    ),
                            )
                        })
                        .when(self.active_session.is_some() && timeline_is_empty, |el| {
                            let space_name = self
                                .active_space()
                                .map(|s| s.name.clone())
                                .unwrap_or_else(|| "Default".to_string());
                            el.px(timeline_side_padding).py_6().child(
                                div()
                                    .p_5()
                                    .rounded_lg()
                                    .bg(theme.secondary.opacity(0.35))
                                    .border_1()
                                    .border_color(theme.border.opacity(0.5))
                                    .flex()
                                    .flex_col()
                                    .gap_4()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(theme.muted_foreground)
                                                    .child("Session Settings"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground.opacity(0.75))
                                                    .child(format!(
                                                        "Space: {space_name} · Optional · Pre-filled from space defaults"
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground.opacity(0.8))
                                                    .child("Project Folder"),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        div().flex_1().child(
                                                            Select::new(
                                                                &self.session_project_select,
                                                            )
                                                            .small()
                                                            .menu_width(px(360.0)),
                                                        ),
                                                    )
                                                    .child(
                                                        Button::new("session-add-project-btn")
                                                            .ghost()
                                                            .small()
                                                            .icon(IconName::FolderOpen)
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.pick_new_project(
                                                                        window, cx,
                                                                    );
                                                                },
                                                            )),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_end()
                                            .gap_3()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .flex()
                                                    .flex_col()
                                                    .gap_1()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(
                                                                theme.muted_foreground.opacity(0.8),
                                                            )
                                                            .child("Model"),
                                                    )
                                                    .child(
                                                        Select::new(&self.session_model_select)
                                                            .small()
                                                            .menu_width(px(380.0)),
                                                    ),
                                            )
                                            .when(active_supports_thinking, |el| {
                                                el.child(
                                                    div()
                                                        .w(px(180.0))
                                                        .flex()
                                                        .flex_col()
                                                        .gap_1()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(
                                                                    theme
                                                                        .muted_foreground
                                                                        .opacity(0.8),
                                                                )
                                                                .child("Thinking Level"),
                                                        )
                                                        .child(
                                                            Select::new(
                                                                &self.session_thinking_select,
                                                            )
                                                            .small()
                                                            .menu_width(px(200.0)),
                                                        ),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .pt_2()
                                            .border_t_1()
                                            .border_color(theme.border.opacity(0.4))
                                            .text_xs()
                                            .text_color(theme.muted_foreground.opacity(0.75))
                                            .child(
                                                "Start typing below to begin — press Enter to send, Shift+Enter for newline, or ⌘V to paste an image.",
                                            ),
                                    ),
                            )
                        })
                        .when(self.active_session.is_some() && !timeline_is_empty, |el| {
                            el.child(
                                list(list_state, move |ix, window, cx| {
                                    view.update(cx, |this, cx| {
                                        this.render_timeline_item(
                                            ix,
                                            timeline_side_padding,
                                            window,
                                            cx,
                                        )
                                    })
                                })
                                .flex_1()
                                .w_full()
                                .min_h_0(),
                            )
                        })
                },
            )
            .when_some(
                self.active_session.as_ref().and_then(|s| {
                    self.session_runs
                        .get(&s.id)
                        .and_then(|r| r.pending_approval.clone())
                }),
                |el, req| {
                    let sid_allow = req.session_id.clone();
                    let sid_session = req.session_id.clone();
                    let sid_deny = req.session_id.clone();
                    let args_preview = if req.tool_name == "bash" {
                        req.arguments
                            .get("command")
                            .and_then(|v| v.as_str())
                            .map(|c| format!("$ {c}"))
                            .unwrap_or_else(|| req.arguments.to_string())
                    } else {
                        serde_json::to_string_pretty(&req.arguments)
                            .unwrap_or_else(|_| req.arguments.to_string())
                    };
                    let args_preview = if args_preview.chars().count() > 260 {
                        let mut s: String = args_preview.chars().take(260).collect();
                        s.push('…');
                        s
                    } else {
                        args_preview
                    };
                    let source_badge = match req.source {
                        PolicyDecisionSource::Rule => "Policy check",
                        PolicyDecisionSource::Classifier => "Safety classifier",
                        PolicyDecisionSource::CircuitBreaker => "Circuit breaker",
                        PolicyDecisionSource::User => "Approval",
                    };

                    el.child(
                        div()
                            .px(timeline_side_padding)
                            .pt_2()
                            .child(
                                div()
                                    .p_3()
                                    .rounded_lg()
                                    .bg(theme.secondary)
                                    .border_1()
                                    .border_color(rgb(0xd29922))
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(theme.foreground)
                                                    .child(format!(
                                                        "Approval required for `{}`",
                                                        req.tool_name
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(0xd29922))
                                                    .child(source_badge),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(req.reason.clone()),
                                    )
                                    .child(
                                        div()
                                            .px_2()
                                            .py_1()
                                            .rounded_sm()
                                            .bg(theme.background)
                                            .border_1()
                                            .border_color(theme.border)
                                            .text_xs()
                                            .text_color(theme.foreground)
                                            .child(args_preview),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                Button::new("approval-allow-once")
                                                    .primary()
                                                    .xsmall()
                                                    .label("Allow")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.submit_approval(
                                                                &sid_allow,
                                                                ApprovalDecision::AllowOnce,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new("approval-allow-session")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Allow for Session")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.submit_approval(
                                                                &sid_session,
                                                                ApprovalDecision::AllowForSession,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new("approval-deny")
                                                    .danger()
                                                    .xsmall()
                                                    .label("Deny")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.submit_approval(
                                                                &sid_deny,
                                                                ApprovalDecision::Deny(
                                                                    "User denied tool execution"
                                                                        .to_string(),
                                                                ),
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            ),
                                    ),
                            ),
                    )
                },
            )
            .child(
                // Unified 3-line Composer Box with integrated icon toolbar at the bottom
                div()
                    .px(timeline_side_padding)
                    .pt_2()
                    .pb_4()
                    .child(
                        div()
                            .relative()
                            .rounded_lg()
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .flex_col()
                            .children(self.render_issue_autocomplete_popup(
                                IssueAutocompleteTarget::MainComposer,
                                cx,
                            ))
                            .when(!self.pending_attachments.is_empty(), |el| {
                                el.child(
                                    div()
                                        .px_3()
                                        .pt_2()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_2()
                                        .children(self.pending_attachments.iter().map(|att| {
                                            let att_id = att.id().to_string();
                                            match att {
                                                PendingAttachment::Image(im) => {
                                                    let label = im
                                                        .filename
                                                        .clone()
                                                        .unwrap_or_else(|| "image".into());
                                                    if let Some(path) = &im.source_path {
                                                        let p_show = path.clone();
                                                        let p_click = path.clone();
                                                        let l_click = label.clone();
                                                        div()
                                                            .id(SharedString::from(format!(
                                                                "comp-img-{att_id}"
                                                            )))
                                                            .relative()
                                                            .w(px(64.0))
                                                            .h(px(64.0))
                                                            .rounded_md()
                                                            .overflow_hidden()
                                                            .border_1()
                                                            .border_color(theme.border)
                                                            .hover(|s| s.border_color(theme.primary))
                                                            .cursor_pointer()
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.open_image_preview(
                                                                        p_click.clone(),
                                                                        l_click.clone(),
                                                                        window,
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child(
                                                                img(p_show)
                                                                    .w(px(64.0))
                                                                    .h(px(64.0))
                                                                    .object_fit(ObjectFit::Cover),
                                                            )
                                                            .child(
                                                                div()
                                                                    .id(SharedString::from(format!(
                                                                        "rm-att-{att_id}"
                                                                    )))
                                                                    .absolute()
                                                                    .top_1()
                                                                    .right_1()
                                                                    .w(px(18.0))
                                                                    .h(px(18.0))
                                                                    .rounded_full()
                                                                    .bg(rgba(0x000000aa))
                                                                    .flex()
                                                                    .items_center()
                                                                    .justify_center()
                                                                    .cursor_pointer()
                                                                    .text_color(rgb(0xffffff))
                                                                    .hover(|s| {
                                                                        s.bg(rgb(0xf85149))
                                                                    })
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            cx.stop_propagation();
                                                                            this.remove_attachment(
                                                                                &att_id, cx,
                                                                            );
                                                                        },
                                                                    ))
                                                                    .child(
                                                                        Icon::new(IconName::Close)
                                                                            .xsmall(),
                                                                    ),
                                                            )
                                                            .into_any_element()
                                                    } else {
                                                        div()
                                                            .px_2()
                                                            .py_1()
                                                            .rounded_sm()
                                                            .bg(theme.secondary)
                                                            .border_1()
                                                            .border_color(theme.border)
                                                            .flex()
                                                            .items_center()
                                                            .gap_2()
                                                            .text_xs()
                                                            .text_color(theme.foreground)
                                                            .child(att.label())
                                                            .child(
                                                                div()
                                                                    .id(SharedString::from(format!(
                                                                        "rm-att-{att_id}"
                                                                    )))
                                                                    .cursor_pointer()
                                                                    .text_color(
                                                                        theme.muted_foreground,
                                                                    )
                                                                    .hover(|s| {
                                                                        s.text_color(rgb(0xf85149))
                                                                    })
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            this.remove_attachment(
                                                                                &att_id, cx,
                                                                            );
                                                                        },
                                                                    ))
                                                                    .child(
                                                                        Icon::new(IconName::Close)
                                                                            .xsmall(),
                                                                    ),
                                                            )
                                                            .into_any_element()
                                                    }
                                                }
                                                PendingAttachment::File(_) => div()
                                                    .px_2()
                                                    .py_1()
                                                    .rounded_sm()
                                                    .bg(theme.secondary)
                                                    .border_1()
                                                    .border_color(theme.border)
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .text_xs()
                                                    .text_color(theme.foreground)
                                                    .child(att.label())
                                                    .child(
                                                        div()
                                                            .id(SharedString::from(format!(
                                                                "rm-att-{att_id}"
                                                            )))
                                                            .cursor_pointer()
                                                            .text_color(theme.muted_foreground)
                                                            .hover(|s| s.text_color(rgb(0xf85149)))
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.remove_attachment(
                                                                        &att_id, cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child(
                                                                Icon::new(IconName::Close).xsmall(),
                                                            ),
                                                    )
                                                    .into_any_element(),
                                            }
                                        })),
                                )
                            })
                            .child(
                                // 3-line borderless Input
                                self.attach_issue_autocomplete_handlers(
                                    div().px_2().pt_2(),
                                    IssueAutocompleteTarget::MainComposer,
                                    cx,
                                )
                                // Intercept Cmd+V / Ctrl+V Paste action BEFORE InputState::paste
                                // so clipboard images attach directly without needing Shift.
                                .capture_action(cx.listener(|this, _: &Paste, _, cx| {
                                    if this.try_paste_image_from_clipboard(cx) {
                                        cx.stop_propagation();
                                    }
                                }))
                                // Intercept plain Enter (or Cmd/Ctrl+Enter) to send immediately;
                                // let Shift+Enter propagate to Textarea so it inserts a newline.
                                .capture_action(cx.listener(
                                    |this, action: &Enter, window, cx| {
                                        if !action.shift {
                                            if this.is_issue_autocomplete_open_for(
                                                IssueAutocompleteTarget::MainComposer,
                                            ) {
                                                let idx = this.issue_autocomplete.selected_idx;
                                                this.accept_issue_autocomplete_at(
                                                    IssueAutocompleteTarget::MainComposer,
                                                    idx,
                                                    window,
                                                    cx,
                                                );
                                                cx.stop_propagation();
                                                return;
                                            }
                                            this.send_message(window, cx);
                                            cx.stop_propagation();
                                        }
                                    },
                                ))
                                .child(Textarea::new(&self.composer_input).appearance(false)),
                            )
                            .child(
                                // Integrated bottom control toolbar inside the composer box
                                div()
                                    .px_2()
                                    .pb_2()
                                    .pt_1()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        // Left controls: Attach icon + Permission Mode selector
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                Button::new("attach-btn")
                                                    .ghost()
                                                    .small()
                                                    .icon(IconName::Plus)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.pick_attachments(cx);
                                                    })),
                                            )
                                            .child(
                                                div().w(px(130.0)).child(
                                                    Select::new(&self.permission_mode_select)
                                                        .appearance(false)
                                                        .xsmall()
                                                        .menu_width(px(155.0)),
                                                ),
                                            ),
                                    )
                                    .child(
                                        // Right controls: Model Select + Thinking Select + Send/Queue + Stop when running
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                div().w(px(210.0)).child(
                                                    Select::new(&self.model_select)
                                                        .appearance(false)
                                                        .xsmall()
                                                        .menu_width(px(280.0)),
                                                ),
                                            )
                                            .when(active_supports_thinking, |el| {
                                                el.child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap_1()
                                                        .child(
                                                            brain_icon()
                                                                .xsmall()
                                                                .text_color(theme.muted_foreground),
                                                        )
                                                        .child(
                                                            div().w(px(135.0)).child(
                                                                Select::new(&self.thinking_select)
                                                                    .appearance(false)
                                                                    .xsmall()
                                                                    .menu_width(px(150.0)),
                                                            ),
                                                        ),
                                                )
                                            })
                                            .child(
                                                Button::new("send-btn")
                                                    .ghost()
                                                    .small()
                                                    .icon(IconName::ArrowUp)
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            this.send_message(window, cx);
                                                        },
                                                    )),
                                            )
                                            .when(is_running, |el| {
                                                el.child(
                                                    Button::new("interrupt-btn")
                                                        .ghost()
                                                        .small()
                                                        .icon(
                                                            Icon::new(IconName::CircleX)
                                                                .text_color(rgb(0xf85149)),
                                                        )
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.interrupt_session(cx);
                                                        })),
                                                )
                                            }),
                                    ),
                            ),
                    ),
            )
    }

    fn render_subagent_panel(
        &self,
        sub_meta: &SessionMeta,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let sub_run = self.session_runs.get(&sub_meta.id);
        let is_running = sub_run.map(|r| r.is_running).unwrap_or(false);
        let live_thinking = sub_run.map(|r| r.live_thinking.as_str()).unwrap_or("");
        let live_text = sub_run.map(|r| r.live_text.as_str()).unwrap_or("");
        let live_running_tool = sub_run.and_then(|r| r.live_running_tool.as_ref());
        let empty_notices: &[(String, bool)] = &[];
        let notices = sub_run
            .map(|r| r.notices.as_slice())
            .unwrap_or(empty_notices);

        let timeline = build_timeline(
            &self.subagent_messages,
            live_thinking,
            live_text,
            live_running_tool,
            None,
            notices,
            &[],
        );
        let latest_assistant_ix = timeline
            .iter()
            .rposition(|it| matches!(it, TimelineItem::AssistantText { .. }));

        let (status_label, status_color) = if is_running {
            ("Running", rgb(0xd29922))
        } else if notices.iter().any(|(_, is_err)| *is_err) {
            ("Error", rgb(0xf85149))
        } else {
            ("Done", rgb(0x3fb950))
        };

        div()
            .id("subagent-panel")
            .w(px(self.subagent_panel_width))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .overflow_hidden()
            .bg(theme.background)
            .border_l_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .child(
                // Read-only Subagent Header
                div()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(IconName::Bot)
                                            .xsmall()
                                            .text_color(theme.muted_foreground),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .text_sm()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child(sub_meta.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm()
                                            .bg(theme.secondary)
                                            .text_xs()
                                            .text_color(status_color)
                                            .child(status_label),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .overflow_hidden()
                                    .child(format!(
                                        "Subagent (read-only) · {} · {}",
                                        sub_meta.model_id,
                                        sub_meta.working_dir.display()
                                    )),
                            ),
                    )
                    .child(
                        Button::new("close-subagent-panel")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.close_subagent_panel(cx);
                            })),
                    ),
            )
            .child(
                // Scrollable Read-Only Timeline
                div()
                    .id("subagent-timeline-scroll")
                    .track_scroll(&self.subagent_scroll_handle)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_4()
                    .py_4()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .when(timeline.is_empty(), |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("No messages in this subagent session yet."),
                        )
                    })
                    .children(timeline.into_iter().enumerate().map(|(ix, item)| match item {
                        TimelineItem::UserMessage {
                            id,
                            message_id,
                            text,
                            images,
                            files,
                            pending,
                            created_at,
                        } => {
                            if images.is_empty() && files.is_empty() {
                                if let Some(parsed) = parse_event_notification(&text) {
                                    return self.render_event_notification(
                                        "sub",
                                        &id,
                                        &message_id,
                                        parsed,
                                        pending,
                                        None,
                                        false,
                                        cx,
                                    );
                                }
                            }
                            let override_key = format!("sub-{id}");
                            let preview = build_message_preview(&text);
                            let is_long = preview.is_some();
                            let is_expanded = resolve_message_expanded(
                                &override_key,
                                is_long,
                                false,
                                false,
                                &self.message_collapse_overrides,
                            );
                            let rendered_text = if is_expanded {
                                text.clone()
                            } else {
                                preview.unwrap_or_else(|| text.clone())
                            };
                            let group_name = SharedString::from(format!("sub-msg-group-{id}"));
                            let copy_id = format!("sub-{id}");
                            div()
                                .id(SharedString::from(format!("sub-user-{id}")))
                                .group(group_name.clone())
                                .w_full()
                                .flex()
                                .flex_col()
                                .items_end()
                                .gap_1()
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .justify_end()
                                        .child(
                                            div()
                                                .max_w_full()
                                                .min_w_0()
                                                .px_3()
                                                .py_2()
                                                .rounded_lg()
                                                .bg(theme.secondary)
                                                .border_1()
                                                .border_color(theme.border)
                                                .text_sm()
                                                .text_left()
                                                .text_color(theme.foreground)
                                                .child(
                                                    self.markdown_view(
                                                        SharedString::from(format!(
                                                            "sub-user-md-{id}-{}",
                                                            if is_expanded { "full" } else { "preview" }
                                                        )),
                                                        rendered_text,
                                                        cx,
                                                    )
                                                    .w_full()
                                                    .text_left()
                                                    .selectable(true),
                                                )
                                                .when(is_long, |el| {
                                                    el.child(self.render_message_collapse_toggle(
                                                        SharedString::from(format!(
                                                            "toggle-sub-user-{id}"
                                                        )),
                                                        override_key.clone(),
                                                        is_expanded,
                                                        cx,
                                                    ))
                                                }),
                                        ),
                                )
                                .child(self.render_message_copy_bar(
                                    &copy_id,
                                    None,
                                    group_name,
                                    &text,
                                    Some(created_at),
                                    true,
                                    cx,
                                ))
                                .into_any_element()
                        }

                        TimelineItem::ActivityGroup {
                            id,
                            entries,
                            in_progress,
                            live_status,
                        } => self
                            .render_activity_group(
                                format!("sub-{id}"),
                                &entries,
                                in_progress,
                                live_status.as_deref(),
                                window,
                                cx,
                            )
                            .into_any_element(),

                        TimelineItem::AskUser { .. } => div().into_any_element(),

                        TimelineItem::AssistantText {
                            id,
                            message_id,
                            text,
                            created_at,
                        } => {
                            let has_text = !text.trim().is_empty();
                            let is_streaming = message_id.is_none();
                            let is_latest_assistant = latest_assistant_ix == Some(ix);
                            let override_key = format!("sub-{id}");
                            let preview = build_message_preview(&text);
                            let is_long = preview.is_some();
                            let is_expanded = resolve_message_expanded(
                                &override_key,
                                is_long,
                                is_latest_assistant,
                                is_streaming,
                                &self.message_collapse_overrides,
                            );
                            let rendered_text = if is_expanded {
                                text.clone()
                            } else {
                                preview.unwrap_or_else(|| text.clone())
                            };
                            let group_name = SharedString::from(format!("sub-msg-group-{id}"));
                            let copy_id = format!("sub-{id}");
                            div()
                                .id(SharedString::from(format!("sub-asst-{id}")))
                                .group(group_name.clone())
                                .w_full()
                                .px_1()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .text_sm()
                                .text_color(theme.foreground)
                                .child(
                                    self.markdown_view(
                                        SharedString::from(format!(
                                            "sub-md-{id}-{}",
                                            if is_expanded { "full" } else { "preview" }
                                        )),
                                        rendered_text,
                                        cx,
                                    )
                                    .w_full()
                                    .text_left()
                                    .selectable(true)
                                    .stream_fade(is_streaming),
                                )
                                .when(is_long, |el| {
                                    el.child(self.render_message_collapse_toggle(
                                        SharedString::from(format!("toggle-sub-asst-{id}")),
                                        override_key.clone(),
                                        is_expanded,
                                        cx,
                                    ))
                                })
                                .when(has_text || created_at.is_some(), |el| {
                                    el.child(self.render_message_copy_bar(
                                        &copy_id,
                                        None,
                                        group_name,
                                        &text,
                                        created_at,
                                        false,
                                        cx,
                                    ))
                                })
                                .into_any_element()
                        }

                        TimelineItem::Notice { id, text, is_error } => div()
                            .id(SharedString::from(format!("sub-notice-{id}")))
                            .w_full()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(theme.secondary)
                            .border_1()
                            .border_color(if is_error {
                                rgb(0xf85149).into()
                            } else {
                                theme.border
                            })
                            .text_xs()
                            .text_color(if is_error {
                                rgb(0xf85149).into()
                            } else {
                                theme.muted_foreground
                            })
                            .child(text)
                            .into_any_element(),
                    })),
            )
    }
    fn render_title_bar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let is_fullscreen = window.is_fullscreen();
        let is_maximized = window.is_maximized()
            || window.display(cx).is_some_and(|display| {
                let win_size = window.bounds().size;
                let screen_size = display.visible_bounds().size;
                (win_size.width - screen_size.width).abs() <= px(4.0)
                    && (win_size.height - screen_size.height).abs() <= px(4.0)
            });
        let title = self
            .active_session
            .as_ref()
            .map(|s| format!("{} — {}", self.window_title, s.title))
            .unwrap_or_else(|| self.window_title.clone());

        let cc_enabled = self
            .active_space()
            .map(|s| s.computer_control_enabled)
            .unwrap_or(false);
        let cc_actively_running = cc_enabled
            && self.session_runs.values().any(|r| {
                r.live_running_tool
                    .as_ref()
                    .is_some_and(|t| t.name == "computer_control")
            });

        TitleBar::new()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(
                        img("icons/jarvis.svg")
                            .w(px(18.0))
                            .h(px(18.0))
                            .rounded(px(4.0))
                            .flex_shrink_0(),
                    )
                    .when(!cfg!(target_os = "macos"), |el| {
                        el.child(self.app_menu_bar.clone())
                    })
                    .child(
                        div()
                            .min_w_0()
                            .text_xs()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(title),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .pr_2()
                    .gap_1()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .when(cc_enabled, |el| {
                        el.child(
                            div()
                                .id("titlebar-computer-control-badge")
                                .px_2()
                                .py(px(2.0))
                                .rounded_md()
                                .bg(if cc_actively_running {
                                    theme.primary
                                } else {
                                    theme.secondary
                                })
                                .border_1()
                                .border_color(if cc_actively_running {
                                    theme.primary
                                } else {
                                    theme.border
                                })
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .gap_1()
                                .text_xs()
                                .text_color(if cc_actively_running {
                                    theme.primary_foreground
                                } else {
                                    theme.muted_foreground
                                })
                                .hover(|s| s.bg(theme.accent).text_color(theme.accent_foreground))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.active_view = ActiveView::Settings;
                                    this.settings_tab = SettingsTab::SpacesAndProjects;
                                    this.computer_control_permissions =
                                        check_computer_control_permissions();
                                    this.sync_space_select(window, cx);
                                    cx.notify();
                                }))
                                .child(if cc_actively_running {
                                    "Controlling Desktop…"
                                } else {
                                    "Computer Control"
                                }),
                        )
                    })
                    .child(
                        div()
                            .id("titlebar-quick-switcher")
                            .px_2()
                            .py(px(2.0))
                            .rounded_md()
                            .bg(theme.secondary)
                            .border_1()
                            .border_color(theme.border)
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .hover(|s| s.bg(theme.accent).text_color(theme.accent_foreground))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_floating_quick_switcher(cx);
                            }))
                            .child(Icon::new(IconName::Search).xsmall())
                            .child("Jump…")
                            .when(self.global_hotkey != GlobalHotkeyPreset::Disabled, |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(self.global_hotkey.short_badge()),
                                )
                            }),
                    )
                    .when(
                        cfg!(target_os = "macos") && (is_fullscreen || is_maximized),
                        |el| {
                            el.when(!is_fullscreen, |el| {
                                el.child(
                                    Button::new("titlebar-minimize")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::WindowMinimize)
                                        .tooltip("Minimize")
                                        .on_click(|_, window, _| {
                                            window.minimize_window();
                                        }),
                                )
                            })
                            .child(
                                Button::new("titlebar-unmaximize")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::WindowRestore)
                                    .tooltip(if is_fullscreen {
                                        "Exit Full Screen"
                                    } else {
                                        "Restore Window"
                                    })
                                    .on_click(|_, window, _| {
                                        if window.is_fullscreen() {
                                            window.toggle_fullscreen();
                                        } else {
                                            window.zoom_window();
                                        }
                                    }),
                            )
                            .child(
                                Button::new("titlebar-close")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::WindowClose)
                                    .tooltip("Close Window")
                                    .on_click(|_, window, _| {
                                        window.remove_window();
                                    }),
                            )
                        },
                    ),
            )
    }

    // ========================================================================
    // Built-in Floating Jarvis Root Bot (hidden root space)
    // ========================================================================

    fn handle_jarvis_state_change(
        &mut self,
        change: JarvisStateChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match change {
            JarvisStateChange::SettingsUpdated => {
                let s = AppSettings::load(&self.data_dir);
                if s.theme != self.theme_mode {
                    self.theme_mode = s.theme.clone();
                    let mode = if s.theme == "light" {
                        ThemeMode::Light
                    } else {
                        ThemeMode::Dark
                    };
                    Theme::change(mode, Some(window), cx);
                    let theme_ix = if s.theme == "light" { 1 } else { 0 };
                    self.theme_select.update(cx, |st, cx| {
                        st.set_selected_index(Some(IndexPath::new(theme_ix)), window, cx);
                    });
                }
                if s.thinking_level != self.thinking_level {
                    self.thinking_level = s.thinking_level;
                    self.sync_thinking_selects(window, cx);
                }
                self.archive_retention_days = s.archive_retention_days;
                self.max_subagents_per_session = s.max_subagents_per_session;
                self.archive_retention_days_input.update(cx, |inp, cx| {
                    inp.set_value(s.archive_retention_days.to_string(), window, cx);
                });
                self.max_subagents_per_session_input.update(cx, |inp, cx| {
                    inp.set_value(s.max_subagents_per_session.to_string(), window, cx);
                });

                let vcfg = self.vertex_provider.current_config();
                self.vertex_project_input.update(cx, |inp, cx| {
                    inp.set_value(vcfg.project_id.clone(), window, cx);
                });
                self.vertex_location_input.update(cx, |inp, cx| {
                    inp.set_value(vcfg.location.clone(), window, cx);
                });
                let oacfg = self.openai_provider.current_config();
                self.openai_base_url_input.update(cx, |inp, cx| {
                    inp.set_value(oacfg.base_url.clone(), window, cx);
                });
                self.openai_api_key_input.update(cx, |inp, cx| {
                    inp.set_value(oacfg.api_key.clone().unwrap_or_default(), window, cx);
                });
                let ancfg = self.anthropic_provider.current_config();
                self.anthropic_base_url_input.update(cx, |inp, cx| {
                    inp.set_value(ancfg.base_url.clone(), window, cx);
                });
                self.anthropic_api_key_input.update(cx, |inp, cx| {
                    inp.set_value(ancfg.api_key.clone().unwrap_or_default(), window, cx);
                });

                self.sync_model_select(window, cx);
                cx.notify();
            }
            JarvisStateChange::SpacesUpdated => {
                self.sync_space_select(window, cx);
                if !self.spaces.iter().any(|s| s.id == self.active_space_id) {
                    if let Some(first) = self.spaces.first().map(|s| s.id.clone()) {
                        self.switch_space(first, window, cx);
                        return;
                    }
                }
                self.sync_space_defaults_ui(window, cx);
                cx.notify();
            }
            JarvisStateChange::SwitchSpace(space_id) => {
                self.sync_space_select(window, cx);
                self.switch_space(space_id, window, cx);
            }
            JarvisStateChange::ProjectsUpdated => {
                self.sync_project_selects(window, cx);
                cx.notify();
            }
            JarvisStateChange::BotsUpdated => {
                let previously_paused = self.known_paused_bots.clone();
                self.refresh_bots();
                let all_bots = self.store.list_all_bots().unwrap_or_default();
                self.known_paused_bots = all_bots
                    .iter()
                    .filter(|b| b.paused)
                    .map(|b| b.id.clone())
                    .collect();
                for bot in all_bots {
                    if bot.paused && !previously_paused.contains(&bot.id) {
                        let _ = self.store.clear_pending_messages(&bot.session_id);
                        if let Some(run) = self.session_runs.get_mut(&bot.session_id) {
                            run.pending_messages.clear();
                            if let Some(token) = &run.cancel_token {
                                token.cancel();
                            }
                        }
                    } else if !bot.paused && previously_paused.contains(&bot.id) {
                        if let Some(msg) = enqueue_bot_resumed_event(&self.store, &bot, "admin") {
                            self.maybe_trigger_immediate_bot_inbox_wakeup(&msg.bot_id, cx);
                        }
                        self.dispatch_pending_messages(&bot.session_id, cx);
                        self.maybe_flush_bot_inbox_on_idle(&bot.session_id, cx);
                    }
                }
                self.refresh_active_bot_inbox();
                cx.notify();
            }
            JarvisStateChange::OpenBot { space_id, bot_id } => {
                if self.active_space_id != space_id {
                    self.switch_space(space_id, window, cx);
                } else {
                    self.refresh_bots();
                }
                self.select_bot(bot_id, window, cx);
            }
            JarvisStateChange::SessionsUpdated => {
                self.refresh_sessions();
                cx.notify();
            }
            JarvisStateChange::CancelSession { session_id } => {
                let cancelling_active = self
                    .active_session
                    .as_ref()
                    .map(|s| s.id == session_id)
                    .unwrap_or(false);
                if self.is_session_running(&session_id)
                    || self.session_runs.contains_key(&session_id)
                {
                    self.interrupt_session_by_id(&session_id, cx);
                } else {
                    self.agent.subagents.cancel_parent_subagents(&session_id);
                }
                self.session_runs.remove(&session_id);
                self.session_drafts.remove(&session_id);
                let _ = self.store.drain_pending_messages(&session_id);
                self.refresh_sessions();
                if cancelling_active {
                    self.active_session = None;
                    if let Some(first) = self.sessions.first().cloned() {
                        self.select_session(first.id, window, cx);
                    } else {
                        self.messages.clear();
                        self.load_active_session_draft(window, cx);
                        cx.notify();
                    }
                } else {
                    cx.notify();
                }
            }
            JarvisStateChange::OpenSession {
                space_id,
                session_id,
            } => {
                if self.active_space_id != space_id {
                    self.switch_space(space_id, window, cx);
                } else {
                    self.refresh_sessions();
                }
                self.select_session(session_id, window, cx);
            }
            JarvisStateChange::SendSessionMessage {
                space_id,
                session_id,
                prompt,
            } => {
                if self.active_space_id == space_id {
                    self.refresh_sessions();
                }
                let Ok(Some(session)) = self.store.get_session(&session_id) else {
                    return;
                };
                let title_prompt =
                    (session.title == "New Session" && !prompt.trim().is_empty()).then(|| prompt.clone());
                let content = vec![ContentBlock::Text { text: prompt }];

                let is_running = self.is_session_running(&session.id);
                let has_pending = !self
                    .session_runs
                    .get(&session.id)
                    .map(|r| r.pending_messages.is_empty())
                    .unwrap_or(true);

                if is_running || has_pending {
                    let pending_msg = Message::new(Role::User, content);
                    let _ = self
                        .store
                        .enqueue_pending_message(&session.id, &pending_msg);
                    self.session_runs
                        .entry(session.id.clone())
                        .or_default()
                        .pending_messages
                        .push(pending_msg);
                    if !is_running {
                        self.dispatch_pending_messages(&session.id, cx);
                    }
                } else {
                    self.start_turn_for_session(&session.id, content, cx);
                }

                if let Some(tp) = title_prompt {
                    self.spawn_session_title_generation(session.id.clone(), tp, cx);
                }
                cx.notify();
            }
            JarvisStateChange::IssuesUpdated => {
                self.refresh_issues();
                cx.notify();
            }
            JarvisStateChange::BotInboxUpdated { bot_id } => {
                self.maybe_trigger_immediate_bot_inbox_wakeup(&bot_id, cx);
            }
        }
    }

    fn toggle_jarvis_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.jarvis_panel_open = !self.jarvis_panel_open;
        if self.jarvis_panel_open {
            self.jarvis_messages = self
                .store
                .load_messages(&self.jarvis_bot.session_id)
                .unwrap_or_default();
            self.jarvis_scroll_handle.scroll_to_bottom();
            self.jarvis_composer_input
                .update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    fn send_jarvis_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self
            .jarvis_composer_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if text.is_empty() {
            return;
        }
        self.jarvis_composer_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.send_jarvis_prompt(text, cx);
    }

    fn send_jarvis_prompt(&mut self, text: String, cx: &mut Context<Self>) {
        self.send_jarvis_content(vec![ContentBlock::Text { text }], cx);
    }

    fn send_jarvis_content(&mut self, content: Vec<ContentBlock>, cx: &mut Context<Self>) {
        if content.is_empty() {
            return;
        }
        let Some(session) = self
            .store
            .get_session(&self.jarvis_bot.session_id)
            .ok()
            .flatten()
        else {
            return;
        };
        let is_running = self.is_session_running(&session.id);
        let has_pending = !self
            .session_runs
            .get(&session.id)
            .map(|r| r.pending_messages.is_empty())
            .unwrap_or(true);

        if is_running || has_pending {
            let queued_msg = Message::new(Role::User, content);
            let _ = self
                .store
                .enqueue_pending_message(&session.id, &queued_msg);
            let run = self.session_runs.entry(session.id.clone()).or_default();
            run.pending_messages.push(queued_msg);
            if !is_running {
                self.dispatch_pending_messages(&session.id, cx);
            } else {
                self.jarvis_scroll_handle.scroll_to_bottom();
                cx.notify();
            }
            return;
        }

        self.start_turn_for_session(&session.id, content, cx);
        self.jarvis_scroll_handle.scroll_to_bottom();
        cx.notify();
    }

    fn interrupt_jarvis_turn(&mut self, cx: &mut Context<Self>) {
        let sid = self.jarvis_bot.session_id.clone();
        if let Some(run) = self.session_runs.get_mut(&sid) {
            if let Some(tok) = run.cancel_token.take() {
                tok.cancel();
            }
            run.pending_question = None;
            run.selected_question_options.clear();
        }
        self.agent.question_broker.cancel_session(&sid);
        cx.notify();
    }

    fn compact_jarvis_bot(&mut self, cx: &mut Context<Self>) {
        let sid = self.jarvis_bot.session_id.clone();
        if let Ok(compacted) = self.store.compact_session_history(&sid, 6, None) {
            self.jarvis_messages = self.store.load_messages(&sid).unwrap_or_default();
            let run = self.session_runs.entry(sid).or_default();
            if compacted > 0 {
                run.notices.push((
                    format!("Compacted {compacted} earlier messages."),
                    false,
                ));
            } else {
                run.notices
                    .push(("History is already compact.".to_string(), false));
            }
            self.jarvis_scroll_handle.scroll_to_bottom();
            cx.notify();
        }
    }

    fn toggle_jarvis_question_option(
        &mut self,
        option_id: String,
        allow_multiple: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sid = self.jarvis_bot.session_id.clone();
        if !allow_multiple {
            if let Some(run) = self.session_runs.get_mut(&sid) {
                run.selected_question_options.clear();
                run.selected_question_options.insert(option_id);
            }
            self.submit_jarvis_question_answer(window, cx);
            return;
        }
        if let Some(run) = self.session_runs.get_mut(&sid) {
            if !run.selected_question_options.remove(&option_id) {
                run.selected_question_options.insert(option_id);
            }
        }
        cx.notify();
    }

    fn decline_jarvis_question(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sid = self.jarvis_bot.session_id.clone();
        let req = {
            let Some(run) = self.session_runs.get_mut(&sid) else {
                return;
            };
            run.selected_question_options.clear();
            run.pending_question.take()
        };
        let Some(req) = req else {
            return;
        };
        self.jarvis_question_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.agent
            .question_broker
            .submit_answer(QuestionAnswer::declined(req.id));
        cx.notify();
    }

    fn submit_jarvis_question_answer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sid = self.jarvis_bot.session_id.clone();
        let (req, selected) = {
            let Some(run) = self.session_runs.get_mut(&sid) else {
                return;
            };
            let Some(req) = run.pending_question.take() else {
                return;
            };
            let selected: Vec<String> = run.selected_question_options.drain().collect();
            (req, selected)
        };
        let freeform = self
            .jarvis_question_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        self.jarvis_question_input
            .update(cx, |s, cx| s.set_value("", window, cx));

        let answer = QuestionAnswer {
            question_id: req.id,
            selected_options: selected,
            freeform_text: if freeform.is_empty() {
                None
            } else {
                Some(freeform)
            },
            declined: false,
        };
        self.agent.question_broker.submit_answer(answer);
        cx.notify();
    }

    fn render_floating_jarvis_bot(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let sid = &self.jarvis_bot.session_id;
        let run = self.session_runs.get(sid);
        let is_running = run.map(|r| r.is_running).unwrap_or(false);
        let has_question = run.and_then(|r| r.pending_question.as_ref()).is_some();
        let live_thinking = run.map(|r| r.live_thinking.as_str()).unwrap_or("");
        let live_text = run.map(|r| r.live_text.as_str()).unwrap_or("");
        let live_running_tool = run.and_then(|r| r.live_running_tool.as_ref());
        let pending_question = run.and_then(|r| r.pending_question.clone());
        let selected_q_opts = run
            .map(|r| r.selected_question_options.clone())
            .unwrap_or_default();
        let empty_notices: &[(String, bool)] = &[];
        let notices = run.map(|r| r.notices.as_slice()).unwrap_or(empty_notices);
        let empty_pending: &[Message] = &[];
        let pending_msgs = run
            .map(|r| r.pending_messages.as_slice())
            .unwrap_or(empty_pending);

        let (status_label, status_color) = if has_question {
            ("Needs Input", rgb(0xd29922))
        } else if is_running {
            ("Working", rgb(0xd29922))
        } else {
            ("Ready", rgb(0x3fb950))
        };

        let quick_prompts: &[(&str, &str)] = &[
            ("List spaces & models", "List all my spaces, projects, and configured models."),
            ("Create a new space", "Help me create a new space with sensible defaults."),
            ("Create a bot", "Help me create a new bot in my current space."),
            ("Inspect settings", "Show my current Jarvis settings and provider configuration."),
        ];

        div()
            .id("floating-jarvis-container")
            .absolute()
            .bottom_5()
            .right_5()
            .flex()
            .flex_col()
            .items_end()
            .gap_3()
            .when(self.jarvis_panel_open, |el| {
                let timeline = build_timeline(
                    &self.jarvis_messages,
                    live_thinking,
                    live_text,
                    live_running_tool,
                    pending_question.as_ref(),
                    notices,
                    pending_msgs,
                );
                let jarvis_latest_assistant_ix = timeline
                    .iter()
                    .rposition(|it| matches!(it, TimelineItem::AssistantText { .. }));

                el.child(
                    div()
                        .id("floating-jarvis-panel")
                        .w(px(440.0))
                        .h(px(580.0))
                        .max_w(px(520.0))
                        .rounded_xl()
                        .bg(theme.background)
                        .border_1()
                        .border_color(theme.border)
                        .shadow_lg()
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        // ---- Header ----
                        .child(
                            div()
                                .px_3()
                                .py_2p5()
                                .border_b_1()
                                .border_color(theme.border)
                                .bg(theme.secondary)
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .w(px(26.0))
                                                .h(px(26.0))
                                                .rounded_full()
                                                .bg(theme.primary)
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(
                                                    Icon::empty()
                                                        .path("icons/brain.svg")
                                                        .xsmall()
                                                        .text_color(theme.primary_foreground),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .min_w_0()
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap_1p5()
                                                        .child(
                                                            div()
                                                                .text_sm()
                                                                .font_weight(
                                                                    gpui::FontWeight::SEMIBOLD,
                                                                )
                                                                .text_color(theme.foreground)
                                                                .child("Jarvis"),
                                                        )
                                                        .child(
                                                            div()
                                                                .px_1p5()
                                                                .py_0p5()
                                                                .rounded_sm()
                                                                .bg(theme.background)
                                                                .text_xs()
                                                                .text_color(status_color)
                                                                .child(status_label),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child("Built-in System Assistant"),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            div().w(px(145.0)).child(
                                                Select::new(&self.jarvis_model_select)
                                                    .xsmall()
                                                    .appearance(false),
                                            ),
                                        )
                                        .child(
                                            Button::new("jarvis-compact-btn")
                                                .ghost()
                                                .xsmall()
                                                .label("Compact")
                                                .tooltip("Compact conversation history")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.compact_jarvis_bot(cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("jarvis-close-btn")
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::Close)
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.toggle_jarvis_panel(window, cx);
                                                })),
                                        ),
                                ),
                        )
                        // ---- Scrollable Timeline ----
                        .child(
                            div()
                                .id("floating-jarvis-scroll")
                                .track_scroll(&self.jarvis_scroll_handle)
                                .flex_1()
                                .min_h_0()
                                .overflow_y_scroll()
                                .px_3()
                                .py_3()
                                .flex()
                                .flex_col()
                                .gap_3()
                                .when(timeline.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .py_4()
                                            .flex()
                                            .flex_col()
                                            .gap_3()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(theme.foreground)
                                                    .child("Hi! I'm Jarvis."),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground)
                                                    .child("I can manage your spaces, model providers, models, projects, bots, sessions, and app settings directly."),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_wrap()
                                                    .gap_1p5()
                                                    .children(quick_prompts.iter().enumerate().map(
                                                        |(idx, (label, prompt))| {
                                                            let prompt = (*prompt).to_string();
                                                            Button::new(SharedString::from(format!(
                                                                "jarvis-quick-{idx}"
                                                            )))
                                                            .outline()
                                                            .xsmall()
                                                            .label(*label)
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.send_jarvis_prompt(
                                                                        prompt.clone(),
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                        },
                                                    )),
                                            ),
                                    )
                                })
                                .children(timeline.into_iter().enumerate().map(|(ix, item)| match item {
                                    TimelineItem::UserMessage {
                                        id,
                                        message_id,
                                        text,
                                        images,
                                        files,
                                        pending,
                                        created_at,
                                    } => {
                                        if images.is_empty() && files.is_empty() {
                                            if let Some(parsed) = parse_event_notification(&text) {
                                                return self.render_event_notification(
                                                    "jarvis",
                                                    &id,
                                                    &message_id,
                                                    parsed,
                                                    pending,
                                                    None,
                                                    false,
                                                    cx,
                                                );
                                            }
                                        }
                                        let override_key = format!("jarvis-{id}");
                                        let preview = build_message_preview(&text);
                                        let is_long = preview.is_some();
                                        let is_expanded = resolve_message_expanded(
                                            &override_key,
                                            is_long,
                                            false,
                                            false,
                                            &self.message_collapse_overrides,
                                        );
                                        let rendered_text = if is_expanded {
                                            text.clone()
                                        } else {
                                            preview.unwrap_or_else(|| text.clone())
                                        };
                                        let group_name =
                                            SharedString::from(format!("jarvis-msg-group-{id}"));
                                        let copy_id = format!("jarvis-{id}");
                                        div()
                                            .id(SharedString::from(format!("jarvis-user-{id}")))
                                            .group(group_name.clone())
                                            .w_full()
                                            .flex()
                                            .flex_col()
                                            .items_end()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .w_full()
                                                    .flex()
                                                    .justify_end()
                                                    .child(
                                                        div()
                                                            .max_w(px(350.0))
                                                            .min_w_0()
                                                            .px_3()
                                                            .py_2()
                                                            .rounded_lg()
                                                            .bg(theme.secondary)
                                                            .border_1()
                                                            .border_color(theme.border)
                                                            .text_sm()
                                                            .text_color(if pending {
                                                                theme.muted_foreground
                                                            } else {
                                                                theme.foreground
                                                            })
                                                            .flex()
                                                            .flex_col()
                                                            .gap_1()
                                                            .when(pending, |el| {
                                                                el.child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(
                                                                            theme.muted_foreground,
                                                                        )
                                                                        .child("Queued"),
                                                                )
                                                            })
                                                            .child(
                                                                self.markdown_view(
                                                                    SharedString::from(format!(
                                                                        "jarvis-user-md-{id}-{}",
                                                                        if is_expanded { "full" } else { "preview" }
                                                                    )),
                                                                    rendered_text,
                                                                    cx,
                                                                )
                                                                .w_full()
                                                                .text_left()
                                                                .selectable(true),
                                                            )
                                                            .when(is_long, |el| {
                                                                el.child(
                                                                    self.render_message_collapse_toggle(
                                                                        SharedString::from(format!(
                                                                            "toggle-jarvis-user-{id}"
                                                                        )),
                                                                        override_key.clone(),
                                                                        is_expanded,
                                                                        cx,
                                                                    ),
                                                                )
                                                            }),
                                                    ),
                                            )
                                            .child(self.render_message_copy_bar(
                                                &copy_id,
                                                None,
                                                group_name,
                                                &text,
                                                Some(created_at),
                                                true,
                                                cx,
                                            ))
                                            .into_any_element()
                                    }
                                    TimelineItem::ActivityGroup {
                                        id,
                                        entries,
                                        in_progress,
                                        live_status,
                                    } => self
                                        .render_activity_group(
                                            format!("jarvis-{id}"),
                                            &entries,
                                            in_progress,
                                            live_status.as_deref(),
                                            window,
                                            cx,
                                        )
                                        .into_any_element(),
                                    TimelineItem::AssistantText {
                                        id,
                                        message_id,
                                        text,
                                        created_at,
                                    } => {
                                        let has_text = !text.trim().is_empty();
                                        let is_streaming = message_id.is_none();
                                        let is_latest_assistant =
                                            jarvis_latest_assistant_ix == Some(ix);
                                        let override_key = format!("jarvis-{id}");
                                        let preview = build_message_preview(&text);
                                        let is_long = preview.is_some();
                                        let is_expanded = resolve_message_expanded(
                                            &override_key,
                                            is_long,
                                            is_latest_assistant,
                                            is_streaming,
                                            &self.message_collapse_overrides,
                                        );
                                        let rendered_text = if is_expanded {
                                            text.clone()
                                        } else {
                                            preview.unwrap_or_else(|| text.clone())
                                        };
                                        let group_name =
                                            SharedString::from(format!("jarvis-msg-group-{id}"));
                                        let copy_id = format!("jarvis-{id}");
                                        div()
                                            .id(SharedString::from(format!("jarvis-asst-{id}")))
                                            .group(group_name.clone())
                                            .w_full()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .text_sm()
                                            .text_color(theme.foreground)
                                            .child(
                                                self.markdown_view(
                                                    SharedString::from(format!(
                                                        "jarvis-asst-md-{id}-{}",
                                                        if is_expanded { "full" } else { "preview" }
                                                    )),
                                                    rendered_text,
                                                    cx,
                                                )
                                                .w_full()
                                                .text_left()
                                                .selectable(true)
                                                .stream_fade(is_streaming),
                                            )
                                            .when(is_long, |el| {
                                                el.child(self.render_message_collapse_toggle(
                                                    SharedString::from(format!(
                                                        "toggle-jarvis-asst-{id}"
                                                    )),
                                                    override_key.clone(),
                                                    is_expanded,
                                                    cx,
                                                ))
                                            })
                                            .when(has_text || created_at.is_some(), |el| {
                                                el.child(self.render_message_copy_bar(
                                                    &copy_id,
                                                    None,
                                                    group_name,
                                                    &text,
                                                    created_at,
                                                    false,
                                                    cx,
                                                ))
                                            })
                                            .into_any_element()
                                    }
                                    TimelineItem::Notice { id, text, is_error } => div()
                                        .id(SharedString::from(format!("jarvis-notice-{id}")))
                                        .px_2p5()
                                        .py_1p5()
                                        .rounded_md()
                                        .bg(theme.secondary)
                                        .border_1()
                                        .border_color(if is_error {
                                            rgb(0xf85149).into()
                                        } else {
                                            theme.border
                                        })
                                        .text_xs()
                                        .text_color(if is_error {
                                            rgb(0xf85149).into()
                                        } else {
                                            theme.muted_foreground
                                        })
                                        .child(text)
                                        .into_any_element(),
                                    TimelineItem::AskUser {
                                        id,
                                        prompt,
                                        options,
                                        allow_multiple,
                                        allow_freeform,
                                        status,
                                    } => {
                                        let is_pending =
                                            matches!(status, AskUserStatus::Pending);
                                        let allow_multi = allow_multiple;
                                        let allow_free = allow_freeform;
                                        div()
                                            .id(SharedString::from(format!("jarvis-q-{id}")))
                                            .w_full()
                                            .min_w_0()
                                            .p_3()
                                            .rounded_lg()
                                            .bg(theme.secondary)
                                            .border_1()
                                            .border_color(theme.accent)
                                            .flex()
                                            .flex_col()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .w_full()
                                                    .min_w_0()
                                                    .text_xs()
                                                    .text_color(theme.foreground)
                                                    .child(
                                                        self.markdown_view(
                                                            SharedString::from(format!(
                                                                "jarvis-q-md-{id}"
                                                            )),
                                                            prompt,
                                                            cx,
                                                        )
                                                        .h_auto()
                                                        .w_full()
                                                        .text_left()
                                                        .selectable(true),
                                                    ),
                                            )
                                            .when(!options.is_empty(), |el| {
                                                el.child(
                                                    div()
                                                        .flex()
                                                        .flex_wrap()
                                                        .gap_1p5()
                                                        .children(options.into_iter().map(
                                                            |opt| {
                                                                let opt_id = opt.id.clone();
                                                                let is_sel = selected_q_opts
                                                                    .contains(&opt.id);
                                                                let btn = Button::new(
                                                                    SharedString::from(format!(
                                                                        "jarvis-qopt-{id}-{}",
                                                                        opt.id
                                                                    )),
                                                                )
                                                                .xsmall()
                                                                .label(opt.label);
                                                                let btn = if is_sel {
                                                                    btn.primary()
                                                                } else {
                                                                    btn.outline()
                                                                };
                                                                btn.disabled(!is_pending)
                                                                    .on_click(cx.listener(
                                                                        move |this, _, window, cx| {
                                                                            this.toggle_jarvis_question_option(
                                                                                opt_id.clone(),
                                                                                allow_multi,
                                                                                window,
                                                                                cx,
                                                                            );
                                                                        },
                                                                    ))
                                                            },
                                                        )),
                                                )
                                            })
                                            .when(is_pending && allow_free, |el| {
                                                el.child(
                                                    Input::new(&self.jarvis_question_input)
                                                        .xsmall(),
                                                )
                                            })
                                            .when(is_pending, |el| {
                                                el.child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .justify_end()
                                                        .gap_1p5()
                                                        .child(
                                                            Button::new(SharedString::from(
                                                                format!("jarvis-q-skip-{id}"),
                                                            ))
                                                            .ghost()
                                                            .xsmall()
                                                            .label("Skip")
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.decline_jarvis_question(
                                                                        window, cx,
                                                                    );
                                                                },
                                                            )),
                                                        )
                                                        .child(
                                                            Button::new(SharedString::from(
                                                                format!("jarvis-q-submit-{id}"),
                                                            ))
                                                            .primary()
                                                            .xsmall()
                                                            .label("Submit")
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.submit_jarvis_question_answer(
                                                                        window, cx,
                                                                    );
                                                                },
                                                            )),
                                                        ),
                                                )
                                            })
                                            .into_any_element()
                                    }
                                })),
                        )
                        // ---- Composer Footer ----
                        .child(
                            div()
                                .relative()
                                .px_3()
                                .py_2()
                                .border_t_1()
                                .border_color(theme.border)
                                .bg(theme.secondary)
                                .flex()
                                .items_end()
                                .gap_2()
                                .children(self.render_issue_autocomplete_popup(
                                    IssueAutocompleteTarget::JarvisComposer,
                                    cx,
                                ))
                                .child(
                                    self.attach_issue_autocomplete_handlers(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .rounded_md()
                                            .bg(theme.background)
                                            .border_1()
                                            .border_color(theme.border)
                                            .px_2()
                                            .py_1(),
                                        IssueAutocompleteTarget::JarvisComposer,
                                        cx,
                                    )
                                    .capture_action(cx.listener(
                                        |this, action: &Enter, window, cx| {
                                            if !action.shift {
                                                if this.is_issue_autocomplete_open_for(
                                                    IssueAutocompleteTarget::JarvisComposer,
                                                ) {
                                                    let idx = this.issue_autocomplete.selected_idx;
                                                    this.accept_issue_autocomplete_at(
                                                        IssueAutocompleteTarget::JarvisComposer,
                                                        idx,
                                                        window,
                                                        cx,
                                                    );
                                                    cx.stop_propagation();
                                                    return;
                                                }
                                                this.send_jarvis_message(window, cx);
                                                cx.stop_propagation();
                                            }
                                        },
                                    ))
                                        .child(
                                            Textarea::new(&self.jarvis_composer_input)
                                                .appearance(false),
                                        ),
                                )
                                .child(if is_running {
                                    Button::new("jarvis-stop-btn")
                                        .danger()
                                        .small()
                                        .label("Stop")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.interrupt_jarvis_turn(cx);
                                        }))
                                        .into_any_element()
                                } else {
                                    Button::new("jarvis-send-btn")
                                        .primary()
                                        .small()
                                        .icon(IconName::ArrowUp)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.send_jarvis_message(window, cx);
                                        }))
                                        .into_any_element()
                                }),
                        ),
                )
            })
            // ---- Floating Jarvis Icon Button ----
            .child(
                div()
                    .id("floating-jarvis-fab")
                    .relative()
                    .w(px(48.0))
                    .h(px(48.0))
                    .rounded_full()
                    .bg(theme.primary)
                    .border_1()
                    .border_color(theme.border)
                    .shadow_lg()
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|s| s.opacity(0.92))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_jarvis_panel(window, cx);
                    }))
                    .child(
                        Icon::empty()
                            .path("icons/brain.svg")
                            .size(px(22.0))
                            .text_color(theme.primary_foreground),
                    )
                    .when(is_running || has_question, |el| {
                        el.child(
                            div()
                                .absolute()
                                .top_0()
                                .right_0()
                                .w(px(12.0))
                                .h(px(12.0))
                                .rounded_full()
                                .bg(rgb(0xd29922))
                                .border_2()
                                .border_color(theme.background),
                        )
                    }),
            )
    }
    fn build_quick_switcher_items(&self) -> Vec<QuickSwitchItem> {
        let mut items = Vec::new();
        let spaces = self.store.list_spaces().unwrap_or_else(|_| self.spaces.clone());
        let projects_by_id: HashMap<String, String> = self
            .store
            .list_projects()
            .unwrap_or_else(|_| self.projects.clone())
            .into_iter()
            .map(|p| (p.id, p.name))
            .collect();

        let active_session_id = self.active_session.as_ref().map(|s| s.id.as_str());
        let active_bot_id = self.active_bot.as_ref().map(|b| b.id.as_str());

        let mut recency = 0usize;
        for space in &spaces {
            let space_sessions = self
                .store
                .list_sessions_in_space(&space.id)
                .unwrap_or_default();
            let space_bots = self
                .store
                .list_bots_in_space(&space.id)
                .unwrap_or_default();
            let space_issues = self
                .store
                .list_issues_in_space(&space.id)
                .unwrap_or_default();
            let is_active_space = space.id == self.active_space_id;

            let space_subtitle = format!(
                "{} session{} · {} issue{} · {} bot{}",
                space_sessions.len(),
                if space_sessions.len() == 1 { "" } else { "s" },
                space_issues.len(),
                if space_issues.len() == 1 { "" } else { "s" },
                space_bots.len(),
                if space_bots.len() == 1 { "" } else { "s" }
            );
            items.push(QuickSwitchItem::new(
                format!("space:{}", space.id),
                QuickSwitchKind::Space,
                space.name.clone(),
                space_subtitle,
                false,
                is_active_space,
                recency,
                QuickSwitchTarget::Space {
                    space_id: space.id.clone(),
                },
            ));
            recency += 1;

            for sess in space_sessions {
                let project_label = sess
                    .project_id
                    .as_ref()
                    .and_then(|pid| projects_by_id.get(pid))
                    .cloned();
                let subtitle = match project_label {
                    Some(proj) => format!("{} · {}", space.name, proj),
                    None => space.name.clone(),
                };
                let run_state = self.session_runs.get(&sess.id);
                let is_running = run_state.is_some_and(|r| r.is_running);
                let is_waiting = run_state.is_some_and(|r| {
                    r.pending_approval.is_some() || r.pending_question.is_some()
                });
                let is_active =
                    active_bot_id.is_none() && active_session_id == Some(sess.id.as_str());
                let mut item = QuickSwitchItem::new(
                    format!("session:{}", sess.id),
                    QuickSwitchKind::Session,
                    sess.title.clone(),
                    subtitle,
                    is_running,
                    is_active,
                    recency,
                    QuickSwitchTarget::Session {
                        space_id: space.id.clone(),
                        session_id: sess.id,
                    },
                );
                if is_waiting {
                    item = item.with_keywords("waiting approval question");
                }
                items.push(item);
                recency += 1;
            }

            for bot in space_bots {
                let is_running = self
                    .session_runs
                    .get(&bot.session_id)
                    .is_some_and(|r| r.is_running);
                let is_active = active_bot_id == Some(bot.id.as_str());
                let subtitle = if bot.paused {
                    format!("{} · Paused", space.name)
                } else {
                    space.name.clone()
                };
                items.push(QuickSwitchItem::new(
                    format!("bot:{}", bot.id),
                    QuickSwitchKind::Bot,
                    format!("{} {}", bot.icon, bot.name),
                    subtitle,
                    is_running,
                    is_active,
                    recency,
                    QuickSwitchTarget::Bot {
                        space_id: space.id.clone(),
                        bot_id: bot.id,
                    },
                ));
                recency += 1;
            }

            for issue in space_issues {
                let is_active = is_active_space
                    && self.active_view == ActiveView::Issues
                    && self.selected_issue_id.as_deref() == Some(issue.id.as_str());
                let status_keywords = match issue.status {
                    IssueStatus::Todo => "todo open backlog",
                    IssueStatus::InProgress => "in progress in_progress wip work in progress",
                    IssueStatus::Review => "review in review",
                    IssueStatus::Done => "done completed closed",
                };
                let issue_keywords = format!(
                    "#{} {}#{} {}",
                    issue.number, space.name, issue.number, status_keywords
                );
                items.push(
                    QuickSwitchItem::new(
                        format!("issue:{}", issue.id),
                        QuickSwitchKind::Issue,
                        format!("#{} {}", issue.number, issue.title),
                        format!("{} · {}", space.name, issue.status.label()),
                        false,
                        is_active,
                        recency,
                        QuickSwitchTarget::Issue {
                            space_id: space.id.clone(),
                            issue_id: issue.id,
                        },
                    )
                    .with_keywords(issue_keywords),
                );
                recency += 1;
            }

            items.push(QuickSwitchItem::new(
                format!("issues:{}", space.id),
                QuickSwitchKind::Issues,
                format!("Issues — {}", space.name),
                format!("Kanban board in {}", space.name),
                false,
                is_active_space && self.active_view == ActiveView::Issues,
                recency,
                QuickSwitchTarget::Issues {
                    space_id: space.id.clone(),
                },
            ));
            recency += 1;
        }

        // Floating root Jarvis assistant bot
        let jarvis_running = self
            .session_runs
            .get(&self.jarvis_bot.session_id)
            .is_some_and(|r| r.is_running);
        items.push(
            QuickSwitchItem::new(
                format!("bot:{}", self.jarvis_bot.id),
                QuickSwitchKind::Bot,
                format!("{} {}", self.jarvis_bot.icon, self.jarvis_bot.name),
                "Global Assistant · Bot",
                jarvis_running,
                self.jarvis_panel_open,
                recency,
                QuickSwitchTarget::Bot {
                    space_id: self.jarvis_bot.space_id.clone(),
                    bot_id: self.jarvis_bot.id.clone(),
                },
            )
            .with_keywords("jarvis root assistant global bot"),
        );
        recency += 1;

        // Stats & Analytics
        items.push(
            QuickSwitchItem::new(
                "stats:analytics",
                QuickSwitchKind::Action,
                "Stats & Analytics",
                "Token usage, estimated cost, and session/issue productivity metrics",
                false,
                self.active_view == ActiveView::Settings && self.settings_tab == SettingsTab::Stats,
                recency,
                QuickSwitchTarget::Stats,
            )
            .with_keywords("stats analytics usage tokens cost metrics productivity settings"),
        );
        recency += 1;

        // Settings & quick actions
        items.push(QuickSwitchItem::new(
            "settings:general",
            QuickSwitchKind::Settings,
            "Settings — General",
            "Theme, global hotkey, archive retention, subagent limits",
            false,
            self.active_view == ActiveView::Settings && self.settings_tab == SettingsTab::General,
            recency,
            QuickSwitchTarget::Settings {
                tab: QuickSettingsTab::General,
            },
        ));
        recency += 1;
        items.push(QuickSwitchItem::new(
            "settings:models",
            QuickSwitchKind::Settings,
            "Settings — Models & Providers",
            "Configure Vertex, OpenAI, Anthropic, and custom providers",
            false,
            self.active_view == ActiveView::Settings && self.settings_tab == SettingsTab::Models,
            recency,
            QuickSwitchTarget::Settings {
                tab: QuickSettingsTab::Models,
            },
        ));
        recency += 1;
        items.push(QuickSwitchItem::new(
            "settings:spaces",
            QuickSwitchKind::Settings,
            "Settings — Spaces & Projects",
            "Manage spaces, default models, and local project folders",
            false,
            self.active_view == ActiveView::Settings
                && self.settings_tab == SettingsTab::SpacesAndProjects,
            recency,
            QuickSwitchTarget::Settings {
                tab: QuickSettingsTab::SpacesAndProjects,
            },
        ));
        recency += 1;
        items.push(QuickSwitchItem::new(
            "action:new-session",
            QuickSwitchKind::Action,
            "New Session",
            "Start a new chat session in the current space",
            false,
            false,
            recency,
            QuickSwitchTarget::NewSession,
        ));
        recency += 1;
        items.push(QuickSwitchItem::new(
            "action:space-bot",
            QuickSwitchKind::Action,
            "Open Space Manager Bot",
            "Open this space's dedicated manager bot",
            false,
            false,
            recency,
            QuickSwitchTarget::NewBot,
        ));

        items
    }

    fn build_permission_mode_options(classifier_configured: bool) -> Vec<PermissionModeOption> {
        PermissionMode::all()
            .into_iter()
            .filter(|mode| classifier_configured || *mode != PermissionMode::Auto)
            .map(PermissionModeOption::new)
            .collect()
    }

    fn effective_permission_mode(&self) -> PermissionMode {
        if self.permission_mode == PermissionMode::Auto && !self.classifier.is_configured() {
            PermissionMode::Ask
        } else {
            self.permission_mode
        }
    }

    fn sync_permission_mode_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let classifier_configured = self.classifier.is_configured();
        if !classifier_configured && self.permission_mode == PermissionMode::Auto {
            self.permission_mode = PermissionMode::Ask;
        }
        let opts = Self::build_permission_mode_options(classifier_configured);
        let selected_ix = opts
            .iter()
            .position(|o| o.mode == self.permission_mode)
            .unwrap_or(0);
        self.permission_mode_select.update(cx, |state, cx| {
            state.set_items(opts, window, cx);
            state.set_selected_index(Some(IndexPath::new(selected_ix)), window, cx);
        });
    }

    fn resolve_space_default_model(&self, space_id: &str) -> (String, String) {
        let space = self.spaces.iter().find(|s| s.id == space_id);
        let candidates = Self::build_candidate_model_options(
            &self.vertex_provider,
            &self.openai_provider,
            &self.custom_openai,
            &self.anthropic_provider,
        );
        space
            .and_then(|sp| match (&sp.default_provider_id, &sp.default_model_id) {
                (Some(p), Some(m))
                    if candidates
                        .iter()
                        .any(|c| &c.value.0 == p && &c.value.1 == m) =>
                {
                    Some((p.clone(), m.clone()))
                }
                _ => None,
            })
            .or_else(|| candidates.first().map(|c| c.value.clone()))
            .unwrap_or_else(|| ("vertex".to_string(), "gemini-2.5-pro".to_string()))
    }

    fn spawn_session_title_generation(
        &mut self,
        session_id: String,
        prompt: String,
        cx: &mut Context<Self>,
    ) {
        if prompt.trim().is_empty() || !self.classifier.is_configured() {
            return;
        }

        let providers = self.providers.clone();
        let classifier_cfg = self.classifier.clone();
        let fallback_title = SessionStore::default_title_from_text(&prompt);
        let (tx, mut rx) = futures_mpsc::unbounded::<Option<String>>();

        self.runtime.spawn(async move {
            let title = generate_title(
                &providers,
                &classifier_cfg,
                TitleKind::Session,
                &prompt,
            )
            .await;
            let _ = tx.unbounded_send(title);
        });

        cx.spawn(async move |this, cx| {
            let Some(generated_title) = rx.next().await.flatten() else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                let Ok(Some(current)) = app.store.get_session(&session_id) else {
                    return;
                };
                let is_untouched = current.title == "New Session"
                    || fallback_title.as_deref() == Some(current.title.as_str());
                if !is_untouched {
                    return;
                }
                if app
                    .store
                    .update_session_title(&session_id, &generated_title)
                    .is_ok()
                {
                    if let Some(active) = app.active_session.as_mut() {
                        if active.id == session_id {
                            active.title = generated_title;
                        }
                    }
                    app.refresh_sessions();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn create_session_with_space_defaults(
        &mut self,
        space_id: String,
        prompt: String,
        images: Vec<ImageAttachment>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_space_id != space_id {
            self.switch_space(space_id.clone(), window, cx);
        }
        self.refresh_projects();

        let space = self
            .spaces
            .iter()
            .find(|s| s.id == space_id)
            .cloned();

        let project = space
            .as_ref()
            .and_then(|sp| sp.default_project_id.as_ref())
            .and_then(|pid| self.projects.iter().find(|p| &p.id == pid).cloned())
            .or_else(|| self.projects.first().cloned());

        let (project_id, working_dir) = match project {
            Some(p) => (Some(p.id), p.path),
            None => (
                None,
                std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            ),
        };

        let (provider_id, model_id) = self.resolve_space_default_model(&space_id);

        if let Some(level) = space.as_ref().and_then(|sp| sp.default_thinking_level) {
            self.thinking_level = level;
            self.sync_thinking_selects(window, cx);
        }

        if let Ok(meta) = self.store.create_session_in_space(
            space_id,
            project_id,
            None,
            provider_id,
            model_id,
            working_dir,
        ) {
            self.notify_space_session_created(&meta, cx);
            self.save_active_session_draft(cx);
            self.active_bot = None;
            self.reset_bot_settings_state();
            self.bot_schedules.clear();
            self.clear_active_bot_inbox();
            self.active_session = Some(meta);
            self.active_view = ActiveView::Chat;
            self.messages.clear();
            self.expanded_groups.clear();
            self.expanded_items.clear();
            self.message_collapse_overrides.clear();
            self.refresh_sessions();
            self.load_active_session_draft(window, cx);
            self.sync_model_select(window, cx);
            self.sync_project_selects(window, cx);
            self.scroll_chat_to_bottom();

            if !prompt.trim().is_empty() || !images.is_empty() {
                for img in images {
                    self.pending_attachments.push(PendingAttachment::Image(img));
                }
                self.composer_input.update(cx, |s, cx| {
                    s.set_value(prompt, window, cx);
                    s.focus(window, cx);
                });
                // `send_message` immediately starts the turn and spawns async title generation
                // in parallel when the classifier model is configured.
                self.send_message(window, cx);
            } else {
                self.composer_input.update(cx, |s, cx| s.focus(window, cx));
            }
            cx.notify();
        }
    }

    fn create_issue_in_space(
        &mut self,
        space_id: String,
        title: String,
        images: Vec<ImageAttachment>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_space_id != space_id {
            self.switch_space(space_id.clone(), window, cx);
        }
        let original_text = title.trim().to_string();
        let image_paths: Vec<PathBuf> = images
            .into_iter()
            .filter_map(|img| img.source_path)
            .collect();
        if original_text.is_empty() && image_paths.is_empty() {
            self.open_issues_view(cx);
            self.new_issue_title_input
                .update(cx, |s, cx| s.focus(window, cx));
            return;
        }

        let initial_title = if !original_text.is_empty() {
            original_text.clone()
        } else {
            "Image Issue".to_string()
        };

        let Ok(issue) = self.store.create_issue_with_images(
            space_id.clone(),
            initial_title,
            String::new(),
            IssueStatus::Todo,
            None,
            image_paths,
        ) else {
            return;
        };

        self.notify_space_issue_created(&issue, cx);
        let issue_id = issue.id.clone();
        self.open_issues_view(cx);
        self.select_issue(issue_id.clone(), window, cx);

        if original_text.is_empty() || !self.classifier.is_configured() {
            return;
        }

        let providers = self.providers.clone();
        let classifier_cfg = self.classifier.clone();
        let text_for_title = original_text.clone();
        let (tx, mut rx) = futures_mpsc::unbounded::<Option<String>>();

        self.runtime.spawn(async move {
            let generated = generate_title(
                &providers,
                &classifier_cfg,
                TitleKind::Issue,
                &text_for_title,
            )
            .await;
            let _ = tx.unbounded_send(generated);
        });

        cx.spawn_in(window, async move |this, cx| {
            let Some(gen_title) = rx.next().await.flatten() else {
                return;
            };
            if gen_title.trim().is_empty() {
                return;
            }
            let _ = this.update_in(cx, |app, window, cx| {
                let Ok(issues) = app.store.list_issues_in_space(&space_id) else {
                    return;
                };
                let Some(mut current) = issues.into_iter().find(|i| i.id == issue_id) else {
                    return;
                };
                // Avoid overwriting if the user already edited the issue while the title was generating.
                if current.title != original_text || !current.description.is_empty() {
                    return;
                }
                let new_desc = if gen_title.eq_ignore_ascii_case(&original_text) {
                    String::new()
                } else {
                    original_text.clone()
                };
                current.title = gen_title;
                current.description = new_desc;
                if app.store.update_issue(&current).is_ok() {
                    app.refresh_issues();
                    if app.selected_issue_id.as_deref() == Some(issue_id.as_str()) {
                        let title_untouched =
                            app.issue_edit_title_input.read(cx).value() == original_text;
                        let desc_untouched =
                            app.issue_edit_desc_input.read(cx).value().is_empty();
                        if title_untouched && desc_untouched {
                            app.issue_edit_title_input
                                .update(cx, |s, cx| s.set_value(current.title.clone(), window, cx));
                            app.issue_edit_desc_input.update(cx, |s, cx| {
                                s.set_value(current.description.clone(), window, cx)
                            });
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn open_floating_quick_switcher(&mut self, cx: &mut Context<Self>) {
        // Toggle off if the floating switcher is already open
        if let Some(handle) = self.floating_quick_switcher_window.take() {
            let was_open = handle
                .update(cx, |_, window, _| {
                    window.remove_window();
                })
                .is_ok();
            if was_open {
                return;
            }
        }

        let items = self.build_quick_switcher_items();
        let hotkey_hint = if self.global_hotkey == GlobalHotkeyPreset::Disabled {
            "⌘K".to_string()
        } else {
            self.global_hotkey.short_badge().to_string()
        };
        let select_tx = self.quick_switcher_select_tx.clone();
        let data_dir = self.data_dir.clone();
        let bounds = Bounds::centered(None, size(px(680.0), px(450.0)), cx);

        let open_task = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: None,
                focus: true,
                show: true,
                kind: WindowKind::Floating,
                is_movable: true,
                is_resizable: false,
                is_minimizable: false,
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| {
                    QuickSwitcherWindow::new(items, hotkey_hint, data_dir, select_tx, window, cx)
                });
                cx.new(|cx| gpui_kit::component::Root::new(view, window, cx))
            },
        );

        cx.spawn(async move |this, cx| {
            if let Ok(handle) = open_task.await {
                let _ = this.update(cx, |app, cx| {
                    app.floating_quick_switcher_window = Some(handle.into());
                    activate_app_only();
                    let _ = handle.update(cx, |_, window, _| {
                        window.activate_window();
                    });
                });
            }
        })
        .detach();
    }

    fn navigate_to_quick_switch_target(
        &mut self,
        target: QuickSwitchTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match target {
            QuickSwitchTarget::Space { space_id } => {
                self.switch_space(space_id, window, cx);
                if self.active_view == ActiveView::Settings {
                    self.active_view = ActiveView::Chat;
                }
            }
            QuickSwitchTarget::Session {
                space_id,
                session_id,
            } => {
                if self.active_space_id != space_id {
                    self.switch_space(space_id, window, cx);
                }
                self.select_session(session_id, window, cx);
                self.composer_input
                    .update(cx, |input, cx| input.focus(window, cx));
            }
            QuickSwitchTarget::Issue { space_id, issue_id } => {
                if self.active_space_id != space_id {
                    self.switch_space(space_id, window, cx);
                }
                self.open_issues_view(cx);
                self.select_issue(issue_id, window, cx);
            }
            QuickSwitchTarget::Bot { space_id, bot_id } => {
                if bot_id == self.jarvis_bot.id {
                    self.open_jarvis_panel(window, cx);
                } else {
                    if self.active_space_id != space_id {
                        self.switch_space(space_id, window, cx);
                    }
                    self.select_bot(bot_id, window, cx);
                    self.composer_input
                        .update(cx, |input, cx| input.focus(window, cx));
                }
            }
            QuickSwitchTarget::Issues { space_id } => {
                if self.active_space_id != space_id {
                    self.switch_space(space_id, window, cx);
                }
                self.open_issues_view(cx);
            }
            QuickSwitchTarget::Stats => {
                self.open_stats_view(cx);
            }
            QuickSwitchTarget::Settings { tab } => {
                self.active_view = ActiveView::Settings;
                self.settings_tab = match tab {
                    QuickSettingsTab::Models => SettingsTab::Models,
                    QuickSettingsTab::SpacesAndProjects => {
                        self.computer_control_permissions = check_computer_control_permissions();
                        SettingsTab::SpacesAndProjects
                    }
                    QuickSettingsTab::General => SettingsTab::General,
                };
            }
            QuickSwitchTarget::NewSession => {
                self.open_new_session_view(window, cx);
            }
            QuickSwitchTarget::NewBot => {
                if let Some(bot) = self
                    .bots
                    .first()
                    .cloned()
                    .or_else(|| self.ensure_space_bot_for(&self.active_space_id))
                {
                    self.refresh_bots();
                    self.select_bot(bot.id, window, cx);
                    self.composer_input
                        .update(cx, |input, cx| input.focus(window, cx));
                }
            }
            QuickSwitchTarget::CreateSessionInSpace {
                space_id,
                prompt,
                images,
            } => {
                self.create_session_with_space_defaults(space_id, prompt, images, window, cx);
            }
            QuickSwitchTarget::CreateIssueInSpace {
                space_id,
                title,
                images,
            } => {
                self.create_issue_in_space(space_id, title, images, window, cx);
            }
            QuickSwitchTarget::SendMessageToBot {
                space_id,
                bot_id,
                prompt,
                images,
            } => {
                self.send_message_to_bot_from_quick_switcher(
                    space_id, bot_id, prompt, images, window, cx,
                );
            }
        }
        cx.notify();
    }

    fn send_message_to_bot_from_quick_switcher(
        &mut self,
        space_id: String,
        bot_id: String,
        prompt: String,
        images: Vec<ImageAttachment>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = prompt.trim().to_string();
        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(ContentBlock::Text { text });
        }
        for img in images {
            content.push(ContentBlock::Image(img));
        }

        if bot_id == self.jarvis_bot.id {
            self.open_jarvis_panel(window, cx);
            if !content.is_empty() {
                self.send_jarvis_content(content, cx);
            }
            return;
        }

        let Ok(Some(bot)) = self.store.get_bot(&bot_id) else {
            return;
        };
        let target_space_id = if bot.space_id.is_empty() {
            space_id
        } else {
            bot.space_id.clone()
        };
        if self.active_space_id != target_space_id {
            self.switch_space(target_space_id, window, cx);
        }
        self.select_bot(bot.id.clone(), window, cx);

        if content.is_empty() {
            return;
        }

        if self
            .active_session
            .as_ref()
            .map(|s| s.id.as_str())
            == Some(bot.session_id.as_str())
        {
            self.dispatch_user_content_to_active_session(
                &bot.session_id,
                content,
                None,
                window,
                cx,
            );
        }
    }
}

impl Render for JarvisApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let running_count = self
            .session_runs
            .values()
            .filter(|r| r.is_running)
            .count();
        if running_count != self.last_tray_running_count {
            self.last_tray_running_count = running_count;
            update_running_sessions(running_count);
        }
        if matches!(self.active_view, ActiveView::Chat | ActiveView::Bot) {
            self.ensure_timeline_fresh();
        }
        let theme = cx.theme().clone();
        div()
            .id("jarvis-app-root")
            .track_focus(&self.app_focus_handle)
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape"
                    && !event.keystroke.modifiers.platform
                    && !event.keystroke.modifiers.control
                    && !event.keystroke.modifiers.alt
                {
                    if this.is_issue_autocomplete_open() {
                        this.close_issue_autocomplete(true, cx);
                        cx.stop_propagation();
                        return;
                    }
                    if matches!(this.active_view, ActiveView::Issues)
                        && this.selected_issue_id.is_some()
                        && !this.jarvis_panel_open
                    {
                        this.handle_issue_overlay_escape(window, cx);
                        cx.stop_propagation();
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| {
                this.active_view = ActiveView::Settings;
                if this.settings_tab == SettingsTab::Stats {
                    this.refresh_stats_summary();
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &NewSession, window, cx| {
                this.open_new_session_view(window, cx);
            }))
            .on_action(|_: &CloseWindow, window, _| {
                #[cfg(target_os = "macos")]
                {
                    if allow_quit() {
                        window.remove_window();
                    } else {
                        hide_main_windows();
                    }
                }
                #[cfg(not(target_os = "macos"))]
                {
                    window.remove_window();
                }
            })
            .on_action(|_: &MinimizeWindow, window, _| {
                window.minimize_window();
            })
            .on_action(|_: &ZoomWindow, window, _| {
                window.zoom_window();
            })
            .on_action(|_: &ToggleFullScreen, window, _| {
                window.toggle_fullscreen();
            })
            .on_action(cx.listener(|this, _: &NextSpace, window, cx| {
                this.switch_space_by_offset(1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PrevSpace, window, cx| {
                this.switch_space_by_offset(-1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchSpace1, window, cx| {
                this.switch_space_by_index(0, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchSpace2, window, cx| {
                this.switch_space_by_index(1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchSpace3, window, cx| {
                this.switch_space_by_index(2, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchSpace4, window, cx| {
                this.switch_space_by_index(3, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchSpace5, window, cx| {
                this.switch_space_by_index(4, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchSpace6, window, cx| {
                this.switch_space_by_index(5, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchSpace7, window, cx| {
                this.switch_space_by_index(6, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchSpace8, window, cx| {
                this.switch_space_by_index(7, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchSpace9, window, cx| {
                this.switch_space_by_index(8, window, cx);
            }))
            .relative()
            .size_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                if this.resizing_subagent_panel {
                    let viewport_w: f32 = window.viewport_size().width.into();
                    let pointer_x: f32 = event.position.x.into();
                    let max_w = (viewport_w - 260.0 - 320.0).clamp(280.0, 900.0);
                    let new_w = (viewport_w - pointer_x).clamp(280.0, max_w);
                    if (this.subagent_panel_width - new_w).abs() > 0.5 {
                        this.subagent_panel_width = new_w;
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.resizing_subagent_panel {
                        this.resizing_subagent_panel = false;
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.resizing_subagent_panel {
                        this.resizing_subagent_panel = false;
                        cx.notify();
                    }
                }),
            )
            .child(self.render_title_bar(window, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .flex()
                    .child(self.render_sidebar(cx))
                    .child(match self.active_view {
                        ActiveView::Chat => self.render_chat_view(window, cx).into_any_element(),
                        ActiveView::Bot => self.render_bot_view(window, cx).into_any_element(),
                        ActiveView::Issues => self.render_issues_view(cx).into_any_element(),
                        ActiveView::Settings => self.render_settings_page(cx).into_any_element(),
                    })
                    .when_some(
                        if matches!(self.active_view, ActiveView::Chat | ActiveView::Bot) {
                            self.active_subagent_session.clone()
                        } else {
                            None
                        },
                        |el, sub_meta| {
                            el.child(
                                div()
                                    .id("subagent-panel-resize-handle")
                                    .w(px(4.0))
                                    .flex_shrink_0()
                                    .h_full()
                                    .cursor_col_resize()
                                    .bg(if self.resizing_subagent_panel {
                                        theme.accent
                                    } else {
                                        theme.background
                                    })
                                    .hover(|s| s.bg(theme.accent))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.resizing_subagent_panel = true;
                                            cx.notify();
                                        }),
                                    ),
                            )
                            .child(self.render_subagent_panel(&sub_meta, window, cx))
                        },
                    ),
            )
            .child(self.render_floating_jarvis_bot(window, cx))

    }
}

/// Extracts the full trimmed text of the last non-empty assistant message for Bot Inbox
/// `session_finished` notifications without truncating long summaries.
fn extract_session_finish_snippet_from_messages(messages: &[Message]) -> String {
    messages
        .iter()
        .rev()
        .filter(|m| m.role == Role::Assistant)
        .map(|m| m.plain_text())
        .map(|text| text.trim().to_string())
        .find(|text| !text.is_empty())
        .unwrap_or_default()
}

/// Returns the user-visible failure notice for non-error `TurnEnd` stop reasons that should
/// also notify the space bot with `session_failed`.
///
/// `StopReason::Error` returns `None` because `AgentEvent::Error` is always emitted before
/// `TurnEnd` and already triggers `notify_space_session_failed`.
fn turn_end_failure_notice(stop_reason: &StopReason) -> Option<String> {
    match stop_reason {
        StopReason::MaxTokens => {
            Some("Stopped: model reached maximum output token limit (MAX_TOKENS).".to_string())
        }
        StopReason::Other(reason) => Some(format!("Stopped unexpectedly: {reason}")),
        StopReason::EndTurn
        | StopReason::ToolUse
        | StopReason::Interrupted
        | StopReason::Error => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AsyncSubagentParentRoute {
    Ignore,
    EnqueuePending,
    StartImmediateTurn,
}

fn decide_async_subagent_parent_route(
    parent_exists: bool,
    parent_archived: bool,
    stop_reason: &StopReason,
    parent_is_running: bool,
) -> AsyncSubagentParentRoute {
    if !parent_exists || parent_archived || *stop_reason == StopReason::Interrupted {
        return AsyncSubagentParentRoute::Ignore;
    }
    if parent_is_running {
        AsyncSubagentParentRoute::EnqueuePending
    } else {
        AsyncSubagentParentRoute::StartImmediateTurn
    }
}

fn format_subagent_completion_message(
    subagent_id: &str,
    title: &str,
    stop_reason: &StopReason,
    steps: usize,
    summary: &str,
) -> String {
    let status = match stop_reason {
        StopReason::EndTurn | StopReason::ToolUse | StopReason::MaxTokens => "completed",
        StopReason::Error | StopReason::Other(_) => "failed",
        StopReason::Interrupted => "cancelled",
    };
    let body = if summary.trim().is_empty() {
        "(subagent finished without text output)"
    } else {
        summary.trim()
    };
    format!(
        "[Subagent {status}: \"{title}\" ({subagent_id}) | stop_reason: {stop_reason:?} | steps: {steps}]\n{body}"
    )
}

/// Formats the `session_finished` Bot Inbox notification body cleanly for both single-line
/// and multi-line assistant summaries.
fn format_session_finish_body(session_title: &str, session_id: &str, summary: &str) -> String {
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        format!("Session '{session_title}' (id: {session_id}) completed its turn.")
    } else if trimmed.contains('\n') {
        format!(
            "Session '{session_title}' (id: {session_id}) completed its turn.\nSummary:\n{trimmed}"
        )
    } else {
        format!(
            "Session '{session_title}' (id: {session_id}) completed its turn.\nSummary: {trimmed}"
        )
    }
}

fn open_folder_in_os(path: &std::path::Path) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(path).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScheduleDisplayStatus {
    Active,
    Paused,
    Completed,
}

impl ScheduleDisplayStatus {
    fn label(self) -> &'static str {
        match self {
            ScheduleDisplayStatus::Active => "Active",
            ScheduleDisplayStatus::Paused => "Paused",
            ScheduleDisplayStatus::Completed => "Completed",
        }
    }
}

fn schedule_display_title(task: &ScheduledTask) -> String {
    task.label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| task.id.clone())
}

fn schedule_status(task: &ScheduledTask) -> ScheduleDisplayStatus {
    if task.enabled {
        ScheduleDisplayStatus::Active
    } else if task.max_runs.is_some_and(|max| task.run_count >= max)
        || (matches!(task.kind, ScheduleKind::Once) && task.run_count > 0)
    {
        ScheduleDisplayStatus::Completed
    } else {
        ScheduleDisplayStatus::Paused
    }
}

fn format_interval_duration(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs}s");
    }
    let days = secs / 86_400;
    let rem_after_days = secs % 86_400;
    let hours = rem_after_days / 3_600;
    let rem_after_hours = rem_after_days % 3_600;
    let mins = rem_after_hours / 60;
    let rem_secs = rem_after_hours % 60;

    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if mins > 0 {
        parts.push(format!("{mins}m"));
    }
    if rem_secs > 0 {
        parts.push(format!("{rem_secs}s"));
    }
    parts.join(" ")
}

fn format_schedule_cadence(kind: &ScheduleKind) -> String {
    match kind {
        ScheduleKind::Once => "Once".to_string(),
        ScheduleKind::Interval { interval_secs } => {
            format!("Every {}", format_interval_duration(*interval_secs))
        }
        ScheduleKind::Cron { expr, timezone } => format!("Cron: {expr} ({timezone})"),
    }
}

fn format_schedule_run_count(run_count: u64, max_runs: Option<u64>) -> String {
    match max_runs {
        Some(max) => format!("{run_count} / {max}"),
        None => run_count.to_string(),
    }
}

fn format_schedule_datetime<Tz: chrono::TimeZone>(
    dt: Option<DateTime<Tz>>,
    none_label: &str,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match dt {
        Some(ts) => ts.format("%Y-%m-%d %H:%M:%S").to_string(),
        None => none_label.to_string(),
    }
}

fn format_schedule_timestamp(dt: Option<DateTime<Utc>>, none_label: &str) -> String {
    format_schedule_datetime(dt.map(|ts| ts.with_timezone(&Local)), none_label)
}

const INBOX_BODY_PREVIEW_MAX_CHARS: usize = 180;
const INBOX_BODY_PREVIEW_MAX_LINES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InboxWaitingReason {
    Acknowledged,
    DeliveredAwaitingAck,
    BotPaused,
    EventMuted,
    QueuedBotBusy,
    ReadyImmediate,
    QueuedForDigest,
    PullOnlyManualCheck,
}

impl InboxWaitingReason {
    fn label(self) -> &'static str {
        match self {
            InboxWaitingReason::Acknowledged => "Acknowledged",
            InboxWaitingReason::DeliveredAwaitingAck => "Delivered — awaiting ack",
            InboxWaitingReason::BotPaused => "Bot paused",
            InboxWaitingReason::EventMuted => "Event type muted",
            InboxWaitingReason::QueuedBotBusy => "Queued (bot busy)",
            InboxWaitingReason::ReadyImmediate => "Immediate wake-up",
            InboxWaitingReason::QueuedForDigest => "Queued for next digest",
            InboxWaitingReason::PullOnlyManualCheck => "Pull-only (manual check)",
        }
    }
}

fn format_inbox_digest_interval(secs: u64) -> String {
    if secs == 0 {
        "Pull-only".to_string()
    } else {
        format!("Every {}", format_interval_duration(secs))
    }
}

fn format_inbox_muted_events(muted: &[String]) -> String {
    let entries: Vec<&str> = muted
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if entries.is_empty() {
        "None".to_string()
    } else {
        entries.join(", ")
    }
}

/// Returns whether a bot turn should be allowed to start given its `paused` state and whether
/// the turn is `unattended` (scheduled wake-up or Bot Inbox notification/digest).
///
/// Direct user-initiated messages (`unattended == false`) are always allowed even when a bot is
/// paused, whereas automated/background wake-ups (`unattended == true`) remain suspended while
/// `is_paused == true`.
fn should_allow_bot_turn(is_paused: bool, unattended: bool) -> bool {
    !is_paused || !unattended
}

/// Returns whether a paused bot should automatically resume when starting a turn.
///
/// Direct user messages (`unattended == false`) to a paused bot automatically unpause the bot
/// without enqueueing a redundant `bot_resumed` wake-up event. Unattended turns and non-paused
/// bots return `false`.
fn should_auto_resume_bot_on_turn(is_paused: bool, unattended: bool) -> bool {
    is_paused && !unattended
}

/// Auto-resumes a paused bot in `store` for a direct user turn without enqueueing a `bot_resumed`
/// inbox event. Returns `Some(resumed_bot)` when a transition occurred, or `None` otherwise.
fn maybe_auto_resume_bot_for_turn(
    store: &SessionStore,
    bot: &BotMeta,
    unattended: bool,
) -> Option<BotMeta> {
    if !should_auto_resume_bot_on_turn(bot.paused, unattended) {
        return None;
    }
    store
        .set_bot_paused(&bot.id, false, chrono::Utc::now())
        .ok()
        .flatten()
}

/// Returns whether background/post-turn auto-compaction should run for a bot.
/// Auto-compaction is suspended while a bot is paused.
fn should_allow_bot_autocompact(is_paused: bool) -> bool {
    !is_paused
}

fn classify_inbox_waiting_reason(
    msg: &InboxMessage,
    settings: &BotInboxSettings,
    bot_paused: bool,
    bot_is_busy: bool,
) -> InboxWaitingReason {
    if msg.acked_at.is_some() {
        return InboxWaitingReason::Acknowledged;
    }
    if msg.notified_at.is_some() {
        return InboxWaitingReason::DeliveredAwaitingAck;
    }
    if bot_paused {
        return InboxWaitingReason::BotPaused;
    }
    if settings.is_event_muted(&msg.event_type) {
        return InboxWaitingReason::EventMuted;
    }
    if settings.should_wake_immediately(&msg.event_type, msg.severity) {
        if bot_is_busy {
            InboxWaitingReason::QueuedBotBusy
        } else {
            InboxWaitingReason::ReadyImmediate
        }
    } else if settings.digest_interval_secs == 0 {
        InboxWaitingReason::PullOnlyManualCheck
    } else {
        InboxWaitingReason::QueuedForDigest
    }
}

fn inbox_message_body_preview(body: &str) -> crate::timeline::NotificationPreview {
    build_notification_preview(
        body,
        INBOX_BODY_PREVIEW_MAX_CHARS,
        INBOX_BODY_PREVIEW_MAX_LINES,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IssueOverlayEscapeOutcome {
    None,
    CancelEdit,
    CloseOverlay,
}

fn issue_overlay_escape_outcome(
    has_selected_issue: bool,
    is_editing: bool,
) -> IssueOverlayEscapeOutcome {
    if !has_selected_issue {
        IssueOverlayEscapeOutcome::None
    } else if is_editing {
        IssueOverlayEscapeOutcome::CancelEdit
    } else {
        IssueOverlayEscapeOutcome::CloseOverlay
    }
}

fn format_issue_datetime<Tz: chrono::TimeZone>(ts: DateTime<Tz>, now: DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    use chrono::{Datelike, Timelike};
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

fn format_issue_timestamps<Tz: chrono::TimeZone>(
    created_at: DateTime<Tz>,
    updated_at: DateTime<Tz>,
    now: DateTime<Tz>,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let created_str = format_issue_datetime(created_at.clone(), now.clone());
    if updated_at > created_at {
        let updated_str = format_issue_datetime(updated_at, now);
        if updated_str != created_str {
            return format!("Created {created_str} · Updated {updated_str}");
        }
    }
    format!("Created {created_str}")
}

fn format_issue_local_timestamps(
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
) -> String {
    format_issue_timestamps(
        created_at.with_timezone(&Local),
        updated_at.with_timezone(&Local),
        Local::now(),
    )
}

/// Escapes Markdown syntax characters in a single-line issue title so `TextView::markdown`
/// renders it literally while keeping it selectable in view mode.
fn escape_markdown_inline(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(
            ch,
            '\\' | '`' | '*' | '_' | '{' | '}' | '[' | ']' | '(' | ')' | '#' | '+' | '-' | '.' | '!' | '|' | '~' | '>' | '<'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Resolves a comment author to a navigable `JarvisLink` when the comment was posted
/// by a live coding session or bot. Returns `None` for `"user"` comments, missing IDs,
/// or targets that have since been deleted.
fn resolve_comment_author_link<FS, FB>(
    author_type: &str,
    author_id: Option<&str>,
    session_exists: FS,
    bot_exists: FB,
) -> Option<JarvisLink>
where
    FS: FnOnce(&str) -> bool,
    FB: FnOnce(&str) -> bool,
{
    let id = author_id.map(str::trim).filter(|s| !s.is_empty())?;
    match author_type.trim() {
        "session" => session_exists(id).then(|| JarvisLink::Session(id.to_string())),
        "bot" => bot_exists(id).then(|| JarvisLink::Bot(id.to_string())),
        _ => None,
    }
}

/// Rewrites unambiguous `<SpaceName>#N` issue references across all spaces
/// (where `N` exists in that space's issue numbers) into clickable
/// `[<SpaceName>#N](jarvis://issue/<space>/N)` Markdown links.
///
/// Bare `#N` references (e.g. `PR #42`, `Closes #18`) are intentionally left untouched
/// so GitHub PR/issue references never collide. Fenced code blocks, inline code spans,
/// existing Markdown links, and URLs are skipped cleanly.
fn autolink_issue_refs_markdown_multi(
    md: &str,
    space_issues: &[(String, HashSet<i64>)],
) -> String {
    if space_issues.is_empty() || !md.contains('#') {
        return md.to_string();
    }
    let mut active_spaces: Vec<(&str, &HashSet<i64>)> = space_issues
        .iter()
        .filter_map(|(name, nums)| {
            let trimmed = name.trim();
            (!trimmed.is_empty() && !nums.is_empty()).then_some((trimmed, nums))
        })
        .collect();
    if active_spaces.is_empty() {
        return md.to_string();
    }
    // Sort longest space names first so overlapping prefixes (e.g. "My Space" vs "My") match cleanly.
    active_spaces.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(b.0)));

    let mut out = String::with_capacity(md.len() + 32);
    let mut in_fence: Option<(u8, usize)> = None;

    for segment in md.split_inclusive('\n') {
        let (line, ending) = if let Some(stripped) = segment.strip_suffix("\r\n") {
            (stripped, "\r\n")
        } else if let Some(stripped) = segment.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (segment, "")
        };

        // Track fenced code blocks (``` or ~~~).
        let trimmed_start = line.trim_start_matches(' ');
        let leading_spaces = line.len() - trimmed_start.len();
        if leading_spaces <= 3 {
            let first = trimmed_start.as_bytes().first().copied();
            if matches!(first, Some(b'`') | Some(b'~')) {
                let fence_byte = first.unwrap();
                let count = trimmed_start
                    .bytes()
                    .take_while(|&b| b == fence_byte)
                    .count();
                if count >= 3 {
                    match in_fence {
                        None => {
                            if fence_byte != b'`' || !trimmed_start[count..].contains('`') {
                                in_fence = Some((fence_byte, count));
                                out.push_str(line);
                                out.push_str(ending);
                                continue;
                            }
                        }
                        Some((open_byte, open_count)) => {
                            if fence_byte == open_byte
                                && count >= open_count
                                && trimmed_start[count..].trim().is_empty()
                            {
                                in_fence = None;
                                out.push_str(line);
                                out.push_str(ending);
                                continue;
                            }
                        }
                    }
                }
            }
        }

        if in_fence.is_some() {
            out.push_str(line);
            out.push_str(ending);
            continue;
        }

        autolink_issue_refs_line_multi(line, &active_spaces, &mut out);
        out.push_str(ending);
    }

    out
}

#[cfg(test)]
fn autolink_issue_refs_markdown(
    md: &str,
    space_name: &str,
    existing_issue_numbers: &HashSet<i64>,
) -> String {
    let list = vec![(space_name.to_string(), existing_issue_numbers.clone())];
    autolink_issue_refs_markdown_multi(md, &list)
}

fn autolink_issue_refs_line_multi(
    line: &str,
    active_spaces: &[(&str, &HashSet<i64>)],
    out: &mut String,
) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // 1. Inline code span (`...`).
        if bytes[i] == b'`' {
            let start = i;
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            i += ticks;
            let mut closed = false;
            while i < len {
                if bytes[i] == b'`' {
                    let close_ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                    i += close_ticks;
                    if close_ticks == ticks {
                        closed = true;
                        break;
                    }
                } else {
                    i += line[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
                }
            }
            if closed {
                out.push_str(&line[start..i]);
            } else {
                out.push_str(&line[start..start + ticks]);
                i = start + ticks;
            }
            continue;
        }

        // 2. Existing Markdown link `[label](dest)`.
        if bytes[i] == b'[' {
            if let Some(link_end) = find_markdown_link_end(line, i) {
                out.push_str(&line[i..link_end]);
                i = link_end;
                continue;
            }
        }

        // 3. Raw URLs (`http://`, `https://`, `jarvis://`, `mailto:`, `file://`).
        if starts_with_url_scheme(&line[i..]) {
            let start = i;
            while i < len {
                let b = bytes[i];
                if b.is_ascii_whitespace()
                    || matches!(b, b')' | b']' | b'}' | b'>' | b'"' | b'\'')
                {
                    break;
                }
                i += 1;
            }
            out.push_str(&line[start..i]);
            continue;
        }

        // 4. Canonical `#<SpaceName>/N` across all spaces (longest space name first, case-insensitive).
        if bytes[i] == b'#' {
            let prev_ok = i == 0
                || line[..i]
                    .chars()
                    .next_back()
                    .map(|c| !c.is_alphanumeric() && c != '_' && c != '/' && c != '#' && c != '\\')
                    .unwrap_or(true);
            if prev_ok {
                let rem = &line[i + 1..];
                let mut matched_end: Option<usize> = None;
                for &(space_name, existing_issue_numbers) in active_spaces {
                    let space_byte_len = space_name.len();
                    if rem.len() > space_byte_len
                        && rem.is_char_boundary(space_byte_len)
                        && rem[..space_byte_len].eq_ignore_ascii_case(space_name)
                        && bytes[i + 1 + space_byte_len] == b'/'
                    {
                        let digit_start = i + 1 + space_byte_len + 1;
                        if digit_start < len && matches!(bytes[digit_start], b'1'..=b'9') {
                            let mut digit_end = digit_start;
                            while digit_end < len && bytes[digit_end].is_ascii_digit() {
                                digit_end += 1;
                            }
                            let next_ok = digit_end == len
                                || line[digit_end..]
                                    .chars()
                                    .next()
                                    .map(|c| !c.is_alphanumeric() && c != '_')
                                    .unwrap_or(true);
                            if next_ok && (digit_end - digit_start) <= 9 {
                                if let Ok(num) = line[digit_start..digit_end].parse::<i64>() {
                                    if existing_issue_numbers.contains(&num) {
                                        let matched = &line[i..digit_end];
                                        let uri =
                                            JarvisLink::issue_number(space_name, num).to_uri();
                                        out.push('[');
                                        out.push_str(matched);
                                        out.push_str("](");
                                        out.push_str(&uri);
                                        out.push(')');
                                        matched_end = Some(digit_end);
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(end) = matched_end {
                    i = end;
                    continue;
                }
            }
        }

        // 5. Legacy `<SpaceName>#N` across all spaces (longest space name first, case-insensitive).
        if line.is_char_boundary(i) {
            let prev_ok = i == 0
                || line[..i]
                    .chars()
                    .next_back()
                    .map(|c| !c.is_alphanumeric() && c != '_')
                    .unwrap_or(true);
            if prev_ok {
                let rem = &line[i..];
                let mut matched_end: Option<usize> = None;
                for &(space_name, existing_issue_numbers) in active_spaces {
                    let space_byte_len = space_name.len();
                    if rem.len() > space_byte_len
                        && rem.is_char_boundary(space_byte_len)
                        && rem[..space_byte_len].eq_ignore_ascii_case(space_name)
                        && bytes[i + space_byte_len] == b'#'
                    {
                        let digit_start = i + space_byte_len + 1;
                        if digit_start < len && matches!(bytes[digit_start], b'1'..=b'9') {
                            let mut digit_end = digit_start;
                            while digit_end < len && bytes[digit_end].is_ascii_digit() {
                                digit_end += 1;
                            }
                            let next_ok = digit_end == len
                                || line[digit_end..]
                                    .chars()
                                    .next()
                                    .map(|c| !c.is_alphanumeric() && c != '_')
                                    .unwrap_or(true);
                            if next_ok && (digit_end - digit_start) <= 9 {
                                if let Ok(num) = line[digit_start..digit_end].parse::<i64>() {
                                    if existing_issue_numbers.contains(&num) {
                                        let matched = &line[i..digit_end];
                                        let uri =
                                            JarvisLink::issue_number(space_name, num).to_uri();
                                        out.push('[');
                                        out.push_str(matched);
                                        out.push_str("](");
                                        out.push_str(&uri);
                                        out.push(')');
                                        matched_end = Some(digit_end);
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(end) = matched_end {
                    i = end;
                    continue;
                }
            }
        }

        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
}

fn find_markdown_link_end(line: &str, open_bracket: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = open_bracket + 1;
    let mut bracket_depth = 1usize;
    while i < len {
        match bytes[i] {
            b'\\' => i += 2,
            b'[' => {
                bracket_depth += 1;
                i += 1;
            }
            b']' => {
                bracket_depth -= 1;
                i += 1;
                if bracket_depth == 0 {
                    break;
                }
            }
            _ => i += 1,
        }
    }
    if bracket_depth != 0 || i >= len || bytes[i] != b'(' {
        return None;
    }
    i += 1; // skip '('
    let mut paren_depth = 1usize;
    while i < len {
        match bytes[i] {
            b'\\' => i += 2,
            b'(' => {
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                paren_depth -= 1;
                i += 1;
                if paren_depth == 0 {
                    return Some(i);
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn starts_with_url_scheme(s: &str) -> bool {
    const SCHEMES: [&str; 5] = ["http://", "https://", "jarvis://", "mailto:", "file://"];
    SCHEMES.iter().any(|scheme| {
        s.len() >= scheme.len() && s.as_bytes()[..scheme.len()].eq_ignore_ascii_case(scheme.as_bytes())
    })
}

#[cfg(test)]
mod tests {
    use super::{
        BotSettingsTab, INBOX_BODY_PREVIEW_MAX_CHARS, InboxWaitingReason,
        IssueOverlayEscapeOutcome, ScheduleDisplayStatus, SettingsTab, bot_agent_md_has_content,
        bot_settings_tab_label, classify_inbox_waiting_reason, escape_markdown_inline,
        extract_session_finish_snippet_from_messages, format_inbox_digest_interval,
        format_inbox_muted_events, format_interval_duration, format_issue_datetime,
        format_issue_timestamps, format_schedule_cadence, format_schedule_datetime,
        format_schedule_run_count, format_session_finish_body, inbox_message_body_preview,
        issue_overlay_escape_outcome, markdown_to_plain_text, message_has_content,
        preview_one_line, resolve_comment_author_link, schedule_display_title, schedule_status,
        toggle_expanded_id,
    };
    use std::collections::HashSet;
    use chrono::{FixedOffset, TimeZone, Utc};
    use jarvis_core::{
        BotInboxSettings, ContentBlock, FileAttachment, InboxMessage, InboxSeverity, JarvisLink,
        Message, Role,
        ToolCall,
    };
    use jarvis_extensions::{ScheduleKind, ScheduledTask};

    #[test]
    fn message_has_content_checks_text_and_attachments() {
        assert!(!message_has_content(&Message::new(Role::User, vec![])));
        assert!(!message_has_content(&Message::user_text("   \n\t  ")));
        assert!(message_has_content(&Message::user_text("Hello")));
        assert!(message_has_content(&Message::new(
            Role::User,
            vec![ContentBlock::File(FileAttachment {
                id: "f1".to_string(),
                filename: "notes.txt".to_string(),
                media_type: "text/plain".to_string(),
                size_bytes: 10,
                text_content: Some("hello".to_string()),
                data_base64: None,
                source_path: None,
            })],
        )));
    }

    #[test]
    fn markdown_to_plain_text_strips_formatting_and_keeps_code() {
        let md = "\
## Summary

Here is **bold**, *italic*, ~~strike~~, and `inline_code` with snake_case_var.

- See [Jarvis Docs](https://example.com)
* Another item

> Quoted line

```rust
fn main() {
    let foo_bar = 1;
}
```";
        let plain = markdown_to_plain_text(md);
        assert_eq!(
            plain,
            "\
Summary

Here is bold, italic, strike, and inline_code with snake_case_var.

- See Jarvis Docs
- Another item

Quoted line

fn main() {
    let foo_bar = 1;
}"
        );
    }

    #[test]
    fn preview_one_line_strips_markdown_notations() {
        assert_eq!(preview_one_line("**Listing Files**", 76), "Listing Files");
        assert_eq!(
            preview_one_line("**Searching for destructive `app.rs` calls**", 76),
            "Searching for destructive app.rs calls"
        );
        assert_eq!(preview_one_line("## Analyzing Entity Deletions", 76), "Analyzing Entity Deletions");
        assert_eq!(preview_one_line("**Streaming thought", 76), "Streaming thought");
    }

    #[test]
    fn extract_session_finish_snippet_preserves_full_content_over_300_chars() {
        let long_summary = format!(
            "### Changes Implemented\n\n- {}\n- {}\n\nVerification: `cargo test` passed.",
            "a".repeat(220),
            "b".repeat(260),
        );
        assert!(
            long_summary.chars().count() > 500,
            "test fixture should exceed 300 chars"
        );

        let messages = vec![
            Message::user_text("Implement issue #29"),
            Message::assistant(vec![ContentBlock::Text {
                text: format!("\n  {long_summary}  \n\n"),
            }]),
        ];

        let extracted = extract_session_finish_snippet_from_messages(&messages);
        assert_eq!(extracted, long_summary);
        assert!(!extracted.ends_with("..."));
    }

    #[test]
    fn extract_session_finish_snippet_skips_trailing_tool_only_assistant_message() {
        let earlier_summary = "Detailed summary ".repeat(30); // > 300 chars
        let tool_only = Message::new(
            Role::Assistant,
            vec![ContentBlock::ToolCall(ToolCall {
                id: "call_1".to_string(),
                name: "read".to_string(),
                arguments: serde_json::json!({ "path": "Cargo.toml" }),
                provider_meta: Default::default(),
            })],
        );
        let messages = vec![
            Message::user_text("Run checks"),
            Message::assistant(vec![ContentBlock::Text {
                text: earlier_summary.clone(),
            }]),
            tool_only,
        ];

        let extracted = extract_session_finish_snippet_from_messages(&messages);
        assert_eq!(extracted, earlier_summary.trim());
    }

    #[test]
    fn extract_session_finish_snippet_returns_empty_when_no_assistant_text() {
        let messages = vec![
            Message::user_text("Hello"),
            Message::assistant(vec![ContentBlock::Text {
                text: "   \n\t  ".to_string(),
            }]),
        ];
        assert!(extract_session_finish_snippet_from_messages(&messages).is_empty());
    }

    #[test]
    fn format_session_finish_body_handles_empty_single_and_multiline_summaries() {
        let empty = format_session_finish_body("Build", "sess-1", "   ");
        assert_eq!(empty, "Session 'Build' (id: sess-1) completed its turn.");

        let single = format_session_finish_body("Build", "sess-1", "  All tests pass.  ");
        assert_eq!(
            single,
            "Session 'Build' (id: sess-1) completed its turn.\nSummary: All tests pass."
        );

        let multi = format_session_finish_body("Build", "sess-1", "Line 1\n\nLine 2");
        assert_eq!(
            multi,
            "Session 'Build' (id: sess-1) completed its turn.\nSummary:\nLine 1\n\nLine 2"
        );
    }

    #[test]
    fn turn_end_failure_notice_covers_all_stop_reasons() {
        use super::turn_end_failure_notice;
        use jarvis_core::StopReason;

        assert_eq!(
            turn_end_failure_notice(&StopReason::MaxTokens),
            Some("Stopped: model reached maximum output token limit (MAX_TOKENS).".to_string())
        );
        assert_eq!(
            turn_end_failure_notice(&StopReason::Other("max_steps_reached (100)".to_string())),
            Some("Stopped unexpectedly: max_steps_reached (100)".to_string())
        );
        assert_eq!(turn_end_failure_notice(&StopReason::EndTurn), None);
        assert_eq!(turn_end_failure_notice(&StopReason::ToolUse), None);
        assert_eq!(turn_end_failure_notice(&StopReason::Interrupted), None);
        assert_eq!(turn_end_failure_notice(&StopReason::Error), None);
    }

    #[test]
    fn turn_end_failure_enqueues_urgent_session_failed_event_for_space_bot() {
        use super::{enqueue_space_session_event, turn_end_failure_notice};
        use jarvis_core::{InboxSeverity, StopReason, ThinkingLevel};

        let dir = std::env::temp_dir().join(format!(
            "jarvis-turn-end-fail-{}",
            jarvis_core::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = jarvis_extensions::SessionStore::open(&dir).unwrap();
        let space = store.create_space("Demo").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, "mock", "mock-1", ThinkingLevel::Medium, dir.clone())
            .unwrap();
        let session = store
            .create_session_in_space(
                &space.id,
                None,
                Some("Fix bug".to_string()),
                "mock",
                "mock-1",
                dir.clone(),
            )
            .unwrap();

        let failure_msg =
            turn_end_failure_notice(&StopReason::Other("max_steps_reached (100)".to_string()))
                .expect("expected failure notice");
        let enqueued = enqueue_space_session_event(
            &store,
            &session,
            "session_failed",
            InboxSeverity::Urgent,
            &format!("Session failed: {}", session.title),
            &format!(
                "Session '{}' (id: {}) failed with an error:\n{}",
                session.title, session.id, failure_msg
            ),
            serde_json::json!({ "error": failure_msg }),
        )
        .expect("expected urgent session_failed inbox message for space bot");

        assert_eq!(enqueued.bot_id, bot.id);
        assert_eq!(enqueued.event_type, "session_failed");
        assert_eq!(enqueued.severity, InboxSeverity::Urgent);
        assert!(enqueued.body.contains("Stopped unexpectedly: max_steps_reached (100)"));

        let unread = store.list_bot_inbox_messages(&bot.id, true, 10).unwrap();
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].id, enqueued.id);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_test_schedule(
        kind: ScheduleKind,
        enabled: bool,
        run_count: u64,
        max_runs: Option<u64>,
        paused_by_bot: bool,
    ) -> ScheduledTask {
        let now = Utc.with_ymd_and_hms(2025, 12, 18, 12, 0, 0).unwrap();
        ScheduledTask {
            id: "sched-123".to_string(),
            session_id: "sess-bot".to_string(),
            label: Some("Daily digest".to_string()),
            prompt: "Summarize today's progress.".to_string(),
            kind,
            next_run_at: if enabled { Some(now) } else { None },
            last_run_at: if run_count > 0 { Some(now) } else { None },
            run_count,
            max_runs,
            enabled,
            paused_by_bot,
            severity: InboxSeverity::Urgent,
            created_at: now,
        }
    }

    #[test]
    fn schedule_display_title_uses_trimmed_label_or_falls_back_to_id() {
        let mut task = make_test_schedule(ScheduleKind::Once, true, 0, None, false);
        assert_eq!(schedule_display_title(&task), "Daily digest");

        task.label = Some("   Morning check   ".to_string());
        assert_eq!(schedule_display_title(&task), "Morning check");

        task.label = Some("   ".to_string());
        assert_eq!(schedule_display_title(&task), "sched-123");

        task.label = None;
        assert_eq!(schedule_display_title(&task), "sched-123");
    }

    #[test]
    fn schedule_status_distinguishes_active_paused_and_completed() {
        let active = make_test_schedule(
            ScheduleKind::Interval { interval_secs: 60 },
            true,
            1,
            Some(5),
            false,
        );
        assert_eq!(schedule_status(&active), ScheduleDisplayStatus::Active);
        assert_eq!(schedule_status(&active).label(), "Active");

        let paused_manual = make_test_schedule(
            ScheduleKind::Interval { interval_secs: 60 },
            false,
            2,
            None,
            false,
        );
        assert_eq!(schedule_status(&paused_manual), ScheduleDisplayStatus::Paused);
        assert_eq!(schedule_status(&paused_manual).label(), "Paused");

        let paused_by_bot = make_test_schedule(
            ScheduleKind::Cron {
                expr: "0 9 * * 1-5".to_string(),
                timezone: "local".to_string(),
            },
            false,
            3,
            Some(10),
            true,
        );
        assert_eq!(schedule_status(&paused_by_bot), ScheduleDisplayStatus::Paused);

        let paused_once_unrun = make_test_schedule(ScheduleKind::Once, false, 0, None, true);
        assert_eq!(
            schedule_status(&paused_once_unrun),
            ScheduleDisplayStatus::Paused
        );

        let completed_once = make_test_schedule(ScheduleKind::Once, false, 1, None, false);
        assert_eq!(
            schedule_status(&completed_once),
            ScheduleDisplayStatus::Completed
        );
        assert_eq!(schedule_status(&completed_once).label(), "Completed");

        let completed_max_runs = make_test_schedule(
            ScheduleKind::Interval { interval_secs: 300 },
            false,
            5,
            Some(5),
            false,
        );
        assert_eq!(
            schedule_status(&completed_max_runs),
            ScheduleDisplayStatus::Completed
        );
    }

    #[test]
    fn format_schedule_cadence_formats_once_interval_and_cron() {
        assert_eq!(format_schedule_cadence(&ScheduleKind::Once), "Once");
        assert_eq!(
            format_schedule_cadence(&ScheduleKind::Interval { interval_secs: 45 }),
            "Every 45s"
        );
        assert_eq!(
            format_schedule_cadence(&ScheduleKind::Interval { interval_secs: 300 }),
            "Every 5m"
        );
        assert_eq!(
            format_schedule_cadence(&ScheduleKind::Interval {
                interval_secs: 3600
            }),
            "Every 1h"
        );
        assert_eq!(
            format_schedule_cadence(&ScheduleKind::Interval {
                interval_secs: 86400
            }),
            "Every 1d"
        );
        assert_eq!(format_interval_duration(90), "1m 30s");
        assert_eq!(format_interval_duration(90_061), "1d 1h 1m 1s");
        assert_eq!(
            format_schedule_cadence(&ScheduleKind::Cron {
                expr: "0 9 * * 1-5".to_string(),
                timezone: "local".to_string(),
            }),
            "Cron: 0 9 * * 1-5 (local)"
        );
    }

    #[test]
    fn format_schedule_run_count_handles_bounded_and_unbounded() {
        assert_eq!(format_schedule_run_count(0, None), "0");
        assert_eq!(format_schedule_run_count(7, None), "7");
        assert_eq!(format_schedule_run_count(2, Some(5)), "2 / 5");
        assert_eq!(format_schedule_run_count(5, Some(5)), "5 / 5");
    }

    #[test]
    fn format_schedule_datetime_formats_timestamp_and_none_fallback() {
        let tz = FixedOffset::east_opt(8 * 3600).unwrap();
        let dt = tz.with_ymd_and_hms(2025, 12, 18, 9, 5, 3).unwrap();
        assert_eq!(
            format_schedule_datetime(Some(dt), "—"),
            "2025-12-18 09:05:03"
        );
        assert_eq!(format_schedule_datetime::<FixedOffset>(None, "—"), "—");
        assert_eq!(
            format_schedule_datetime::<FixedOffset>(None, "Never"),
            "Never"
        );
    }

    #[test]
    fn issue_overlay_escape_cancels_edit_before_closing() {
        assert_eq!(
            issue_overlay_escape_outcome(false, false),
            IssueOverlayEscapeOutcome::None
        );
        assert_eq!(
            issue_overlay_escape_outcome(false, true),
            IssueOverlayEscapeOutcome::None
        );
        assert_eq!(
            issue_overlay_escape_outcome(true, true),
            IssueOverlayEscapeOutcome::CancelEdit
        );
        assert_eq!(
            issue_overlay_escape_outcome(true, false),
            IssueOverlayEscapeOutcome::CloseOverlay
        );
    }

    #[test]
    fn format_issue_timestamps_handles_same_day_same_year_prior_year_and_updates() {
        let tz = FixedOffset::east_opt(8 * 3600).unwrap();
        let now = tz.with_ymd_and_hms(2026, 4, 15, 16, 0, 0).unwrap();

        let created_today = tz.with_ymd_and_hms(2026, 4, 15, 9, 5, 0).unwrap();
        assert_eq!(format_issue_datetime(created_today, now), "09:05");
        assert_eq!(
            format_issue_timestamps(created_today, created_today, now),
            "Created 09:05"
        );

        let updated_today = tz.with_ymd_and_hms(2026, 4, 15, 14, 30, 0).unwrap();
        assert_eq!(
            format_issue_timestamps(created_today, updated_today, now),
            "Created 09:05 · Updated 14:30"
        );

        // Updated within the same formatted minute collapses to Created only
        let updated_same_min = tz.with_ymd_and_hms(2026, 4, 15, 9, 5, 45).unwrap();
        assert_eq!(
            format_issue_timestamps(created_today, updated_same_min, now),
            "Created 09:05"
        );

        let earlier_this_year = tz.with_ymd_and_hms(2026, 1, 5, 8, 7, 0).unwrap();
        assert_eq!(format_issue_datetime(earlier_this_year, now), "Jan 5 08:07");
        assert_eq!(
            format_issue_timestamps(earlier_this_year, updated_today, now),
            "Created Jan 5 08:07 · Updated 14:30"
        );

        let prior_year = tz.with_ymd_and_hms(2025, 12, 18, 21, 15, 0).unwrap();
        assert_eq!(format_issue_datetime(prior_year, now), "2025-12-18 21:15");
    }

    #[test]
    fn escape_markdown_inline_preserves_plain_text_and_escapes_syntax() {
        assert_eq!(escape_markdown_inline("Simple title"), "Simple title");
        assert_eq!(
            escape_markdown_inline("Fix #6: foo_bar & *bold* `code`"),
            r"Fix \#6: foo\_bar & \*bold\* \`code\`"
        );
    }

    fn make_test_inbox_message(
        event_type: &str,
        severity: InboxSeverity,
        notified: bool,
        acked: bool,
    ) -> InboxMessage {
        let now = Utc.with_ymd_and_hms(2026, 4, 15, 10, 0, 0).unwrap();
        InboxMessage {
            id: "msg-1".to_string(),
            bot_id: "bot-1".to_string(),
            source: "session_event".to_string(),
            event_type: event_type.to_string(),
            severity,
            title: "Test event".to_string(),
            body: "Event body".to_string(),
            metadata_json: "{}".to_string(),
            created_at: now,
            notified_at: notified.then_some(now),
            acked_at: acked.then_some(now),
        }
    }

    #[test]
    fn format_inbox_policy_helpers_handle_pull_only_durations_and_muted_lists() {
        assert_eq!(format_inbox_digest_interval(0), "Pull-only");
        assert_eq!(format_inbox_digest_interval(30), "Every 30s");
        assert_eq!(format_inbox_digest_interval(60), "Every 1m");
        assert_eq!(format_inbox_digest_interval(5400), "Every 1h 30m");

        assert_eq!(format_inbox_muted_events(&[]), "None");
        assert_eq!(
            format_inbox_muted_events(&["  ".to_string(), "".to_string()]),
            "None"
        );
        assert_eq!(
            format_inbox_muted_events(&[
                "session_created".to_string(),
                "issue_reordered".to_string()
            ]),
            "session_created, issue_reordered"
        );
    }

    #[test]
    fn classify_inbox_waiting_reason_covers_all_delivery_states() {
        let mut settings = BotInboxSettings::default_for("bot-1");
        settings.immediate_min_severity = InboxSeverity::Urgent;
        settings.digest_interval_secs = 60;
        settings.muted_event_types = vec!["session_created".to_string()];

        // Acknowledged always wins
        let acked = make_test_inbox_message("session_failed", InboxSeverity::Urgent, true, true);
        assert_eq!(
            classify_inbox_waiting_reason(&acked, &settings, true, true),
            InboxWaitingReason::Acknowledged
        );
        assert_eq!(InboxWaitingReason::Acknowledged.label(), "Acknowledged");

        // Delivered & awaiting ack wins even if bot is currently paused
        let delivered =
            make_test_inbox_message("session_failed", InboxSeverity::Urgent, true, false);
        assert_eq!(
            classify_inbox_waiting_reason(&delivered, &settings, true, false),
            InboxWaitingReason::DeliveredAwaitingAck
        );
        assert_eq!(
            InboxWaitingReason::DeliveredAwaitingAck.label(),
            "Delivered — awaiting ack"
        );

        // Unnotified while bot is paused
        let unread_urgent =
            make_test_inbox_message("session_failed", InboxSeverity::Urgent, false, false);
        assert_eq!(
            classify_inbox_waiting_reason(&unread_urgent, &settings, true, false),
            InboxWaitingReason::BotPaused
        );
        assert_eq!(InboxWaitingReason::BotPaused.label(), "Bot paused");

        // Muted event type
        let muted_msg =
            make_test_inbox_message("session_created", InboxSeverity::Urgent, false, false);
        assert_eq!(
            classify_inbox_waiting_reason(&muted_msg, &settings, false, false),
            InboxWaitingReason::EventMuted
        );
        assert_eq!(InboxWaitingReason::EventMuted.label(), "Event type muted");

        // Immediate severity when bot is busy vs idle
        assert_eq!(
            classify_inbox_waiting_reason(&unread_urgent, &settings, false, true),
            InboxWaitingReason::QueuedBotBusy
        );
        assert_eq!(
            InboxWaitingReason::QueuedBotBusy.label(),
            "Queued (bot busy)"
        );
        assert_eq!(
            classify_inbox_waiting_reason(&unread_urgent, &settings, false, false),
            InboxWaitingReason::ReadyImmediate
        );

        // Below immediate threshold with digest interval > 0
        let digest_msg =
            make_test_inbox_message("session_finished", InboxSeverity::Info, false, false);
        assert_eq!(
            classify_inbox_waiting_reason(&digest_msg, &settings, false, false),
            InboxWaitingReason::QueuedForDigest
        );
        assert_eq!(
            InboxWaitingReason::QueuedForDigest.label(),
            "Queued for next digest"
        );

        // Below immediate threshold with digest_interval_secs == 0 (pull-only)
        settings.digest_interval_secs = 0;
        assert_eq!(
            classify_inbox_waiting_reason(&digest_msg, &settings, false, false),
            InboxWaitingReason::PullOnlyManualCheck
        );
        assert_eq!(
            InboxWaitingReason::PullOnlyManualCheck.label(),
            "Pull-only (manual check)"
        );
    }

    #[test]
    fn inbox_message_body_preview_keeps_short_bodies_and_truncates_long_ones() {
        let short = "Session finished cleanly.\nAll tests passed.";
        let short_preview = inbox_message_body_preview(short);
        assert!(!short_preview.is_truncated);
        assert_eq!(short_preview.text, short);

        let multiline = "Line 1\nLine 2\nLine 3\nLine 4\nLine 5";
        let multi_preview = inbox_message_body_preview(multiline);
        assert!(multi_preview.is_truncated);
        assert!(multi_preview.text.contains("Line 1"));
        assert!(!multi_preview.text.contains("Line 5"));

        let long_single = "x".repeat(300);
        let long_preview = inbox_message_body_preview(&long_single);
        assert!(long_preview.is_truncated);
        assert!(long_preview.text.chars().count() <= INBOX_BODY_PREVIEW_MAX_CHARS + 5);
    }

    #[test]
    fn settings_tab_order_starts_with_general_and_includes_stats() {
        let expected = [
            (SettingsTab::General, "General"),
            (SettingsTab::Models, "Models"),
            (SettingsTab::SpacesAndProjects, "Spaces & Projects"),
            (SettingsTab::Stats, "Stats"),
        ];
        assert_eq!(SettingsTab::ALL.len(), expected.len());
        assert_eq!(SettingsTab::default(), SettingsTab::General);
        assert_eq!(SettingsTab::General.index(), 0);
        assert_eq!(SettingsTab::from_index(0), SettingsTab::General);

        for (expected_ix, (tab, label)) in expected.iter().enumerate() {
            assert_eq!(SettingsTab::ALL[expected_ix], *tab);
            assert_eq!(tab.index(), expected_ix);
            assert_eq!(SettingsTab::from_index(expected_ix), *tab);
            assert_eq!(tab.label(), *label);
        }
        assert!(SettingsTab::ALL.contains(&SettingsTab::Stats));
        assert_eq!(SettingsTab::from_index(99), SettingsTab::Stats);
    }

    #[test]
    fn bot_settings_tab_index_round_trips() {
        let tabs = [
            BotSettingsTab::General,
            BotSettingsTab::Inbox,
            BotSettingsTab::Schedules,
            BotSettingsTab::InstructionsAndMemory,
            BotSettingsTab::Plugins,
        ];
        for (expected_ix, tab) in tabs.iter().enumerate() {
            assert_eq!(tab.index(), expected_ix);
            assert_eq!(BotSettingsTab::from_index(expected_ix), *tab);
        }
        assert_eq!(BotSettingsTab::from_index(99), BotSettingsTab::Plugins);
        assert_eq!(BotSettingsTab::default(), BotSettingsTab::General);
    }

    #[test]
    fn bot_settings_tab_labels_include_counts_only_when_nonzero() {
        assert_eq!(
            bot_settings_tab_label(BotSettingsTab::General, 3, 2),
            "General"
        );
        assert_eq!(bot_settings_tab_label(BotSettingsTab::Inbox, 0, 2), "Inbox");
        assert_eq!(
            bot_settings_tab_label(BotSettingsTab::Inbox, 3, 2),
            "Inbox (3)"
        );
        assert_eq!(
            bot_settings_tab_label(BotSettingsTab::Schedules, 3, 0),
            "Schedules"
        );
        assert_eq!(
            bot_settings_tab_label(BotSettingsTab::Schedules, 3, 2),
            "Schedules (2)"
        );
        assert_eq!(
            bot_settings_tab_label(BotSettingsTab::InstructionsAndMemory, 3, 2),
            "Instructions & Memory"
        );
    }

    #[test]
    fn toggle_expanded_id_tracks_schedule_prompts_independently() {
        let mut expanded = HashSet::new();
        // Collapsed by default
        assert!(!expanded.contains("sched-1"));
        assert!(!expanded.contains("sched-2"));

        // Expand sched-1
        assert!(toggle_expanded_id(&mut expanded, "sched-1"));
        assert!(expanded.contains("sched-1"));
        assert!(!expanded.contains("sched-2"));

        // Expand sched-2 while sched-1 stays expanded
        assert!(toggle_expanded_id(&mut expanded, "sched-2"));
        assert!(expanded.contains("sched-1"));
        assert!(expanded.contains("sched-2"));

        // Collapse sched-1 only
        assert!(!toggle_expanded_id(&mut expanded, "sched-1"));
        assert!(!expanded.contains("sched-1"));
        assert!(expanded.contains("sched-2"));
    }

    #[test]
    fn bot_agent_md_has_content_distinguishes_blank_and_markdown() {
        assert!(!bot_agent_md_has_content(""));
        assert!(!bot_agent_md_has_content("   \n\t\r\n  "));
        assert!(bot_agent_md_has_content("# Role\n\nManage the space."));
    }

    #[test]
    fn resolve_comment_author_link_handles_live_deleted_and_user_authors() {
        // Live session -> JarvisLink::Session
        assert_eq!(
            resolve_comment_author_link("session", Some("sess-1"), |id| id == "sess-1", |_| false),
            Some(JarvisLink::Session("sess-1".to_string()))
        );
        // Deleted session -> None
        assert_eq!(
            resolve_comment_author_link("session", Some("sess-gone"), |_| false, |_| true),
            None
        );
        // Live bot -> JarvisLink::Bot
        assert_eq!(
            resolve_comment_author_link("bot", Some("bot-1"), |_| false, |id| id == "bot-1"),
            Some(JarvisLink::Bot("bot-1".to_string()))
        );
        // Deleted bot -> None
        assert_eq!(
            resolve_comment_author_link("bot", Some("bot-gone"), |_| true, |_| false),
            None
        );
        // User comment -> always None even with an ID
        assert_eq!(
            resolve_comment_author_link("user", Some("user-1"), |_| true, |_| true),
            None
        );
        // Missing or blank author_id -> None
        assert_eq!(
            resolve_comment_author_link("session", None, |_| true, |_| true),
            None
        );
        assert_eq!(
            resolve_comment_author_link("bot", Some("   "), |_| true, |_| true),
            None
        );
    }

    #[test]
    fn paused_bot_allows_direct_user_turns_but_blocks_unattended_and_autocompact() {
        use super::{
            should_allow_bot_autocompact, should_allow_bot_turn, should_auto_resume_bot_on_turn,
        };

        // Active (unpaused) bot allows both direct user turns and unattended wake-ups
        assert!(should_allow_bot_turn(false, false));
        assert!(should_allow_bot_turn(false, true));
        assert!(should_allow_bot_autocompact(false));
        assert!(!should_auto_resume_bot_on_turn(false, false));
        assert!(!should_auto_resume_bot_on_turn(false, true));

        // Paused bot allows direct user turns (unattended == false) and auto-resumes
        assert!(should_allow_bot_turn(true, false));
        assert!(should_auto_resume_bot_on_turn(true, false));

        // Paused bot blocks automated/background wake-ups (unattended == true) and auto-compaction
        assert!(!should_allow_bot_turn(true, true));
        assert!(!should_allow_bot_autocompact(true));
        assert!(!should_auto_resume_bot_on_turn(true, true));
    }

    #[test]
    fn direct_user_turn_auto_resumes_paused_bot_without_bot_resumed_event() {
        use super::{
            maybe_auto_resume_bot_for_turn, should_allow_bot_turn, should_auto_resume_bot_on_turn,
            SessionStore,
        };

        let now = Utc::now();
        let dir = std::env::temp_dir().join(format!(
            "jarvis_auto_resume_bot_test_{}_{}",
            std::process::id(),
            now.timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir.join("test.db")).unwrap();

        let space = store.create_space("AutoResumeTest").unwrap();
        let bot = store
            .ensure_space_bot(
                &space.id,
                "demo",
                "demo-model",
                jarvis_core::ThinkingLevel::Off,
                dir.clone(),
            )
            .unwrap();

        // Non-paused bot does not auto-resume
        assert!(!should_auto_resume_bot_on_turn(bot.paused, false));
        assert!(maybe_auto_resume_bot_for_turn(&store, &bot, false).is_none());

        // Pause the bot
        let paused_bot = store.set_bot_paused(&bot.id, true, now).unwrap().unwrap();
        assert!(paused_bot.paused);

        // Unattended turn stays blocked and does NOT auto-resume
        assert!(!should_allow_bot_turn(paused_bot.paused, true));
        assert!(!should_auto_resume_bot_on_turn(paused_bot.paused, true));
        assert!(maybe_auto_resume_bot_for_turn(&store, &paused_bot, true).is_none());
        assert!(store.get_bot(&bot.id).unwrap().unwrap().paused);

        // Direct user turn auto-resumes in SQLite without enqueueing `bot_resumed`
        assert!(should_auto_resume_bot_on_turn(paused_bot.paused, false));
        let resumed = maybe_auto_resume_bot_for_turn(&store, &paused_bot, false)
            .expect("direct user turn should auto-resume paused bot");
        assert!(!resumed.paused);
        assert!(!store.get_bot(&bot.id).unwrap().unwrap().paused);

        let inbox = store.list_bot_inbox_messages(&bot.id, true, 20).unwrap();
        assert!(
            inbox.iter().all(|m| m.event_type != "bot_resumed"),
            "auto-resume must not enqueue a redundant bot_resumed inbox event"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paused_bot_still_suspends_inbox_notifications_and_schedules() {
        use super::{should_allow_bot_autocompact, should_allow_bot_turn, SessionStore};

        let now = Utc::now();
        let dir = std::env::temp_dir().join(format!(
            "jarvis_paused_bot_direct_msg_test_{}_{}",
            std::process::id(),
            now.timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir.join("test.db")).unwrap();

        let space = store.create_space("PauseTest").unwrap();
        let bot = store
            .ensure_space_bot(
                &space.id,
                "demo",
                "demo-model",
                jarvis_core::ThinkingLevel::Off,
                dir.clone(),
            )
            .unwrap();

        // Add an active schedule for the bot
        let sched = ScheduledTask {
            id: "sched_pause_test".to_string(),
            session_id: bot.session_id.clone(),
            label: Some("Check status".to_string()),
            prompt: "Run periodic check".to_string(),
            kind: ScheduleKind::Interval { interval_secs: 60 },
            next_run_at: Some(now - chrono::Duration::seconds(5)),
            last_run_at: None,
            run_count: 0,
            max_runs: None,
            enabled: true,
            paused_by_bot: false,
            created_at: now - chrono::Duration::seconds(60),
            severity: InboxSeverity::Urgent,
        };
        store.create_schedule(&sched).unwrap();

        // Pause the bot
        let paused_bot = store.set_bot_paused(&bot.id, true, now).unwrap().unwrap();
        assert!(paused_bot.paused);

        // Direct user turn is allowed while paused
        assert!(should_allow_bot_turn(paused_bot.paused, false));
        // Unattended turn & auto-compaction are suspended while paused
        assert!(!should_allow_bot_turn(paused_bot.paused, true));
        assert!(!should_allow_bot_autocompact(paused_bot.paused));

        // Inbox notifications are still dropped while paused
        let dropped = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "session_failed",
                "test",
                InboxSeverity::Urgent,
                "Failure while paused",
                "Should be dropped",
                "{}",
            )
            .unwrap();
        assert!(dropped.is_none());

        // Schedules are still suspended while paused
        let due = store.claim_due_schedules(now + chrono::Duration::minutes(5)).unwrap();
        assert!(due.is_empty());

        // Bot remains paused (direct user messaging does not unpause it)
        let reloaded = store.get_bot(&bot.id).unwrap().unwrap();
        assert!(reloaded.paused);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn autolink_issue_refs_markdown_rewrites_only_space_qualified_existing_refs() {
        use super::autolink_issue_refs_markdown;
        use std::collections::HashSet;

        let existing: HashSet<i64> = [1, 2, 49, 50].into_iter().collect();

        // Rewrites canonical `#<SpaceName>/N` and legacy `<SpaceName>#N` (case-insensitive) for existing issues.
        let out = autolink_issue_refs_markdown(
            "Depends on #Jarvis/50, #jarvis/1, Jarvis#49 (see JARVIS#2).",
            "Jarvis",
            &existing,
        );
        assert_eq!(
            out,
            "Depends on [#Jarvis/50](jarvis://issue/Jarvis/50), [#jarvis/1](jarvis://issue/Jarvis/1), [Jarvis#49](jarvis://issue/Jarvis/49) (see [JARVIS#2](jarvis://issue/Jarvis/2))."
        );

        // Bare `#N` and GitHub PR/issue references MUST NOT be auto-linked.
        let bare = "PR #49, Closes #1, bare #2, color #123456, #fff";
        assert_eq!(
            autolink_issue_refs_markdown(bare, "Jarvis", &existing),
            bare
        );

        // Non-existent issue numbers, attached identifiers, escaped `\#`, URLs, and other spaces are untouched.
        let missing = "See #Jarvis/999, foo#Jarvis/50, ##Jarvis/50, \\#Jarvis/50, #OtherSpace/1, #Jarvis/50abc, Jarvis#999, OtherSpace#1, MyJarvis#1, and Jarvis#1abc.";
        assert_eq!(
            autolink_issue_refs_markdown(missing, "Jarvis", &existing),
            missing
        );

        // Spaces with whitespace in name are URL-encoded cleanly (both canonical and legacy).
        assert_eq!(
            autolink_issue_refs_markdown("Track #My Space/1 and My Space#2 here.", "My Space", &existing),
            "Track [#My Space/1](jarvis://issue/My%20Space/1) and [My Space#2](jarvis://issue/My%20Space/2) here."
        );

        // Fenced code blocks, inline code, existing Markdown links, and URLs are skipped.
        let complex = concat!(
            "Inline `#Jarvis/50` and [#Jarvis/2](jarvis://issue/Jarvis/2) and ",
            "https://example.com/#Jarvis/50 and https://example.com/Jarvis#1 stay untouched.\n",
            "```rust\n",
            "// #Jarvis/50 and Jarvis#49 inside fenced code block\n",
            "```\n",
            "Outside #Jarvis/50 and Jarvis#49 are linked, but PR #49 is not."
        );
        let expected = concat!(
            "Inline `#Jarvis/50` and [#Jarvis/2](jarvis://issue/Jarvis/2) and ",
            "https://example.com/#Jarvis/50 and https://example.com/Jarvis#1 stay untouched.\n",
            "```rust\n",
            "// #Jarvis/50 and Jarvis#49 inside fenced code block\n",
            "```\n",
            "Outside [#Jarvis/50](jarvis://issue/Jarvis/50) and [Jarvis#49](jarvis://issue/Jarvis/49) are linked, but PR #49 is not."
        );
        assert_eq!(
            autolink_issue_refs_markdown(complex, "Jarvis", &existing),
            expected
        );
    }

    #[test]
    fn autolink_issue_refs_markdown_multi_supports_cross_space_and_prefix_disambiguation() {
        use super::autolink_issue_refs_markdown_multi;
        use std::collections::HashSet;

        let space_issues = vec![
            ("Jarvis".to_string(), [49, 50].into_iter().collect::<HashSet<_>>()),
            (
                "OtherSpace".to_string(),
                [5].into_iter().collect::<HashSet<_>>(),
            ),
            ("My".to_string(), [1].into_iter().collect::<HashSet<_>>()),
            (
                "My Space".to_string(),
                [1].into_iter().collect::<HashSet<_>>(),
            ),
        ];

        let out = autolink_issue_refs_markdown_multi(
            "Link #Jarvis/50, Jarvis#49, #OtherSpace/5, #My Space/1, and #My/1 — but leave PR #49 and #5 alone.",
            &space_issues,
        );
        assert_eq!(
            out,
            "Link [#Jarvis/50](jarvis://issue/Jarvis/50), [Jarvis#49](jarvis://issue/Jarvis/49), [#OtherSpace/5](jarvis://issue/OtherSpace/5), [#My Space/1](jarvis://issue/My%20Space/1), and [#My/1](jarvis://issue/My/1) — but leave PR #49 and #5 alone."
        );
    }

    #[test]
    fn async_subagent_parent_route_and_message_formatting() {
        use super::{
            AsyncSubagentParentRoute, decide_async_subagent_parent_route,
            format_subagent_completion_message,
        };
        use jarvis_core::StopReason;

        // Missing or archived parent -> Ignore
        assert_eq!(
            decide_async_subagent_parent_route(false, false, &StopReason::EndTurn, false),
            AsyncSubagentParentRoute::Ignore
        );
        assert_eq!(
            decide_async_subagent_parent_route(true, true, &StopReason::EndTurn, false),
            AsyncSubagentParentRoute::Ignore
        );
        // Explicitly cancelled subagent -> Ignore
        assert_eq!(
            decide_async_subagent_parent_route(true, false, &StopReason::Interrupted, false),
            AsyncSubagentParentRoute::Ignore
        );
        assert_eq!(
            decide_async_subagent_parent_route(true, false, &StopReason::Interrupted, true),
            AsyncSubagentParentRoute::Ignore
        );
        // Running parent -> EnqueuePending
        assert_eq!(
            decide_async_subagent_parent_route(true, false, &StopReason::EndTurn, true),
            AsyncSubagentParentRoute::EnqueuePending
        );
        assert_eq!(
            decide_async_subagent_parent_route(true, false, &StopReason::Error, true),
            AsyncSubagentParentRoute::EnqueuePending
        );
        // Idle parent -> StartImmediateTurn
        assert_eq!(
            decide_async_subagent_parent_route(true, false, &StopReason::EndTurn, false),
            AsyncSubagentParentRoute::StartImmediateTurn
        );
        assert_eq!(
            decide_async_subagent_parent_route(true, false, &StopReason::Error, false),
            AsyncSubagentParentRoute::StartImmediateTurn
        );

        let completed_msg = format_subagent_completion_message(
            "sub-123",
            "Inspect tests",
            &StopReason::EndTurn,
            3,
            "All 42 tests passed.",
        );
        assert!(completed_msg.contains("Subagent completed"));
        assert!(completed_msg.contains("Inspect tests"));
        assert!(completed_msg.contains("sub-123"));
        assert!(completed_msg.contains("EndTurn"));
        assert!(completed_msg.contains("steps: 3"));
        assert!(completed_msg.contains("All 42 tests passed."));

        let failed_msg = format_subagent_completion_message(
            "sub-456",
            "Build project",
            &StopReason::Error,
            1,
            "provider timeout",
        );
        assert!(failed_msg.contains("Subagent failed"));
        assert!(failed_msg.contains("provider timeout"));

        let empty_msg = format_subagent_completion_message(
            "sub-789",
            "Silent task",
            &StopReason::EndTurn,
            1,
            "   ",
        );
        assert!(empty_msg.contains("(subagent finished without text output)"));
    }
}
