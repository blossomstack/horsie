use crate::sse::parse_sse_stream;
use async_trait::async_trait;
use futures::StreamExt;
use jarvis_core::{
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
    config: RwLock<OpenAiConfig>,
    client: reqwest::Client,
}

impl OpenAiCompatibleProvider {
    pub fn new(config: OpenAiConfig) -> Self {
        Self {
            config: RwLock::new(config),
            client: reqwest::Client::new(),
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
}

#[async_trait]
impl ModelProvider for OpenAiCompatibleProvider {
    fn id(&self) -> &str {
        // Static or known ID; for dynamic custom providers, see `CustomOpenAiProvider`.
        "openai"
    }

    fn name(&self) -> &str {
        "OpenAI Compatible"
    }

    fn models(&self) -> Vec<ModelInfo> {
        let cfg = self.config.read().expect("openai config lock poisoned");
        cfg.models
            .iter()
            .map(|m| ModelInfo {
                id: m.clone(),
                name: m.clone(),
                provider_id: cfg.id.clone(),
                context_window: Some(128_000),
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

        let mut messages = Vec::new();
        if let Some(system) = &request.system_prompt {
            if !system.trim().is_empty() {
                messages.push(json!({
                    "role": "system",
                    "content": system,
                }));
            }
        }

        for msg in &request.messages {
            messages.extend(encode_message(msg));
        }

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
                            let _ = tx.send(Ok(ModelStreamEvent::Usage(Usage {
                                input_tokens,
                                output_tokens,
                                cache_read_tokens: None,
                                cache_write_tokens: None,
                            }))).await;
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

fn encode_message(msg: &Message) -> Vec<Value> {
    match msg.role {
        Role::System => vec![json!({
            "role": "system",
            "content": msg.plain_text(),
        })],
        Role::User => {
            let mut parts = Vec::new();
            for block in &msg.content {
                match block {
                    ContentBlock::Text { text } => {
                        parts.push(json!({ "type": "text", "text": text }));
                    }
                    ContentBlock::Image(img) => {
                        let data_uri = format!("data:{};base64,{}", img.media_type, img.data_base64);
                        parts.push(json!({
                            "type": "image_url",
                            "image_url": { "url": data_uri }
                        }));
                    }
                    ContentBlock::File(file) => {
                        let body = file
                            .text_content
                            .clone()
                            .unwrap_or_else(|| format!("[Binary file: {} ({} bytes)]", file.filename, file.size_bytes));
                        parts.push(json!({
                            "type": "text",
                            "text": format!("<attachment name=\"{}\">\n{}\n</attachment>", file.filename, body)
                        }));
                    }
                    _ => {}
                }
            }
            if parts.len() == 1 && parts[0].get("type").and_then(|v| v.as_str()) == Some("text") {
                vec![json!({
                    "role": "user",
                    "content": parts[0]["text"],
                })]
            } else {
                vec![json!({
                    "role": "user",
                    "content": parts,
                })]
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
            vec![obj]
        }
        Role::Tool => {
            let mut out = Vec::new();
            for block in &msg.content {
                if let ContentBlock::ToolResult(res) = block {
                    out.push(json!({
                        "role": "tool",
                        "tool_call_id": res.tool_call_id,
                        "content": res.text_summary(),
                    }));
                }
            }
            out
        }
    }
}
