use crate::usage::{format_token_count, format_usd};
use gpui::{
    AnyElement, App, FontWeight, Hsla, SharedString, div, prelude::*, px, relative, rgb,
};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _};
use jarvis_core::{
    MetricsSummary, MetricsTimeRange, ModelUsageBreakdown, SourceUsageBreakdown,
    SpaceMeta, SpaceUsageBreakdown, format_duration_secs,
};
use std::collections::HashMap;
use std::rc::Rc;

/// Callbacks supplied by `JarvisApp` to handle interactive controls inside the Stats view.
pub struct StatsViewCallbacks {
    pub on_select_range: Rc<dyn Fn(MetricsTimeRange, &mut App)>,
    pub on_select_space: Rc<dyn Fn(Option<String>, &mut App)>,
    pub on_refresh: Rc<dyn Fn(&mut App)>,
}

/// Render the full Stats / Analytics page.
pub fn render_stats_view(
    summary: &MetricsSummary,
    time_range: MetricsTimeRange,
    selected_space_id: Option<&str>,
    spaces: &[SpaceMeta],
    callbacks: StatsViewCallbacks,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let space_names: HashMap<&str, &str> = spaces
        .iter()
        .map(|s| (s.id.as_str(), s.name.as_str()))
        .collect();

    let scope_label = match selected_space_id {
        None => "All Spaces".to_string(),
        Some(id) => space_names
            .get(id)
            .map(|n| (*n).to_string())
            .unwrap_or_else(|| id.to_string()),
    };

    // Header bar with Scope selector, Time Range switcher, and Refresh
    let header = div()
        .px_6()
        .py_3()
        .border_b_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap_2p5()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .flex_wrap()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_base()
                                .font_weight(FontWeight::BOLD)
                                .text_color(theme.foreground)
                                .child("📊")
                                .child("Stats & Analytics"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!(
                                    "Scope: {scope_label} · Window: {}",
                                    time_range.label()
                                )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            // Time range segmented control: 24h | 7d | 30d | All
                            div()
                                .flex()
                                .items_center()
                                .p_0p5()
                                .rounded_md()
                                .bg(theme.secondary)
                                .border_1()
                                .border_color(theme.border)
                                .gap_0p5()
                                .children(MetricsTimeRange::ALL.into_iter().map(|range| {
                                    let active = range == time_range;
                                    let on_select = callbacks.on_select_range.clone();
                                    div()
                                        .id(SharedString::from(format!(
                                            "stats-range-{}",
                                            range.label()
                                        )))
                                        .px_2p5()
                                        .py_1()
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .text_xs()
                                        .font_weight(if active {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .bg(if active {
                                            theme.background
                                        } else {
                                            theme.secondary
                                        })
                                        .text_color(if active {
                                            theme.foreground
                                        } else {
                                            theme.muted_foreground
                                        })
                                        .hover(|s| s.text_color(theme.foreground))
                                        .on_click(move |_, _, cx| {
                                            (on_select)(range, cx);
                                        })
                                        .child(range.label())
                                })),
                        )
                        .child({
                            let on_refresh = callbacks.on_refresh.clone();
                            Button::new("stats-refresh-btn")
                                .ghost()
                                .small()
                                .icon(IconName::Redo2)
                                .on_click(move |_, _, cx| {
                                    (on_refresh)(cx);
                                })
                        }),
                ),
        )
        .child(
            // Scope selector row: All Spaces + each visible space pill
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .flex_wrap()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .mr_1()
                        .child("Scope:"),
                )
                .child({
                    let active = selected_space_id.is_none();
                    let on_select = callbacks.on_select_space.clone();
                    scope_pill(
                        "stats-scope-all",
                        "All Spaces",
                        active,
                        move |cx| (on_select)(None, cx),
                        cx,
                    )
                })
                .children(spaces.iter().map(|space| {
                    let active = selected_space_id == Some(space.id.as_str());
                    let sid = space.id.clone();
                    let on_select = callbacks.on_select_space.clone();
                    scope_pill(
                        format!("stats-scope-{}", space.id),
                        space.name.clone(),
                        active,
                        move |cx| (on_select)(Some(sid.clone()), cx),
                        cx,
                    )
                })),
        );

    let body = if summary.is_empty() {
        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .items_center()
            .justify_center()
            .p_8()
            .child(
                div()
                    .max_w(px(420.0))
                    .p_6()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary)
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .child(div().text_2xl().child("📊"))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child("No metrics in this range"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .text_center()
                            .child(
                                "Complete a chat or bot turn, create a session, or finish an issue — or switch to a wider time range.",
                            ),
                    ),
            )
            .into_any_element()
    } else {
        let coding_turns = summary
            .by_source
            .iter()
            .find(|s| !s.is_bot)
            .map(|s| s.turns)
            .unwrap_or(0);
        let bot_turns = summary
            .by_source
            .iter()
            .find(|s| s.is_bot)
            .map(|s| s.turns)
            .unwrap_or(0);

        let cache_line = if let Some(pct) = summary.cache_hit_pct() {
            format!(
                "Cache read {} ({pct}%)",
                format_token_count(summary.total_cache_read_tokens)
            )
        } else if summary.total_cache_write_tokens > 0 {
            format!(
                "Cache write {}",
                format_token_count(summary.total_cache_write_tokens)
            )
        } else {
            "No cached tokens".to_string()
        };

        let avg_cost_line = if summary.total_turns > 0 {
            format!(
                "Avg {} / turn",
                format_usd(summary.total_estimated_cost_usd / summary.total_turns as f64)
            )
        } else {
            "No turns yet".to_string()
        };

        let cycle_line = match summary.avg_issue_cycle_time_secs {
            Some(secs) => format!("Avg cycle time: {}", format_duration_secs(secs)),
            None => "Avg cycle time: —".to_string(),
        };

        let summary_cards = div()
            .flex()
            .flex_wrap()
            .gap_3()
            .min_w_0()
            .child(stat_card(
                "Total Tokens",
                format_token_count(summary.total_tokens()),
                format!(
                    "In {} · Out {}",
                    format_token_count(summary.total_input_tokens),
                    format_token_count(summary.total_output_tokens)
                ),
                cache_line,
                Hsla::from(rgb(0x58a6ff)),
                cx,
            ))
            .child(stat_card(
                "Estimated Cost",
                format_usd(summary.total_estimated_cost_usd),
                format!("{} LLM turns", summary.total_turns),
                avg_cost_line,
                Hsla::from(rgb(0x3fb950)),
                cx,
            ))
            .child(stat_card(
                "Turns & Sessions",
                format!("{}", summary.sessions_created),
                format!("{} archived / completed", summary.sessions_completed),
                format!("{coding_turns} coding · {bot_turns} bot turns"),
                Hsla::from(rgb(0xbc8cff)),
                cx,
            ))
            .child(stat_card(
                "Issues Completed",
                format!("{}", summary.issues_completed),
                format!("{} created", summary.issues_created),
                cycle_line,
                Hsla::from(rgb(0xd29922)),
                cx,
            ));

        let mut content = div()
            .id("stats-scroll-body")
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .px_6()
            .py_5()
            .pb_16()
            .flex()
            .flex_col()
            .gap_5()
            .child(summary_cards);

        // Breakdown 1: By Model & Provider
        content = content.child(render_model_breakdown(&summary.by_model, cx));

        // Breakdown 2: Coding Sessions vs. Bots
        content = content.child(render_source_breakdown(&summary.by_source, cx));

        // Breakdown 3: By Space (shown when viewing Global / All Spaces)
        if selected_space_id.is_none() && !summary.by_space.is_empty() {
            content = content.child(render_space_breakdown(
                &summary.by_space,
                &space_names,
                callbacks.on_select_space.clone(),
                cx,
            ));
        }

        content.into_any_element()
    };

    div()
        .flex_1()
        .h_full()
        .min_h_0()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        .bg(theme.background)
        .child(header)
        .child(body)
        .into_any_element()
}

fn scope_pill(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    active: bool,
    on_click: impl Fn(&mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    div()
        .id(id.into())
        .px_2p5()
        .py_0p5()
        .rounded_full()
        .cursor_pointer()
        .border_1()
        .border_color(if active { theme.primary } else { theme.border })
        .bg(if active {
            theme.secondary
        } else {
            theme.background
        })
        .text_xs()
        .font_weight(if active {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .text_color(if active {
            theme.foreground
        } else {
            theme.muted_foreground
        })
        .hover(|s| s.border_color(theme.primary).text_color(theme.foreground))
        .on_click(move |_, _, cx| on_click(cx))
        .child(label.into())
        .into_any_element()
}

fn stat_card(
    title: &'static str,
    primary_value: String,
    subtitle: String,
    detail: String,
    accent: Hsla,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    div()
        .flex_1()
        .min_w(px(195.0))
        .p_4()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(div().w(px(8.0)).h(px(8.0)).rounded_full().bg(accent))
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.muted_foreground)
                        .child(title),
                ),
        )
        .child(
            div()
                .text_xl()
                .font_weight(FontWeight::BOLD)
                .text_color(theme.foreground)
                .child(primary_value),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.foreground)
                .child(subtitle),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(detail),
        )
        .into_any_element()
}

fn section_container(
    title: &'static str,
    hint: Option<&'static str>,
    cx: &App,
) -> gpui::Div {
    let theme = cx.theme();
    div()
        .w_full()
        .min_w_0()
        .p_4()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(title),
                )
                .when_some(hint, |el, h| {
                    el.child(div().text_xs().text_color(theme.muted_foreground).child(h))
                }),
        )
}

fn format_turns(n: u64) -> String {
    if n == 1 {
        "1 turn".to_string()
    } else {
        format!("{n} turns")
    }
}

fn progress_bar(ratio: f32, color: Hsla, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let clamped = if ratio <= 0.0 {
        0.0
    } else {
        ratio.clamp(0.02, 1.0)
    };
    div()
        .w_full()
        .h(px(6.0))
        .rounded_full()
        .bg(theme.border)
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .w(relative(clamped))
                .rounded_full()
                .bg(color),
        )
        .into_any_element()
}

fn render_model_breakdown(models: &[ModelUsageBreakdown], cx: &App) -> AnyElement {
    let theme = cx.theme();
    let max_tokens = models
        .iter()
        .map(|m| m.total_tokens())
        .max()
        .unwrap_or(0)
        .max(1);

    let mut box_el = section_container("By Model & Provider", None, cx);
    if models.is_empty() {
        box_el = box_el.child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("No LLM token usage recorded in this range."),
        );
    } else {
        for m in models {
            let ratio = m.total_tokens() as f32 / max_tokens as f32;
            box_el = box_el.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child(m.model_id.clone()),
                                    )
                                    .child(
                                        div()
                                            .px_1p5()
                                            .py(px(1.0))
                                            .rounded_sm()
                                            .bg(theme.background)
                                            .border_1()
                                            .border_color(theme.border)
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(m.provider_id.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.foreground)
                                    .child(format!(
                                        "{} · {} · {}",
                                        format_turns(m.turns),
                                        format_token_count(m.total_tokens()),
                                        format_usd(m.estimated_cost_usd)
                                    )),
                            ),
                    )
                    .child(progress_bar(ratio, Hsla::from(rgb(0x58a6ff)), cx))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "In {} · Out {} · Cache read {}",
                                format_token_count(m.input_tokens),
                                format_token_count(m.output_tokens),
                                format_token_count(m.cache_read_tokens)
                            )),
                    ),
            );
        }
    }
    box_el.into_any_element()
}

fn render_source_breakdown(sources: &[SourceUsageBreakdown], cx: &App) -> AnyElement {
    let theme = cx.theme();
    let total_tokens: u64 = sources.iter().map(|s| s.total_tokens()).sum::<u64>().max(1);

    let mut box_el = section_container("Coding Sessions vs. Bots", None, cx);
    if sources.is_empty() {
        box_el = box_el.child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("No coding session or bot usage recorded in this range."),
        );
    } else {
        for src in sources {
            let ratio = src.total_tokens() as f32 / total_tokens as f32;
            let pct = (ratio * 100.0).round() as u64;
            let (icon, color) = if src.is_bot {
                ("🤖", Hsla::from(rgb(0xbc8cff)))
            } else {
                ("💻", Hsla::from(rgb(0x58a6ff)))
            };
            box_el = box_el.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child(icon)
                                    .child(src.label()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.foreground)
                                    .child(format!(
                                        "{pct}% · {} · {} · {}",
                                        format_turns(src.turns),
                                        format_token_count(src.total_tokens()),
                                        format_usd(src.estimated_cost_usd)
                                    )),
                            ),
                    )
                    .child(progress_bar(ratio, color, cx)),
            );
        }
    }
    box_el.into_any_element()
}

fn render_space_breakdown(
    spaces: &[SpaceUsageBreakdown],
    space_names: &HashMap<&str, &str>,
    on_select_space: Rc<dyn Fn(Option<String>, &mut App)>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let max_tokens = spaces
        .iter()
        .map(|s| s.total_tokens())
        .max()
        .unwrap_or(0)
        .max(1);

    let mut box_el = section_container("By Space", Some("Click a space to filter"), cx);
    for sp in spaces {
        let ratio = sp.total_tokens() as f32 / max_tokens as f32;
        let display_name = space_names
            .get(sp.space_id.as_str())
            .map(|n| (*n).to_string())
            .unwrap_or_else(|| sp.space_id.clone());
        let sid = sp.space_id.clone();
        let on_click = on_select_space.clone();

        box_el = box_el.child(
            div()
                .id(SharedString::from(format!("stats-space-row-{}", sp.space_id)))
                .p_2()
                .rounded_md()
                .cursor_pointer()
                .hover(|s| s.bg(theme.background))
                .on_click(move |_, _, cx| {
                    (on_click)(Some(sid.clone()), cx);
                })
                .flex()
                .flex_col()
                .gap_1()
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(display_name),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.foreground)
                                .child(format!(
                                    "{} turns · {} · {}",
                                    sp.turns,
                                    format_token_count(sp.total_tokens()),
                                    format_usd(sp.estimated_cost_usd)
                                )),
                        ),
                )
                .child(progress_bar(ratio, Hsla::from(rgb(0x3fb950)), cx))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!(
                            "{} sessions created · {} issues completed",
                            sp.sessions_created, sp.issues_completed
                        )),
                ),
        );
    }
    box_el.into_any_element()
}
