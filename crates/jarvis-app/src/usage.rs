use jarvis_core::Message;

/// Per-1M-token list pricing in USD.
#[derive(Debug, Clone, Copy)]
pub struct ModelPricing {
    pub input_per_m: f64,
    pub output_per_m: f64,
    pub cache_read_per_m: f64,
    pub cache_write_per_m: f64,
}

/// Aggregated token, context-window, caching, and estimated cost metrics for a session.
#[derive(Debug, Clone, Default)]
pub struct SessionUsageSummary {
    /// Prompt tokens sent on the most recent turn with usage metadata (current context size).
    pub context_used: u64,
    /// Model's maximum context window size, if known.
    pub context_window: Option<u64>,
    /// Cumulative input tokens across all turns (including cached tokens).
    pub total_input_tokens: u64,
    /// Cumulative output tokens across all turns.
    pub total_output_tokens: u64,
    /// Cumulative cache-read tokens across all turns.
    pub total_cache_read_tokens: u64,
    /// Cumulative cache-write tokens across all turns (Anthropic).
    pub total_cache_write_tokens: u64,
    /// Number of assistant turns that reported usage.
    pub turns_with_usage: usize,
    /// Estimated cumulative USD cost, if the model has a known pricing entry.
    pub estimated_cost_usd: Option<f64>,
}

impl SessionUsageSummary {
    pub fn has_usage(&self) -> bool {
        self.turns_with_usage > 0
    }

    pub fn context_ratio(&self) -> Option<f64> {
        let win = self.context_window.filter(|&w| w > 0)?;
        Some(self.context_used as f64 / win as f64)
    }

    /// Human-readable context-window percentage label (e.g. `"0%"`, `"<1%"`, `"54%"`).
    ///
    /// Returns `None` when `context_window` is unknown (`None` or `0`).
    /// Displays `"<1%"` instead of `"0%"` when `context_used > 0` but rounds below `1%`
    /// (common on 1M-token models during early turns).
    pub fn context_pct_label(&self) -> Option<String> {
        let ratio = self.context_ratio()?;
        if self.context_used == 0 {
            return Some("0%".to_string());
        }
        let rounded = (ratio * 100.0).round() as u64;
        if rounded == 0 {
            Some("<1%".to_string())
        } else {
            Some(format!("{rounded}%"))
        }
    }

    pub fn cache_hit_pct(&self) -> Option<u8> {
        if self.total_input_tokens == 0 || self.total_cache_read_tokens == 0 {
            return None;
        }
        let pct = ((self.total_cache_read_tokens as f64 / self.total_input_tokens as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8;
        Some(pct)
    }
}

pub fn summarize_session_usage(
    messages: &[Message],
    provider_id: &str,
    model_id: &str,
    context_window: Option<usize>,
) -> SessionUsageSummary {
    let mut summary = SessionUsageSummary {
        context_window: context_window.map(|w| w as u64),
        ..Default::default()
    };

    for msg in messages {
        let Some(u) = &msg.usage else {
            continue;
        };
        if u.is_empty() {
            continue;
        }
        summary.turns_with_usage += 1;
        if u.input_tokens > 0 {
            summary.context_used = u.input_tokens;
        }
        summary.total_input_tokens = summary.total_input_tokens.saturating_add(u.input_tokens);
        summary.total_output_tokens = summary.total_output_tokens.saturating_add(u.output_tokens);
        summary.total_cache_read_tokens = summary
            .total_cache_read_tokens
            .saturating_add(u.cache_read_tokens.unwrap_or(0));
        summary.total_cache_write_tokens = summary
            .total_cache_write_tokens
            .saturating_add(u.cache_write_tokens.unwrap_or(0));
    }

    if summary.turns_with_usage > 0 {
        summary.estimated_cost_usd = estimate_turn_cost_usd(
            provider_id,
            model_id,
            summary.total_input_tokens,
            summary.total_output_tokens,
            summary.total_cache_read_tokens,
            summary.total_cache_write_tokens,
        );
    }

    summary
}

/// Estimate USD cost for a single LLM turn (or aggregated token totals) using `lookup_model_pricing`.
pub fn estimate_turn_cost_usd(
    provider_id: &str,
    model_id: &str,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
) -> Option<f64> {
    let p = lookup_model_pricing(provider_id, model_id)?;
    let cached_total = cache_read_tokens.saturating_add(cache_write_tokens);
    let uncached_input = input_tokens.saturating_sub(cached_total);

    let cost = (uncached_input as f64 / 1_000_000.0) * p.input_per_m
        + (cache_read_tokens as f64 / 1_000_000.0) * p.cache_read_per_m
        + (cache_write_tokens as f64 / 1_000_000.0) * p.cache_write_per_m
        + (output_tokens as f64 / 1_000_000.0) * p.output_per_m;
    Some(cost)
}

/// Returns approximate per-1M-token USD pricing for known cloud models.
pub fn lookup_model_pricing(provider_id: &str, model_id: &str) -> Option<ModelPricing> {
    let m = model_id.to_lowercase();
    let p = provider_id.to_lowercase();

    // Vertex / Gemini models
    if m.contains("gemini-4-neon") {
        return Some(ModelPricing {
            input_per_m: 3.00,
            output_per_m: 15.00,
            cache_read_per_m: 0.30,
            cache_write_per_m: 3.00,
        });
    }
    if m.contains("gemini-4-hydrogen") {
        return Some(ModelPricing {
            input_per_m: 2.00,
            output_per_m: 8.00,
            cache_read_per_m: 0.20,
            cache_write_per_m: 2.00,
        });
    }
    if m.contains("gemini-2.5-pro") {
        return Some(ModelPricing {
            input_per_m: 1.25,
            output_per_m: 10.00,
            cache_read_per_m: 0.3125,
            cache_write_per_m: 1.25,
        });
    }
    if m.contains("gemini-2.5-flash-lite") {
        return Some(ModelPricing {
            input_per_m: 0.10,
            output_per_m: 0.40,
            cache_read_per_m: 0.025,
            cache_write_per_m: 0.10,
        });
    }
    if m.contains("gemini-2.5-flash") {
        return Some(ModelPricing {
            input_per_m: 0.30,
            output_per_m: 2.50,
            cache_read_per_m: 0.075,
            cache_write_per_m: 0.30,
        });
    }
    if m.contains("gemini-2.0-flash") {
        return Some(ModelPricing {
            input_per_m: 0.10,
            output_per_m: 0.40,
            cache_read_per_m: 0.025,
            cache_write_per_m: 0.10,
        });
    }

    // Anthropic Claude models
    if m.contains("claude-opus-4") {
        return Some(ModelPricing {
            input_per_m: 15.00,
            output_per_m: 75.00,
            cache_read_per_m: 1.50,
            cache_write_per_m: 18.75,
        });
    }
    if m.contains("claude-sonnet-4")
        || m.contains("claude-3-7-sonnet")
        || m.contains("claude-3-5-sonnet")
    {
        return Some(ModelPricing {
            input_per_m: 3.00,
            output_per_m: 15.00,
            cache_read_per_m: 0.30,
            cache_write_per_m: 3.75,
        });
    }
    if m.contains("claude-3-5-haiku") || m.contains("claude-haiku-4") {
        return Some(ModelPricing {
            input_per_m: 0.80,
            output_per_m: 4.00,
            cache_read_per_m: 0.08,
            cache_write_per_m: 1.00,
        });
    }

    // OpenAI models (only when using the official openai provider or matching model IDs)
    if p == "openai" || m.starts_with("gpt-") || m.starts_with("o3") || m.starts_with("o4") {
        if m.starts_with("gpt-4.1-nano") {
            return Some(ModelPricing {
                input_per_m: 0.10,
                output_per_m: 0.40,
                cache_read_per_m: 0.025,
                cache_write_per_m: 0.10,
            });
        }
        if m.starts_with("gpt-4.1-mini") {
            return Some(ModelPricing {
                input_per_m: 0.40,
                output_per_m: 1.60,
                cache_read_per_m: 0.10,
                cache_write_per_m: 0.40,
            });
        }
        if m.starts_with("gpt-4.1") {
            return Some(ModelPricing {
                input_per_m: 2.00,
                output_per_m: 8.00,
                cache_read_per_m: 0.50,
                cache_write_per_m: 2.00,
            });
        }
        if m.starts_with("gpt-4o-mini") {
            return Some(ModelPricing {
                input_per_m: 0.15,
                output_per_m: 0.60,
                cache_read_per_m: 0.075,
                cache_write_per_m: 0.15,
            });
        }
        if m.starts_with("gpt-4o") {
            return Some(ModelPricing {
                input_per_m: 2.50,
                output_per_m: 10.00,
                cache_read_per_m: 1.25,
                cache_write_per_m: 2.50,
            });
        }
        if m.starts_with("gpt-5-mini") {
            return Some(ModelPricing {
                input_per_m: 0.25,
                output_per_m: 2.00,
                cache_read_per_m: 0.025,
                cache_write_per_m: 0.25,
            });
        }
        if m.starts_with("gpt-5") {
            return Some(ModelPricing {
                input_per_m: 1.25,
                output_per_m: 10.00,
                cache_read_per_m: 0.125,
                cache_write_per_m: 1.25,
            });
        }
        if m.starts_with("o3-mini") || m.starts_with("o4-mini") {
            return Some(ModelPricing {
                input_per_m: 1.10,
                output_per_m: 4.40,
                cache_read_per_m: 0.275,
                cache_write_per_m: 1.10,
            });
        }
        if m.starts_with("o3") {
            return Some(ModelPricing {
                input_per_m: 2.00,
                output_per_m: 8.00,
                cache_read_per_m: 0.50,
                cache_write_per_m: 2.00,
            });
        }
    }

    None
}

pub fn format_token_count(n: u64) -> String {
    if n >= 1_000_000 {
        let m = n as f64 / 1_000_000.0;
        if (m - m.round()).abs() < 0.05 && m >= 1.0 {
            format!("{}M", m.round() as u64)
        } else if m >= 10.0 {
            format!("{m:.1}M")
        } else {
            format!("{m:.2}M")
        }
    } else if n >= 1_000 {
        let k = n as f64 / 1_000.0;
        if k >= 100.0 {
            format!("{}k", k.round() as u64)
        } else {
            format!("{k:.1}k")
        }
    } else {
        n.to_string()
    }
}

pub fn format_usd(cost: f64) -> String {
    if cost < 0.01 {
        format!("${cost:.4}")
    } else if cost < 1.0 {
        format!("${cost:.3}")
    } else {
        format!("${cost:.2}")
    }
}

/// Context usage ratio threshold (> 50%) for compacting an idle bot session.
#[allow(dead_code)]
pub const BOT_AUTOCOMPACT_IDLE_CONTEXT_RATIO: f64 = 0.50;
/// Context usage ratio threshold (> 70%) for compacting a bot session anytime.
#[allow(dead_code)]
pub const BOT_AUTOCOMPACT_ACTIVE_CONTEXT_RATIO: f64 = 0.70;
/// Minimum idle duration (5 minutes) before the idle (> 50%) compaction threshold applies.
#[allow(dead_code)]
pub const BOT_AUTOCOMPACT_IDLE_MIN_SECS: i64 = 5 * 60;
/// Number of most recent messages preserved intact when auto-compacting a bot session.
#[allow(dead_code)]
pub const BOT_AUTOCOMPACT_KEEP_RECENT: usize = 16;
/// Default fallback message-count threshold when the model's `context_window` is unknown.
#[allow(dead_code)]
pub const BOT_AUTOCOMPACT_DEFAULT_MESSAGE_THRESHOLD: usize = 1000;

/// Inputs to the pure bot auto-compaction decision function.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct BotAutoCompactInput {
    /// Context usage ratio (`context_used / context_window`), or `None` when `context_window`
    /// is unknown or no usage metadata has been recorded yet.
    pub context_ratio: Option<f64>,
    /// Total message count currently in the bot session.
    pub message_count: usize,
    /// Fallback message-count threshold used when `context_ratio` is `None`.
    pub fallback_message_threshold: usize,
    /// Whether the bot is currently idle (no running turn and no queued/pending messages).
    pub is_idle: bool,
    /// Seconds elapsed since the last message / activity in the bot session, if known.
    pub idle_duration_secs: Option<i64>,
}

/// Reason a bot session should be auto-compacted.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BotAutoCompactReason {
    /// Context usage exceeded the active (> 70%) threshold.
    ActiveContextThreshold { context_ratio: f64 },
    /// Bot has been idle for 5+ minutes and context usage exceeded the idle (> 50%) threshold.
    IdleContextThreshold { context_ratio: f64 },
    /// Context window is unknown; fell back to the message-count threshold.
    FallbackMessageCount {
        message_count: usize,
        threshold: usize,
    },
}

/// Pure decision function for bot auto-compaction:
/// - When `context_ratio` is known:
///   - Compact anytime if `context_ratio > 0.70` (> 70%).
///   - Compact if `is_idle`, `idle_duration_secs >= 300` (5+ minutes), and `context_ratio > 0.50` (> 50%).
///   - Otherwise do not compact.
/// - When `context_ratio` is `None` (unknown `context_window` or no usage metadata):
///   - Fall back to `message_count >= fallback_message_threshold` (default 1000).
#[allow(dead_code)]
pub fn decide_bot_autocompact(input: BotAutoCompactInput) -> Option<BotAutoCompactReason> {
    if let Some(ratio) = input.context_ratio {
        if ratio > BOT_AUTOCOMPACT_ACTIVE_CONTEXT_RATIO {
            return Some(BotAutoCompactReason::ActiveContextThreshold {
                context_ratio: ratio,
            });
        }
        if input.is_idle
            && input
                .idle_duration_secs
                .map(|secs| secs >= BOT_AUTOCOMPACT_IDLE_MIN_SECS)
                .unwrap_or(false)
            && ratio > BOT_AUTOCOMPACT_IDLE_CONTEXT_RATIO
        {
            return Some(BotAutoCompactReason::IdleContextThreshold {
                context_ratio: ratio,
            });
        }
        return None;
    }

    let threshold = if input.fallback_message_threshold == 0 {
        BOT_AUTOCOMPACT_DEFAULT_MESSAGE_THRESHOLD
    } else {
        input.fallback_message_threshold
    };
    if input.message_count >= threshold {
        Some(BotAutoCompactReason::FallbackMessageCount {
            message_count: input.message_count,
            threshold,
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jarvis_core::{ContentBlock, Role, Usage};

    fn assistant_msg_with_usage(usage: Usage) -> Message {
        let mut m = Message::new(Role::Assistant, vec![ContentBlock::Text { text: "ok".into() }]);
        m.usage = Some(usage);
        m
    }

    #[test]
    fn summarizes_tokens_cache_and_cost() {
        let msgs = vec![
            assistant_msg_with_usage(Usage {
                input_tokens: 100_000,
                output_tokens: 2_000,
                cache_read_tokens: Some(80_000),
                cache_write_tokens: None,
            }),
            assistant_msg_with_usage(Usage {
                input_tokens: 120_000,
                output_tokens: 3_000,
                cache_read_tokens: Some(100_000),
                cache_write_tokens: None,
            }),
        ];

        let summary = summarize_session_usage(&msgs, "vertex", "gemini-4-neon", Some(1_000_000));
        assert_eq!(summary.context_used, 120_000);
        assert_eq!(summary.context_window, Some(1_000_000));
        assert_eq!(summary.total_input_tokens, 220_000);
        assert_eq!(summary.total_output_tokens, 5_000);
        assert_eq!(summary.total_cache_read_tokens, 180_000);
        assert_eq!(summary.cache_hit_pct(), Some(82));
        // uncached input = 40k @ $3/1M = $0.12
        // cache read = 180k @ $0.30/1M = $0.054
        // output = 5k @ $15/1M = $0.075
        // total = $0.249
        let cost = summary.estimated_cost_usd.expect("cost should be known");
        assert!((cost - 0.249).abs() < 1e-6, "got {cost}");
    }

    #[test]
    fn zero_usage_interrupted_turn_does_not_wipe_context_used() {
        let msgs = vec![
            assistant_msg_with_usage(Usage {
                input_tokens: 542_247,
                output_tokens: 2_126,
                cache_read_tokens: Some(539_826),
                cache_write_tokens: None,
            }),
            // Interrupted turn that persisted an empty 0/0 usage payload
            assistant_msg_with_usage(Usage {
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: None,
                cache_write_tokens: None,
            }),
            // Partial turn with output tokens only
            assistant_msg_with_usage(Usage {
                input_tokens: 0,
                output_tokens: 150,
                cache_read_tokens: None,
                cache_write_tokens: None,
            }),
        ];

        let summary = summarize_session_usage(&msgs, "vertex", "gemini-4-neon", Some(1_000_000));
        assert_eq!(summary.context_used, 542_247);
        assert_eq!(summary.turns_with_usage, 2);
        assert_eq!(summary.context_pct_label().as_deref(), Some("54%"));
        assert_eq!(summary.total_output_tokens, 2_276);
    }

    #[test]
    fn context_pct_label_shows_lt_1_pct_for_small_nonzero_usage() {
        let empty = summarize_session_usage(&[], "vertex", "gemini-4-neon", Some(1_000_000));
        assert_eq!(empty.context_pct_label().as_deref(), Some("0%"));

        let small = summarize_session_usage(
            &[assistant_msg_with_usage(Usage {
                input_tokens: 4_537,
                output_tokens: 180,
                cache_read_tokens: None,
                cache_write_tokens: None,
            })],
            "vertex",
            "gemini-4-neon",
            Some(1_000_000),
        );
        assert_eq!(small.context_pct_label().as_deref(), Some("<1%"));

        let one_pct = summarize_session_usage(
            &[assistant_msg_with_usage(Usage {
                input_tokens: 5_000,
                output_tokens: 100,
                cache_read_tokens: None,
                cache_write_tokens: None,
            })],
            "vertex",
            "gemini-4-neon",
            Some(1_000_000),
        );
        assert_eq!(one_pct.context_pct_label().as_deref(), Some("1%"));

        let unknown_win = summarize_session_usage(
            &[assistant_msg_with_usage(Usage {
                input_tokens: 4_537,
                output_tokens: 180,
                cache_read_tokens: None,
                cache_write_tokens: None,
            })],
            "custom",
            "local-model",
            None,
        );
        assert_eq!(unknown_win.context_pct_label(), None);
    }

    #[test]
    fn formats_tokens_and_usd() {
        assert_eq!(format_token_count(420), "420");
        assert_eq!(format_token_count(12_400), "12.4k");
        assert_eq!(format_token_count(200_000), "200k");
        assert_eq!(format_token_count(1_000_000), "1M");
        assert_eq!(format_token_count(1_250_000), "1.25M");
        assert_eq!(format_usd(0.0025), "$0.0025");
        assert_eq!(format_usd(0.425), "$0.425");
        assert_eq!(format_usd(12.345), "$12.35");
    }

    #[test]
    fn autocompact_idle_above_50_pct_triggers() {
        let decision = decide_bot_autocompact(BotAutoCompactInput {
            context_ratio: Some(0.51),
            message_count: 50,
            fallback_message_threshold: BOT_AUTOCOMPACT_DEFAULT_MESSAGE_THRESHOLD,
            is_idle: true,
            idle_duration_secs: Some(BOT_AUTOCOMPACT_IDLE_MIN_SECS),
        });
        assert_eq!(
            decision,
            Some(BotAutoCompactReason::IdleContextThreshold {
                context_ratio: 0.51,
            })
        );
    }

    #[test]
    fn autocompact_idle_at_or_below_50_pct_skipped() {
        for ratio in [0.0, 0.25, 0.50] {
            let decision = decide_bot_autocompact(BotAutoCompactInput {
                context_ratio: Some(ratio),
                message_count: 200,
                fallback_message_threshold: BOT_AUTOCOMPACT_DEFAULT_MESSAGE_THRESHOLD,
                is_idle: true,
                idle_duration_secs: Some(600),
            });
            assert_eq!(decision, None, "ratio {ratio} should not trigger idle compact");
        }
    }

    #[test]
    fn autocompact_idle_under_5_min_skipped_when_between_50_and_70_pct() {
        let decision = decide_bot_autocompact(BotAutoCompactInput {
            context_ratio: Some(0.65),
            message_count: 200,
            fallback_message_threshold: BOT_AUTOCOMPACT_DEFAULT_MESSAGE_THRESHOLD,
            is_idle: true,
            idle_duration_secs: Some(BOT_AUTOCOMPACT_IDLE_MIN_SECS - 1),
        });
        assert_eq!(decision, None);

        // Even when idle duration is unknown, do not trigger idle compaction.
        let decision_none = decide_bot_autocompact(BotAutoCompactInput {
            context_ratio: Some(0.65),
            message_count: 200,
            fallback_message_threshold: BOT_AUTOCOMPACT_DEFAULT_MESSAGE_THRESHOLD,
            is_idle: true,
            idle_duration_secs: None,
        });
        assert_eq!(decision_none, None);
    }

    #[test]
    fn autocompact_active_at_or_below_70_pct_skipped() {
        for ratio in [0.51, 0.65, 0.70] {
            let decision = decide_bot_autocompact(BotAutoCompactInput {
                context_ratio: Some(ratio),
                message_count: 200,
                fallback_message_threshold: BOT_AUTOCOMPACT_DEFAULT_MESSAGE_THRESHOLD,
                is_idle: false,
                idle_duration_secs: Some(600),
            });
            assert_eq!(decision, None, "active ratio {ratio} should be skipped");
        }
    }

    #[test]
    fn autocompact_active_above_70_pct_triggers_anytime() {
        // Active (not idle)
        let active_decision = decide_bot_autocompact(BotAutoCompactInput {
            context_ratio: Some(0.71),
            message_count: 40,
            fallback_message_threshold: BOT_AUTOCOMPACT_DEFAULT_MESSAGE_THRESHOLD,
            is_idle: false,
            idle_duration_secs: None,
        });
        assert_eq!(
            active_decision,
            Some(BotAutoCompactReason::ActiveContextThreshold {
                context_ratio: 0.71,
            })
        );

        // Idle for < 5 min still triggers when > 70%
        let recent_idle_decision = decide_bot_autocompact(BotAutoCompactInput {
            context_ratio: Some(0.75),
            message_count: 40,
            fallback_message_threshold: BOT_AUTOCOMPACT_DEFAULT_MESSAGE_THRESHOLD,
            is_idle: true,
            idle_duration_secs: Some(30),
        });
        assert_eq!(
            recent_idle_decision,
            Some(BotAutoCompactReason::ActiveContextThreshold {
                context_ratio: 0.75,
            })
        );
    }

    #[test]
    fn autocompact_unknown_context_window_falls_back_to_1000_messages() {
        let below = decide_bot_autocompact(BotAutoCompactInput {
            context_ratio: None,
            message_count: 999,
            fallback_message_threshold: BOT_AUTOCOMPACT_DEFAULT_MESSAGE_THRESHOLD,
            is_idle: true,
            idle_duration_secs: Some(600),
        });
        assert_eq!(below, None);

        let at_threshold = decide_bot_autocompact(BotAutoCompactInput {
            context_ratio: None,
            message_count: 1000,
            fallback_message_threshold: BOT_AUTOCOMPACT_DEFAULT_MESSAGE_THRESHOLD,
            is_idle: false,
            idle_duration_secs: None,
        });
        assert_eq!(
            at_threshold,
            Some(BotAutoCompactReason::FallbackMessageCount {
                message_count: 1000,
                threshold: 1000,
            })
        );
    }
}
