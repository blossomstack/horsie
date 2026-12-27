use crate::agent::{Agent, AgentRunConfig};
use crate::approval::ApprovalBroker;
use crate::error::{AgentError, Result};
use crate::event::AgentEvent;
use crate::question::QuestionBroker;
use crate::types::{
    AgentTarget, Message, RUNTIME_AGY, RUNTIME_CLAUDE_CODE, RUNTIME_NATIVE, RUNTIME_PI, StopReason,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Capability flags advertised by an [`AgentRuntime`].
///
/// The UI and server use these flags to cleanly gate runtime-specific controls
/// (for example, hiding Ti Agent's Auto-mode safety classifier warning when an
/// external CLI runtime manages its own tool approvals).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeCapabilities {
    pub supports_streaming: bool,
    pub supports_thinking: bool,
    #[serde(default)]
    pub supports_thinking_level: bool,
    pub supports_tools: bool,
    pub supports_subagents: bool,
    pub supports_mcp: bool,
    /// True when Ti Agent's Tier-2 LLM safety classifier is required in `PermissionMode::Auto`.
    pub requires_ti_classifier: bool,
}

impl RuntimeCapabilities {
    pub fn native() -> Self {
        Self {
            supports_streaming: true,
            supports_thinking: true,
            supports_thinking_level: true,
            supports_tools: true,
            supports_subagents: true,
            supports_mcp: true,
            requires_ti_classifier: true,
        }
    }

    pub fn external_cli() -> Self {
        Self {
            supports_streaming: true,
            supports_thinking: true,
            supports_thinking_level: true,
            supports_tools: true,
            supports_subagents: false,
            supports_mcp: false,
            requires_ti_classifier: false,
        }
    }
}

/// Descriptive metadata for a registered [`AgentRuntime`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub capabilities: RuntimeCapabilities,
}

/// Result of probing an [`AgentRuntime`] for local availability, version, and models.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeProbeInfo {
    pub runtime_id: String,
    pub available: bool,
    pub resolved_binary_path: Option<String>,
    pub version: Option<String>,
    pub discovered_models: Vec<String>,
    pub default_model: Option<String>,
    pub error: Option<String>,
}

/// Polymorphic execution backend for an [`AgentTarget`] variant.
#[async_trait]
pub trait AgentRuntime: Send + Sync {
    /// Stable runtime identifier matching `AgentTarget::runtime_id()` (e.g. `"native"`, `"claude_code"`, `"pi"`).
    fn id(&self) -> &str;

    /// Human-readable metadata and capabilities.
    fn info(&self) -> RuntimeInfo;

    /// Convenience accessor for runtime capabilities.
    fn capabilities(&self) -> RuntimeCapabilities {
        self.info().capabilities
    }

    /// Broadcast channel emitting [`AgentEvent`]s produced by this runtime.
    fn event_sender(&self) -> broadcast::Sender<AgentEvent>;

    /// Executes one full turn with one or more pre-constructed user messages.
    async fn run_turn_with_messages(
        &self,
        config: &AgentRunConfig,
        history: &mut Vec<Message>,
        user_messages: Vec<Message>,
        cancel: CancellationToken,
    ) -> Result<StopReason>;

    /// Cancels any runtime-owned interactive brokers, child processes, or pending handles for a session.
    async fn cancel_session_resources(&self, session_id: &str);

    /// Stops anything the runtime keeps alive between turns (e.g. idle CLI processes) on
    /// server shutdown.
    async fn shutdown(&self) {}

    /// Optional interactive question broker exposed by this runtime.
    fn question_broker(&self) -> Option<Arc<QuestionBroker>> {
        None
    }

    /// Optional interactive approval broker exposed by this runtime.
    fn approval_broker(&self) -> Option<Arc<ApprovalBroker>> {
        None
    }

    /// Probes this runtime for availability, resolved CLI binary path, version, and models.
    async fn probe(&self) -> RuntimeProbeInfo {
        RuntimeProbeInfo {
            runtime_id: self.id().to_string(),
            available: true,
            resolved_binary_path: None,
            version: None,
            discovered_models: Vec::new(),
            default_model: None,
            error: None,
        }
    }
}

/// Built-in [`AgentRuntime`] backed by Ti Agent's native [`Agent`] loop.
pub struct NativeAgentRuntime {
    agent: Arc<Agent>,
}

impl NativeAgentRuntime {
    pub fn new(agent: Arc<Agent>) -> Arc<Self> {
        Arc::new(Self { agent })
    }

    pub fn agent(&self) -> &Arc<Agent> {
        &self.agent
    }
}

#[async_trait]
impl AgentRuntime for NativeAgentRuntime {
    fn id(&self) -> &str {
        RUNTIME_NATIVE
    }

    fn info(&self) -> RuntimeInfo {
        RuntimeInfo {
            id: RUNTIME_NATIVE.to_string(),
            name: "Native Agent".to_string(),
            description: "Ti Agent built-in agent loop with direct LLM provider APIs, MCP, skills, and safety classifier.".to_string(),
            capabilities: RuntimeCapabilities::native(),
        }
    }

    fn event_sender(&self) -> broadcast::Sender<AgentEvent> {
        self.agent.event_sender()
    }

    async fn run_turn_with_messages(
        &self,
        config: &AgentRunConfig,
        history: &mut Vec<Message>,
        user_messages: Vec<Message>,
        cancel: CancellationToken,
    ) -> Result<StopReason> {
        self.agent
            .run_turn_with_messages(config, history, user_messages, cancel)
            .await
    }

    async fn cancel_session_resources(&self, session_id: &str) {
        self.agent.question_broker.cancel_session(session_id);
        self.agent.approval_broker.cancel_session(session_id);
    }

    fn question_broker(&self) -> Option<Arc<QuestionBroker>> {
        Some(self.agent.question_broker.clone())
    }

    fn approval_broker(&self) -> Option<Arc<ApprovalBroker>> {
        Some(self.agent.approval_broker.clone())
    }
}

/// Registry of available [`AgentRuntime`] implementations with a unified [`AgentEvent`] stream.
pub struct RuntimeRegistry {
    runtimes: RwLock<HashMap<String, Arc<dyn AgentRuntime>>>,
    events: broadcast::Sender<AgentEvent>,
}

impl RuntimeRegistry {
    pub fn new() -> Arc<Self> {
        let (events, _) = broadcast::channel(4096);
        Arc::new(Self {
            runtimes: RwLock::new(HashMap::new()),
            events,
        })
    }

    /// Registers an [`AgentRuntime`] and bridges its `AgentEvent` stream into the unified registry stream.
    pub fn register(&self, runtime: Arc<dyn AgentRuntime>) {
        let id = runtime.id().to_string();
        let mut rx = runtime.event_sender().subscribe();
        let unified_tx = self.events.clone();

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            let _ = unified_tx.send(ev);
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
        }

        self.runtimes
            .write()
            .expect("runtime registry poisoned")
            .insert(id, runtime);
    }

    /// Looks up a registered runtime by ID, returning a clear error if unavailable.
    pub fn get(&self, id: &str) -> Result<Arc<dyn AgentRuntime>> {
        let guard = self.runtimes.read().expect("runtime registry poisoned");
        if let Some(rt) = guard.get(id) {
            return Ok(rt.clone());
        }
        let hint = match id {
            RUNTIME_CLAUDE_CODE => {
                "External runtime 'claude_code' is not active yet (Claude Code CLI adapter arrives in Phase 2)."
            }
            RUNTIME_PI => {
                "External runtime 'pi' is not active yet (Pi CLI adapter arrives in Phase 3)."
            }
            RUNTIME_AGY => "External runtime 'agy' (Antigravity CLI) is not registered.",
            _ => "Requested agent runtime is not registered.",
        };
        Err(AgentError::Provider(format!(
            "Runtime '{id}' unavailable: {hint}"
        )))
    }

    /// Looks up the registered runtime for a typed [`AgentTarget`].
    pub fn get_for_target(&self, target: &AgentTarget) -> Result<Arc<dyn AgentRuntime>> {
        self.get(target.runtime_id())
    }

    /// Returns metadata for all registered runtimes, sorted with `"native"` first.
    pub fn list(&self) -> Vec<RuntimeInfo> {
        let guard = self.runtimes.read().expect("runtime registry poisoned");
        let mut items: Vec<RuntimeInfo> = guard.values().map(|r| r.info()).collect();
        items.sort_by(|a, b| {
            let a_native = a.id == RUNTIME_NATIVE;
            let b_native = b.id == RUNTIME_NATIVE;
            b_native.cmp(&a_native).then_with(|| a.id.cmp(&b.id))
        });
        items
    }

    /// Returns capabilities for a target (falling back to default external CLI capabilities
    /// if the external runtime adapter is not yet registered).
    pub fn capabilities_for(&self, target: &AgentTarget) -> RuntimeCapabilities {
        let guard = self.runtimes.read().expect("runtime registry poisoned");
        if let Some(rt) = guard.get(target.runtime_id()) {
            return rt.capabilities();
        }
        match target {
            AgentTarget::Native { .. } => RuntimeCapabilities::native(),
            AgentTarget::ClaudeCode { .. }
            | AgentTarget::Pi { .. }
            | AgentTarget::Agy { .. } => RuntimeCapabilities::external_cli(),
        }
    }

    /// Subscribes to the unified [`AgentEvent`] broadcast stream across all registered runtimes.
    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.events.subscribe()
    }

    /// Cancels interactive brokers / resources for `session_id` across all registered runtimes.
    pub async fn cancel_session_resources(&self, session_id: &str) {
        let runtimes: Vec<Arc<dyn AgentRuntime>> = self
            .runtimes
            .read()
            .expect("runtime registry poisoned")
            .values()
            .cloned()
            .collect();
        for rt in runtimes {
            rt.cancel_session_resources(session_id).await;
        }
    }

    /// Stops what every registered runtime keeps alive between turns; see [`AgentRuntime::shutdown`].
    pub async fn shutdown_all(&self) {
        let runtimes: Vec<Arc<dyn AgentRuntime>> = self
            .runtimes
            .read()
            .expect("runtime registry poisoned")
            .values()
            .cloned()
            .collect();
        for rt in runtimes {
            rt.shutdown().await;
        }
    }

    /// Concurrently probes all registered runtimes with a per-runtime timeout so probing never blocks.
    pub async fn probe_all(&self) -> Vec<RuntimeProbeInfo> {
        const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

        let runtimes: Vec<Arc<dyn AgentRuntime>> = self
            .runtimes
            .read()
            .expect("runtime registry poisoned")
            .values()
            .cloned()
            .collect();

        let mut join_set = tokio::task::JoinSet::new();
        for rt in runtimes {
            join_set.spawn(async move {
                let id = rt.id().to_string();
                match tokio::time::timeout(PROBE_TIMEOUT, rt.probe()).await {
                    Ok(info) => info,
                    Err(_) => RuntimeProbeInfo {
                        runtime_id: id,
                        available: false,
                        resolved_binary_path: None,
                        version: None,
                        discovered_models: Vec::new(),
                        default_model: None,
                        error: Some(format!(
                            "Runtime probe timed out after {}s.",
                            PROBE_TIMEOUT.as_secs()
                        )),
                    },
                }
            });
        }

        let mut results = Vec::new();
        while let Some(res) = join_set.join_next().await {
            if let Ok(info) = res {
                results.push(info);
            }
        }

        results.sort_by(|a, b| {
            let a_native = a.runtime_id == RUNTIME_NATIVE;
            let b_native = b.runtime_id == RUNTIME_NATIVE;
            b_native
                .cmp(&a_native)
                .then_with(|| a.runtime_id.cmp(&b.runtime_id))
        });
        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ClassifierConfig;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StubRuntime {
        id: String,
        tx: broadcast::Sender<AgentEvent>,
        runs: Arc<AtomicUsize>,
        cancels: Arc<AtomicUsize>,
    }

    impl StubRuntime {
        fn new(id: &str) -> Arc<Self> {
            let (tx, _) = broadcast::channel(64);
            Arc::new(Self {
                id: id.to_string(),
                tx,
                runs: Arc::new(AtomicUsize::new(0)),
                cancels: Arc::new(AtomicUsize::new(0)),
            })
        }
    }

    #[async_trait]
    impl AgentRuntime for StubRuntime {
        fn id(&self) -> &str {
            &self.id
        }

        fn info(&self) -> RuntimeInfo {
            RuntimeInfo {
                id: self.id.clone(),
                name: format!("Stub {}", self.id),
                description: "test stub".to_string(),
                capabilities: RuntimeCapabilities::external_cli(),
            }
        }

        fn event_sender(&self) -> broadcast::Sender<AgentEvent> {
            self.tx.clone()
        }

        async fn run_turn_with_messages(
            &self,
            config: &AgentRunConfig,
            _history: &mut Vec<Message>,
            _user_messages: Vec<Message>,
            _cancel: CancellationToken,
        ) -> Result<StopReason> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            let _ = self.tx.send(AgentEvent::TurnStart {
                session_id: config.session_id.clone(),
            });
            Ok(StopReason::EndTurn)
        }

        async fn cancel_session_resources(&self, _session_id: &str) {
            self.cancels.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn runtime_registry_dispatches_and_bridges_events() {
        let registry = RuntimeRegistry::new();
        let stub = StubRuntime::new(RUNTIME_CLAUDE_CODE);
        registry.register(stub.clone());

        let mut unified_rx = registry.subscribe();
        let target = AgentTarget::claude_code(Some("sonnet".to_string()));
        let rt = registry.get_for_target(&target).expect("stub registered");
        assert_eq!(rt.id(), RUNTIME_CLAUDE_CODE);
        assert!(!rt.capabilities().requires_ti_classifier);

        let cfg = AgentRunConfig {
            session_id: "sess-cc".to_string(),
            provider_id: "claude_code".to_string(),
            model_id: "sonnet".to_string(),
            working_dir: PathBuf::from("."),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 1,
            permission_mode: crate::types::PermissionMode::Auto,
            unattended: false,
            classifier: ClassifierConfig::default(),
            allowed_tools: None,
        };
        let mut history = Vec::new();
        let stop = rt
            .run_turn_with_messages(&cfg, &mut history, vec![], CancellationToken::new())
            .await
            .expect("stub turn succeeds");
        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(stub.runs.load(Ordering::SeqCst), 1);

        let ev = tokio::time::timeout(std::time::Duration::from_secs(1), unified_rx.recv())
            .await
            .expect("event forwarded")
            .expect("event ok");
        match ev {
            AgentEvent::TurnStart { session_id } => assert_eq!(session_id, "sess-cc"),
            other => panic!("unexpected event: {other:?}"),
        }

        registry.cancel_session_resources("sess-cc").await;
        assert_eq!(stub.cancels.load(Ordering::SeqCst), 1);

        // Unregistered Pi runtime returns a clear Phase 3 hint
        let err = registry
            .get_for_target(&AgentTarget::pi(None))
            .err()
            .expect("pi not registered");
        assert!(err.to_string().contains("Phase 3"));
    }

    #[tokio::test]
    async fn runtime_registry_probe_all_runs_concurrently_and_sorts_native_first() {
        let registry = RuntimeRegistry::new();
        registry.register(StubRuntime::new(RUNTIME_PI));
        registry.register(StubRuntime::new(RUNTIME_CLAUDE_CODE));
        registry.register(StubRuntime::new(RUNTIME_NATIVE));

        let probes = registry.probe_all().await;
        assert_eq!(probes.len(), 3);
        assert_eq!(probes[0].runtime_id, RUNTIME_NATIVE);
        assert_eq!(probes[1].runtime_id, RUNTIME_CLAUDE_CODE);
        assert_eq!(probes[2].runtime_id, RUNTIME_PI);
        assert!(probes.iter().all(|p| p.available));
    }
}
