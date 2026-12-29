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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub models: Vec<String>,
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            base_url: std::env::var("ANTHROPIC_BASE_URL")
                .unwrap_or_else(|_| "https://api.anthropic.com".to_string()),
            api_key: std::env::var("ANTHROPIC_API_KEY").ok(),
            models: vec![
                "claude-opus-5-5".to_string(),
                "claude-sonnet-5-5".to_string(),
                "claude-haiku-5-5".to_string(),
                "claude-fable-5-2".to_string(),
            ],
        }
    }
}

pub struct AnthropicProvider {
    config: RwLock<AnthropicConfig>,
    client: reqwest::Client,
}

impl AnthropicProvider {
    pub fn new(config: AnthropicConfig) -> Self {
        Self {
            config: RwLock::new(config),
            client: reqwest::Client::new(),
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
        "anthropic"
    }

    fn name(&self) -> &str {
        "Anthropic"
    }

    fn models(&self) -> Vec<ModelInfo> {
        let cfg = self.config.read().expect("anthropic config lock poisoned");
        cfg.models
            .iter()
            .map(|m| ModelInfo {
                id: m.clone(),
                name: m.clone(),
                provider_id: "anthropic".to_string(),
                context_window: Some(200_000),
                capabilities: ModelCapabilities::default(),
            })
            .collect()
    }

    async fn stream(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelEventStream> {
        let cfg = self.config.read().expect("anthropic config lock poisoned").clone();
        let api_key = cfg
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AgentError::Provider(
                    "ANTHROPIC_API_KEY is not set. Configure it in Settings or environment."
                        .to_string(),
                )
            })?
            .to_string();

        let url = format!("{}/v1/messages", cfg.base_url.trim_end_matches('/'));
        let mut messages = encode_anthropic_messages(&request.messages);
        apply_anthropic_message_cache_control(&mut messages);

        let max_tokens = request.max_tokens.unwrap_or(16384);
        let mut body = json!({
            "model": request.model,
            "max_tokens": max_tokens,
            "messages": messages,
            "stream": true,
        });

        if let Some(sys) = &request.system_prompt {
            if !sys.trim().is_empty() {
                body["system"] = json!([{
                    "type": "text",
                    "text": sys,
                    "cache_control": { "type": "ephemeral" },
                }]);
            }
        }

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
            if let Some(last_tool) = tools.last_mut().and_then(|v| v.as_object_mut()) {
                last_tool.insert("cache_control".to_string(), json!({ "type": "ephemeral" }));
            }
            body["tools"] = Value::Array(tools);
        }

        let req = self
            .client
            .post(&url)
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01")
            .json(&body);

        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(AgentError::Interrupted),
            res = req.send() => res.map_err(|e| AgentError::Provider(format!("HTTP error: {e}")))?,
        };

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(AgentError::Provider(format!(
                "Anthropic API error ({status}): {text}"
            )));
        }

        let sse = parse_sse_stream(resp.bytes_stream());
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<ModelStreamEvent>>(64);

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
                                let msg = parsed
                                    .pointer("/error/message")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("Anthropic stream error")
                                    .to_string();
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

fn encode_anthropic_messages(messages: &[Message]) -> Vec<Value> {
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
                        ContentBlock::Thinking { text, signature } => {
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

        let encoded = encode_anthropic_messages(&messages);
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

        let encoded = encode_anthropic_messages(&messages);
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
}
