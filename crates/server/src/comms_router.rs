//! Experimental light-model auto-router for untagged Comms messages.
//!
//! When a user sends a Comms message with no explicit `@mention`, `@all`, or target IDs,
//! [`CommsAutoRouter`] asks a fast, lightweight LLM to classify which target agent(s) the
//! message is intended for. Only `confidence == High` with valid known target(s) auto-routes;
//! anything uncertain, empty, invalid, timed out, or errored returns an ambiguous response so
//! clients can present quick-pick target chips without silently misrouting.

use crate::settings::SettingsService;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use horsie_core::{
    Message, ModelProvider, ModelRequest, ModelStreamEvent, ProviderRegistry, SpaceMeta,
    ThinkingLevel,
};
use horsie_extensions::{ROOT_SPACE_ID, SessionStore};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Environment variable to disable experimental Comms auto-routing (default: enabled).
/// Set to `0`, `false`, `off`, or `no` to disable.
pub const COMMS_AUTO_ROUTE_ENV: &str = "HORSIE_COMMS_AUTO_ROUTE";

/// Environment variable to override the light model used for Comms auto-routing.
/// Accepts either `"<provider_id>/<model_id>"` (e.g. `"vertex/gemini-2.5-flash-lite"`)
/// or a bare `"<model_id>"` (e.g. `"claude-haiku-4-5"`, `"gpt-4o-mini"`).
pub const COMMS_ROUTER_MODEL_ENV: &str = "HORSIE_COMMS_ROUTER_MODEL";

/// Strict timeout for the light-model auto-router so Comms sends never hang.
pub const DEFAULT_COMMS_ROUTER_TIMEOUT: Duration = Duration::from_secs(4);

/// Number of recent Comms feed items included for conversational continuity.
pub const COMMS_ROUTER_HISTORY_LIMIT: usize = 8;

/// Maximum characters per recent Comms feed snippet sent to the router.
pub const COMMS_ROUTER_SNIPPET_MAX_CHARS: usize = 160;

/// Maximum characters per target role/description snippet sent to the router.
pub const COMMS_ROUTER_ROLE_MAX_CHARS: usize = 400;

const ROUTER_SYSTEM_PROMPT: &str = "\
You are a fast message router for a multi-agent workspace chat called Comms.\n\
Given the available target agents (with their descriptions and optional tags), the recent Comms \
conversation history, and the user's new untagged message, decide which target agent(s) the user \
is addressing.\n\
\n\
Rules:\n\
1. Return ONLY a single valid JSON object with no surrounding prose:\n\
   {\"targets\": [\"TargetName\"], \"confidence\": \"high\" | \"medium\" | \"low\", \"reason\": \"short explanation\"}\n\
2. Every item in \"targets\" MUST be an exact target name from the Available Targets list (without leading '@').\n\
3. Use each target's description, tags, and recent conversation history to pick the best match. \
   Return \"confidence\": \"high\" when the message clearly belongs to a target's described scope \
   or continues an active thread with it; do not downgrade to \"medium\" solely because a general/root \
   assistant also exists.\n\
4. Return \"confidence\": \"medium\" or \"low\" only when genuinely ambiguous between targets or \
   lacking context; always include 1–3 plausible candidates in \"targets\".\n\
5. Keep \"reason\" concise (under 120 characters).";

/// Confidence level returned by the Comms auto-router.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoutingConfidence {
    High,
    Medium,
    Low,
}

impl RoutingConfidence {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "high" => Some(Self::High),
            "medium" => Some(Self::Medium),
            "low" => Some(Self::Low),
            _ => None,
        }
    }
}

/// Candidate target agent provided to the auto-router.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommsRouterTarget {
    pub space_id: String,
    pub name: String,
    pub tags: Vec<String>,
    pub description: String,
}

/// Compact representation of a recent Comms feed message for conversational continuity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommsRouterHistoryEntry {
    pub sender_name: String,
    pub recipient_alias: String,
    pub snippet: String,
    pub relative_age: String,
}

/// Compact routing context passed to [`CommsAutoRouter::route`].
#[derive(Debug, Clone)]
pub struct CommsRoutingRequest {
    pub targets: Vec<CommsRouterTarget>,
    pub recent_messages: Vec<CommsRouterHistoryEntry>,
    pub message: String,
    pub attachment_filenames: Vec<String>,
}

/// Structured decision returned by [`CommsAutoRouter::route`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommsRoutingDecision {
    /// Target names (without leading `@`) proposed by the router.
    pub targets: Vec<String>,
    /// Optional suggested target names returned by the model (e.g. on ambiguous decisions).
    pub suggested_targets: Vec<String>,
    pub confidence: RoutingConfidence,
    pub reason: Option<String>,
    /// Model identifier used for observability logging (e.g. `"vertex/gemini-2.5-flash-lite"`).
    pub model: Option<String>,
}

/// Injectable auto-router trait for untagged Comms messages.
#[async_trait]
pub trait CommsAutoRouter: Send + Sync {
    async fn route(&self, req: &CommsRoutingRequest) -> Result<CommsRoutingDecision, String>;
}

/// Returns whether experimental Comms auto-routing is enabled (default: `true`).
pub fn comms_auto_route_enabled() -> bool {
    match std::env::var(COMMS_AUTO_ROUTE_ENV) {
        Ok(val) => parse_auto_route_flag(&val),
        Err(_) => true,
    }
}

fn parse_auto_route_flag(raw: &str) -> bool {
    let normalized = raw.trim().to_ascii_lowercase();
    !matches!(normalized.as_str(), "0" | "false" | "off" | "no")
}

/// Returns the optional model override from `HORSIE_COMMS_ROUTER_MODEL`.
pub fn comms_router_model_override() -> Option<String> {
    std::env::var(COMMS_ROUTER_MODEL_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Truncates `text` to at most `max_chars` characters, collapsing whitespace to single spaces.
pub fn truncate_snippet(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if max_chars == 0 || collapsed.is_empty() {
        return String::new();
    }
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = collapsed.chars().take(keep).collect();
    out = out.trim_end().to_string();
    out.push('…');
    out
}

fn is_boilerplate_role_line(raw_trimmed: &str, cleaned: &str) -> bool {
    if cleaned.is_empty() {
        return true;
    }
    if cleaned.chars().all(|c| matches!(c, '-' | '*' | '_' | '=')) {
        return true;
    }
    let lower = cleaned.to_ascii_lowercase();
    if raw_trimmed.starts_with('#')
        && (lower.ends_with(" maintainer")
            || lower == "maintainer"
            || lower == "space maintainer"
            || lower == "space maintainer bot")
    {
        return true;
    }
    lower.starts_with("you are the dedicated space maintainer bot for")
        || lower.starts_with("you are the space maintainer bot for")
        || lower.starts_with("you are a space maintainer bot for")
        || lower.starts_with("your workspace is ")
        || lower.starts_with("space id:")
        || lower.starts_with("bot id:")
}

/// Extracts a concise role/description snippet from a maintainer bot's or space's `agent.md`,
/// stripping boilerplate headers and intro lines so actual domain responsibilities fit within
/// `max_chars`.
pub fn extract_role_snippet(agent_md: &str, max_chars: usize) -> String {
    let mut cleaned_lines = Vec::new();
    let mut total_chars = 0usize;
    for line in agent_md.lines() {
        let trimmed = line.trim();
        let without_heading = trimmed.trim_start_matches('#').trim();
        let cleaned = without_heading
            .trim_start_matches(['-', '*', '>'])
            .trim()
            .to_string();
        if is_boilerplate_role_line(trimmed, &cleaned) {
            continue;
        }
        total_chars += cleaned.len() + 3;
        cleaned_lines.push(cleaned);
        if cleaned_lines.len() >= 20 || total_chars >= max_chars.saturating_mul(2) {
            break;
        }
    }
    truncate_snippet(&cleaned_lines.join(" — "), max_chars)
}

/// Formats an RFC3339 timestamp as a compact relative age string (e.g. `"just now"`, `"4m ago"`).
pub fn format_relative_age(created_at_rfc3339: &str, now: DateTime<Utc>) -> String {
    let Ok(parsed) = DateTime::parse_from_rfc3339(created_at_rfc3339) else {
        return "recent".to_string();
    };
    let delta_secs = now
        .signed_duration_since(parsed.with_timezone(&Utc))
        .num_seconds()
        .max(0);
    if delta_secs < 60 {
        "just now".to_string()
    } else if delta_secs < 3600 {
        format!("{}m ago", delta_secs / 60)
    } else if delta_secs < 86_400 {
        format!("{}h ago", delta_secs / 3600)
    } else {
        format!("{}d ago", delta_secs / 86_400)
    }
}

/// Builds compact routing context from the current spaces, maintainer bots, and last 8 Comms
/// feed messages.
pub fn build_routing_request(
    store: &SessionStore,
    spaces: &[SpaceMeta],
    message: &str,
    attachment_filenames: Vec<String>,
) -> CommsRoutingRequest {
    let mut targets = Vec::new();
    for space in spaces {
        let Some(bot) = store.get_space_bot(&space.id).ok().flatten() else {
            continue;
        };
        let bot_md = store.read_bot_agent_md(&bot);
        let space_md = store.read_space_agent_md(&space.id);
        let bot_snippet = extract_role_snippet(&bot_md, COMMS_ROUTER_ROLE_MAX_CHARS);
        let space_snippet = extract_role_snippet(&space_md, COMMS_ROUTER_ROLE_MAX_CHARS);
        let combined = match (bot_snippet.is_empty(), space_snippet.is_empty()) {
            (false, true) => bot_snippet,
            (true, false) => space_snippet,
            (false, false) if bot_snippet == space_snippet => bot_snippet,
            (false, false) => {
                truncate_snippet(&format!("{bot_snippet} — {space_snippet}"), COMMS_ROUTER_ROLE_MAX_CHARS)
            }
            (true, true) => String::new(),
        };
        let description = if !combined.is_empty() {
            combined
        } else if space.id == ROOT_SPACE_ID {
            "Root assistant for cross-space coordination, fleet-wide settings/policies, and general tasks".to_string()
        } else {
            format!("Space Maintainer for {}", space.name)
        };
        targets.push(CommsRouterTarget {
            space_id: space.id.clone(),
            name: space.name.clone(),
            tags: space
                .tags
                .iter()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect(),
            description,
        });
    }

    let now = Utc::now();
    let mut recent = store
        .list_comms_feed(None, None, COMMS_ROUTER_HISTORY_LIMIT)
        .unwrap_or_default();
    // `list_comms_feed` returns newest-first; reverse so the LLM reads oldest -> newest.
    recent.reverse();

    let recent_messages = recent
        .into_iter()
        .map(|item| CommsRouterHistoryEntry {
            sender_name: item.sender_name,
            recipient_alias: item.recipient_alias,
            snippet: truncate_snippet(&item.body, COMMS_ROUTER_SNIPPET_MAX_CHARS),
            relative_age: format_relative_age(&item.created_at, now),
        })
        .collect();

    CommsRoutingRequest {
        targets,
        recent_messages,
        message: message.trim().to_string(),
        attachment_filenames,
    }
}

/// Formats the compact user prompt sent to the light routing model.
pub fn build_routing_prompt(req: &CommsRoutingRequest) -> String {
    let mut out = String::new();
    out.push_str("Available Targets:\n");
    for target in &req.targets {
        let non_empty_tags: Vec<&str> = target
            .tags
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .collect();
        if non_empty_tags.is_empty() {
            out.push_str(&format!("- {}: {}\n", target.name, target.description));
        } else {
            out.push_str(&format!(
                "- {} [tags: {}]: {}\n",
                target.name,
                non_empty_tags.join(", "),
                target.description
            ));
        }
    }

    out.push_str("\nRecent Comms Messages (oldest to newest):\n");
    if req.recent_messages.is_empty() {
        out.push_str("(none)\n");
    } else {
        for entry in &req.recent_messages {
            out.push_str(&format!(
                "- [{}] {} -> {}: {}\n",
                entry.relative_age, entry.sender_name, entry.recipient_alias, entry.snippet
            ));
        }
    }

    out.push_str("\nNew User Message:\n");
    if req.message.is_empty() {
        out.push_str("(no text)\n");
    } else {
        out.push_str(&truncate_snippet(&req.message, 1000));
        out.push('\n');
    }

    if !req.attachment_filenames.is_empty() {
        out.push_str("\nAttachments:\n");
        for name in &req.attachment_filenames {
            out.push_str(&format!("- {name}\n"));
        }
    }

    out.push_str("\nRespond with JSON only:");
    out
}

#[derive(Debug, Deserialize)]
struct RawRoutingResponse {
    #[serde(default)]
    targets: Vec<String>,
    #[serde(default, alias = "suggestedTargets")]
    suggested_targets: Vec<String>,
    confidence: String,
    #[serde(default)]
    reason: Option<String>,
}

fn normalize_target_list(raw: Vec<String>) -> Vec<String> {
    raw.into_iter()
        .map(|t| t.trim().trim_start_matches('@').trim().to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

fn strip_markdown_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        // Drop optional language tag on the opening fence line (e.g. ```json).
        let after_lang = match rest.find('\n') {
            Some(idx) => &rest[idx + 1..],
            None => rest,
        };
        let without_closing = after_lang
            .trim_end()
            .strip_suffix("```")
            .unwrap_or(after_lang);
        return without_closing.trim();
    }
    trimmed
}

/// Parses the strict JSON object returned by the routing model, gracefully stripping optional
/// markdown code fences.
pub fn parse_routing_response(
    raw: &str,
    model: Option<String>,
) -> Result<CommsRoutingDecision, String> {
    let unfenced = strip_markdown_fences(raw);
    if unfenced.is_empty() {
        return Err("auto-router returned empty response".to_string());
    }

    let json_slice = if unfenced.starts_with('{') && unfenced.ends_with('}') {
        unfenced
    } else if let (Some(start), Some(end)) = (unfenced.find('{'), unfenced.rfind('}')) {
        if start <= end {
            &unfenced[start..=end]
        } else {
            return Err("auto-router response did not contain a JSON object".to_string());
        }
    } else {
        return Err("auto-router response did not contain a JSON object".to_string());
    };

    let parsed: RawRoutingResponse = serde_json::from_str(json_slice)
        .map_err(|e| format!("failed to parse auto-router JSON: {e}"))?;

    let confidence = RoutingConfidence::parse(&parsed.confidence).ok_or_else(|| {
        format!(
            "invalid auto-router confidence '{}'",
            parsed.confidence.trim()
        )
    })?;

    let targets = normalize_target_list(parsed.targets);
    let suggested_targets = normalize_target_list(parsed.suggested_targets);

    let reason = parsed
        .reason
        .map(|r| truncate_snippet(&r, 200))
        .filter(|r| !r.is_empty());

    Ok(CommsRoutingDecision {
        targets,
        suggested_targets,
        confidence,
        reason,
        model,
    })
}

/// Live LLM implementation of [`CommsAutoRouter`] using the configured [`ProviderRegistry`].
pub struct LlmCommsAutoRouter {
    providers: Arc<ProviderRegistry>,
    settings: Arc<SettingsService>,
    timeout: Duration,
    model_override: Option<String>,
}

impl LlmCommsAutoRouter {
    pub fn new(providers: Arc<ProviderRegistry>, settings: Arc<SettingsService>) -> Self {
        Self {
            providers,
            settings,
            timeout: DEFAULT_COMMS_ROUTER_TIMEOUT,
            model_override: None,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_model_override(mut self, model_override: Option<String>) -> Self {
        self.model_override = model_override;
        self
    }

    fn resolve_provider_and_model(&self) -> Result<(Arc<dyn ModelProvider>, String), String> {
        let env_override = self
            .model_override
            .clone()
            .or_else(comms_router_model_override);

        if let Some(override_spec) = env_override {
            return resolve_model_override(&self.providers, &override_spec);
        }

        // Prefer configured fast/light model (title_model or classifier) if non-demo & available.
        let configured = self.settings.read(|s| {
            if s.title_model.is_configured() {
                s.title_model
                    .provider_id
                    .clone()
                    .zip(s.title_model.model_id.clone())
            } else if s.classifier.is_configured() {
                s.classifier
                    .provider_id
                    .clone()
                    .zip(s.classifier.model_id.clone())
            } else {
                None
            }
        });
        if let Some((pid, mid)) = configured {
            if pid != "demo" {
                if let Ok(provider) = self.providers.get(&pid) {
                    return Ok((provider, mid));
                }
            }
        }

        auto_select_light_model(&self.providers)
    }
}

fn resolve_model_override(
    providers: &ProviderRegistry,
    spec: &str,
) -> Result<(Arc<dyn ModelProvider>, String), String> {
    let trimmed = spec.trim();
    if let Some((provider_id, model_id)) = trimmed.split_once('/') {
        let pid = provider_id.trim();
        let mid = model_id.trim();
        if pid.is_empty() || mid.is_empty() {
            return Err(format!("invalid HORSIE_COMMS_ROUTER_MODEL '{trimmed}'"));
        }
        let provider = providers
            .get(pid)
            .map_err(|_| format!("configured router provider '{pid}' is not available"))?;
        return Ok((provider, mid.to_string()));
    }

    // Bare model id: check if any non-demo registered provider advertises it directly.
    let real_providers: Vec<Arc<dyn ModelProvider>> = providers
        .list()
        .into_iter()
        .filter(|p| p.id() != "demo")
        .collect();
    for provider in &real_providers {
        if provider
            .models()
            .iter()
            .any(|m| m.id.eq_ignore_ascii_case(trimmed))
        {
            return Ok((provider.clone(), trimmed.to_string()));
        }
    }

    // Infer provider by well-known model prefix.
    let lower = trimmed.to_ascii_lowercase();
    let preferred_pid = if lower.starts_with("gemini") {
        Some("vertex")
    } else if lower.starts_with("claude") {
        Some("anthropic")
    } else if lower.starts_with("gpt") || lower.starts_with("o1") || lower.starts_with("o3") || lower.starts_with("o4") {
        Some("openai")
    } else {
        None
    };

    if let Some(pid) = preferred_pid {
        if let Ok(provider) = providers.get(pid) {
            return Ok((provider, trimmed.to_string()));
        }
    }

    if let Some(provider) = real_providers.into_iter().next() {
        return Ok((provider, trimmed.to_string()));
    }

    Err(format!(
        "no configured LLM provider available for router model '{trimmed}'"
    ))
}

fn pick_preferred_model(
    provider: &Arc<dyn ModelProvider>,
    exact_prefs: &[&str],
    substr_prefs: &[&str],
    fallback: Option<&str>,
) -> Option<String> {
    let models = provider.models();
    for wanted in exact_prefs {
        if let Some(found) = models.iter().find(|m| m.id.eq_ignore_ascii_case(wanted)) {
            return Some(found.id.clone());
        }
    }
    for substr in substr_prefs {
        if let Some(found) = models
            .iter()
            .find(|m| m.id.to_ascii_lowercase().contains(substr))
        {
            return Some(found.id.clone());
        }
    }
    fallback
        .map(str::to_string)
        .or_else(|| models.into_iter().next().map(|m| m.id))
}

fn auto_select_light_model(
    providers: &ProviderRegistry,
) -> Result<(Arc<dyn ModelProvider>, String), String> {
    if let Ok(vertex) = providers.get("vertex") {
        let model = pick_preferred_model(
            &vertex,
            &["gemini-2.5-flash-lite", "gemini-2.5-flash", "gemini-2.0-flash-lite"],
            &["flash-lite", "flash"],
            Some("gemini-2.5-flash-lite"),
        )
        .unwrap_or_else(|| "gemini-2.5-flash-lite".to_string());
        return Ok((vertex, model));
    }

    if let Ok(anthropic) = providers.get("anthropic") {
        let model = pick_preferred_model(
            &anthropic,
            &["claude-haiku-4-5", "claude-3-5-haiku-latest"],
            &["haiku"],
            Some("claude-haiku-4-5"),
        )
        .unwrap_or_else(|| "claude-haiku-4-5".to_string());
        return Ok((anthropic, model));
    }

    if let Ok(openai) = providers.get("openai") {
        let model = pick_preferred_model(
            &openai,
            &["gpt-4o-mini", "gpt-4.1-mini", "gpt-4.1-nano"],
            &["mini", "nano"],
            Some("gpt-4o-mini"),
        )
        .unwrap_or_else(|| "gpt-4o-mini".to_string());
        return Ok((openai, model));
    }

    // Fall back to any other registered non-demo custom provider.
    for provider in providers.list() {
        if provider.id() == "demo" {
            continue;
        }
        if let Some(model) = pick_preferred_model(
            &provider,
            &[],
            &["flash-lite", "flash", "haiku", "mini", "nano"],
            None,
        ) {
            return Ok((provider, model));
        }
    }

    Err("no LLM provider configured for Comms auto-routing".to_string())
}

#[async_trait]
impl CommsAutoRouter for LlmCommsAutoRouter {
    async fn route(&self, req: &CommsRoutingRequest) -> Result<CommsRoutingDecision, String> {
        let (provider, model_id) = self.resolve_provider_and_model()?;
        let model_label = format!("{}/{model_id}", provider.id());
        let user_prompt = build_routing_prompt(req);

        tracing::debug!(
            model = %model_label,
            targets = ?req.targets.iter().map(|t| format!("{}: {}", t.name, t.description)).collect::<Vec<_>>(),
            "comms auto-router candidate summaries"
        );

        let request = ModelRequest {
            model: model_id,
            system_prompt: Some(ROUTER_SYSTEM_PROMPT.to_string()),
            messages: vec![Message::user_text(user_prompt)],
            tools: Vec::new(),
            max_tokens: Some(256),
            temperature: Some(0.0),
            thinking_level: Some(ThinkingLevel::Off),
            provider_options: BTreeMap::new(),
        };

        let cancel = CancellationToken::new();
        let eval_future = async {
            let mut stream = provider
                .stream(request, cancel.clone())
                .await
                .map_err(|e| format!("auto-router stream start failed: {e}"))?;
            let mut text = String::new();
            while let Some(item) = stream.next().await {
                match item {
                    Ok(ModelStreamEvent::TextDelta(delta)) => text.push_str(&delta),
                    Ok(ModelStreamEvent::Done { .. }) => {}
                    Ok(_) => {}
                    Err(e) => return Err(format!("auto-router stream error: {e}")),
                }
            }
            parse_routing_response(&text, Some(model_label.clone()))
        };

        match tokio::time::timeout(self.timeout, eval_future).await {
            Ok(result) => result,
            Err(_) => {
                cancel.cancel();
                Err(format!(
                    "auto-router timed out after {}ms",
                    self.timeout.as_millis()
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ti_tools::TiStateChange;
    use chrono::Duration as ChronoDuration;
    use horsie_core::{ModelCapabilities, ModelEventStream, ModelInfo, StopReason};
    use tokio::sync::broadcast;

    struct FakeProvider {
        id: String,
        models: Vec<String>,
        response: String,
        delay: Duration,
    }

    #[async_trait]
    impl ModelProvider for FakeProvider {
        fn id(&self) -> &str {
            &self.id
        }

        fn name(&self) -> &str {
            &self.id
        }

        fn models(&self) -> Vec<ModelInfo> {
            self.models
                .iter()
                .map(|m| ModelInfo {
                    id: m.clone(),
                    name: m.clone(),
                    provider_id: self.id.clone(),
                    context_window: None,
                    capabilities: ModelCapabilities::default(),
                })
                .collect()
        }

        async fn stream(
            &self,
            _request: ModelRequest,
            _cancel: CancellationToken,
        ) -> horsie_core::Result<ModelEventStream> {
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            let text = self.response.clone();
            let events = vec![
                Ok(ModelStreamEvent::TextDelta(text)),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ];
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    #[test]
    fn parse_routing_response_handles_plain_fenced_and_prose_json() {
        let plain = r#"{"targets": ["Infra"], "confidence": "high", "reason": "Asks about deployment"}"#;
        let dec = parse_routing_response(plain, Some("vertex/gemini-2.5-flash-lite".into()))
            .expect("plain json");
        assert_eq!(dec.targets, vec!["Infra"]);
        assert_eq!(dec.confidence, RoutingConfidence::High);
        assert_eq!(dec.reason.as_deref(), Some("Asks about deployment"));

        let fenced = "```json\n{\"targets\": [\"@Infra\", \"Marketing\"], \"confidence\": \"HIGH\", \"reason\": \"Needs both\"}\n```";
        let dec2 = parse_routing_response(fenced, None).expect("fenced json");
        assert_eq!(dec2.targets, vec!["Infra", "Marketing"]);
        assert_eq!(dec2.confidence, RoutingConfidence::High);

        let wrapped = "Sure! Here is the routing:\n{\"targets\": [\"Horsie\"], \"suggested_targets\": [\"@HorsieDev\", \"Infra\"], \"confidence\": \"medium\", \"reason\": \"General question\"}\nThanks!";
        let dec3 = parse_routing_response(wrapped, None).expect("wrapped json");
        assert_eq!(dec3.targets, vec!["Horsie"]);
        assert_eq!(dec3.suggested_targets, vec!["HorsieDev", "Infra"]);
        assert_eq!(dec3.confidence, RoutingConfidence::Medium);

        let camel = r#"{"targets": [], "suggestedTargets": ["HorsieDev"], "confidence": "medium", "reason": "Likely app UI"}"#;
        let dec4 = parse_routing_response(camel, None).expect("camelCase suggestedTargets");
        assert!(dec4.targets.is_empty());
        assert_eq!(dec4.suggested_targets, vec!["HorsieDev"]);
        assert_eq!(dec4.confidence, RoutingConfidence::Medium);

        assert!(parse_routing_response("", None).is_err());
        assert!(parse_routing_response("not json", None).is_err());
        assert!(
            parse_routing_response(r#"{"targets":["Infra"],"confidence":"certain"}"#, None).is_err()
        );
    }

    #[test]
    fn parse_auto_route_flag_defaults_enabled_and_respects_disable_values() {
        assert!(parse_auto_route_flag("1"));
        assert!(parse_auto_route_flag("true"));
        assert!(parse_auto_route_flag("yes"));
        assert!(!parse_auto_route_flag("0"));
        assert!(!parse_auto_route_flag("false"));
        assert!(!parse_auto_route_flag("OFF"));
        assert!(!parse_auto_route_flag(" no "));
    }

    #[test]
    fn snippet_and_relative_age_helpers_format_cleanly() {
        assert_eq!(
            truncate_snippet("hello\n   world   from   comms", 50),
            "hello world from comms"
        );
        let truncated = truncate_snippet("abcdefghij", 6);
        assert_eq!(truncated, "abcde…");

        let snippet = extract_role_snippet(
            "# Infra Maintainer\n\nYou are the dedicated Space Maintainer Bot for **Infra** (`abc`).\nYour workspace is `/tmp/infra`.\n- Manages deployments\n- CI/CD",
            COMMS_ROUTER_ROLE_MAX_CHARS,
        );
        assert!(!snippet.contains("Infra Maintainer"), "boilerplate heading should be stripped: {snippet}");
        assert!(!snippet.contains("dedicated Space Maintainer Bot"), "boilerplate intro should be stripped: {snippet}");
        assert!(!snippet.contains("Your workspace is"), "workspace boilerplate should be stripped: {snippet}");
        assert!(snippet.contains("Manages deployments"));
        assert!(snippet.contains("CI/CD"));

        // Verify prompt builder keeps substantive domain text past boilerplate up to ~400 chars.
        let long_domain = format!(
            "# HorsieDev Maintainer\n\n\
             You are the dedicated Space Maintainer Bot for **HorsieDev** (`6vvbj9vo`).\n\
             Your workspace is `/Users/example/.horsie/workspaces/6vvbj9vo`.\n\n\
             ## Responsibilities\n\
             - Owns the Horsie desktop GPUI app, Rust server, iOS app, Comms UI/UX, auto-routing, Kanban issues, and bug fixes.\n\
             - Maintains release tooling, build checks, local verification scripts, and pull request reviews for blossomstack/horsie.\n\
             - Additional domain detail marker: COMMS_DRAFT_SAVE_DOMAIN."
        );
        let role_snippet = extract_role_snippet(&long_domain, COMMS_ROUTER_ROLE_MAX_CHARS);
        assert!(role_snippet.chars().count() > 180, "snippet should exceed old 180-char cap: {role_snippet}");
        assert!(role_snippet.chars().count() <= COMMS_ROUTER_ROLE_MAX_CHARS);
        assert!(role_snippet.contains("COMMS_DRAFT_SAVE_DOMAIN"), "substantive domain text should survive: {role_snippet}");
        let prompt = build_routing_prompt(&CommsRoutingRequest {
            targets: vec![CommsRouterTarget {
                space_id: "6vvbj9vo".into(),
                name: "HorsieDev".into(),
                tags: Vec::new(),
                description: role_snippet,
            }],
            recent_messages: Vec::new(),
            message: "Let's save the comms draft locally".into(),
            attachment_filenames: Vec::new(),
        });
        assert!(prompt.contains("HorsieDev: Responsibilities"));
        assert!(prompt.contains("COMMS_DRAFT_SAVE_DOMAIN"));

        let now = Utc::now();
        assert_eq!(
            format_relative_age(&(now - ChronoDuration::seconds(20)).to_rfc3339(), now),
            "just now"
        );
        assert_eq!(
            format_relative_age(&(now - ChronoDuration::minutes(5)).to_rfc3339(), now),
            "5m ago"
        );
        assert_eq!(
            format_relative_age(&(now - ChronoDuration::hours(3)).to_rfc3339(), now),
            "3h ago"
        );
        assert_eq!(
            format_relative_age(&(now - ChronoDuration::days(2)).to_rfc3339(), now),
            "2d ago"
        );
    }

    #[test]
    fn auto_select_light_model_prefers_fast_non_demo_providers() {
        let registry = ProviderRegistry::new();
        registry.register(Arc::new(FakeProvider {
            id: "demo".into(),
            models: vec!["demo-model".into()],
            response: String::new(),
            delay: Duration::ZERO,
        }));
        assert!(auto_select_light_model(&registry).is_err());

        registry.register(Arc::new(FakeProvider {
            id: "openai".into(),
            models: vec!["gpt-4o".into(), "gpt-4o-mini".into()],
            response: String::new(),
            delay: Duration::ZERO,
        }));
        let (p, m) = auto_select_light_model(&registry).expect("openai");
        assert_eq!(p.id(), "openai");
        assert_eq!(m, "gpt-4o-mini");

        registry.register(Arc::new(FakeProvider {
            id: "anthropic".into(),
            models: vec!["claude-sonnet-4-5".into(), "claude-haiku-4-5".into()],
            response: String::new(),
            delay: Duration::ZERO,
        }));
        let (p, m) = auto_select_light_model(&registry).expect("anthropic");
        assert_eq!(p.id(), "anthropic");
        assert_eq!(m, "claude-haiku-4-5");

        registry.register(Arc::new(FakeProvider {
            id: "vertex".into(),
            models: vec!["gemini-2.5-pro".into(), "gemini-2.5-flash-lite".into()],
            response: String::new(),
            delay: Duration::ZERO,
        }));
        let (p, m) = auto_select_light_model(&registry).expect("vertex");
        assert_eq!(p.id(), "vertex");
        assert_eq!(m, "gemini-2.5-flash-lite");

        let (p, m) = resolve_model_override(&registry, "openai/gpt-4o-mini").expect("override");
        assert_eq!(p.id(), "openai");
        assert_eq!(m, "gpt-4o-mini");

        let (p, m) = resolve_model_override(&registry, "claude-haiku-4-5").expect("bare override");
        assert_eq!(p.id(), "anthropic");
        assert_eq!(m, "claude-haiku-4-5");
    }

    #[tokio::test]
    async fn llm_router_streams_decision_and_enforces_timeout() {
        let dir = std::env::temp_dir().join(format!("comms-router-test-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir).unwrap();
        let providers = ProviderRegistry::new();
        let (tx, _rx) = broadcast::channel::<TiStateChange>(8);
        let settings = SettingsService::load(store, providers.clone(), tx);

        providers.register(Arc::new(FakeProvider {
            id: "vertex".into(),
            models: vec!["gemini-2.5-flash-lite".into()],
            response: r#"{"targets":["Infra"],"confidence":"high","reason":"Deploy status"}"#
                .into(),
            delay: Duration::ZERO,
        }));

        let router = LlmCommsAutoRouter::new(providers.clone(), settings.clone())
            .with_timeout(Duration::from_secs(2));
        let req = CommsRoutingRequest {
            targets: vec![CommsRouterTarget {
                space_id: "s-infra".into(),
                name: "Infra".into(),
                tags: vec!["ops".into(), "deploy".into()],
                description: "Manages deployments".into(),
            }],
            recent_messages: Vec::new(),
            message: "Is staging deployed?".into(),
            attachment_filenames: Vec::new(),
        };

        let decision = router.route(&req).await.expect("routed");
        assert_eq!(decision.targets, vec!["Infra"]);
        assert_eq!(decision.confidence, RoutingConfidence::High);
        assert_eq!(decision.model.as_deref(), Some("vertex/gemini-2.5-flash-lite"));

        // Timeout case
        providers.register(Arc::new(FakeProvider {
            id: "vertex".into(),
            models: vec!["gemini-2.5-flash-lite".into()],
            response: r#"{"targets":["Infra"],"confidence":"high"}"#.into(),
            delay: Duration::from_millis(300),
        }));
        let slow_router = LlmCommsAutoRouter::new(providers, settings)
            .with_timeout(Duration::from_millis(40));
        let err = slow_router.route(&req).await.expect_err("should timeout");
        assert!(err.contains("timed out"), "unexpected err: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_routing_prompt_renders_tags_when_present_and_omits_when_empty() {
        let prompt = build_routing_prompt(&CommsRoutingRequest {
            targets: vec![
                CommsRouterTarget {
                    space_id: "s-tagged".into(),
                    name: "Alpha".into(),
                    tags: vec!["backend".into(), "api".into(), "  ".into()],
                    description: "Owns core API services".into(),
                },
                CommsRouterTarget {
                    space_id: "s-untagged".into(),
                    name: "Beta".into(),
                    tags: Vec::new(),
                    description: "Owns design system".into(),
                },
            ],
            recent_messages: Vec::new(),
            message: "Check API latency".into(),
            attachment_filenames: Vec::new(),
        });

        assert!(
            prompt.contains("- Alpha [tags: backend, api]: Owns core API services\n"),
            "tagged target should render [tags: ...]: {prompt}"
        );
        assert!(
            prompt.contains("- Beta: Owns design system\n"),
            "untagged target should omit [tags: ...]: {prompt}"
        );
        assert!(!prompt.contains("Beta [tags:"));
    }

    #[test]
    fn router_system_prompt_has_no_hardcoded_workspace_or_domain_examples() {
        let lower = ROUTER_SYSTEM_PROMPT.to_ascii_lowercase();
        for forbidden in ["horsiedev", "horsie", "infra", "marketing", "cloudflare", "homelab"] {
            assert!(
                !lower.contains(forbidden),
                "ROUTER_SYSTEM_PROMPT must not contain hardcoded term '{forbidden}': {ROUTER_SYSTEM_PROMPT}"
            );
        }
    }
}
