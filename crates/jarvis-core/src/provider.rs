use crate::error::{AgentError, Result};
use crate::tool::ToolDefinition;
use crate::types::{Message, StopReason, ThinkingLevel, Usage};
use async_trait::async_trait;
use futures::Stream;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use tokio_util::sync::CancellationToken;

pub type ModelEventStream = Pin<Box<dyn Stream<Item = Result<ModelStreamEvent>> + Send>>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelCapabilities {
    pub vision: bool,
    pub tool_use: bool,
    pub thinking: bool,
    pub streaming: bool,
}

impl Default for ModelCapabilities {
    fn default() -> Self {
        Self {
            vision: true,
            tool_use: true,
            thinking: true,
            streaming: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub provider_id: String,
    #[serde(default)]
    pub context_window: Option<usize>,
    #[serde(default)]
    pub capabilities: ModelCapabilities,
}

/// Generic provider-agnostic model request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRequest {
    pub model: String,
    pub system_prompt: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    #[serde(default)]
    pub thinking_level: Option<ThinkingLevel>,
    #[serde(default)]
    pub provider_options: BTreeMap<String, Value>,
}

/// Normalized streaming events emitted by any `ModelProvider`.
#[derive(Debug, Clone)]
pub enum ModelStreamEvent {
    ThinkingDelta(String),
    ThinkingSignature(String),
    TextDelta(String),
    ToolCallStart {
        id: String,
        name: String,
    },
    ToolCallArgsDelta {
        id: String,
        delta: String,
    },
    ToolCallMeta {
        id: String,
        key: String,
        value: Value,
    },
    ToolCallEnd {
        id: String,
    },
    Usage(Usage),
    Done {
        stop_reason: StopReason,
    },
}

/// Trait implemented by every LLM backend (OpenAI-compatible, Anthropic, local, custom).
#[async_trait]
pub trait ModelProvider: Send + Sync {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn models(&self) -> Vec<ModelInfo>;

    async fn stream(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelEventStream>;
}

/// Registry allowing runtime & extension-based registration of model providers.
#[derive(Default)]
pub struct ProviderRegistry {
    providers: RwLock<BTreeMap<String, Arc<dyn ModelProvider>>>,
}

impl ProviderRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn register(&self, provider: Arc<dyn ModelProvider>) {
        let mut guard = self.providers.write().expect("provider registry poisoned");
        guard.insert(provider.id().to_string(), provider);
    }

    pub fn unregister(&self, provider_id: &str) {
        let mut guard = self.providers.write().expect("provider registry poisoned");
        guard.remove(provider_id);
    }

    pub fn get(&self, provider_id: &str) -> Result<Arc<dyn ModelProvider>> {
        let guard = self.providers.read().expect("provider registry poisoned");
        guard
            .get(provider_id)
            .cloned()
            .ok_or_else(|| AgentError::ProviderNotFound(provider_id.to_string()))
    }

    pub fn list(&self) -> Vec<Arc<dyn ModelProvider>> {
        let guard = self.providers.read().expect("provider registry poisoned");
        guard.values().cloned().collect()
    }

    pub fn all_models(&self) -> Vec<ModelInfo> {
        self.list()
            .into_iter()
            .flat_map(|p| p.models())
            .collect()
    }
}
