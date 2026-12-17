use crate::error::{AgentError, Result};
use crate::event::AgentEvent;
use crate::extension::{ExtensionHost, HookAction};
use crate::provider::{ModelRequest, ModelStreamEvent};
use crate::question::QuestionBroker;
use crate::subagent::{
    DEFAULT_SUBAGENT_MAX_STEPS, DEFAULT_SUBAGENT_SYSTEM_PROMPT, SUBAGENT_TOOL_NAME,
    SubagentExecutor, SubagentOutcome, SubagentRequest, SubagentTracker,
};
use crate::tool::ToolContext;
use crate::types::{
    ContentBlock, Message, Role, SessionId, SessionMeta, StopReason, ThinkingLevel, ToolCall,
    ToolResult, Usage, new_id,
};
use async_trait::async_trait;
use chrono::Utc;
use futures::StreamExt;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are Jarvis, a concise and capable desktop coding assistant. \
Use the available tools to inspect files, run commands, edit code, and ask clarifying questions when needed. \
For multi-step tasks, briefly narrate what you're about to do and share concise progress updates between major steps so the user can follow along. \
Be direct, accurate, and show file paths clearly when working with files.";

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
}

#[derive(Clone)]
pub struct Agent {
    pub extensions: Arc<ExtensionHost>,
    pub question_broker: Arc<QuestionBroker>,
    pub subagents: Arc<SubagentTracker>,
    events: broadcast::Sender<AgentEvent>,
    max_steps: usize,
}

impl Agent {
    pub fn new(extensions: Arc<ExtensionHost>) -> Arc<Self> {
        let (events, _) = broadcast::channel(2048);
        Arc::new(Self {
            extensions,
            question_broker: QuestionBroker::new(),
            subagents: SubagentTracker::new(),
            events,
            max_steps: 100,
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.events.subscribe()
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
        self.run_turn_internal(config, history, user_content, cancel, false, None)
            .await
    }

    async fn run_turn_internal(
        &self,
        config: &AgentRunConfig,
        history: &mut Vec<Message>,
        user_content: Vec<ContentBlock>,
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

        let user_msg = Message::new(Role::User, user_content);
        self.append_message(&config.session_id, history, user_msg)
            .await?;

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
        let system_prompt = config
            .system_prompt
            .clone()
            .unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.to_string());
        let max_steps = max_steps_override.unwrap_or(self.max_steps);

        for _step in 0..max_steps {
            if cancel.is_cancelled() {
                return self.handle_interrupt(&config.session_id).await;
            }

            let mut tools = self.extensions.tools.definitions();
            if is_subagent {
                tools.retain(|t| t.name != SUBAGENT_TOOL_NAME && t.name != "ask_user");
            } else if config.max_subagents == 0 {
                tools.retain(|t| t.name != SUBAGENT_TOOL_NAME);
            }

            let mut request = ModelRequest {
                model: config.model_id.clone(),
                system_prompt: Some(system_prompt.clone()),
                messages: history.clone(),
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
                                    usage = Some(u);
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

                let mut blocked_reason = None;
                for hook in self.extensions.hooks() {
                    if let HookAction::Block(reason) =
                        hook.before_tool_call(&config.session_id, &mut call).await?
                    {
                        blocked_reason = Some(reason);
                        break;
                    }
                }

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
                } else if let Some(reason) = blocked_reason {
                    ToolResult::error(&call.id, &call.name, format!("Blocked by hook: {reason}"))
                } else {
                    match self.extensions.tools.get(&call.name) {
                        Ok(tool) => {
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
                            match tool.execute(&call, &tool_ctx).await {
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
        }

        let max_steps_reason = StopReason::Other(format!("max_steps_reached ({max_steps})"));
        self.emit(AgentEvent::TurnEnd {
            session_id: config.session_id.clone(),
            stop_reason: max_steps_reason.clone(),
        })
        .await;
        Ok(max_steps_reason)
    }

    async fn handle_interrupt(&self, session_id: &str) -> Result<StopReason> {
        self.question_broker.cancel_session(session_id);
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

    /// Runs a subagent as a full session (persisted via hooks, streaming normal `AgentEvent`s
    /// under its own `subagent_id`), while enforcing the parent session's `max_subagents` cap
    /// and excluding `subagent` and `ask_user` tools.
    pub async fn run_subagent(
        &self,
        parent_config: &AgentRunConfig,
        tool_call_id: &str,
        req: SubagentRequest,
        cancel: CancellationToken,
    ) -> Result<SubagentOutcome> {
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
            .unwrap_or_else(|| parent_config.model_id.clone());
        let working_dir = req
            .working_dir
            .unwrap_or_else(|| parent_config.working_dir.clone());
        let system_prompt = req
            .system_prompt
            .unwrap_or_else(|| DEFAULT_SUBAGENT_SYSTEM_PROMPT.to_string());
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
            space_id: "default".to_string(),
            project_id: None,
            parent_session_id: Some(parent_config.session_id.clone()),
            parent_tool_call_id: Some(tool_call_id.to_string()),
            title,
            created_at: now,
            updated_at: now,
            provider_id: provider_id.clone(),
            model_id: model_id.clone(),
            working_dir: working_dir.clone(),
            jsonl_path: PathBuf::new(),
            message_count: 0,
            archived_at: None,
        };

        for hook in self.extensions.hooks() {
            hook.on_session_created(&meta).await?;
        }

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
            working_dir,
            system_prompt: Some(system_prompt),
            max_tokens: parent_config.max_tokens,
            temperature: parent_config.temperature,
            thinking_level: parent_config.thinking_level,
            max_subagents: 0,
        };

        let mut history = Vec::new();
        let result = self
            .run_turn_internal(
                &sub_config,
                &mut history,
                vec![ContentBlock::Text { text: req.task }],
                cancel,
                true,
                Some(max_steps),
            )
            .await;

        match result {
            Ok(stop_reason) => {
                self.emit(AgentEvent::SubagentFinished {
                    session_id: parent_config.session_id.clone(),
                    subagent_id: subagent_id.clone(),
                    tool_call_id: tool_call_id.to_string(),
                    stop_reason: stop_reason.clone(),
                    used,
                    limit,
                })
                .await;

                if stop_reason == StopReason::Interrupted {
                    return Err(AgentError::Interrupted);
                }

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

                Ok(SubagentOutcome {
                    subagent_id,
                    summary,
                    stop_reason,
                    steps,
                    session_subagents_used: used,
                    session_subagents_limit: limit,
                })
            }
            Err(err) => {
                let sr = if matches!(err, AgentError::Interrupted) {
                    StopReason::Interrupted
                } else {
                    StopReason::Error
                };
                self.emit(AgentEvent::SubagentFinished {
                    session_id: parent_config.session_id.clone(),
                    subagent_id,
                    tool_call_id: tool_call_id.to_string(),
                    stop_reason: sr,
                    used,
                    limit,
                })
                .await;
                Err(err)
            }
        }
    }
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

    fn session_usage(&self) -> (usize, usize) {
        (
            self.agent.subagents.count(&self.parent_config.session_id),
            self.parent_config.max_subagents,
        )
    }
}
