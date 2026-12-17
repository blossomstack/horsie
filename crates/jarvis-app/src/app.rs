use crate::settings::AppSettings;
use crate::timeline::{
    ActivityEntry, AskUserStatus, TimelineItem, build_timeline, tool_call_brief,
};
use base64::Engine as _;
use futures::StreamExt;
use futures::channel::mpsc as futures_mpsc;
use gpui::{
    App, ClipboardEntry, ClipboardItem, Context, Entity, FocusHandle, ImageFormat, KeyBinding,
    KeyDownEvent, MouseButton, MouseDownEvent, ObjectFit, PathPromptOptions, ScrollHandle,
    SharedString, Subscription, Window, actions, div, img, prelude::*, px, rgb, rgba,
};

actions!(
    jarvis,
    [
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
    ]
);
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Enter, Input, InputEvent, InputState, Paste};
use gpui_component::select::{SearchableVec, Select, SelectEvent, SelectItem, SelectState};
use gpui_component::text::TextView;
use gpui_component::{ActiveTheme as _, Icon, IconName, IndexPath, Sizable as _, Theme, ThemeMode};
use jarvis_core::{
    Agent, AgentEvent, AgentRunConfig, ContentBlock, FileAttachment, ImageAttachment, Message,
    ProjectMeta, QuestionAnswer, QuestionOption, QuestionRequest, Role, SessionMeta, SpaceMeta,
    StopReason, ThinkingLevel, ToolCall, ToolResult, is_image_path,
};
use jarvis_extensions::SessionStore;
use jarvis_providers::{
    AnthropicProvider, OpenAiCompatibleProvider, VertexProvider, detect_adc_status,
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

/// Combines all queued pending user messages into a single turn's content blocks so
/// the model reads them together rather than one at a time.
fn combine_pending_messages(messages: Vec<Message>) -> Vec<ContentBlock> {
    let mut texts: Vec<String> = Vec::new();
    let mut attachments: Vec<ContentBlock> = Vec::new();

    for msg in messages {
        for block in msg.content {
            match block {
                ContentBlock::Text { text } => {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        texts.push(trimmed.to_string());
                    }
                }
                other => attachments.push(other),
            }
        }
    }

    let mut combined = Vec::new();
    if !texts.is_empty() {
        combined.push(ContentBlock::Text {
            text: texts.join("\n\n"),
        });
    }
    combined.extend(attachments);
    combined
}

fn model_supports_thinking(provider_id: &str, model_id: &str) -> bool {
    let m = model_id.to_ascii_lowercase();
    match provider_id {
        "vertex" => {
            m.contains("2.5")
                || m.contains("gemini-3")
                || m.contains("gemini-4")
                || m.contains("thinking")
        }
        "anthropic" => {
            m.contains("3-7")
                || m.contains("3.7")
                || m.contains("sonnet-4")
                || m.contains("opus-4")
                || m.contains("4-")
        }
        "openai" => {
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
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut out: String = first.chars().take(max_chars).collect();
    if first.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// Splits markdown into individual paragraphs / fenced code blocks so double-clicking
/// selects just the clicked paragraph or code block rather than the whole message.
fn split_markdown_blocks(text: &str) -> Vec<String> {
    let normalized = text.replace("\r\n", "\n");
    let mut blocks = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut in_fence = false;

    for line in normalized.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if in_fence {
                current.push(line);
                blocks.push(current.join("\n"));
                current.clear();
                in_fence = false;
            } else {
                if !current.is_empty() {
                    blocks.push(current.join("\n"));
                    current.clear();
                }
                current.push(line);
                in_fence = true;
            }
            continue;
        }

        if in_fence {
            current.push(line);
            continue;
        }

        if trimmed.is_empty() {
            if !current.is_empty() {
                blocks.push(current.join("\n"));
                current.clear();
            }
        } else {
            current.push(line);
        }
    }

    if !current.is_empty() {
        blocks.push(current.join("\n"));
    }

    blocks
}

/// Splits user input lines so each non-empty line/paragraph is individually selectable.
fn split_user_paragraphs(text: &str) -> Vec<String> {
    text.replace("\r\n", "\n")
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .map(ToString::to_string)
        .collect()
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
        matches_filter(&format!("{} {}", self.value.0, self.value.1), query)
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
    NewSession,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Vertex,
    OpenAi,
    Anthropic,
    SpacesAndProjects,
    General,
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

#[derive(Default)]
struct SessionRunState {
    is_running: bool,
    cancel_token: Option<CancellationToken>,
    live_thinking: String,
    live_text: String,
    live_running_tool: Option<ToolCall>,
    notices: Vec<(String, bool)>,
    pending_question: Option<QuestionRequest>,
    selected_question_options: HashSet<String>,
    pending_messages: Vec<Message>,
    /// Number of cancelled turns whose stale `Interrupted`/`TurnEnd` events should be ignored
    /// (e.g. when the user sends a new message to dismiss a pending `ask_user` prompt).
    suppressed_interrupts: usize,
}

pub struct JarvisApp {
    agent: Arc<Agent>,
    store: Arc<SessionStore>,
    data_dir: PathBuf,
    runtime: Arc<tokio::runtime::Runtime>,
    vertex_provider: Arc<VertexProvider>,
    openai_provider: Arc<OpenAiCompatibleProvider>,
    anthropic_provider: Arc<AnthropicProvider>,

    // Navigation & Appearance
    active_view: ActiveView,
    settings_tab: SettingsTab,
    theme_mode: String, // "dark" | "light"
    thinking_level: ThinkingLevel,
    archive_retention_days: u32,

    // Spaces, Projects & Session state
    spaces: Vec<SpaceMeta>,
    active_space_id: String,
    space_select: Entity<SelectState<Vec<SpaceOption>>>,
    projects: Vec<ProjectMeta>,
    sessions: Vec<SessionMeta>,
    active_session: Option<SessionMeta>,
    messages: Vec<Message>,

    // New Session draft selectors (in main content area, defaulted from active space)
    new_session_project_select: Entity<SelectState<SearchableVec<ProjectOption>>>,
    new_session_model_select: Entity<SelectState<SearchableVec<ModelOption>>>,
    new_session_thinking_select: Entity<SelectState<Vec<ThinkingOption>>>,
    new_session_error: Option<String>,

    // Per-space default selectors (in Settings -> Spaces & Projects)
    space_default_project_select: Entity<SelectState<SearchableVec<ProjectOption>>>,
    space_default_model_select: Entity<SelectState<SearchableVec<ModelOption>>>,
    space_default_thinking_select: Entity<SelectState<Vec<ThinkingOption>>>,

    // Per-session live run & interactive question state (supports background runs)
    session_runs: HashMap<String, SessionRunState>,
    question_input: Entity<InputState>,

    // Collapsible activity groups AND nested thought/tool panels (collapsed by default)
    expanded_groups: HashSet<String>,
    expanded_items: HashSet<String>,
    // Double-click / triple-click selection + copy feedback
    app_focus_handle: FocusHandle,
    selection_focus_handle: FocusHandle,
    chat_scroll_handle: ScrollHandle,
    selected_message: Option<(String, String)>, // (message_id, plain_text)
    copied_session_id: bool,
    copied_message: Option<(String, &'static str)>, // (timeline_item_id, "text" | "markdown")

    // Composer state (3-line default InputState + inline narrow Select dropdowns)
    composer_input: Entity<InputState>,
    pending_attachments: Vec<PendingAttachment>,
    preview_image: Option<(PathBuf, String)>,
    model_select: Entity<SelectState<SearchableVec<ModelOption>>>,
    thinking_select: Entity<SelectState<Vec<ThinkingOption>>>,
    vertex_discovered_models: Vec<String>,
    vertex_discovery_started: bool,

    // Settings page controls (narrow Select dropdowns instead of redundant Add Model inputs)
    theme_select: Entity<SelectState<Vec<ThemeOption>>>,
    vertex_model_select: Entity<SelectState<SearchableVec<ModelOption>>>,
    openai_model_select: Entity<SelectState<SearchableVec<ModelOption>>>,
    anthropic_model_select: Entity<SelectState<SearchableVec<ModelOption>>>,

    vertex_project_input: Entity<InputState>,
    vertex_location_input: Entity<InputState>,
    vertex_adc_test_status: Option<(String, bool)>,

    openai_base_url_input: Entity<InputState>,
    openai_api_key_input: Entity<InputState>,

    anthropic_base_url_input: Entity<InputState>,
    anthropic_api_key_input: Entity<InputState>,

    new_space_input: Entity<InputState>,
    archive_retention_days_input: Entity<InputState>,
    settings_feedback: Option<String>,

    _subscriptions: Vec<Subscription>,
}

impl JarvisApp {
    pub fn register_keybindings(cx: &mut App) {
        cx.bind_keys([
            KeyBinding::new("ctrl-tab", NextSpace, None),
            KeyBinding::new("ctrl-shift-tab", PrevSpace, None),
            KeyBinding::new("secondary-1", SwitchSpace1, None),
            KeyBinding::new("secondary-2", SwitchSpace2, None),
            KeyBinding::new("secondary-3", SwitchSpace3, None),
            KeyBinding::new("secondary-4", SwitchSpace4, None),
            KeyBinding::new("secondary-5", SwitchSpace5, None),
            KeyBinding::new("secondary-6", SwitchSpace6, None),
            KeyBinding::new("secondary-7", SwitchSpace7, None),
            KeyBinding::new("secondary-8", SwitchSpace8, None),
            KeyBinding::new("secondary-9", SwitchSpace9, None),
        ]);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        agent: Arc<Agent>,
        store: Arc<SessionStore>,
        data_dir: PathBuf,
        runtime: Arc<tokio::runtime::Runtime>,
        vertex_provider: Arc<VertexProvider>,
        openai_provider: Arc<OpenAiCompatibleProvider>,
        anthropic_provider: Arc<AnthropicProvider>,
        initial_theme: String,
        initial_thinking: ThinkingLevel,
        initial_space_id: Option<String>,
        initial_archive_retention_days: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // 3 lines tall by default, grows up to 8 lines
        let composer_input = cx.new(|cx| InputState::new(window, cx).auto_grow(3, 8));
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
        let sessions = store
            .list_sessions_in_space(&active_space_id)
            .unwrap_or_default();
        let active_session = sessions.first().cloned();
        let messages = active_session
            .as_ref()
            .and_then(|s| store.load_messages(&s.id).ok())
            .unwrap_or_default();

        let new_space_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("New space name (e.g. Work, Personal)")
        });

        // Build provider catalog options (for Settings) vs curated Candidate Models (for Sessions)
        let v_catalog = Self::build_vertex_options(&vertex_provider, &[]);
        let oa_catalog = Self::build_openai_options(&openai_provider);
        let an_catalog = Self::build_anthropic_options(&anthropic_provider);
        let candidate_models = Self::build_candidate_model_options(
            &vertex_provider,
            &openai_provider,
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
        let new_session_thinking_select = cx.new(|cx| {
            SelectState::new(thinking_opts.clone(), Some(IndexPath::new(2)), window, cx)
        });

        let space_default_project_select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(project_opts), None, window, cx).searchable(true)
        });
        let space_default_model_select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(candidate_models), None, window, cx)
                .searchable(true)
        });
        let space_default_thinking_select =
            cx.new(|cx| SelectState::new(thinking_opts.clone(), None, window, cx));

        let thinking_ix = thinking_opts
            .iter()
            .position(|o| o.level == initial_thinking)
            .map(IndexPath::new)
            .or(Some(IndexPath::new(2)));
        let thinking_select =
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

        let sub_q = cx.subscribe_in(&question_input, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit_question_answer(window, cx);
            }
        });

        let sub_model = cx.subscribe_in(
            &model_select,
            window,
            |this, _, event: &SelectEvent<SearchableVec<ModelOption>>, _window, cx| {
                if let SelectEvent::Confirm(Some((pid, mid))) = event {
                    if pid == "vertex" {
                        this.vertex_provider.add_model(mid.clone());
                        this.persist_all_settings(cx);
                    }
                    this.switch_provider_and_model(pid, Some(mid.clone()), cx);
                }
            },
        );

        let sub_thinking = cx.subscribe_in(
            &thinking_select,
            window,
            |this, _, event: &SelectEvent<Vec<ThinkingOption>>, _window, cx| {
                if let SelectEvent::Confirm(Some(level)) = event {
                    this.thinking_level = *level;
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

        let mut app = Self {
            agent,
            store,
            data_dir,
            runtime,
            vertex_provider,
            openai_provider,
            anthropic_provider,
            active_view: ActiveView::Chat,
            settings_tab: SettingsTab::Vertex,
            theme_mode: initial_theme,
            thinking_level: initial_thinking,
            archive_retention_days: initial_archive_retention_days,
            spaces,
            active_space_id,
            space_select,
            projects,
            sessions,
            active_session,
            messages,
            new_session_project_select,
            new_session_model_select,
            new_session_thinking_select,
            new_session_error: None,
            space_default_project_select,
            space_default_model_select,
            space_default_thinking_select,
            session_runs: initial_session_runs,
            question_input,
            expanded_groups: HashSet::new(),
            expanded_items: HashSet::new(),
            app_focus_handle: cx.focus_handle(),
            selection_focus_handle: cx.focus_handle(),
            chat_scroll_handle: {
                let handle = ScrollHandle::new();
                handle.scroll_to_bottom();
                handle
            },
            selected_message: None,
            copied_session_id: false,
            copied_message: None,
            composer_input,
            pending_attachments: Vec::new(),
            preview_image: None,
            model_select,
            thinking_select,
            vertex_discovered_models: Vec::new(),
            vertex_discovery_started: false,
            theme_select,
            vertex_model_select,
            openai_model_select,
            anthropic_model_select,
            vertex_project_input,
            vertex_location_input,
            vertex_adc_test_status: None,
            openai_base_url_input,
            openai_api_key_input,
            anthropic_base_url_input,
            anthropic_api_key_input,
            new_space_input,
            archive_retention_days_input,
            settings_feedback: None,
            _subscriptions: vec![
                sub_q,
                sub_archive_retention,
                sub_model,
                sub_thinking,
                sub_theme,
                sub_v_model,
                sub_oa_model,
                sub_an_model,
                sub_space,
                sub_new_space,
                sub_sp_def_proj,
                sub_sp_def_model,
                sub_sp_def_thinking,
                sub_ns_model,
            ],
        };

        app.sync_space_defaults_ui(window, cx);
        app.maybe_start_vertex_discovery(window, cx);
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

    fn build_openai_options(openai_provider: &OpenAiCompatibleProvider) -> Vec<ModelOption> {
        let mut names = openai_provider.current_config().models;
        for preset in OPENAI_CATALOG {
            let s = (*preset).to_string();
            if !names.contains(&s) {
                names.push(s);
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

    /// Returns ONLY the specific candidate models added by the user across providers.
    fn build_candidate_model_options(
        vertex_provider: &VertexProvider,
        openai_provider: &OpenAiCompatibleProvider,
        anthropic_provider: &AnthropicProvider,
    ) -> Vec<ModelOption> {
        let mut all = Vec::new();
        for m in vertex_provider.current_config().models {
            all.push(ModelOption::new("vertex", m));
        }
        for m in openai_provider.current_config().models {
            all.push(ModelOption::new("openai", m));
        }
        for m in anthropic_provider.current_config().models {
            all.push(ModelOption::new("anthropic", m));
        }
        all
    }

    fn sync_model_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let v_catalog =
            Self::build_vertex_options(&self.vertex_provider, &self.vertex_discovered_models);
        let oa_catalog = Self::build_openai_options(&self.openai_provider);
        let an_catalog = Self::build_anthropic_options(&self.anthropic_provider);
        let candidate_models = Self::build_candidate_model_options(
            &self.vertex_provider,
            &self.openai_provider,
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
        self.new_session_model_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(candidate_models.clone()), window, cx);
        });
        self.space_default_model_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(candidate_models), window, cx);
        });
        self.vertex_model_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(v_catalog), window, cx);
        });
        self.openai_model_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(oa_catalog), window, cx);
        });
        self.anthropic_model_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(an_catalog), window, cx);
        });
        self.sync_space_defaults_ui(window, cx);
    }

    fn sync_project_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_projects();
        let opts: Vec<ProjectOption> = self.projects.iter().map(ProjectOption::from_meta).collect();
        self.new_session_project_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(opts.clone()), window, cx);
        });
        self.space_default_project_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(opts), window, cx);
        });
        self.sync_space_defaults_ui(window, cx);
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

    fn open_new_session_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_project_selects(window, cx);
        self.sync_model_select(window, cx);

        let space = self.active_space().cloned();
        let candidates = Self::build_candidate_model_options(
            &self.vertex_provider,
            &self.openai_provider,
            &self.anthropic_provider,
        );

        // Pre-fill New Session selectors from active space defaults
        let proj_ix = space
            .as_ref()
            .and_then(|sp| sp.default_project_id.as_ref())
            .and_then(|pid| self.projects.iter().position(|p| &p.id == pid))
            .or(if self.projects.is_empty() {
                None
            } else {
                Some(0)
            })
            .map(IndexPath::new);
        self.new_session_project_select.update(cx, |state, cx| {
            state.set_selected_index(proj_ix, window, cx);
        });

        let model_ix = space
            .as_ref()
            .and_then(|sp| match (&sp.default_provider_id, &sp.default_model_id) {
                (Some(p), Some(m)) => candidates
                    .iter()
                    .position(|o| &o.value.0 == p && &o.value.1 == m),
                _ => None,
            })
            .or(if candidates.is_empty() { None } else { Some(0) })
            .map(IndexPath::new);
        self.new_session_model_select.update(cx, |state, cx| {
            state.set_selected_index(model_ix, window, cx);
        });

        let default_thinking = space
            .as_ref()
            .and_then(|sp| sp.default_thinking_level)
            .unwrap_or(self.thinking_level);
        let thinking_ix = ThinkingLevel::all()
            .iter()
            .position(|t| *t == default_thinking)
            .map(IndexPath::new)
            .or(Some(IndexPath::new(2)));
        self.new_session_thinking_select.update(cx, |state, cx| {
            state.set_selected_index(thinking_ix, window, cx);
        });

        self.new_session_error = None;
        self.active_view = ActiveView::NewSession;
        cx.notify();
    }

    fn confirm_create_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project_id) = self
            .new_session_project_select
            .read(cx)
            .selected_value()
            .cloned()
        else {
            self.new_session_error =
                Some("Please select a project folder before creating a session.".to_string());
            cx.notify();
            return;
        };

        let Some(project) = self.projects.iter().find(|p| p.id == project_id).cloned() else {
            self.new_session_error = Some("Selected project no longer exists.".to_string());
            cx.notify();
            return;
        };

        let Some((provider_id, model_id)) = self
            .new_session_model_select
            .read(cx)
            .selected_value()
            .cloned()
        else {
            self.new_session_error =
                Some("Please add a candidate model in Settings before creating a session.".to_string());
            cx.notify();
            return;
        };

        if let Some(level) = self
            .new_session_thinking_select
            .read(cx)
            .selected_value()
            .copied()
        {
            self.thinking_level = level;
            let thinking_ix = ThinkingLevel::all()
                .iter()
                .position(|t| *t == level)
                .map(IndexPath::new);
            self.thinking_select.update(cx, |state, cx| {
                state.set_selected_index(thinking_ix, window, cx);
            });
        }

        if let Ok(meta) = self.store.create_session_in_space(
            self.active_space_id.clone(),
            Some(project.id),
            None,
            provider_id,
            model_id,
            project.path,
        ) {
            self.active_session = Some(meta);
            self.active_view = ActiveView::Chat;
            self.new_session_error = None;
            self.messages.clear();
            self.expanded_groups.clear();
            self.expanded_items.clear();
            self.selected_message = None;
            self.refresh_sessions();
            self.sync_model_select(window, cx);
            self.scroll_chat_to_bottom();
            self.composer_input.update(cx, |s, cx| s.focus(window, cx));
            cx.notify();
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
            _ => {}
        }
        self.persist_all_settings(cx);
        self.sync_model_select(window, cx);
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

    fn refresh_sessions(&mut self) {
        self.sessions = self
            .store
            .list_sessions_in_space(&self.active_space_id)
            .unwrap_or_default();
        if let Some(active) = &self.active_session {
            if let Some(updated) = self.sessions.iter().find(|s| s.id == active.id) {
                self.active_session = Some(updated.clone());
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

    fn switch_space(&mut self, space_id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_space_id == space_id {
            return;
        }
        self.active_space_id = space_id;
        self.persist_last_space();
        self.sessions = self
            .store
            .list_sessions_in_space(&self.active_space_id)
            .unwrap_or_default();
        self.active_session = self.sessions.first().cloned();
        self.messages = self
            .active_session
            .as_ref()
            .and_then(|s| self.store.load_messages(&s.id).ok())
            .unwrap_or_default();
        self.expanded_groups.clear();
        self.expanded_items.clear();
        self.selected_message = None;
        self.sync_model_select(window, cx);
        self.sync_space_select(window, cx);
        self.sync_space_defaults_ui(window, cx);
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
            self.active_space_id = space.id.clone();
            self.persist_last_space();
            self.sync_space_select(window, cx);
            self.sync_space_defaults_ui(window, cx);
            self.sessions = self
                .store
                .list_sessions_in_space(&self.active_space_id)
                .unwrap_or_default();
            self.active_session = self.sessions.first().cloned();
            self.messages.clear();
            self.settings_feedback = Some(format!("Created space \"{}\"", space.name));
            cx.notify();
        }
    }

    fn delete_space(&mut self, space_id: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(err) = self.store.delete_space(&space_id) {
            self.settings_feedback = Some(err.to_string());
            cx.notify();
            return;
        }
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
            self.active_session = self.sessions.first().cloned();
            self.messages = self
                .active_session
                .as_ref()
                .and_then(|s| self.store.load_messages(&s.id).ok())
                .unwrap_or_default();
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
                            }
                            app.new_session_error = None;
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
            self.messages = self.store.load_messages(&session_id).unwrap_or_default();
            let pending = self
                .store
                .list_pending_messages(&session_id)
                .unwrap_or_default();
            if !pending.is_empty() || self.session_runs.contains_key(&session_id) {
                self.session_runs
                    .entry(session_id.clone())
                    .or_default()
                    .pending_messages = pending;
            }
            self.active_session = Some(meta);
            self.active_view = ActiveView::Chat;
            self.expanded_groups.clear();
            self.expanded_items.clear();
            self.selected_message = None;
            self.sync_model_select(window, cx);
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
        if self.is_session_running(&session_id) {
            self.interrupt_session_by_id(&session_id, cx);
        }
        self.session_runs.remove(&session_id);
        let _ = self.store.archive_session(&session_id);
        self.refresh_sessions();
        if deleting_active {
            if let Some(first) = self.sessions.first().cloned() {
                self.select_session(first.id, window, cx);
            } else {
                self.active_session = None;
                self.messages.clear();
                cx.notify();
            }
        } else {
            cx.notify();
        }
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

        let settings = AppSettings {
            theme: self.theme_mode.clone(),
            thinking_level: self.thinking_level,
            last_space_id: Some(self.active_space_id.clone()),
            archive_retention_days: self.archive_retention_days,
            vertex: v_cfg,
            openai: oa_cfg,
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

    fn is_chat_at_bottom(&self) -> bool {
        let max_offset = self.chat_scroll_handle.max_offset();
        let offset = self.chat_scroll_handle.offset();
        // In GPUI, offset.y is <= 0 as you scroll down; bottom is offset.y == -max_offset.height.
        (max_offset.height + offset.y) <= px(32.0)
    }

    fn scroll_chat_to_bottom(&self) {
        self.chat_scroll_handle.scroll_to_bottom();
    }

    fn scroll_chat_to_bottom_if_sticky(&self) {
        if self.is_chat_at_bottom() {
            self.chat_scroll_handle.scroll_to_bottom();
        }
    }

    fn start_turn_for_session(
        &mut self,
        session_id: &str,
        content: Vec<ContentBlock>,
        cx: &mut Context<Self>,
    ) {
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

        let cancel = CancellationToken::new();
        let run = self.session_runs.entry(session.id.clone()).or_default();
        run.notices.clear();
        run.live_thinking.clear();
        run.live_text.clear();
        run.live_running_tool = None;
        run.pending_question = None;
        run.selected_question_options.clear();
        run.is_running = true;
        run.cancel_token = Some(cancel.clone());

        let thinking_level = if model_supports_thinking(&session.provider_id, &session.model_id) {
            Some(self.thinking_level)
        } else {
            None
        };

        let config = AgentRunConfig {
            session_id: session.id.clone(),
            provider_id: session.provider_id.clone(),
            model_id: session.model_id.clone(),
            working_dir: session.working_dir.clone(),
            system_prompt: None,
            max_tokens: Some(4096),
            temperature: None,
            thinking_level,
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
            let _ = agent.run_turn(&config, &mut history, content, cancel).await;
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
        let pending = self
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
        let combined = combine_pending_messages(pending);
        if !combined.is_empty() {
            self.start_turn_for_session(session_id, combined, cx);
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

        // If the agent is currently paused waiting on an `ask_user` prompt, sending a new
        // message dismisses/declines that question, collapses it, records a matching ToolResult
        // so provider history stays valid, and immediately starts a new turn with the user's message.
        let dismissed_question = self
            .session_runs
            .get_mut(&session.id)
            .and_then(|r| r.pending_question.take());
        if let Some(req) = dismissed_question {
            if let Some(run) = self.session_runs.get_mut(&session.id) {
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
            self.agent.question_broker.cancel_session(&session.id);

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
                    let _ = self.store.append_message(&session.id, &declined_msg);
                    self.messages.push(declined_msg);
                }
            }

            let mut queued = self
                .store
                .drain_pending_messages(&session.id)
                .unwrap_or_default();
            if let Some(run) = self.session_runs.get_mut(&session.id) {
                run.pending_messages.clear();
            }
            let turn_content = if queued.is_empty() {
                content
            } else {
                queued.push(Message::new(Role::User, content));
                combine_pending_messages(queued)
            };
            self.start_turn_for_session(&session.id, turn_content, cx);
            return;
        }

        let is_running = self.is_session_running(&session.id);
        let has_pending = !self
            .session_runs
            .get(&session.id)
            .map(|r| r.pending_messages.is_empty())
            .unwrap_or(true);

        if is_running || has_pending {
            let pending_msg = Message::new(Role::User, content);
            let _ = self.store.enqueue_pending_message(&session.id, &pending_msg);
            self.session_runs
                .entry(session.id.clone())
                .or_default()
                .pending_messages
                .push(pending_msg);
            if !is_running {
                self.dispatch_pending_messages(&session.id, cx);
            } else {
                self.scroll_chat_to_bottom();
                cx.notify();
            }
        } else {
            self.start_turn_for_session(&session.id, content, cx);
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
            run.selected_question_options.clear();
        }
        self.agent.question_broker.cancel_session(session_id);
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

    fn render_message_copy_bar(
        &self,
        msg_id: &str,
        group_name: SharedString,
        raw_text: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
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

        div()
            .flex()
            .items_center()
            .justify_start()
            .gap_1()
            .opacity(if any_copied { 1.0 } else { 0.0 })
            .group_hover(group_name, |s| s.opacity(1.0))
            .child(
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
                        this.copy_message(id_for_md.clone(), "markdown", raw_for_md.clone(), cx);
                    })),
            )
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

    fn handle_agent_event(&mut self, event: AgentEvent, cx: &mut Context<Self>) {
        let active_id = self.active_session.as_ref().map(|s| s.id.clone());
        let mut should_auto_scroll = false;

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
                }
                if active_id.as_deref() == Some(session_id.as_str()) {
                    if !self.messages.iter().any(|m| m.id == message.id) {
                        self.messages.push(message);
                    }
                    should_auto_scroll = true;
                }
                self.refresh_sessions();
            }
            AgentEvent::ThinkingDelta { session_id, delta } => {
                if active_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll = true;
                }
                let run = self.session_runs.entry(session_id).or_default();
                run.live_thinking.push_str(&delta);
            }
            AgentEvent::TextDelta { session_id, delta } => {
                if active_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll = true;
                }
                let run = self.session_runs.entry(session_id).or_default();
                run.live_text.push_str(&delta);
            }
            AgentEvent::ToolCallStarted { session_id, call } => {
                if active_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll = true;
                }
                let run = self.session_runs.entry(session_id).or_default();
                run.live_running_tool = Some(call);
            }
            AgentEvent::ToolCallFinished { session_id, .. } => {
                if active_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll = true;
                }
                if let Some(run) = self.session_runs.get_mut(&session_id) {
                    run.live_running_tool = None;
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
                if let Some(run) = self.session_runs.get_mut(&session_id) {
                    run.is_running = false;
                    run.cancel_token = None;
                    run.live_running_tool = None;
                }
                self.refresh_sessions();
                if !matches!(stop_reason, StopReason::Interrupted | StopReason::Error) {
                    self.dispatch_pending_messages(&session_id, cx);
                }
            }
            AgentEvent::Error {
                session_id,
                message,
            } => {
                if active_id.as_deref() == Some(session_id.as_str()) {
                    should_auto_scroll = true;
                }
                let run = self.session_runs.entry(session_id).or_default();
                run.notices.push((message, true));
                run.is_running = false;
                run.cancel_token = None;
                run.live_running_tool = None;
            }
        }
        if should_auto_scroll {
            self.scroll_chat_to_bottom_if_sticky();
        }
        cx.notify();
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_id = self.active_session.as_ref().map(|s| s.id.clone());
        let in_settings = self.active_view == ActiveView::Settings;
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
            .child(
                div()
                    .id("session-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(self.sessions.iter().map(|sess| {
                        let is_active =
                            !in_settings && active_id.as_deref() == Some(sess.id.as_str());
                        let sid = sess.id.clone();
                        let sid_del = sess.id.clone();
                        let title = sess.title.clone();
                        let run_state = self.session_runs.get(&sess.id);
                        let is_sess_running =
                            run_state.map(|r| r.is_running).unwrap_or(false);
                        let has_pending_question = run_state
                            .map(|r| r.pending_question.is_some())
                            .unwrap_or(false);
                        let sub = if has_pending_question {
                            format!("{} · Waiting for input", sess.provider_id)
                        } else if is_sess_running {
                            format!("{} · Running…", sess.provider_id)
                        } else {
                            format!("{} · {} msgs", sess.provider_id, sess.message_count)
                        };

                        div()
                            .id(SharedString::from(format!("sess-{}", sess.id)))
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
                            .hover(|s| s.bg(theme.secondary).border_color(theme.border))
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
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(if is_sess_running || has_pending_question {
                                                gpui::Hsla::from(rgb(0xd29922))
                                            } else {
                                                theme.muted_foreground
                                            })
                                            .child(sub),
                                    ),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("del-{}", sess.id)))
                                    .px_1()
                                    .rounded_sm()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .hover(|s| s.text_color(rgb(0xf85149)))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.delete_session(sid_del.clone(), window, cx);
                                    }))
                                    .child(Icon::new(IconName::Close).xsmall()),
                            )
                    })),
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
                                    this.refresh_projects();
                                    this.sync_space_select(window, cx);
                                    ActiveView::Settings
                                };
                                this.settings_feedback = None;
                                cx.notify();
                            })),
                    ),
            )
    }

    fn render_settings_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs = [
            (SettingsTab::Vertex, "Google Vertex AI (ADC)"),
            (SettingsTab::OpenAi, "OpenAI Compatible"),
            (SettingsTab::Anthropic, "Anthropic"),
            (SettingsTab::SpacesAndProjects, "Spaces & Projects"),
            (SettingsTab::General, "General & Appearance"),
        ];
        let theme = cx.theme();

        div()
            .flex_1()
            .h_full()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .px_5()
                    .py_4()
                    .border_b_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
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
                                    .child("Configure providers, credentials, default models, and light/dark appearance"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("save-all-settings-btn")
                                    .primary()
                                    .small()
                                    .label("Save")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.persist_all_settings(cx);
                                    })),
                            )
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
                    .px_5()
                    .py_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .flex()
                    .gap_2()
                    .children(tabs.into_iter().map(|(tab, label)| {
                        let active = self.settings_tab == tab;
                        let btn = Button::new(SharedString::from(format!("stab-{label}")))
                            .small()
                            .label(label);
                        let btn = if active { btn.primary() } else { btn.ghost() };
                        btn.on_click(cx.listener(move |this, _, _, cx| {
                            this.settings_tab = tab;
                            cx.notify();
                        }))
                    })),
            )
            .when_some(self.settings_feedback.clone(), |el, msg| {
                el.child(
                    div()
                        .mx_5()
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
            .child(
                div()
                    .id("settings-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(match self.settings_tab {
                        SettingsTab::Vertex => self.render_vertex_settings(cx).into_any_element(),
                        SettingsTab::OpenAi => self.render_openai_settings(cx).into_any_element(),
                        SettingsTab::Anthropic => {
                            self.render_anthropic_settings(cx).into_any_element()
                        }
                        SettingsTab::SpacesAndProjects => self
                            .render_spaces_and_projects_settings(cx)
                            .into_any_element(),
                        SettingsTab::General => self.render_general_settings(cx).into_any_element(),
                    }),
            )
    }

    fn render_vertex_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let adc_status = detect_adc_status();
        let theme = cx.theme();

        div()
            .max_w(px(640.0))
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
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child("Application Default Credentials (ADC)"),
                            )
                            .child(
                                Button::new("test-adc-btn")
                                    .primary()
                                    .xsmall()
                                    .label("Test ADC Auth")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.test_vertex_adc(cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(adc_status),
                    )
                    .when_some(self.vertex_adc_test_status.clone(), |el, (msg, is_err)| {
                        el.child(
                            div()
                                .p_2()
                                .rounded_sm()
                                .bg(theme.background)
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
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Google Cloud Project ID"),
                    )
                    .child(Input::new(&self.vertex_project_input).small())
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Vertex AI Location (`global` or region like `us-central1`)"),
                    )
                    .child(Input::new(&self.vertex_location_input).small())
                    .child(
                        div()
                            .mt_2()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Add Candidate Model for Sessions (searchable dropdown)"),
                    )
                    .child(
                        div().w(px(300.0)).child(
                            Select::new(&self.vertex_model_select)
                                .small()
                                .menu_width(px(300.0)),
                        ),
                    )
                    .child(self.render_candidate_model_chips(
                        "vertex",
                        self.vertex_provider.current_config().models,
                        cx,
                    )),
            )
    }

    fn render_openai_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        div()
            .max_w(px(640.0))
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Base URL (OpenAI, Ollama, oMLX, OpenRouter…)"),
            )
            .child(Input::new(&self.openai_base_url_input).small())
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("API Key"),
            )
            .child(Input::new(&self.openai_api_key_input).small().mask_toggle())
            .child(
                div()
                    .mt_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Add Candidate Model for Sessions (searchable dropdown)"),
            )
            .child(
                div().w(px(300.0)).child(
                    Select::new(&self.openai_model_select)
                        .small()
                        .menu_width(px(300.0)),
                ),
            )
            .child(self.render_candidate_model_chips(
                "openai",
                self.openai_provider.current_config().models,
                cx,
            ))
    }

    fn render_anthropic_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        div()
            .max_w(px(640.0))
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Base URL"),
            )
            .child(Input::new(&self.anthropic_base_url_input).small())
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Anthropic API Key"),
            )
            .child(
                Input::new(&self.anthropic_api_key_input)
                    .small()
                    .mask_toggle(),
            )
            .child(
                div()
                    .mt_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Add Candidate Model for Sessions (searchable dropdown)"),
            )
            .child(
                div().w(px(300.0)).child(
                    Select::new(&self.anthropic_model_select)
                        .small()
                        .menu_width(px(300.0)),
                ),
            )
            .child(self.render_candidate_model_chips(
                "anthropic",
                self.anthropic_provider.current_config().models,
                cx,
            ))
    }

    fn render_candidate_model_chips(
        &self,
        provider_id: &'static str,
        models: Vec<String>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .mt_1()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Candidate models usable by sessions:"),
            )
            .when(models.is_empty(), |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("None selected yet — pick models from the dropdown above."),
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
                                            this.remove_candidate_model(
                                                provider_id,
                                                &m_rm,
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

        div()
            .max_w(px(640.0))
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
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Default Project"),
                            )
                            .child(
                                div().w(px(300.0)).child(
                                    Select::new(&self.space_default_project_select)
                                        .small()
                                        .menu_width(px(300.0)),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Default Model"),
                            )
                            .child(
                                div().w(px(300.0)).child(
                                    Select::new(&self.space_default_model_select)
                                        .small()
                                        .menu_width(px(300.0)),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Default Thinking Level"),
                            )
                            .child(
                                div().w(px(300.0)).child(
                                    Select::new(&self.space_default_thinking_select)
                                        .small()
                                        .menu_width(px(300.0)),
                                ),
                            ),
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
                        let sp_id_select = sp.id.clone();
                        let sp_id_del = sp.id.clone();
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
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.switch_space(sp_id_select.clone(), window, cx);
                            }))
                            .child(div().text_xs().text_color(theme.foreground).child(label))
                            .when(can_delete_space, |el| {
                                el.child(
                                    Button::new(SharedString::from(format!("del-sp-{}", sp.id)))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Delete)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.delete_space(sp_id_del.clone(), window, cx);
                                        })),
                                )
                            })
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
                                    .child(Input::new(&self.new_space_input).small()),
                            )
                            .child(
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
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child("Projects (Local Folders)"),
                            )
                            .child(
                                Button::new("settings-add-project-btn")
                                    .primary()
                                    .xsmall()
                                    .icon(IconName::FolderOpen)
                                    .label("Add Project")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.pick_new_project(window, cx);
                                    })),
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
                                            .child(name),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(path_str),
                                    ),
                            )
                            .child(
                                Button::new(SharedString::from(format!("del-proj-{}", proj.id)))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Delete)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.delete_project(&proj_id, window, cx);
                                    })),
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
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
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
                                div().w(px(160.0)).child(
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
                            .child("Session Archive"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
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
        window: &mut Window,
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
                                        TextView::markdown(
                                            SharedString::from(format!("tv-{thought_key}")),
                                            thought.clone(),
                                            window,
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
                        let (status_icon_name, status_color) = if tc.running {
                            (IconName::LoaderCircle, rgb(0xd29922))
                        } else if tc.is_error {
                            (IconName::CircleX, rgb(0xf85149))
                        } else if tc.output.is_some() {
                            (IconName::CircleCheck, rgb(0x3fb950))
                        } else {
                            (IconName::Dash, rgb(0x8b949e))
                        };

                        let tool_icon_name = match tc.name.as_str() {
                            "bash" => IconName::SquareTerminal,
                            "read" | "write" | "edit" => IconName::File,
                            "ask_user" => IconName::Info,
                            _ => IconName::Settings2,
                        };

                        let tc_key = format!("tc-{}", tc.id);
                        let tc_open = self.expanded_items.contains(&tc_key);
                        let tc_toggle = tc_key.clone();
                        let brief = tool_call_brief(&tc.name, &tc.arguments);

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
                                    .child(
                                        Icon::new(status_icon_name)
                                            .xsmall()
                                            .text_color(status_color),
                                    )
                                    .child(
                                        Icon::new(tool_icon_name)
                                            .xsmall()
                                            .text_color(theme.muted_foreground),
                                    )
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
                                    ),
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
                                        TextView::markdown(
                                            SharedString::from(format!("tv-in-{tc_key}")),
                                            fenced_in,
                                            window,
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
                                            TextView::markdown(
                                                SharedString::from(format!("tv-out-{tc_key}")),
                                                fenced_out,
                                                window,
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
                        .text_sm()
                        .text_color(theme.foreground)
                        .child(prompt.to_string()),
                )
                .when(!options.is_empty(), |el| {
                    el.child(
                        div()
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
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(desc),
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
                            .text_xs()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(prompt.to_string()),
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

    fn render_new_session_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let space_name = self
            .active_space()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "Default".to_string());

        let selected_model_supports_thinking = self
            .new_session_model_select
            .read(cx)
            .selected_value()
            .map(|(p, m)| model_supports_thinking(p, m))
            .unwrap_or(false);

        div()
            .flex_1()
            .h_full()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                div()
                    .w(px(460.0))
                    .p_5()
                    .rounded_lg()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(theme.foreground)
                                            .child("New Session"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(format!("Space: {space_name}")),
                                    ),
                            )
                            .child(
                                Button::new("cancel-new-session")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Close)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.active_view = ActiveView::Chat;
                                        cx.notify();
                                    })),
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
                                    .child("Project (Required)"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div().flex_1().child(
                                            Select::new(&self.new_session_project_select)
                                                .small()
                                                .menu_width(px(360.0)),
                                        ),
                                    )
                                    .child(
                                        Button::new("ns-add-project-btn")
                                            .ghost()
                                            .small()
                                            .icon(IconName::FolderOpen)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.pick_new_project(window, cx);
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
                                    .child("Model"),
                            )
                            .child(
                                Select::new(&self.new_session_model_select)
                                    .small()
                                    .menu_width(px(380.0)),
                            ),
                    )
                    .when(selected_model_supports_thinking, |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("Thinking Level"),
                                )
                                .child(
                                    Select::new(&self.new_session_thinking_select)
                                        .small()
                                        .menu_width(px(200.0)),
                                ),
                        )
                    })
                    .when_some(self.new_session_error.clone(), |el, err| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(rgb(0xf85149))
                                .child(err),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("confirm-new-session-btn")
                                    .primary()
                                    .small()
                                    .label("Start Session")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm_create_session(window, cx);
                                    })),
                            ),
                    ),
            )
    }

    fn render_chat_view(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_run = self.active_run();
        let is_running = active_run.map(|r| r.is_running).unwrap_or(false);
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
        let pending_question = active_run.and_then(|r| r.pending_question.clone());
        let active_session_id = self.active_session.as_ref().map(|s| s.id.clone());

        let timeline = build_timeline(
            &self.messages,
            live_thinking,
            live_text,
            live_running_tool,
            pending_question.as_ref(),
            notices,
            pending_messages,
        );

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

        let theme = cx.theme().clone();
        let timeline_width = window.viewport_size().width - px(260.0);
        let timeline_side_padding = ((timeline_width - px(760.0)) / 2.0).max(px(48.0));

        div()
            .flex_1()
            .h_full()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                // Minimal Chat Top Bar
                div()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .group("session-title-bar")
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child(header_title),
                                    )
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
            )
            .child(
                // Scrollable Chat Timeline
                div()
                    .id("chat-timeline")
                    .track_scroll(&self.chat_scroll_handle)
                    .track_focus(&self.selection_focus_handle)
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        let key = event.keystroke.key.as_str();
                        let mods = &event.keystroke.modifiers;
                        if let Some((_, text)) = &this.selected_message {
                            if (mods.platform || mods.control) && key == "c" {
                                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                                cx.stop_propagation();
                            } else if key == "escape" {
                                this.selected_message = None;
                                cx.stop_propagation();
                                cx.notify();
                            }
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                            if ev.click_count == 1 && this.selected_message.is_some() {
                                this.selected_message = None;
                                cx.notify();
                            }
                        }),
                    )
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(timeline_side_padding)
                    .py_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .when(self.active_session.is_none(), |el| {
                        el.child(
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
                    .when(self.active_session.is_some() && timeline.is_empty(), |el| {
                        el.child(
                            div()
                                .p_4()
                                .rounded_md()
                                .bg(theme.secondary)
                                .border_1()
                                .border_color(theme.border)
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(
                                    "Start a conversation below. Press Enter to send, Shift+Enter for newline, or ⌘V to paste an image. Pick your model and thinking level directly inside the composer.",
                                ),
                        )
                    })
                    .children(timeline.into_iter().map(|item| match item {
                        TimelineItem::UserMessage {
                            id,
                            message_id,
                            text,
                            images,
                            files,
                            pending,
                        } => {
                            let paragraphs = split_user_paragraphs(&text);
                            let has_text = !text.trim().is_empty();
                            let group_name = SharedString::from(format!("msg-group-{id}"));
                            let sid_for_pending = active_session_id.clone();
                            let mid_for_remove = message_id.clone();
                            let sid_for_send = active_session_id.clone();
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
                                                .bg(theme.secondary)
                                        .when(pending, |el| {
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
                                                            .font_weight(
                                                                gpui::FontWeight::MEDIUM,
                                                            )
                                                            .text_color(gpui::Hsla::from(rgb(
                                                                0xd29922,
                                                            )))
                                                            .child("◌ Pending"),
                                                    )
                                                    .when(!is_running, |el| {
                                                        let sid = sid_for_send.clone();
                                                        el.child(
                                                            Button::new(SharedString::from(
                                                                format!("send-pending-{id}"),
                                                            ))
                                                            .ghost()
                                                            .xsmall()
                                                            .label("Send")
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
                                                                if let Some(ref s) =
                                                                    sid_for_pending
                                                                {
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
                                                    .children(images.into_iter().map(|im| {
                                                        let label = im
                                                            .filename
                                                            .clone()
                                                            .unwrap_or_else(|| "image".into());
                                                        if let Some(path) = im.source_path {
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
                                                                    move |this, _, _, cx| {
                                                                        this.preview_image = Some((
                                                                            preview_path.clone(),
                                                                            preview_label.clone(),
                                                                        ));
                                                                        cx.notify();
                                                                    },
                                                                ))
                                                                .child(
                                                                    img(path)
                                                                        .w(px(140.0))
                                                                        .h(px(100.0))
                                                                        .object_fit(
                                                                            ObjectFit::Cover,
                                                                        ),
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
                                                    .children(files.into_iter().map(|f| {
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
                                        .children(paragraphs.into_iter().enumerate().map(
                                            |(idx, para)| {
                                                let para_id = format!("{id}-p-{idx}");
                                                let is_sel = self
                                                    .selected_message
                                                    .as_ref()
                                                    .map(|(sid, _)| sid == &para_id)
                                                    .unwrap_or(false);
                                                let sel_id = para_id.clone();
                                                let sel_text = para.clone();
                                                div()
                                                    .w_full()
                                                    .px_1()
                                                    .py_0p5()
                                                    .rounded_sm()
                                                    .when(is_sel, |el| el.bg(theme.selection))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                                                            if ev.click_count >= 3 {
                                                                this.selected_message = Some((
                                                                    sel_id.clone(),
                                                                    sel_text.clone(),
                                                                ));
                                                                this.selection_focus_handle
                                                                    .focus(window);
                                                                cx.stop_propagation();
                                                                cx.notify();
                                                            }
                                                        }),
                                                    )
                                                    .text_sm()
                                                    .text_left()
                                                    .text_color(theme.foreground)
                                                    .child(
                                                        TextView::markdown(
                                                            SharedString::from(format!(
                                                                "tv-{para_id}"
                                                            )),
                                                            para,
                                                            window,
                                                            cx,
                                                        )
                                                        .h_auto()
                                                        .w_full()
                                                        .text_left()
                                                        .selectable(true),
                                                    )
                                            },
                                        )),
                                        ),
                                )
                                .when(has_text, |el| {
                                    el.child(self.render_message_copy_bar(
                                        &id,
                                        group_name.clone(),
                                        &text,
                                        cx,
                                    ))
                                })
                                .into_any_element()
                        }

                        TimelineItem::ActivityGroup {
                            id,
                            entries,
                            in_progress,
                            live_status,
                        } => self
                            .render_activity_group(
                                id,
                                &entries,
                                in_progress,
                                live_status.as_deref(),
                                window,
                                cx,
                            )
                            .into_any_element(),

                        TimelineItem::AskUser {
                            id,
                            prompt,
                            options,
                            allow_multiple,
                            allow_freeform,
                            status,
                            ..
                        } => self
                            .render_ask_user_item(
                                id,
                                &prompt,
                                &options,
                                allow_multiple,
                                allow_freeform,
                                &status,
                                cx,
                            )
                            .into_any_element(),

                        TimelineItem::AssistantText { id, text } => {
                            let blocks = split_markdown_blocks(&text);
                            let has_text = !text.trim().is_empty();
                            let group_name = SharedString::from(format!("msg-group-{id}"));
                            div()
                                .group(group_name.clone())
                                .w_full()
                                .flex_shrink_0()
                                .px_1()
                                .py_1()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .children(blocks.into_iter().enumerate().map(|(idx, block)| {
                                    let block_id = format!("{id}-b-{idx}");
                                    let is_sel = self
                                        .selected_message
                                        .as_ref()
                                        .map(|(sid, _)| sid == &block_id)
                                        .unwrap_or(false);
                                    let sel_id = block_id.clone();
                                    let sel_text = block.clone();
                                    div()
                                        .w_full()
                                        .px_1()
                                        .py_0p5()
                                        .rounded_sm()
                                        .when(is_sel, |el| el.bg(theme.selection))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                                                if ev.click_count >= 3 {
                                                    this.selected_message =
                                                        Some((sel_id.clone(), sel_text.clone()));
                                                    this.selection_focus_handle.focus(window);
                                                    cx.stop_propagation();
                                                    cx.notify();
                                                }
                                            }),
                                        )
                                        .text_sm()
                                        .text_color(theme.foreground)
                                        .child(
                                            TextView::markdown(
                                                SharedString::from(format!("tv-{block_id}")),
                                                block,
                                                window,
                                                cx,
                                            )
                                            .h_auto()
                                            .w_full()
                                            .selectable(true),
                                        )
                                }))
                                .when(has_text, |el| {
                                    el.child(self.render_message_copy_bar(
                                        &id,
                                        group_name.clone(),
                                        &text,
                                        cx,
                                    ))
                                })
                                .into_any_element()
                        }

                        TimelineItem::Notice { id, text, is_error } => div()
                            .w_full()
                            .flex_shrink_0()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(theme.secondary)
                            .border_1()
                            .border_color(if is_error {
                                gpui::Hsla::from(rgb(0xf85149))
                            } else {
                                theme.border
                            })
                            .text_xs()
                            .text_color(if is_error {
                                gpui::Hsla::from(rgb(0xf85149))
                            } else {
                                theme.muted_foreground
                            })
                            .child(
                                TextView::markdown(
                                    SharedString::from(format!("tv-{id}")),
                                    text,
                                    window,
                                    cx,
                                )
                                .h_auto()
                                .w_full()
                                .selectable(true),
                            )
                            .into_any_element(),
                    })),
            )
            .child(
                // Unified 3-line Composer Box with integrated icon toolbar at the bottom
                div()
                    .px(timeline_side_padding)
                    .pt_2()
                    .pb_4()
                    .child(
                        div()
                            .rounded_lg()
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .flex_col()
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
                                                                move |this, _, _, cx| {
                                                                    this.preview_image = Some((
                                                                        p_click.clone(),
                                                                        l_click.clone(),
                                                                    ));
                                                                    cx.notify();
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
                                div()
                                    .px_2()
                                    .pt_2()
                                    // Intercept Cmd+V / Ctrl+V Paste action BEFORE InputState::paste
                                    // so clipboard images attach directly without needing Shift.
                                    .capture_action(cx.listener(|this, _: &Paste, _, cx| {
                                        if this.try_paste_image_from_clipboard(cx) {
                                            cx.stop_propagation();
                                        }
                                    }))
                                    // Intercept plain Enter action to send immediately.
                                    .capture_action(cx.listener(
                                        |this, _: &Enter, window, cx| {
                                            this.send_message(window, cx);
                                            cx.stop_propagation();
                                        },
                                    ))
                                    // Shift+Enter inserts a newline.
                                    .capture_key_down(cx.listener(
                                        |this, event: &KeyDownEvent, window, cx| {
                                            if event.keystroke.key.as_str() == "enter"
                                                && event.keystroke.modifiers.shift
                                            {
                                                this.composer_input.update(cx, |s, cx| {
                                                    s.insert("\n", window, cx);
                                                });
                                                cx.stop_propagation();
                                            }
                                        },
                                    ))
                                    .child(Input::new(&self.composer_input).appearance(false)),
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
                                        // Left controls: Attach icon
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
}

impl Render for JarvisApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        div()
            .id("jarvis-app-root")
            .track_focus(&self.app_focus_handle)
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
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.render_sidebar(cx))
            .child(match self.active_view {
                ActiveView::Chat => self.render_chat_view(window, cx).into_any_element(),
                ActiveView::NewSession => self.render_new_session_view(cx).into_any_element(),
                ActiveView::Settings => self.render_settings_page(cx).into_any_element(),
            })
            .when_some(self.preview_image.clone(), |el, (path, filename)| {
                el.child(
                    div()
                        .id("image-preview-backdrop")
                        .absolute()
                        .inset_0()
                        .bg(rgba(0x000000cc))
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .p_6()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.preview_image = None;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .id("image-preview-card")
                                .max_w(px(980.0))
                                .max_h(px(700.0))
                                .p_3()
                                .rounded_lg()
                                .bg(theme.background)
                                .border_1()
                                .border_color(theme.border)
                                .flex()
                                .flex_col()
                                .gap_2()
                                .on_click(|_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(theme.foreground)
                                                .child(filename),
                                        )
                                        .child(
                                            Button::new("close-img-preview")
                                                .ghost()
                                                .small()
                                                .icon(IconName::Close)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.preview_image = None;
                                                    cx.notify();
                                                })),
                                        ),
                                )
                                .child(
                                    img(path)
                                        .max_w(px(940.0))
                                        .max_h(px(620.0))
                                        .object_fit(ObjectFit::Contain),
                                ),
                        ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{combine_pending_messages, markdown_to_plain_text};
    use jarvis_core::{ContentBlock, FileAttachment, Message, Role};

    #[test]
    fn combine_pending_messages_merges_text_and_preserves_attachments() {
        let m1 = Message::user_text("First instruction");
        let mut m2 = Message::new(
            Role::User,
            vec![
                ContentBlock::Text {
                    text: "Second instruction".to_string(),
                },
                ContentBlock::File(FileAttachment {
                    id: "f1".to_string(),
                    filename: "notes.txt".to_string(),
                    media_type: "text/plain".to_string(),
                    size_bytes: 10,
                    text_content: Some("hello".to_string()),
                    data_base64: None,
                    source_path: None,
                }),
            ],
        );
        m2.content.push(ContentBlock::Text {
            text: "Third note".to_string(),
        });

        let combined = combine_pending_messages(vec![m1, m2]);
        assert_eq!(combined.len(), 2);
        match &combined[0] {
            ContentBlock::Text { text } => {
                assert_eq!(text, "First instruction\n\nSecond instruction\n\nThird note");
            }
            other => panic!("expected Text block, got {other:?}"),
        }
        assert!(matches!(&combined[1], ContentBlock::File(f) if f.filename == "notes.txt"));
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
}
