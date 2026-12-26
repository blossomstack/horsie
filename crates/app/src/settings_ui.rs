use gpui::{
    AnyElement, App, ClickEvent, Div, FontWeight, Hsla, SharedString, Window, div, prelude::*, px,
    rgb,
};
use gpui_kit::component::Theme;

/// Fixed width for the left grouped navigation sidebar in both App Settings and Bot Settings.
pub const SETTINGS_SIDEBAR_WIDTH: f32 = 212.0;

/// Maximum readable content width inside the right-hand scrollable settings pane.
pub const SETTINGS_CONTENT_MAX_WIDTH: f32 = 760.0;

/// Semantic tone for unified settings status pills (`Enabled`, `Connected`, `Paused`, etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusBadgeTone {
    Success,
    Warning,
    Error,
    Muted,
}

/// Top-level two-pane settings shell: fixed left grouped sidebar + flexible right content pane.
pub fn settings_shell(sidebar: AnyElement, content: AnyElement) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .h_full()
        .min_h_0()
        .overflow_hidden()
        .flex()
        .flex_row()
        .child(sidebar)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .min_h_0()
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(content),
        )
}

/// Left grouped navigation sidebar container shared by App Settings and Bot Settings.
pub fn settings_sidebar(
    id: impl Into<SharedString>,
    header: Option<AnyElement>,
    groups: Vec<AnyElement>,
    theme: &Theme,
) -> AnyElement {
    div()
        .w(px(SETTINGS_SIDEBAR_WIDTH))
        .flex_shrink_0()
        .h_full()
        .min_h_0()
        .border_r_1()
        .border_color(theme.border)
        .bg(theme.sidebar)
        .flex()
        .flex_col()
        .when_some(header, |el, hdr| el.child(hdr))
        .child(
            div()
                .id(id.into())
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px_2p5()
                .py_3()
                .flex()
                .flex_col()
                .gap_4()
                .children(groups),
        )
        .into_any_element()
}

/// Uppercase muted group heading + vertical list of sidebar navigation items.
pub fn settings_sidebar_group(
    heading: &'static str,
    items: Vec<AnyElement>,
    theme: &Theme,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_0p5()
        .child(
            div()
                .px_2p5()
                .pb_1()
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .child(heading),
        )
        .children(items)
        .into_any_element()
}

/// Individual clickable navigation item inside the left settings sidebar.
pub fn settings_sidebar_item(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    icon: AnyElement,
    badge: Option<String>,
    selected: bool,
    theme: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let hover_bg = theme.secondary.opacity(0.75);
    let hover_fg = theme.foreground;
    let active_bg = theme.primary.opacity(0.12);
    let active_border = theme.primary.opacity(0.28);

    div()
        .id(id.into())
        .w_full()
        .px_2p5()
        .py_1p5()
        .rounded_md()
        .border_1()
        .border_color(if selected {
            active_border
        } else {
            gpui::transparent_black()
        })
        .bg(if selected {
            active_bg
        } else {
            gpui::transparent_black()
        })
        .cursor_pointer()
        .when(!selected, |el| {
            el.hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        })
        .flex()
        .items_center()
        .gap_2()
        .text_xs()
        .font_weight(if selected {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .text_color(if selected {
            theme.foreground
        } else {
            theme.muted_foreground
        })
        .on_click(on_click)
        .child(div().flex_shrink_0().flex().items_center().child(icon))
        .child(div().flex_1().min_w_0().truncate().child(label.into()))
        .when_some(badge, |el, count_text| {
            el.child(
                div()
                    .flex_shrink_0()
                    .px_1p5()
                    .py(px(1.0))
                    .rounded_full()
                    .bg(if selected {
                        theme.primary.opacity(0.2)
                    } else {
                        theme.secondary
                    })
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if selected {
                        theme.primary
                    } else {
                        theme.muted_foreground
                    })
                    .child(count_text),
            )
        })
        .into_any_element()
}

/// Scrollable right-hand content pane with consistent max-width, padding, and vertical rhythm.
pub fn settings_content_scroll(
    id: impl Into<SharedString>,
    children: Vec<AnyElement>,
) -> AnyElement {
    div()
        .id(id.into())
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .px_6()
        .py_5()
        .flex()
        .flex_col()
        .child(
            div()
                .max_w(px(SETTINGS_CONTENT_MAX_WIDTH))
                .w_full()
                .min_w_0()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap_5()
                .children(children),
        )
        .into_any_element()
}

/// Uniform page header: title + concise 1-line subtitle + optional right-side actions/status slot.
pub fn settings_page_header(
    title: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
    right_slot: Option<AnyElement>,
    theme: &Theme,
) -> AnyElement {
    div()
        .w_full()
        .pb_4()
        .border_b_1()
        .border_color(theme.border)
        .flex()
        .items_start()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(title.into()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(subtitle.into()),
                ),
        )
        .when_some(right_slot, |el, right| {
            el.child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(right),
            )
        })
        .into_any_element()
}

/// Uniform rounded settings section card with optional title, subtitle, right header slot, and optional body.
pub fn settings_section_card(
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
    header_right: Option<AnyElement>,
    body: AnyElement,
    theme: &Theme,
) -> AnyElement {
    settings_section_card_inner(title, subtitle, header_right, Some(body), theme)
}

/// Compact header-only settings card (used for progressive disclosure when a feature is disabled).
pub fn settings_header_card(
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
    header_right: Option<AnyElement>,
    theme: &Theme,
) -> AnyElement {
    settings_section_card_inner(title, subtitle, header_right, None, theme)
}

fn settings_section_card_inner(
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
    header_right: Option<AnyElement>,
    body: Option<AnyElement>,
    theme: &Theme,
) -> AnyElement {
    let title_str: SharedString = title.into();
    let has_header = !title_str.is_empty() || subtitle.is_some() || header_right.is_some();

    div()
        .w_full()
        .min_w_0()
        .p_4()
        .rounded_lg()
        .bg(theme.secondary)
        .border_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap_3()
        .when(has_header, |el| {
            el.child(
                div()
                    .w_full()
                    .min_w_0()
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
                            .when(!title_str.is_empty(), |t| {
                                t.child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.foreground)
                                        .child(title_str),
                                )
                            })
                            .when_some(subtitle, |t, sub| {
                                t.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(sub),
                                )
                            }),
                    )
                    .when_some(header_right, |h, right| {
                        h.child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(right),
                        )
                    }),
            )
        })
        .when_some(body, |el, b| el.child(b))
        .into_any_element()
}

/// Uniform horizontal settings form row: left label + optional muted hint, right control.
pub fn settings_row(
    label: impl Into<SharedString>,
    hint: Option<SharedString>,
    control: AnyElement,
    theme: &Theme,
) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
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
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(label.into()),
                )
                .when_some(hint, |el, h| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(h),
                    )
                }),
        )
        .child(div().flex_shrink_0().child(control))
        .into_any_element()
}

/// Uniform rounded pill status badge (`Enabled`, `Disabled`, `Connected`, `Paused`, etc.).
pub fn settings_status_badge(
    label: impl Into<SharedString>,
    tone: StatusBadgeTone,
    theme: &Theme,
) -> AnyElement {
    let (dot_color, bg_color, text_color) = match tone {
        StatusBadgeTone::Success => {
            let c = Hsla::from(rgb(0x22c55e));
            (c, c.opacity(0.16), Hsla::from(rgb(0x3fb950)))
        }
        StatusBadgeTone::Warning => {
            let c = Hsla::from(rgb(0xf59e0b));
            (c, c.opacity(0.16), Hsla::from(rgb(0xd29922)))
        }
        StatusBadgeTone::Error => {
            let c = Hsla::from(rgb(0xef4444));
            (c, c.opacity(0.16), Hsla::from(rgb(0xf85149)))
        }
        StatusBadgeTone::Muted => (
            theme.muted_foreground,
            theme.background.opacity(0.6),
            theme.muted_foreground,
        ),
    };

    div()
        .px_2()
        .py(px(2.0))
        .rounded_full()
        .bg(bg_color)
        .flex()
        .items_center()
        .gap(px(5.0))
        .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(dot_color))
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(text_color)
                .child(label.into()),
        )
        .into_any_element()
}

/// Uniform feedback banner shown below the page header after save/test actions.
pub fn settings_feedback_banner(
    message: impl Into<SharedString>,
    is_error: bool,
    theme: &Theme,
) -> AnyElement {
    let accent = if is_error {
        Hsla::from(rgb(0xf85149))
    } else {
        theme.primary
    };

    div()
        .w_full()
        .px_3()
        .py_2()
        .rounded_md()
        .bg(theme.secondary)
        .border_1()
        .border_color(accent)
        .text_xs()
        .text_color(if is_error { accent } else { theme.foreground })
        .child(message.into())
        .into_any_element()
}

/// Subtle horizontal divider inside settings cards.
pub fn settings_divider(theme: &Theme) -> AnyElement {
    div()
        .w_full()
        .h(px(1.0))
        .bg(theme.border.opacity(0.6))
        .into_any_element()
}
