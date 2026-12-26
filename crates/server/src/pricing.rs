/// Per-1M-token list pricing in USD.
#[derive(Debug, Clone, Copy)]
pub struct ModelPricing {
    pub input_per_m: f64,
    pub output_per_m: f64,
    pub cache_read_per_m: f64,
    pub cache_write_per_m: f64,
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
