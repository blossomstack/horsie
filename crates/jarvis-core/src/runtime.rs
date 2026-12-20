use crate::agent::{Agent, AgentRunConfig};
use crate::approval::ApprovalBroker;
use crate::error::{AgentError, Result};
use crate::event::AgentEvent;
use crate::question::QuestionBroker;
use crate::types::{Message, StopReason};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Built-in runtime identifier for Jarvis's native in-process agent runtime.
pub const NATIVE_RUNTIME_ID: &str = "native";

/// Turn execution configuration passed polymorphically to any [`AgentRuntime`].
pub type TurnConfig = AgentRunConfig;

/// Declarative capability flags describing what features a given [`AgentRuntime`] supports.
///
/// Callers should inspect these capabilities (e.g. to enable or hide UI controls) rather than
/// branching on runtime IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RuntimeCapabilities {
    /// Whether the runtime selects models from Jarvis's `ModelProvider` registry.
    pub supports_providers: bool,
    /// Whether the runtime honors Jarvis's `ThinkingLevel` setting.
    pub supports_thinking_level: bool,
    /// Whether the runtime supports spawning native subagents.
    pub supports_subagents: bool,
    /// Whether sessions on this runtime can be forked from an earlier message.
    pub supports_fork: bool,
    /// Whether pending user messages can be drained and injected mid-turn between tool steps.
    pub supports_mid_loop_steering: bool,
    /// Whether the runtime integrates with Jarvis tools over an MCP bridge.
    pub supports_mcp_bridge: bool,
    /// Whether the runtime relies on Jarvis's Auto-mode LLM safety classifier
    /// (native runtime sets `true`; external runtimes that enforce `PermissionMode`
    /// natively set `false`).
    pub requires_jarvis_classifier: bool,
}

impl RuntimeCapabilities {
    /// Capabilities for Jarvis's built-in [`NativeAgentRuntime`].
    pub fn native() -> Self {
        Self {
            supports_providers: true,
            supports_thinking_level: true,
            supports_subagents: true,
            supports_fork: true,
            supports_mid_loop_steering: true,
            supports_mcp_bridge: false,
            requires_jarvis_classifier: true,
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
    pub available: bool,
}

/// Polymorphic execution backend for Jarvis sessions and bots.
///
/// Every runtime (native in-process or external CLI/protocol-backed) implements this trait so
/// `jarvis-core`, `jarvis-extensions`, and `jarvis-app` can dispatch turns, cancellation, and
/// interactive question/approval prompts uniformly with zero branching on runtime ID or kind.
#[async_trait]
pub trait AgentRuntime: Send + Sync {
    /// Unique stable identifier for this runtime (e.g. `"native"`).
    fn id(&self) -> &str;

    /// Descriptive metadata and capability flags for this runtime.
    fn info(&self) -> RuntimeInfo;

    /// Broadcast channel sender used by this runtime to publish [`AgentEvent`]s.
    fn event_sender(&self) -> broadcast::Sender<AgentEvent>;

    /// Executes a full turn with one or more pre-constructed user messages.
    async fn run_turn_with_messages(
        &self,
        config: &TurnConfig,
        history: &mut Vec<Message>,
        user_messages: Vec<Message>,
        cancel: CancellationToken,
    ) -> Result<StopReason>;

    /// Cancels any runtime-owned resources associated with `session_id` (pending questions,
    /// pending approvals, running async subagents, or external subprocesses).
    fn cancel_session_resources(&self, session_id: &str);

    /// Interactive question broker used by this runtime.
    fn question_broker(&self) -> &Arc<QuestionBroker>;

    /// Interactive tool-approval broker used by this runtime.
    fn approval_broker(&self) -> &Arc<ApprovalBroker>;
}

/// Built-in [`AgentRuntime`] backed by Jarvis's native [`Agent`].
#[derive(Clone)]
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

fn native_runtime_info() -> RuntimeInfo {
    RuntimeInfo {
        id: NATIVE_RUNTIME_ID.to_string(),
        name: "Jarvis Native".to_string(),
        description: "Built-in Jarvis agent runtime with direct provider streaming, tools, subagents, and lifecycle hooks.".to_string(),
        capabilities: RuntimeCapabilities::native(),
        available: true,
    }
}

#[async_trait]
impl AgentRuntime for Agent {
    fn id(&self) -> &str {
        NATIVE_RUNTIME_ID
    }

    fn info(&self) -> RuntimeInfo {
        native_runtime_info()
    }

    fn event_sender(&self) -> broadcast::Sender<AgentEvent> {
        Agent::event_sender(self)
    }

    async fn run_turn_with_messages(
        &self,
        config: &TurnConfig,
        history: &mut Vec<Message>,
        user_messages: Vec<Message>,
        cancel: CancellationToken,
    ) -> Result<StopReason> {
        Agent::run_turn_with_messages(self, config, history, user_messages, cancel).await
    }

    fn cancel_session_resources(&self, session_id: &str) {
        self.question_broker.cancel_session(session_id);
        self.approval_broker.cancel_session(session_id);
        self.subagents.cancel_parent_subagents(session_id);
    }

    fn question_broker(&self) -> &Arc<QuestionBroker> {
        &self.question_broker
    }

    fn approval_broker(&self) -> &Arc<ApprovalBroker> {
        &self.approval_broker
    }
}

#[async_trait]
impl AgentRuntime for NativeAgentRuntime {
    fn id(&self) -> &str {
        self.agent.id()
    }

    fn info(&self) -> RuntimeInfo {
        self.agent.info()
    }

    fn event_sender(&self) -> broadcast::Sender<AgentEvent> {
        self.agent.event_sender()
    }

    async fn run_turn_with_messages(
        &self,
        config: &TurnConfig,
        history: &mut Vec<Message>,
        user_messages: Vec<Message>,
        cancel: CancellationToken,
    ) -> Result<StopReason> {
        self.agent
            .run_turn_with_messages(config, history, user_messages, cancel)
            .await
    }

    fn cancel_session_resources(&self, session_id: &str) {
        self.agent.cancel_session_resources(session_id);
    }

    fn question_broker(&self) -> &Arc<QuestionBroker> {
        self.agent.question_broker()
    }

    fn approval_broker(&self) -> &Arc<ApprovalBroker> {
        self.agent.approval_broker()
    }
}

/// Registry of available [`AgentRuntime`] implementations with a single unified [`AgentEvent`]
/// broadcast channel.
pub struct RuntimeRegistry {
    runtimes: RwLock<BTreeMap<String, Arc<dyn AgentRuntime>>>,
    default_runtime_id: String,
    events: broadcast::Sender<AgentEvent>,
}

impl RuntimeRegistry {
    /// Creates a new registry seeded with `default_runtime` and adopts its broadcast sender as
    /// the unified event stream.
    pub fn new(default_runtime: Arc<dyn AgentRuntime>) -> Arc<Self> {
        let default_id = default_runtime.id().to_string();
        let events = default_runtime.event_sender();
        let mut map = BTreeMap::new();
        map.insert(default_id.clone(), default_runtime);
        Arc::new(Self {
            runtimes: RwLock::new(map),
            default_runtime_id: default_id,
            events,
        })
    }

    /// Registers (or replaces) a runtime by its [`AgentRuntime::id`].
    ///
    /// Runtimes constructed with [`RuntimeRegistry::event_sender`] share the unified broadcast
    /// channel directly with zero forwarding overhead. If a runtime uses a distinct channel and a
    /// Tokio runtime is active, its events are forwarded into the unified channel automatically.
    pub fn register(&self, runtime: Arc<dyn AgentRuntime>) {
        let runtime_sender = runtime.event_sender();
        if !runtime_sender.same_channel(&self.events) {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let mut rx = runtime_sender.subscribe();
                let unified_tx = self.events.clone();
                handle.spawn(async move {
                    loop {
                        match rx.recv().await {
                            Ok(event) => {
                                let _ = unified_tx.send(event);
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                });
            }
        }
        let mut guard = self.runtimes.write().expect("runtime registry poisoned");
        guard.insert(runtime.id().to_string(), runtime);
    }

    /// Looks up a runtime by ID, returning [`AgentError::RuntimeNotFound`] if unregistered.
    pub fn get(&self, id: &str) -> Result<Arc<dyn AgentRuntime>> {
        let guard = self.runtimes.read().expect("runtime registry poisoned");
        guard
            .get(id)
            .cloned()
            .ok_or_else(|| AgentError::RuntimeNotFound(id.to_string()))
    }

    /// Looks up a runtime by ID, falling back to the default runtime if `id` is empty or unknown.
    pub fn get_or_default(&self, id: &str) -> Arc<dyn AgentRuntime> {
        let guard = self.runtimes.read().expect("runtime registry poisoned");
        guard
            .get(id)
            .or_else(|| guard.get(&self.default_runtime_id))
            .cloned()
            .expect("default runtime must always be registered")
    }

    /// Returns the default runtime.
    pub fn default_runtime(&self) -> Arc<dyn AgentRuntime> {
        let guard = self.runtimes.read().expect("runtime registry poisoned");
        guard
            .get(&self.default_runtime_id)
            .cloned()
            .expect("default runtime must always be registered")
    }

    /// Returns the identifier of the default runtime.
    pub fn default_runtime_id(&self) -> &str {
        &self.default_runtime_id
    }

    /// Lists metadata for all registered runtimes, with the default runtime first followed by
    /// remaining runtimes sorted by ID.
    pub fn list(&self) -> Vec<RuntimeInfo> {
        let guard = self.runtimes.read().expect("runtime registry poisoned");
        let mut infos = Vec::with_capacity(guard.len());
        if let Some(default_rt) = guard.get(&self.default_runtime_id) {
            infos.push(default_rt.info());
        }
        for (id, rt) in guard.iter() {
            if id != &self.default_runtime_id {
                infos.push(rt.info());
            }
        }
        infos
    }

    /// Returns the unified [`AgentEvent`] broadcast sender so newly constructed runtimes can
    /// publish directly into the shared stream.
    pub fn event_sender(&self) -> broadcast::Sender<AgentEvent> {
        self.events.clone()
    }

    /// Subscribes to the unified [`AgentEvent`] stream across all registered runtimes.
    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.events.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension::ExtensionHost;
    use crate::provider::{
        ModelCapabilities, ModelEventStream, ModelInfo, ModelProvider, ModelRequest,
        ModelStreamEvent, ProviderRegistry,
    };
    use crate::tool::ToolRegistry;
    use crate::types::{
        ApprovalRequest, ClassifierConfig, ContentBlock, PermissionMode, QuestionRequest, Role,
    };
    use futures::stream;
    use std::path::PathBuf;
    use std::sync::Mutex;

    struct StaticProvider;

    #[async_trait]
    impl ModelProvider for StaticProvider {
        fn id(&self) -> &str {
            "static"
        }

        fn name(&self) -> &str {
            "Static"
        }

        fn models(&self) -> Vec<ModelInfo> {
            vec![ModelInfo {
                id: "static-1".to_string(),
                name: "Static 1".to_string(),
                provider_id: "static".to_string(),
                context_window: Some(32_000),
                capabilities: ModelCapabilities::default(),
            }]
        }

        async fn stream(
            &self,
            _request: ModelRequest,
            _cancel: CancellationToken,
        ) -> Result<ModelEventStream> {
            let events = vec![
                Ok(ModelStreamEvent::TextDelta("native-reply".to_string())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ];
            Ok(Box::pin(stream::iter(events)))
        }
    }

    struct MockExternalRuntime {
        id: String,
        events: broadcast::Sender<AgentEvent>,
        question_broker: Arc<QuestionBroker>,
        approval_broker: Arc<ApprovalBroker>,
        cancelled_sessions: Arc<Mutex<Vec<String>>>,
    }

    impl MockExternalRuntime {
        fn new(id: &str, events: broadcast::Sender<AgentEvent>) -> Arc<Self> {
            Arc::new(Self {
                id: id.to_string(),
                events,
                question_broker: QuestionBroker::new(),
                approval_broker: ApprovalBroker::new(),
                cancelled_sessions: Arc::new(Mutex::new(Vec::new())),
            })
        }
    }

    #[async_trait]
    impl AgentRuntime for MockExternalRuntime {
        fn id(&self) -> &str {
            &self.id
        }

        fn info(&self) -> RuntimeInfo {
            RuntimeInfo {
                id: self.id.clone(),
                name: "Mock External".to_string(),
                description: "Mock external CLI runtime for polymorphic dispatch tests."
                    .to_string(),
                capabilities: RuntimeCapabilities {
                    supports_providers: false,
                    supports_thinking_level: false,
                    supports_subagents: false,
                    supports_fork: false,
                    supports_mid_loop_steering: false,
                    supports_mcp_bridge: true,
                    requires_jarvis_classifier: false,
                },
                available: true,
            }
        }

        fn event_sender(&self) -> broadcast::Sender<AgentEvent> {
            self.events.clone()
        }

        async fn run_turn_with_messages(
            &self,
            config: &TurnConfig,
            history: &mut Vec<Message>,
            user_messages: Vec<Message>,
            _cancel: CancellationToken,
        ) -> Result<StopReason> {
            let _ = self.events.send(AgentEvent::TurnStart {
                session_id: config.session_id.clone(),
            });
            for msg in user_messages {
                history.push(msg.clone());
                let _ = self.events.send(AgentEvent::MessageAdded {
                    session_id: config.session_id.clone(),
                    message: msg,
                });
            }
            let reply = Message::assistant(vec![ContentBlock::Text {
                text: format!("mock-reply:{}", self.id),
            }]);
            history.push(reply.clone());
            let _ = self.events.send(AgentEvent::MessageAdded {
                session_id: config.session_id.clone(),
                message: reply,
            });
            let _ = self.events.send(AgentEvent::TurnEnd {
                session_id: config.session_id.clone(),
                stop_reason: StopReason::EndTurn,
            });
            Ok(StopReason::EndTurn)
        }

        fn cancel_session_resources(&self, session_id: &str) {
            self.question_broker.cancel_session(session_id);
            self.approval_broker.cancel_session(session_id);
            self.cancelled_sessions
                .lock()
                .expect("cancelled mutex poisoned")
                .push(session_id.to_string());
        }

        fn question_broker(&self) -> &Arc<QuestionBroker> {
            &self.question_broker
        }

        fn approval_broker(&self) -> &Arc<ApprovalBroker> {
            &self.approval_broker
        }
    }

    fn make_turn_config(session_id: &str) -> TurnConfig {
        TurnConfig {
            session_id: session_id.to_string(),
            provider_id: "static".to_string(),
            model_id: "static-1".to_string(),
            working_dir: PathBuf::from("."),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::FullAuto,
            unattended: false,
            classifier: ClassifierConfig::default(),
            allowed_tools: None,
        }
    }

    #[tokio::test]
    async fn registry_registers_lists_and_resolves_with_fallback() {
        let providers = ProviderRegistry::new();
        providers.register(Arc::new(StaticProvider));
        let extensions = ExtensionHost::new(ToolRegistry::new(), providers);
        let native = NativeAgentRuntime::new(Agent::new(extensions));
        let registry = RuntimeRegistry::new(native);

        let mock = MockExternalRuntime::new("mock-cli", registry.event_sender());
        registry.register(mock);

        assert_eq!(registry.default_runtime_id(), NATIVE_RUNTIME_ID);

        let list = registry.list();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, NATIVE_RUNTIME_ID);
        assert!(list[0].capabilities.supports_providers);
        assert!(list[0].capabilities.supports_subagents);
        assert!(!list[0].capabilities.supports_mcp_bridge);
        assert!(list[0].capabilities.requires_jarvis_classifier);

        assert_eq!(list[1].id, "mock-cli");
        assert!(!list[1].capabilities.supports_providers);
        assert!(list[1].capabilities.supports_mcp_bridge);
        assert!(!list[1].capabilities.requires_jarvis_classifier);

        assert_eq!(registry.get("mock-cli").unwrap().id(), "mock-cli");
        assert!(matches!(
            registry.get("unknown-rt"),
            Err(AgentError::RuntimeNotFound(ref id)) if id == "unknown-rt"
        ));

        // get_or_default falls back to native for unknown or empty IDs
        assert_eq!(registry.get_or_default("unknown-rt").id(), NATIVE_RUNTIME_ID);
        assert_eq!(registry.get_or_default("").id(), NATIVE_RUNTIME_ID);
        assert_eq!(registry.get_or_default("mock-cli").id(), "mock-cli");
    }

    #[tokio::test]
    async fn polymorphic_turn_dispatch_and_unified_events() {
        let providers = ProviderRegistry::new();
        providers.register(Arc::new(StaticProvider));
        let extensions = ExtensionHost::new(ToolRegistry::new(), providers);
        let native = NativeAgentRuntime::new(Agent::new(extensions));
        let registry = RuntimeRegistry::new(native);

        let mock = MockExternalRuntime::new("mock-cli", registry.event_sender());
        registry.register(mock);

        let mut unified_rx = registry.subscribe();

        // Dispatch a native turn and a mock external turn polymorphically via Arc<dyn AgentRuntime>
        for (rt_id, session_id, expected_reply) in [
            (NATIVE_RUNTIME_ID, "sess-native", "native-reply"),
            ("mock-cli", "sess-mock", "mock-reply:mock-cli"),
        ] {
            let runtime: Arc<dyn AgentRuntime> = registry.get_or_default(rt_id);
            let mut history = Vec::new();
            let stop = runtime
                .run_turn_with_messages(
                    &make_turn_config(session_id),
                    &mut history,
                    vec![Message::user_text("hello")],
                    CancellationToken::new(),
                )
                .await
                .expect("turn should succeed");
            assert_eq!(stop, StopReason::EndTurn);
            assert!(
                history
                    .iter()
                    .any(|m| m.role == Role::Assistant && m.plain_text().contains(expected_reply)),
                "expected assistant reply '{expected_reply}' for runtime {rt_id}"
            );
        }

        // Verify both runtimes emitted TurnEnd events on the single unified subscriber
        let mut ended_sessions = Vec::new();
        while let Ok(ev) = unified_rx.try_recv() {
            if let AgentEvent::TurnEnd { session_id, .. } = ev {
                ended_sessions.push(session_id);
            }
        }
        assert!(ended_sessions.contains(&"sess-native".to_string()));
        assert!(ended_sessions.contains(&"sess-mock".to_string()));
    }

    #[tokio::test]
    async fn polymorphic_cancel_session_resources_cancels_brokers_and_external_state() {
        let extensions = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        let native = NativeAgentRuntime::new(Agent::new(extensions));
        let registry = RuntimeRegistry::new(native);

        let mock = MockExternalRuntime::new("mock-cli", registry.event_sender());
        let mock_cancelled = mock.cancelled_sessions.clone();
        registry.register(mock);

        for rt_id in [NATIVE_RUNTIME_ID, "mock-cli"] {
            let runtime = registry.get(rt_id).unwrap();
            let sid = format!("sess-{rt_id}");
            let events = runtime.event_sender();

            let q_broker = runtime.question_broker().clone();
            let q_events = events.clone();
            let q_sid = sid.clone();
            let q_task = tokio::spawn(async move {
                q_broker
                    .ask(
                        QuestionRequest {
                            id: format!("q-{rt_id}"),
                            session_id: q_sid,
                            tool_call_id: "tc-1".to_string(),
                            prompt: "Proceed?".to_string(),
                            options: vec![],
                            allow_multiple: false,
                            allow_freeform: true,
                        },
                        &q_events,
                        CancellationToken::new(),
                    )
                    .await
            });

            let a_broker = runtime.approval_broker().clone();
            let a_events = events.clone();
            let a_sid = sid.clone();
            let a_task = tokio::spawn(async move {
                a_broker
                    .request(
                        ApprovalRequest {
                            id: format!("a-{rt_id}"),
                            session_id: a_sid,
                            tool_call_id: "tc-2".to_string(),
                            tool_name: "bash".to_string(),
                            arguments: serde_json::json!({"command": "echo hi"}),
                            reason: "confirm".to_string(),
                            source: crate::types::PolicyDecisionSource::Rule,
                        },
                        &a_events,
                        CancellationToken::new(),
                    )
                    .await
            });

            // Yield so both broker futures register their pending oneshot senders.
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;

            runtime.cancel_session_resources(&sid);

            // Both pending interactive brokers should be resolved/cancelled immediately.
            let q_res = q_task.await.expect("question task should not panic");
            assert!(
                matches!(q_res, Err(AgentError::Interrupted))
                    || matches!(q_res, Ok(ref ans) if ans.declined),
                "expected cancelled/declined question, got {q_res:?}"
            );
            let a_res = a_task.await.expect("approval task should not panic");
            assert!(
                matches!(a_res, Err(AgentError::Interrupted)),
                "expected cancelled approval, got {a_res:?}"
            );
        }

        let recorded = mock_cancelled.lock().unwrap().clone();
        assert_eq!(recorded, vec!["sess-mock-cli".to_string()]);
    }
}
