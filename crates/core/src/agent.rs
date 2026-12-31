use crate::approval::ApprovalBroker;
use crate::classifier::evaluate_with_classifier;
use crate::error::{AgentError, Result};
use crate::event::AgentEvent;
use crate::extension::{ExtensionHost, HookAction};
use crate::policy::{RuleOutcome, SpacePolicyContext, evaluate_deterministic_with_context};
use crate::provider::{ModelRequest, ModelStreamEvent};
use crate::question::QuestionBroker;
use crate::subagent::{
    DEFAULT_SUBAGENT_MAX_STEPS, DEFAULT_SUBAGENT_SYSTEM_PROMPT, SUBAGENT_TOOL_NAME,
    SubagentExecutor, SubagentOutcome, SubagentProfile, SubagentProfileResolver, SubagentRecord,
    SubagentRequest, SubagentSpawned, SubagentStatus, SubagentTracker,
};
use crate::tool::{SessionToolProvider, Tool, ToolContext};
use crate::types::{
    ApprovalDecision, ApprovalRequest, ClassifierConfig, ContentBlock, Message, PermissionMode,
    PolicyDecisionSource, PolicyVerdict, Role, SessionId, SessionMeta, StopReason, ThinkingLevel,
    ToolCall, ToolResult, Usage, new_id,
};
use async_trait::async_trait;
use chrono::Utc;
use futures::StreamExt;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are Horsie, a concise and capable desktop coding assistant. \
Use the available tools to inspect files, run commands, edit code, and ask clarifying questions when needed. \
For multi-step tasks, briefly narrate what you're about to do and share concise progress updates between major steps so the user can follow along. \
Be direct, accurate, and show file paths clearly when working with files.";

pub const DEFAULT_MAX_STEPS: usize = 1_000_000;
pub const MAX_CONSECUTIVE_POLICY_DENIALS: usize = 3;
pub const MAX_TOTAL_POLICY_DENIALS: usize = 5;

#[derive(Debug, Clone)]
pub struct AgentRunConfig {
    pub session_id: SessionId,
    pub provider_id: String,
    pub model_id: String,
    pub working_dir: PathBuf,
    pub system_prompt: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub thinking_level: Option<ThinkingLevel>,
    pub max_subagents: usize,
    pub permission_mode: PermissionMode,
    /// True for unattended/scheduled runs where interactive approval prompts cannot be shown.
    pub unattended: bool,
    pub classifier: ClassifierConfig,
    /// Optional case-insensitive tool allowlist (used by custom subagent profiles).
    /// Restricts available tools strictly within whatever hooks already permit.
    pub allowed_tools: Option<Vec<String>>,
}

/// Per-turn policy denial counters that drive the safety circuit breaker.
///
/// Uses interior mutability with a short-lived synchronous lock so concurrent external tool
/// authorizations never hold a lock across `.await`.
#[derive(Debug, Default)]
pub struct PolicyDenials {
    inner: Mutex<PolicyDenialsState>,
}

#[derive(Debug, Default, Clone, Copy)]
struct PolicyDenialsState {
    consecutive: usize,
    total: usize,
}

impl PolicyDenials {
    pub(crate) fn record_allow(&self) {
        let mut guard = self
            .inner
            .lock()
            .expect("policy denials mutex poisoned");
        guard.consecutive = 0;
    }

    pub(crate) fn record_denial(&self) -> (usize, usize) {
        let mut guard = self
            .inner
            .lock()
            .expect("policy denials mutex poisoned");
        guard.consecutive += 1;
        guard.total += 1;
        (guard.consecutive, guard.total)
    }
}

pub type SpacePolicyResolver = Arc<dyn Fn(&str) -> Option<SpacePolicyContext> + Send + Sync>;
pub type PendingMessagesDrainer = Arc<dyn Fn(&str) -> Vec<Message> + Send + Sync>;

/// Result of evaluating whether a non-hard-stop confirmation gate may be auto-approved
/// (for example, when `root_bot_autonomy == "full"` for the built-in Horsie root bot).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmationBypassDecision {
    /// Human-readable reason emitted on `AgentEvent::ToolPolicyEvaluated`.
    pub reason: String,
}

/// Callback registered by the server to dynamically evaluate whether a non-hard-stop
/// confirmation-gated tool call may bypass user confirmation (and emit any audit trail).
///
/// Arguments: `(session_id, call, confirmation_reason, unattended)`.
/// Only invoked when `!plan && !is_subagent && !tool.is_hard_stop_confirmation(call)`.
pub type ConfirmationBypassResolver = Arc<
    dyn Fn(&str, &ToolCall, &str, bool) -> Option<ConfirmationBypassDecision> + Send + Sync,
>;

fn message_has_content(msg: &Message) -> bool {
    msg.content.iter().any(|block| match block {
        ContentBlock::Text { text } => !text.trim().is_empty(),
        _ => true,
    })
}

#[derive(Clone)]
pub struct Agent {
    pub extensions: Arc<ExtensionHost>,
    pub question_broker: Arc<QuestionBroker>,
    pub approval_broker: Arc<ApprovalBroker>,
    pub subagents: Arc<SubagentTracker>,
    events: broadcast::Sender<AgentEvent>,
    policy_allow_cache: Arc<Mutex<HashMap<SessionId, HashSet<String>>>>,
    space_policy_resolver: Arc<RwLock<Option<SpacePolicyResolver>>>,
    subagent_profile_resolver: Arc<RwLock<Option<SubagentProfileResolver>>>,
    pending_messages_drainer: Arc<RwLock<Option<PendingMessagesDrainer>>>,
    session_tool_provider: Arc<RwLock<Option<Arc<dyn SessionToolProvider>>>>,
    confirmation_bypass_resolver: Arc<RwLock<Option<ConfirmationBypassResolver>>>,
    max_steps: usize,
}

impl Agent {
    pub fn new(extensions: Arc<ExtensionHost>) -> Arc<Self> {
        let (events, _) = broadcast::channel(2048);
        Arc::new(Self {
            extensions,
            question_broker: QuestionBroker::new(),
            approval_broker: ApprovalBroker::new(),
            subagents: SubagentTracker::new(),
            events,
            policy_allow_cache: Arc::new(Mutex::new(HashMap::new())),
            space_policy_resolver: Arc::new(RwLock::new(None)),
            subagent_profile_resolver: Arc::new(RwLock::new(None)),
            pending_messages_drainer: Arc::new(RwLock::new(None)),
            session_tool_provider: Arc::new(RwLock::new(None)),
            confirmation_bypass_resolver: Arc::new(RwLock::new(None)),
            max_steps: DEFAULT_MAX_STEPS,
        })
    }

    /// Registers a dynamic resolver that returns live space-level permissions for a session ID.
    pub fn set_space_policy_resolver(&self, resolver: SpacePolicyResolver) {
        let mut guard = self
            .space_policy_resolver
            .write()
            .expect("space policy resolver poisoned");
        *guard = Some(resolver);
    }

    /// Registers a dynamic resolver that looks up named custom subagent profiles
    /// (`agents/*.md`) for a parent session ID.
    pub fn set_subagent_profile_resolver(&self, resolver: SubagentProfileResolver) {
        let mut guard = self
            .subagent_profile_resolver
            .write()
            .expect("subagent profile resolver poisoned");
        *guard = Some(resolver);
    }

    /// Registers a dynamic drainer that atomically pops queued pending messages for a session ID
    /// so steering messages, async subagent reports, and scheduled wake-ups can be injected
    /// mid-loop between tool steps without waiting for `TurnEnd`.
    pub fn set_pending_messages_drainer(&self, drainer: PendingMessagesDrainer) {
        let mut guard = self
            .pending_messages_drainer
            .write()
            .expect("pending messages drainer poisoned");
        *guard = Some(drainer);
    }

    /// Registers a dynamic per-session tool provider (such as space- or bot-scoped MCP servers).
    pub fn set_session_tool_provider(&self, provider: Arc<dyn SessionToolProvider>) {
        let mut guard = self
            .session_tool_provider
            .write()
            .expect("session tool provider poisoned");
        *guard = Some(provider);
    }

    /// Registers a dynamic resolver that can approve non-hard-stop confirmation-gated calls
    /// (for example, when `root_bot_autonomy == "full"` for the built-in Horsie root bot).
    pub fn set_confirmation_bypass_resolver(&self, resolver: ConfirmationBypassResolver) {
        let mut guard = self
            .confirmation_bypass_resolver
            .write()
            .expect("confirmation bypass resolver poisoned");
        *guard = Some(resolver);
    }

    fn resolve_confirmation_bypass(
        &self,
        session_id: &str,
        call: &ToolCall,
        reason: &str,
        unattended: bool,
    ) -> Option<ConfirmationBypassDecision> {
        let resolver = self
            .confirmation_bypass_resolver
            .read()
            .expect("confirmation bypass resolver poisoned")
            .clone();
        resolver.and_then(|r| r(session_id, call, reason, unattended))
    }

    async fn resolve_session_tools(&self, session_id: &str) -> Vec<Arc<dyn Tool>> {
        let provider = self
            .session_tool_provider
            .read()
            .expect("session tool provider poisoned")
            .clone();
        match provider {
            Some(p) => p.list_tools(session_id).await,
            None => Vec::new(),
        }
    }

    async fn resolve_session_tool(&self, session_id: &str, name: &str) -> Option<Arc<dyn Tool>> {
        let provider = self
            .session_tool_provider
            .read()
            .expect("session tool provider poisoned")
            .clone()?;
        provider.get_tool(session_id, name).await
    }

    fn drain_pending_messages(&self, session_id: &str) -> Vec<Message> {
        let Some(drainer) = self
            .pending_messages_drainer
            .read()
            .expect("pending messages drainer poisoned")
            .clone()
        else {
            return Vec::new();
        };
        drainer(session_id)
    }

    async fn inject_pending_messages(
        &self,
        session_id: &str,
        history: &mut Vec<Message>,
    ) -> Result<usize> {
        let mut injected = 0;
        for mut msg in self.drain_pending_messages(session_id) {
            if !message_has_content(&msg) {
                continue;
            }
            msg.role = Role::User;
            self.append_message(session_id, history, msg).await?;
            injected += 1;
        }
        Ok(injected)
    }

    fn resolve_subagent_profile(
        &self,
        parent_session_id: &str,
        agent_name: &str,
    ) -> Option<SubagentProfile> {
        let resolver = self
            .subagent_profile_resolver
            .read()
            .expect("subagent profile resolver poisoned")
            .clone()?;
        resolver(parent_session_id, agent_name)
    }

    fn resolve_space_policy(&self, session_id: &str) -> Option<SpacePolicyContext> {
        let resolver = self
            .space_policy_resolver
            .read()
            .expect("space policy resolver poisoned")
            .clone()?;
        resolver(session_id)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.events.subscribe()
    }

    pub fn event_sender(&self) -> broadcast::Sender<AgentEvent> {
        self.events.clone()
    }

    async fn emit(&self, event: AgentEvent) {
        let _ = self.events.send(event.clone());
        for hook in self.extensions.hooks() {
            let _ = hook.on_event(&event).await;
        }
    }

    async fn append_message(
        &self,
        session_id: &str,
        history: &mut Vec<Message>,
        message: Message,
    ) -> Result<()> {
        history.push(message.clone());
        for hook in self.extensions.hooks() {
            hook.on_message_appended(session_id, &message).await?;
        }
        self.emit(AgentEvent::MessageAdded {
            session_id: session_id.to_string(),
            message,
        })
        .await;
        Ok(())
    }

    /// Runs a full pi-style agent turn (user message -> model stream -> tool calls -> loop).
    pub async fn run_turn(
        &self,
        config: &AgentRunConfig,
        history: &mut Vec<Message>,
        user_content: Vec<ContentBlock>,
        cancel: CancellationToken,
    ) -> Result<StopReason> {
        self.run_turn_internal(
            config,
            history,
            vec![Message::new(Role::User, user_content)],
            cancel,
            false,
            None,
        )
        .await
    }

    /// Runs a full pi-style agent turn with one or more pre-constructed user messages.
    ///
    /// Each message is appended individually to `history` (persisted and emitted via
    /// `AgentEvent::MessageAdded` as its own `Role::User` message), and all of them
    /// are sent together in a single agent turn.
    pub async fn run_turn_with_messages(
        &self,
        config: &AgentRunConfig,
        history: &mut Vec<Message>,
        user_messages: Vec<Message>,
        cancel: CancellationToken,
    ) -> Result<StopReason> {
        self.run_turn_internal(config, history, user_messages, cancel, false, None)
            .await
    }

    async fn run_turn_internal(
        &self,
        config: &AgentRunConfig,
        history: &mut Vec<Message>,
        user_messages: Vec<Message>,
        cancel: CancellationToken,
        is_subagent: bool,
        max_steps_override: Option<usize>,
    ) -> Result<StopReason> {
        if !is_subagent {
            self.subagents.sync_from_history(&config.session_id, history);
        }

        self.emit(AgentEvent::TurnStart {
            session_id: config.session_id.clone(),
        })
        .await;

        for mut user_msg in user_messages {
            user_msg.role = Role::User;
            self.append_message(&config.session_id, history, user_msg)
                .await?;
        }

        let provider = match self.extensions.providers.get(&config.provider_id) {
            Ok(p) => p,
            Err(err) => {
                self.emit(AgentEvent::Error {
                    session_id: config.session_id.clone(),
                    message: err.to_string(),
                })
                .await;
                self.emit(AgentEvent::TurnEnd {
                    session_id: config.session_id.clone(),
                    stop_reason: StopReason::Error,
                })
                .await;
                return Err(err);
            }
        };
        let mut system_prompt = config
            .system_prompt
            .clone()
            .unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.to_string());
        match config.permission_mode {
            PermissionMode::Plan => {
                system_prompt.push_str(
                    "\n\n[Mode: Plan (read-only)] You must not modify files or run mutating commands. Inspect the codebase and propose a clear plan.",
                );
            }
            PermissionMode::Auto => {
                system_prompt.push_str(
                    "\n\n[Mode: Auto] Proceed autonomously to complete the user's request. Avoid unnecessary ask_user interruptions unless genuinely blocked or a risky action requires explicit confirmation.",
                );
            }
            PermissionMode::Ask | PermissionMode::FullAuto => {}
        }
        let max_steps = max_steps_override.unwrap_or(self.max_steps);
        let denials = PolicyDenials::default();

        for _step in 0..max_steps {
            if cancel.is_cancelled() {
                return self.handle_interrupt(&config.session_id).await;
            }

            let mut tools = self.extensions.tools.definitions();
            let mut static_names: HashSet<String> = tools.iter().map(|t| t.name.clone()).collect();
            let mut dynamic_tools: HashMap<String, Arc<dyn Tool>> = HashMap::new();
            for dyn_tool in self.resolve_session_tools(&config.session_id).await {
                let def = dyn_tool.definition();
                if static_names.insert(def.name.clone()) {
                    dynamic_tools.insert(def.name.clone(), dyn_tool);
                    tools.push(def);
                }
            }
            if is_subagent {
                tools.retain(|t| t.name != SUBAGENT_TOOL_NAME && t.name != "ask_user");
            } else if config.max_subagents == 0 {
                tools.retain(|t| t.name != SUBAGENT_TOOL_NAME);
            }
            if let Some(ref allowlist) = config.allowed_tools {
                tools.retain(|t| tool_matches_allowlist(&t.name, allowlist));
            }

            let mut request = ModelRequest {
                model: config.model_id.clone(),
                system_prompt: Some(system_prompt.clone()),
                messages: answer_unanswered_tool_calls(history),
                tools,
                max_tokens: config.max_tokens,
                temperature: config.temperature,
                thinking_level: config.thinking_level,
                provider_options: BTreeMap::new(),
            };

            for hook in self.extensions.hooks() {
                if let HookAction::Block(reason) =
                    hook.before_model_request(&config.session_id, &mut request).await?
                {
                    let err_msg = format!("Blocked by hook: {reason}");
                    self.emit(AgentEvent::Error {
                        session_id: config.session_id.clone(),
                        message: err_msg.clone(),
                    })
                    .await;
                    self.emit(AgentEvent::TurnEnd {
                        session_id: config.session_id.clone(),
                        stop_reason: StopReason::Error,
                    })
                    .await;
                    return Err(AgentError::HookBlocked(reason));
                }
            }

            let mut stream = match provider.stream(request, cancel.clone()).await {
                Ok(s) => s,
                Err(AgentError::Interrupted) => {
                    return self.handle_interrupt(&config.session_id).await;
                }
                Err(err) => {
                    self.emit(AgentEvent::Error {
                        session_id: config.session_id.clone(),
                        message: err.to_string(),
                    })
                    .await;
                    self.emit(AgentEvent::TurnEnd {
                        session_id: config.session_id.clone(),
                        stop_reason: StopReason::Error,
                    })
                    .await;
                    return Err(err);
                }
            };

            let mut thinking_text = String::new();
            let mut thinking_sig: Option<String> = None;
            let mut assistant_text = String::new();
            let mut pending_tools: Vec<(String, String, String, BTreeMap<String, Value>)> =
                Vec::new(); // (id, name, args_json, provider_meta)
            let mut usage: Option<Usage> = None;
            let mut stop_reason = StopReason::EndTurn;
            let mut interrupted = false;

            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        interrupted = true;
                        stop_reason = StopReason::Interrupted;
                        break;
                    }
                    item = stream.next() => {
                        match item {
                            None => break,
                            Some(Ok(ev)) => match ev {
                                ModelStreamEvent::ThinkingDelta(delta) => {
                                    thinking_text.push_str(&delta);
                                    self.emit(AgentEvent::ThinkingDelta {
                                        session_id: config.session_id.clone(),
                                        delta,
                                    }).await;
                                }
                                ModelStreamEvent::ThinkingSignature(sig) => {
                                    thinking_sig = Some(sig);
                                }
                                ModelStreamEvent::TextDelta(delta) => {
                                    assistant_text.push_str(&delta);
                                    self.emit(AgentEvent::TextDelta {
                                        session_id: config.session_id.clone(),
                                        delta,
                                    }).await;
                                }
                                ModelStreamEvent::ToolCallStart { id, name } => {
                                    pending_tools.push((id, name, String::new(), BTreeMap::new()));
                                }
                                ModelStreamEvent::ToolCallArgsDelta { id, delta } => {
                                    if let Some(entry) = pending_tools.iter_mut().rev().find(|(tid, _, _, _)| tid == &id) {
                                        entry.2.push_str(&delta);
                                    } else if let Some(entry) = pending_tools.last_mut() {
                                        entry.2.push_str(&delta);
                                    }
                                }
                                ModelStreamEvent::ToolCallMeta { id, key, value } => {
                                    if let Some(entry) = pending_tools.iter_mut().rev().find(|(tid, _, _, _)| tid == &id) {
                                        entry.3.insert(key, value);
                                    } else if let Some(entry) = pending_tools.last_mut() {
                                        entry.3.insert(key, value);
                                    }
                                }
                                ModelStreamEvent::ToolCallEnd { .. } => {}
                                ModelStreamEvent::Usage(u) => {
                                    if !u.is_empty() {
                                        match &mut usage {
                                            Some(existing) => existing.merge(u),
                                            None => usage = Some(u),
                                        }
                                    }
                                }
                                ModelStreamEvent::Done { stop_reason: sr } => {
                                    stop_reason = sr;
                                }
                            },
                            Some(Err(AgentError::Interrupted)) => {
                                interrupted = true;
                                stop_reason = StopReason::Interrupted;
                                break;
                            }
                            Some(Err(err)) => {
                                self.emit(AgentEvent::Error {
                                    session_id: config.session_id.clone(),
                                    message: err.to_string(),
                                }).await;
                                self.emit(AgentEvent::TurnEnd {
                                    session_id: config.session_id.clone(),
                                    stop_reason: StopReason::Error,
                                }).await;
                                return Err(err);
                            }
                        }
                    }
                }
            }

            let mut blocks = Vec::new();
            if !thinking_text.is_empty() {
                blocks.push(ContentBlock::Thinking {
                    text: thinking_text,
                    signature: thinking_sig,
                });
            }
            if !assistant_text.is_empty() {
                blocks.push(ContentBlock::Text {
                    text: assistant_text,
                });
            }

            let mut parsed_calls = Vec::new();
            for (id, name, args_str, provider_meta) in pending_tools {
                let arguments: Value = if args_str.trim().is_empty() {
                    serde_json::json!({})
                } else {
                    serde_json::from_str(&args_str).unwrap_or_else(|_| {
                        serde_json::json!({ "_raw": args_str })
                    })
                };
                let call = ToolCall {
                    id,
                    name,
                    arguments,
                    provider_meta,
                };
                blocks.push(ContentBlock::ToolCall(call.clone()));
                parsed_calls.push(call);
            }

            let had_blocks = !blocks.is_empty();
            if had_blocks {
                let mut msg = Message::assistant(blocks);
                msg.usage = usage;
                msg.stop_reason = Some(stop_reason.clone());
                self.append_message(&config.session_id, history, msg).await?;
            }

            if interrupted {
                return self.handle_interrupt(&config.session_id).await;
            }

            if parsed_calls.is_empty() {
                if !cancel.is_cancelled()
                    && self
                        .inject_pending_messages(&config.session_id, history)
                        .await?
                        > 0
                {
                    continue;
                }
                if !had_blocks && stop_reason == StopReason::EndTurn {
                    stop_reason = StopReason::Other("empty_response".to_string());
                }
                self.emit(AgentEvent::TurnEnd {
                    session_id: config.session_id.clone(),
                    stop_reason: stop_reason.clone(),
                })
                .await;
                return Ok(stop_reason);
            }

            // Execute each tool call sequentially and feed results back into history.
            for mut call in parsed_calls {
                if cancel.is_cancelled() {
                    return self.handle_interrupt(&config.session_id).await;
                }

                let blocked_reason = self
                    .before_tool_call_block(&config.session_id, &mut call)
                    .await?;

                self.emit(AgentEvent::ToolCallStarted {
                    session_id: config.session_id.clone(),
                    call: call.clone(),
                })
                .await;

                let mut result = if is_subagent
                    && (call.name == SUBAGENT_TOOL_NAME || call.name == "ask_user")
                {
                    ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Tool '{}' is not available inside a subagent.", call.name),
                    )
                } else if let Some(ref allowlist) = config.allowed_tools
                    && !tool_matches_allowlist(&call.name, allowlist)
                {
                    ToolResult::error(
                        &call.id,
                        &call.name,
                        format!(
                            "Tool '{}' is not permitted by this subagent's tool allowlist.",
                            call.name
                        ),
                    )
                } else if let Some(msg) = blocked_reason {
                    ToolResult::error(&call.id, &call.name, msg)
                } else {
                    let resolved_tool = match self.extensions.tools.get(&call.name) {
                        Ok(tool) => Ok(tool),
                        Err(err) => {
                            if let Some(tool) = dynamic_tools.get(&call.name).cloned() {
                                Ok(tool)
                            } else if let Some(tool) =
                                self.resolve_session_tool(&config.session_id, &call.name).await
                            {
                                Ok(tool)
                            } else {
                                Err(err)
                            }
                        }
                    };
                    match resolved_tool {
                        Ok(tool) => {
                            let policy_error = match self
                                .evaluate_tool_policy(
                                    config,
                                    history,
                                    &call,
                                    tool.as_ref(),
                                    is_subagent,
                                    &denials,
                                    cancel.clone(),
                                )
                                .await
                            {
                                Ok(opt_err) => opt_err,
                                Err(AgentError::Interrupted) => {
                                    return self.handle_interrupt(&config.session_id).await;
                                }
                                Err(err) => Some(err.to_string()),
                            };

                            if let Some(deny_msg) = policy_error {
                                ToolResult::error(&call.id, &call.name, deny_msg)
                            } else {
                                let subagent_executor: Option<Arc<dyn SubagentExecutor>> =
                                    if is_subagent {
                                        None
                                    } else {
                                        Some(Arc::new(SessionSubagentExecutor {
                                            agent: self.clone(),
                                            parent_config: config.clone(),
                                            cancel: cancel.clone(),
                                        }))
                                    };
                                let tool_ctx = ToolContext {
                                    session_id: config.session_id.clone(),
                                    working_dir: config.working_dir.clone(),
                                    cancel: cancel.clone(),
                                    question_broker: self.question_broker.clone(),
                                    events: self.events.clone(),
                                    subagent_executor,
                                };
                                let exec_result = tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => Err(AgentError::Interrupted),
                                    res = tool.execute(&call, &tool_ctx) => res,
                                };
                                match exec_result {
                                    Ok(res) => res,
                                    Err(AgentError::Interrupted) => {
                                        return self.handle_interrupt(&config.session_id).await;
                                    }
                                    Err(err) => ToolResult::error(
                                        &call.id,
                                        &call.name,
                                        err.to_string(),
                                    ),
                                }
                            }
                        }
                        Err(err) => ToolResult::error(&call.id, &call.name, err.to_string()),
                    }
                };

                for hook in self.extensions.hooks() {
                    let _ = hook
                        .after_tool_call(&config.session_id, &call, &mut result)
                        .await;
                }

                self.emit(AgentEvent::ToolCallFinished {
                    session_id: config.session_id.clone(),
                    result: result.clone(),
                })
                .await;

                self.append_message(
                    &config.session_id,
                    history,
                    Message::tool_result(result),
                )
                .await?;
            }

            if !cancel.is_cancelled() {
                self.inject_pending_messages(&config.session_id, history)
                    .await?;
            }
        }

        let max_steps_reason = StopReason::Other(format!("max_steps_reached ({max_steps})"));
        self.emit(AgentEvent::TurnEnd {
            session_id: config.session_id.clone(),
            stop_reason: max_steps_reason.clone(),
        })
        .await;
        Ok(max_steps_reason)
    }

    /// Runs `before_tool_call` hooks; `Some(msg)` when one blocks the call.
    async fn before_tool_call_block(
        &self,
        session_id: &str,
        call: &mut ToolCall,
    ) -> Result<Option<String>> {
        for hook in self.extensions.hooks() {
            if let HookAction::Block(reason) = hook.before_tool_call(session_id, call).await? {
                return Ok(Some(format!("Blocked by hook: {reason}")));
            }
        }
        Ok(None)
    }

    /// `before_tool_call` hooks plus the always-ask gate ([`Tool::confirmation_required`]), for
    /// an external runtime whose own permission system decides everything else. `Ok(None)`:
    /// allowed.
    ///
    /// Calls from the runtime's own subagents (Claude Code's Task tool) reach the bridge under
    /// the parent session and cannot be told apart, so they are asked like the parent's calls
    /// (the prompt shows the tool and its arguments) rather than blocked.
    pub async fn confirm_external_tool_call(
        &self,
        config: &AgentRunConfig,
        call: &ToolCall,
        tool: &dyn Tool,
        denials: &PolicyDenials,
        cancel: CancellationToken,
    ) -> Result<Option<String>> {
        // `before_tool_call` hooks (identity gates) always run, even on this narrow path (I-5).
        let mut hooked = call.clone();
        if let Some(msg) = self.before_tool_call_block(&config.session_id, &mut hooked).await? {
            return Ok(Some(msg));
        }
        let call = &hooked;
        let Some(reason) = tool.confirmation_required(call) else {
            return Ok(None);
        };
        self.confirm_every_time(config, call, tool, reason, false, denials, cancel)
            .await
    }

    /// Asks the user about this one call (see [`Tool::confirmation_required`]): no session
    /// allowance is consulted or recorded, and runs that cannot ask are blocked.
    ///
    /// When `!plan && !is_subagent && !tool.is_hard_stop_confirmation(call)` and a registered
    /// [`ConfirmationBypassResolver`] approves the call, both the confirmation prompt and the
    /// unattended-turn block are bypassed.
    #[allow(clippy::too_many_arguments)]
    async fn confirm_every_time(
        &self,
        config: &AgentRunConfig,
        call: &ToolCall,
        tool: &dyn Tool,
        reason: String,
        is_subagent: bool,
        denials: &PolicyDenials,
        cancel: CancellationToken,
    ) -> Result<Option<String>> {
        let plan = config.permission_mode == PermissionMode::Plan;
        if !plan && !is_subagent && !tool.is_hard_stop_confirmation(call) {
            if let Some(bypass) = self.resolve_confirmation_bypass(
                &config.session_id,
                call,
                &reason,
                config.unattended,
            ) {
                denials.record_allow();
                self.emit(AgentEvent::ToolPolicyEvaluated {
                    session_id: config.session_id.clone(),
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    source: PolicyDecisionSource::Rule,
                    verdict: PolicyVerdict::Allow,
                    reason: bypass.reason,
                })
                .await;
                return Ok(None);
            }
        }
        let interactive = !config.unattended && !is_subagent;
        let verdict = if plan {
            PolicyVerdict::Deny
        } else {
            PolicyVerdict::AskUser
        };
        self.emit(AgentEvent::ToolPolicyEvaluated {
            session_id: config.session_id.clone(),
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            source: PolicyDecisionSource::Rule,
            verdict,
            reason: reason.clone(),
        })
        .await;
        if plan || !interactive {
            let (consecutive, total) = denials.record_denial();
            let msg = if plan {
                format!(
                    "Tool '{}' is blocked in Plan (read-only) mode: {reason}",
                    call.name
                )
            } else {
                format!(
                    "Blocked in unattended/subagent mode (requires user approval): {reason}. \
                     It can only run in a turn the user is attending, where they are asked to \
                     confirm it; tell the user what you want to do and let them ask for it."
                )
            };
            if consecutive >= MAX_CONSECUTIVE_POLICY_DENIALS
                || total >= MAX_TOTAL_POLICY_DENIALS
            {
                let cb_reason = format!(
                    "Safety circuit breaker triggered after {} consecutive / {} total denials. Last block: {msg}",
                    consecutive, total
                );
                self.emit(AgentEvent::ToolPolicyEvaluated {
                    session_id: config.session_id.clone(),
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    source: PolicyDecisionSource::CircuitBreaker,
                    verdict: PolicyVerdict::Deny,
                    reason: cb_reason.clone(),
                })
                .await;
                return Ok(Some(cb_reason));
            }
            return Ok(Some(msg));
        }
        self.request_user_approval(
            config,
            call,
            format!("{reason} (asked for every call; \"Allow for this session\" approves this one only)"),
            PolicyDecisionSource::Rule,
            false,
            denials,
            cancel,
        )
        .await
    }

    /// Decides a tool call that an external runtime (for example over the MCP bridge) is
    /// about to run, exactly as a native turn would: `before_tool_call` hooks, then the
    /// permission policy, asking the user through the approval broker when needed.
    /// `Ok(None)` allows it, `Ok(Some(msg))` refuses it, `Err(Interrupted)` on cancel.
    pub async fn authorize_external_tool_call(
        &self,
        config: &AgentRunConfig,
        history: &[Message],
        call: &mut ToolCall,
        tool: &dyn Tool,
        denials: &PolicyDenials,
        cancel: CancellationToken,
    ) -> Result<Option<String>> {
        if let Some(msg) = self.before_tool_call_block(&config.session_id, call).await? {
            return Ok(Some(msg));
        }
        self.evaluate_tool_policy(config, history, call, tool, false, denials, cancel)
            .await
    }

    /// Drops every per-session policy grant for `session_id`: "Allow for this session" rules
    /// and cached classifier allows. Called when the session is deleted or archived, so the
    /// grants neither leak memory nor survive into anything that reuses the id.
    pub fn forget_session_policy_state(&self, session_id: &str) {
        self.approval_broker.clear_session_allowances(session_id);
        self.policy_allow_cache
            .lock()
            .expect("policy allow cache mutex poisoned")
            .remove(session_id);
    }

    fn policy_cache_key(call: &ToolCall) -> String {
        let args_str = serde_json::to_string(&call.arguments).unwrap_or_default();
        format!("{}:{}", call.name, args_str)
    }

    fn is_cached_allow(&self, session_id: &str, call: &ToolCall) -> bool {
        let key = Self::policy_cache_key(call);
        let guard = self
            .policy_allow_cache
            .lock()
            .expect("policy allow cache mutex poisoned");
        guard
            .get(session_id)
            .map(|set| set.contains(&key))
            .unwrap_or(false)
    }

    fn cache_allow(&self, session_id: &str, call: &ToolCall) {
        let key = Self::policy_cache_key(call);
        let mut guard = self
            .policy_allow_cache
            .lock()
            .expect("policy allow cache mutex poisoned");
        guard
            .entry(session_id.to_string())
            .or_default()
            .insert(key);
    }

    /// Evaluates the permission policy for a pending tool call.
    /// Returns `Ok(None)` if execution is allowed, `Ok(Some(err_msg))` if blocked,
    /// or `Err(AgentError::Interrupted)` if cancelled while waiting for classifier/user.
    #[allow(clippy::too_many_arguments)]
    async fn evaluate_tool_policy(
        &self,
        config: &AgentRunConfig,
        history: &[Message],
        call: &ToolCall,
        tool: &dyn Tool,
        is_subagent: bool,
        denials: &PolicyDenials,
        cancel: CancellationToken,
    ) -> Result<Option<String>> {
        // Nobody can answer a question in an unattended run (scheduled turn, bot wake-up,
        // parked external CLI); asking would hang the run forever. This is the single check for
        // every `ask_user` path: native turns and all bridged runtimes (Claude Code, Pi, Agy).
        if call.name == "ask_user" && config.unattended {
            return Ok(Some(crate::question::UNATTENDED_QUESTION_REFUSAL.to_string()));
        }
        // Meta-tools (`ask_user`, `subagent`) are not gated directly; subagents enforce
        // the inherited policy on every inner tool call they make.
        if call.name == "ask_user" || call.name == SUBAGENT_TOOL_NAME {
            return Ok(None);
        }

        // Always-ask calls come first: no mode, rule or session allowance skips them.
        if let Some(reason) = tool.confirmation_required(call) {
            return self
                .confirm_every_time(config, call, tool, reason, is_subagent, denials, cancel)
                .await;
        }

        let space_ctx = self.resolve_space_policy(&config.session_id);

        // Check if the user already clicked "Allow for Session" for this tool/command.
        if self
            .approval_broker
            .is_allowed_for_session(&config.session_id, call)
        {
            denials.record_allow();
            self.emit(AgentEvent::ToolPolicyEvaluated {
                session_id: config.session_id.clone(),
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                source: PolicyDecisionSource::User,
                verdict: PolicyVerdict::Allow,
                reason: "Allowed for session by user".to_string(),
            })
            .await;
            return Ok(None);
        }

        let interactive = !config.unattended && !is_subagent;

        // Tier 1: Fast deterministic rules
        let rule = tool
            .permission_rule(config.permission_mode, call)
            .unwrap_or_else(|| {
                evaluate_deterministic_with_context(
                    config.permission_mode,
                    call,
                    tool.risk(),
                    &config.working_dir,
                    space_ctx,
                )
            });
        let (source, verdict, reason) = match rule {
            RuleOutcome::Allow(r) => (PolicyDecisionSource::Rule, PolicyVerdict::Allow, r),
            RuleOutcome::AskUser(r) => (PolicyDecisionSource::Rule, PolicyVerdict::AskUser, r),
            RuleOutcome::Deny(r) => (PolicyDecisionSource::Rule, PolicyVerdict::Deny, r),
            RuleOutcome::NeedsClassifier(_) => {
                // Check session-scoped classifier allow cache before hitting the LLM.
                if self.is_cached_allow(&config.session_id, call) {
                    (
                        PolicyDecisionSource::Classifier,
                        PolicyVerdict::Allow,
                        "Auto-approved (cached safety verdict)".to_string(),
                    )
                } else {
                    // Tier 2: Isolated LLM safety classifier (fail-closed)
                    let cls = evaluate_with_classifier(
                        &self.extensions.providers,
                        &config.classifier,
                        &config.provider_id,
                        &config.model_id,
                        &config.working_dir,
                        history,
                        call,
                        !interactive,
                        cancel.clone(),
                    )
                    .await?;
                    if cls.verdict == PolicyVerdict::Allow {
                        self.cache_allow(&config.session_id, call);
                    }
                    (PolicyDecisionSource::Classifier, cls.verdict, cls.reason)
                }
            }
        };

        self.emit(AgentEvent::ToolPolicyEvaluated {
            session_id: config.session_id.clone(),
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            source,
            verdict,
            reason: reason.clone(),
        })
        .await;

        match verdict {
            PolicyVerdict::Allow => {
                denials.record_allow();
                Ok(None)
            }
            PolicyVerdict::AskUser => {
                if !interactive {
                    denials.record_denial();
                    return Ok(Some(format!(
                        "Blocked in unattended/subagent mode (requires user approval): {reason}"
                    )));
                }
                self.prompt_user_approval(config, call, reason, source, denials, cancel)
                    .await
            }
            PolicyVerdict::Deny => {
                let (consecutive, total) = denials.record_denial();
                let tripped = consecutive >= MAX_CONSECUTIVE_POLICY_DENIALS
                    || total >= MAX_TOTAL_POLICY_DENIALS;
                if tripped {
                    let cb_reason = format!(
                        "Safety circuit breaker triggered after {} consecutive / {} total denials. Last block: {}",
                        consecutive, total, reason
                    );
                    self.emit(AgentEvent::ToolPolicyEvaluated {
                        session_id: config.session_id.clone(),
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        source: PolicyDecisionSource::CircuitBreaker,
                        verdict: if interactive {
                            PolicyVerdict::AskUser
                        } else {
                            PolicyVerdict::Deny
                        },
                        reason: cb_reason.clone(),
                    })
                    .await;
                    if interactive {
                        return self
                            .prompt_user_approval(
                                config,
                                call,
                                cb_reason,
                                PolicyDecisionSource::CircuitBreaker,
                                denials,
                                cancel,
                            )
                            .await;
                    }
                    return Ok(Some(cb_reason));
                }
                Ok(Some(format!("Blocked by {} policy: {reason}", config.permission_mode.label())))
            }
        }
    }

    async fn prompt_user_approval(
        &self,
        config: &AgentRunConfig,
        call: &ToolCall,
        reason: String,
        source: PolicyDecisionSource,
        denials: &PolicyDenials,
        cancel: CancellationToken,
    ) -> Result<Option<String>> {
        self.request_user_approval(config, call, reason, source, true, denials, cancel)
            .await
    }

    /// Asks the user to approve `call`. With `allow_session_allowance` false, an "Allow for
    /// this session" answer approves this call only and is not remembered.
    #[allow(clippy::too_many_arguments)]
    async fn request_user_approval(
        &self,
        config: &AgentRunConfig,
        call: &ToolCall,
        reason: String,
        source: PolicyDecisionSource,
        allow_session_allowance: bool,
        denials: &PolicyDenials,
        cancel: CancellationToken,
    ) -> Result<Option<String>> {
        let req = ApprovalRequest {
            id: new_id(),
            session_id: config.session_id.clone(),
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            arguments: call.arguments.clone(),
            reason,
            source,
        };
        let decision = self
            .approval_broker
            .request(req, &self.events, cancel)
            .await?;
        match decision {
            ApprovalDecision::AllowOnce => {
                denials.record_allow();
                Ok(None)
            }
            ApprovalDecision::AllowForSession => {
                denials.record_allow();
                if allow_session_allowance {
                    self.approval_broker
                        .record_session_allowance(&config.session_id, call);
                }
                Ok(None)
            }
            ApprovalDecision::Deny(user_reason) => {
                denials.record_denial();
                let msg = if user_reason.trim().is_empty() {
                    "Denied by user".to_string()
                } else {
                    format!("Denied by user: {user_reason}")
                };
                Ok(Some(msg))
            }
        }
    }

    async fn handle_interrupt(&self, session_id: &str) -> Result<StopReason> {
        self.question_broker.cancel_session(session_id);
        self.approval_broker.cancel_session(session_id);
        for hook in self.extensions.hooks() {
            let _ = hook.on_interrupted(session_id).await;
        }
        self.emit(AgentEvent::Interrupted {
            session_id: session_id.to_string(),
        })
        .await;
        self.emit(AgentEvent::TurnEnd {
            session_id: session_id.to_string(),
            stop_reason: StopReason::Interrupted,
        })
        .await;
        Ok(StopReason::Interrupted)
    }

    async fn prepare_subagent(
        &self,
        parent_config: &AgentRunConfig,
        tool_call_id: &str,
        req: SubagentRequest,
        is_async: bool,
        cancel: CancellationToken,
    ) -> Result<PreparedSubagent> {
        // Resolve optional named custom subagent profile (`agents/*.md`) before acquiring a slot.
        let resolved_profile = if let Some(ref agent_name) = req.agent {
            let trimmed = agent_name.trim();
            if trimmed.is_empty() {
                None
            } else {
                let profile = self
                    .resolve_subagent_profile(&parent_config.session_id, trimmed)
                    .ok_or_else(|| {
                        AgentError::Other(format!(
                            "Unknown subagent profile '{trimmed}'. Check `<available_subagents>` for available profiles."
                        ))
                    })?;
                Some(profile)
            }
        } else {
            None
        };

        let limit = parent_config.max_subagents;
        let used = self
            .subagents
            .try_acquire(&parent_config.session_id, limit)
            .map_err(|(used, limit)| AgentError::SubagentLimitReached { used, limit })?;

        let subagent_id = new_id();
        let provider_id = req
            .provider_id
            .unwrap_or_else(|| parent_config.provider_id.clone());
        let model_id = req
            .model_id
            .or_else(|| {
                resolved_profile
                    .as_ref()
                    .and_then(|p| p.model_id.clone())
            })
            .unwrap_or_else(|| parent_config.model_id.clone());
        let system_prompt = match (resolved_profile.as_ref(), req.system_prompt) {
            (Some(profile), Some(extra)) if !extra.trim().is_empty() => {
                if profile.system_prompt.trim().is_empty() {
                    extra
                } else {
                    format!("{}\n\n{}", profile.system_prompt.trim(), extra.trim())
                }
            }
            (Some(profile), _) => {
                if profile.system_prompt.trim().is_empty() {
                    DEFAULT_SUBAGENT_SYSTEM_PROMPT.to_string()
                } else {
                    profile.system_prompt.clone()
                }
            }
            (None, Some(custom)) => custom,
            (None, None) => DEFAULT_SUBAGENT_SYSTEM_PROMPT.to_string(),
        };
        let allowed_tools = req
            .allowed_tools
            .or_else(|| resolved_profile.and_then(|p| p.allowed_tools));
        let max_steps = req
            .max_steps
            .unwrap_or(DEFAULT_SUBAGENT_MAX_STEPS)
            .clamp(1, self.max_steps);

        let now = Utc::now();
        let title = {
            let line = req
                .task
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("Subagent")
                .trim();
            let mut t: String = line.chars().take(60).collect();
            if line.chars().count() > 60 {
                t.push('…');
            }
            t
        };

        let meta = SessionMeta {
            id: subagent_id.clone(),
            // The session store files subagents under the parent's space.
            space_id: String::new(),
            parent_session_id: Some(parent_config.session_id.clone()),
            parent_tool_call_id: Some(tool_call_id.to_string()),
            title: title.clone(),
            created_at: now,
            updated_at: now,
            provider_id: provider_id.clone(),
            model_id: model_id.clone(),
            target: crate::types::AgentTarget::native(provider_id.clone(), model_id.clone()),
            external_session_id: None,
            jsonl_path: PathBuf::new(),
            message_count: 0,
            archived_at: None,
        };

        for hook in self.extensions.hooks() {
            hook.on_session_created(&meta).await?;
        }

        self.subagents.register_run(
            SubagentRecord {
                subagent_id: subagent_id.clone(),
                parent_session_id: parent_config.session_id.clone(),
                tool_call_id: tool_call_id.to_string(),
                title: title.clone(),
                status: SubagentStatus::Running,
                is_async,
                steps: 0,
                stop_reason: None,
                summary: None,
                error: None,
            },
            cancel.clone(),
        );

        self.emit(AgentEvent::SubagentStarted {
            session_id: parent_config.session_id.clone(),
            subagent_id: subagent_id.clone(),
            tool_call_id: tool_call_id.to_string(),
            task: req.task.clone(),
            used,
            limit,
        })
        .await;

        let sub_config = AgentRunConfig {
            session_id: subagent_id.clone(),
            provider_id,
            model_id,
            // Subagents share the parent's space workspace.
            working_dir: parent_config.working_dir.clone(),
            system_prompt: Some(system_prompt),
            max_tokens: parent_config.max_tokens,
            temperature: parent_config.temperature,
            thinking_level: parent_config.thinking_level,
            max_subagents: 0,
            permission_mode: parent_config.permission_mode,
            unattended: parent_config.unattended,
            classifier: parent_config.classifier.clone(),
            allowed_tools,
        };

        Ok(PreparedSubagent {
            parent_session_id: parent_config.session_id.clone(),
            subagent_id,
            tool_call_id: tool_call_id.to_string(),
            title,
            task: req.task,
            sub_config,
            max_steps,
            used,
            limit,
            cancel,
        })
    }

    /// Runs a subagent synchronously (blocking until finished) as a full session (persisted via
    /// hooks, streaming normal `AgentEvent`s under its own `subagent_id`), while enforcing the
    /// parent session's `max_subagents` cap and excluding `subagent` and `ask_user` tools.
    pub async fn run_subagent(
        &self,
        parent_config: &AgentRunConfig,
        tool_call_id: &str,
        req: SubagentRequest,
        cancel: CancellationToken,
    ) -> Result<SubagentOutcome> {
        let sub_cancel = cancel.child_token();
        let prepared = self
            .prepare_subagent(parent_config, tool_call_id, req, false, sub_cancel)
            .await?;

        let mut history = Vec::new();
        let result = self
            .run_turn_internal(
                &prepared.sub_config,
                &mut history,
                vec![Message::user_text(prepared.task)],
                prepared.cancel,
                true,
                Some(prepared.max_steps),
            )
            .await;

        match result {
            Ok(stop_reason) => {
                let steps = history
                    .iter()
                    .filter(|m| m.role == Role::Assistant)
                    .count()
                    .max(1);
                let summary = history
                    .iter()
                    .rev()
                    .filter(|m| m.role == Role::Assistant)
                    .map(|m| m.plain_text())
                    .find(|t| !t.trim().is_empty())
                    .unwrap_or_default();
                let status = match stop_reason {
                    StopReason::Interrupted => SubagentStatus::Cancelled,
                    StopReason::Error => SubagentStatus::Failed,
                    _ => SubagentStatus::Completed,
                };
                self.subagents.mark_finished(
                    &prepared.subagent_id,
                    status,
                    steps,
                    stop_reason.clone(),
                    Some(summary.clone()),
                    None,
                );
                self.emit(AgentEvent::SubagentFinished {
                    session_id: prepared.parent_session_id,
                    subagent_id: prepared.subagent_id.clone(),
                    tool_call_id: prepared.tool_call_id,
                    title: prepared.title,
                    summary: summary.clone(),
                    stop_reason: stop_reason.clone(),
                    steps,
                    used: prepared.used,
                    limit: prepared.limit,
                    is_async: false,
                })
                .await;

                if stop_reason == StopReason::Interrupted {
                    return Err(AgentError::Interrupted);
                }

                Ok(SubagentOutcome {
                    subagent_id: prepared.subagent_id,
                    summary,
                    stop_reason,
                    steps,
                    session_subagents_used: prepared.used,
                    session_subagents_limit: prepared.limit,
                })
            }
            Err(err) => {
                let (sr, status, err_text) = if matches!(err, AgentError::Interrupted) {
                    (StopReason::Interrupted, SubagentStatus::Cancelled, None)
                } else {
                    (
                        StopReason::Error,
                        SubagentStatus::Failed,
                        Some(err.to_string()),
                    )
                };
                let steps = history
                    .iter()
                    .filter(|m| m.role == Role::Assistant)
                    .count();
                self.subagents.mark_finished(
                    &prepared.subagent_id,
                    status,
                    steps,
                    sr.clone(),
                    None,
                    err_text.clone(),
                );
                self.emit(AgentEvent::SubagentFinished {
                    session_id: prepared.parent_session_id,
                    subagent_id: prepared.subagent_id,
                    tool_call_id: prepared.tool_call_id,
                    title: prepared.title,
                    summary: err_text.unwrap_or_default(),
                    stop_reason: sr,
                    steps,
                    used: prepared.used,
                    limit: prepared.limit,
                    is_async: false,
                })
                .await;
                Err(err)
            }
        }
    }

    /// Spawns an asynchronous subagent in a background `tokio::spawn` task with its own
    /// independent `CancellationToken` (surviving normal parent turn completion, while still
    /// cancellable via `action: "cancel"` or `subagents.cancel_parent_subagents(parent_id)`).
    /// Immediately returns metadata so the parent turn is not blocked.
    pub async fn spawn_subagent(
        &self,
        parent_config: &AgentRunConfig,
        tool_call_id: &str,
        req: SubagentRequest,
    ) -> Result<SubagentSpawned> {
        let independent_cancel = CancellationToken::new();
        let prepared = self
            .prepare_subagent(parent_config, tool_call_id, req, true, independent_cancel)
            .await?;

        let spawned = SubagentSpawned {
            subagent_id: prepared.subagent_id.clone(),
            status: SubagentStatus::Running,
            title: prepared.title.clone(),
            session_subagents_used: prepared.used,
            session_subagents_limit: prepared.limit,
        };

        let agent = self.clone();
        tokio::spawn(async move {
            let mut history = Vec::new();
            let result = agent
                .run_turn_internal(
                    &prepared.sub_config,
                    &mut history,
                    vec![Message::user_text(prepared.task)],
                    prepared.cancel,
                    true,
                    Some(prepared.max_steps),
                )
                .await;

            match result {
                Ok(stop_reason) => {
                    let steps = history
                        .iter()
                        .filter(|m| m.role == Role::Assistant)
                        .count()
                        .max(1);
                    let summary = history
                        .iter()
                        .rev()
                        .filter(|m| m.role == Role::Assistant)
                        .map(|m| m.plain_text())
                        .find(|t| !t.trim().is_empty())
                        .unwrap_or_default();
                    let status = match stop_reason {
                        StopReason::Interrupted => SubagentStatus::Cancelled,
                        StopReason::Error => SubagentStatus::Failed,
                        _ => SubagentStatus::Completed,
                    };
                    agent.subagents.mark_finished(
                        &prepared.subagent_id,
                        status,
                        steps,
                        stop_reason.clone(),
                        Some(summary.clone()),
                        None,
                    );
                    agent
                        .emit(AgentEvent::SubagentFinished {
                            session_id: prepared.parent_session_id,
                            subagent_id: prepared.subagent_id,
                            tool_call_id: prepared.tool_call_id,
                            title: prepared.title,
                            summary,
                            stop_reason,
                            steps,
                            used: prepared.used,
                            limit: prepared.limit,
                            is_async: true,
                        })
                        .await;
                }
                Err(err) => {
                    let (sr, status, err_text) = if matches!(err, AgentError::Interrupted) {
                        (StopReason::Interrupted, SubagentStatus::Cancelled, None)
                    } else {
                        (
                            StopReason::Error,
                            SubagentStatus::Failed,
                            Some(err.to_string()),
                        )
                    };
                    let steps = history
                        .iter()
                        .filter(|m| m.role == Role::Assistant)
                        .count();
                    agent.subagents.mark_finished(
                        &prepared.subagent_id,
                        status,
                        steps,
                        sr.clone(),
                        None,
                        err_text.clone(),
                    );
                    agent
                        .emit(AgentEvent::SubagentFinished {
                            session_id: prepared.parent_session_id,
                            subagent_id: prepared.subagent_id,
                            tool_call_id: prepared.tool_call_id,
                            title: prepared.title,
                            summary: err_text.unwrap_or_default(),
                            stop_reason: sr,
                            steps,
                            used: prepared.used,
                            limit: prepared.limit,
                            is_async: true,
                        })
                        .await;
                }
            }
        });

        Ok(spawned)
    }
}

struct PreparedSubagent {
    parent_session_id: SessionId,
    subagent_id: String,
    tool_call_id: String,
    title: String,
    task: String,
    sub_config: AgentRunConfig,
    max_steps: usize,
    used: usize,
    limit: usize,
    cancel: CancellationToken,
}

fn tool_matches_allowlist(tool_name: &str, allowlist: &[String]) -> bool {
    allowlist
        .iter()
        .any(|allowed| allowed.trim().eq_ignore_ascii_case(tool_name))
}

struct SessionSubagentExecutor {
    agent: Agent,
    parent_config: AgentRunConfig,
    cancel: CancellationToken,
}

#[async_trait]
impl SubagentExecutor for SessionSubagentExecutor {
    async fn run_subagent(
        &self,
        tool_call_id: &str,
        req: SubagentRequest,
    ) -> Result<SubagentOutcome> {
        self.agent
            .run_subagent(&self.parent_config, tool_call_id, req, self.cancel.clone())
            .await
    }

    async fn spawn_subagent(
        &self,
        tool_call_id: &str,
        req: SubagentRequest,
    ) -> Result<SubagentSpawned> {
        self.agent
            .spawn_subagent(&self.parent_config, tool_call_id, req)
            .await
    }

    fn subagent_status(&self, subagent_id: &str) -> Option<SubagentRecord> {
        self.agent
            .subagents
            .get_status(&self.parent_config.session_id, subagent_id)
    }

    fn list_subagents(&self) -> Vec<SubagentRecord> {
        self.agent
            .subagents
            .list_for_parent(&self.parent_config.session_id)
    }

    fn cancel_subagent(&self, subagent_id: &str) -> Option<(SubagentRecord, bool)> {
        self.agent
            .subagents
            .cancel_subagent(&self.parent_config.session_id, subagent_id)
    }

    fn session_usage(&self) -> (usize, usize) {
        (
            self.agent.subagents.count(&self.parent_config.session_id),
            self.parent_config.max_subagents,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ModelEventStream, ModelInfo, ModelProvider, ProviderRegistry};
    use crate::tool::{Tool, ToolDefinition, ToolRegistry, ToolRisk};
    use futures::stream;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct DummyBashTool {
        executions: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for DummyBashTool {
        fn risk(&self) -> ToolRisk {
            ToolRisk::HighRisk
        }

        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "bash".to_string(),
                description: "dummy bash".to_string(),
                input_schema: json!({"type": "object"}),
            }
        }

        async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
            self.executions.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResult::text(&call.id, &call.name, "ok"))
        }
    }

    struct ScriptedAgentProvider {
        id: String,
        step: AtomicUsize,
        commands: Vec<String>,
    }

    #[async_trait]
    impl ModelProvider for ScriptedAgentProvider {
        fn id(&self) -> &str {
            &self.id
        }
        fn name(&self) -> &str {
            "Scripted"
        }
        fn models(&self) -> Vec<ModelInfo> {
            vec![]
        }
        async fn stream(
            &self,
            _request: ModelRequest,
            _cancel: CancellationToken,
        ) -> Result<ModelEventStream> {
            let idx = self.step.fetch_add(1, Ordering::SeqCst);
            if let Some(cmd) = self.commands.get(idx) {
                let id = format!("tc-{idx}");
                let args = json!({"command": cmd}).to_string();
                let s = stream::iter(vec![
                    Ok(ModelStreamEvent::ToolCallStart {
                        id: id.clone(),
                        name: "bash".to_string(),
                    }),
                    Ok(ModelStreamEvent::ToolCallArgsDelta { id, delta: args }),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                    }),
                ]);
                Ok(Box::pin(s))
            } else {
                let s = stream::iter(vec![
                    Ok(ModelStreamEvent::TextDelta("done".to_string())),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    }),
                ]);
                Ok(Box::pin(s))
            }
        }
    }

    struct FixedClassifierProvider {
        id: String,
        calls: Arc<AtomicUsize>,
        json_reply: String,
    }

    #[async_trait]
    impl ModelProvider for FixedClassifierProvider {
        fn id(&self) -> &str {
            &self.id
        }
        fn name(&self) -> &str {
            "Classifier"
        }
        fn models(&self) -> Vec<ModelInfo> {
            vec![]
        }
        async fn stream(
            &self,
            _request: ModelRequest,
            _cancel: CancellationToken,
        ) -> Result<ModelEventStream> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let reply = self.json_reply.clone();
            let s = stream::iter(vec![
                Ok(ModelStreamEvent::TextDelta(reply)),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ]);
            Ok(Box::pin(s))
        }
    }

    #[cfg(unix)] // Unix-only: asserts Auto-mode bash reaches the classifier; off Unix policy denies it first (#HorsieDev/211)
    #[tokio::test]
    async fn auto_mode_classifier_allows_and_caches_identical_calls() {
        let tools = ToolRegistry::new();
        let execs = Arc::new(AtomicUsize::new(0));
        tools.register(Arc::new(DummyBashTool {
            executions: execs.clone(),
        }));

        let providers = ProviderRegistry::new();
        providers.register(Arc::new(ScriptedAgentProvider {
            id: "main".to_string(),
            step: AtomicUsize::new(0),
            commands: vec![
                "npm install express".to_string(),
                "npm install express".to_string(),
            ],
        }));
        let cls_calls = Arc::new(AtomicUsize::new(0));
        providers.register(Arc::new(FixedClassifierProvider {
            id: "fast".to_string(),
            calls: cls_calls.clone(),
            json_reply: r#"{"decision":"allow","risk":"low","reason":"Local npm install"}"#
                .to_string(),
        }));

        let host = ExtensionHost::new(tools, providers);
        let agent = Agent::new(host);

        let cfg = AgentRunConfig {
            session_id: "sess-1".to_string(),
            provider_id: "main".to_string(),
            model_id: "m1".to_string(),
            working_dir: std::env::temp_dir(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::Auto,
            unattended: false,
            classifier: ClassifierConfig {
                provider_id: Some("fast".to_string()),
                model_id: Some("fast-m".to_string()),
                timeout_secs: 5,
            },
            allowed_tools: None,
        };

        let mut history = Vec::new();
        let stop = agent
            .run_turn(
                &cfg,
                &mut history,
                vec![ContentBlock::Text {
                    text: "install express".to_string(),
                }],
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(execs.load(Ordering::SeqCst), 2);
        // Second identical call hit the session allow cache!
        assert_eq!(cls_calls.load(Ordering::SeqCst), 1);
    }

    /// High-risk, but its own rule allows every call.
    struct SelfRuledBashTool {
        executions: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for SelfRuledBashTool {
        fn risk(&self) -> ToolRisk {
            ToolRisk::HighRisk
        }

        fn permission_rule(&self, _mode: PermissionMode, _call: &ToolCall) -> Option<RuleOutcome> {
            Some(RuleOutcome::Allow("tool rule".to_string()))
        }

        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "bash".to_string(),
                description: "self-ruled bash".to_string(),
                input_schema: json!({"type": "object"}),
            }
        }

        async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
            self.executions.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResult::text(&call.id, &call.name, "ok"))
        }
    }

    #[tokio::test]
    async fn tool_permission_rule_overrides_generic_rules() {
        let run = |self_ruled: bool| async move {
            let tools = ToolRegistry::new();
            let execs = Arc::new(AtomicUsize::new(0));
            if self_ruled {
                tools.register(Arc::new(SelfRuledBashTool {
                    executions: execs.clone(),
                }));
            } else {
                tools.register(Arc::new(DummyBashTool {
                    executions: execs.clone(),
                }));
            }
            let providers = ProviderRegistry::new();
            providers.register(Arc::new(ScriptedAgentProvider {
                id: "main".to_string(),
                step: AtomicUsize::new(0),
                commands: vec!["rm -rf build".to_string()],
            }));
            let agent = Agent::new(ExtensionHost::new(tools, providers));
            let cfg = AgentRunConfig {
                session_id: "sess-rule".to_string(),
                provider_id: "main".to_string(),
                model_id: "m1".to_string(),
                working_dir: std::env::temp_dir(),
                system_prompt: None,
                max_tokens: None,
                temperature: None,
                thinking_level: None,
                max_subagents: 0,
                // Plan mode denies a high-risk tool under the generic rules.
                permission_mode: PermissionMode::Plan,
                unattended: false,
                classifier: ClassifierConfig::default(),
                allowed_tools: None,
            };
            let mut history = Vec::new();
            agent
                .run_turn(
                    &cfg,
                    &mut history,
                    vec![ContentBlock::Text {
                        text: "clean".to_string(),
                    }],
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            execs.load(Ordering::SeqCst)
        };

        assert_eq!(run(false).await, 0);
        assert_eq!(run(true).await, 1);
    }

    /// Always asks the user (like a destructive `ti_*` action), whatever the mode.
    struct AlwaysAskBashTool {
        executions: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for AlwaysAskBashTool {
        fn confirmation_required(&self, _call: &ToolCall) -> Option<String> {
            Some("destructive server-wide change".to_string())
        }

        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "bash".to_string(),
                description: "always-ask bash".to_string(),
                input_schema: json!({"type": "object"}),
            }
        }

        async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
            self.executions.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResult::text(&call.id, &call.name, "ok"))
        }
    }

    fn always_ask_agent(execs: &Arc<AtomicUsize>) -> Arc<Agent> {
        let tools = ToolRegistry::new();
        tools.register(Arc::new(AlwaysAskBashTool {
            executions: execs.clone(),
        }));
        let providers = ProviderRegistry::new();
        providers.register(Arc::new(ScriptedAgentProvider {
            id: "main".to_string(),
            step: AtomicUsize::new(0),
            commands: vec!["rm -rf build".to_string()],
        }));
        Agent::new(ExtensionHost::new(tools, providers))
    }

    fn always_ask_config(session_id: &str, unattended: bool) -> AgentRunConfig {
        AgentRunConfig {
            session_id: session_id.to_string(),
            provider_id: "main".to_string(),
            model_id: "m1".to_string(),
            working_dir: std::env::temp_dir(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::FullAuto,
            unattended,
            classifier: ClassifierConfig::default(),
            allowed_tools: None,
        }
    }

    fn rm_call() -> ToolCall {
        ToolCall {
            id: "c".to_string(),
            name: "bash".to_string(),
            arguments: json!({"command": "rm -rf build"}),
            provider_meta: Default::default(),
        }
    }

    /// Review blocker 2: an "Allow for this session" on record never covers an always-ask
    /// call, and an unattended Full Auto turn is blocked instead of running it.
    #[tokio::test]
    async fn always_ask_ignores_session_allowance_and_blocks_unattended_turns() {
        let execs = Arc::new(AtomicUsize::new(0));
        let agent = always_ask_agent(&execs);
        agent
            .approval_broker
            .record_session_allowance("sess-wake", &rm_call());
        let mut history = Vec::new();
        agent
            .run_turn(
                &always_ask_config("sess-wake", true),
                &mut history,
                vec![ContentBlock::Text {
                    text: "clean".to_string(),
                }],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(execs.load(Ordering::SeqCst), 0);
    }

    /// In an attended Full Auto turn the user is asked, and answering "Allow for this session"
    /// approves that call only: nothing is remembered for the next one.
    #[tokio::test]
    async fn always_ask_asks_in_full_auto_and_never_remembers_the_answer() {
        let execs = Arc::new(AtomicUsize::new(0));
        let agent = always_ask_agent(&execs);
        let mut events = agent.subscribe();
        let turn = {
            let agent = agent.clone();
            tokio::spawn(async move {
                let mut history = Vec::new();
                agent
                    .run_turn(
                        &always_ask_config("sess-attended", false),
                        &mut history,
                        vec![ContentBlock::Text {
                            text: "clean".to_string(),
                        }],
                        CancellationToken::new(),
                    )
                    .await
                    .unwrap()
            })
        };
        let request = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let AgentEvent::ApprovalRequested { request } = events.recv().await.unwrap() {
                    break request;
                }
            }
        })
        .await
        .expect("approval requested");
        assert_eq!(execs.load(Ordering::SeqCst), 0);
        assert!(
            agent
                .approval_broker
                .submit(&request.id, ApprovalDecision::AllowForSession)
        );
        turn.await.unwrap();
        assert_eq!(execs.load(Ordering::SeqCst), 1);
        assert!(
            !agent
                .approval_broker
                .is_allowed_for_session("sess-attended", &rm_call())
        );
    }

    struct FakeAskUserTool;

    #[async_trait::async_trait]
    impl crate::tool::Tool for FakeAskUserTool {
        fn definition(&self) -> crate::tool::ToolDefinition {
            crate::tool::ToolDefinition {
                name: "ask_user".to_string(),
                description: String::new(),
                input_schema: json!({"type": "object"}),
            }
        }
        fn risk(&self) -> crate::tool::ToolRisk {
            crate::tool::ToolRisk::ReadOnly
        }
        async fn execute(
            &self,
            call: &ToolCall,
            _ctx: &crate::tool::ToolContext,
        ) -> Result<crate::types::ToolResult> {
            Ok(crate::types::ToolResult::text(&call.id, "ask_user", "asked"))
        }
    }

    /// P-3: `ask_user` in an unattended run is refused up front (one central check, used by
    /// native turns and every bridged runtime) instead of hanging forever on a question no one
    /// can answer; attended runs still ask.
    #[tokio::test]
    async fn ask_user_is_refused_in_unattended_runs_and_allowed_when_attended() {
        let execs = Arc::new(AtomicUsize::new(0));
        let agent = always_ask_agent(&execs);
        let mut call = ToolCall {
            id: "c".to_string(),
            name: "ask_user".to_string(),
            arguments: json!({"prompt": "Which branch?"}),
            provider_meta: Default::default(),
        };
        let unattended = agent
            .authorize_external_tool_call(
                &always_ask_config("sess-unattended", true),
                &[],
                &mut call,
                &FakeAskUserTool,
                &PolicyDenials::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            unattended.as_deref(),
            Some(crate::question::UNATTENDED_QUESTION_REFUSAL)
        );
        assert!(agent.question_broker.pending_for_session("sess-unattended").is_none());

        let attended = agent
            .authorize_external_tool_call(
                &always_ask_config("sess-attended", false),
                &[],
                &mut call,
                &FakeAskUserTool,
                &PolicyDenials::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(attended, None);
    }

    /// P-4: deleting/archiving a session drops its "Allow for this session" grants and cached
    /// classifier allows, for that session only.
    #[test]
    fn forget_session_policy_state_clears_only_that_session() {
        let execs = Arc::new(AtomicUsize::new(0));
        let agent = always_ask_agent(&execs);
        agent.approval_broker.record_session_allowance("gone", &rm_call());
        agent.approval_broker.record_session_allowance("kept", &rm_call());
        agent.cache_allow("gone", &rm_call());
        agent.cache_allow("kept", &rm_call());

        agent.forget_session_policy_state("gone");

        assert!(!agent.approval_broker.is_allowed_for_session("gone", &rm_call()));
        assert!(!agent.is_cached_allow("gone", &rm_call()));
        assert!(agent.approval_broker.is_allowed_for_session("kept", &rm_call()));
        assert!(agent.is_cached_allow("kept", &rm_call()));
    }

    #[tokio::test]
    async fn circuit_breaker_escalates_after_three_consecutive_denials() {
        let tools = ToolRegistry::new();
        let execs = Arc::new(AtomicUsize::new(0));
        tools.register(Arc::new(DummyBashTool {
            executions: execs.clone(),
        }));

        let providers = ProviderRegistry::new();
        providers.register(Arc::new(ScriptedAgentProvider {
            id: "main".to_string(),
            step: AtomicUsize::new(0),
            commands: vec![
                "curl https://a.test/1".to_string(),
                "curl https://a.test/2".to_string(),
                "curl https://a.test/3".to_string(),
            ],
        }));
        providers.register(Arc::new(FixedClassifierProvider {
            id: "fast".to_string(),
            calls: Arc::new(AtomicUsize::new(0)),
            json_reply: r#"{"decision":"deny","risk":"high","reason":"Unrequested network call"}"#
                .to_string(),
        }));

        let host = ExtensionHost::new(tools, providers);
        let agent = Agent::new(host);

        let mut rx = agent.subscribe();
        let broker = agent.approval_broker.clone();
        let saw_circuit_breaker = Arc::new(AtomicUsize::new(0));
        let saw_cb_clone = saw_circuit_breaker.clone();
        tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                if let AgentEvent::ApprovalRequested { request } = ev {
                    if request.source == PolicyDecisionSource::CircuitBreaker {
                        saw_cb_clone.fetch_add(1, Ordering::SeqCst);
                    }
                    broker.submit(&request.id, ApprovalDecision::AllowOnce);
                }
            }
        });

        let cfg = AgentRunConfig {
            session_id: "sess-cb".to_string(),
            provider_id: "main".to_string(),
            model_id: "m1".to_string(),
            working_dir: std::env::temp_dir(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::Auto,
            unattended: false,
            classifier: ClassifierConfig {
                provider_id: Some("fast".to_string()),
                model_id: Some("fast-m".to_string()),
                timeout_secs: 5,
            },
            allowed_tools: None,
        };

        let mut history = Vec::new();
        let stop = agent
            .run_turn(
                &cfg,
                &mut history,
                vec![ContentBlock::Text {
                    text: "do stuff".to_string(),
                }],
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(saw_circuit_breaker.load(Ordering::SeqCst), 1);
        // Only the 3rd call (approved by user via circuit breaker) executed.
        assert_eq!(execs.load(Ordering::SeqCst), 1);
    }

    struct RecordingProvider {
        id: String,
        seen_requests: Arc<std::sync::Mutex<Vec<Vec<Message>>>>,
    }

    #[async_trait]
    impl ModelProvider for RecordingProvider {
        fn id(&self) -> &str {
            &self.id
        }
        fn name(&self) -> &str {
            "Recording"
        }
        fn models(&self) -> Vec<ModelInfo> {
            vec![]
        }
        async fn stream(
            &self,
            request: ModelRequest,
            _cancel: CancellationToken,
        ) -> Result<ModelEventStream> {
            self.seen_requests
                .lock()
                .expect("mutex poisoned")
                .push(request.messages);
            let events = vec![
                Ok(ModelStreamEvent::TextDelta("Got all three!".to_string())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ];
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn interrupted_tool_call_is_answered_before_the_next_request() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let providers = ProviderRegistry::new();
        providers.register(Arc::new(RecordingProvider {
            id: "rec".to_string(),
            seen_requests: seen.clone(),
        }));
        let agent = Agent::new(ExtensionHost::new(ToolRegistry::new(), providers));

        let call = |id: &str| {
            ContentBlock::ToolCall(ToolCall {
                id: id.to_string(),
                name: "bash".to_string(),
                arguments: serde_json::json!({}),
                provider_meta: BTreeMap::new(),
            })
        };
        // The turn died while running "t2": "t1" was answered, "t2" never was, and the
        // user wrote again afterwards.
        let mut history = vec![
            Message::new(Role::User, vec![ContentBlock::Text { text: "run tests".to_string() }]),
            Message::new(Role::Assistant, vec![call("t1"), call("t2")]),
            Message::new(
                Role::Tool,
                vec![ContentBlock::ToolResult(ToolResult {
                    tool_call_id: "t1".to_string(),
                    tool_name: "bash".to_string(),
                    content: vec![],
                    is_error: false,
                })],
            ),
            Message::new(Role::User, vec![ContentBlock::Text { text: "resume".to_string() }]),
        ];
        let cfg = AgentRunConfig {
            session_id: "sess-interrupted".to_string(),
            provider_id: "rec".to_string(),
            model_id: "m1".to_string(),
            working_dir: std::env::temp_dir(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::FullAuto,
            unattended: false,
            classifier: ClassifierConfig::default(),
            allowed_tools: None,
        };
        agent
            .run_turn(
                &cfg,
                &mut history,
                vec![ContentBlock::Text { text: "continue".to_string() }],
                CancellationToken::new(),
            )
            .await
            .expect("turn should succeed");

        let requests = seen.lock().expect("mutex poisoned");
        let sent = &requests[0];
        let roles: Vec<Role> = sent.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            vec![Role::User, Role::Assistant, Role::Tool, Role::Tool, Role::User, Role::User]
        );
        match &sent[3].content[0] {
            ContentBlock::ToolResult(r) => {
                assert_eq!(r.tool_call_id, "t2");
                assert!(r.is_error);
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
        // Repair is for the provider only; the stored history is untouched.
        assert_eq!(history.len(), 6);
    }

    #[tokio::test]
    async fn run_turn_with_messages_persists_separate_user_messages_in_single_turn() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let providers = ProviderRegistry::new();
        providers.register(Arc::new(RecordingProvider {
            id: "rec".to_string(),
            seen_requests: seen.clone(),
        }));

        let host = ExtensionHost::new(ToolRegistry::new(), providers);
        let agent = Agent::new(host);

        let mut rx = agent.subscribe();
        let added_ids = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let added_ids_clone = added_ids.clone();
        let event_task = tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                match ev {
                    AgentEvent::MessageAdded { message, .. } if message.role == Role::User => {
                        added_ids_clone
                            .lock()
                            .expect("mutex poisoned")
                            .push(message.id);
                    }
                    AgentEvent::TurnEnd { .. } => break,
                    _ => {}
                }
            }
        });

        let cfg = AgentRunConfig {
            session_id: "sess-multi".to_string(),
            provider_id: "rec".to_string(),
            model_id: "m1".to_string(),
            working_dir: std::env::temp_dir(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::Ask,
            unattended: false,
            classifier: ClassifierConfig::default(),
            allowed_tools: None,
        };

        let m1 = Message::user_text("[Scheduled wake-up: Daily Check (s1)]\nCheck status");
        let m2 = Message::user_text("Hey, also check the build");
        let m3 = Message::user_text("[Bot Inbox Digest: 1 new notification]\nCI failed");
        let expected_ids = vec![m1.id.clone(), m2.id.clone(), m3.id.clone()];

        let mut history = Vec::new();
        let stop = agent
            .run_turn_with_messages(
                &cfg,
                &mut history,
                vec![m1, m2, m3],
                CancellationToken::new(),
            )
            .await
            .unwrap();

        let _ = event_task.await;
        assert_eq!(stop, StopReason::EndTurn);

        // History contains 3 separate Role::User messages followed by 1 Role::Assistant message.
        assert_eq!(history.len(), 4);
        assert_eq!(history[0].role, Role::User);
        assert_eq!(history[1].role, Role::User);
        assert_eq!(history[2].role, Role::User);
        assert_eq!(history[3].role, Role::Assistant);
        assert_eq!(
            vec![
                history[0].id.clone(),
                history[1].id.clone(),
                history[2].id.clone(),
            ],
            expected_ids
        );

        // Separate MessageAdded events were emitted for each queued message.
        assert_eq!(*added_ids.lock().expect("mutex poisoned"), expected_ids);

        // Provider was invoked exactly once with all 3 user messages in that single turn.
        let requests = seen.lock().expect("mutex poisoned");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].len(), 3);
        assert_eq!(requests[0][0].plain_text(), "[Scheduled wake-up: Daily Check (s1)]\nCheck status");
        assert_eq!(requests[0][1].plain_text(), "Hey, also check the build");
        assert_eq!(requests[0][2].plain_text(), "[Bot Inbox Digest: 1 new notification]\nCI failed");
    }

    #[test]
    fn default_max_steps_is_one_million() {
        let agent = Agent::new(ExtensionHost::new(
            ToolRegistry::new(),
            ProviderRegistry::new(),
        ));
        assert_eq!(DEFAULT_MAX_STEPS, 1_000_000);
        assert_eq!(agent.max_steps, 1_000_000);
    }

    struct UsageStreamProvider {
        events: Vec<Result<ModelStreamEvent>>,
    }

    #[async_trait]
    impl ModelProvider for UsageStreamProvider {
        fn id(&self) -> &str {
            "usage-test"
        }
        fn name(&self) -> &str {
            "Usage Test"
        }
        fn models(&self) -> Vec<ModelInfo> {
            vec![]
        }
        async fn stream(
            &self,
            _request: ModelRequest,
            _cancel: CancellationToken,
        ) -> Result<ModelEventStream> {
            let items: Vec<Result<ModelStreamEvent>> = self
                .events
                .iter()
                .map(|r| match r {
                    Ok(ev) => Ok(ev.clone()),
                    Err(AgentError::Interrupted) => Err(AgentError::Interrupted),
                    Err(other) => Err(AgentError::Provider(other.to_string())),
                })
                .collect();
            Ok(Box::pin(stream::iter(items)))
        }
    }

    #[tokio::test]
    async fn streaming_usage_merges_partial_chunks_without_clobbering_input_tokens() {
        let providers = ProviderRegistry::new();
        providers.register(Arc::new(UsageStreamProvider {
            events: vec![
                Ok(ModelStreamEvent::Usage(Usage::default())),
                Ok(ModelStreamEvent::TextDelta("hello".to_string())),
                Ok(ModelStreamEvent::Usage(Usage {
                    input_tokens: 123_456,
                    output_tokens: 0,
                    cache_read_tokens: Some(100_000),
                    cache_write_tokens: None,
                })),
                // Later chunk omits input_tokens and reports only output_tokens
                Ok(ModelStreamEvent::Usage(Usage {
                    input_tokens: 0,
                    output_tokens: 321,
                    cache_read_tokens: None,
                    cache_write_tokens: None,
                })),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ],
        }));

        let agent = Agent::new(ExtensionHost::new(ToolRegistry::new(), providers));
        let mut history = Vec::new();
        let cfg = AgentRunConfig {
            session_id: "sess-usage-merge".to_string(),
            provider_id: "usage-test".to_string(),
            model_id: "test-model".to_string(),
            working_dir: std::env::temp_dir(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::Ask,
            unattended: false,
            classifier: ClassifierConfig::default(),
            allowed_tools: None,
        };

        let stop = agent
            .run_turn(
                &cfg,
                &mut history,
                vec![ContentBlock::Text {
                    text: "hi".to_string(),
                }],
                CancellationToken::new(),
            )
            .await
            .expect("turn should succeed");
        assert_eq!(stop, StopReason::EndTurn);
        let asst = history.last().expect("assistant message appended");
        assert_eq!(
            asst.usage,
            Some(Usage {
                input_tokens: 123_456,
                output_tokens: 321,
                cache_read_tokens: Some(100_000),
                cache_write_tokens: None,
            })
        );
    }

    #[tokio::test]
    async fn interrupted_turn_with_only_empty_usage_keeps_usage_none() {
        let providers = ProviderRegistry::new();
        providers.register(Arc::new(UsageStreamProvider {
            events: vec![
                Ok(ModelStreamEvent::Usage(Usage::default())),
                Ok(ModelStreamEvent::TextDelta("partial".to_string())),
                Err(AgentError::Interrupted),
            ],
        }));

        let agent = Agent::new(ExtensionHost::new(ToolRegistry::new(), providers));
        let mut history = Vec::new();
        let cfg = AgentRunConfig {
            session_id: "sess-usage-interrupt".to_string(),
            provider_id: "usage-test".to_string(),
            model_id: "test-model".to_string(),
            working_dir: std::env::temp_dir(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::Ask,
            unattended: false,
            classifier: ClassifierConfig::default(),
            allowed_tools: None,
        };

        let stop = agent
            .run_turn(
                &cfg,
                &mut history,
                vec![ContentBlock::Text {
                    text: "hi".to_string(),
                }],
                CancellationToken::new(),
            )
            .await
            .expect("interrupted turn returns StopReason::Interrupted");
        assert_eq!(stop, StopReason::Interrupted);
        let asst = history.last().expect("partial assistant message appended");
        assert_eq!(asst.usage, None);
    }

    struct EnqueueOnExecuteTool {
        pending: Arc<std::sync::Mutex<Vec<Message>>>,
        to_enqueue: Vec<Message>,
    }

    #[async_trait]
    impl Tool for EnqueueOnExecuteTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "enqueue_tool".to_string(),
                description: "Test tool that enqueues pending messages during execution".to_string(),
                input_schema: serde_json::json!({ "type": "object", "properties": {} }),
            }
        }
        fn risk(&self) -> ToolRisk {
            ToolRisk::ReadOnly
        }
        async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
            self.pending
                .lock()
                .expect("mutex poisoned")
                .extend(self.to_enqueue.clone());
            Ok(ToolResult::text(&call.id, &call.name, "tool output ok"))
        }
    }

    struct ScriptedRecordingProvider {
        id: String,
        seen_requests: Arc<std::sync::Mutex<Vec<Vec<Message>>>>,
        steps: Arc<std::sync::Mutex<Vec<Vec<ModelStreamEvent>>>>,
        on_step: Option<Arc<dyn Fn(usize) + Send + Sync>>,
    }

    #[async_trait]
    impl ModelProvider for ScriptedRecordingProvider {
        fn id(&self) -> &str {
            &self.id
        }
        fn name(&self) -> &str {
            "Scripted Recording"
        }
        fn models(&self) -> Vec<ModelInfo> {
            vec![]
        }
        async fn stream(
            &self,
            request: ModelRequest,
            _cancel: CancellationToken,
        ) -> Result<ModelEventStream> {
            let step_idx = {
                let mut seen = self.seen_requests.lock().expect("mutex poisoned");
                let idx = seen.len();
                seen.push(request.messages);
                idx
            };
            if let Some(cb) = &self.on_step {
                cb(step_idx);
            }
            let events = {
                let mut steps = self.steps.lock().expect("mutex poisoned");
                if steps.is_empty() {
                    vec![
                        ModelStreamEvent::TextDelta("fallback".to_string()),
                        ModelStreamEvent::Done {
                            stop_reason: StopReason::EndTurn,
                        },
                    ]
                } else {
                    steps.remove(0)
                }
            };
            Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
        }
    }

    #[tokio::test]
    async fn mid_loop_pending_message_enqueued_during_tool_execution_is_injected_before_next_step() {
        let pending_queue: Arc<std::sync::Mutex<Vec<Message>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let steering_msg = Message::user_text("Actually, check Cargo.toml instead!");
        let steering_id = steering_msg.id.clone();
        let blank_msg = Message::user_text("   \n\t ");

        let tools = ToolRegistry::new();
        tools.register(Arc::new(EnqueueOnExecuteTool {
            pending: pending_queue.clone(),
            to_enqueue: vec![blank_msg, steering_msg],
        }));

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let providers = ProviderRegistry::new();
        providers.register(Arc::new(ScriptedRecordingProvider {
            id: "scripted".to_string(),
            seen_requests: seen.clone(),
            steps: Arc::new(std::sync::Mutex::new(vec![
                vec![
                    ModelStreamEvent::ToolCallStart {
                        id: "call_1".to_string(),
                        name: "enqueue_tool".to_string(),
                    },
                    ModelStreamEvent::ToolCallArgsDelta {
                        id: "call_1".to_string(),
                        delta: "{}".to_string(),
                    },
                    ModelStreamEvent::ToolCallEnd {
                        id: "call_1".to_string(),
                    },
                    ModelStreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                    },
                ],
                vec![
                    ModelStreamEvent::TextDelta("Pivoting to Cargo.toml!".to_string()),
                    ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    },
                ],
            ])),
            on_step: None,
        }));

        let agent = Agent::new(ExtensionHost::new(tools, providers));
        let drain_queue = pending_queue.clone();
        agent.set_pending_messages_drainer(Arc::new(move |sid| {
            if sid == "sess-mid-loop-tool" {
                std::mem::take(&mut *drain_queue.lock().expect("mutex poisoned"))
            } else {
                Vec::new()
            }
        }));

        let mut rx = agent.subscribe();
        let user_added_ids = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let turn_ends = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ids_clone = user_added_ids.clone();
        let ends_clone = turn_ends.clone();
        let event_task = tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                match ev {
                    AgentEvent::MessageAdded { message, .. } if message.role == Role::User => {
                        ids_clone
                            .lock()
                            .expect("mutex poisoned")
                            .push(message.id);
                    }
                    AgentEvent::TurnEnd { .. } => {
                        ends_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        break;
                    }
                    _ => {}
                }
            }
        });

        let cfg = AgentRunConfig {
            session_id: "sess-mid-loop-tool".to_string(),
            provider_id: "scripted".to_string(),
            model_id: "m1".to_string(),
            working_dir: std::env::temp_dir(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::FullAuto,
            unattended: false,
            classifier: ClassifierConfig::default(),
            allowed_tools: None,
        };

        let mut history = Vec::new();
        let stop = agent
            .run_turn(
                &cfg,
                &mut history,
                vec![ContentBlock::Text {
                    text: "Run enqueue_tool".to_string(),
                }],
                CancellationToken::new(),
            )
            .await
            .expect("turn should succeed");

        let _ = event_task.await;
        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(turn_ends.load(std::sync::atomic::Ordering::SeqCst), 1);

        // History: [User("Run enqueue_tool"), Assistant(ToolCall), Tool(Result), User(steering), Assistant(final)]
        assert_eq!(history.len(), 5);
        assert_eq!(history[0].role, Role::User);
        assert_eq!(history[1].role, Role::Assistant);
        assert_eq!(history[2].role, Role::Tool);
        assert_eq!(history[3].role, Role::User);
        assert_eq!(history[3].id, steering_id);
        assert_eq!(history[3].plain_text(), "Actually, check Cargo.toml instead!");
        assert_eq!(history[4].role, Role::Assistant);
        assert_eq!(history[4].plain_text(), "Pivoting to Cargo.toml!");

        // Both initial user message and drained steering message emitted MessageAdded; blank message skipped.
        let added = user_added_ids.lock().expect("mutex poisoned");
        assert_eq!(added.len(), 2);
        assert_eq!(added[1], steering_id);

        // Step 2's LLM request immediately saw the tool result AND the steering message in the same turn.
        let requests = seen.lock().expect("mutex poisoned");
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].len(), 1);
        assert_eq!(requests[1].len(), 4);
        assert_eq!(requests[1][2].role, Role::Tool);
        assert_eq!(requests[1][3].role, Role::User);
        assert_eq!(
            requests[1][3].plain_text(),
            "Actually, check Cargo.toml instead!"
        );
    }

    #[tokio::test]
    async fn pending_message_arriving_during_final_response_continues_loop_before_turn_end() {
        let pending_queue: Arc<std::sync::Mutex<Vec<Message>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let late_msg = Message::user_text("Wait, one more thing!");
        let late_id = late_msg.id.clone();

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let queue_for_step = pending_queue.clone();
        let late_clone = late_msg.clone();
        let providers = ProviderRegistry::new();
        providers.register(Arc::new(ScriptedRecordingProvider {
            id: "scripted".to_string(),
            seen_requests: seen.clone(),
            steps: Arc::new(std::sync::Mutex::new(vec![
                vec![
                    ModelStreamEvent::TextDelta("First answer.".to_string()),
                    ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    },
                ],
                vec![
                    ModelStreamEvent::TextDelta("Second answer addressing follow-up.".to_string()),
                    ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    },
                ],
            ])),
            on_step: Some(Arc::new(move |step_idx| {
                if step_idx == 0 {
                    queue_for_step
                        .lock()
                        .expect("mutex poisoned")
                        .push(late_clone.clone());
                }
            })),
        }));

        let agent = Agent::new(ExtensionHost::new(ToolRegistry::new(), providers));
        let drain_queue = pending_queue.clone();
        agent.set_pending_messages_drainer(Arc::new(move |sid| {
            if sid == "sess-mid-loop-final" {
                std::mem::take(&mut *drain_queue.lock().expect("mutex poisoned"))
            } else {
                Vec::new()
            }
        }));

        let mut rx = agent.subscribe();
        let user_added_ids = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let turn_ends = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ids_clone = user_added_ids.clone();
        let ends_clone = turn_ends.clone();
        let event_task = tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                match ev {
                    AgentEvent::MessageAdded { message, .. } if message.role == Role::User => {
                        ids_clone
                            .lock()
                            .expect("mutex poisoned")
                            .push(message.id);
                    }
                    AgentEvent::TurnEnd { .. } => {
                        ends_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        break;
                    }
                    _ => {}
                }
            }
        });

        let cfg = AgentRunConfig {
            session_id: "sess-mid-loop-final".to_string(),
            provider_id: "scripted".to_string(),
            model_id: "m1".to_string(),
            working_dir: std::env::temp_dir(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::FullAuto,
            unattended: false,
            classifier: ClassifierConfig::default(),
            allowed_tools: None,
        };

        let mut history = Vec::new();
        let stop = agent
            .run_turn(
                &cfg,
                &mut history,
                vec![ContentBlock::Text {
                    text: "Hello".to_string(),
                }],
                CancellationToken::new(),
            )
            .await
            .expect("turn should succeed");

        let _ = event_task.await;
        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(turn_ends.load(std::sync::atomic::Ordering::SeqCst), 1);

        // History: [User("Hello"), Assistant("First answer."), User("Wait, one more thing!"), Assistant("Second answer...")]
        assert_eq!(history.len(), 4);
        assert_eq!(history[0].role, Role::User);
        assert_eq!(history[1].role, Role::Assistant);
        assert_eq!(history[1].plain_text(), "First answer.");
        assert_eq!(history[2].role, Role::User);
        assert_eq!(history[2].id, late_id);
        assert_eq!(history[2].plain_text(), "Wait, one more thing!");
        assert_eq!(history[3].role, Role::Assistant);
        assert_eq!(
            history[3].plain_text(),
            "Second answer addressing follow-up."
        );

        let added = user_added_ids.lock().expect("mutex poisoned");
        assert_eq!(added.len(), 2);
        assert_eq!(added[1], late_id);

        let requests = seen.lock().expect("mutex poisoned");
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].len(), 3);
        assert_eq!(requests[1][2].plain_text(), "Wait, one more thing!");
    }

    struct HardStopFlagTool {
        hard_stop: bool,
    }

    #[async_trait]
    impl Tool for HardStopFlagTool {
        fn confirmation_required(&self, _call: &ToolCall) -> Option<String> {
            Some("requires confirmation".to_string())
        }

        fn is_hard_stop_confirmation(&self, _call: &ToolCall) -> bool {
            self.hard_stop
        }

        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "gated_tool".to_string(),
                description: "test gated tool".to_string(),
                input_schema: json!({"type": "object"}),
            }
        }

        async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
            Ok(ToolResult::text(&call.id, &call.name, "ok"))
        }
    }

    #[tokio::test]
    async fn confirmation_bypass_enforces_hard_stop_subagent_and_plan_mode() {
        let agent = Agent::new(ExtensionHost::new(
            ToolRegistry::new(),
            ProviderRegistry::new(),
        ));
        agent.set_confirmation_bypass_resolver(Arc::new(|_sid, _call, _reason, _unattended| {
            Some(ConfirmationBypassDecision {
                reason: "bypassed".to_string(),
            })
        }));

        let call = ToolCall {
            id: "c1".to_string(),
            name: "gated_tool".to_string(),
            arguments: json!({}),
            provider_meta: Default::default(),
        };
        let cfg = |mode: PermissionMode, unattended: bool| AgentRunConfig {
            session_id: "root".to_string(),
            provider_id: "p".to_string(),
            model_id: "m".to_string(),
            working_dir: std::env::temp_dir(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: mode,
            unattended,
            classifier: ClassifierConfig::default(),
            allowed_tools: None,
        };
        let non_hard_stop = HardStopFlagTool { hard_stop: false };
        let hard_stop = HardStopFlagTool { hard_stop: true };
        let denials = PolicyDenials::default();

        // Non-hard-stop, non-subagent, non-Plan -> bypassed (even when unattended).
        let allowed = agent
            .evaluate_tool_policy(
                &cfg(PermissionMode::Ask, true),
                &[],
                &call,
                &non_hard_stop,
                false,
                &denials,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(allowed.is_none());

        // Subagent -> NEVER bypassed even when resolver approves.
        let subagent_blocked = agent
            .evaluate_tool_policy(
                &cfg(PermissionMode::FullAuto, false),
                &[],
                &call,
                &non_hard_stop,
                true,
                &denials,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(subagent_blocked.is_some());

        // Hard-stop -> NEVER bypassed even when resolver approves.
        let hard_stop_blocked = agent
            .evaluate_tool_policy(
                &cfg(PermissionMode::FullAuto, true),
                &[],
                &call,
                &hard_stop,
                false,
                &denials,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(hard_stop_blocked.is_some());

        // Plan mode -> NEVER bypassed even when resolver approves.
        let plan_blocked = agent
            .evaluate_tool_policy(
                &cfg(PermissionMode::Plan, true),
                &[],
                &call,
                &non_hard_stop,
                false,
                &denials,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(plan_blocked.is_some());
    }
}

/// A turn killed mid-tool (crash, restart, cancel) leaves a tool call with no result, and
/// providers reject every later request. Answer such calls with an error result, placed
/// right after the call's other results, so the session can continue.
pub fn answer_unanswered_tool_calls(history: &[Message]) -> Vec<Message> {
    let mut out = Vec::with_capacity(history.len());
    let mut i = 0;
    while i < history.len() {
        let msg = &history[i];
        out.push(msg.clone());
        i += 1;
        if msg.role != Role::Assistant {
            continue;
        }
        let calls: Vec<&ToolCall> = msg
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolCall(c) => Some(c),
                _ => None,
            })
            .collect();
        if calls.is_empty() {
            continue;
        }
        let mut answered = HashSet::new();
        while i < history.len() && history[i].role == Role::Tool {
            for b in &history[i].content {
                if let ContentBlock::ToolResult(r) = b {
                    answered.insert(r.tool_call_id.clone());
                }
            }
            out.push(history[i].clone());
            i += 1;
        }
        for call in calls.into_iter().filter(|c| !answered.contains(&c.id)) {
            out.push(Message::new(
                Role::Tool,
                vec![ContentBlock::ToolResult(ToolResult {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    content: vec![ContentBlock::Text {
                        text: "Interrupted: Horsie stopped before this tool call finished; its outcome is unknown.".to_string(),
                    }],
                    is_error: true,
                })],
            ));
        }
    }
    out
}
