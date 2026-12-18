use futures::channel::mpsc as futures_mpsc;
use gpui::{
    App, Context, Entity, KeyBinding, ScrollHandle, SharedString, Subscription, Window, actions,
    div, img, prelude::*, px, rgb, rgba,
};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _};
use std::cmp::Reverse;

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
            Self::Bot => 2,
            Self::Issues => 3,
            Self::Settings => 4,
            Self::Action => 5,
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
    Bot { space_id: String, bot_id: String },
    Issues { space_id: String },
    Settings { tab: QuickSettingsTab },
    NewSession,
    NewBot,
    CreateSessionInSpace { space_id: String, prompt: String },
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
        let combined_lower = format!(
            "{} {} {}",
            title_lower,
            subtitle.to_lowercase(),
            kind.label().to_lowercase()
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

/// Standalone floating Quick Switcher window (shown by global hotkey or menu bar
/// without unhiding the main Jarvis window).
pub struct QuickSwitcherWindow {
    input: Entity<InputState>,
    items: Vec<QuickSwitchItem>,
    filtered: Vec<usize>,
    selected: usize,
    scroll_handle: ScrollHandle,
    hotkey_hint: String,
    select_tx: futures_mpsc::UnboundedSender<QuickSwitchTarget>,
    compose_space: Option<(String, String)>,
    was_activated: bool,
    _subscriptions: Vec<Subscription>,
}

impl QuickSwitcherWindow {
    pub fn new(
        items: Vec<QuickSwitchItem>,
        hotkey_hint: String,
        select_tx: futures_mpsc::UnboundedSender<QuickSwitchTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Type to search spaces, sessions, bots, settings…")
        });
        input.update(cx, |state, cx| state.focus(window, cx));

        let filtered = filter_and_rank_items(&items, "");

        let sub_input = cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    if this.compose_space.is_none() {
                        let query = this.input.read(cx).value().to_string();
                        this.filtered = filter_and_rank_items(&this.items, &query);
                        this.selected = 0;
                        this.scroll_handle.scroll_to_item(0);
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    if let Some((space_id, _)) = this.compose_space.clone() {
                        let prompt = this.input.read(cx).value().trim().to_string();
                        let _ = this.select_tx.unbounded_send(
                            QuickSwitchTarget::CreateSessionInSpace { space_id, prompt },
                        );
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
            select_tx,
            compose_space: None,
            was_activated: window.is_window_active(),
            _subscriptions: vec![sub_input, sub_activation],
        }
    }

    fn selected_space(&self) -> Option<(String, String)> {
        if self.filtered.is_empty() {
            return None;
        }
        let sel = self.selected.min(self.filtered.len() - 1);
        let item = self.items.get(*self.filtered.get(sel)?)?;
        match &item.target {
            QuickSwitchTarget::Space { space_id } => Some((space_id.clone(), item.title.clone())),
            _ => None,
        }
    }

    fn enter_space_compose_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((space_id, space_name)) = self.selected_space() else {
            return false;
        };
        self.compose_space = Some((space_id, space_name.clone()));
        self.input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.set_placeholder(
                format!("New session in {space_name}… type prompt and press Enter"),
                window,
                cx,
            );
            input.focus(window, cx);
        });
        cx.notify();
        true
    }

    fn exit_space_compose_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.compose_space = None;
        self.input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.set_placeholder(
                "Type to search spaces, sessions, bots, settings…",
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
        let selected_is_space = self.selected_space().is_some();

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
            .on_action(cx.listener(|this, _: &QuickSwitcherEscape, window, cx| {
                if this.compose_space.is_some() {
                    this.exit_space_compose_mode(window, cx);
                } else {
                    window.remove_window();
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcherTab, window, cx| {
                if this.compose_space.is_none() {
                    this.enter_space_compose_mode(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcherDown, _, cx| {
                if this.compose_space.is_none() {
                    this.move_selection(1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcherUp, _, cx| {
                if this.compose_space.is_none() {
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
                    .when(self.compose_space.is_none(), |el| {
                        el.child(
                            img("icons/jarvis.svg")
                                .w(px(20.0))
                                .h(px(20.0))
                                .rounded(px(5.0))
                                .flex_shrink_0(),
                        )
                    })
                    .when_some(self.compose_space.clone(), |el, (_, space_name)| {
                        el.child(
                            div()
                                .px_2()
                                .py(px(3.0))
                                .rounded(px(6.0))
                                .bg(rgba(0xf59e0bf2))
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(rgb(0xffffff))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(Icon::new(IconName::Folder).xsmall())
                                .child(format!("New in {space_name}")),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.input).appearance(false)),
                    ),
            )
            .when_some(self.compose_space.clone(), |el, (_, space_name)| {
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
                        .child(render_kind_icon_badge(QuickSwitchKind::Space, false))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(format!("Create a new session in “{space_name}”")),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Uses this space's default model, project folder, and thinking settings."),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Press Enter to create & send immediately, or Esc to go back."),
                        ),
                )
            })
            .when(self.compose_space.is_none(), |el| {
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
                            .child(if let Some((_, space_name)) = &self.compose_space {
                                format!("New session in {space_name}")
                            } else {
                                format!(
                                    "{filtered_count} result{} · {}",
                                    if filtered_count == 1 { "" } else { "s" },
                                    self.hotkey_hint
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .when(self.compose_space.is_some(), |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .text_color(theme.foreground)
                                        .child("Create & Send")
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
                                )
                            })
                            .when(self.compose_space.is_none(), |el| {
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
                                .when(selected_is_space, |el| {
                                    el.child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child("New Session")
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
}
