use crate::openai::extract_error_detail as error_detail;
use crate::sse::parse_sse_stream;
use async_trait::async_trait;
use futures::StreamExt;
use horsie_core::{
    AgentError, ContentBlock, Message, ModelCapabilities, ModelEventStream, ModelInfo,
    ModelProvider, ModelRequest, ModelStreamEvent, Result, Role, StopReason, ThinkingLevel, Usage,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::RwLock;
use tokio_util::sync::CancellationToken;

/// Id of the built-in Anthropic provider.
pub const ANTHROPIC_PROVIDER_ID: &str = "anthropic";

const ANTHROPIC_VERSION: &str = "2023-06-01";

/// How the API key is sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnthropicAuthStyle {
    /// `x-api-key: <key>` (Anthropic's own scheme).
    #[default]
    ApiKey,
    /// `Authorization: Bearer <key>` (what some compatible gateways expect).
    Bearer,
}

/// Which `thinking` request shape, if any, the endpoint accepts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnthropicThinking {
    /// `thinking: {type: "adaptive"}` plus `output_config.effort` (current Claude models).
    #[default]
    Adaptive,
    /// `thinking: {type: "enabled", budget_tokens}` (older models and most compatible services).
    Budget,
    /// No thinking fields, and no thinking blocks replayed.
    Off,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicConfig {
    #[serde(default = "default_anthropic_id")]
    pub id: String,
    #[serde(default = "default_anthropic_name")]
    pub name: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub models: Vec<String>,
    #[serde(default)]
    pub auth_style: AnthropicAuthStyle,
    #[serde(default)]
    pub thinking: AnthropicThinking,
    /// Sends `cache_control` breakpoints on the system prompt, tools and last message.
    #[serde(default = "default_true")]
    pub prompt_caching: bool,
}

fn default_anthropic_id() -> String {
    ANTHROPIC_PROVIDER_ID.to_string()
}

fn default_anthropic_name() -> String {
    "Anthropic".to_string()
}

fn default_true() -> bool {
    true
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            id: default_anthropic_id(),
            name: default_anthropic_name(),
            base_url: std::env::var("ANTHROPIC_BASE_URL")
                .unwrap_or_else(|_| "https://api.anthropic.com".to_string()),
            api_key: std::env::var("ANTHROPIC_API_KEY").ok(),
            models: vec![
                "claude-opus-5-5".to_string(),
                "claude-sonnet-5-5".to_string(),
                "claude-haiku-5-5".to_string(),
                "claude-fable-5-2".to_string(),
            ],
            auth_style: AnthropicAuthStyle::ApiKey,
            thinking: AnthropicThinking::Adaptive,
            prompt_caching: true,
        }
    }
}

impl AnthropicConfig {
    /// A new, empty Anthropic-compatible endpoint. Optional features start off so a service
    /// that lacks them doesn't reject every request.
    pub fn custom(id: String, name: String) -> Self {
        Self {
            id,
            name,
            base_url: String::new(),
            api_key: None,
            models: Vec::new(),
            auth_style: AnthropicAuthStyle::ApiKey,
            thinking: AnthropicThinking::Off,
            prompt_caching: false,
        }
    }
}

/// Why listing an endpoint's models failed.
#[derive(Debug)]
pub enum ModelListError {
    /// The endpoint has no models list (404/405/501): enter model ids by hand.
    Unsupported(String),
    /// The key was rejected (401/403).
    Unauthorized(String),
    Other(String),
}

impl ModelListError {
    pub fn message(&self) -> &str {
        match self {
            Self::Unsupported(m) | Self::Unauthorized(m) | Self::Other(m) => m,
        }
    }
}

/// Replaces the API key in text that may echo it (error bodies, stream errors, transport
/// errors): as typed, JSON-escaped, and percent-encoded (either hex case).
fn redact(text: &str, api_key: Option<&str>) -> String {
    let Some(key) = api_key.map(str::trim).filter(|k| k.len() >= 4) else {
        return text.to_string();
    };
    let json_escaped = serde_json::to_string(key)
        .map(|s| s[1..s.len() - 1].to_string())
        .unwrap_or_default();
    let mut out = text.to_string();
    for form in [
        key.to_string(),
        json_escaped,
        percent_encode(key, false),
        percent_encode(key, true),
    ] {
        if form.len() >= 4 {
            out = out.replace(&form, "[redacted]");
        }
    }
    out
}

/// RFC 3986 percent-encoding of everything but unreserved characters.
fn percent_encode(s: &str, lower_hex: bool) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ if lower_hex => format!("%{b:02x}"),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// An HTTP client that never follows redirects: reqwest strips `Authorization` on a
/// cross-host redirect but not custom headers like `x-api-key`, so a redirect could carry the
/// key to another host.
pub(crate) fn no_redirect_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// The API root: trimmed, without trailing slashes or a trailing `/v1`, so both
/// `https://host/anthropic` and `https://host/anthropic/v1/` give `…/v1/messages`.
fn api_base(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    // Byte comparison: slicing a `str` at len-3 panics inside a multi-byte character.
    let base = if base.as_bytes().ends_with(b"/v1") || base.as_bytes().ends_with(b"/V1") {
        &base[..base.len() - 3]
    } else {
        base
    };
    base.trim_end_matches('/').to_string()
}

fn non_empty_key(key: Option<&str>) -> Option<&str> {
    key.map(str::trim).filter(|k| !k.is_empty())
}

/// Adds `anthropic-version` and the key in the configured style (no key: no auth header).
fn authorize(
    req: reqwest::RequestBuilder,
    style: AnthropicAuthStyle,
    api_key: Option<&str>,
) -> reqwest::RequestBuilder {
    let req = req.header("anthropic-version", ANTHROPIC_VERSION);
    match (non_empty_key(api_key), style) {
        (None, _) => req,
        (Some(key), AnthropicAuthStyle::ApiKey) => req.header("x-api-key", key),
        (Some(key), AnthropicAuthStyle::Bearer) => req.bearer_auth(key),
    }
}

pub struct AnthropicProvider {
    id: String,
    name: String,
    config: RwLock<AnthropicConfig>,
    client: reqwest::Client,
}

impl AnthropicProvider {
    pub fn new(mut config: AnthropicConfig) -> Self {
        if config.id.trim().is_empty() {
            config.id = default_anthropic_id();
        }
        if config.name.trim().is_empty() {
            config.name = default_anthropic_name();
        }
        Self {
            id: config.id.clone(),
            name: config.name.clone(),
            config: RwLock::new(config),
            client: no_redirect_client(),
        }
    }

    fn is_builtin(&self) -> bool {
        self.id == ANTHROPIC_PROVIDER_ID
    }

    /// Lists `GET {base_url}/v1/models` (Anthropic format, following `has_more`).
    pub async fn fetch_models_from(
        &self,
        base_url: &str,
        api_key: Option<&str>,
        auth_style: AnthropicAuthStyle,
    ) -> std::result::Result<Vec<String>, ModelListError> {
        let base = api_base(base_url);
        if base.is_empty() {
            return Err(ModelListError::Other("Base URL is empty.".to_string()));
        }
        let url = format!("{base}/v1/models");
        let mut models = Vec::new();
        let mut after: Option<String> = None;
        // A bound on pages so a looping cursor can't hang the request.
        for _ in 0..20 {
            let mut query = vec![("limit", "1000".to_string())];
            if let Some(a) = &after {
                query.push(("after_id", a.clone()));
            }
            let req = self
                .client
                .get(&url)
                .query(&query)
                .timeout(std::time::Duration::from_secs(15));
            let resp = authorize(req, auth_style, api_key).send().await.map_err(|e| {
                ModelListError::Other(redact(
                    &format!("Request to {url} failed: {e}"),
                    api_key,
                ))
            })?;
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                let detail = redact(&error_detail(&text), api_key);
                let msg = if detail.is_empty() {
                    format!("HTTP {status}")
                } else {
                    format!("HTTP {status}: {detail}")
                };
                return Err(match status.as_u16() {
                    401 | 403 => ModelListError::Unauthorized(msg),
                    404 | 405 | 501 => ModelListError::Unsupported(format!(
                        "This endpoint doesn't list models ({msg}). Add model IDs manually."
                    )),
                    _ => ModelListError::Other(msg),
                });
            }
            let body: Value = resp.json().await.map_err(|e| {
                ModelListError::Other(format!("Invalid JSON from {url}: {e}"))
            })?;
            let page: Vec<String> = body
                .get("data")
                .and_then(|d| d.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|m| m.get("id").and_then(|v| v.as_str()))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let last = body
                .get("last_id")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or_else(|| page.last().cloned());
            models.extend(page);
            let more = body.get("has_more").and_then(|v| v.as_bool()) == Some(true);
            match last {
                Some(l) if more && after.as_deref() != Some(l.as_str()) => after = Some(l),
                _ => break,
            }
        }
        let mut seen = std::collections::HashSet::new();
        models.retain(|m| seen.insert(m.clone()));
        Ok(models)
    }

    /// Checks the saved endpoint and key: the models list when the service has one, otherwise
    /// a one-token message to `model` (the first configured model by default).
    pub async fn test_connection(&self) -> std::result::Result<String, String> {
        let cfg = self.current_config();
        let key = non_empty_key(cfg.api_key.as_deref());
        match self
            .fetch_models_from(&cfg.base_url, key, cfg.auth_style)
            .await
        {
            Ok(models) => return Ok(format!("Connected — {} models listed", models.len())),
            Err(ModelListError::Unsupported(_)) => {}
            Err(e) => return Err(e.message().to_string()),
        }
        let Some(model) = cfg.models.first() else {
            return Err(
                "This endpoint doesn't list models; add a model, then test again.".to_string(),
            );
        };
        let url = format!("{}/v1/messages", api_base(&cfg.base_url));
        let body = json!({
            "model": model,
            "max_tokens": 1,
            "messages": [{ "role": "user", "content": "ping" }],
        });
        let req = self
            .client
            .post(&url)
            .timeout(std::time::Duration::from_secs(30))
            .json(&body);
        let resp = authorize(req, cfg.auth_style, key)
            .send()
            .await
            .map_err(|e| redact(&format!("Request to {url} failed: {e}"), key))?;
        let status = resp.status();
        if status.is_success() {
            Ok(format!("Connected — {model} answered"))
        } else {
            let text = resp.text().await.unwrap_or_default();
            Err(redact(
                &format!("HTTP {status}: {}", error_detail(&text)),
                key,
            ))
        }
    }

    pub fn update_config(&self, base_url: String, api_key: Option<String>, model: Option<String>) {
        let mut cfg = self.config.write().expect("anthropic config lock poisoned");
        cfg.base_url = base_url;
        cfg.api_key = api_key;
        if let Some(m) = model {
            if !m.trim().is_empty() && !cfg.models.contains(&m) {
                cfg.models.insert(0, m);
            }
        }
    }

    pub fn current_config(&self) -> AnthropicConfig {
        self.config.read().expect("anthropic config lock poisoned").clone()
    }

    pub fn set_config(&self, config: AnthropicConfig) {
        let mut guard = self.config.write().expect("anthropic config lock poisoned");
        *guard = config;
    }

    pub fn add_model(&self, model_id: String) {
        let trimmed = model_id.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        let mut guard = self.config.write().expect("anthropic config lock poisoned");
        if !guard.models.contains(&trimmed) {
            guard.models.push(trimmed);
        }
    }

    pub fn remove_model(&self, model_id: &str) {
        let mut guard = self.config.write().expect("anthropic config lock poisoned");
        guard.models.retain(|m| m != model_id);
    }
}

#[async_trait]
impl ModelProvider for AnthropicProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn models(&self) -> Vec<ModelInfo> {
        let cfg = self.config.read().expect("anthropic config lock poisoned");
        let thinking = cfg.thinking != AnthropicThinking::Off;
        cfg.models
            .iter()
            .map(|m| ModelInfo {
                id: m.clone(),
                name: m.clone(),
                provider_id: self.id.clone(),
                context_window: Some(200_000),
                capabilities: ModelCapabilities {
                    thinking,
                    ..ModelCapabilities::default()
                },
            })
            .collect()
    }

    async fn stream(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelEventStream> {
        let cfg = self.config.read().expect("anthropic config lock poisoned").clone();
        let api_key = non_empty_key(cfg.api_key.as_deref()).map(str::to_string);
        // Compatible endpoints (local proxies) may need no key; Anthropic itself always does.
        if api_key.is_none() && self.is_builtin() {
            return Err(AgentError::Provider(
                "ANTHROPIC_API_KEY is not set. Configure it in Settings or environment."
                    .to_string(),
            ));
        }

        let url = format!("{}/v1/messages", api_base(&cfg.base_url));
        let body = build_messages_body(&cfg, &request);
        let req = authorize(
            self.client.post(&url).json(&body),
            cfg.auth_style,
            api_key.as_deref(),
        );

        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(AgentError::Interrupted),
            res = req.send() => res.map_err(|e| AgentError::Provider(redact(&format!("HTTP error: {e}"), api_key.as_deref())))?,
        };

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(AgentError::Provider(redact(
                &format!("{} API error ({status}): {text}", self.name),
                api_key.as_deref(),
            )));
        }

        let sse = parse_sse_stream(resp.bytes_stream());
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<ModelStreamEvent>>(64);
        let stream_key = api_key.clone();

        tokio::spawn(async move {
            let mut sse = sse;
            let mut block_index_to_tool_id: HashMap<usize, String> = HashMap::new();
            let mut final_stop = StopReason::EndTurn;
            let mut input_tokens = 0u64;
            let mut output_tokens = 0u64;
            let mut cache_read_tokens: Option<u64> = None;
            let mut cache_write_tokens: Option<u64> = None;

            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = tx.send(Err(AgentError::Interrupted)).await;
                        return;
                    }
                    item = sse.next() => {
                        let Some(item) = item else { break; };
                        let ev = match item {
                            Ok(e) => e,
                            Err(err) => {
                                let _ = tx.send(Err(err)).await;
                                return;
                            }
                        };
                        let parsed: Value = match serde_json::from_str(ev.data.trim()) {
                            Ok(v) => v,
                            Err(_) => continue,
                        };
                        let event_type = parsed.get("type").and_then(|v| v.as_str()).unwrap_or("");
                        match event_type {
                            "message_start" => {
                                if let Some(u) = parsed.pointer("/message/usage/input_tokens").and_then(|v| v.as_u64()) {
                                    input_tokens = u;
                                }
                                if let Some(cr) = parsed.pointer("/message/usage/cache_read_input_tokens").and_then(|v| v.as_u64()) {
                                    cache_read_tokens = Some(cr);
                                }
                                if let Some(cw) = parsed.pointer("/message/usage/cache_creation_input_tokens").and_then(|v| v.as_u64()) {
                                    cache_write_tokens = Some(cw);
                                }
                            }
                            "content_block_start" => {
                                let idx = parsed.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                                if let Some(cb) = parsed.get("content_block") {
                                    if cb.get("type").and_then(|v| v.as_str()) == Some("tool_use") {
                                        let id = cb.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                        let name = cb.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                        block_index_to_tool_id.insert(idx, id.clone());
                                        let _ = tx.send(Ok(ModelStreamEvent::ToolCallStart { id, name })).await;
                                    }
                                }
                            }
                            "content_block_delta" => {
                                let idx = parsed.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                                if let Some(delta) = parsed.get("delta") {
                                    match delta.get("type").and_then(|v| v.as_str()) {
                                        Some("thinking_delta") => {
                                            if let Some(t) = delta.get("thinking").and_then(|v| v.as_str()) {
                                                let _ = tx.send(Ok(ModelStreamEvent::ThinkingDelta(t.to_string()))).await;
                                            }
                                        }
                                        Some("signature_delta") => {
                                            if let Some(s) = delta.get("signature").and_then(|v| v.as_str()) {
                                                let _ = tx.send(Ok(ModelStreamEvent::ThinkingSignature(s.to_string()))).await;
                                            }
                                        }
                                        Some("text_delta") => {
                                            if let Some(t) = delta.get("text").and_then(|v| v.as_str()) {
                                                let _ = tx.send(Ok(ModelStreamEvent::TextDelta(t.to_string()))).await;
                                            }
                                        }
                                        Some("input_json_delta") => {
                                            if let Some(j) = delta.get("partial_json").and_then(|v| v.as_str()) {
                                                if let Some(id) = block_index_to_tool_id.get(&idx).cloned() {
                                                    let _ = tx.send(Ok(ModelStreamEvent::ToolCallArgsDelta {
                                                        id,
                                                        delta: j.to_string(),
                                                    })).await;
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            "content_block_stop" => {
                                let idx = parsed.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                                if let Some(id) = block_index_to_tool_id.get(&idx).cloned() {
                                    let _ = tx.send(Ok(ModelStreamEvent::ToolCallEnd { id })).await;
                                }
                            }
                            "message_delta" => {
                                if let Some(sr) = parsed.pointer("/delta/stop_reason").and_then(|v| v.as_str()) {
                                    final_stop = match sr {
                                        "tool_use" => StopReason::ToolUse,
                                        "max_tokens" => StopReason::MaxTokens,
                                        "end_turn" => StopReason::EndTurn,
                                        other => StopReason::Other(other.to_string()),
                                    };
                                }
                                if let Some(u) = parsed.pointer("/usage/output_tokens").and_then(|v| v.as_u64()) {
                                    if u > 0 {
                                        output_tokens = u;
                                    }
                                }
                                if let Some(cr) = parsed.pointer("/usage/cache_read_input_tokens").and_then(|v| v.as_u64()).filter(|&v| v > 0) {
                                    cache_read_tokens = Some(cr);
                                }
                                if let Some(cw) = parsed.pointer("/usage/cache_creation_input_tokens").and_then(|v| v.as_u64()).filter(|&v| v > 0) {
                                    cache_write_tokens = Some(cw);
                                }
                            }
                            "error" => {
                                let msg = redact(
                                    parsed
                                        .pointer("/error/message")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("Anthropic stream error"),
                                    stream_key.as_deref(),
                                );
                                let _ = tx.send(Err(AgentError::Provider(msg))).await;
                                return;
                            }
                            _ => {}
                        }
                    }
                }
            }

            let total_input_tokens = input_tokens
                .saturating_add(cache_read_tokens.unwrap_or(0))
                .saturating_add(cache_write_tokens.unwrap_or(0));
            if total_input_tokens > 0 || output_tokens > 0 {
                let _ = tx
                    .send(Ok(ModelStreamEvent::Usage(Usage {
                        input_tokens: total_input_tokens,
                        output_tokens,
                        cache_read_tokens: cache_read_tokens.filter(|&v| v > 0),
                        cache_write_tokens: cache_write_tokens.filter(|&v| v > 0),
                    })))
                    .await;
            }
            let _ = tx
                .send(Ok(ModelStreamEvent::Done {
                    stop_reason: final_stop,
                }))
                .await;
        });

        let stream = futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        Ok(Box::pin(stream))
    }
}

fn ephemeral() -> Value {
    json!({ "type": "ephemeral" })
}

/// The `/v1/messages` body, with thinking and `cache_control` only where `cfg` enables them.
fn build_messages_body(cfg: &AnthropicConfig, request: &ModelRequest) -> Value {
    let caching = cfg.prompt_caching;
    let max_tokens = request.max_tokens.unwrap_or(16384);
    // Budget thinking: a fixed budget per level, kept below max_tokens (never raised, since
    // compatible services often cap output) and at least the API minimum of 1024.
    let budget = match (cfg.thinking, request.thinking_level) {
        (AnthropicThinking::Budget, Some(ThinkingLevel::Off)) => None,
        (AnthropicThinking::Budget, level) => {
            let wanted: u32 = match level {
                Some(ThinkingLevel::Low) => 1024,
                Some(ThinkingLevel::High) => 8192,
                _ => 4096,
            };
            Some(wanted.min(max_tokens.saturating_sub(1024))).filter(|b| *b >= 1024)
        }
        _ => None,
    };
    // Replay thinking blocks only when this request turns thinking on.
    let thinking_on = cfg.thinking == AnthropicThinking::Adaptive || budget.is_some();
    let mut messages = encode_anthropic_messages(&request.messages, thinking_on);
    if caching {
        apply_anthropic_message_cache_control(&mut messages);
    }

    let mut body = json!({
        "model": request.model,
        "max_tokens": max_tokens,
        "messages": messages,
        "stream": true,
    });

    if let Some(sys) = request.system_prompt.as_deref().filter(|s| !s.trim().is_empty()) {
        body["system"] = if caching {
            json!([{ "type": "text", "text": sys, "cache_control": ephemeral() }])
        } else {
            json!(sys)
        };
    }

    match cfg.thinking {
        AnthropicThinking::Adaptive => {
            // Current models think adaptively and can't turn thinking off; the level
            // only sets effort. "summarized" because the default ("omitted") streams
            // empty thinking blocks.
            body["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
            let effort = match request.thinking_level {
                Some(ThinkingLevel::Off | ThinkingLevel::Low) => "low",
                Some(ThinkingLevel::Medium) | None => "medium",
                Some(ThinkingLevel::High) => "high",
            };
            body["output_config"] = json!({ "effort": effort });
        }
        AnthropicThinking::Budget => {
            if let Some(budget) = budget {
                body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
            }
        }
        AnthropicThinking::Off => {}
    }

    if !request.tools.is_empty() {
        let mut tools: Vec<Value> = request
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.input_schema,
                })
            })
            .collect();
        if caching {
            if let Some(last_tool) = tools.last_mut().and_then(|v| v.as_object_mut()) {
                last_tool.insert("cache_control".to_string(), ephemeral());
            }
        }
        body["tools"] = Value::Array(tools);
    }
    body
}

/// `include_thinking: false` drops thinking blocks from the history, for endpoints that
/// reject them (thinking off).
fn encode_anthropic_messages(messages: &[Message], include_thinking: bool) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();

    for msg in messages {
        match msg.role {
            Role::System => {}
            Role::User => {
                let mut blocks = Vec::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text } => {
                            blocks.push(json!({ "type": "text", "text": text }));
                        }
                        ContentBlock::Image(img) => {
                            blocks.push(json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": img.media_type,
                                    "data": img.data_base64,
                                }
                            }));
                        }
                        ContentBlock::File(file) => {
                            let body = file.text_content.clone().unwrap_or_else(|| {
                                match file.source_path.as_deref() {
                                    Some(path) => format!(
                                        "[Binary file: {} ({} bytes, path: {})]",
                                        file.filename,
                                        file.size_bytes,
                                        path.display()
                                    ),
                                    None => format!(
                                        "[Binary file: {} ({} bytes)]",
                                        file.filename, file.size_bytes
                                    ),
                                }
                            });
                            blocks.push(json!({
                                "type": "text",
                                "text": format!("<attachment name=\"{}\">\n{}\n</attachment>", file.filename, body),
                            }));
                        }
                        _ => {}
                    }
                }
                if !blocks.is_empty() {
                    push_or_merge(&mut out, "user", blocks);
                }
            }
            Role::Assistant => {
                let mut blocks = Vec::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::Thinking { text, signature } if include_thinking => {
                            if let Some(sig) = signature {
                                blocks.push(json!({
                                    "type": "thinking",
                                    "thinking": text,
                                    "signature": sig,
                                }));
                            }
                        }
                        ContentBlock::Text { text } => {
                            blocks.push(json!({ "type": "text", "text": text }));
                        }
                        ContentBlock::ToolCall(tc) => {
                            blocks.push(json!({
                                "type": "tool_use",
                                "id": tc.id,
                                "name": tc.name,
                                "input": tc.arguments,
                            }));
                        }
                        _ => {}
                    }
                }
                if !blocks.is_empty() {
                    push_or_merge(&mut out, "assistant", blocks);
                }
            }
            Role::Tool => {
                let mut blocks = Vec::new();
                for block in &msg.content {
                    if let ContentBlock::ToolResult(res) = block {
                        let has_images = res
                            .content
                            .iter()
                            .any(|b| matches!(b, ContentBlock::Image(_)));
                        let content_value = if has_images {
                            let mut inner = Vec::new();
                            for item in &res.content {
                                match item {
                                    ContentBlock::Text { text } => {
                                        if !text.is_empty() {
                                            inner.push(json!({
                                                "type": "text",
                                                "text": text,
                                            }));
                                        }
                                    }
                                    ContentBlock::Image(img) => {
                                        inner.push(json!({
                                            "type": "image",
                                            "source": {
                                                "type": "base64",
                                                "media_type": img.media_type,
                                                "data": img.data_base64,
                                            }
                                        }));
                                    }
                                    _ => {}
                                }
                            }
                            Value::Array(inner)
                        } else {
                            Value::String(res.text_summary())
                        };
                        blocks.push(json!({
                            "type": "tool_result",
                            "tool_use_id": res.tool_call_id,
                            "content": content_value,
                            "is_error": res.is_error,
                        }));
                    }
                }
                if !blocks.is_empty() {
                    push_or_merge(&mut out, "user", blocks);
                }
            }
        }
    }

    out
}

fn push_or_merge(out: &mut Vec<Value>, role: &str, mut blocks: Vec<Value>) {
    if let Some(last) = out.last_mut() {
        if last.get("role").and_then(|v| v.as_str()) == Some(role) {
            if let Some(arr) = last.get_mut("content").and_then(|v| v.as_array_mut()) {
                arr.append(&mut blocks);
                return;
            }
        }
    }
    out.push(json!({
        "role": role,
        "content": blocks,
    }));
}

/// Attaches an ephemeral `cache_control` breakpoint to the last cacheable content block
/// in the conversation so Anthropic caches the growing prompt prefix across turns.
fn apply_anthropic_message_cache_control(messages: &mut [Value]) {
    for msg in messages.iter_mut().rev() {
        if let Some(blocks) = msg.get_mut("content").and_then(|v| v.as_array_mut()) {
            for block in blocks.iter_mut().rev() {
                let block_type = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if block_type == "thinking" || block_type == "redacted_thinking" {
                    continue;
                }
                if let Some(obj) = block.as_object_mut() {
                    obj.insert("cache_control".to_string(), json!({ "type": "ephemeral" }));
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attaches_cache_control_to_last_non_thinking_block() {
        let mut msgs = vec![
            json!({
                "role": "user",
                "content": [{ "type": "text", "text": "hello" }]
            }),
            json!({
                "role": "assistant",
                "content": [
                    { "type": "thinking", "thinking": "hmm", "signature": "sig" },
                    { "type": "text", "text": "hi there" }
                ]
            }),
        ];
        apply_anthropic_message_cache_control(&mut msgs);
        assert!(msgs[0]["content"][0].get("cache_control").is_none());
        assert!(msgs[1]["content"][0].get("cache_control").is_none());
        assert_eq!(
            msgs[1]["content"][1]["cache_control"],
            json!({ "type": "ephemeral" })
        );
    }

    #[test]
    fn skips_thinking_only_tail_message() {
        let mut msgs = vec![
            json!({
                "role": "user",
                "content": [{ "type": "text", "text": "hello" }]
            }),
            json!({
                "role": "assistant",
                "content": [{ "type": "thinking", "thinking": "hmm", "signature": "sig" }]
            }),
        ];
        apply_anthropic_message_cache_control(&mut msgs);
        assert_eq!(
            msgs[0]["content"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
        assert!(msgs[1]["content"][0].get("cache_control").is_none());
    }

    #[test]
    fn coalesces_consecutive_user_messages_with_text_and_attachments() {
        let messages = vec![
            Message::user_text("[Scheduled wake-up: Check (s1)]\nRun checks"),
            Message::new(
                Role::User,
                vec![
                    ContentBlock::Text {
                        text: "Also look at this screenshot and log".to_string(),
                    },
                    ContentBlock::Image(horsie_core::ImageAttachment {
                        id: "img1".to_string(),
                        media_type: "image/png".to_string(),
                        data_base64: "AAAA".to_string(),
                        filename: Some("shot.png".to_string()),
                        source_path: None,
                    }),
                    ContentBlock::File(horsie_core::FileAttachment {
                        id: "f1".to_string(),
                        filename: "app.log".to_string(),
                        media_type: "text/plain".to_string(),
                        size_bytes: 5,
                        text_content: Some("error".to_string()),
                        data_base64: None,
                        source_path: None,
                    }),
                ],
            ),
            Message::assistant(vec![ContentBlock::Text {
                text: "On it.".to_string(),
            }]),
            Message::user_text("Thanks"),
        ];

        let encoded = encode_anthropic_messages(&messages, true);
        assert_eq!(encoded.len(), 3);
        assert_eq!(encoded[0]["role"], "user");
        assert_eq!(encoded[1]["role"], "assistant");
        assert_eq!(encoded[2]["role"], "user");

        let blocks = encoded[0]["content"].as_array().expect("content array");
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "[Scheduled wake-up: Check (s1)]\nRun checks");
        assert_eq!(blocks[1]["type"], "text");
        assert_eq!(blocks[1]["text"], "Also look at this screenshot and log");
        assert_eq!(blocks[2]["type"], "image");
        assert_eq!(blocks[2]["source"]["media_type"], "image/png");
        assert_eq!(blocks[2]["source"]["data"], "AAAA");
        assert_eq!(blocks[3]["type"], "text");
        assert!(blocks[3]["text"]
            .as_str()
            .unwrap()
            .contains("<attachment name=\"app.log\">"));
    }

    #[test]
    fn mid_loop_user_message_after_tool_result_merges_into_user_turn() {
        let messages = vec![
            Message::user_text("inspect the repo"),
            Message::assistant(vec![ContentBlock::ToolCall(horsie_core::ToolCall {
                id: "call_1".to_string(),
                name: "read".to_string(),
                arguments: json!({ "path": "Cargo.toml" }),
                provider_meta: std::collections::BTreeMap::new(),
            })]),
            Message::tool_result(horsie_core::ToolResult::text("call_1", "read", "ok")),
            Message::user_text("Actually check README.md instead."),
        ];

        let encoded = encode_anthropic_messages(&messages, true);
        assert_eq!(encoded.len(), 3);
        assert_eq!(encoded[0]["role"], "user");
        assert_eq!(encoded[1]["role"], "assistant");
        assert_eq!(encoded[2]["role"], "user");

        let blocks = encoded[2]["content"].as_array().expect("content array");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "tool_result");
        assert_eq!(blocks[0]["tool_use_id"], "call_1");
        assert_eq!(blocks[1]["type"], "text");
        assert_eq!(blocks[1]["text"], "Actually check README.md instead.");
    }

    fn sample_request(level: Option<ThinkingLevel>) -> ModelRequest {
        ModelRequest {
            model: "kimi-k2".to_string(),
            system_prompt: Some("be brief".to_string()),
            messages: vec![
                Message::user_text("hi"),
                Message::assistant(vec![
                    ContentBlock::Thinking {
                        text: "hmm".to_string(),
                        signature: Some("sig".to_string()),
                    },
                    ContentBlock::Text {
                        text: "hello".to_string(),
                    },
                ]),
                Message::user_text("list files"),
            ],
            tools: vec![horsie_core::ToolDefinition {
                name: "ls".to_string(),
                description: "list".to_string(),
                input_schema: json!({ "type": "object" }),
            }],
            max_tokens: None,
            temperature: None,
            thinking_level: level,
            provider_options: Default::default(),
        }
    }

    fn has_key_anywhere(v: &Value, key: &str) -> bool {
        match v {
            Value::Object(m) => m.contains_key(key) || m.values().any(|x| has_key_anywhere(x, key)),
            Value::Array(a) => a.iter().any(|x| has_key_anywhere(x, key)),
            _ => false,
        }
    }

    #[test]
    fn builtin_body_keeps_adaptive_thinking_and_caching() {
        let cfg = AnthropicConfig {
            api_key: Some("k".into()),
            ..AnthropicConfig::default()
        };
        let body = build_messages_body(&cfg, &sample_request(Some(ThinkingLevel::High)));
        assert_eq!(body["thinking"], json!({ "type": "adaptive", "display": "summarized" }));
        assert_eq!(body["output_config"], json!({ "effort": "high" }));
        assert_eq!(body["system"][0]["cache_control"], ephemeral());
        assert_eq!(body["tools"][0]["cache_control"], ephemeral());
        assert_eq!(body["messages"][1]["content"][0]["type"], "thinking");
        assert_eq!(body["max_tokens"], 16384);
    }

    #[test]
    fn custom_defaults_send_no_thinking_or_cache_fields() {
        let cfg = AnthropicConfig::custom("anthropic-custom-2".into(), "Kimi".into());
        let body = build_messages_body(&cfg, &sample_request(Some(ThinkingLevel::High)));
        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());
        assert!(!has_key_anywhere(&body, "cache_control"), "{body}");
        assert_eq!(body["system"], "be brief");
        // Replayed thinking blocks are dropped too.
        let assistant = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(assistant.len(), 1);
        assert_eq!(assistant[0]["type"], "text");
    }

    #[test]
    fn budget_thinking_uses_enabled_shape_below_max_tokens() {
        let mut cfg = AnthropicConfig::custom("anthropic-custom-2".into(), "GLM".into());
        cfg.thinking = AnthropicThinking::Budget;
        let body = build_messages_body(&cfg, &sample_request(Some(ThinkingLevel::High)));
        assert_eq!(body["thinking"], json!({ "type": "enabled", "budget_tokens": 8192 }));
        assert_eq!(body["max_tokens"], 16384);
        assert!(body.get("output_config").is_none());
        assert_eq!(body["messages"][1]["content"][0]["type"], "thinking");

        // A small max_tokens shrinks the budget instead of being raised.
        let mut small = sample_request(Some(ThinkingLevel::High));
        small.max_tokens = Some(4096);
        let body = build_messages_body(&cfg, &small);
        assert_eq!(body["thinking"]["budget_tokens"], 3072);
        assert_eq!(body["max_tokens"], 4096);

        // Level Off: no thinking param, and no replayed thinking blocks either.
        let off = build_messages_body(&cfg, &sample_request(Some(ThinkingLevel::Off)));
        assert!(off.get("thinking").is_none());
        assert_eq!(off["messages"][1]["content"][0]["type"], "text");
    }

    #[test]
    fn caching_toggle_alone_adds_breakpoints() {
        let mut cfg = AnthropicConfig::custom("anthropic-custom-2".into(), "GLM".into());
        cfg.prompt_caching = true;
        let body = build_messages_body(&cfg, &sample_request(None));
        assert_eq!(body["system"][0]["cache_control"], ephemeral());
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn stored_builtin_settings_without_new_fields_keep_old_behaviour() {
        let cfg: AnthropicConfig = serde_json::from_value(json!({
            "base_url": "https://api.anthropic.com",
            "api_key": "k",
            "models": ["claude-opus-5-5"],
        }))
        .unwrap();
        assert_eq!(cfg.id, ANTHROPIC_PROVIDER_ID);
        assert_eq!(cfg.auth_style, AnthropicAuthStyle::ApiKey);
        assert_eq!(cfg.thinking, AnthropicThinking::Adaptive);
        assert!(cfg.prompt_caching);
    }

    #[test]
    fn redact_hides_the_key() {
        assert_eq!(
            redact("bad key sk-secret-123 given", Some("sk-secret-123")),
            "bad key [redacted] given"
        );
        // JSON-escaped and percent-encoded echoes, in either hex case.
        let key = r#"sk/"q+1 ab"#;
        let body = r#"{"error":"bad key sk/\"q+1 ab"} url=?k=sk%2F%22q%2B1%20ab&l=sk%2f%22q%2b1%20ab"#;
        let out = redact(body, Some(key));
        assert!(!out.contains("q+1") && !out.contains("q%2B1") && !out.contains("q%2b1"), "{out}");
        assert_eq!(out.matches("[redacted]").count(), 3, "{out}");
        // Short or missing keys leave the text alone.
        assert_eq!(redact("abc", Some("ab")), "abc");
        assert_eq!(redact("abc", None), "abc");
    }

    #[test]
    fn api_base_strips_slashes_and_a_trailing_v1() {
        for (input, want) in [
            ("https://api.moonshot.ai/anthropic/v1", "https://api.moonshot.ai/anthropic"),
            ("http://localhost:4000/v1/", "http://localhost:4000"),
            (" https://api.anthropic.com/ ", "https://api.anthropic.com"),
            ("https://api.z.ai/api/anthropic", "https://api.z.ai/api/anthropic"),
            ("https://host/V1", "https://host"),
            ("https://host/v1beta", "https://host/v1beta"),
            // Multi-byte endings must not panic.
            ("https://host/éé", "https://host/éé"),
            ("https://host/é", "https://host/é"),
            ("https://hôst/路径/v1", "https://hôst/路径"),
        ] {
            assert_eq!(api_base(input), want, "{input}");
        }
    }

    #[tokio::test]
    async fn a_base_url_ending_in_v1_is_not_doubled() {
        let (base, seen) = mock_server(vec![
            (200, "text/event-stream", sse_reply()),
            (200, "application/json", r#"{"data":[{"id":"m"}]}"#.to_string()),
        ])
        .await;
        let mut cfg = AnthropicConfig::custom("x".into(), "x".into());
        cfg.base_url = format!("{base}/v1/");
        let provider = AnthropicProvider::new(cfg.clone());
        assert_eq!(run_turn(&provider).await, "hi");
        provider
            .fetch_models_from(&cfg.base_url, None, AnthropicAuthStyle::ApiKey)
            .await
            .unwrap();
        let reqs = seen.await.unwrap();
        assert!(reqs[0].starts_with("POST /v1/messages "), "{}", reqs[0]);
        assert!(reqs[1].starts_with("GET /v1/models?"), "{}", reqs[1]);
    }

    #[tokio::test]
    async fn redirects_are_not_followed_with_the_key() {
        let (elsewhere, elsewhere_seen) =
            mock_server(vec![(200, "text/event-stream", sse_reply())]).await;
        let header: &'static str =
            Box::leak(format!("text/plain\r\nlocation: {elsewhere}/v1/messages").into_boxed_str());
        let (base, _seen) = mock_server(vec![(307, header, String::new())]).await;
        let mut cfg = AnthropicConfig::custom("x".into(), "x".into());
        cfg.base_url = base;
        cfg.api_key = Some("sk-redirect-1234".into());
        let provider = AnthropicProvider::new(cfg);
        let res = provider
            .stream(sample_request(None), CancellationToken::new())
            .await;
        assert!(res.is_err(), "a redirect must surface as an error");
        // The other host never got a request.
        elsewhere_seen.abort();
        assert!(elsewhere_seen.await.is_err());
    }

    #[tokio::test]
    async fn mid_stream_errors_never_echo_the_key() {
        let body = "data: {\"type\":\"error\",\"error\":{\"message\":\"key sk-leaky-1234 revoked\"}}\n\n"
            .to_string();
        let (base, _seen) = mock_server(vec![(200, "text/event-stream", body)]).await;
        let mut cfg = AnthropicConfig::custom("x".into(), "GLM".into());
        cfg.base_url = base;
        cfg.api_key = Some("sk-leaky-1234".into());
        let provider = AnthropicProvider::new(cfg);
        let mut stream = provider
            .stream(sample_request(None), CancellationToken::new())
            .await
            .expect("stream");
        let mut err = None;
        while let Some(ev) = stream.next().await {
            if let Err(e) = ev {
                err = Some(e.to_string());
                break;
            }
        }
        let err = err.expect("a stream error");
        assert!(err.contains("revoked") && !err.contains("sk-leaky-1234"), "{err}");
    }

    /// One-shot HTTP server: answers each request with `responses` in order and returns the
    /// raw requests it saw.
    async fn mock_server(
        responses: Vec<(u16, &'static str, String)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, content_type, body) in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = sock.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len = text[..end]
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                seen.push(String::from_utf8_lossy(&buf).to_string());
                let resp = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
            seen
        });
        (base, handle)
    }

    fn sse_reply() -> String {
        [
            r#"{"type":"message_start","message":{"usage":{"input_tokens":3}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
        ]
        .iter()
        .map(|d| format!("data: {d}\n\n"))
        .collect()
    }

    async fn run_turn(provider: &AnthropicProvider) -> String {
        let mut stream = provider
            .stream(sample_request(None), CancellationToken::new())
            .await
            .expect("stream");
        let mut text = String::new();
        while let Some(ev) = stream.next().await {
            if let ModelStreamEvent::TextDelta(t) = ev.expect("event") {
                text.push_str(&t);
            }
        }
        text
    }

    fn header<'a>(raw: &'a str, name: &str) -> Option<&'a str> {
        raw.split("\r\n\r\n").next()?.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }

    #[tokio::test]
    async fn auth_style_picks_the_header() {
        for (style, expect_x_api_key) in [
            (AnthropicAuthStyle::ApiKey, true),
            (AnthropicAuthStyle::Bearer, false),
        ] {
            let (base, seen) =
                mock_server(vec![(200, "text/event-stream", sse_reply())]).await;
            let mut cfg = AnthropicConfig::custom("anthropic-custom-2".into(), "Kimi".into());
            cfg.base_url = format!("{base}/");
            cfg.api_key = Some("sk-kimi".into());
            cfg.auth_style = style;
            let provider = AnthropicProvider::new(cfg);
            assert_eq!(run_turn(&provider).await, "hi");
            let raw = seen.await.unwrap().remove(0);
            assert!(raw.starts_with("POST /v1/messages "), "{raw}");
            assert_eq!(header(&raw, "anthropic-version"), Some(ANTHROPIC_VERSION));
            if expect_x_api_key {
                assert_eq!(header(&raw, "x-api-key"), Some("sk-kimi"));
                assert_eq!(header(&raw, "authorization"), None);
            } else {
                assert_eq!(header(&raw, "authorization"), Some("Bearer sk-kimi"));
                assert_eq!(header(&raw, "x-api-key"), None);
            }
            assert!(!raw.contains("cache_control") && !raw.contains("\"thinking\":{"));
        }
    }

    #[tokio::test]
    async fn custom_without_key_sends_no_auth_but_builtin_requires_one() {
        let (base, seen) = mock_server(vec![(200, "text/event-stream", sse_reply())]).await;
        let mut cfg = AnthropicConfig::custom("anthropic-custom-2".into(), "Proxy".into());
        cfg.base_url = base;
        let provider = AnthropicProvider::new(cfg);
        assert_eq!(run_turn(&provider).await, "hi");
        let raw = seen.await.unwrap().remove(0);
        assert_eq!(header(&raw, "x-api-key"), None);
        assert_eq!(header(&raw, "authorization"), None);

        let builtin = AnthropicProvider::new(AnthropicConfig {
            api_key: None,
            ..AnthropicConfig::default()
        });
        assert!(builtin
            .stream(sample_request(None), CancellationToken::new())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn api_errors_never_echo_the_key() {
        let (base, _seen) = mock_server(vec![(
            401,
            "application/json",
            r#"{"error":{"message":"invalid key sk-leaky-1234"}}"#.to_string(),
        )])
        .await;
        let mut cfg = AnthropicConfig::custom("anthropic-custom-2".into(), "GLM".into());
        cfg.base_url = base;
        cfg.api_key = Some("sk-leaky-1234".into());
        let provider = AnthropicProvider::new(cfg);
        let err = match provider
            .stream(sample_request(None), CancellationToken::new())
            .await
        {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected an error"),
        };
        assert!(err.contains("GLM API error"), "{err}");
        assert!(!err.contains("sk-leaky-1234"), "{err}");
    }

    #[tokio::test]
    async fn discovery_follows_pages_and_reports_unsupported() {
        let (base, seen) = mock_server(vec![
            (
                200,
                "application/json",
                r#"{"data":[{"id":"glm-4.6"}],"has_more":true,"last_id":"glm-4.6"}"#.to_string(),
            ),
            (
                200,
                "application/json",
                r#"{"data":[{"id":"glm-4.5-air"}],"has_more":false}"#.to_string(),
            ),
        ])
        .await;
        let provider = AnthropicProvider::new(AnthropicConfig::custom("x".into(), "x".into()));
        let models = provider
            .fetch_models_from(&base, Some("k"), AnthropicAuthStyle::Bearer)
            .await
            .expect("models");
        assert_eq!(models, vec!["glm-4.6", "glm-4.5-air"]);
        let reqs = seen.await.unwrap();
        assert!(reqs[0].starts_with("GET /v1/models?limit=1000 "), "{}", reqs[0]);
        assert!(reqs[1].contains("after_id=glm-4.6"));
        assert_eq!(header(&reqs[0], "authorization"), Some("Bearer k"));

        let (base, _) = mock_server(vec![(404, "text/plain", "nope".to_string())]).await;
        let err = provider
            .fetch_models_from(&base, None, AnthropicAuthStyle::ApiKey)
            .await
            .unwrap_err();
        assert!(matches!(err, ModelListError::Unsupported(_)), "{err:?}");
    }

    #[tokio::test]
    async fn test_connection_falls_back_to_a_tiny_message() {
        let (base, seen) = mock_server(vec![
            (404, "text/plain", "no models".to_string()),
            (200, "application/json", r#"{"content":[]}"#.to_string()),
        ])
        .await;
        let mut cfg = AnthropicConfig::custom("x".into(), "x".into());
        cfg.base_url = base;
        cfg.models = vec!["deepseek-chat".into()];
        let provider = AnthropicProvider::new(cfg);
        let msg = provider.test_connection().await.expect("ok");
        assert!(msg.contains("deepseek-chat"), "{msg}");
        let reqs = seen.await.unwrap();
        assert!(reqs[1].starts_with("POST /v1/messages "));
        assert!(reqs[1].contains("\"max_tokens\":1"));
    }
}
