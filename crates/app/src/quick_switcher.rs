use base64::Engine as _;
use futures::channel::mpsc as futures_mpsc;
use gpui::{
    App, ClipboardEntry, Context, Entity, FocusHandle, ImageFormat, KeyBinding, KeyDownEvent,
    ScrollHandle, SharedString, Subscription, Window, actions, div, img, prelude::*, px, rgb, rgba,
};
use crate::bot_avatar::render_bot_avatar;
use gpui_kit::component::input::{Input, InputEvent, InputState, Paste};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _};
use horsie_core::ImageAttachment;
use std::cmp::Reverse;
use std::path::PathBuf;

actions!(
    quick_switcher,
    [
        QuickSwitcherTab,
        QuickSwitcherUp,
        QuickSwitcherDown,
        QuickSwitcherEscape,
        QuickSwitcherConfirm,
        QuickSwitcherInsertMode,
        QuickSwitcherVimG,
        QuickSwitcherJumpBottom,
        QuickSwitcherHalfPageDown,
        QuickSwitcherHalfPageUp,
    ]
);

pub fn register_keybindings(cx: &mut App) {
    cx.bind_keys([
        // Shared shortcuts (Insert & Normal modes)
        KeyBinding::new("tab", QuickSwitcherTab, Some("QuickSwitcher")),
        KeyBinding::new("tab", QuickSwitcherTab, Some("QuickSwitcher && Input")),
        KeyBinding::new("up", QuickSwitcherUp, Some("QuickSwitcher")),
        KeyBinding::new("up", QuickSwitcherUp, Some("QuickSwitcher && Input")),
        KeyBinding::new("ctrl-p", QuickSwitcherUp, Some("QuickSwitcher")),
        KeyBinding::new("ctrl-p", QuickSwitcherUp, Some("QuickSwitcher && Input")),
        KeyBinding::new("down", QuickSwitcherDown, Some("QuickSwitcher")),
        KeyBinding::new("down", QuickSwitcherDown, Some("QuickSwitcher && Input")),
        KeyBinding::new("ctrl-n", QuickSwitcherDown, Some("QuickSwitcher")),
        KeyBinding::new("ctrl-n", QuickSwitcherDown, Some("QuickSwitcher && Input")),
        KeyBinding::new("escape", QuickSwitcherEscape, Some("QuickSwitcher")),
        KeyBinding::new("escape", QuickSwitcherEscape, Some("QuickSwitcher && Input")),
        // Vim Normal-mode shortcuts
        KeyBinding::new("j", QuickSwitcherDown, Some("QuickSwitcherNormal")),
        KeyBinding::new("k", QuickSwitcherUp, Some("QuickSwitcherNormal")),
        KeyBinding::new("g", QuickSwitcherVimG, Some("QuickSwitcherNormal")),
        KeyBinding::new("shift-g", QuickSwitcherJumpBottom, Some("QuickSwitcherNormal")),
        KeyBinding::new("ctrl-d", QuickSwitcherHalfPageDown, Some("QuickSwitcherNormal")),
        KeyBinding::new("ctrl-u", QuickSwitcherHalfPageUp, Some("QuickSwitcherNormal")),
        KeyBinding::new("i", QuickSwitcherInsertMode, Some("QuickSwitcherNormal")),
        KeyBinding::new("a", QuickSwitcherInsertMode, Some("QuickSwitcherNormal")),
        KeyBinding::new("/", QuickSwitcherInsertMode, Some("QuickSwitcherNormal")),
        KeyBinding::new("enter", QuickSwitcherConfirm, Some("QuickSwitcherNormal")),
    ]);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickSwitchKind {
    Space,
    Session,
    Issue,
    Bot,
    Issues,
    Settings,
    Action,
}

impl QuickSwitchKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Space => "Space",
            Self::Session => "Session",
            Self::Issue => "Issue",
            Self::Bot => "Bot",
            Self::Issues => "Issues",
            Self::Settings => "Settings",
            Self::Action => "Action",
        }
    }

    pub fn sort_priority(self) -> u8 {
        match self {
            Self::Session => 0,
            Self::Space => 1,
            Self::Issue => 2,
            Self::Bot => 3,
            Self::Issues => 4,
            Self::Settings => 5,
            Self::Action => 6,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickSettingsTab {
    General,
    ServerConnection,
    NativeAgent,
    ExternalAgents,
    ClassifierAndUtility,
    Spaces,
    Bots,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickSwitchTarget {
    Space { space_id: String },
    Session { space_id: String, session_id: String },
    Issue { space_id: String, issue_id: String },
    Bot { space_id: String, bot_id: String },
    Issues { space_id: String },
    Stats,
    Settings { tab: QuickSettingsTab },
    NewSession,
    NewBot,
    CreateSessionInSpace {
        space_id: String,
        prompt: String,
        images: Vec<ImageAttachment>,
    },
    CreateIssueInSpace {
        space_id: String,
        title: String,
        images: Vec<ImageAttachment>,
    },
    SendMessageToBot {
        space_id: String,
        bot_id: String,
        prompt: String,
        images: Vec<ImageAttachment>,
    },
}

#[derive(Debug, Clone)]
pub struct QuickSwitchItem {
    pub id: String,
    pub kind: QuickSwitchKind,
    pub title: String,
    pub subtitle: String,
    pub is_running: bool,
    pub is_active: bool,
    pub recency_rank: usize,
    pub target: QuickSwitchTarget,
    pub avatar_path: Option<PathBuf>,
    pub fallback_icon: Option<String>,
    title_lower: String,
    combined_lower: String,
}

impl QuickSwitchItem {
    pub fn new(
        id: impl Into<String>,
        kind: QuickSwitchKind,
        title: impl Into<String>,
        subtitle: impl Into<String>,
        is_running: bool,
        is_active: bool,
        recency_rank: usize,
        target: QuickSwitchTarget,
    ) -> Self {
        let id = id.into();
        let title = title.into();
        let subtitle = subtitle.into();
        let title_lower = title.to_lowercase();
        let mut status_terms = Vec::new();
        if is_running {
            status_terms.push("running");
        } else if matches!(kind, QuickSwitchKind::Session | QuickSwitchKind::Bot) {
            status_terms.push("idle");
        }
        if is_active {
            status_terms.push("active");
        }
        let combined_lower = format!(
            "{} {} {} {}",
            title_lower,
            subtitle.to_lowercase(),
            kind.label().to_lowercase(),
            status_terms.join(" ")
        );
        Self {
            id,
            kind,
            title,
            subtitle,
            is_running,
            is_active,
            recency_rank,
            target,
            avatar_path: None,
            fallback_icon: None,
            title_lower,
            combined_lower,
        }
    }

    pub fn with_avatar(
        mut self,
        avatar_path: Option<PathBuf>,
        fallback_icon: impl Into<String>,
    ) -> Self {
        self.avatar_path = avatar_path;
        let fb = fallback_icon.into();
        self.fallback_icon = if fb.trim().is_empty() { None } else { Some(fb) };
        self
    }

    pub fn with_keywords(mut self, keywords: impl AsRef<str>) -> Self {
        let extra = keywords.as_ref().trim().to_lowercase();
        if !extra.is_empty() {
            self.combined_lower.push(' ');
            self.combined_lower.push_str(&extra);
        }
        self
    }
}

/// Filter and rank items using fgrep-style case-insensitive substring matching across
/// space-separated query tokens, with a subsequence fuzzy fallback so partial abbreviations
/// still match while exact/prefix/substring matches always rank highest.
pub fn filter_and_rank_items(items: &[QuickSwitchItem], query: &str) -> Vec<usize> {
    let trimmed = query.trim().to_lowercase();
    if trimmed.is_empty() {
        let mut indices: Vec<usize> = (0..items.len()).collect();
        indices.sort_by_key(|&ix| {
            let item = &items[ix];
            (
                Reverse(item.is_running),
                Reverse(item.is_active),
                item.kind.sort_priority(),
                item.recency_rank,
                ix,
            )
        });
        return indices;
    }

    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let intent = parse_query_intent(&tokens);
    let mut scored: Vec<(i32, usize)> = Vec::new();

    for (ix, item) in items.iter().enumerate() {
        let score = if let Some(ref parsed) = intent {
            score_item_with_intent(item, &trimmed, &tokens, parsed)
        } else {
            score_item(item, &trimmed, &tokens)
        };
        if let Some(score) = score {
            scored.push((score, ix));
        }
    }

    scored.sort_by_key(|&(score, ix)| {
        let item = &items[ix];
        (
            Reverse(score),
            Reverse(item.is_running),
            item.recency_rank,
            ix,
        )
    });

    scored.into_iter().map(|(_, ix)| ix).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IntentKind {
    Space,
    SpaceIssues,
    Issue,
    Session,
    Bot,
    Settings,
}

#[derive(Debug, Clone)]
struct ParsedIntent<'a> {
    kind: IntentKind,
    rest_tokens: Vec<&'a str>,
    rest_query: String,
}

fn parse_query_intent<'a>(tokens: &[&'a str]) -> Option<ParsedIntent<'a>> {
    if tokens.len() >= 2
        && matches!(tokens[0], "space" | "spaces")
        && matches!(tokens[1], "issue" | "issues")
    {
        let rest_tokens = tokens[2..].to_vec();
        let rest_query = rest_tokens.join(" ");
        return Some(ParsedIntent {
            kind: IntentKind::SpaceIssues,
            rest_tokens,
            rest_query,
        });
    }

    let kind = match tokens.first().copied()? {
        "space" | "spaces" => IntentKind::Space,
        "issue" | "issues" => IntentKind::Issue,
        "session" | "sessions" => IntentKind::Session,
        "bot" | "bots" => IntentKind::Bot,
        "setting" | "settings" => IntentKind::Settings,
        _ => return None,
    };

    let rest_tokens = tokens[1..].to_vec();
    let rest_query = rest_tokens.join(" ");
    Some(ParsedIntent {
        kind,
        rest_tokens,
        rest_query,
    })
}

fn intent_kind_boost(intent: IntentKind, kind: QuickSwitchKind, has_rest: bool) -> i32 {
    match (intent, kind) {
        (IntentKind::Space, QuickSwitchKind::Space) => 1200,
        (IntentKind::SpaceIssues, QuickSwitchKind::Issues) => 1300,
        (IntentKind::SpaceIssues, QuickSwitchKind::Issue) => 1200,
        (IntentKind::Issue, QuickSwitchKind::Issues) if !has_rest => 1300,
        (IntentKind::Issue, QuickSwitchKind::Issue) if !has_rest => 1200,
        (IntentKind::Issue, QuickSwitchKind::Issue) => 1300,
        (IntentKind::Issue, QuickSwitchKind::Issues) => 1200,
        (IntentKind::Session, QuickSwitchKind::Session) => 1200,
        (IntentKind::Bot, QuickSwitchKind::Bot) => 1200,
        (IntentKind::Settings, QuickSwitchKind::Settings) => 1200,
        _ => 0,
    }
}

fn score_item_with_intent(
    item: &QuickSwitchItem,
    full_query: &str,
    tokens: &[&str],
    intent: &ParsedIntent<'_>,
) -> Option<i32> {
    let has_rest = !intent.rest_tokens.is_empty();
    let boost = intent_kind_boost(intent.kind, item.kind, has_rest);

    if !has_rest {
        if boost > 0 {
            let active_bonus = if item.is_active { 10 } else { 0 };
            return Some(800 + boost + active_bonus);
        }
        return score_item(item, full_query, tokens);
    }

    if boost > 0 {
        if let Some(rest_score) = score_item(item, &intent.rest_query, &intent.rest_tokens) {
            return Some(boost + rest_score);
        }
    }

    score_item(item, full_query, tokens)
}

fn score_item(item: &QuickSwitchItem, full_query: &str, tokens: &[&str]) -> Option<i32> {
    // 1. Exact / prefix / contiguous substring match on title (highest priority, fgrep-like)
    if item.title_lower == full_query {
        return Some(1000);
    }
    if item.title_lower.starts_with(full_query) {
        return Some(900 - (item.title_lower.len() as i32).min(100));
    }
    if let Some(pos) = item.title_lower.find(full_query) {
        let word_boundary_bonus = if pos == 0
            || item.title_lower.as_bytes()[pos - 1].is_ascii_whitespace()
            || matches!(item.title_lower.as_bytes()[pos - 1], b'-' | b'_' | b'/')
        {
            40
        } else {
            0
        };
        return Some(800 + word_boundary_bonus - (pos as i32).min(100));
    }

    // 2. Multi-token fgrep-style match: every token is a literal substring in title or combined text
    if tokens.iter().all(|tok| item.title_lower.contains(tok)) {
        return Some(700 - (item.title_lower.len() as i32).min(100));
    }
    if tokens.iter().all(|tok| item.combined_lower.contains(tok)) {
        let title_hits = tokens
            .iter()
            .filter(|tok| item.title_lower.contains(**tok))
            .count() as i32;
        return Some(550 + title_hits * 30);
    }

    // 3. Subsequence fuzzy fallback on title (e.g. "mnbr" -> "menu bar")
    if tokens.len() == 1 {
        if let Some(fuzzy_score) = subsequence_score(&item.title_lower, tokens[0]) {
            return Some(300 + fuzzy_score);
        }
    }

    None
}

fn subsequence_score(haystack: &str, needle: &str) -> Option<i32> {
    if needle.is_empty() {
        return Some(0);
    }
    let mut h_chars = haystack.char_indices().peekable();
    let mut first_pos: Option<usize> = None;
    let mut last_pos: usize = 0;
    let mut consecutive_bonus: i32 = 0;
    let mut prev_matched_byte: Option<usize> = None;

    for nc in needle.chars() {
        let mut found = false;
        while let Some((idx, hc)) = h_chars.next() {
            if hc == nc {
                if first_pos.is_none() {
                    first_pos = Some(idx);
                }
                if let Some(prev) = prev_matched_byte {
                    if idx == prev + 1 {
                        consecutive_bonus += 10;
                    }
                }
                prev_matched_byte = Some(idx);
                last_pos = idx;
                found = true;
                break;
            }
        }
        if !found {
            return None;
        }
    }

    let span = (last_pos.saturating_sub(first_pos.unwrap_or(0))) as i32;
    Some(100 + consecutive_bonus - span.min(90))
}

/// Raycast-style 24x24 rounded-square icon badge grouped by item type.
/// Sessions use a light, low-noise tint since there can be many of them.
pub fn render_kind_icon_badge(kind: QuickSwitchKind, is_running: bool) -> impl IntoElement {
    let (bg, fg, icon_el) = match kind {
        QuickSwitchKind::Space => (
            rgba(0xf59e0bf2),
            rgb(0xffffff),
            Icon::new(IconName::Folder).xsmall(),
        ),
        QuickSwitchKind::Session => (
            rgba(0x94a3b82b),
            rgb(0x94a3b8),
            Icon::new(IconName::SquareTerminal).xsmall(),
        ),
        QuickSwitchKind::Issue => (
            rgba(0x10b9812b),
            rgb(0x10b981),
            Icon::new(gpui_kit::assets::IconName::ListTodo).xsmall(),
        ),
        QuickSwitchKind::Bot => (
            rgba(0x8b5cf6f2),
            rgb(0xffffff),
            Icon::new(IconName::Bot).xsmall(),
        ),
        QuickSwitchKind::Issues => (
            rgba(0x10b981f2),
            rgb(0xffffff),
            Icon::new(gpui_kit::assets::IconName::ListTodo).xsmall(),
        ),
        QuickSwitchKind::Settings => (
            rgba(0x3b82f6f2),
            rgb(0xffffff),
            Icon::new(IconName::Settings).xsmall(),
        ),
        QuickSwitchKind::Action => (
            rgba(0xf43f5ef2),
            rgb(0xffffff),
            Icon::new(IconName::Plus).xsmall(),
        ),
    };

    div()
        .relative()
        .w(px(24.0))
        .h(px(24.0))
        .rounded(px(6.0))
        .bg(bg)
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .child(icon_el.text_color(fg))
        .when(is_running, |el| {
            el.child(
                div()
                    .absolute()
                    .bottom(px(-2.0))
                    .right(px(-2.0))
                    .w(px(8.0))
                    .h(px(8.0))
                    .rounded_full()
                    .bg(rgb(0x22c55e))
                    .border_1()
                    .border_color(rgb(0x18181b)),
            )
        })
}

/// Small Raycast-style keycap badge for footer hints.
pub fn render_keycap(label: &'static str, bg: gpui::Hsla, border: gpui::Hsla, fg: gpui::Hsla) -> impl IntoElement {
    div()
        .px(px(5.0))
        .py(px(1.0))
        .rounded(px(4.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_xs()
        .text_color(fg)
        .child(label)
}

/// Number of rows jumped by `Ctrl-d` / `Ctrl-u` half-page navigation in Vim Normal mode.
pub const HALF_PAGE_STEP: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VimMode {
    Insert,
    Normal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VimNavOutcome {
    None,
    Select(usize),
    EnterInsert,
    EnterNormal,
    Confirm,
    Close,
}

/// Pure, testable Vim modal state and navigation logic for the Quick Switcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuickSwitcherVimState {
    mode: VimMode,
    pending_g: bool,
}

impl Default for QuickSwitcherVimState {
    fn default() -> Self {
        Self::new()
    }
}

impl QuickSwitcherVimState {
    pub fn new() -> Self {
        Self {
            mode: VimMode::Insert,
            pending_g: false,
        }
    }

    pub fn mode(&self) -> VimMode {
        self.mode
    }

    pub fn is_normal(&self) -> bool {
        self.mode == VimMode::Normal
    }

    pub fn pending_g(&self) -> bool {
        self.pending_g
    }

    pub fn clear_pending_g(&mut self) -> bool {
        let was_pending = self.pending_g;
        self.pending_g = false;
        was_pending
    }

    pub fn enter_insert(&mut self) -> VimNavOutcome {
        self.mode = VimMode::Insert;
        self.pending_g = false;
        VimNavOutcome::EnterInsert
    }

    pub fn enter_normal(&mut self) -> VimNavOutcome {
        self.mode = VimMode::Normal;
        self.pending_g = false;
        VimNavOutcome::EnterNormal
    }

    /// Handle `Esc` when not in compose mode:
    /// Insert -> Normal; Normal -> Close.
    pub fn on_escape(&mut self) -> VimNavOutcome {
        self.pending_g = false;
        match self.mode {
            VimMode::Insert => {
                self.mode = VimMode::Normal;
                VimNavOutcome::EnterNormal
            }
            VimMode::Normal => VimNavOutcome::Close,
        }
    }

    /// Move selection up/down by `delta` with wrap-around (for `j`/`k`/`Up`/`Down`/`Ctrl-n`/`Ctrl-p`).
    pub fn on_step(&mut self, selected: usize, item_count: usize, delta: isize) -> VimNavOutcome {
        self.pending_g = false;
        if item_count == 0 {
            return VimNavOutcome::None;
        }
        let clamped = selected.min(item_count - 1) as isize;
        let next = (clamped + delta).rem_euclid(item_count as isize) as usize;
        VimNavOutcome::Select(next)
    }

    /// Handle `g` in Normal mode (`gg` jumps to top).
    pub fn on_g(&mut self, item_count: usize) -> VimNavOutcome {
        if self.mode != VimMode::Normal {
            return VimNavOutcome::None;
        }
        if self.pending_g {
            self.pending_g = false;
            if item_count == 0 {
                VimNavOutcome::None
            } else {
                VimNavOutcome::Select(0)
            }
        } else {
            self.pending_g = true;
            VimNavOutcome::None
        }
    }

    /// Handle `G` (`shift-g`) in Normal mode (jumps to bottom).
    pub fn on_jump_bottom(&mut self, item_count: usize) -> VimNavOutcome {
        self.pending_g = false;
        if self.mode != VimMode::Normal || item_count == 0 {
            return VimNavOutcome::None;
        }
        VimNavOutcome::Select(item_count - 1)
    }

    /// Handle `Ctrl-d` in Normal mode (half-page down, clamped to bottom).
    pub fn on_half_page_down(&mut self, selected: usize, item_count: usize) -> VimNavOutcome {
        self.pending_g = false;
        if self.mode != VimMode::Normal || item_count == 0 {
            return VimNavOutcome::None;
        }
        let next = selected
            .min(item_count - 1)
            .saturating_add(HALF_PAGE_STEP)
            .min(item_count - 1);
        VimNavOutcome::Select(next)
    }

    /// Handle `Ctrl-u` in Normal mode (half-page up, clamped to top).
    pub fn on_half_page_up(&mut self, selected: usize, item_count: usize) -> VimNavOutcome {
        self.pending_g = false;
        if self.mode != VimMode::Normal || item_count == 0 {
            return VimNavOutcome::None;
        }
        let next = selected.min(item_count - 1).saturating_sub(HALF_PAGE_STEP);
        VimNavOutcome::Select(next)
    }

    /// Handle `Enter` in Normal mode (confirm/open current selection).
    pub fn on_confirm(&mut self, item_count: usize) -> VimNavOutcome {
        self.pending_g = false;
        if self.mode != VimMode::Normal || item_count == 0 {
            return VimNavOutcome::None;
        }
        VimNavOutcome::Confirm
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ComposeMode {
    Space {
        space_id: String,
        space_name: String,
    },
    Issue {
        space_id: String,
        space_name: String,
    },
    Bot {
        space_id: String,
        bot_id: String,
        bot_name: String,
    },
}

impl ComposeMode {
    fn from_item(item: &QuickSwitchItem) -> Option<Self> {
        match &item.target {
            QuickSwitchTarget::Space { space_id } => Some(Self::Space {
                space_id: space_id.clone(),
                space_name: item.title.clone(),
            }),
            QuickSwitchTarget::Issues { space_id } => {
                let space_name = item
                    .title
                    .strip_prefix("Issues — ")
                    .unwrap_or(&item.title)
                    .to_string();
                Some(Self::Issue {
                    space_id: space_id.clone(),
                    space_name,
                })
            }
            QuickSwitchTarget::Bot { space_id, bot_id } => Some(Self::Bot {
                space_id: space_id.clone(),
                bot_id: bot_id.clone(),
                bot_name: item.title.clone(),
            }),
            _ => None,
        }
    }

    fn placeholder(&self) -> String {
        match self {
            Self::Space { space_name, .. } => {
                format!("New in {space_name}… Enter for session, Shift+Enter for issue")
            }
            Self::Issue { space_name, .. } => {
                format!("New issue in {space_name}… type issue contents and press Enter")
            }
            Self::Bot { bot_name, .. } => {
                format!("Message {bot_name}… press Enter to send")
            }
        }
    }

    fn tab_hint_label(&self) -> &'static str {
        match self {
            Self::Space { .. } => "New",
            Self::Issue { .. } => "New Issue",
            Self::Bot { .. } => "Message",
        }
    }

    fn into_submit_target(
        self,
        text: String,
        images: Vec<ImageAttachment>,
        shift: bool,
    ) -> QuickSwitchTarget {
        match self {
            Self::Space { space_id, .. } => {
                if shift {
                    QuickSwitchTarget::CreateIssueInSpace {
                        space_id,
                        title: text,
                        images,
                    }
                } else {
                    QuickSwitchTarget::CreateSessionInSpace {
                        space_id,
                        prompt: text,
                        images,
                    }
                }
            }
            Self::Issue { space_id, .. } => QuickSwitchTarget::CreateIssueInSpace {
                space_id,
                title: text,
                images,
            },
            Self::Bot {
                space_id, bot_id, ..
            } => QuickSwitchTarget::SendMessageToBot {
                space_id,
                bot_id,
                prompt: text,
                images,
            },
        }
    }
}

fn compose_target_for_selection(
    items: &[QuickSwitchItem],
    filtered: &[usize],
    selected: usize,
) -> Option<ComposeMode> {
    if filtered.is_empty() {
        return None;
    }
    let sel = selected.min(filtered.len() - 1);
    let item = items.get(*filtered.get(sel)?)?;
    ComposeMode::from_item(item)
}

fn try_enter_compose(
    compose_mode: &mut Option<ComposeMode>,
    vim: &mut QuickSwitcherVimState,
    target: Option<ComposeMode>,
) -> Option<ComposeMode> {
    if compose_mode.is_some() {
        return None;
    }
    let mode = target?;
    *compose_mode = Some(mode.clone());
    vim.enter_insert();
    Some(mode)
}

fn exit_compose(
    compose_mode: &mut Option<ComposeMode>,
    vim: &mut QuickSwitcherVimState,
) -> bool {
    if compose_mode.take().is_some() {
        vim.enter_insert();
        true
    } else {
        false
    }
}

/// Standalone floating Quick Switcher window (shown by global hotkey or menu bar
/// without unhiding the main Horsie window).
pub struct QuickSwitcherWindow {
    focus_handle: FocusHandle,
    input: Entity<InputState>,
    vim: QuickSwitcherVimState,
    items: Vec<QuickSwitchItem>,
    filtered: Vec<usize>,
    selected: usize,
    scroll_handle: ScrollHandle,
    hotkey_hint: String,
    data_dir: PathBuf,
    select_tx: futures_mpsc::UnboundedSender<QuickSwitchTarget>,
    compose_mode: Option<ComposeMode>,
    pasted_images: Vec<ImageAttachment>,
    was_activated: bool,
    _subscriptions: Vec<Subscription>,
}

impl QuickSwitcherWindow {
    pub fn new(
        items: Vec<QuickSwitchItem>,
        hotkey_hint: String,
        data_dir: PathBuf,
        select_tx: futures_mpsc::UnboundedSender<QuickSwitchTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Type to search spaces, sessions, issues, bots, settings…")
        });
        input.update(cx, |state, cx| state.focus(window, cx));

        let filtered = filter_and_rank_items(&items, "");

        let sub_input = cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Focus => {
                    if this.vim.is_normal() {
                        this.vim.enter_insert();
                        cx.notify();
                    }
                }
                InputEvent::Change => {
                    if this.compose_mode.is_none() {
                        let query = this.input.read(cx).value().to_string();
                        this.filtered = filter_and_rank_items(&this.items, &query);
                        this.selected = 0;
                        this.scroll_handle.scroll_to_item(0);
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { shift, .. } => {
                    if let Some(mode) = this.compose_mode.clone() {
                        let text = this.input.read(cx).value().trim().to_string();
                        let images = std::mem::take(&mut this.pasted_images);
                        let target = mode.into_submit_target(text, images, *shift);
                        let _ = this.select_tx.unbounded_send(target);
                        window.remove_window();
                    } else if !this.filtered.is_empty() {
                        let sel = this.selected.min(this.filtered.len() - 1);
                        this.activate_row(sel, window);
                    }
                }
                _ => {}
            },
        );

        let sub_activation = cx.observe_window_activation(window, |this, window, _cx| {
            if window.is_window_active() {
                this.was_activated = true;
            } else if this.was_activated {
                window.remove_window();
            }
        });

        Self {
            focus_handle,
            input,
            vim: QuickSwitcherVimState::new(),
            items,
            filtered,
            selected: 0,
            scroll_handle: ScrollHandle::new(),
            hotkey_hint,
            data_dir,
            select_tx,
            compose_mode: None,
            pasted_images: Vec::new(),
            was_activated: window.is_window_active(),
            _subscriptions: vec![sub_input, sub_activation],
        }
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
                let id = horsie_core::new_id();
                let filename = crate::paste_staging::PasteStaging::pasted_filename(&id, ext);
                // Staged outside the attachments tree, for the composer preview only; the bytes
                // travel inline and the server stores its own copy per session.
                let source_path = crate::paste_staging::PasteStaging::new(&self.data_dir)
                    .stage(&id, &filename, bytes);
                let img_att = ImageAttachment {
                    id,
                    media_type: media_type.to_string(),
                    data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
                    filename: Some(filename),
                    source_path,
                };
                self.pasted_images.push(img_att);
                attached = true;
            }
        }
        if attached {
            cx.notify();
        }
        attached
    }

    fn selected_compose_target(&self) -> Option<ComposeMode> {
        compose_target_for_selection(&self.items, &self.filtered, self.selected)
    }

    fn clear_pasted_images(&mut self) {
        let staging = crate::paste_staging::PasteStaging::new(&self.data_dir);
        for img in self.pasted_images.drain(..) {
            if let Some(path) = img.source_path {
                staging.discard(&path);
            }
        }
    }

    fn enter_compose_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let target = self.selected_compose_target();
        let Some(mode) = try_enter_compose(&mut self.compose_mode, &mut self.vim, target) else {
            return false;
        };
        let placeholder = mode.placeholder();
        self.clear_pasted_images();
        self.input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.set_placeholder(placeholder, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
        true
    }

    fn exit_compose_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        exit_compose(&mut self.compose_mode, &mut self.vim);
        self.clear_pasted_images();
        self.input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.set_placeholder(
                "Type to search spaces, sessions, issues, bots, settings…",
                window,
                cx,
            );
            input.focus(window, cx);
        });
        self.filtered = filter_and_rank_items(&self.items, "");
        self.selected = 0;
        self.scroll_handle.scroll_to_item(0);
        cx.notify();
    }

    fn enter_insert_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.vim.enter_insert();
        self.input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn enter_normal_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.vim.enter_normal();
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn select_index(&mut self, next: usize, cx: &mut Context<Self>) {
        if self.filtered.is_empty() {
            return;
        }
        let clamped = next.min(self.filtered.len() - 1);
        self.selected = clamped;
        self.scroll_handle.scroll_to_item(clamped);
        cx.notify();
    }

    fn apply_vim_outcome(
        &mut self,
        outcome: VimNavOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match outcome {
            VimNavOutcome::None => {
                cx.notify();
            }
            VimNavOutcome::Select(next) => {
                self.select_index(next, cx);
            }
            VimNavOutcome::EnterInsert => {
                self.enter_insert_mode(window, cx);
            }
            VimNavOutcome::EnterNormal => {
                self.enter_normal_mode(window, cx);
            }
            VimNavOutcome::Confirm => {
                if !self.filtered.is_empty() {
                    let sel = self.selected.min(self.filtered.len() - 1);
                    self.activate_row(sel, window);
                }
            }
            VimNavOutcome::Close => {
                window.remove_window();
            }
        }
    }

    fn activate_row(&mut self, row_ix: usize, window: &mut Window) {
        let Some(&item_ix) = self.filtered.get(row_ix) else {
            return;
        };
        let Some(target) = self.items.get(item_ix).map(|i| i.target.clone()) else {
            return;
        };
        let _ = self.select_tx.unbounded_send(target);
        window.remove_window();
    }
}

impl Render for QuickSwitcherWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let filtered_count = self.filtered.len();
        let selected_ix = self.selected.min(filtered_count.saturating_sub(1));
        let selected_compose = self.selected_compose_target();
        let is_normal_mode = self.vim.is_normal() && self.compose_mode.is_none();
        let pending_g = self.vim.pending_g();
        let key_ctx = if is_normal_mode {
            "QuickSwitcher QuickSwitcherNormal"
        } else {
            "QuickSwitcher"
        };

        div()
            .id("floating-quick-switcher-root")
            .track_focus(&self.focus_handle)
            .key_context(key_ctx)
            .size_full()
            .bg(theme.popover)
            .text_color(theme.foreground)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .overflow_hidden()
            .capture_action(cx.listener(|this, _: &Paste, _, cx| {
                if this.compose_mode.is_some() && this.try_paste_image_from_clipboard(cx) {
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(|this, _: &KeyDownEvent, _, cx| {
                if this.vim.is_normal() && this.vim.clear_pending_g() {
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcherEscape, window, cx| {
                if this.compose_mode.is_some() {
                    this.exit_compose_mode(window, cx);
                } else {
                    let outcome = this.vim.on_escape();
                    this.apply_vim_outcome(outcome, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcherTab, window, cx| {
                if this.compose_mode.is_none() {
                    this.enter_compose_mode(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcherDown, window, cx| {
                if this.compose_mode.is_none() {
                    let outcome = this.vim.on_step(this.selected, this.filtered.len(), 1);
                    this.apply_vim_outcome(outcome, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcherUp, window, cx| {
                if this.compose_mode.is_none() {
                    let outcome = this.vim.on_step(this.selected, this.filtered.len(), -1);
                    this.apply_vim_outcome(outcome, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcherVimG, window, cx| {
                if this.compose_mode.is_none() {
                    let outcome = this.vim.on_g(this.filtered.len());
                    this.apply_vim_outcome(outcome, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcherJumpBottom, window, cx| {
                if this.compose_mode.is_none() {
                    let outcome = this.vim.on_jump_bottom(this.filtered.len());
                    this.apply_vim_outcome(outcome, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcherHalfPageDown, window, cx| {
                if this.compose_mode.is_none() {
                    let outcome = this.vim.on_half_page_down(this.selected, this.filtered.len());
                    this.apply_vim_outcome(outcome, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcherHalfPageUp, window, cx| {
                if this.compose_mode.is_none() {
                    let outcome = this.vim.on_half_page_up(this.selected, this.filtered.len());
                    this.apply_vim_outcome(outcome, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcherInsertMode, window, cx| {
                if this.compose_mode.is_none() {
                    let outcome = this.vim.enter_insert();
                    this.apply_vim_outcome(outcome, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcherConfirm, window, cx| {
                if this.compose_mode.is_none() {
                    let outcome = this.vim.on_confirm(this.filtered.len());
                    this.apply_vim_outcome(outcome, window, cx);
                }
            }))
            .child(
                div()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .gap_3()
                    .when(self.compose_mode.is_none(), |el| {
                        el.child(
                            img("icons/ti.svg")
                                .w(px(20.0))
                                .h(px(20.0))
                                .rounded(px(5.0))
                                .flex_shrink_0(),
                        )
                    })
                    .when_some(self.compose_mode.clone(), |el, mode| {
                        let (bg, icon_el, label) = match mode {
                            ComposeMode::Space { space_name, .. } => (
                                rgba(0xf59e0bf2),
                                Icon::new(IconName::Folder).xsmall(),
                                format!("New in {space_name}"),
                            ),
                            ComposeMode::Issue { space_name, .. } => (
                                rgba(0x10b981f2),
                                Icon::new(gpui_kit::assets::IconName::ListTodo).xsmall(),
                                format!("New issue in {space_name}"),
                            ),
                            ComposeMode::Bot { bot_name, .. } => (
                                rgba(0x8b5cf6f2),
                                Icon::new(IconName::Bot).xsmall(),
                                format!("Message {bot_name}"),
                            ),
                        };
                        el.child(
                            div()
                                .px_2()
                                .py(px(3.0))
                                .rounded(px(6.0))
                                .bg(bg)
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(rgb(0xffffff))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(icon_el)
                                .child(label),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.input).appearance(false)),
                    )
                    .when(self.compose_mode.is_none(), |el| {
                        let (bg, border, fg, label) = if is_normal_mode {
                            (
                                rgba(0x22c55e24),
                                rgba(0x22c55e48),
                                rgb(0x4ade80),
                                if pending_g { "NORMAL · g" } else { "NORMAL" },
                            )
                        } else {
                            (
                                rgba(0x3b82f620),
                                rgba(0x3b82f640),
                                rgb(0x60a5fa),
                                "INSERT",
                            )
                        };
                        el.child(
                            div()
                                .id("fqs-vim-mode-badge")
                                .cursor_pointer()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(bg)
                                .border_1()
                                .border_color(border)
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(fg)
                                .flex_shrink_0()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if this.vim.is_normal() {
                                        this.enter_insert_mode(window, cx);
                                    } else {
                                        this.enter_normal_mode(window, cx);
                                    }
                                }))
                                .child(label),
                        )
                    }),
            )
            .when_some(self.compose_mode.clone(), |el, mode| {
                let (kind, heading, detail_1, detail_2) = match mode {
                    ComposeMode::Space { space_name, .. } => (
                        QuickSwitchKind::Space,
                        format!("Create a new session or issue in “{space_name}”"),
                        "Enter starts a session with this space's default model and thinking settings.",
                        "Shift+Enter creates a new issue in this space. Press Esc to go back.",
                    ),
                    ComposeMode::Issue { space_name, .. } => (
                        QuickSwitchKind::Issues,
                        format!("Create a new issue in “{space_name}”"),
                        "Adds the issue to this space's Todo column.",
                        "Press Enter to create, or Esc to go back.",
                    ),
                    ComposeMode::Bot { bot_name, .. } => (
                        QuickSwitchKind::Bot,
                        format!("Send a message to “{bot_name}”"),
                        "Dispatches immediately to this bot's session (or queues if busy).",
                        "Press Enter to send, or Esc to go back.",
                    ),
                };
                el.child(
                    div()
                        .flex_1()
                        .p_6()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .items_center()
                        .gap_2()
                        .text_center()
                        .child(render_kind_icon_badge(kind, false))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(heading),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(detail_1),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(detail_2),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(crate::platform_ui::shortcut(
                                    "Paste screenshots or images with ⌘V to attach them.",
                                    "Paste screenshots or images with Ctrl+V to attach them.",
                                )),
                        )
                        .when(!self.pasted_images.is_empty(), |el| {
                            el.child(
                                div()
                                    .mt_2()
                                    .flex()
                                    .flex_wrap()
                                    .justify_center()
                                    .gap_2()
                                    .children(self.pasted_images.iter().enumerate().map(
                                        |(idx, att)| {
                                            let label = att
                                                .filename
                                                .clone()
                                                .unwrap_or_else(|| "image".to_string());
                                            div()
                                                .id(SharedString::from(format!(
                                                    "fqs-img-chip-{}",
                                                    att.id
                                                )))
                                                .px_2()
                                                .py_1()
                                                .rounded(px(6.0))
                                                .bg(theme.secondary)
                                                .border_1()
                                                .border_color(theme.border)
                                                .flex()
                                                .items_center()
                                                .gap_1p5()
                                                .when_some(att.source_path.clone(), |el, path| {
                                                    el.child(
                                                        img(path)
                                                            .w(px(28.0))
                                                            .h(px(28.0))
                                                            .rounded(px(4.0)),
                                                    )
                                                })
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.foreground)
                                                        .max_w(px(120.0))
                                                        .truncate()
                                                        .child(label),
                                                )
                                                .child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "fqs-img-rm-{}",
                                                            att.id
                                                        )))
                                                        .cursor_pointer()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .hover(|s| s.text_color(theme.foreground))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                if idx < this.pasted_images.len() {
                                                                    let removed = this.pasted_images.remove(idx);
                                                                    if let Some(path) = removed.source_path {
                                                                        crate::paste_staging::PasteStaging::new(
                                                                            &this.data_dir,
                                                                        )
                                                                        .discard(&path);
                                                                    }
                                                                    cx.notify();
                                                                }
                                                            },
                                                        ))
                                                        .child("×"),
                                                )
                                        },
                                    )),
                            )
                        }),
                )
            })
            .when(self.compose_mode.is_none(), |el| {
                el.child(
                    div()
                        .px_4()
                        .pt_2()
                        .pb_1()
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child("Results"),
                )
                .child(
                    div()
                        .id("floating-quick-switcher-results")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll_handle)
                        .px_2()
                        .pb_2()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .when(filtered_count == 0, |el| {
                            el.child(
                                div()
                                    .py_8()
                                    .px_4()
                                    .text_center()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child("No matching spaces, sessions, bots, or settings."),
                            )
                        })
                        .children(self.filtered.iter().enumerate().map(|(row_ix, &item_ix)| {
                            let item = &self.items[item_ix];
                            let is_selected = row_ix == selected_ix;
                            let is_space = item.kind == QuickSwitchKind::Space;
                            let is_issues = item.kind == QuickSwitchKind::Issues;
                            let is_bot = item.kind == QuickSwitchKind::Bot;
                            div()
                                .id(SharedString::from(format!("fqs-row-{}", item.id)))
                                .px_2()
                                .py(px(7.0))
                                .rounded(px(8.0))
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .when(is_selected, |el| el.bg(theme.secondary))
                                .hover(|s| s.bg(theme.secondary))
                                .on_mouse_move(cx.listener(move |this, _, _, cx| {
                                    if this.selected != row_ix {
                                        this.selected = row_ix;
                                        cx.notify();
                                    }
                                }))
                                .on_click(cx.listener(move |this, _, window, _cx| {
                                    this.activate_row(row_ix, window);
                                }))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_3()
                                        .min_w_0()
                                        .flex_1()
                                        .child(
                                            if (is_space || is_bot)
                                                && (item.avatar_path.is_some()
                                                    || item.fallback_icon.is_some())
                                            {
                                                let fallback = item
                                                    .fallback_icon
                                                    .as_deref()
                                                    .unwrap_or("🤖");
                                                div()
                                                    .relative()
                                                    .w(px(24.0))
                                                    .h(px(24.0))
                                                    .flex_shrink_0()
                                                    .child(render_bot_avatar(
                                                        SharedString::from(format!(
                                                            "fqs-avatar-{}",
                                                            item.id
                                                        )),
                                                        item.avatar_path.clone(),
                                                        fallback,
                                                        24.0,
                                                        theme.border.into(),
                                                        theme.secondary.into(),
                                                        theme.foreground.into(),
                                                    ))
                                                    .when(item.is_running, |el| {
                                                        el.child(
                                                            div()
                                                                .absolute()
                                                                .bottom(px(-2.0))
                                                                .right(px(-2.0))
                                                                .w(px(8.0))
                                                                .h(px(8.0))
                                                                .rounded_full()
                                                                .bg(rgb(0x22c55e))
                                                                .border_1()
                                                                .border_color(rgb(0x18181b)),
                                                        )
                                                    })
                                                    .into_any_element()
                                            } else {
                                                render_kind_icon_badge(item.kind, item.is_running)
                                                    .into_any_element()
                                            },
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_baseline()
                                                .gap_2()
                                                .min_w_0()
                                                .flex_1()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(theme.foreground)
                                                        .flex_shrink_0()
                                                        .max_w(px(300.0))
                                                        .truncate()
                                                        .child(item.title.clone()),
                                                )
                                                .when(!item.subtitle.is_empty(), |el| {
                                                    el.child(
                                                        div()
                                                            .text_sm()
                                                            .text_color(theme.muted_foreground)
                                                            .min_w_0()
                                                            .truncate()
                                                            .child(item.subtitle.clone()),
                                                    )
                                                }),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .flex_shrink_0()
                                        .when(item.is_running, |el| {
                                            el.child(
                                                div()
                                                    .px(px(6.0))
                                                    .py(px(1.0))
                                                    .rounded(px(4.0))
                                                    .bg(rgba(0x22c55e26))
                                                    .text_xs()
                                                    .text_color(rgb(0x4ade80))
                                                    .child("Running"),
                                            )
                                        })
                                        .when(item.is_active, |el| {
                                            el.child(
                                                div()
                                                    .px(px(6.0))
                                                    .py(px(1.0))
                                                    .rounded(px(4.0))
                                                    .bg(rgba(0x3b82f626))
                                                    .text_xs()
                                                    .text_color(rgb(0x60a5fa))
                                                    .child("Active"),
                                            )
                                        })
                                        .when(is_space && is_selected, |el| {
                                            el.child(
                                                div()
                                                    .px(px(6.0))
                                                    .py(px(1.0))
                                                    .rounded(px(4.0))
                                                    .bg(rgba(0xf59e0b26))
                                                    .text_xs()
                                                    .text_color(rgb(0xfbbf24))
                                                    .child("⇥ New"),
                                            )
                                        })
                                        .when(is_issues && is_selected, |el| {
                                            el.child(
                                                div()
                                                    .px(px(6.0))
                                                    .py(px(1.0))
                                                    .rounded(px(4.0))
                                                    .bg(rgba(0x10b98126))
                                                    .text_xs()
                                                    .text_color(rgb(0x34d399))
                                                    .child("⇥ New Issue"),
                                            )
                                        })
                                        .when(is_bot && is_selected, |el| {
                                            el.child(
                                                div()
                                                    .px(px(6.0))
                                                    .py(px(1.0))
                                                    .rounded(px(4.0))
                                                    .bg(rgba(0x8b5cf626))
                                                    .text_xs()
                                                    .text_color(rgb(0xa78bfa))
                                                    .child("⇥ Message"),
                                            )
                                        })
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(item.kind.label()),
                                        ),
                                )
                        })),
                )
            })
            .child(
                div()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .bg(theme.secondary)
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                img("icons/ti.svg")
                                    .w(px(14.0))
                                    .h(px(14.0))
                                    .rounded(px(3.0)),
                            )
                            .child(match &self.compose_mode {
                                Some(ComposeMode::Space { space_name, .. }) => {
                                    format!("New in {space_name}")
                                }
                                Some(ComposeMode::Issue { space_name, .. }) => {
                                    format!("New issue in {space_name}")
                                }
                                Some(ComposeMode::Bot { bot_name, .. }) => {
                                    format!("Message {bot_name}")
                                }
                                None => format!(
                                    "{filtered_count} result{} · {}",
                                    if filtered_count == 1 { "" } else { "s" },
                                    self.hotkey_hint
                                ),
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .when_some(self.compose_mode.clone(), |el, mode| match mode {
                                ComposeMode::Space { .. } => el
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .text_color(theme.foreground)
                                            .child("New Session")
                                            .child(render_keycap(
                                                "↵",
                                                theme.background,
                                                theme.border,
                                                theme.muted_foreground,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .text_color(theme.foreground)
                                            .child("New Issue")
                                            .child(render_keycap(
                                                "⇧↵",
                                                theme.background,
                                                theme.border,
                                                theme.muted_foreground,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child("Back")
                                            .child(render_keycap(
                                                "Esc",
                                                theme.background,
                                                theme.border,
                                                theme.muted_foreground,
                                            )),
                                    ),
                                ComposeMode::Issue { .. } => el
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .text_color(theme.foreground)
                                            .child("Create Issue")
                                            .child(render_keycap(
                                                "↵",
                                                theme.background,
                                                theme.border,
                                                theme.muted_foreground,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child("Back")
                                            .child(render_keycap(
                                                "Esc",
                                                theme.background,
                                                theme.border,
                                                theme.muted_foreground,
                                            )),
                                    ),
                                ComposeMode::Bot { .. } => el
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .text_color(theme.foreground)
                                            .child("Send Message")
                                            .child(render_keycap(
                                                "↵",
                                                theme.background,
                                                theme.border,
                                                theme.muted_foreground,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child("Back")
                                            .child(render_keycap(
                                                "Esc",
                                                theme.background,
                                                theme.border,
                                                theme.muted_foreground,
                                            )),
                                    ),
                            })
                            .when(self.compose_mode.is_none(), |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .text_color(theme.foreground)
                                        .child("Open")
                                        .child(render_keycap(
                                            "↵",
                                            theme.background,
                                            theme.border,
                                            theme.muted_foreground,
                                        )),
                                )
                                .when_some(selected_compose.clone(), |el, mode| {
                                    let label = mode.tab_hint_label();
                                    el.child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child(label)
                                            .child(render_keycap(
                                                "⇥",
                                                theme.background,
                                                theme.border,
                                                theme.muted_foreground,
                                            )),
                                    )
                                })
                                .when(is_normal_mode, |el| {
                                    el.child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child("Move")
                                            .child(render_keycap(
                                                "j/k",
                                                theme.background,
                                                theme.border,
                                                theme.muted_foreground,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child("Search")
                                            .child(render_keycap(
                                                "i",
                                                theme.background,
                                                theme.border,
                                                theme.muted_foreground,
                                            )),
                                    )
                                })
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(if is_normal_mode { "Close" } else { "Normal" })
                                        .child(render_keycap(
                                            "Esc",
                                            theme.background,
                                            theme.border,
                                            theme.muted_foreground,
                                        )),
                                )
                            }),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_items() -> Vec<QuickSwitchItem> {
        vec![
            QuickSwitchItem::new(
                "space-work",
                QuickSwitchKind::Space,
                "Work",
                "Space · 3 sessions",
                false,
                true,
                0,
                QuickSwitchTarget::Space {
                    space_id: "work".into(),
                },
            ),
            QuickSwitchItem::new(
                "sess-1",
                QuickSwitchKind::Session,
                "Fix login timeout bug",
                "Work · backend",
                true,
                false,
                1,
                QuickSwitchTarget::Session {
                    space_id: "work".into(),
                    session_id: "s1".into(),
                },
            ),
            QuickSwitchItem::new(
                "sess-2",
                QuickSwitchKind::Session,
                "Ti menu bar feature",
                "Personal · ti",
                false,
                false,
                2,
                QuickSwitchTarget::Session {
                    space_id: "personal".into(),
                    session_id: "s2".into(),
                },
            ),
            QuickSwitchItem::new(
                "bot-1",
                QuickSwitchKind::Bot,
                "Daily Standup Digest",
                "Work · Bot",
                false,
                false,
                3,
                QuickSwitchTarget::Bot {
                    space_id: "work".into(),
                    bot_id: "b1".into(),
                },
            ),
            QuickSwitchItem::new(
                "settings-models",
                QuickSwitchKind::Settings,
                "Settings — Models & Providers",
                "Configure API keys and models",
                false,
                false,
                4,
                QuickSwitchTarget::Settings {
                    tab: QuickSettingsTab::NativeAgent,
                },
            ),
        ]
    }

    #[test]
    fn quick_switcher_matches_settings_bots_tab() {
        let mut items = sample_items();
        items.push(QuickSwitchItem::new(
            "settings:bots",
            QuickSwitchKind::Settings,
            "Settings — Bots",
            "Configure bots across all spaces",
            false,
            false,
            5,
            QuickSwitchTarget::Settings {
                tab: QuickSettingsTab::Bots,
            },
        ));
        let res = filter_and_rank_items(&items, "settings bots");
        assert!(!res.is_empty());
        assert_eq!(items[res[0]].id, "settings:bots");
        assert_eq!(
            items[res[0]].target,
            QuickSwitchTarget::Settings {
                tab: QuickSettingsTab::Bots
            }
        );
    }

    #[test]
    fn empty_query_prioritizes_running_sessions_and_active_items() {
        let items = sample_items();
        let res = filter_and_rank_items(&items, "");
        assert_eq!(items[res[0]].id, "sess-1");
        assert_eq!(items[res[1]].id, "space-work");
    }

    #[test]
    fn fgrep_case_insensitive_substring_matches_title() {
        let items = sample_items();
        let res = filter_and_rank_items(&items, "LOGIN");
        assert_eq!(res.len(), 1);
        assert_eq!(items[res[0]].id, "sess-1");
    }

    #[test]
    fn multi_token_matches_across_title_and_space_subtitle() {
        let items = sample_items();
        let res = filter_and_rank_items(&items, "work digest");
        assert_eq!(res.len(), 1);
        assert_eq!(items[res[0]].id, "bot-1");
    }

    #[test]
    fn matches_settings_by_keywords() {
        let items = sample_items();
        let res = filter_and_rank_items(&items, "settings models");
        assert_eq!(res.len(), 1);
        assert_eq!(items[res[0]].id, "settings-models");
    }

    #[test]
    fn subsequence_fuzzy_fallback_matches_abbreviations() {
        let items = sample_items();
        let res = filter_and_rank_items(&items, "mnbr");
        assert!(!res.is_empty());
        assert_eq!(items[res[0]].id, "sess-2");
    }

    #[test]
    fn non_matching_query_returns_empty() {
        let items = sample_items();
        let res = filter_and_rank_items(&items, "zzzz_no_match");
        assert!(res.is_empty());
    }

    #[test]
    fn filters_by_running_and_issue_status_keywords() {
        let mut items = sample_items();
        items.push(
            QuickSwitchItem::new(
                "issue-todo",
                QuickSwitchKind::Issue,
                "Add export button",
                "Work · Todo",
                false,
                false,
                5,
                QuickSwitchTarget::Issue {
                    space_id: "work".into(),
                    issue_id: "i1".into(),
                },
            )
            .with_keywords("todo open backlog"),
        );
        items.push(
            QuickSwitchItem::new(
                "issue-wip",
                QuickSwitchKind::Issue,
                "Refactor auth middleware",
                "Work · In Progress",
                false,
                false,
                6,
                QuickSwitchTarget::Issue {
                    space_id: "work".into(),
                    issue_id: "i2".into(),
                },
            )
            .with_keywords("in progress in_progress wip work in progress"),
        );

        let running = filter_and_rank_items(&items, "running");
        assert_eq!(running.len(), 1);
        assert_eq!(items[running[0]].id, "sess-1");

        let running_sess = filter_and_rank_items(&items, "running session");
        assert_eq!(running_sess.len(), 1);
        assert_eq!(items[running_sess[0]].id, "sess-1");

        let todo = filter_and_rank_items(&items, "todo issue");
        assert_eq!(todo.len(), 1);
        assert_eq!(items[todo[0]].id, "issue-todo");

        let wip = filter_and_rank_items(&items, "work in progress");
        assert_eq!(wip.len(), 1);
        assert_eq!(items[wip[0]].id, "issue-wip");

        let wip_short = filter_and_rank_items(&items, "wip");
        assert_eq!(wip_short.len(), 1);
        assert_eq!(items[wip_short[0]].id, "issue-wip");
    }

    fn intent_ranking_items() -> Vec<QuickSwitchItem> {
        vec![
            QuickSwitchItem::new(
                "space-ti",
                QuickSwitchKind::Space,
                "Ti",
                "Space · 2 sessions · 2 issues · 1 bot",
                false,
                true,
                0,
                QuickSwitchTarget::Space {
                    space_id: "ti".into(),
                },
            ),
            QuickSwitchItem::new(
                "space-work",
                QuickSwitchKind::Space,
                "Work",
                "Space · 1 session · 1 issue · 0 bots",
                false,
                false,
                1,
                QuickSwitchTarget::Space {
                    space_id: "work".into(),
                },
            ),
            QuickSwitchItem::new(
                "sess-space-login",
                QuickSwitchKind::Session,
                "Space login notes",
                "Ti",
                true,
                false,
                2,
                QuickSwitchTarget::Session {
                    space_id: "ti".into(),
                    session_id: "s-login".into(),
                },
            ),
            QuickSwitchItem::new(
                "sess-refactor",
                QuickSwitchKind::Session,
                "Refactor billing pipeline",
                "Work",
                false,
                false,
                3,
                QuickSwitchTarget::Session {
                    space_id: "work".into(),
                    session_id: "s-refactor".into(),
                },
            ),
            QuickSwitchItem::new(
                "sess-issue-login",
                QuickSwitchKind::Session,
                "Issue login debugging",
                "Work",
                false,
                false,
                4,
                QuickSwitchTarget::Session {
                    space_id: "work".into(),
                    session_id: "s-iss-login".into(),
                },
            ),
            QuickSwitchItem::new(
                "issue-login",
                QuickSwitchKind::Issue,
                "#12 Fix login flow",
                "Ti · Todo",
                false,
                false,
                5,
                QuickSwitchTarget::Issue {
                    space_id: "ti".into(),
                    issue_id: "i-12".into(),
                },
            )
            .with_keywords("#12 Ti#12 todo open backlog"),
            QuickSwitchItem::new(
                "issue-50",
                QuickSwitchKind::Issue,
                "#50 Refactor auth middleware",
                "Work · In Progress",
                false,
                false,
                6,
                QuickSwitchTarget::Issue {
                    space_id: "work".into(),
                    issue_id: "i-50".into(),
                },
            )
            .with_keywords("#50 Work#50 in progress in_progress wip"),
            QuickSwitchItem::new(
                "issues-ti",
                QuickSwitchKind::Issues,
                "Issues — Ti",
                "Kanban board in Ti",
                false,
                false,
                7,
                QuickSwitchTarget::Issues {
                    space_id: "ti".into(),
                },
            ),
            QuickSwitchItem::new(
                "issues-work",
                QuickSwitchKind::Issues,
                "Issues — Work",
                "Kanban board in Work",
                false,
                false,
                8,
                QuickSwitchTarget::Issues {
                    space_id: "work".into(),
                },
            ),
            QuickSwitchItem::new(
                "bot-maintainer",
                QuickSwitchKind::Bot,
                "Project Maintainer",
                "Ti",
                false,
                false,
                9,
                QuickSwitchTarget::Bot {
                    space_id: "ti".into(),
                    bot_id: "b-maint".into(),
                },
            ),
            QuickSwitchItem::new(
                "sess-bot-maintainer",
                QuickSwitchKind::Session,
                "Bot maintainer prompt tuning",
                "Ti",
                false,
                false,
                10,
                QuickSwitchTarget::Session {
                    space_id: "ti".into(),
                    session_id: "s-bot-maint".into(),
                },
            ),
            QuickSwitchItem::new(
                "settings-models",
                QuickSwitchKind::Settings,
                "Settings — Models & Providers",
                "Configure API keys and models",
                false,
                false,
                11,
                QuickSwitchTarget::Settings {
                    tab: QuickSettingsTab::NativeAgent,
                },
            ),
            QuickSwitchItem::new(
                "sess-settings-models",
                QuickSwitchKind::Session,
                "Settings models migration",
                "Work",
                false,
                false,
                12,
                QuickSwitchTarget::Session {
                    space_id: "work".into(),
                    session_id: "s-set-mod".into(),
                },
            ),
        ]
    }

    #[test]
    fn space_intent_ranks_spaces_above_sessions_containing_space() {
        let items = intent_ranking_items();
        for query in ["space", "spaces", "SPACE"] {
            let res = filter_and_rank_items(&items, query);
            assert!(res.len() >= 2, "query={query}");
            assert_eq!(items[res[0]].id, "space-ti", "query={query}");
            assert_eq!(items[res[1]].id, "space-work", "query={query}");
        }
    }

    #[test]
    fn issue_and_space_issue_intents_rank_boards_and_issues_at_top() {
        let items = intent_ranking_items();
        for query in ["issue", "issues", "space issue", "space issues"] {
            let res = filter_and_rank_items(&items, query);
            assert!(res.len() >= 4, "query={query}");
            let top4: Vec<&str> = res[..4].iter().map(|&ix| items[ix].id.as_str()).collect();
            assert_eq!(
                top4,
                vec!["issues-ti", "issues-work", "issue-login", "issue-50"],
                "query={query}"
            );
        }
    }

    #[test]
    fn issue_with_query_ranks_matching_issues_above_sessions() {
        let items = intent_ranking_items();

        let login_res = filter_and_rank_items(&items, "issue login");
        assert!(!login_res.is_empty());
        assert_eq!(items[login_res[0]].id, "issue-login");

        let plural_login_res = filter_and_rank_items(&items, "issues login");
        assert!(!plural_login_res.is_empty());
        assert_eq!(items[plural_login_res[0]].id, "issue-login");

        let num_res = filter_and_rank_items(&items, "issue 50");
        assert!(!num_res.is_empty());
        assert_eq!(items[num_res[0]].id, "issue-50");

        let hash_num_res = filter_and_rank_items(&items, "issue #50");
        assert!(!hash_num_res.is_empty());
        assert_eq!(items[hash_num_res[0]].id, "issue-50");
    }

    #[test]
    fn session_bot_and_settings_intents_prioritize_matching_kind() {
        let items = intent_ranking_items();

        let sess_res = filter_and_rank_items(&items, "session refactor");
        assert!(!sess_res.is_empty());
        assert_eq!(items[sess_res[0]].id, "sess-refactor");

        let bot_res = filter_and_rank_items(&items, "bot");
        assert!(!bot_res.is_empty());
        assert_eq!(items[bot_res[0]].id, "bot-maintainer");

        let bot_maint_res = filter_and_rank_items(&items, "bot maintainer");
        assert!(!bot_maint_res.is_empty());
        assert_eq!(items[bot_maint_res[0]].id, "bot-maintainer");

        let settings_res = filter_and_rank_items(&items, "settings models");
        assert!(!settings_res.is_empty());
        assert_eq!(items[settings_res[0]].id, "settings-models");

        let setting_res = filter_and_rank_items(&items, "setting");
        assert!(!setting_res.is_empty());
        assert_eq!(items[setting_res[0]].id, "settings-models");
    }

    #[test]
    fn non_prefixed_queries_preserve_normal_title_ranking() {
        let items = intent_ranking_items();
        let res = filter_and_rank_items(&items, "login");
        assert!(res.len() >= 3);
        // "Space login notes" has "login" at byte 6 vs "#12 Fix login flow" at byte 8.
        // Normal query should preserve exact substring position scoring without kind boosting.
        assert_eq!(items[res[0]].id, "sess-space-login");
        // Exact prefix match on "ti" should put Space "Ti" first
        let j_res = filter_and_rank_items(&items, "ti");
        assert_eq!(items[j_res[0]].id, "space-ti");
    }

    #[test]
    fn vim_starts_in_insert_mode_and_esc_transitions_then_closes() {
        let mut vim = QuickSwitcherVimState::new();
        assert_eq!(vim.mode(), VimMode::Insert);
        assert!(!vim.is_normal());
        assert!(!vim.pending_g());

        // Esc in Insert -> Normal
        assert_eq!(vim.on_escape(), VimNavOutcome::EnterNormal);
        assert_eq!(vim.mode(), VimMode::Normal);
        assert!(vim.is_normal());

        // Esc in Normal -> Close
        assert_eq!(vim.on_escape(), VimNavOutcome::Close);
    }

    #[test]
    fn vim_insert_and_normal_mode_switching_clears_pending_g() {
        let mut vim = QuickSwitcherVimState::new();
        vim.enter_normal();
        assert_eq!(vim.on_g(10), VimNavOutcome::None);
        assert!(vim.pending_g());

        // Returning to Insert mode clears pending_g
        assert_eq!(vim.enter_insert(), VimNavOutcome::EnterInsert);
        assert_eq!(vim.mode(), VimMode::Insert);
        assert!(!vim.pending_g());

        // Re-entering Normal mode
        assert_eq!(vim.enter_normal(), VimNavOutcome::EnterNormal);
        assert_eq!(vim.mode(), VimMode::Normal);
        assert!(!vim.pending_g());
    }

    #[test]
    fn vim_step_wraps_and_handles_empty_list() {
        let mut vim = QuickSwitcherVimState::new();
        vim.enter_normal();

        // Empty list
        assert_eq!(vim.on_step(0, 0, 1), VimNavOutcome::None);
        assert_eq!(vim.on_step(0, 0, -1), VimNavOutcome::None);

        // Down / j wraps from last to 0
        assert_eq!(vim.on_step(0, 5, 1), VimNavOutcome::Select(1));
        assert_eq!(vim.on_step(4, 5, 1), VimNavOutcome::Select(0));

        // Up / k wraps from 0 to last
        assert_eq!(vim.on_step(0, 5, -1), VimNavOutcome::Select(4));
        assert_eq!(vim.on_step(3, 5, -1), VimNavOutcome::Select(2));
    }

    #[test]
    fn vim_gg_and_shift_g_jump_to_top_and_bottom() {
        let mut vim = QuickSwitcherVimState::new();
        vim.enter_normal();

        // G jumps to bottom
        assert_eq!(vim.on_jump_bottom(10), VimNavOutcome::Select(9));
        assert_eq!(vim.on_jump_bottom(0), VimNavOutcome::None);

        // First g sets pending_g, second g jumps to top
        assert_eq!(vim.on_g(10), VimNavOutcome::None);
        assert!(vim.pending_g());
        assert_eq!(vim.on_g(10), VimNavOutcome::Select(0));
        assert!(!vim.pending_g());

        // Interrupted g sequence clears pending_g
        assert_eq!(vim.on_g(10), VimNavOutcome::None);
        assert!(vim.pending_g());
        assert_eq!(vim.on_step(3, 10, 1), VimNavOutcome::Select(4));
        assert!(!vim.pending_g());
        // Next g starts a fresh sequence rather than jumping immediately
        assert_eq!(vim.on_g(10), VimNavOutcome::None);
        assert!(vim.pending_g());

        // Unbound key clears pending_g
        assert!(vim.clear_pending_g());
        assert!(!vim.pending_g());
        assert!(!vim.clear_pending_g());
    }

    #[test]
    fn vim_half_page_navigation_clamps_to_bounds() {
        let mut vim = QuickSwitcherVimState::new();
        vim.enter_normal();

        // Ctrl-d moves down by HALF_PAGE_STEP and clamps at bottom
        assert_eq!(
            vim.on_half_page_down(0, 12),
            VimNavOutcome::Select(HALF_PAGE_STEP)
        );
        assert_eq!(
            vim.on_half_page_down(9, 12),
            VimNavOutcome::Select(11)
        );
        assert_eq!(vim.on_half_page_down(0, 0), VimNavOutcome::None);

        // Ctrl-u moves up by HALF_PAGE_STEP and clamps at top
        assert_eq!(
            vim.on_half_page_up(11, 12),
            VimNavOutcome::Select(11 - HALF_PAGE_STEP)
        );
        assert_eq!(vim.on_half_page_up(2, 12), VimNavOutcome::Select(0));
        assert_eq!(vim.on_half_page_up(0, 0), VimNavOutcome::None);
    }

    #[test]
    fn vim_normal_mode_actions_are_inert_in_insert_mode_and_confirm_checks_bounds() {
        let mut vim = QuickSwitcherVimState::new();
        assert_eq!(vim.mode(), VimMode::Insert);

        assert_eq!(vim.on_g(10), VimNavOutcome::None);
        assert!(!vim.pending_g());
        assert_eq!(vim.on_jump_bottom(10), VimNavOutcome::None);
        assert_eq!(vim.on_half_page_down(0, 10), VimNavOutcome::None);
        assert_eq!(vim.on_half_page_up(5, 10), VimNavOutcome::None);
        assert_eq!(vim.on_confirm(10), VimNavOutcome::None);

        vim.enter_normal();
        assert_eq!(vim.on_confirm(0), VimNavOutcome::None);
        assert_eq!(vim.on_confirm(3), VimNavOutcome::Confirm);
    }

    #[test]
    fn selected_compose_target_resolves_bot_space_and_ignores_non_composable_items() {
        let items = sample_items();
        let filtered: Vec<usize> = (0..items.len()).collect();

        // Space item -> ComposeMode::Space
        assert_eq!(
            compose_target_for_selection(&items, &filtered, 0),
            Some(ComposeMode::Space {
                space_id: "work".into(),
                space_name: "Work".into(),
            })
        );

        // Session item -> None
        assert_eq!(compose_target_for_selection(&items, &filtered, 1), None);

        // Bot item -> ComposeMode::Bot with tab hint & placeholder
        let bot_mode = compose_target_for_selection(&items, &filtered, 3);
        assert_eq!(
            bot_mode,
            Some(ComposeMode::Bot {
                space_id: "work".into(),
                bot_id: "b1".into(),
                bot_name: "Daily Standup Digest".into(),
            })
        );
        let bot_mode = bot_mode.unwrap();
        assert_eq!(bot_mode.tab_hint_label(), "Message");
        assert_eq!(
            bot_mode.placeholder(),
            "Message Daily Standup Digest… press Enter to send"
        );

        // Settings item -> None
        assert_eq!(compose_target_for_selection(&items, &filtered, 4), None);

        // Empty filtered list -> None
        assert_eq!(compose_target_for_selection(&items, &[], 0), None);
    }

    #[test]
    fn bot_compose_mode_transitions_reset_vim_mode_and_exit_cleanly_on_esc() {
        let items = sample_items();
        let filtered = filter_and_rank_items(&items, "standup");
        assert_eq!(filtered.len(), 1);

        let mut compose_mode: Option<ComposeMode> = None;
        let mut vim = QuickSwitcherVimState::new();

        // User enters Vim Normal mode with pending `g` while browsing search results
        vim.enter_normal();
        assert_eq!(vim.on_g(filtered.len()), VimNavOutcome::None);
        assert!(vim.is_normal());
        assert!(vim.pending_g());

        // Pressing Tab on a bot enters ComposeMode::Bot and resets Vim cleanly to Insert mode
        let target = compose_target_for_selection(&items, &filtered, 0);
        let entered = try_enter_compose(&mut compose_mode, &mut vim, target);
        assert_eq!(
            entered,
            Some(ComposeMode::Bot {
                space_id: "work".into(),
                bot_id: "b1".into(),
                bot_name: "Daily Standup Digest".into(),
            })
        );
        assert_eq!(compose_mode, entered);
        assert_eq!(vim.mode(), VimMode::Insert);
        assert!(!vim.pending_g());

        // Pressing Tab again while already in compose mode is a no-op
        assert_eq!(
            try_enter_compose(
                &mut compose_mode,
                &mut vim,
                compose_target_for_selection(&items, &filtered, 0),
            ),
            None
        );

        // Submitting emits SendMessageToBot with prompt and pasted images
        let img = ImageAttachment {
            id: "img-1".into(),
            media_type: "image/png".into(),
            data_base64: "AAAA".into(),
            filename: Some("pasted.png".into()),
            source_path: None,
        };
        let submitted = compose_mode
            .clone()
            .unwrap()
            .into_submit_target("Summarize today's PRs".into(), vec![img.clone()], false);
        assert_eq!(
            submitted,
            QuickSwitchTarget::SendMessageToBot {
                space_id: "work".into(),
                bot_id: "b1".into(),
                prompt: "Summarize today's PRs".into(),
                images: vec![img],
            }
        );

        // Pressing Esc exits compose mode back to search in Insert mode
        assert!(exit_compose(&mut compose_mode, &mut vim));
        assert_eq!(compose_mode, None);
        assert_eq!(vim.mode(), VimMode::Insert);
        assert!(!exit_compose(&mut compose_mode, &mut vim));
    }
}
