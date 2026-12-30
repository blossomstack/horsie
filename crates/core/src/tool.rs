use crate::error::{AgentError, Result};
use crate::event::AgentEvent;
use crate::policy::RuleOutcome;
use crate::question::QuestionBroker;
use crate::subagent::SubagentExecutor;
use crate::types::{PermissionMode, SessionId, ToolCall, ToolResult};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Clone)]
pub struct ToolContext {
    pub session_id: SessionId,
    pub working_dir: PathBuf,
    pub cancel: CancellationToken,
    pub question_broker: Arc<QuestionBroker>,
    pub events: broadcast::Sender<AgentEvent>,
    pub subagent_executor: Option<Arc<dyn SubagentExecutor>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolRisk {
    /// Pure inspection or meta-tool with no direct external side effects.
    ReadOnly,
    /// Modifies files or session/background state.
    Mutating,
    /// Arbitrary shell execution or privileged administrative operations.
    HighRisk,
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn definition(&self) -> ToolDefinition;
    fn risk(&self) -> ToolRisk {
        ToolRisk::Mutating
    }
    /// A tool-specific Tier-1 rule for this call; `None` falls back to the generic rules.
    fn permission_rule(&self, _mode: PermissionMode, _call: &ToolCall) -> Option<RuleOutcome> {
        None
    }
    /// `Some(reason)` when this call must be confirmed by the user **every time**, whatever
    /// the permission mode (Full Auto included) and whatever runtime runs the session (the
    /// native agent, or an external CLI through the MCP bridge). It is checked before any other
    /// rule; "Allow for this session" never covers it (each call is asked on its own), and
    /// unattended or subagent runs are blocked. Plan mode blocks it as a mutation.
    fn confirmation_required(&self, _call: &ToolCall) -> Option<String> {
        None
    }
    /// Returns `true` when this confirmation-gated call is a hard-stop that must ALWAYS
    /// require explicit user confirmation in an attended turn and can NEVER be bypassed
    /// (even when `root_bot_autonomy == "full"`).
    fn is_hard_stop_confirmation(&self, _call: &ToolCall) -> bool {
        false
    }
    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult>;
}

/// Dynamic per-session tool provider (for example, space- or bot-scoped MCP servers).
#[async_trait]
pub trait SessionToolProvider: Send + Sync {
    /// Lists all dynamic tools currently available to `session_id`.
    async fn list_tools(&self, session_id: &str) -> Vec<Arc<dyn Tool>>;

    /// Resolves a single dynamic tool by name for `session_id`.
    async fn get_tool(&self, session_id: &str, name: &str) -> Option<Arc<dyn Tool>> {
        self.list_tools(session_id)
            .await
            .into_iter()
            .find(|t| t.definition().name == name)
    }
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: RwLock<BTreeMap<String, Arc<dyn Tool>>>,
}

impl ToolRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn register(&self, tool: Arc<dyn Tool>) {
        let name = tool.definition().name;
        let mut guard = self.tools.write().expect("tool registry poisoned");
        guard.insert(name, tool);
    }

    pub fn unregister(&self, name: &str) {
        let mut guard = self.tools.write().expect("tool registry poisoned");
        guard.remove(name);
    }

    pub fn get(&self, name: &str) -> Result<Arc<dyn Tool>> {
        let guard = self.tools.read().expect("tool registry poisoned");
        guard
            .get(name)
            .cloned()
            .ok_or_else(|| AgentError::ToolNotFound(name.to_string()))
    }

    pub fn definitions(&self) -> Vec<ToolDefinition> {
        let guard = self.tools.read().expect("tool registry poisoned");
        guard.values().map(|t| t.definition()).collect()
    }
}
