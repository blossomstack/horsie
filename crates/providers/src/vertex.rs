use crate::sse::parse_sse_stream;
use async_trait::async_trait;
use futures::StreamExt;
use horsie_core::{
    AgentError, ContentBlock, Message, ModelCapabilities, ModelEventStream, ModelInfo,
    ModelProvider, ModelRequest, ModelStreamEvent, Result, Role, StopReason, ThinkingLevel, Usage,
    new_id,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::RwLock;
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VertexConfig {
    pub project_id: String,
    pub location: String,
    pub models: Vec<String>,
    #[serde(default = "default_true")]
    pub include_thoughts: bool,
}

fn default_true() -> bool {
    true
}

impl Default for VertexConfig {
    fn default() -> Self {
        let project_id = std::env::var("GOOGLE_CLOUD_PROJECT")
            .or_else(|_| std::env::var("VERTEX_PROJECT_ID"))
            .or_else(|_| std::env::var("GCLOUD_PROJECT"))
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(detect_adc_quota_project)
            .unwrap_or_default();

        let location = std::env::var("GOOGLE_CLOUD_LOCATION")
            .or_else(|_| std::env::var("VERTEX_LOCATION"))
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "global".to_string());

        Self {
            project_id,
            location,
            models: vec![
                "gemini-2.5-pro".to_string(),
                "gemini-2.5-flash".to_string(),
            ],
            include_thoughts: true,
        }
    }
}

#[derive(Debug, Clone)]
struct CachedToken {
    access_token: String,
    quota_project_id: Option<String>,
    expires_at: Instant,
}

#[derive(Debug, Deserialize)]
struct AdcFile {
    #[serde(rename = "type")]
    cred_type: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
    refresh_token: Option<String>,
    quota_project_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OAuthTokenResponse {
    access_token: String,
    #[serde(default = "default_expires")]
    expires_in: u64,
}

fn default_expires() -> u64 {
    3600
}

pub fn adc_credentials_path() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("GOOGLE_APPLICATION_CREDENTIALS") {
        let p = PathBuf::from(path);
        if p.exists() {
            return Some(p);
        }
    }
    let home = dirs::home_dir()?;
    let default_path = home
        .join(".config")
        .join("gcloud")
        .join("application_default_credentials.json");
    if default_path.exists() {
        Some(default_path)
    } else {
        None
    }
}

fn detect_adc_quota_project() -> Option<String> {
    let path = adc_credentials_path()?;
    let raw = std::fs::read_to_string(path).ok()?;
    let parsed: AdcFile = serde_json::from_str(&raw).ok()?;
    parsed.quota_project_id
}

pub fn detect_adc_status() -> String {
    if std::env::var("GOOGLE_OAUTH_ACCESS_TOKEN")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
    {
        return "ADC ready: GOOGLE_OAUTH_ACCESS_TOKEN env var".to_string();
    }
    if let Some(path) = adc_credentials_path() {
        let cred_type = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<AdcFile>(&s).ok())
            .and_then(|f| f.cred_type)
            .unwrap_or_else(|| "unknown".to_string());
        return format!("ADC detected ({cred_type}): {}", path.display());
    }
    "No ADC file found — run `gcloud auth application-default login` or set GOOGLE_APPLICATION_CREDENTIALS".to_string()
}

/// Google Cloud Vertex AI provider authenticated via Application Default Credentials (ADC).
pub struct VertexProvider {
    config: RwLock<VertexConfig>,
    token_cache: AsyncMutex<Option<CachedToken>>,
    client: reqwest::Client,
}

impl VertexProvider {
    pub fn new(config: VertexConfig) -> Self {
        Self {
            config: RwLock::new(config),
            token_cache: AsyncMutex::new(None),
            client: reqwest::Client::new(),
        }
    }

    pub fn current_config(&self) -> VertexConfig {
        self.config.read().expect("vertex config lock poisoned").clone()
    }

    pub fn update_config(&self, config: VertexConfig) {
        let mut guard = self.config.write().expect("vertex config lock poisoned");
        *guard = config;
    }

    pub fn add_model(&self, model_id: String) {
        let trimmed = model_id.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        let mut guard = self.config.write().expect("vertex config lock poisoned");
        if !guard.models.contains(&trimmed) {
            guard.models.push(trimmed);
        }
    }

    pub fn remove_model(&self, model_id: &str) {
        let mut guard = self.config.write().expect("vertex config lock poisoned");
        guard.models.retain(|m| m != model_id);
    }

    /// Queries Vertex AI's publisher models endpoint using ADC to discover available Google models.
    pub async fn fetch_available_models(&self) -> Result<Vec<String>> {
        let cfg = self.current_config();
        let (token, quota_project) = self.resolve_adc_token().await?;

        let region = if cfg.location.trim().is_empty() || cfg.location.trim() == "global" {
            "us-central1"
        } else {
            cfg.location.trim()
        };

        let billing_project = quota_project
            .filter(|p| !p.trim().is_empty())
            .unwrap_or_else(|| cfg.project_id.clone());

        let mut models = Vec::new();
        let mut page_token: Option<String> = None;

        for _ in 0..10 {
            let mut url = format!(
                "https://{region}-aiplatform.googleapis.com/v1beta1/publishers/google/models?pageSize=100"
            );
            if let Some(pt) = &page_token {
                url.push_str("&pageToken=");
                url.push_str(pt);
            }

            let mut req = self.client.get(&url).bearer_auth(&token);
            if !billing_project.trim().is_empty() {
                req = req.header("x-goog-user-project", billing_project.trim());
            }

            let resp = req
                .send()
                .await
                .map_err(|e| AgentError::Provider(format!("Failed to list Vertex models: {e}")))?;

            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                return Err(AgentError::Provider(format!(
                    "Vertex list models error ({status}): {text}"
                )));
            }

            let body: Value = resp.json().await.map_err(|e| {
                AgentError::Provider(format!("Invalid Vertex models response: {e}"))
            })?;

            if let Some(arr) = body.get("publisherModels").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                        let id = name.rsplit('/').next().unwrap_or(name).to_string();
                        if !id.is_empty() && !models.contains(&id) {
                            models.push(id);
                        }
                    }
                }
            }

            match body
                .get("nextPageToken")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                Some(next) => page_token = Some(next.to_string()),
                None => break,
            }
        }

        // Put `gemini-*` models first (newest first), then all other Vertex models alphabetically.
        models.sort_by(|a, b| {
            let a_gem = a.starts_with("gemini");
            let b_gem = b.starts_with("gemini");
            match (a_gem, b_gem) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                (true, true) => b.cmp(a),
                (false, false) => a.cmp(b),
            }
        });
        Ok(models)
    }

    /// Resolves a bearer access token via ADC (env token -> authorized_user refresh -> gcloud CLI).
    pub async fn resolve_adc_token(&self) -> Result<(String, Option<String>)> {
        if let Ok(token) = std::env::var("GOOGLE_OAUTH_ACCESS_TOKEN") {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                return Ok((trimmed.to_string(), detect_adc_quota_project()));
            }
        }

        let mut cache = self.token_cache.lock().await;
        if let Some(cached) = cache.as_ref() {
            if Instant::now() + Duration::from_secs(60) < cached.expires_at {
                return Ok((
                    cached.access_token.clone(),
                    cached.quota_project_id.clone(),
                ));
            }
        }

        // 1. Try direct OAuth refresh from ADC JSON (`authorized_user`)
        if let Some(path) = adc_credentials_path() {
            if let Ok(raw) = tokio::fs::read_to_string(&path).await {
                if let Ok(adc) = serde_json::from_str::<AdcFile>(&raw) {
                    if adc.cred_type.as_deref() == Some("authorized_user") {
                        if let (Some(client_id), Some(client_secret), Some(refresh_token)) =
                            (adc.client_id, adc.client_secret, adc.refresh_token)
                        {
                            let resp = self
                                .client
                                .post("https://oauth2.googleapis.com/token")
                                .form(&[
                                    ("client_id", client_id.as_str()),
                                    ("client_secret", client_secret.as_str()),
                                    ("refresh_token", refresh_token.as_str()),
                                    ("grant_type", "refresh_token"),
                                ])
                                .send()
                                .await
                                .map_err(|e| {
                                    AgentError::Provider(format!("ADC token refresh failed: {e}"))
                                })?;

                            if resp.status().is_success() {
                                let token_resp: OAuthTokenResponse =
                                    resp.json().await.map_err(|e| {
                                        AgentError::Provider(format!(
                                            "Invalid ADC token response: {e}"
                                        ))
                                    })?;
                                let ttl = token_resp.expires_in.max(120);
                                let quota_project = adc.quota_project_id.clone();
                                *cache = Some(CachedToken {
                                    access_token: token_resp.access_token.clone(),
                                    quota_project_id: quota_project.clone(),
                                    expires_at: Instant::now() + Duration::from_secs(ttl),
                                });
                                return Ok((token_resp.access_token, quota_project));
                            }
                        }
                    }
                }
            }
        }

        // 2. Fallback to `gcloud auth application-default print-access-token`
        let output = tokio::process::Command::new("gcloud")
            .args(["auth", "application-default", "print-access-token"])
            .output()
            .await
            .map_err(|e| {
                AgentError::Provider(format!(
                    "Failed to obtain ADC token (no authorized_user ADC file and `gcloud` failed: {e}). Run `gcloud auth application-default login`."
                ))
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(AgentError::Provider(format!(
                "ADC authentication failed: {}. Run `gcloud auth application-default login`.",
                stderr.trim()
            )));
        }

        let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if token.is_empty() {
            return Err(AgentError::Provider(
                "gcloud returned an empty access token".to_string(),
            ));
        }

        let quota_project = detect_adc_quota_project();
        *cache = Some(CachedToken {
            access_token: token.clone(),
            quota_project_id: quota_project.clone(),
            expires_at: Instant::now() + Duration::from_secs(45 * 60),
        });

        Ok((token, quota_project))
    }

    fn endpoint_url(project: &str, location: &str, api_version: &str, model: &str) -> String {
        let model = model.trim();
        let location = if location.trim().is_empty() {
            "global"
        } else {
            location.trim()
        };
        let host = if location == "global" {
            "https://aiplatform.googleapis.com".to_string()
        } else {
            format!("https://{location}-aiplatform.googleapis.com")
        };
        format!(
            "{host}/{api_version}/projects/{project}/locations/{location}/publishers/google/models/{model}:streamGenerateContent?alt=sse"
        )
    }

    fn candidate_urls(cfg: &VertexConfig, model: &str) -> Result<Vec<String>> {
        let project = cfg.project_id.trim();
        if project.is_empty() {
            return Err(AgentError::Provider(
                "Vertex AI Project ID is not configured. Set it in Settings -> Vertex AI."
                    .to_string(),
            ));
        }
        let loc = if cfg.location.trim().is_empty() {
            "global"
        } else {
            cfg.location.trim()
        };
        let mut urls = vec![
            Self::endpoint_url(project, loc, "v1", model),
            Self::endpoint_url(project, loc, "v1beta1", model),
        ];
        if loc != "global" {
            urls.push(Self::endpoint_url(project, "global", "v1beta1", model));
            urls.push(Self::endpoint_url(project, "global", "v1", model));
        }
        Ok(urls)
    }
}

#[async_trait]
impl ModelProvider for VertexProvider {
    fn id(&self) -> &str {
        "vertex"
    }

    fn name(&self) -> &str {
        "Google Vertex AI (ADC)"
    }

    fn models(&self) -> Vec<ModelInfo> {
        let cfg = self.config.read().expect("vertex config lock poisoned");
        cfg.models
            .iter()
            .map(|m| ModelInfo {
                id: m.clone(),
                name: m.clone(),
                provider_id: "vertex".to_string(),
                context_window: Some(1_000_000),
                capabilities: ModelCapabilities::default(),
            })
            .collect()
    }

    async fn stream(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelEventStream> {
        let cfg = self.current_config();
        let urls = Self::candidate_urls(&cfg, &request.model)?;

        let (token, quota_project) = tokio::select! {
            _ = cancel.cancelled() => return Err(AgentError::Interrupted),
            res = self.resolve_adc_token() => res?,
        };

        let contents = encode_vertex_contents(&request.messages);
        let mut body = json!({
            "contents": contents,
        });

        if let Some(sys) = &request.system_prompt {
            if !sys.trim().is_empty() {
                body["systemInstruction"] = json!({
                    "parts": [{ "text": sys }]
                });
            }
        }

        let mut gen_cfg = json!({});
        if let Some(max_tokens) = request.max_tokens {
            gen_cfg["maxOutputTokens"] = json!(max_tokens);
        }
        if let Some(temp) = request.temperature {
            gen_cfg["temperature"] = json!(temp);
        }
        let model_lower = request.model.to_ascii_lowercase();
        let uses_thinking_level = uses_thinking_level_api(&model_lower);

        match request.thinking_level {
            Some(ThinkingLevel::Off) => {
                if uses_thinking_level {
                    // Gemini 3/4 Flash & Hydrogen models accept `MINIMAL`; Pro/Neon models require `LOW` minimum.
                    let level = if model_lower.contains("flash") || model_lower.contains("hydrogen") {
                        "MINIMAL"
                    } else {
                        "LOW"
                    };
                    gen_cfg["thinkingConfig"] = json!({
                        "includeThoughts": false,
                        "thinkingLevel": level
                    });
                } else {
                    gen_cfg["thinkingConfig"] = json!({
                        "includeThoughts": false,
                        "thinkingBudget": 0
                    });
                }
            }
            Some(ThinkingLevel::Low) => {
                if uses_thinking_level {
                    gen_cfg["thinkingConfig"] = json!({
                        "includeThoughts": true,
                        "thinkingLevel": "LOW"
                    });
                } else {
                    gen_cfg["thinkingConfig"] = json!({
                        "includeThoughts": true,
                        "thinkingBudget": 1024
                    });
                }
            }
            Some(ThinkingLevel::Medium) => {
                if uses_thinking_level {
                    gen_cfg["thinkingConfig"] = json!({
                        "includeThoughts": true,
                        "thinkingLevel": "MEDIUM"
                    });
                } else {
                    gen_cfg["thinkingConfig"] = json!({
                        "includeThoughts": true,
                        "thinkingBudget": 4096
                    });
                }
            }
            Some(ThinkingLevel::High) => {
                if uses_thinking_level {
                    gen_cfg["thinkingConfig"] = json!({
                        "includeThoughts": true,
                        "thinkingLevel": "HIGH"
                    });
                } else {
                    gen_cfg["thinkingConfig"] = json!({
                        "includeThoughts": true,
                        "thinkingBudget": 12288
                    });
                }
            }
            None => {
                if cfg.include_thoughts {
                    gen_cfg["thinkingConfig"] = json!({
                        "includeThoughts": true
                    });
                }
            }
        }
        body["generationConfig"] = gen_cfg;

        if !request.tools.is_empty() {
            let decls: Vec<Value> = request
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "parameters": sanitize_vertex_schema(&t.input_schema),
                    })
                })
                .collect();
            body["tools"] = json!([{
                "functionDeclarations": decls
            }]);
        }

        let billing_project = quota_project
            .filter(|p| !p.trim().is_empty())
            .unwrap_or_else(|| cfg.project_id.clone());

        let mut resp_opt = None;
        let mut last_error = String::new();

        for url in &urls {
            let mut req_builder = self.client.post(url).bearer_auth(&token).json(&body);
            if !billing_project.trim().is_empty() {
                req_builder = req_builder.header("x-goog-user-project", billing_project.trim());
            }

            let resp = tokio::select! {
                _ = cancel.cancelled() => return Err(AgentError::Interrupted),
                res = req_builder.send() => res.map_err(|e| AgentError::Provider(format!("Vertex HTTP error ({url}): {e}")))?,
            };

            if resp.status().is_success() {
                resp_opt = Some(resp);
                break;
            }

            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            last_error = format!("Vertex AI API error ({status}) at {url}: {text}");

            // Only retry alternate api_version / global location on 404 Not Found.
            if status != reqwest::StatusCode::NOT_FOUND {
                return Err(AgentError::Provider(last_error));
            }
        }

        let resp = match resp_opt {
            Some(r) => r,
            None => return Err(AgentError::Provider(last_error)),
        };

        let sse = parse_sse_stream(resp.bytes_stream());
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<ModelStreamEvent>>(64);

        tokio::spawn(async move {
            let mut sse = sse;
            let mut final_stop = StopReason::EndTurn;
            let mut saw_tool_call = false;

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
                        let parsed: Value = match serde_json::from_str(data) {
                            Ok(v) => v,
                            Err(_) => continue,
                        };

                        if let Some(usage) = parsed.get("usageMetadata") {
                            let input_tokens = usage.get("promptTokenCount").and_then(|v| v.as_u64()).unwrap_or(0);
                            let candidates_tokens = usage.get("candidatesTokenCount").and_then(|v| v.as_u64()).unwrap_or(0);
                            let thoughts_tokens = usage.get("thoughtsTokenCount").and_then(|v| v.as_u64()).unwrap_or(0);
                            let output_tokens = candidates_tokens.saturating_add(thoughts_tokens);
                            let cache_read = usage
                                .get("cachedContentTokenCount")
                                .and_then(|v| v.as_u64())
                                .filter(|&v| v > 0);
                            let u = Usage {
                                input_tokens,
                                output_tokens,
                                cache_read_tokens: cache_read,
                                cache_write_tokens: None,
                            };
                            if !u.is_empty() {
                                let _ = tx.send(Ok(ModelStreamEvent::Usage(u))).await;
                            }
                        }

                        if let Some(candidates) = parsed.get("candidates").and_then(|c| c.as_array()) {
                            for cand in candidates {
                                if let Some(reason) = cand.get("finishReason").and_then(|r| r.as_str()) {
                                    final_stop = match reason {
                                        "STOP" => if saw_tool_call { StopReason::ToolUse } else { StopReason::EndTurn },
                                        "MAX_TOKENS" => StopReason::MaxTokens,
                                        other => StopReason::Other(other.to_string()),
                                    };
                                }

                                if let Some(parts) = cand.pointer("/content/parts").and_then(|p| p.as_array()) {
                                    for part in parts {
                                        let is_thought = part.get("thought").and_then(|v| v.as_bool()).unwrap_or(false);
                                        let part_sig = part
                                            .get("thoughtSignature")
                                            .or_else(|| part.get("thought_signature"))
                                            .and_then(|v| v.as_str())
                                            .map(ToString::to_string);

                                        if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                                            if !text.is_empty() {
                                                if is_thought {
                                                    let _ = tx.send(Ok(ModelStreamEvent::ThinkingDelta(text.to_string()))).await;
                                                    if let Some(sig) = part_sig.clone() {
                                                        let _ = tx.send(Ok(ModelStreamEvent::ThinkingSignature(sig))).await;
                                                    }
                                                } else {
                                                    let _ = tx.send(Ok(ModelStreamEvent::TextDelta(text.to_string()))).await;
                                                }
                                            }
                                        }
                                        if let Some(fc) = part.get("functionCall") {
                                            saw_tool_call = true;
                                            let name = fc.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                            let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                                            let call_id = format!("vertex_{}", new_id());
                                            let _ = tx.send(Ok(ModelStreamEvent::ToolCallStart {
                                                id: call_id.clone(),
                                                name,
                                            })).await;
                                            let _ = tx.send(Ok(ModelStreamEvent::ToolCallArgsDelta {
                                                id: call_id.clone(),
                                                delta: args.to_string(),
                                            })).await;
                                            if let Some(sig) = part_sig {
                                                let _ = tx.send(Ok(ModelStreamEvent::ToolCallMeta {
                                                    id: call_id.clone(),
                                                    key: "thoughtSignature".to_string(),
                                                    value: Value::String(sig),
                                                })).await;
                                            }
                                            let _ = tx.send(Ok(ModelStreamEvent::ToolCallEnd { id: call_id })).await;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if saw_tool_call && final_stop == StopReason::EndTurn {
                final_stop = StopReason::ToolUse;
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

fn encode_vertex_contents(messages: &[Message]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut pending_tool_names: Vec<String> = Vec::new();
    let mut last_was_tool_response = false;

    for msg in messages {
        match msg.role {
            Role::System => {}
            Role::User => {
                // If a previous turn had unanswered tool calls (e.g. interrupted mid-tool),
                // close them with synthetic interrupted functionResponse + model ack first.
                if !pending_tool_names.is_empty() {
                    let responses: Vec<Value> = pending_tool_names
                        .drain(..)
                        .map(|name| {
                            json!({
                                "functionResponse": {
                                    "name": name,
                                    "response": {
                                        "result": "(Tool execution interrupted by user.)",
                                        "is_error": true,
                                    }
                                }
                            })
                        })
                        .collect();
                    out.push(json!({
                        "role": "user",
                        "parts": responses,
                    }));
                    out.push(json!({
                        "role": "model",
                        "parts": [{ "text": "(Interrupted by user.)" }],
                    }));
                    last_was_tool_response = false;
                } else if last_was_tool_response {
                    // Never merge a new user text turn into a `functionResponse` turn;
                    // separate them with a brief model ack so turn alternation stays valid.
                    out.push(json!({
                        "role": "model",
                        "parts": [{ "text": "(Tool results received.)" }],
                    }));
                    last_was_tool_response = false;
                }

                let mut parts = Vec::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text } => {
                            if !text.is_empty() {
                                parts.push(json!({ "text": text }));
                            }
                        }
                        ContentBlock::Image(img) => {
                            parts.push(json!({
                                "inlineData": {
                                    "mimeType": img.media_type,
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
                            parts.push(json!({
                                "text": format!(
                                    "<attachment name=\"{}\">\n{}\n</attachment>",
                                    file.filename, body
                                )
                            }));
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    push_or_merge_vertex(&mut out, "user", parts);
                }
            }
            Role::Assistant => {
                let mut parts = Vec::new();
                let mut new_tool_names = Vec::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text } => {
                            if !text.is_empty() {
                                parts.push(json!({ "text": text }));
                            }
                        }
                        ContentBlock::ToolCall(tc) => {
                            new_tool_names.push(tc.name.clone());
                            let sig = tc
                                .provider_meta
                                .get("thoughtSignature")
                                .and_then(|v| v.as_str())
                                .unwrap_or("skip_thought_signature_validator");
                            parts.push(json!({
                                "functionCall": {
                                    "name": tc.name,
                                    "args": tc.arguments,
                                },
                                "thoughtSignature": sig,
                            }));
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    let merged_into_model = out
                        .last()
                        .and_then(|v| v.get("role"))
                        .and_then(|v| v.as_str())
                        == Some("model");
                    if merged_into_model {
                        pending_tool_names.extend(new_tool_names);
                    } else {
                        pending_tool_names = new_tool_names;
                    }
                    last_was_tool_response = false;
                    push_or_merge_vertex(&mut out, "model", parts);
                }
            }
            Role::Tool => {
                let mut parts = Vec::new();
                for block in &msg.content {
                    if let ContentBlock::ToolResult(res) = block {
                        if let Some(pos) =
                            pending_tool_names.iter().position(|n| n == &res.tool_name)
                        {
                            pending_tool_names.remove(pos);
                        }
                        // Vertex AI v1beta1 requires multimodal tool attachments to live inside
                        // `functionResponse.parts` (FunctionResponsePart with `inlineData`), NOT
                        // as sibling `inlineData` parts alongside `functionResponse` in `Content.parts`.
                        let media_parts: Vec<Value> = res
                            .content
                            .iter()
                            .filter_map(|item| match item {
                                ContentBlock::Image(img) => Some(json!({
                                    "inlineData": {
                                        "mimeType": img.media_type,
                                        "data": img.data_base64,
                                    }
                                })),
                                _ => None,
                            })
                            .collect();
                        let mut fn_response = json!({
                            "name": res.tool_name,
                            "response": {
                                "result": res.text_summary(),
                                "is_error": res.is_error,
                            }
                        });
                        if !media_parts.is_empty() {
                            fn_response["parts"] = Value::Array(media_parts);
                        }
                        parts.push(json!({
                            "functionResponse": fn_response,
                        }));
                    }
                }
                if !parts.is_empty() {
                    if last_was_tool_response {
                        push_or_merge_vertex(&mut out, "user", parts);
                    } else {
                        out.push(json!({
                            "role": "user",
                            "parts": parts,
                        }));
                    }
                    last_was_tool_response = true;
                }
            }
        }
    }

    // Vertex AI rejects requests ending with a `model` turn.
    if out
        .last()
        .and_then(|v| v.get("role"))
        .and_then(|v| v.as_str())
        == Some("model")
    {
        if !pending_tool_names.is_empty() {
            let responses: Vec<Value> = pending_tool_names
                .drain(..)
                .map(|name| {
                    json!({
                        "functionResponse": {
                            "name": name,
                            "response": {
                                "result": "(Tool execution interrupted by user.)",
                                "is_error": true,
                            }
                        }
                    })
                })
                .collect();
            out.push(json!({
                "role": "user",
                "parts": responses,
            }));
        } else {
            out.push(json!({
                "role": "user",
                "parts": [{ "text": "Continue." }],
            }));
        }
    }

    out
}

fn push_or_merge_vertex(out: &mut Vec<Value>, role: &str, mut parts: Vec<Value>) {
    if let Some(last) = out.last_mut() {
        if last.get("role").and_then(|v| v.as_str()) == Some(role) {
            if let Some(arr) = last.get_mut("parts").and_then(|v| v.as_array_mut()) {
                arr.append(&mut parts);
                return;
            }
        }
    }
    out.push(json!({
        "role": role,
        "parts": parts,
    }));
}

/// Normalize a JSON Schema value into Vertex AI's OpenAPI 3.0 Schema subset.
///
/// Vertex AI's `Schema` proto requires scalar `type` (not `["string", "null"]`)
/// and string-only `enum` arrays (no `null` elements).
fn sanitize_vertex_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            let mut nullable = map
                .get("nullable")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            for (k, v) in map {
                match k.as_str() {
                    "$schema" => continue,
                    "type" => {
                        if let Value::Array(arr) = v {
                            let mut non_null_type: Option<String> = None;
                            for item in arr {
                                if let Some(s) = item.as_str() {
                                    if s.eq_ignore_ascii_case("null") {
                                        nullable = true;
                                    } else if non_null_type.is_none() {
                                        non_null_type = Some(s.to_string());
                                    }
                                }
                            }
                            if let Some(t) = non_null_type {
                                out.insert("type".to_string(), Value::String(t));
                            }
                        } else {
                            out.insert("type".to_string(), v.clone());
                        }
                    }
                    "enum" => {
                        if let Value::Array(arr) = v {
                            let mut filtered = Vec::with_capacity(arr.len());
                            for item in arr {
                                if item.is_null() {
                                    nullable = true;
                                } else if let Some(s) = item.as_str() {
                                    filtered.push(Value::String(s.to_string()));
                                } else {
                                    filtered.push(Value::String(item.to_string()));
                                }
                            }
                            out.insert("enum".to_string(), Value::Array(filtered));
                        } else {
                            out.insert("enum".to_string(), v.clone());
                        }
                    }
                    "properties" => {
                        if let Value::Object(props) = v {
                            let mut new_props = serde_json::Map::with_capacity(props.len());
                            for (pk, pv) in props {
                                new_props.insert(pk.clone(), sanitize_vertex_schema(pv));
                            }
                            out.insert("properties".to_string(), Value::Object(new_props));
                        } else {
                            out.insert("properties".to_string(), v.clone());
                        }
                    }
                    "items" => {
                        out.insert("items".to_string(), sanitize_vertex_schema(v));
                    }
                    "anyOf" | "oneOf" | "allOf" => {
                        if let Value::Array(arr) = v {
                            out.insert(
                                k.clone(),
                                Value::Array(arr.iter().map(sanitize_vertex_schema).collect()),
                            );
                        } else {
                            out.insert(k.clone(), v.clone());
                        }
                    }
                    _ => {
                        out.insert(k.clone(), v.clone());
                    }
                }
            }

            if nullable {
                out.insert("nullable".to_string(), Value::Bool(true));
            }

            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sanitize_vertex_schema).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use horsie_core::{ToolCall, ToolResult};
    use std::collections::BTreeMap;

    #[test]
    fn thinking_only_interrupted_assistant_after_tool_results_does_not_merge_user_into_tool_turn() {
        let messages = vec![
            Message::user_text("inspect the repo"),
            Message::assistant(vec![ContentBlock::ToolCall(ToolCall {
                id: "call_1".to_string(),
                name: "read".to_string(),
                arguments: json!({ "path": "Cargo.toml" }),
                provider_meta: BTreeMap::new(),
            })]),
            Message::tool_result(ToolResult::text("call_1", "read", "ok")),
            // Interrupted mid-thought: assistant message has only a Thinking block.
            Message::assistant(vec![ContentBlock::Thinking {
                text: "Analyzing...".to_string(),
                signature: None,
            }]),
            Message::user_text("ask me a question then."),
        ];

        let encoded = encode_vertex_contents(&messages);
        let roles: Vec<&str> = encoded
            .iter()
            .filter_map(|v| v.get("role").and_then(|r| r.as_str()))
            .collect();

        assert_eq!(roles, vec!["user", "model", "user", "model", "user"]);

        // Turn 2 (index 2) must contain only the functionResponse, not the follow-up user text.
        let tool_parts = encoded[2]["parts"].as_array().unwrap();
        assert_eq!(tool_parts.len(), 1);
        assert!(tool_parts[0].get("functionResponse").is_some());

        // Turn 3 (index 3) is the synthetic model ack separating tool response from new user turn.
        assert_eq!(encoded[3]["role"], "model");

        // Turn 4 (index 4) is the follow-up user message.
        let final_parts = encoded[4]["parts"].as_array().unwrap();
        assert_eq!(final_parts.len(), 1);
        assert_eq!(final_parts[0]["text"], "ask me a question then.");
    }

    #[test]
    fn thinking_only_assistant_after_unanswered_tool_call_still_closes_tool_call() {
        let messages = vec![
            Message::user_text("run a tool"),
            Message::assistant(vec![ContentBlock::ToolCall(ToolCall {
                id: "call_1".to_string(),
                name: "bash".to_string(),
                arguments: json!({ "command": "ls" }),
                provider_meta: BTreeMap::new(),
            })]),
            Message::assistant(vec![ContentBlock::Thinking {
                text: "partial".to_string(),
                signature: None,
            }]),
            Message::user_text("never mind"),
        ];

        let encoded = encode_vertex_contents(&messages);
        let roles: Vec<&str> = encoded
            .iter()
            .filter_map(|v| v.get("role").and_then(|r| r.as_str()))
            .collect();

        assert_eq!(roles, vec!["user", "model", "user", "model", "user"]);
        assert!(encoded[2]["parts"][0].get("functionResponse").is_some());
        assert_eq!(encoded[4]["parts"][0]["text"], "never mind");
    }

    #[test]
    fn sanitize_vertex_schema_normalizes_nullable_array_types_and_enum_nulls() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "name": { "type": "string" },
                "optional_str": {
                    "type": ["string", "null"],
                    "description": "nullable string"
                },
                "level": {
                    "type": ["string", "null"],
                    "enum": ["low", "high", null]
                },
                "items_list": {
                    "type": "array",
                    "items": {
                        "type": ["integer", "null"]
                    }
                }
            },
            "required": ["name"]
        });

        let sanitized = sanitize_vertex_schema(&schema);
        assert!(sanitized.get("$schema").is_none());
        assert_eq!(sanitized["properties"]["name"]["type"], "string");
        assert!(sanitized["properties"]["name"].get("nullable").is_none());

        assert_eq!(sanitized["properties"]["optional_str"]["type"], "string");
        assert_eq!(sanitized["properties"]["optional_str"]["nullable"], true);

        assert_eq!(sanitized["properties"]["level"]["type"], "string");
        assert_eq!(sanitized["properties"]["level"]["nullable"], true);
        assert_eq!(sanitized["properties"]["level"]["enum"], json!(["low", "high"]));

        assert_eq!(sanitized["properties"]["items_list"]["items"]["type"], "integer");
        assert_eq!(sanitized["properties"]["items_list"]["items"]["nullable"], true);
    }

    #[test]
    fn multimodal_tool_result_embeds_images_inside_function_response_parts() {
        let messages = vec![
            Message::user_text("take a screenshot"),
            Message::assistant(vec![
                ContentBlock::Thinking {
                    text: "Taking screenshot".to_string(),
                    signature: None,
                },
                ContentBlock::Text {
                    text: "Capturing window.".to_string(),
                },
                ContentBlock::ToolCall(ToolCall {
                    id: "call_ss".to_string(),
                    name: "computer_control".to_string(),
                    arguments: json!({ "action": "screenshot", "format": "jpeg" }),
                    provider_meta: BTreeMap::new(),
                }),
            ]),
            Message::tool_result(ToolResult {
                tool_call_id: "call_ss".to_string(),
                tool_name: "computer_control".to_string(),
                content: vec![
                    ContentBlock::Text {
                        text: r#"{"ok":true,"width":1920,"height":1080}"#.to_string(),
                    },
                    ContentBlock::Image(horsie_core::ImageAttachment {
                        id: "img_1".to_string(),
                        filename: Some("screenshot.jpg".to_string()),
                        media_type: "image/jpeg".to_string(),
                        data_base64: "AQIDBA==".to_string(),
                        source_path: None,
                    }),
                ],
                is_error: false,
            }),
        ];

        let encoded = encode_vertex_contents(&messages);
        let roles: Vec<&str> = encoded
            .iter()
            .filter_map(|v| v.get("role").and_then(|r| r.as_str()))
            .collect();
        assert_eq!(roles, vec!["user", "model", "user"]);
        assert_ne!(roles.last().copied(), Some("model"));

        let tool_turn_parts = encoded[2]["parts"].as_array().unwrap();
        // Must contain ONLY the functionResponse part — never a sibling inlineData part.
        assert_eq!(tool_turn_parts.len(), 1);
        assert!(tool_turn_parts[0].get("inlineData").is_none());

        let fn_resp = tool_turn_parts[0].get("functionResponse").unwrap();
        assert_eq!(fn_resp["name"], "computer_control");
        assert_eq!(fn_resp["response"]["is_error"], false);
        assert_eq!(
            fn_resp["parts"],
            json!([{
                "inlineData": {
                    "mimeType": "image/jpeg",
                    "data": "AQIDBA==",
                }
            }])
        );
    }

    #[test]
    fn multiple_tool_calls_with_mixed_text_and_image_results_followed_by_next_turn() {
        let messages = vec![
            Message::user_text("inspect and screenshot"),
            Message::assistant(vec![
                ContentBlock::ToolCall(ToolCall {
                    id: "call_1".to_string(),
                    name: "computer_control".to_string(),
                    arguments: json!({ "action": "screen_info" }),
                    provider_meta: BTreeMap::new(),
                }),
                ContentBlock::ToolCall(ToolCall {
                    id: "call_2".to_string(),
                    name: "computer_control".to_string(),
                    arguments: json!({ "action": "screenshot" }),
                    provider_meta: BTreeMap::new(),
                }),
            ]),
            Message::tool_result(ToolResult::text(
                "call_1",
                "computer_control",
                r#"{"displays":1}"#,
            )),
            Message::tool_result(ToolResult {
                tool_call_id: "call_2".to_string(),
                tool_name: "computer_control".to_string(),
                content: vec![
                    ContentBlock::Text {
                        text: r#"{"ok":true}"#.to_string(),
                    },
                    ContentBlock::Image(horsie_core::ImageAttachment {
                        id: "img_2".to_string(),
                        filename: Some("screenshot.png".to_string()),
                        media_type: "image/png".to_string(),
                        data_base64: "iVBORw0KGgo=".to_string(),
                        source_path: None,
                    }),
                ],
                is_error: false,
            }),
            Message::assistant(vec![ContentBlock::Text {
                text: "I see the desktop.".to_string(),
            }]),
            Message::user_text("click the button"),
        ];

        let encoded = encode_vertex_contents(&messages);
        let roles: Vec<&str> = encoded
            .iter()
            .filter_map(|v| v.get("role").and_then(|r| r.as_str()))
            .collect();
        assert_eq!(roles, vec!["user", "model", "user", "model", "user"]);
        assert_ne!(roles.last().copied(), Some("model"));

        let tool_parts = encoded[2]["parts"].as_array().unwrap();
        assert_eq!(tool_parts.len(), 2);
        // First tool result (text-only) has no `parts` field on functionResponse.
        assert!(tool_parts[0]["functionResponse"].get("parts").is_none());
        // Second tool result embeds its image in `functionResponse.parts`.
        assert_eq!(
            tool_parts[1]["functionResponse"]["parts"],
            json!([{
                "inlineData": {
                    "mimeType": "image/png",
                    "data": "iVBORw0KGgo=",
                }
            }])
        );
        // Neither part has a sibling `inlineData`.
        assert!(tool_parts.iter().all(|p| p.get("inlineData").is_none()));
    }

    #[test]
    fn trailing_model_turn_is_always_closed_with_user_turn() {
        let messages = vec![
            Message::user_text("hi"),
            Message::assistant(vec![ContentBlock::Text {
                text: "hello".to_string(),
            }]),
        ];
        let encoded = encode_vertex_contents(&messages);
        assert_eq!(
            encoded.last().and_then(|v| v.get("role")).and_then(|v| v.as_str()),
            Some("user")
        );

        let unanswered_tool = vec![
            Message::user_text("screenshot"),
            Message::assistant(vec![ContentBlock::ToolCall(ToolCall {
                id: "call_1".to_string(),
                name: "computer_control".to_string(),
                arguments: json!({ "action": "screenshot" }),
                provider_meta: BTreeMap::new(),
            })]),
        ];
        let encoded_tool = encode_vertex_contents(&unanswered_tool);
        assert_eq!(
            encoded_tool.last().and_then(|v| v.get("role")).and_then(|v| v.as_str()),
            Some("user")
        );
        assert!(
            encoded_tool.last().unwrap()["parts"][0]
                .get("functionResponse")
                .is_some()
        );
    }

    #[test]
    fn vertex_thinking_level_detection_covers_codename_models() {
        assert!(!uses_thinking_level_api("gemini-2.5-pro"));
        assert!(!uses_thinking_level_api("gemini-2.5-flash"));
        assert!(!uses_thinking_level_api("gemini-2.0-flash"));
        assert!(!uses_thinking_level_api("gemini-1.5-pro"));
        assert!(uses_thinking_level_api("gemini-3-pro"));
        assert!(uses_thinking_level_api("gemini-3-flash"));
        assert!(uses_thinking_level_api("gemini-4-neon"));
        assert!(uses_thinking_level_api("gemini-4-hydrogen"));
        assert!(uses_thinking_level_api("gemini-helium"));
        assert!(uses_thinking_level_api("gemini-hydrogen"));
        assert!(!uses_thinking_level_api("claude-sonnet-4"));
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

        let encoded = encode_vertex_contents(&messages);
        assert_eq!(encoded.len(), 3);
        assert_eq!(encoded[0]["role"], "user");
        assert_eq!(encoded[1]["role"], "model");
        assert_eq!(encoded[2]["role"], "user");

        let parts = encoded[0]["parts"].as_array().expect("parts array");
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0]["text"], "[Scheduled wake-up: Check (s1)]\nRun checks");
        assert_eq!(parts[1]["text"], "Also look at this screenshot and log");
        assert_eq!(parts[2]["inlineData"]["mimeType"], "image/png");
        assert_eq!(parts[2]["inlineData"]["data"], "AAAA");
        assert!(parts[3]["text"]
            .as_str()
            .unwrap()
            .contains("<attachment name=\"app.log\">"));
    }

    #[test]
    fn mid_loop_user_message_after_tool_result_separates_with_neutral_model_ack() {
        let messages = vec![
            Message::user_text("inspect the repo"),
            Message::assistant(vec![ContentBlock::ToolCall(ToolCall {
                id: "call_1".to_string(),
                name: "read".to_string(),
                arguments: json!({ "path": "Cargo.toml" }),
                provider_meta: BTreeMap::new(),
            })]),
            Message::tool_result(ToolResult::text("call_1", "read", "ok")),
            Message::user_text("Actually check README.md instead."),
        ];

        let encoded = encode_vertex_contents(&messages);
        let roles: Vec<&str> = encoded
            .iter()
            .filter_map(|v| v.get("role").and_then(|r| r.as_str()))
            .collect();
        assert_eq!(roles, vec!["user", "model", "user", "model", "user"]);

        let tool_parts = encoded[2]["parts"].as_array().unwrap();
        assert_eq!(tool_parts.len(), 1);
        assert!(tool_parts[0].get("functionResponse").is_some());

        assert_eq!(encoded[3]["role"], "model");
        assert_eq!(encoded[3]["parts"][0]["text"], "(Tool results received.)");

        let steering_parts = encoded[4]["parts"].as_array().unwrap();
        assert_eq!(steering_parts.len(), 1);
        assert_eq!(
            steering_parts[0]["text"],
            "Actually check README.md instead."
        );
    }
}

fn uses_thinking_level_api(model_lower: &str) -> bool {
    // Gemini 1.x / 2.x models use numeric `thinkingBudget`;
    // Gemini 3+, 4+, and codename models (e.g. `gemini-helium`, `gemini-hydrogen`, `gemini-neon`)
    // require `thinkingLevel` instead of `thinkingBudget`.
    if model_lower.contains("gemini-1.")
        || model_lower.contains("gemini-2.")
        || model_lower.contains("gemini-2-")
    {
        return false;
    }
    model_lower.contains("gemini-")
}
