use crate::error::Result;
use crate::event::AgentEvent;
use crate::provider::{ModelProvider, ModelRequest, ProviderRegistry};
use crate::tool::{Tool, ToolRegistry};
use crate::types::{Message, SessionMeta, ToolCall, ToolResult};
use async_trait::async_trait;
use std::sync::{Arc, RwLock};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookAction {
    Continue,
    Block(String),
}

/// Lifecycle hooks that extensions can register to observe or intercept agent behavior.
#[async_trait]
pub trait Hook: Send + Sync {
    fn id(&self) -> &str;

    async fn on_session_created(&self, _meta: &SessionMeta) -> Result<()> {
        Ok(())
    }

    async fn on_message_appended(&self, _session_id: &str, _message: &Message) -> Result<()> {
        Ok(())
    }

    async fn before_model_request(
        &self,
        _session_id: &str,
        _request: &mut ModelRequest,
    ) -> Result<HookAction> {
        Ok(HookAction::Continue)
    }

    async fn before_tool_call(
        &self,
        _session_id: &str,
        _call: &mut ToolCall,
    ) -> Result<HookAction> {
        Ok(HookAction::Continue)
    }

    async fn after_tool_call(
        &self,
        _session_id: &str,
        _call: &ToolCall,
        _result: &mut ToolResult,
    ) -> Result<()> {
        Ok(())
    }

    async fn on_interrupted(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }

    async fn on_event(&self, _event: &AgentEvent) -> Result<()> {
        Ok(())
    }
}

/// Context passed to an `Extension` during registration.
pub struct ExtensionContext<'a> {
    pub tools: &'a Arc<ToolRegistry>,
    pub providers: &'a Arc<ProviderRegistry>,
    hooks: &'a RwLock<Vec<Arc<dyn Hook>>>,
}

impl<'a> ExtensionContext<'a> {
    pub fn register_tool(&mut self, tool: Arc<dyn Tool>) {
        self.tools.register(tool);
    }

    pub fn register_provider(&mut self, provider: Arc<dyn ModelProvider>) {
        self.providers.register(provider);
    }

    pub fn register_hook(&mut self, hook: Arc<dyn Hook>) {
        let mut guard = self.hooks.write().expect("hook registry poisoned");
        guard.push(hook);
    }
}

/// Plugin / extension interface (like pi extensions).
pub trait Extension: Send + Sync {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()>;
}

/// Coordinates installed extensions, hooks, tools, and providers.
pub struct ExtensionHost {
    pub tools: Arc<ToolRegistry>,
    pub providers: Arc<ProviderRegistry>,
    hooks: RwLock<Vec<Arc<dyn Hook>>>,
    extensions: RwLock<Vec<Arc<dyn Extension>>>,
}

impl ExtensionHost {
    pub fn new(tools: Arc<ToolRegistry>, providers: Arc<ProviderRegistry>) -> Arc<Self> {
        Arc::new(Self {
            tools,
            providers,
            hooks: RwLock::new(Vec::new()),
            extensions: RwLock::new(Vec::new()),
        })
    }

    pub fn register_extension(&self, ext: Arc<dyn Extension>) -> Result<()> {
        let mut ctx = ExtensionContext {
            tools: &self.tools,
            providers: &self.providers,
            hooks: &self.hooks,
        };
        ext.register(&mut ctx)?;
        let mut guard = self.extensions.write().expect("extensions lock poisoned");
        guard.push(ext);
        Ok(())
    }

    pub fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        self.hooks.read().expect("hooks lock poisoned").clone()
    }

    pub fn extension_names(&self) -> Vec<String> {
        self.extensions
            .read()
            .expect("extensions lock poisoned")
            .iter()
            .map(|e| e.name().to_string())
            .collect()
    }
}
