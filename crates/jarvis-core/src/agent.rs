use crate::error::{AgentError, Result};
use crate::event::AgentEvent;
use crate::extension::{ExtensionHost, HookAction};
use crate::provider::{ModelRequest, ModelStreamEvent};
use crate::question::QuestionBroker;
use crate::tool::ToolContext;
use crate::types::{
    ContentBlock, Message, Role, SessionId, StopReason, ThinkingLevel, ToolCall, ToolResult, Usage,
};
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
}

pub struct Agent {
    pub extensions: Arc<ExtensionHost>,
    pub question_broker: Arc<QuestionBroker>,
    events: broadcast::Sender<AgentEvent>,
    max_steps: usize,
}

impl Agent {
    pub fn new(extensions: Arc<ExtensionHost>) -> Arc<Self> {
        let (events, _) = broadcast::channel(2048);
        Arc::new(Self {
            extensions,
            question_broker: QuestionBroker::new(),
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

        for _step in 0..self.max_steps {
            if cancel.is_cancelled() {
                return self.handle_interrupt(&config.session_id).await;
            }

            let mut request = ModelRequest {
                model: config.model_id.clone(),
                system_prompt: Some(system_prompt.clone()),
                messages: history.clone(),
                tools: self.extensions.tools.definitions(),
                max_tokens: config.max_tokens.or(Some(4096)),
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

            if !blocks.is_empty() {
                let mut msg = Message::assistant(blocks);
                msg.usage = usage;
                msg.stop_reason = Some(stop_reason.clone());
                self.append_message(&config.session_id, history, msg).await?;
            }

            if interrupted {
                return self.handle_interrupt(&config.session_id).await;
            }

            if parsed_calls.is_empty() {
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

                let mut result = if let Some(reason) = blocked_reason {
                    ToolResult::error(&call.id, &call.name, format!("Blocked by hook: {reason}"))
                } else {
                    match self.extensions.tools.get(&call.name) {
                        Ok(tool) => {
                            let tool_ctx = ToolContext {
                                session_id: config.session_id.clone(),
                                working_dir: config.working_dir.clone(),
                                cancel: cancel.clone(),
                                question_broker: self.question_broker.clone(),
                                events: self.events.clone(),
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

        self.emit(AgentEvent::TurnEnd {
            session_id: config.session_id.clone(),
            stop_reason: StopReason::MaxTokens,
        })
        .await;
        Ok(StopReason::MaxTokens)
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
}
