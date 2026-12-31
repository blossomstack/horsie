use crate::sse::parse_sse_stream;
use async_trait::async_trait;
use futures::StreamExt;
use horsie_core::{
    AgentError, ContentBlock, Message, ModelCapabilities, ModelEventStream, ModelInfo,
    ModelProvider, ModelRequest, ModelStreamEvent, Result, Role, StopReason, Usage,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::RwLock;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiConfig {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub models: Vec<String>,
}

impl Default for OpenAiConfig {
    fn default() -> Self {
        Self {
            id: "openai".to_string(),
            name: "OpenAI Compatible".to_string(),
            base_url: std::env::var("OPENAI_BASE_URL")
                .unwrap_or_else(|_| "https://api.openai.com/v1".to_string()),
            api_key: std::env::var("OPENAI_API_KEY").ok(),
            models: vec![
                "gpt-4o".to_string(),
                "gpt-4o-mini".to_string(),
                "o3-mini".to_string(),
            ],
        }
    }
}

pub struct OpenAiCompatibleProvider {
    id: String,
    name: String,
    config: RwLock<OpenAiConfig>,
    client: reqwest::Client,
}

impl OpenAiCompatibleProvider {
    pub fn new(mut config: OpenAiConfig) -> Self {
        if config.id.trim().is_empty() {
            config.id = "openai".to_string();
        }
        if config.name.trim().is_empty() {
            config.name = "OpenAI Compatible".to_string();
        }
        let id = config.id.clone();
        let name = config.name.clone();
        Self {
            id,
            name,
            config: RwLock::new(config),
            // Sends the key as a bearer token: never follow a redirect with it.
            client: crate::anthropic::no_redirect_client(),
        }
    }

    pub fn update_config(&self, base_url: String, api_key: Option<String>, model: Option<String>) {
        let mut cfg = self.config.write().expect("openai config lock poisoned");
        cfg.base_url = base_url;
        cfg.api_key = api_key;
        if let Some(m) = model {
            if !m.trim().is_empty() && !cfg.models.contains(&m) {
                cfg.models.insert(0, m);
            }
        }
    }

    pub fn current_config(&self) -> OpenAiConfig {
        self.config.read().expect("openai config lock poisoned").clone()
    }

    pub fn set_config(&self, config: OpenAiConfig) {
        let mut guard = self.config.write().expect("openai config lock poisoned");
        *guard = config;
    }

    pub fn add_model(&self, model_id: String) {
        let trimmed = model_id.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        let mut guard = self.config.write().expect("openai config lock poisoned");
        if !guard.models.contains(&trimmed) {
            guard.models.push(trimmed);
        }
    }

    pub fn remove_model(&self, model_id: &str) {
        let mut guard = self.config.write().expect("openai config lock poisoned");
        guard.models.retain(|m| m != model_id);
    }

    pub fn replace_models(&self, models: Vec<String>) {
        let mut guard = self.config.write().expect("openai config lock poisoned");
        guard.models = models;
    }

    /// Queries the provider's configured `GET {base_url}/models` endpoint to discover available models.
    pub async fn fetch_available_models(&self) -> Result<Vec<String>> {
        let cfg = self.current_config();
        self.fetch_models_from(&cfg.base_url, cfg.api_key.as_deref())
            .await
    }

    /// Queries `GET {base_url}/models` with an optional bearer API key to verify connectivity
    /// and fetch available remote model IDs.
    pub async fn fetch_models_from(
        &self,
        base_url: &str,
        api_key: Option<&str>,
    ) -> Result<Vec<String>> {
        let base = base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(AgentError::Provider("Base URL is empty.".to_string()));
        }

        let url = format!("{base}/models");
        let mut req = self
            .client
            .get(&url)
            .timeout(std::time::Duration::from_secs(15));
        if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
            req = req.bearer_auth(key);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| AgentError::Provider(format!("Request to {url} failed: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            let detail = extract_error_detail(&text);
            return Err(AgentError::Provider(if detail.is_empty() {
                format!("HTTP {status}")
            } else {
                format!("HTTP {status}: {detail}")
            }));
        }

        let body: Value = resp.json().await.map_err(|e| {
            AgentError::Provider(format!("Invalid JSON from {url}: {e}"))
        })?;

        Ok(parse_openai_models_response(&body))
    }
}

#[async_trait]
impl ModelProvider for OpenAiCompatibleProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn models(&self) -> Vec<ModelInfo> {
        let cfg = self.config.read().expect("openai config lock poisoned");
        cfg.models
            .iter()
            .map(|m| ModelInfo {
                id: m.clone(),
                name: m.clone(),
                provider_id: cfg.id.clone(),
                context_window: Some(openai_context_window(m)),
                capabilities: ModelCapabilities::default(),
            })
            .collect()
    }

    async fn stream(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelEventStream> {
        let cfg = self.config.read().expect("openai config lock poisoned").clone();
        let url = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));

        let messages = encode_openai_messages(request.system_prompt.as_deref(), &request.messages);

        let mut body = json!({
            "model": request.model,
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
        });

        if let Some(max_tokens) = request.max_tokens {
            body["max_tokens"] = json!(max_tokens);
        }
        if let Some(temp) = request.temperature {
            body["temperature"] = json!(temp);
        }
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.input_schema,
                        }
                    })
                })
                .collect();
            body["tools"] = Value::Array(tools);
        }

        let mut req_builder = self.client.post(&url).json(&body);
        if let Some(key) = &cfg.api_key {
            if !key.trim().is_empty() {
                req_builder = req_builder.bearer_auth(key.trim());
            }
        }

        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(AgentError::Interrupted),
            res = req_builder.send() => res.map_err(|e| AgentError::Provider(format!("HTTP error: {e}")))?,
        };

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(AgentError::Provider(format!(
                "OpenAI API error ({status}): {text}"
            )));
        }

        let sse = parse_sse_stream(resp.bytes_stream());
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<ModelStreamEvent>>(64);

        tokio::spawn(async move {
            let mut sse = sse;
            let mut index_to_tool_id: HashMap<usize, String> = HashMap::new();
            let mut final_stop = StopReason::EndTurn;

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
                        let data = ev.data.trim();
                        if data.is_empty() {
                            continue;
                        }
                        if data == "[DONE]" {
                            break;
                        }
                        let parsed: Value = match serde_json::from_str(data) {
                            Ok(v) => v,
                            Err(_) => continue,
                        };

                        if let Some(usage) = parsed.get("usage").and_then(|u| u.as_object()) {
                            let input_tokens = usage.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                            let output_tokens = usage.get("completion_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                            let cache_read_tokens = usage
                                .get("prompt_tokens_details")
                                .and_then(|d| d.get("cached_tokens"))
                                .and_then(|v| v.as_u64())
                                .or_else(|| usage.get("cached_tokens").and_then(|v| v.as_u64()))
                                .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(|v| v.as_u64()))
                                .filter(|&v| v > 0);
                            let u = Usage {
                                input_tokens,
                                output_tokens,
                                cache_read_tokens,
                                cache_write_tokens: None,
                            };
                            if !u.is_empty() {
                                let _ = tx.send(Ok(ModelStreamEvent::Usage(u))).await;
                            }
                        }

                        if let Some(choices) = parsed.get("choices").and_then(|c| c.as_array()) {
                            for choice in choices {
                                if let Some(reason) = choice.get("finish_reason").and_then(|r| r.as_str()) {
                                    final_stop = match reason {
                                        "tool_calls" => StopReason::ToolUse,
                                        "length" => StopReason::MaxTokens,
                                        "stop" => StopReason::EndTurn,
                                        other => StopReason::Other(other.to_string()),
                                    };
                                }
                                let Some(delta) = choice.get("delta") else { continue; };

                                // Reasoning / thinking content (DeepSeek, oMLX, Qwen, OpenRouter, etc.)
                                if let Some(reasoning) = delta
                                    .get("reasoning_content")
                                    .or_else(|| delta.get("reasoning"))
                                    .and_then(|v| v.as_str())
                                {
                                    if !reasoning.is_empty() {
                                        let _ = tx.send(Ok(ModelStreamEvent::ThinkingDelta(reasoning.to_string()))).await;
                                    }
                                }

                                if let Some(content) = delta.get("content").and_then(|v| v.as_str()) {
                                    if !content.is_empty() {
                                        let _ = tx.send(Ok(ModelStreamEvent::TextDelta(content.to_string()))).await;
                                    }
                                }

                                if let Some(tool_calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                                    for tc in tool_calls {
                                        let idx = tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                                        if let Some(id) = tc.get("id").and_then(|v| v.as_str()) {
                                            let name = tc
                                                .pointer("/function/name")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("")
                                                .to_string();
                                            index_to_tool_id.insert(idx, id.to_string());
                                            let _ = tx.send(Ok(ModelStreamEvent::ToolCallStart {
                                                id: id.to_string(),
                                                name,
                                            })).await;
                                        }
                                        if let Some(args) = tc.pointer("/function/arguments").and_then(|v| v.as_str()) {
                                            if !args.is_empty() {
                                                let id = index_to_tool_id
                                                    .get(&idx)
                                                    .cloned()
                                                    .unwrap_or_else(|| format!("call_{idx}"));
                                                let _ = tx.send(Ok(ModelStreamEvent::ToolCallArgsDelta {
                                                    id,
                                                    delta: args.to_string(),
                                                })).await;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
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

fn encode_openai_messages(system_prompt: Option<&str>, messages: &[Message]) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(system) = system_prompt {
        if !system.trim().is_empty() {
            out.push(json!({
                "role": "system",
                "content": system,
            }));
        }
    }

    for msg in messages {
        match msg.role {
            Role::System => out.push(json!({
                "role": "system",
                "content": msg.plain_text(),
            })),
            Role::User => {
                let mut parts = Vec::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text } => {
                            if !text.is_empty() {
                                parts.push(json!({ "type": "text", "text": text }));
                            }
                        }
                        ContentBlock::Image(img) => {
                            let data_uri =
                                format!("data:{};base64,{}", img.media_type, img.data_base64);
                            parts.push(json!({
                                "type": "image_url",
                                "image_url": { "url": data_uri }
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
                            parts.push(json!({
                                "type": "text",
                                "text": format!("<attachment name=\"{}\">\n{}\n</attachment>", file.filename, body)
                            }));
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    push_or_merge_openai_user(&mut out, parts);
                }
            }
            Role::Assistant => {
                let mut text_parts = Vec::new();
                let mut tool_calls = Vec::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text } => text_parts.push(text.as_str()),
                        ContentBlock::ToolCall(tc) => {
                            tool_calls.push(json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": tc.arguments.to_string(),
                                }
                            }));
                        }
                        _ => {}
                    }
                }
                let mut obj = json!({
                    "role": "assistant",
                    "content": if text_parts.is_empty() { Value::Null } else { json!(text_parts.join("\n")) },
                });
                if !tool_calls.is_empty() {
                    obj["tool_calls"] = Value::Array(tool_calls);
                }
                out.push(obj);
            }
            Role::Tool => {
                let mut image_parts = Vec::new();
                for block in &msg.content {
                    if let ContentBlock::ToolResult(res) = block {
                        out.push(json!({
                            "role": "tool",
                            "tool_call_id": res.tool_call_id,
                            "content": res.text_summary(),
                        }));
                        for item in &res.content {
                            if let ContentBlock::Image(img) = item {
                                let data_uri =
                                    format!("data:{};base64,{}", img.media_type, img.data_base64);
                                image_parts.push(json!({
                                    "type": "image_url",
                                    "image_url": { "url": data_uri }
                                }));
                            }
                        }
                    }
                }
                if !image_parts.is_empty() {
                    let mut user_parts = vec![json!({
                        "type": "text",
                        "text": "Image attachment(s) returned by the preceding tool call:"
                    })];
                    user_parts.extend(image_parts);
                    push_or_merge_openai_user(&mut out, user_parts);
                }
            }
        }
    }

    out
}

fn push_or_merge_openai_user(out: &mut Vec<Value>, mut parts: Vec<Value>) {
    if let Some(last) = out.last_mut() {
        if last.get("role").and_then(|v| v.as_str()) == Some("user") {
            if let Some(content) = last.get_mut("content") {
                match content {
                    Value::Array(arr) => {
                        arr.append(&mut parts);
                        return;
                    }
                    Value::String(existing) => {
                        let mut merged = Vec::with_capacity(1 + parts.len());
                        merged.push(json!({ "type": "text", "text": existing.clone() }));
                        merged.append(&mut parts);
                        *content = Value::Array(merged);
                        return;
                    }
                    _ => {}
                }
            }
        }
    }

    if parts.len() == 1 && parts[0].get("type").and_then(|v| v.as_str()) == Some("text") {
        out.push(json!({
            "role": "user",
            "content": parts[0]["text"],
        }));
    } else {
        out.push(json!({
            "role": "user",
            "content": parts,
        }));
    }
}

fn openai_context_window(model: &str) -> usize {
    let m = model.to_lowercase();
    if m.starts_with("gpt-4.1") {
        1_000_000
    } else if m.starts_with("gpt-5") {
        400_000
    } else if m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4") {
        200_000
    } else {
        128_000
    }
}

pub(crate) fn extract_error_detail(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(|v| v.as_str())
        {
            return truncate_detail(msg, 240);
        }
        if let Some(msg) = val.get("message").and_then(|v| v.as_str()) {
            return truncate_detail(msg, 240);
        }
    }
    truncate_detail(trimmed, 240)
}

fn truncate_detail(s: &str, max_chars: usize) -> String {
    let clean: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max_chars {
        clean
    } else {
        let mut out: String = clean.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

/// Parses model IDs from OpenAI-compatible `/models` JSON payloads.
/// Supports standard `{ "data": [{ "id": "..." }] }`, `{ "models": [...] }`, and bare arrays.
pub fn parse_openai_models_response(body: &Value) -> Vec<String> {
    let items = body
        .get("data")
        .and_then(|v| v.as_array())
        .or_else(|| body.get("models").and_then(|v| v.as_array()))
        .or_else(|| body.as_array());

    let Some(items) = items else {
        return Vec::new();
    };

    let mut models = Vec::new();
    for item in items {
        let id = item
            .as_str()
            .or_else(|| item.get("id").and_then(|v| v.as_str()))
            .or_else(|| item.get("name").and_then(|v| v.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let Some(id) = id {
            let owned = id.to_string();
            if !models.contains(&owned) {
                models.push(owned);
            }
        }
    }
    models.sort();
    models
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_openai_data_models() {
        let body = json!({
            "object": "list",
            "data": [
                { "id": "qwen2.5-coder:32b", "object": "model" },
                { "id": "llama3.3", "object": "model" },
                { "id": "qwen2.5-coder:32b", "object": "model" }
            ]
        });
        assert_eq!(
            parse_openai_models_response(&body),
            vec!["llama3.3".to_string(), "qwen2.5-coder:32b".to_string()]
        );
    }

    #[test]
    fn parses_fallback_models_field_and_bare_array() {
        let models_obj = json!({
            "models": [
                { "name": "deepseek-r1" },
                { "id": "mistral-small" }
            ]
        });
        assert_eq!(
            parse_openai_models_response(&models_obj),
            vec!["deepseek-r1".to_string(), "mistral-small".to_string()]
        );

        let bare = json!(["model-b", "model-a"]);
        assert_eq!(
            parse_openai_models_response(&bare),
            vec!["model-a".to_string(), "model-b".to_string()]
        );
    }

    #[test]
    fn extracts_json_error_message() {
        let err = r#"{"error":{"message":"Invalid API key provided","type":"invalid_request_error"}}"#;
        assert_eq!(extract_error_detail(err), "Invalid API key provided");
    }

    #[test]
    fn single_plain_text_user_message_uses_string_content() {
        let messages = vec![Message::user_text("Hello world")];
        let encoded = encode_openai_messages(Some("Be helpful."), &messages);
        assert_eq!(encoded.len(), 2);
        assert_eq!(encoded[0]["role"], "system");
        assert_eq!(encoded[1]["role"], "user");
        assert_eq!(encoded[1]["content"], json!("Hello world"));
    }

    #[test]
    fn coalesces_consecutive_user_messages_preserving_attachments() {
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

        let encoded = encode_openai_messages(None, &messages);
        assert_eq!(encoded.len(), 3);
        assert_eq!(encoded[0]["role"], "user");
        assert_eq!(encoded[1]["role"], "assistant");
        assert_eq!(encoded[2]["role"], "user");
        assert_eq!(encoded[2]["content"], json!("Thanks"));

        let parts = encoded[0]["content"].as_array().expect("content array");
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0], json!({ "type": "text", "text": "[Scheduled wake-up: Check (s1)]\nRun checks" }));
        assert_eq!(parts[1], json!({ "type": "text", "text": "Also look at this screenshot and log" }));
        assert_eq!(
            parts[2],
            json!({ "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } })
        );
        assert_eq!(parts[3]["type"], "text");
        assert!(parts[3]["text"]
            .as_str()
            .unwrap()
            .contains("<attachment name=\"app.log\">"));
    }

    #[test]
    fn mid_loop_user_message_after_tool_result_encodes_tool_then_user() {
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

        let encoded = encode_openai_messages(None, &messages);
        assert_eq!(encoded.len(), 4);
        assert_eq!(encoded[0]["role"], "user");
        assert_eq!(encoded[1]["role"], "assistant");
        assert_eq!(encoded[2]["role"], "tool");
        assert_eq!(encoded[2]["tool_call_id"], "call_1");
        assert_eq!(encoded[3]["role"], "user");
        assert_eq!(encoded[3]["content"], json!("Actually check README.md instead."));
    }
}
