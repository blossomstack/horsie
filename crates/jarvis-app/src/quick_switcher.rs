use base64::Engine as _;
use futures::channel::mpsc as futures_mpsc;
use gpui::{
    App, ClipboardEntry, Context, Entity, ImageFormat, KeyBinding, ScrollHandle, SharedString,
    Subscription, Window, actions, div, img, prelude::*, px, rgb, rgba,
};
use gpui_kit::component::input::{Input, InputEvent, InputState, Paste};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _};
use jarvis_core::ImageAttachment;
use std::cmp::Reverse;
use std::path::PathBuf;

actions!(
    quick_switcher,
    [
        QuickSwitcherTab,
        QuickSwitcherUp,
        QuickSwitcherDown,
        QuickSwitcherEscape,
    ]
);

pub fn register_keybindings(cx: &mut App) {
    cx.bind_keys([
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
    Models,
    SpacesAndProjects,
    General,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickSwitchTarget {
    Space { space_id: String },
    Session { space_id: String, session_id: String },
    Issue { space_id: String, issue_id: String },
    Bot { space_id: String, bot_id: String },
    Issues { space_id: String },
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
            title_lower,
            combined_lower,
        }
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
    let mut scored: Vec<(i32, usize)> = Vec::new();

    for (ix, item) in items.iter().enumerate() {
        if let Some(score) = score_item(item, &trimmed, &tokens) {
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

    // 3. Subsequence fuzzy fallback on title (e.g. "jrv" -> "jarvis")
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
    let (bg, fg, icon_name) = match kind {
        QuickSwitchKind::Space => (rgba(0xf59e0bf2), rgb(0xffffff), IconName::Folder),
        QuickSwitchKind::Session => (rgba(0x94a3b82b), rgb(0x94a3b8), IconName::SquareTerminal),
        QuickSwitchKind::Issue => (rgba(0x10b9812b), rgb(0x10b981), IconName::Calendar),
        QuickSwitchKind::Bot => (rgba(0x8b5cf6f2), rgb(0xffffff), IconName::Bot),
        QuickSwitchKind::Issues => (rgba(0x10b981f2), rgb(0xffffff), IconName::Calendar),
        QuickSwitchKind::Settings => (rgba(0x3b82f6f2), rgb(0xffffff), IconName::Settings),
        QuickSwitchKind::Action => (rgba(0xf43f5ef2), rgb(0xffffff), IconName::Plus),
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
        .child(Icon::new(icon_name).xsmall().text_color(fg))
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum ComposeMode {
    Space { space_id: String, space_name: String },
    Issue { space_id: String, space_name: String },
}

/// Standalone floating Quick Switcher window (shown by global hotkey or menu bar
/// without unhiding the main Jarvis window).
pub struct QuickSwitcherWindow {
    input: Entity<InputState>,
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
                        let target = match mode {
                            ComposeMode::Space { space_id, .. } => {
                                if *shift {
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
                            ComposeMode::Issue { space_id, .. } => {
                                QuickSwitchTarget::CreateIssueInSpace {
                                    space_id,
                                    title: text,
                                    images,
                                }
                            }
                        };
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
            input,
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
        if self.filtered.is_empty() {
            return None;
        }
        let sel = self.selected.min(self.filtered.len() - 1);
        let item = self.items.get(*self.filtered.get(sel)?)?;
        match &item.target {
            QuickSwitchTarget::Space { space_id } => Some(ComposeMode::Space {
                space_id: space_id.clone(),
                space_name: item.title.clone(),
            }),
            QuickSwitchTarget::Issues { space_id } => {
                let space_name = item
                    .title
                    .strip_prefix("Issues — ")
                    .unwrap_or(&item.title)
                    .to_string();
                Some(ComposeMode::Issue {
                    space_id: space_id.clone(),
                    space_name,
                })
            }
            _ => None,
        }
    }

    fn enter_compose_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(mode) = self.selected_compose_target() else {
            return false;
        };
        let placeholder = match &mode {
            ComposeMode::Space { space_name, .. } => {
                format!("New in {space_name}… Enter for session, Shift+Enter for issue")
            }
            ComposeMode::Issue { space_name, .. } => {
                format!("New issue in {space_name}… type issue contents and press Enter")
            }
        };
        self.compose_mode = Some(mode);
        self.pasted_images.clear();
        self.input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.set_placeholder(placeholder, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
        true
    }

    fn exit_compose_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.compose_mode = None;
        self.pasted_images.clear();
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

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.filtered.len();
        if len == 0 {
            return;
        }
        let next = (self.selected as isize + delta).rem_euclid(len as isize) as usize;
        self.selected = next;
        self.scroll_handle.scroll_to_item(next);
        cx.notify();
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

        div()
            .id("floating-quick-switcher-root")
            .key_context("QuickSwitcher")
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
            .on_action(cx.listener(|this, _: &QuickSwitcherEscape, window, cx| {
                if this.compose_mode.is_some() {
                    this.exit_compose_mode(window, cx);
                } else {
                    window.remove_window();
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcherTab, window, cx| {
                if this.compose_mode.is_none() {
                    this.enter_compose_mode(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcherDown, _, cx| {
                if this.compose_mode.is_none() {
                    this.move_selection(1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcherUp, _, cx| {
                if this.compose_mode.is_none() {
                    this.move_selection(-1, cx);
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
                            img("icons/jarvis.svg")
                                .w(px(20.0))
                                .h(px(20.0))
                                .rounded(px(5.0))
                                .flex_shrink_0(),
                        )
                    })
                    .when_some(self.compose_mode.clone(), |el, mode| {
                        let (bg, icon, label) = match mode {
                            ComposeMode::Space { space_name, .. } => (
                                rgba(0xf59e0bf2),
                                IconName::Folder,
                                format!("New in {space_name}"),
                            ),
                            ComposeMode::Issue { space_name, .. } => (
                                rgba(0x10b981f2),
                                IconName::Calendar,
                                format!("New issue in {space_name}"),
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
                                .child(Icon::new(icon).xsmall())
                                .child(label),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.input).appearance(false)),
                    ),
            )
            .when_some(self.compose_mode.clone(), |el, mode| {
                let (kind, heading, detail_1, detail_2) = match mode {
                    ComposeMode::Space { space_name, .. } => (
                        QuickSwitchKind::Space,
                        format!("Create a new session or issue in “{space_name}”"),
                        "Enter starts a session with this space's default model, project, and thinking settings.",
                        "Shift+Enter creates a new issue in this space. Press Esc to go back.",
                    ),
                    ComposeMode::Issue { space_name, .. } => (
                        QuickSwitchKind::Issues,
                        format!("Create a new issue in “{space_name}”"),
                        "Adds the issue to this space's Todo column.",
                        "Press Enter to create, or Esc to go back.",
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
                                .child("Paste screenshots or images with ⌘V to attach them."),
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
                                                                    this.pasted_images.remove(idx);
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
                                        .child(render_kind_icon_badge(item.kind, item.is_running))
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
                                img("icons/jarvis.svg")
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
                                    let label = match mode {
                                        ComposeMode::Space { .. } => "New",
                                        ComposeMode::Issue { .. } => "New Issue",
                                    };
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
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child("Close")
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
                "Jarvis menu bar feature",
                "Personal · jarvis",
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
                    tab: QuickSettingsTab::Models,
                },
            ),
        ]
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
        let res = filter_and_rank_items(&items, "jrv");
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
}
