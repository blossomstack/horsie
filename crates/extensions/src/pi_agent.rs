use crate::claude_code::ExternalAgentConfigResolver;
use crate::cli_probe::{
    CLI_PROBE_TIMEOUT, enriched_cli_path_for, parse_pi_list_models, parse_pi_version,
    resolve_cli_binary, run_cli_capture, version_check_failed_message,
};
use crate::mcp_bridge::{BridgePolicy, LocalMcpBridge, prepare_bridge_context};
use crate::session_store::SessionStore;
use crate::warm_pool::{ActiveTurnGuard, ActiveTurns};
use async_trait::async_trait;
use chrono::Utc;
use horsie_core::{
    Agent, AgentError, AgentEvent, AgentRunConfig, AgentRuntime, ApprovalBroker, ApprovalDecision,
    ApprovalRequest, ContentBlock, ExtensionHost, ExternalAgentConfig, Message,
    PendingMessagesDrainer, PermissionMode, PolicyDecisionSource, QuestionAnswer, QuestionBroker,
    QuestionOption, QuestionRequest, RUNTIME_PI, Result, Role, RuntimeCapabilities, RuntimeInfo,
    RuntimeProbeInfo, StopReason, ThinkingLevel, ToolCall, ToolContext, ToolResult,
    UNATTENDED_QUESTION_REFUSAL, Usage, new_id,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// How long a turn waits for Pi to list the bridged `mcp__ti__*` tools before sending the prompt.
///
/// Pi connects MCP servers at startup but its first prompt waits for them only 10 s, then runs
/// without their tools for the whole turn. Under load (many CLIs starting at once, a busy host)
/// the handshake can take longer, so the prompt is held until the bridge served `tools/list`.
const PI_MCP_READY_TIMEOUT: Duration = Duration::from_secs(60);

/// External [`AgentRuntime`] backed by the locally installed `pi` CLI (`--mode rpc`).
pub struct PiAgentRuntime {
    store: Arc<SessionStore>,
    // Bridged ti tools are authorized through the native agent's decision path.
    agent: Arc<Agent>,
    extensions: Arc<ExtensionHost>,
    question_broker: Arc<QuestionBroker>,
    approval_broker: Arc<ApprovalBroker>,
    config_resolver: ExternalAgentConfigResolver,
    pending_messages_drainer: RwLock<Option<PendingMessagesDrainer>>,
    steer_notifiers: Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
    events: broadcast::Sender<AgentEvent>,
    active_cancels: ActiveTurns,
    mcp_ready_timeout_ms: AtomicU64,
}

struct SteerNotifyGuard<'a> {
    map: &'a Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
    session_id: String,
    notify: Arc<tokio::sync::Notify>,
}

impl Drop for SteerNotifyGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.map.lock()
            && let Some(existing) = guard.get(&self.session_id)
            && Arc::ptr_eq(existing, &self.notify)
        {
            guard.remove(&self.session_id);
        }
    }
}

impl PiAgentRuntime {
    pub fn new(
        store: Arc<SessionStore>,
        agent: Arc<Agent>,
        config_resolver: ExternalAgentConfigResolver,
    ) -> Arc<Self> {
        let (events, _) = broadcast::channel(2048);
        Arc::new(Self {
            store,
            extensions: agent.extensions.clone(),
            question_broker: agent.question_broker.clone(),
            approval_broker: agent.approval_broker.clone(),
            agent,
            config_resolver,
            pending_messages_drainer: RwLock::new(None),
            steer_notifiers: Mutex::new(HashMap::new()),
            events,
            active_cancels: ActiveTurns::new(),
            mcp_ready_timeout_ms: AtomicU64::new(PI_MCP_READY_TIMEOUT.as_millis() as u64),
        })
    }

    /// Overrides how long a turn waits for Pi to list the bridged tools (default 60 s).
    pub fn set_mcp_ready_timeout(&self, timeout: Duration) {
        self.mcp_ready_timeout_ms
            .store(timeout.as_millis() as u64, Ordering::Relaxed);
    }

    pub fn set_pending_messages_drainer(&self, drainer: PendingMessagesDrainer) {
        let mut guard = self
            .pending_messages_drainer
            .write()
            .expect("pending messages drainer lock poisoned");
        *guard = Some(drainer);
    }

    fn drain_pending_messages(&self, session_id: &str) -> Vec<Message> {
        let drainer = self
            .pending_messages_drainer
            .read()
            .expect("pending messages drainer lock poisoned")
            .clone();
        match drainer {
            Some(f) => f(session_id),
            None => Vec::new(),
        }
    }

    /// Wakes an active `pi` turn so it immediately drains pending messages and writes an RPC
    /// `steer` command to Pi's stdin while streaming or executing a tool (before
    /// `tool_execution_end`).
    pub fn notify_steer(&self, session_id: &str) {
        if let Ok(guard) = self.steer_notifiers.lock()
            && let Some(notify) = guard.get(session_id)
        {
            notify.notify_one();
        }
    }

    fn is_waiting_for_input(&self, session_id: &str) -> bool {
        self.question_broker
            .pending_for_session(session_id)
            .is_some()
            || self
                .approval_broker
                .pending_for_session(session_id)
                .is_some()
    }

    async fn drain_and_steer(
        &self,
        session_id: &str,
        history: &mut Vec<Message>,
        stdin: &mut ChildStdin,
        command_seq: &mut u64,
        pending_steer_prompts: &mut HashSet<String>,
    ) -> bool {
        if self.is_waiting_for_input(session_id) {
            return false;
        }
        let steered = self.drain_pending_messages(session_id);
        if steered.is_empty() {
            return false;
        }
        for m in &steered {
            self.append_and_persist_message(session_id, history, m.clone())
                .await;
        }
        *command_seq += 1;
        let cmd_id = format!("ti-steer-{}", *command_seq);
        let steer_cmd = encode_rpc_steer_command(&cmd_id, &steered);
        match write_jsonl_line(stdin, &steer_cmd).await {
            Ok(()) => {
                pending_steer_prompts.insert(cmd_id);
            }
            Err(err) => {
                tracing::warn!(
                    session_id = %session_id,
                    error = %err,
                    "failed to write rpc steer prompt command to pi stdin"
                );
            }
        }
        true
    }

    async fn emit(&self, event: AgentEvent) {
        let _ = self.events.send(event.clone());
        for hook in self.extensions.hooks() {
            let _ = hook.on_event(&event).await;
        }
    }

    async fn append_and_persist_message(
        &self,
        session_id: &str,
        history: &mut Vec<Message>,
        msg: Message,
    ) {
        history.push(msg.clone());
        for hook in self.extensions.hooks() {
            let _ = hook.on_message_appended(session_id, &msg).await;
        }
        self.emit(AgentEvent::MessageAdded {
            session_id: session_id.to_string(),
            message: msg,
        })
        .await;
    }

    fn resolve_model(
        &self,
        config: &AgentRunConfig,
        ext_cfg: &ExternalAgentConfig,
    ) -> Option<String> {
        let from_run = config.model_id.trim();
        if !from_run.is_empty() && from_run != "default" && from_run != RUNTIME_PI {
            return Some(from_run.to_string());
        }
        if let Ok(Some(meta)) = self.store.get_session(&config.session_id)
            && let horsie_core::AgentTarget::Pi { model: Some(m) } = meta.target
        {
            let trimmed = m.trim();
            if !trimmed.is_empty() && trimmed != "default" {
                return Some(trimmed.to_string());
            }
        }
        ext_cfg
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    async fn handle_extension_ui_request(
        &self,
        session_id: &str,
        event: &Value,
        unattended: bool,
        cancel: CancellationToken,
    ) -> Result<Option<Value>> {
        let Some(req_id) = event.get("id").and_then(Value::as_str) else {
            return Ok(None);
        };
        let method = event.get("method").and_then(Value::as_str).unwrap_or("");

        // Nobody can answer in an unattended run: cancel the dialog instead of waiting forever.
        if unattended && matches!(method, "select" | "input" | "editor") {
            tracing::info!(session_id = %session_id, method, "{UNATTENDED_QUESTION_REFUSAL}");
            return Ok(Some(json!({
                "type": "extension_ui_response",
                "id": req_id,
                "cancelled": true
            })));
        }

        match method {
            "select" => {
                let title = event
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Pi Agent is asking you to choose an option:")
                    .to_string();
                let raw_options: Vec<String> = event
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let options: Vec<QuestionOption> = raw_options
                    .iter()
                    .enumerate()
                    .map(|(i, label)| QuestionOption {
                        id: format!("opt_{i}"),
                        label: label.clone(),
                        description: None,
                    })
                    .collect();

                let q_req = QuestionRequest {
                    id: new_id(),
                    session_id: session_id.to_string(),
                    tool_call_id: new_id(),
                    prompt: title,
                    options: options.clone(),
                    allow_multiple: false,
                    allow_freeform: raw_options.is_empty(),
                };
                let ans = self
                    .question_broker
                    .ask(q_req, &self.events, cancel)
                    .await?;
                if ans.declined {
                    return Ok(Some(json!({
                        "type": "extension_ui_response",
                        "id": req_id,
                        "cancelled": true
                    })));
                }
                let value = format_question_answer(&ans, &options);
                Ok(Some(json!({
                    "type": "extension_ui_response",
                    "id": req_id,
                    "value": value
                })))
            }
            "input" | "editor" => {
                let title = event
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Pi Agent is asking for your input:")
                    .to_string();
                let hint = event
                    .get("placeholder")
                    .or_else(|| event.get("prefill"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty());
                let prompt = match hint {
                    Some(h) => format!("{title}\n\n{h}"),
                    None => title,
                };
                let q_req = QuestionRequest {
                    id: new_id(),
                    session_id: session_id.to_string(),
                    tool_call_id: new_id(),
                    prompt,
                    options: Vec::new(),
                    allow_multiple: false,
                    allow_freeform: true,
                };
                let ans = self
                    .question_broker
                    .ask(q_req, &self.events, cancel)
                    .await?;
                if ans.declined {
                    return Ok(Some(json!({
                        "type": "extension_ui_response",
                        "id": req_id,
                        "cancelled": true
                    })));
                }
                let value = format_question_answer(&ans, &[]);
                Ok(Some(json!({
                    "type": "extension_ui_response",
                    "id": req_id,
                    "value": value
                })))
            }
            "confirm" => {
                if unattended {
                    return Ok(Some(json!({
                        "type": "extension_ui_response",
                        "id": req_id,
                        "confirmed": false
                    })));
                }
                let title = event
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Pi Agent confirmation");
                let message = event
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let reason = if message.trim().is_empty() {
                    title.to_string()
                } else {
                    format!("{title}: {message}")
                };
                let arguments = json!({
                    "title": title,
                    "message": message,
                });
                // "Allow for this session" given earlier for this exact confirmation.
                if self
                    .approval_broker
                    .is_exactly_allowed_for_session(session_id, "pi_confirm", &arguments)
                {
                    return Ok(Some(json!({
                        "type": "extension_ui_response",
                        "id": req_id,
                        "confirmed": true
                    })));
                }
                let req = ApprovalRequest {
                    id: new_id(),
                    session_id: session_id.to_string(),
                    tool_call_id: new_id(),
                    tool_name: "pi_confirm".to_string(),
                    reason,
                    arguments: arguments.clone(),
                    source: PolicyDecisionSource::Rule,
                };
                let decision = self
                    .approval_broker
                    .request(req, &self.events, cancel)
                    .await?;
                if decision == ApprovalDecision::AllowForSession {
                    self.approval_broker.record_exact_session_allowance(
                        session_id,
                        "pi_confirm",
                        &arguments,
                    );
                }
                let confirmed = matches!(
                    decision,
                    ApprovalDecision::AllowOnce | ApprovalDecision::AllowForSession
                );
                Ok(Some(json!({
                    "type": "extension_ui_response",
                    "id": req_id,
                    "confirmed": confirmed
                })))
            }
            // Fire-and-forget notifications / status updates expect no response.
            // Pi reports MCP trouble here: a failed server as "warning", one still connecting
            // when the prompt started as "info". Both mean bridged tools may be missing.
            "notify" => {
                if let Some(msg) = event.get("message").and_then(Value::as_str) {
                    match event.get("notifyType").and_then(Value::as_str) {
                        Some("error") => {
                            tracing::warn!(session_id = %session_id, message = %msg, "pi extension notify error")
                        }
                        Some("warning") => {
                            tracing::warn!(session_id = %session_id, message = %msg, "pi extension notify warning")
                        }
                        _ => {
                            tracing::info!(session_id = %session_id, message = %msg, "pi extension notify")
                        }
                    }
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }
}

/// RAII owner of one Pi turn.
///
/// Registers the turn's cancel token (generation-checked, see [`ActiveTurns`]) and, unless
/// [`Self::end`] was called because the turn emitted its own `TurnEnd`, on drop it cancels
/// the turn (so bridged calls and prompts still waiting are released) and emits `TurnEnd`.
/// That covers every early `?` return after `TurnStart` and a turn future that is dropped
/// mid-way; without it the session would show a turn that never ends, and prompts it left
/// open would never be cleaned up.
struct TurnGuard<'a> {
    _active: ActiveTurnGuard<'a>,
    events: broadcast::Sender<AgentEvent>,
    session_id: String,
    turn_cancel: CancellationToken,
    ended: bool,
}

impl TurnGuard<'_> {
    /// The turn is about to emit its own `TurnEnd`.
    fn end(&mut self) {
        self.ended = true;
    }
}

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        let stop_reason = if self.turn_cancel.is_cancelled() {
            StopReason::Interrupted
        } else {
            StopReason::Error
        };
        self.turn_cancel.cancel();
        let _ = self.events.send(AgentEvent::TurnEnd {
            session_id: self.session_id.clone(),
            stop_reason,
        });
    }
}

struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[async_trait]
impl AgentRuntime for PiAgentRuntime {
    fn id(&self) -> &str {
        RUNTIME_PI
    }

    fn info(&self) -> RuntimeInfo {
        RuntimeInfo {
            id: RUNTIME_PI.to_string(),
            name: "Pi Agent".to_string(),
            description:
                "External Pi CLI runtime with bidirectional RPC streaming, session resume, extension UI dialog bridging, mid-loop steering, and Local Horsie MCP Tool Bridge."
                    .to_string(),
            capabilities: RuntimeCapabilities {
                supports_streaming: true,
                supports_thinking: true,
                supports_thinking_level: true,
                supports_tools: true,
                supports_subagents: false,
                supports_mcp: true,
                requires_ti_classifier: false,
            },
        }
    }

    fn event_sender(&self) -> broadcast::Sender<AgentEvent> {
        self.events.clone()
    }

    fn question_broker(&self) -> Option<Arc<QuestionBroker>> {
        Some(self.question_broker.clone())
    }

    fn approval_broker(&self) -> Option<Arc<ApprovalBroker>> {
        Some(self.approval_broker.clone())
    }

    async fn probe(&self) -> RuntimeProbeInfo {
        let ext_cfg = (self.config_resolver)();
        let configured_default = ext_cfg
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let Some(binary_path) = resolve_cli_binary(&ext_cfg.binary_path, "pi") else {
            return RuntimeProbeInfo {
                runtime_id: RUNTIME_PI.to_string(),
                available: false,
                resolved_binary_path: None,
                version: None,
                discovered_models: Vec::new(),
                default_model: configured_default,
                error: Some(
                    "Pi CLI ('pi') not found in PATH or common install locations.".to_string(),
                ),
            };
        };

        let resolved_str = binary_path.to_string_lossy().into_owned();
        let (ver_res, models_res) = tokio::join!(
            run_cli_capture(&binary_path, &["--version"], CLI_PROBE_TIMEOUT),
            run_cli_capture(&binary_path, &["--list-models"], CLI_PROBE_TIMEOUT),
        );

        let discovered_models = match &models_res {
            Ok(out) => parse_pi_list_models(out),
            Err(_) => Vec::new(),
        };
        let default_model = configured_default.or_else(|| discovered_models.first().cloned());

        match ver_res {
            Ok(ver_out) => RuntimeProbeInfo {
                runtime_id: RUNTIME_PI.to_string(),
                available: true,
                resolved_binary_path: Some(resolved_str),
                version: parse_pi_version(&ver_out),
                discovered_models,
                default_model,
                error: models_res.err(),
            },
            Err(err) => RuntimeProbeInfo {
                runtime_id: RUNTIME_PI.to_string(),
                available: false,
                resolved_binary_path: Some(resolved_str),
                version: None,
                discovered_models,
                default_model,
                error: Some(version_check_failed_message("pi", &binary_path, &err)),
            },
        }
    }

    async fn cancel_session_resources(&self, session_id: &str) {
        self.active_cancels.cancel(session_id);
        self.question_broker.cancel_session(session_id);
        self.approval_broker.cancel_session(session_id);
    }

    async fn run_turn_with_messages(
        &self,
        config: &AgentRunConfig,
        history: &mut Vec<Message>,
        user_messages: Vec<Message>,
        cancel: CancellationToken,
    ) -> Result<StopReason> {
        let session_id = config.session_id.clone();
        let ext_cfg = (self.config_resolver)();
        if !ext_cfg.enabled {
            let msg =
                "Pi Agent external runtime is disabled. Enable it in Settings → Models → External Agents."
                    .to_string();
            self.emit(AgentEvent::Error {
                session_id: session_id.clone(),
                message: msg.clone(),
            })
            .await;
            return Err(AgentError::Provider(msg));
        }

        let turn_cancel = cancel.child_token();
        let mut turn_guard = TurnGuard {
            _active: self.active_cancels.register(&session_id, turn_cancel.clone()),
            events: self.events.clone(),
            session_id: session_id.clone(),
            turn_cancel: turn_cancel.clone(),
            ended: false,
        };

        let steer_notify = Arc::new(tokio::sync::Notify::new());
        self.steer_notifiers
            .lock()
            .expect("steer_notifiers poisoned")
            .insert(session_id.clone(), steer_notify.clone());
        let _steer_guard = SteerNotifyGuard {
            map: &self.steer_notifiers,
            session_id: session_id.clone(),
            notify: steer_notify.clone(),
        };

        self.emit(AgentEvent::TurnStart {
            session_id: session_id.clone(),
        })
        .await;

        for user_msg in &user_messages {
            self.append_and_persist_message(&session_id, history, user_msg.clone())
                .await;
        }

        // Prepare space/bot-scoped system prompt & Ti Agent workspace/bot tools via ExtensionHost hooks.
        let prepared = prepare_bridge_context(
            &self.extensions,
            &session_id,
            config.system_prompt.clone(),
            config.allowed_tools.as_deref(),
        )
        .await?;

        let tool_ctx = ToolContext {
            session_id: session_id.clone(),
            working_dir: config.working_dir.clone(),
            cancel: turn_cancel.clone(),
            question_broker: self.question_broker.clone(),
            events: self.events.clone(),
            subagent_executor: None,
        };

        let mcp_bridge = if !prepared.bridge_tools.is_empty() {
            let policy = BridgePolicy::new(self.agent.clone(), config.clone(), history.clone());
            Some(LocalMcpBridge::start(prepared.bridge_tools, tool_ctx, Some(policy)).await?)
        } else {
            None
        };

        let mcp_ext_guard = if let Some(ref bridge) = mcp_bridge {
            Some(write_temp_pi_mcp_extension(bridge)?)
        } else {
            None
        };

        let binary = resolve_cli_binary(&ext_cfg.binary_path, "pi")
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                if ext_cfg.binary_path.trim().is_empty() {
                    "pi".to_string()
                } else {
                    ext_cfg.binary_path.trim().to_string()
                }
            });
        let model = self.resolve_model(config, &ext_cfg);
        let existing_external_id = self
            .store
            .get_session(&session_id)
            .ok()
            .flatten()
            .and_then(|s| s.external_session_id)
            .filter(|s| !s.trim().is_empty());

        let mut cmd = Command::new(&binary);
        if let Some(path) = enriched_cli_path_for(std::path::Path::new(&binary)) {
            cmd.env("PATH", path);
        }
        cmd.current_dir(&config.working_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        cmd.arg("--mode").arg("rpc");

        if let Some(ref m) = model {
            cmd.arg("--model").arg(m);
        }
        let effective_thinking = config.thinking_level.or(ext_cfg.default_thinking_level);
        for arg in thinking_cli_args(effective_thinking, model.as_deref()) {
            cmd.arg(arg);
        }
        if let Some(ref ext_id) = existing_external_id {
            cmd.arg("--session").arg(ext_id);
        }
        if let Some(ref sp) = prepared.system_prompt
            && !sp.trim().is_empty()
        {
            cmd.arg("--append-system-prompt").arg(sp);
        }
        if let Some(ref ext_file) = mcp_ext_guard {
            cmd.arg("-e").arg(ext_file.path());
        }
        if config.permission_mode == PermissionMode::Plan {
            cmd.arg("--tools").arg("read,grep,find,ls");
        }
        for arg in &ext_cfg.extra_args {
            let trimmed = arg.trim();
            if !trimmed.is_empty() {
                cmd.arg(trimmed);
            }
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                let msg = format!(
                    "Failed to spawn Pi CLI ('{binary}'): {err}. Check Settings → Models → External Agents."
                );
                self.emit(AgentEvent::Error {
                    session_id: session_id.clone(),
                    message: msg.clone(),
                })
                .await;
                turn_guard.end();
                self.emit(AgentEvent::TurnEnd {
                    session_id: session_id.clone(),
                    stop_reason: StopReason::Error,
                })
                .await;
                return Err(AgentError::Provider(msg));
            }
        };

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| AgentError::Provider("failed to capture pi stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AgentError::Provider("failed to capture pi stdout".into()))?;
        let stderr = child.stderr.take();

        // Drain stderr concurrently so the child never blocks on stderr pipe buffer.
        let stderr_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stderr_buf = stderr_lines.clone();
        let mut stderr_task = tokio::spawn(async move {
            if let Some(err_stream) = stderr {
                let mut reader = BufReader::new(err_stream).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let mut guard = stderr_buf.lock().expect("stderr_buf poisoned");
                    if guard.len() >= 50 {
                        guard.remove(0);
                    }
                    guard.push(line);
                }
            }
        });

        // Query session state first so we can persist Pi's sessionFile / sessionId for future resumes.
        let get_state_cmd = json!({
            "id": "ti-get-state",
            "type": "get_state"
        });
        let _ = write_jsonl_line(&mut stdin, &get_state_cmd).await;

        // Hold the prompt until Pi has listed the bridged tools (see `PI_MCP_READY_TIMEOUT`).
        // `Some(status)` if Pi exited during the wait: the prompt is then never sent and the
        // turn drops into the unexpected-exit error path below.
        let mut early_exit: Option<Option<std::process::ExitStatus>> = None;
        let mut stderr_drained = false;
        if let Some(ref bridge) = mcp_bridge {
            let timeout =
                Duration::from_millis(self.mcp_ready_timeout_ms.load(Ordering::Relaxed));
            let started = std::time::Instant::now();
            tokio::select! {
                _ = bridge.wait_for_tools_listed() => {
                    tracing::debug!(
                        session_id = %session_id,
                        waited_ms = started.elapsed().as_millis() as u64,
                        "pi listed the bridged MCP tools"
                    );
                }
                _ = turn_cancel.cancelled() => {}
                status = child.wait() => {
                    early_exit = Some(status.ok());
                }
                _ = tokio::time::sleep(timeout) => {
                    tracing::warn!(
                        session_id = %session_id,
                        timeout_secs = timeout.as_secs(),
                        tools = bridge.tool_names().len(),
                        stderr = %stderr_tail(&stderr_lines),
                        "pi did not list the bridged MCP tools in time; mcp__ti__* tools may be missing this turn"
                    );
                }
            }
        }

        if let Some(status) = early_exit {
            // Let the stderr reader hit EOF so the log and the emitted error carry Pi's full output.
            if tokio::time::timeout(Duration::from_secs(2), &mut stderr_task)
                .await
                .is_err()
            {
                stderr_task.abort();
            }
            stderr_drained = true;
            tracing::warn!(
                session_id = %session_id,
                status = ?status,
                stderr = %stderr_tail(&stderr_lines),
                "pi exited before listing the bridged MCP tools"
            );
        }

        // Send initial user turn via RPC `prompt` command (unless cancelled while waiting: the
        // loop below then interrupts the turn without starting a model request; or Pi already
        // exited: the loop is skipped and the exit is reported below).
        // Drain any pending messages that arrived during startup / `wait_for_tools_listed` so they
        // are included immediately instead of waiting for a later tool boundary.
        let mut initial_messages = user_messages;
        if !turn_cancel.is_cancelled()
            && early_exit.is_none()
            && !self.is_waiting_for_input(&session_id)
        {
            let startup_pending = self.drain_pending_messages(&session_id);
            for m in &startup_pending {
                self.append_and_persist_message(&session_id, history, m.clone())
                    .await;
            }
            initial_messages.extend(startup_pending);
        }
        let mut command_seq: u64 = 1;
        let prompt_cmd =
            encode_rpc_prompt_command(&format!("ti-prompt-{command_seq}"), &initial_messages);
        let prompt_written = if turn_cancel.is_cancelled() || early_exit.is_some() {
            Ok(())
        } else {
            write_jsonl_line(&mut stdin, &prompt_cmd).await
        };
        if let Err(err) = prompt_written {
            let msg = format!("Failed to write prompt to Pi stdin: {err}");
            let _ = child.kill().await;
            let _ = child.wait().await;
            stderr_task.abort();
            drop(mcp_ext_guard);
            if let Some(bridge) = mcp_bridge {
                bridge.shutdown().await;
            }
            self.emit(AgentEvent::Error {
                session_id: session_id.clone(),
                message: msg.clone(),
            })
            .await;
            turn_guard.end();
            self.emit(AgentEvent::TurnEnd {
                session_id: session_id.clone(),
                stop_reason: StopReason::Error,
            })
            .await;
            return Err(AgentError::Provider(msg));
        }

        // Pi RPC framing requires splitting strictly on LF (`\n`), NOT Unicode line separators.
        let mut stdout_reader = BufReader::new(stdout);
        let mut line_buf = Vec::with_capacity(4096);

        let mut persisted_external_id: Option<String> = existing_external_id;
        let mut tool_names_by_id: HashMap<String, String> = HashMap::new();
        let mut started_tool_ids: HashSet<String> = HashSet::new();
        let mut finished_tool_ids: HashSet<String> = HashSet::new();
        let mut saw_stream_deltas_for_msg = false;
        let mut got_settled = false;
        let mut got_agent_end = false;
        let mut final_stop_reason = StopReason::EndTurn;
        let mut interrupted = false;
        // Tracks in-flight steered `prompt` commands (`streamingBehavior: "steer"`) whose RPC
        // `response` has not yet arrived, plus whether `agent_settled` from the previous run
        // arrived while waiting for those responses.
        let mut pending_steer_prompts: HashSet<String> = HashSet::new();
        let mut settled_while_pending_steer = false;

        while early_exit.is_none() {
            // Do NOT clear `line_buf` before `select!`: `AsyncBufReadExt::read_until` is only
            // cancel-safe if partial bytes remain in `line_buf` when another branch wins.
            let bytes_read = tokio::select! {
                biased;
                _ = turn_cancel.cancelled() => {
                    interrupted = true;
                    break;
                }
                _ = steer_notify.notified() => {
                    self.drain_and_steer(
                        &session_id,
                        history,
                        &mut stdin,
                        &mut command_seq,
                        &mut pending_steer_prompts,
                    )
                    .await;
                    continue;
                }
                res = stdout_reader.read_until(b'\n', &mut line_buf) => {
                    match res {
                        Ok(n) => n,
                        Err(err) => {
                            tracing::warn!(session_id = %session_id, error = %err, "error reading pi stdout");
                            break;
                        }
                    }
                }
            };

            if bytes_read == 0 && line_buf.is_empty() {
                break;
            }

            let raw_line = String::from_utf8_lossy(&line_buf).into_owned();
            line_buf.clear();
            let trimmed = raw_line.trim_end_matches(['\r', '\n']).trim();
            if trimmed.is_empty() {
                continue;
            }

            let event: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(_) => {
                    tracing::debug!(session_id = %session_id, line = %trimmed, "ignoring non-JSON pi stdout line");
                    continue;
                }
            };

            let ev_type = event.get("type").and_then(Value::as_str).unwrap_or("");
            match ev_type {
                "session" => {
                    // JSON-mode session header fallback if a custom wrapper emits it.
                    if let Some(ext_sid) = event
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        && persisted_external_id.as_deref() != Some(ext_sid)
                    {
                        persisted_external_id = Some(ext_sid.to_string());
                        let _ = self
                            .store
                            .set_session_external_id(&session_id, Some(ext_sid));
                    }
                }
                "response" => {
                    let command = event.get("command").and_then(Value::as_str).unwrap_or("");
                    let success = event
                        .get("success")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);

                    if command == "get_state" && success {
                        if let Some(data) = event.get("data") {
                            let ext_ref = data
                                .get("sessionFile")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                                .or_else(|| {
                                    data.get("sessionId")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.trim().is_empty())
                                });
                            if let Some(ext_id) = ext_ref
                                && persisted_external_id.as_deref() != Some(ext_id)
                            {
                                persisted_external_id = Some(ext_id.to_string());
                                let _ = self
                                    .store
                                    .set_session_external_id(&session_id, Some(ext_id));
                            }
                        }
                    } else if command == "prompt" {
                        let resp_id = event.get("id").and_then(Value::as_str);
                        let is_steer_prompt = resp_id
                            .map(|id| pending_steer_prompts.remove(id))
                            .unwrap_or(false);
                        let disposition = event
                            .get("data")
                            .and_then(|d| d.get("disposition"))
                            .and_then(Value::as_str);

                        if !success {
                            let err_msg = event
                                .get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("Pi RPC prompt command failed.")
                                .to_string();
                            if is_steer_prompt && !settled_while_pending_steer {
                                tracing::warn!(
                                    session_id = %session_id,
                                    error = %err_msg,
                                    "pi rpc steer prompt command returned error while run active"
                                );
                            } else {
                                self.emit(AgentEvent::Error {
                                    session_id: session_id.clone(),
                                    message: err_msg,
                                })
                                .await;
                                final_stop_reason = StopReason::Error;
                                if !is_steer_prompt || pending_steer_prompts.is_empty() {
                                    got_settled = true;
                                    break;
                                }
                            }
                        } else if is_steer_prompt {
                            if disposition == Some("started") {
                                // Steered prompt started a follow-up run after the previous run
                                // settled; keep reading until this new run settles.
                                settled_while_pending_steer = false;
                            } else if settled_while_pending_steer
                                && pending_steer_prompts.is_empty()
                            {
                                // Previous run already settled and no steered prompt started a new
                                // run (e.g. handled by an extension command/input hook).
                                got_settled = true;
                                break;
                            }
                        } else if disposition == Some("handled") {
                            got_settled = true;
                            break;
                        }
                    } else if command == "steer" && !success {
                        let err_msg = event
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("Pi RPC steer command failed.");
                        tracing::warn!(
                            session_id = %session_id,
                            error = %err_msg,
                            "pi rpc steer command returned error"
                        );
                    }
                }
                "message_start" => {
                    if event
                        .get("message")
                        .and_then(|m| m.get("role"))
                        .and_then(Value::as_str)
                        == Some("assistant")
                    {
                        saw_stream_deltas_for_msg = false;
                    }
                }
                "message_update" => {
                    if let Some(inner) = event.get("assistantMessageEvent") {
                        let inner_type = inner.get("type").and_then(Value::as_str).unwrap_or("");
                        match inner_type {
                            "text_delta" => {
                                if let Some(delta) = inner.get("delta").and_then(Value::as_str)
                                    && !delta.is_empty()
                                {
                                    saw_stream_deltas_for_msg = true;
                                    self.emit(AgentEvent::TextDelta {
                                        session_id: session_id.clone(),
                                        delta: delta.to_string(),
                                    })
                                    .await;
                                }
                            }
                            "thinking_delta" => {
                                if let Some(delta) = inner.get("delta").and_then(Value::as_str)
                                    && !delta.is_empty()
                                {
                                    saw_stream_deltas_for_msg = true;
                                    self.emit(AgentEvent::ThinkingDelta {
                                        session_id: session_id.clone(),
                                        delta: delta.to_string(),
                                    })
                                    .await;
                                }
                            }
                            "toolcall_end" => {
                                if let Some(tc) = inner.get("toolCall") {
                                    let id = tc
                                        .get("id")
                                        .and_then(Value::as_str)
                                        .map(str::to_string)
                                        .unwrap_or_else(new_id);
                                    let name = tc
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or("tool")
                                        .to_string();
                                    let arguments = tc
                                        .get("arguments")
                                        .cloned()
                                        .unwrap_or_else(|| json!({}));
                                    tool_names_by_id.insert(id.clone(), name.clone());
                                    if started_tool_ids.insert(id.clone()) {
                                        self.emit(AgentEvent::ToolCallStarted {
                                            session_id: session_id.clone(),
                                            call: ToolCall {
                                                id,
                                                name,
                                                arguments,
                                                provider_meta: BTreeMap::new(),
                                            },
                                        })
                                        .await;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "message_end" => {
                    let Some(msg_obj) = event.get("message") else {
                        continue;
                    };
                    let role = msg_obj.get("role").and_then(Value::as_str).unwrap_or("");
                    match role {
                        "assistant" => {
                            let blocks = parse_pi_assistant_blocks(msg_obj.get("content"));
                            if !saw_stream_deltas_for_msg {
                                for block in &blocks {
                                    match block {
                                        ContentBlock::Thinking { text, .. } if !text.is_empty() => {
                                            self.emit(AgentEvent::ThinkingDelta {
                                                session_id: session_id.clone(),
                                                delta: text.clone(),
                                            })
                                            .await;
                                        }
                                        ContentBlock::Text { text } if !text.is_empty() => {
                                            self.emit(AgentEvent::TextDelta {
                                                session_id: session_id.clone(),
                                                delta: text.clone(),
                                            })
                                            .await;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            saw_stream_deltas_for_msg = false;

                            // Ensure any tool calls present in the final assistant message have recorded names.
                            for block in &blocks {
                                if let ContentBlock::ToolCall(tc) = block {
                                    tool_names_by_id.insert(tc.id.clone(), tc.name.clone());
                                    if started_tool_ids.insert(tc.id.clone()) {
                                        self.emit(AgentEvent::ToolCallStarted {
                                            session_id: session_id.clone(),
                                            call: tc.clone(),
                                        })
                                        .await;
                                    }
                                }
                            }

                            let usage = parse_pi_usage(msg_obj.get("usage"));
                            let raw_stop = msg_obj.get("stopReason").and_then(Value::as_str);
                            let mapped_stop = map_pi_stop_reason(raw_stop);
                            let error_message = msg_obj
                                .get("errorMessage")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty());

                            if !blocks.is_empty() || usage.is_some() {
                                let assistant_msg = Message {
                                    id: new_id(),
                                    role: Role::Assistant,
                                    content: blocks,
                                    created_at: Utc::now(),
                                    usage,
                                    stop_reason: Some(mapped_stop.clone()),
                                    provider_meta: BTreeMap::new(),
                                    origin: None,
                                };
                                self.append_and_persist_message(
                                    &session_id,
                                    history,
                                    assistant_msg,
                                )
                                .await;
                            }

                            if raw_stop == Some("error") || error_message.is_some() {
                                let err_text = error_message
                                    .unwrap_or("Pi Agent returned an assistant error.")
                                    .to_string();
                                self.emit(AgentEvent::Error {
                                    session_id: session_id.clone(),
                                    message: err_text,
                                })
                                .await;
                                final_stop_reason = StopReason::Error;
                            } else if mapped_stop != StopReason::ToolUse {
                                final_stop_reason = mapped_stop;
                            }
                        }
                        "toolResult" => {
                            let tool_call_id = msg_obj
                                .get("toolCallId")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            if !tool_call_id.is_empty()
                                && finished_tool_ids.insert(tool_call_id.clone())
                            {
                                let tool_name = msg_obj
                                    .get("toolName")
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                                    .or_else(|| tool_names_by_id.get(&tool_call_id).cloned())
                                    .unwrap_or_else(|| "tool".to_string());
                                let content_text =
                                    extract_pi_content_text(msg_obj.get("content"));
                                let is_error = msg_obj
                                    .get("isError")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                let result = ToolResult {
                                    tool_call_id,
                                    tool_name,
                                    content: vec![ContentBlock::Text { text: content_text }],
                                    is_error,
                                };
                                self.emit(AgentEvent::ToolCallFinished {
                                    session_id: session_id.clone(),
                                    result: result.clone(),
                                })
                                .await;
                                self.append_and_persist_message(
                                    &session_id,
                                    history,
                                    Message::tool_result(result),
                                )
                                .await;
                            }
                        }
                        _ => {}
                    }
                }
                "tool_execution_start" => {
                    let tool_call_id = event
                        .get("toolCallId")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(new_id);
                    let tool_name = event
                        .get("toolName")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let arguments = event
                        .get("args")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    tool_names_by_id.insert(tool_call_id.clone(), tool_name.clone());
                    if started_tool_ids.insert(tool_call_id.clone()) {
                        self.emit(AgentEvent::ToolCallStarted {
                            session_id: session_id.clone(),
                            call: ToolCall {
                                id: tool_call_id,
                                name: tool_name,
                                arguments,
                                provider_meta: BTreeMap::new(),
                            },
                        })
                        .await;
                    }
                }
                "tool_execution_end" => {
                    let tool_call_id = event
                        .get("toolCallId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let tool_name = event
                        .get("toolName")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| tool_names_by_id.get(&tool_call_id).cloned())
                        .unwrap_or_else(|| "tool".to_string());
                    let is_error = event
                        .get("isError")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let content_text = extract_pi_tool_result_text(event.get("result"));

                    if !tool_call_id.is_empty() && finished_tool_ids.insert(tool_call_id.clone()) {
                        let result = ToolResult {
                            tool_call_id,
                            tool_name,
                            content: vec![ContentBlock::Text { text: content_text }],
                            is_error,
                        };
                        self.emit(AgentEvent::ToolCallFinished {
                            session_id: session_id.clone(),
                            result: result.clone(),
                        })
                        .await;
                        self.append_and_persist_message(
                            &session_id,
                            history,
                            Message::tool_result(result),
                        )
                        .await;
                    }

                    // Fallback steering drain in case a pending message was queued without a
                    // steer notification.
                    self.drain_and_steer(
                        &session_id,
                        history,
                        &mut stdin,
                        &mut command_seq,
                        &mut pending_steer_prompts,
                    )
                    .await;
                }
                "extension_ui_request" => {
                    match self
                        .handle_extension_ui_request(
                            &session_id,
                            &event,
                            config.unattended,
                            turn_cancel.clone(),
                        )
                        .await
                    {
                        Ok(Some(resp)) => {
                            if let Err(err) = write_jsonl_line(&mut stdin, &resp).await {
                                tracing::warn!(
                                    session_id = %session_id,
                                    error = %err,
                                    "failed to write extension_ui_response to pi stdin"
                                );
                            }
                            self.drain_and_steer(
                                &session_id,
                                history,
                                &mut stdin,
                                &mut command_seq,
                                &mut pending_steer_prompts,
                            )
                            .await;
                        }
                        Ok(None) => {}
                        Err(AgentError::Interrupted) => {
                            interrupted = true;
                            break;
                        }
                        Err(err) => {
                            tracing::warn!(
                                session_id = %session_id,
                                error = %err,
                                "failed to handle pi extension_ui_request"
                            );
                            if let Some(req_id) = event.get("id").and_then(Value::as_str) {
                                let cancel_resp = json!({
                                    "type": "extension_ui_response",
                                    "id": req_id,
                                    "cancelled": true
                                });
                                let _ = write_jsonl_line(&mut stdin, &cancel_resp).await;
                            }
                            self.drain_and_steer(
                                &session_id,
                                history,
                                &mut stdin,
                                &mut command_seq,
                                &mut pending_steer_prompts,
                            )
                            .await;
                        }
                    }
                }
                "extension_error" => {
                    let err_msg = event
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown extension error");
                    tracing::warn!(session_id = %session_id, error = %err_msg, "pi extension_error");
                }
                "agent_end" => {
                    got_agent_end = true;
                }
                "agent_settled" => {
                    let aborted = event
                        .get("aborted")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if aborted {
                        final_stop_reason = StopReason::Interrupted;
                    }

                    // If a mid-turn steered `prompt` is still awaiting its RPC `response`, do not
                    // exit on the previous run's `agent_settled`: Pi may have already become idle
                    // (or been emitting `agent_settled`) and will start a follow-up run once it
                    // processes the steered `prompt`.
                    if !pending_steer_prompts.is_empty()
                        && !aborted
                        && final_stop_reason != StopReason::Error
                    {
                        settled_while_pending_steer = true;
                        continue;
                    }

                    // If steering messages arrived right as the run settled, send a follow-up prompt.
                    let steered = self.drain_pending_messages(&session_id);
                    if !steered.is_empty() && !aborted && final_stop_reason != StopReason::Error {
                        for m in &steered {
                            self.append_and_persist_message(&session_id, history, m.clone())
                                .await;
                        }
                        command_seq += 1;
                        let next_cmd = encode_rpc_prompt_command(
                            &format!("ti-prompt-{command_seq}"),
                            &steered,
                        );
                        if write_jsonl_line(&mut stdin, &next_cmd).await.is_ok() {
                            continue;
                        }
                    }

                    got_settled = true;
                    break;
                }
                _ => {}
            }
        }

        if interrupted || turn_cancel.is_cancelled() {
            let abort_cmd = json!({ "id": "ti-abort", "type": "abort" });
            let _ = write_jsonl_line(&mut stdin, &abort_cmd).await;
            drop(stdin);
            let _ = child.kill().await;
            let _ = child.wait().await;
            drop(mcp_ext_guard);
            if let Some(bridge) = mcp_bridge {
                bridge.shutdown().await;
            }
            stderr_task.abort();
            for hook in self.extensions.hooks() {
                let _ = hook.on_interrupted(&session_id).await;
            }
            self.emit(AgentEvent::Interrupted {
                session_id: session_id.clone(),
            })
            .await;
            turn_guard.end();
            self.emit(AgentEvent::TurnEnd {
                session_id: session_id.clone(),
                stop_reason: StopReason::Interrupted,
            })
            .await;
            return Ok(StopReason::Interrupted);
        }

        // Close stdin to request Pi's orderly shutdown, then wait briefly before killing.
        drop(stdin);
        let exit_status = if let Some(status) = early_exit {
            status
        } else {
            match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
                Ok(Ok(status)) => Some(status),
                Ok(Err(_)) => None,
                Err(_) => {
                    let _ = child.kill().await;
                    child.wait().await.ok()
                }
            }
        };

        drop(mcp_ext_guard);
        if let Some(bridge) = mcp_bridge {
            bridge.shutdown().await;
        }
        if !stderr_drained
            && tokio::time::timeout(Duration::from_millis(250), &mut stderr_task)
                .await
                .is_err()
        {
            stderr_task.abort();
        }

        if !got_settled && !got_agent_end {
            let exit_ok = exit_status.is_some_and(|s| s.success());
            if !exit_ok {
                let stderr_summary = stderr_lines
                    .lock()
                    .expect("stderr_lines poisoned")
                    .join("\n");
                let code_desc = exit_status
                    .and_then(|s| s.code())
                    .map(|c| format!("exit code {c}"))
                    .unwrap_or_else(|| "terminated by signal".to_string());
                let err_msg = if stderr_summary.trim().is_empty() {
                    format!("Pi CLI exited unexpectedly ({code_desc}).")
                } else {
                    format!("Pi CLI exited unexpectedly ({code_desc}): {stderr_summary}")
                };
                self.emit(AgentEvent::Error {
                    session_id: session_id.clone(),
                    message: err_msg.clone(),
                })
                .await;
                turn_guard.end();
                self.emit(AgentEvent::TurnEnd {
                    session_id: session_id.clone(),
                    stop_reason: StopReason::Error,
                })
                .await;
                return Err(AgentError::Provider(err_msg));
            }
        }

        turn_guard.end();

        self.emit(AgentEvent::TurnEnd {
            session_id,
            stop_reason: final_stop_reason.clone(),
        })
        .await;

        Ok(final_stop_reason)
    }
}

pub fn map_thinking_level(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "off",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
    }
}

/// Builds `--thinking <level>` CLI args for `pi` unless `model` already specifies `:thinking`.
pub fn thinking_cli_args(level: Option<ThinkingLevel>, model: Option<&str>) -> Vec<String> {
    if let Some(lvl) = level
        && !model.is_some_and(|m| m.contains(':'))
    {
        vec!["--thinking".to_string(), map_thinking_level(lvl).to_string()]
    } else {
        Vec::new()
    }
}

fn map_pi_stop_reason(raw: Option<&str>) -> StopReason {
    match raw {
        Some("stop") => StopReason::EndTurn,
        Some("length") => StopReason::MaxTokens,
        Some("toolUse") => StopReason::ToolUse,
        Some("aborted") => StopReason::Interrupted,
        Some("error") => StopReason::Error,
        _ => StopReason::EndTurn,
    }
}

fn parse_pi_usage(val: Option<&Value>) -> Option<Usage> {
    let obj = val?.as_object()?;
    let input_tokens = obj.get("input").and_then(Value::as_u64).unwrap_or(0);
    let output_tokens = obj.get("output").and_then(Value::as_u64).unwrap_or(0);
    let cache_read = obj.get("cacheRead").and_then(Value::as_u64);
    let cache_write = obj.get("cacheWrite").and_then(Value::as_u64);
    let usage = Usage {
        input_tokens,
        output_tokens,
        cache_read_tokens: cache_read.filter(|&v| v > 0),
        cache_write_tokens: cache_write.filter(|&v| v > 0),
    };
    if usage.is_empty() { None } else { Some(usage) }
}

fn parse_pi_assistant_blocks(val: Option<&Value>) -> Vec<ContentBlock> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut blocks = Vec::new();
    for block in arr {
        let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
        match btype {
            "thinking" => {
                if let Some(text) = block.get("thinking").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    blocks.push(ContentBlock::Thinking {
                        text: text.to_string(),
                        signature: block
                            .get("thinkingSignature")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    });
                }
            }
            "text" => {
                if let Some(text) = block.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    blocks.push(ContentBlock::Text {
                        text: text.to_string(),
                    });
                }
            }
            "toolCall" => {
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(new_id);
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let arguments = block
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                blocks.push(ContentBlock::ToolCall(ToolCall {
                    id,
                    name,
                    arguments,
                    provider_meta: BTreeMap::new(),
                }));
            }
            _ => {}
        }
    }
    blocks
}

fn extract_pi_content_text(val: Option<&Value>) -> String {
    match val {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|item| {
                if let Some(s) = item.as_str() {
                    Some(s.to_string())
                } else if item.get("type").and_then(Value::as_str) == Some("text") {
                    item.get("text").and_then(Value::as_str).map(str::to_string)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
    }
}

fn extract_pi_tool_result_text(result_val: Option<&Value>) -> String {
    let Some(val) = result_val else {
        return String::new();
    };
    if let Some(content) = val.get("content") {
        return extract_pi_content_text(Some(content));
    }
    extract_pi_content_text(Some(val))
}

fn extract_user_text_and_images(messages: &[Message]) -> (String, Vec<Value>) {
    let mut text_parts = Vec::new();
    let mut images = Vec::new();

    for msg in messages {
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } if !text.is_empty() => {
                    text_parts.push(text.clone());
                }
                ContentBlock::Image(img) if !img.data_base64.is_empty() => {
                    images.push(json!({
                        "type": "image",
                        "mimeType": img.media_type,
                        "data": img.data_base64,
                    }));
                }
                ContentBlock::File(f) => {
                    let path_note = f
                        .source_path
                        .as_deref()
                        .map(|p| format!(" ({})", p.display()))
                        .unwrap_or_default();
                    text_parts.push(format!("[Attached file: {}{path_note}]", f.filename));
                }
                _ => {}
            }
        }
    }

    (text_parts.join("\n\n"), images)
}

fn encode_rpc_prompt_command(id: &str, messages: &[Message]) -> Value {
    let (text, images) = extract_user_text_and_images(messages);
    if images.is_empty() {
        json!({
            "id": id,
            "type": "prompt",
            "message": text,
        })
    } else {
        json!({
            "id": id,
            "type": "prompt",
            "message": text,
            "images": images,
        })
    }
}

/// Encodes a mid-turn steer message as a Pi RPC `prompt` command with
/// `streamingBehavior: "steer"`.
///
/// Using `type: "prompt"` with `streamingBehavior: "steer"` instead of bare `type: "steer"`
/// avoids silent message loss when a mid-turn steer races with `agent_settled`: Pi queues it
/// as a steer if still streaming, defers it during `_isEmittingAgentSettled`, and starts a new
/// run (`disposition: "started"`) if already idle.
fn encode_rpc_steer_command(id: &str, messages: &[Message]) -> Value {
    let (text, images) = extract_user_text_and_images(messages);
    if images.is_empty() {
        json!({
            "id": id,
            "type": "prompt",
            "message": text,
            "streamingBehavior": "steer",
        })
    } else {
        json!({
            "id": id,
            "type": "prompt",
            "message": text,
            "images": images,
            "streamingBehavior": "steer",
        })
    }
}

fn format_question_answer(ans: &QuestionAnswer, options: &[QuestionOption]) -> String {
    let mut labels: Vec<String> = ans
        .selected_options
        .iter()
        .map(|id| {
            options
                .iter()
                .find(|o| &o.id == id)
                .map(|o| o.label.clone())
                .unwrap_or_else(|| id.clone())
        })
        .collect();
    if let Some(ref freeform) = ans.freeform_text
        && !freeform.trim().is_empty()
    {
        labels.push(freeform.trim().to_string());
    }
    labels.join(", ")
}

fn write_temp_pi_mcp_extension(bridge: &LocalMcpBridge) -> Result<TempFileGuard> {
    let path = std::env::temp_dir().join(format!("ti-pi-mcp-ext-{}.mjs", new_id()));
    let url_json = serde_json::to_string(&bridge.url())
        .map_err(|e| AgentError::Provider(format!("failed to serialize MCP bridge url: {e}")))?;
    let auth_header_json = serde_json::to_string(&format!("Bearer {}", bridge.bearer_token()))
        .map_err(|e| AgentError::Provider(format!("failed to serialize MCP bridge header: {e}")))?;

    let script = format!(
        "export default function (pi) {{\n\
         \tpi.registerMcpServer(\"ti\", {{\n\
         \t\turl: {url_json},\n\
         \t\theaders: {{ Authorization: {auth_header_json} }},\n\
         \t\texposure: \"direct\",\n\
         \t\tdescription: \"Horsie workspace and bot tools\",\n\
         \t}});\n\
         }}\n"
    );

    // Holds the bridge bearer token: created `0o600` atomically (see `write_private_file`).
    crate::mcp_bridge::write_private_file(&path, script.as_bytes())
        .map_err(|e| AgentError::Provider(format!("failed to write Pi MCP extension: {e}")))?;

    Ok(TempFileGuard { path })
}

/// Last few stderr lines of the Pi child, for diagnostics.
fn stderr_tail(lines: &Mutex<Vec<String>>) -> String {
    let guard = lines.lock().expect("stderr_buf poisoned");
    let start = guard.len().saturating_sub(5);
    guard[start..].join(" | ")
}

/// Bounded (see [`crate::stdin_io`]): a CLI that stops reading stdin can't hang the turn.
async fn write_jsonl_line(stdin: &mut ChildStdin, payload: &Value) -> std::io::Result<()> {
    crate::stdin_io::write_json_line(stdin, payload).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_store::SessionStoreExtension;
    use horsie_core::{AgentTarget, ProviderRegistry, Tool, ToolDefinition, ToolRegistry};

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", new_id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[cfg(unix)]
    fn write_mock_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write mock script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod mock script");
        path
    }

    fn setup_runtime_with_model(
        data_dir: &Path,
        binary_path: String,
        model: Option<String>,
    ) -> (Arc<SessionStore>, Arc<PiAgentRuntime>, String) {
        setup_runtime_with_tools(data_dir, binary_path, model, Vec::new())
    }

    /// `bridged_tools` end up on the turn's Local MCP Bridge (and the `-e` Pi extension).
    fn setup_runtime_with_tools(
        data_dir: &Path,
        binary_path: String,
        model: Option<String>,
        bridged_tools: Vec<Arc<dyn Tool>>,
    ) -> (Arc<SessionStore>, Arc<PiAgentRuntime>, String) {
        let store = SessionStore::open(data_dir).expect("open store");
        let tools = ToolRegistry::new();
        for tool in bridged_tools {
            tools.register(tool);
        }
        let providers = ProviderRegistry::new();
        let extensions = ExtensionHost::new(tools, providers);
        extensions
            .register_extension(Arc::new(SessionStoreExtension::new(store.clone())))
            .expect("register session store ext");

        let meta = store
            .create_session_with_target(
                &store.list_user_spaces().unwrap()[0].id,
                Some("Pi Test".to_string()),
                AgentTarget::Pi {
                    model: model.clone(),
                },
            )
            .expect("create session");

        let ext_cfg = ExternalAgentConfig {
            enabled: true,
            binary_path,
            default_model: model.clone(),
            default_thinking_level: None,
            models: model.into_iter().collect(),
            extra_args: Vec::new(),
            background_task_timeout_secs: None,
        };

        let runtime = PiAgentRuntime::new(
            store.clone(),
            Agent::new(extensions),
            Arc::new(move || ext_cfg.clone()),
        );

        (store, runtime, meta.id)
    }

    fn setup_runtime(
        data_dir: &Path,
        binary_path: String,
    ) -> (Arc<SessionStore>, Arc<PiAgentRuntime>, String) {
        setup_runtime_with_model(
            data_dir,
            binary_path,
            Some("anthropic-vertex/claude-sonnet-4-6".to_string()),
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mock_pi_streaming_tool_calls_and_session_resume() {
        let dir = make_temp_dir("ti-pi-stream");
        let args_log = dir.join("args.log");

        let script = format!(
            r#"#!/bin/sh
echo "$@" >> "{args_log}"
while IFS= read -r line; do
  case "$line" in
    *'"type":"get_state"'*)
      printf '%s\n' '{{"id":"ti-get-state","type":"response","command":"get_state","success":true,"data":{{"sessionFile":"/tmp/pi-sess-42.jsonl","sessionId":"pi-uuid-42","thinkingLevel":"medium","isStreaming":false,"isCompacting":false,"steeringMode":"one-at-a-time","followUpMode":"one-at-a-time","autoCompactionEnabled":true,"messageCount":0,"pendingMessageCount":0}}}}'
      ;;
    *'"type":"prompt"'*)
      printf '%s\n' '{{"id":"ti-prompt-1","type":"response","command":"prompt","success":true,"data":{{"disposition":"started"}}}}'
      printf '%s\n' '{{"type":"agent_start"}}'
      printf '%s\n' '{{"type":"turn_start"}}'
      printf '%s\n' '{{"type":"message_start","message":{{"role":"assistant","content":[],"stopReason":"pending"}}}}'
      printf '%s\n' '{{"type":"message_update","usage":{{"input":10,"output":2,"cacheRead":0,"cacheWrite":0,"totalTokens":12}},"assistantMessageEvent":{{"type":"thinking_delta","contentIndex":0,"delta":"Let me check..."}}}}'
      printf '%s\n' '{{"type":"message_update","usage":{{"input":10,"output":5,"cacheRead":0,"cacheWrite":0,"totalTokens":15}},"assistantMessageEvent":{{"type":"text_delta","contentIndex":1,"delta":"Checking files."}}}}'
      printf '%s\n' '{{"type":"tool_execution_start","toolCallId":"call_1","toolName":"read","args":{{"path":"README.md"}}}}'
      printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"thinking","thinking":"Let me check..."}},{{"type":"text","text":"Checking files."}},{{"type":"toolCall","id":"call_1","name":"read","arguments":{{"path":"README.md"}}}}],"usage":{{"input":100,"output":25,"cacheRead":10,"cacheWrite":0,"totalTokens":135}},"stopReason":"toolUse"}}}}'
      printf '%s\n' '{{"type":"tool_execution_end","toolCallId":"call_1","toolName":"read","result":{{"content":[{{"type":"text","text":"Hello from README"}}]}},"isError":false}}'
      printf '%s\n' '{{"type":"message_start","message":{{"role":"assistant","content":[],"stopReason":"pending"}}}}'
      printf '%s\n' '{{"type":"message_update","usage":{{"input":150,"output":30,"cacheRead":0,"cacheWrite":0,"totalTokens":180}},"assistantMessageEvent":{{"type":"text_delta","contentIndex":0,"delta":"All done!"}}}}'
      printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"All done!"}}],"usage":{{"input":150,"output":30,"cacheRead":0,"cacheWrite":0,"totalTokens":180}},"stopReason":"stop"}}}}'
      printf '%s\n' '{{"type":"agent_end","messages":[],"willRetry":false}}'
      printf '%s\n' '{{"type":"agent_settled","aborted":false}}'
      ;;
  esac
done
"#,
            args_log = args_log.display()
        );
        let mock_bin = write_mock_script(&dir, "mock-pi.sh", &script);
        let (store, runtime, session_id) =
            setup_runtime(&dir, mock_bin.to_string_lossy().to_string());

        let mut rx = runtime.event_sender().subscribe();
        let cfg = AgentRunConfig {
            session_id: session_id.clone(),
            provider_id: RUNTIME_PI.to_string(),
            model_id: "anthropic-vertex/claude-sonnet-4-6".to_string(),
            working_dir: dir.clone(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: Some(ThinkingLevel::Medium),
            max_subagents: 0,
            permission_mode: PermissionMode::Ask,
            unattended: false,
            classifier: Default::default(),
            allowed_tools: None,
        };

        // Turn 1
        let mut history = Vec::new();
        let stop = tokio::time::timeout(
            Duration::from_secs(15),
            runtime.run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("Inspect README")],
                CancellationToken::new(),
            ),
        )
        .await
        .expect("turn 1 timed out")
        .expect("turn 1 should succeed");
        assert_eq!(stop, StopReason::EndTurn);

        // Verify external_session_id was persisted from `get_state`.
        let meta = store.get_session(&session_id).unwrap().unwrap();
        assert_eq!(
            meta.external_session_id.as_deref(),
            Some("/tmp/pi-sess-42.jsonl")
        );

        // Verify streamed events.
        let mut saw_thinking = false;
        let mut saw_text = false;
        let mut saw_tool_start = false;
        let mut saw_tool_end = false;
        let mut saw_msg_added = 0usize;
        let mut saw_turn_end = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                AgentEvent::ThinkingDelta { delta, .. } if delta == "Let me check..." => {
                    saw_thinking = true;
                }
                AgentEvent::TextDelta { delta, .. } if delta == "All done!" => {
                    saw_text = true;
                }
                AgentEvent::ToolCallStarted { call, .. } if call.name == "read" => {
                    saw_tool_start = true;
                }
                AgentEvent::ToolCallFinished { result, .. } if result.tool_call_id == "call_1" => {
                    saw_tool_end = true;
                }
                AgentEvent::MessageAdded { .. } => saw_msg_added += 1,
                AgentEvent::TurnEnd { stop_reason, .. } if stop_reason == StopReason::EndTurn => {
                    saw_turn_end = true;
                }
                _ => {}
            }
        }
        assert!(saw_thinking, "expected ThinkingDelta");
        assert!(saw_text, "expected TextDelta");
        assert!(saw_tool_start, "expected ToolCallStarted");
        assert!(saw_tool_end, "expected ToolCallFinished");
        assert!(saw_msg_added >= 4, "expected user + 2 assistant + tool_result messages");
        assert!(saw_turn_end, "expected TurnEnd");

        // Verify messages persisted to SessionStore with usage.
        let stored_msgs = store.load_messages(&session_id).unwrap();
        assert_eq!(stored_msgs.len(), 4);
        assert_eq!(
            stored_msgs[3].usage.as_ref().map(|u| (u.input_tokens, u.output_tokens)),
            Some((150, 30))
        );

        // Turn 2: verify `--session /tmp/pi-sess-42.jsonl` is passed for resume.
        let stop2 = tokio::time::timeout(
            Duration::from_secs(15),
            runtime.run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("Follow up")],
                CancellationToken::new(),
            ),
        )
        .await
        .expect("turn 2 timed out")
        .expect("turn 2 should succeed");
        assert_eq!(stop2, StopReason::EndTurn);

        let recorded_args = std::fs::read_to_string(&args_log).expect("read args log");
        let lines: Vec<&str> = recorded_args.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(!lines[0].contains("--session "));
        assert!(
            lines[1].contains("--session /tmp/pi-sess-42.jsonl"),
            "expected --session resume flag on turn 2, got: {}",
            lines[1]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mock_pi_extension_ui_select_and_confirm_bridging() {
        let dir = make_temp_dir("ti-pi-ui");
        let ui_log = dir.join("ui-responses.log");

        let script = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"prompt"'*)
      printf '%s\n' '{{"id":"ti-prompt-1","type":"response","command":"prompt","success":true,"data":{{"disposition":"started"}}}}'
      printf '%s\n' '{{"type":"extension_ui_request","id":"ui-1","method":"select","title":"Pick env","options":["staging","prod"]}}'
      ;;
    *'"id":"ui-1"'*)
      echo "$line" >> "{ui_log}"
      printf '%s\n' '{{"type":"extension_ui_request","id":"ui-2","method":"confirm","title":"Deploy?","message":"Deploy to staging"}}'
      ;;
    *'"id":"ui-2"'*)
      echo "$line" >> "{ui_log}"
      printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Confirmed!"}}],"stopReason":"stop"}}}}'
      printf '%s\n' '{{"type":"agent_settled","aborted":false}}'
      ;;
  esac
done
"#,
            ui_log = ui_log.display()
        );
        let mock_bin = write_mock_script(&dir, "mock-pi-ui.sh", &script);
        let (_store, runtime, session_id) =
            setup_runtime(&dir, mock_bin.to_string_lossy().to_string());

        let mut rx = runtime.event_sender().subscribe();
        let q_broker = runtime.question_broker().unwrap();
        let a_broker = runtime.approval_broker().unwrap();

        let responder = tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                match ev {
                    AgentEvent::QuestionAsked { request } => {
                        let first_id = request.options[0].id.clone();
                        let _ = q_broker.submit_answer(QuestionAnswer {
                            question_id: request.id,
                            selected_options: vec![first_id],
                            freeform_text: None,
                            declined: false,
                        });
                    }
                    AgentEvent::ApprovalRequested { request } => {
                        let _ = a_broker.submit(&request.id, ApprovalDecision::AllowOnce);
                    }
                    AgentEvent::TurnEnd { .. } => break,
                    _ => {}
                }
            }
        });

        let cfg = AgentRunConfig {
            session_id: session_id.clone(),
            provider_id: RUNTIME_PI.to_string(),
            model_id: "default".to_string(),
            working_dir: dir.clone(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::Ask,
            unattended: false,
            classifier: Default::default(),
            allowed_tools: None,
        };

        let mut history = Vec::new();
        let stop = tokio::time::timeout(
            Duration::from_secs(15),
            runtime.run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("Deploy")],
                CancellationToken::new(),
            ),
        )
        .await
        .expect("turn timed out")
        .expect("turn should succeed");
        assert_eq!(stop, StopReason::EndTurn);
        let _ = responder.await;

        let responses = std::fs::read_to_string(&ui_log).expect("read ui log");
        assert!(responses.contains(r#""id":"ui-1""#) && responses.contains(r#""value":"staging""#));
        assert!(responses.contains(r#""id":"ui-2""#) && responses.contains(r#""confirmed":true"#));
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct InboxTool;

    #[async_trait]
    impl Tool for InboxTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "bot_inbox".to_string(),
                description: "Test inbox tool".to_string(),
                input_schema: json!({"type": "object", "properties": {}}),
            }
        }

        async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
            Ok(ToolResult::text(call.id.clone(), "bot_inbox".to_string(), "ok"))
        }
    }

    /// A mock `pi --mode rpc` that captures its stdin to `stdin.log`, waits `delay` seconds
    /// (a slow MCP startup), records whether the prompt had already arrived by then, optionally
    /// lists the bridged tools like Pi's MCP client (`curl` to the URL in the `-e` extension),
    /// then answers the prompt.
    #[cfg(unix)]
    fn mcp_mock_pi_script(dir: &Path, delay: &str, list_tools: bool) -> String {
        let list = if list_tools {
            r#"URL=$(sed -n 's/.*url: "\(.*\)",/\1/p' "$EXT")
AUTH=$(sed -n 's/.*Authorization: "\(.*\)" }.*/\1/p' "$EXT")
curl -s -X POST -H "Authorization: $AUTH" -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' "$URL" >> "$LOG"
echo >> "$LOG""#
        } else {
            ""
        };
        format!(
            r#"#!/bin/sh
LOG="{dir}/order.log"
STDIN_LOG="{dir}/stdin.log"
prev=""
for a in "$@"; do
  if [ "$prev" = "-e" ]; then EXT="$a"; fi
  prev="$a"
done
# dash (Linux /bin/sh) gives background jobs /dev/null as stdin, even with `<&0`; use a saved fd.
exec 3<&0
cat <&3 > "$STDIN_LOG" &
CAT=$!
sleep {delay}
if grep -q '"type":"prompt"' "$STDIN_LOG"; then echo "prompt_before_list" >> "$LOG"; else echo "no_prompt_before_list" >> "$LOG"; fi
{list}
while ! grep -q '"type":"prompt"' "$STDIN_LOG"; do sleep 0.05; done
echo "prompt_received" >> "$LOG"
printf '%s\n' '{{"id":"ti-prompt-1","type":"response","command":"prompt","success":true,"data":{{"disposition":"started"}}}}'
printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"done"}}],"stopReason":"stop"}}}}'
printf '%s\n' '{{"type":"agent_end","messages":[],"willRetry":false}}'
printf '%s\n' '{{"type":"agent_settled","aborted":false}}'
kill $CAT 2>/dev/null
"#,
            dir = dir.display(),
        )
    }

    #[cfg(unix)]
    async fn run_simple_turn(runtime: &Arc<PiAgentRuntime>, session_id: &str, dir: &Path) -> Result<StopReason> {
        let cfg = AgentRunConfig {
            session_id: session_id.to_string(),
            provider_id: RUNTIME_PI.to_string(),
            model_id: "default".to_string(),
            working_dir: dir.to_path_buf(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::FullAuto,
            unattended: true,
            classifier: Default::default(),
            allowed_tools: None,
        };
        let mut history = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(20),
            runtime.run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("[Bot Inbox Urgent Wake-Up]")],
                CancellationToken::new(),
            ),
        )
        .await
        .expect("turn timed out")
    }

    /// Regression for a scheduled bot turn that ran without `mcp__ti__*` tools: Pi waits only
    /// 10 s for MCP servers once the prompt arrives, so a slow bridge handshake (busy host) made
    /// it run the whole turn with just its builtin tools. The prompt must be held until Pi has
    /// listed the bridged tools.
    #[cfg(unix)]
    #[tokio::test]
    async fn mock_pi_prompt_waits_until_bridged_tools_are_listed() {
        let dir = make_temp_dir("ti-pi-mcp-ready");
        let mock_bin = write_mock_script(&dir, "mock-pi.sh", &mcp_mock_pi_script(&dir, "1", true));
        let (_store, runtime, session_id) = setup_runtime_with_tools(
            &dir,
            mock_bin.to_string_lossy().to_string(),
            None,
            vec![Arc::new(InboxTool)],
        );

        let stop = run_simple_turn(&runtime, &session_id, &dir)
            .await
            .expect("turn succeeds");
        assert_eq!(stop, StopReason::EndTurn);

        let log = std::fs::read_to_string(dir.join("order.log")).expect("order log");
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(
            lines.first().copied(),
            Some("no_prompt_before_list"),
            "prompt was sent before Pi listed the bridged tools: {log}"
        );
        assert!(
            log.contains(r#""name":"bot_inbox""#),
            "mock pi should list the bridged tool: {log}"
        );
        assert_eq!(lines.last().copied(), Some("prompt_received"), "{log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// If Pi never lists the bridged tools the turn still runs (degraded) after the timeout.
    #[cfg(unix)]
    #[tokio::test]
    async fn mock_pi_prompt_is_sent_after_mcp_ready_timeout() {
        let dir = make_temp_dir("ti-pi-mcp-timeout");
        let mock_bin = write_mock_script(&dir, "mock-pi.sh", &mcp_mock_pi_script(&dir, "0", false));
        let (_store, runtime, session_id) = setup_runtime_with_tools(
            &dir,
            mock_bin.to_string_lossy().to_string(),
            None,
            vec![Arc::new(InboxTool)],
        );
        runtime.set_mcp_ready_timeout(Duration::from_millis(300));

        let stop = run_simple_turn(&runtime, &session_id, &dir)
            .await
            .expect("turn succeeds");
        assert_eq!(stop, StopReason::EndTurn);
        let log = std::fs::read_to_string(dir.join("order.log")).expect("order log");
        assert!(log.contains("prompt_received"), "{log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Pi that exits during startup does not hold the turn for the whole MCP wait.
    #[cfg(unix)]
    #[tokio::test]
    async fn mock_pi_exiting_before_listing_tools_fails_fast() {
        let dir = make_temp_dir("ti-pi-mcp-exit");
        let mock_bin = write_mock_script(
            &dir,
            "mock-pi.sh",
            "#!/bin/sh\necho 'boom: bad flag' >&2\nexit 3\n",
        );
        let (_store, runtime, session_id) = setup_runtime_with_tools(
            &dir,
            mock_bin.to_string_lossy().to_string(),
            None,
            vec![Arc::new(InboxTool)],
        );

        let mut rx = runtime.event_sender().subscribe();
        let started = std::time::Instant::now();
        let result = run_simple_turn(&runtime, &session_id, &dir).await;
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "a dead Pi must not wait out the MCP ready timeout ({:?})",
            started.elapsed()
        );
        let err = result.expect_err("a dead Pi must fail the turn").to_string();
        assert!(err.contains("exit code 3") && err.contains("boom: bad flag"), "{err}");
        let mut emitted = None;
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::Error { message, .. } = event {
                emitted = Some(message);
            }
        }
        let emitted = emitted.expect("an Error event is emitted");
        assert!(
            emitted.contains("Pi CLI exited unexpectedly (exit code 3)")
                && emitted.contains("boom: bad flag")
                && !emitted.contains("Broken pipe"),
            "{emitted}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mock_pi_cancellation_kills_subprocess_cleanly() {
        let dir = make_temp_dir("ti-pi-cancel");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"prompt"'*)
      printf '%s\n' '{"id":"ti-prompt-1","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}'
      printf '%s\n' '{"type":"message_update","usage":{},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Working..."}}'
      exec sleep 30
      ;;
  esac
done
"#;
        let mock_bin = write_mock_script(&dir, "mock-pi-slow.sh", script);
        let (_store, runtime, session_id) =
            setup_runtime(&dir, mock_bin.to_string_lossy().to_string());

        let cfg = AgentRunConfig {
            session_id: session_id.clone(),
            provider_id: RUNTIME_PI.to_string(),
            model_id: "default".to_string(),
            working_dir: dir.clone(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::Ask,
            unattended: false,
            classifier: Default::default(),
            allowed_tools: None,
        };

        let cancel = CancellationToken::new();
        let rt_clone = runtime.clone();
        let sid_clone = session_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            rt_clone.cancel_session_resources(&sid_clone).await;
        });

        let mut history = Vec::new();
        let start = std::time::Instant::now();
        let stop = tokio::time::timeout(
            Duration::from_secs(15),
            runtime.run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("Hang forever")],
                cancel,
            ),
        )
        .await
        .expect("cancelled turn timed out")
        .expect("cancelled turn returns Interrupted");
        assert_eq!(stop, StopReason::Interrupted);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "cancellation should terminate subprocess promptly"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "requires locally installed & authenticated `pi` CLI"]
    async fn live_pi_cli_smoke_test() {
        let dir = make_temp_dir("ti-pi-live");
        let (store, runtime, session_id) =
            setup_runtime_with_model(&dir, "pi".to_string(), None);

        let mut rx = runtime.event_sender().subscribe();
        let cfg = AgentRunConfig {
            session_id: session_id.clone(),
            provider_id: RUNTIME_PI.to_string(),
            model_id: "default".to_string(),
            working_dir: dir.clone(),
            system_prompt: Some("Reply concisely in one short sentence.".to_string()),
            max_tokens: None,
            temperature: None,
            thinking_level: Some(ThinkingLevel::Off),
            max_subagents: 0,
            permission_mode: PermissionMode::Plan,
            unattended: true,
            classifier: Default::default(),
            allowed_tools: None,
        };

        let mut history = Vec::new();
        let stop = tokio::time::timeout(
            Duration::from_secs(30),
            runtime.run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("Reply with the exact word PONG and nothing else.")],
                CancellationToken::new(),
            ),
        )
        .await
        .expect("live pi turn timed out")
        .expect("live pi turn should succeed");

        let mut streamed_text = String::new();
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::TextDelta { delta, .. } = ev {
                streamed_text.push_str(&delta);
            }
        }
        let meta = store.get_session(&session_id).unwrap().unwrap();
        println!(
            "live_pi_cli_smoke_test: stop={stop:?}, external_session_id={:?}, streamed={streamed_text:?}",
            meta.external_session_id
        );
        assert_eq!(stop, StopReason::EndTurn);
        assert!(meta.external_session_id.is_some());
        assert!(!streamed_text.trim().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pi_thinking_cli_args_map_all_levels_and_skip_model_suffix() {
        assert!(thinking_cli_args(None, Some("anthropic/claude-sonnet")).is_empty());
        assert_eq!(
            thinking_cli_args(Some(ThinkingLevel::Off), Some("anthropic/claude-sonnet")),
            vec!["--thinking", "off"]
        );
        assert_eq!(
            thinking_cli_args(Some(ThinkingLevel::Low), Some("anthropic/claude-sonnet")),
            vec!["--thinking", "low"]
        );
        assert_eq!(
            thinking_cli_args(Some(ThinkingLevel::Medium), Some("anthropic/claude-sonnet")),
            vec!["--thinking", "medium"]
        );
        assert_eq!(
            thinking_cli_args(Some(ThinkingLevel::High), Some("anthropic/claude-sonnet")),
            vec!["--thinking", "high"]
        );
        // If model already embeds `:<thinking>`, omit redundant `--thinking`.
        assert!(thinking_cli_args(Some(ThinkingLevel::High), Some("sonnet:low")).is_empty());
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    /// R-6: a Pi turn future that is dropped mid-turn (the host aborted it) still ends the
    /// turn: `TurnEnd` is emitted, its registration is removed, and its cancel token fires so
    /// bridged calls/prompts are released. Before, the session showed a turn that never ended.
    #[tokio::test]
    async fn dropped_pi_turn_emits_turn_end_and_unregisters() {
        let dir = make_temp_dir("ti-pi-turn-guard");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"prompt"'*)
      printf '%s\n' '{"id":"ti-prompt-1","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}'
      exec sleep 30
      ;;
  esac
done
"#;
        let mock_bin = write_mock_script(&dir, "mock-pi-guard.sh", script);
        let (_store, runtime, session_id) =
            setup_runtime(&dir, mock_bin.to_string_lossy().to_string());
        let cfg = AgentRunConfig {
            session_id: session_id.clone(),
            provider_id: RUNTIME_PI.to_string(),
            model_id: "default".to_string(),
            working_dir: dir.clone(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::Ask,
            unattended: false,
            classifier: Default::default(),
            allowed_tools: None,
        };
        let mut events = runtime.event_sender().subscribe();
        let outer_cancel = CancellationToken::new();
        let turn = {
            let runtime = runtime.clone();
            let cancel = outer_cancel.clone();
            tokio::spawn(async move {
                let mut history = Vec::new();
                runtime
                    .run_turn_with_messages(
                        &cfg,
                        &mut history,
                        vec![Message::user_text("Hang")],
                        cancel,
                    )
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(AgentEvent::TurnStart { .. }) = events.recv().await {
                    break;
                }
            }
        })
        .await
        .expect("turn started");
        for _ in 0..200 {
            if runtime.active_cancels.contains(&session_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(runtime.active_cancels.contains(&session_id));

        turn.abort();
        let _ = turn.await;

        let end = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(AgentEvent::TurnEnd { session_id: sid, stop_reason }) = events.recv().await
                    && sid == session_id
                {
                    return stop_reason;
                }
            }
        })
        .await
        .expect("dropped turn must still emit TurnEnd");
        assert_eq!(end, StopReason::Error);
        assert!(!runtime.active_cancels.contains(&session_id));
        assert!(
            runtime
                .steer_notifiers
                .lock()
                .expect("steer_notifiers poisoned")
                .is_empty(),
            "dropped turn must remove its steer notifier via RAII guard"
        );
        assert!(!outer_cancel.is_cancelled(), "only the turn's own child token is cancelled");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mock_pi_mid_turn_steer_arrives_before_tool_execution_end() {
        let dir = make_temp_dir("ti-pi-instant-steer");
        let steer_log = dir.join("steer.jsonl");

        // Mock Pi script:
        // 1. On `prompt`, starts a tool call (`tool_execution_start`) and then BLOCKS reading
        //    stdin until it receives a `{"type":"prompt",...,"streamingBehavior":"steer",...}`
        //    command.
        // 2. Only AFTER receiving the steered prompt does it emit `tool_execution_end`, final
        //    assistant message, `agent_end`, and `agent_settled`.
        // If `PiAgentRuntime` waited for `tool_execution_end` before draining and writing the
        // steered prompt, this test would deadlock and time out.
        let script = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"get_state"'*)
      printf '%s\n' '{{"id":"ti-get-state","type":"response","command":"get_state","success":true,"data":{{"sessionFile":"/tmp/pi-steer.jsonl","sessionId":"pi-steer-1"}}}}'
      ;;
    *'"type":"prompt"'*)
      printf '%s\n' '{{"id":"ti-prompt-1","type":"response","command":"prompt","success":true,"data":{{"disposition":"started"}}}}'
      printf '%s\n' '{{"type":"agent_start"}}'
      printf '%s\n' '{{"type":"turn_start"}}'
      printf '%s\n' '{{"type":"message_start","message":{{"role":"assistant","content":[],"stopReason":"pending"}}}}'
      printf '%s\n' '{{"type":"tool_execution_start","toolCallId":"call_slow","toolName":"bash","args":{{"command":"sleep 5"}}}}'
      printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"toolCall","id":"call_slow","name":"bash","arguments":{{"command":"sleep 5"}}}}],"stopReason":"toolUse"}}}}'
      # Block until a mid-turn steered `prompt` command arrives on stdin BEFORE emitting tool_execution_end.
      while IFS= read -r steer_line; do
        case "$steer_line" in
          *'"type":"prompt"'*'"streamingBehavior":"steer"'*|*'"streamingBehavior":"steer"'*'"type":"prompt"'*)
            printf '%s\n' "$steer_line" >> "{steer_log}"
            printf '%s\n' '{{"id":"ti-steer-2","type":"response","command":"prompt","success":true,"data":{{"disposition":"queued"}}}}'
            printf '%s\n' '{{"type":"tool_execution_end","toolCallId":"call_slow","toolName":"bash","result":{{"content":[{{"type":"text","text":"tool done"}}]}},"isError":false}}'
            printf '%s\n' '{{"type":"message_start","message":{{"role":"assistant","content":[],"stopReason":"pending"}}}}'
            printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Got your mid-turn steer!"}}],"stopReason":"stop"}}}}'
            printf '%s\n' '{{"type":"agent_end","messages":[],"willRetry":false}}'
            printf '%s\n' '{{"type":"agent_settled","aborted":false}}'
            break
            ;;
        esac
      done
      ;;
  esac
done
"#,
            steer_log = steer_log.display()
        );
        let mock_bin = write_mock_script(&dir, "mock-pi-steer.sh", &script);
        let (store, runtime, session_id) =
            setup_runtime(&dir, mock_bin.to_string_lossy().to_string());

        let store_for_drain = store.clone();
        runtime.set_pending_messages_drainer(Arc::new(move |sid| {
            store_for_drain.drain_pending_messages(sid).unwrap_or_default()
        }));

        let mut rx = runtime.event_sender().subscribe();
        let store_c = store.clone();
        let sid_c = session_id.clone();
        let rt_c = runtime.clone();
        let steer_task = tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                if let AgentEvent::ToolCallStarted { call, .. } = ev
                    && call.id == "call_slow"
                {
                    let steer_msg = Message::new(
                        Role::User,
                        vec![
                            ContentBlock::Text {
                                text: "Change course right now".to_string(),
                            },
                            ContentBlock::Image(horsie_core::ImageAttachment {
                                id: "img-1".to_string(),
                                media_type: "image/png".to_string(),
                                data_base64: "iVBORw0KGgo=".to_string(),
                                filename: Some("ref.png".to_string()),
                                source_path: None,
                            }),
                        ],
                    );
                    store_c
                        .enqueue_pending_message(&sid_c, &steer_msg)
                        .expect("enqueue pending steer");
                    rt_c.notify_steer(&sid_c);
                    break;
                }
            }
        });

        let cfg = AgentRunConfig {
            session_id: session_id.clone(),
            provider_id: RUNTIME_PI.to_string(),
            model_id: "default".to_string(),
            working_dir: dir.clone(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::Ask,
            unattended: false,
            classifier: Default::default(),
            allowed_tools: None,
        };

        let mut history = Vec::new();
        let stop = tokio::time::timeout(
            Duration::from_secs(10),
            runtime.run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("Run slow tool")],
                CancellationToken::new(),
            ),
        )
        .await
        .expect("turn timed out waiting for instant mid-turn steer before tool_execution_end")
        .expect("turn should succeed");
        steer_task.await.expect("steer task joined");
        assert_eq!(stop, StopReason::EndTurn);

        // Verify exact Pi 1.12.0 RPC steered `prompt` JSON schema (including image attachment).
        let steer_raw = std::fs::read_to_string(&steer_log).expect("steer log written");
        let steer_json: Value = serde_json::from_str(steer_raw.trim()).expect("valid json");
        assert_eq!(steer_json["type"], "prompt");
        assert_eq!(steer_json["streamingBehavior"], "steer");
        assert_eq!(steer_json["message"], "Change course right now");
        assert_eq!(steer_json["images"][0]["type"], "image");
        assert_eq!(steer_json["images"][0]["mimeType"], "image/png");
        assert_eq!(steer_json["images"][0]["data"], "iVBORw0KGgo=");

        // Verify the steered user message was persisted to history.
        assert!(history.iter().any(|m| {
            m.role == Role::User
                && m.content.iter().any(|b| {
                    matches!(b, ContentBlock::Text { text } if text == "Change course right now")
                })
        }));

        // Verify RAII guard removed the steer notifier on turn exit.
        assert!(
            runtime
                .steer_notifiers
                .lock()
                .expect("steer_notifiers poisoned")
                .is_empty()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mock_pi_startup_pending_message_drained_into_initial_prompt() {
        let dir = make_temp_dir("ti-pi-startup-steer");
        let prompt_log = dir.join("prompt.jsonl");

        let script = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"get_state"'*)
      printf '%s\n' '{{"id":"ti-get-state","type":"response","command":"get_state","success":true,"data":{{"sessionFile":"/tmp/pi-startup.jsonl","sessionId":"pi-startup-1"}}}}'
      ;;
    *'"type":"prompt"'*)
      printf '%s\n' "$line" >> "{prompt_log}"
      printf '%s\n' '{{"id":"ti-prompt-1","type":"response","command":"prompt","success":true,"data":{{"disposition":"started"}}}}'
      printf '%s\n' '{{"type":"agent_start"}}'
      printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Handled both!"}}],"stopReason":"stop"}}}}'
      printf '%s\n' '{{"type":"agent_end","messages":[],"willRetry":false}}'
      printf '%s\n' '{{"type":"agent_settled","aborted":false}}'
      ;;
  esac
done
"#,
            prompt_log = prompt_log.display()
        );
        let mock_bin = write_mock_script(&dir, "mock-pi-startup.sh", &script);
        let (store, runtime, session_id) =
            setup_runtime(&dir, mock_bin.to_string_lossy().to_string());

        let store_for_drain = store.clone();
        runtime.set_pending_messages_drainer(Arc::new(move |sid| {
            store_for_drain.drain_pending_messages(sid).unwrap_or_default()
        }));

        // Enqueue a pending message before the turn sends its initial `prompt` command.
        store
            .enqueue_pending_message(&session_id, &Message::user_text("Arrived during startup"))
            .expect("enqueue startup pending");

        let cfg = AgentRunConfig {
            session_id: session_id.clone(),
            provider_id: RUNTIME_PI.to_string(),
            model_id: "default".to_string(),
            working_dir: dir.clone(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::Ask,
            unattended: false,
            classifier: Default::default(),
            allowed_tools: None,
        };

        let mut history = Vec::new();
        let stop = tokio::time::timeout(
            Duration::from_secs(10),
            runtime.run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("Initial message")],
                CancellationToken::new(),
            ),
        )
        .await
        .expect("turn timed out")
        .expect("turn should succeed");
        assert_eq!(stop, StopReason::EndTurn);

        let prompt_raw = std::fs::read_to_string(&prompt_log).expect("prompt log written");
        let prompt_json: Value = serde_json::from_str(prompt_raw.trim()).expect("valid json");
        assert_eq!(prompt_json["type"], "prompt");
        let msg = prompt_json["message"].as_str().unwrap_or("");
        assert!(msg.contains("Initial message"), "got: {msg}");
        assert!(msg.contains("Arrived during startup"), "got: {msg}");
        assert!(
            store.list_pending_messages(&session_id).unwrap().is_empty(),
            "startup pending message should be drained"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mock_pi_steer_races_with_agent_settled_starts_followup_run() {
        let dir = make_temp_dir("ti-pi-steer-settled-race");
        let steer_log = dir.join("steer.jsonl");

        // Mock Pi script reproducing the `steer` vs `agent_settled` race deterministically:
        // 1. On initial `prompt`, emits the first assistant message and waits for the mid-turn
        //    steered `prompt` (`streamingBehavior: "steer"`).
        // 2. Upon receiving `ti-steer-2`, emits the PREVIOUS run's `agent_end` + `agent_settled`
        //    FIRST (simulating Pi settling right as the steered prompt arrives), and THEN responds
        //    to `ti-steer-2` with `disposition: "started"` followed by the follow-up run's
        //    assistant response and its own `agent_settled`.
        // Without tracking in-flight steered prompts, `PiAgentRuntime` would break out on the
        // first `agent_settled`, dropping the steered message and never receiving the answer.
        let script = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"get_state"'*)
      printf '%s\n' '{{"id":"ti-get-state","type":"response","command":"get_state","success":true,"data":{{"sessionFile":"/tmp/pi-race.jsonl","sessionId":"pi-race-1"}}}}'
      ;;
    *'"type":"prompt"'*)
      printf '%s\n' '{{"id":"ti-prompt-1","type":"response","command":"prompt","success":true,"data":{{"disposition":"started"}}}}'
      printf '%s\n' '{{"type":"agent_start"}}'
      printf '%s\n' '{{"type":"message_start","message":{{"role":"assistant","content":[],"stopReason":"pending"}}}}'
      printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"First turn done"}}],"stopReason":"stop"}}}}'
      while IFS= read -r steer_line; do
        case "$steer_line" in
          *'"type":"prompt"'*'"streamingBehavior":"steer"'*|*'"streamingBehavior":"steer"'*'"type":"prompt"'*)
            printf '%s\n' "$steer_line" >> "{steer_log}"
            # Previous run settles right as the steered prompt arrives.
            printf '%s\n' '{{"type":"agent_end","messages":[],"willRetry":false}}'
            printf '%s\n' '{{"type":"agent_settled","aborted":false}}'
            # Pi is now idle (or finished `_isEmittingAgentSettled`) so it starts a follow-up run.
            printf '%s\n' '{{"id":"ti-steer-2","type":"response","command":"prompt","success":true,"data":{{"disposition":"started"}}}}'
            printf '%s\n' '{{"type":"agent_start"}}'
            printf '%s\n' '{{"type":"message_start","message":{{"role":"assistant","content":[],"stopReason":"pending"}}}}'
            printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Answered after race!"}}],"stopReason":"stop"}}}}'
            printf '%s\n' '{{"type":"agent_end","messages":[],"willRetry":false}}'
            printf '%s\n' '{{"type":"agent_settled","aborted":false}}'
            break
            ;;
        esac
      done
      ;;
  esac
done
"#,
            steer_log = steer_log.display()
        );
        let mock_bin = write_mock_script(&dir, "mock-pi-race.sh", &script);
        let (store, runtime, session_id) =
            setup_runtime(&dir, mock_bin.to_string_lossy().to_string());

        let store_for_drain = store.clone();
        runtime.set_pending_messages_drainer(Arc::new(move |sid| {
            store_for_drain.drain_pending_messages(sid).unwrap_or_default()
        }));

        let mut rx = runtime.event_sender().subscribe();
        let store_c = store.clone();
        let sid_c = session_id.clone();
        let rt_c = runtime.clone();
        let steer_task = tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                if let AgentEvent::MessageAdded { message, .. } = ev
                    && message.role == Role::Assistant
                    && message.content.iter().any(|b| {
                        matches!(b, ContentBlock::Text { text } if text == "First turn done")
                    })
                {
                    store_c
                        .enqueue_pending_message(&sid_c, &Message::user_text("Late steer right at settle"))
                        .expect("enqueue pending steer");
                    rt_c.notify_steer(&sid_c);
                    break;
                }
            }
        });

        let cfg = AgentRunConfig {
            session_id: session_id.clone(),
            provider_id: RUNTIME_PI.to_string(),
            model_id: "default".to_string(),
            working_dir: dir.clone(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::Ask,
            unattended: false,
            classifier: Default::default(),
            allowed_tools: None,
        };

        let mut history = Vec::new();
        let stop = tokio::time::timeout(
            Duration::from_secs(10),
            runtime.run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("Initial request")],
                CancellationToken::new(),
            ),
        )
        .await
        .expect("turn timed out during steer vs agent_settled race")
        .expect("turn should succeed");
        steer_task.await.expect("steer task joined");
        assert_eq!(stop, StopReason::EndTurn);

        // Verify steered prompt used `type: "prompt"` with `streamingBehavior: "steer"`.
        let steer_raw = std::fs::read_to_string(&steer_log).expect("steer log written");
        let steer_json: Value = serde_json::from_str(steer_raw.trim()).expect("valid json");
        assert_eq!(steer_json["type"], "prompt");
        assert_eq!(steer_json["streamingBehavior"], "steer");
        assert_eq!(steer_json["message"], "Late steer right at settle");

        // Verify BOTH the steered user message and the follow-up assistant answer are in history.
        assert!(history.iter().any(|m| {
            m.role == Role::User
                && m.content.iter().any(|b| {
                    matches!(b, ContentBlock::Text { text } if text == "Late steer right at settle")
                })
        }));
        assert!(
            history.iter().any(|m| {
                m.role == Role::Assistant
                    && m.content.iter().any(|b| {
                        matches!(b, ContentBlock::Text { text } if text == "Answered after race!")
                    })
            }),
            "steered message must trigger a follow-up run and not be silently dropped on agent_settled"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mock_pi_steer_races_with_agent_settled_error_does_not_hang() {
        let dir = make_temp_dir("ti-pi-steer-settled-err");

        let script = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"get_state"'*)
      printf '%s\n' '{"id":"ti-get-state","type":"response","command":"get_state","success":true,"data":{"sessionFile":"/tmp/pi-race-err.jsonl","sessionId":"pi-race-err-1"}}'
      ;;
    *'"type":"prompt"'*)
      printf '%s\n' '{"id":"ti-prompt-1","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}'
      printf '%s\n' '{"type":"agent_start"}'
      printf '%s\n' '{"type":"message_start","message":{"role":"assistant","content":[],"stopReason":"pending"}}'
      printf '%s\n' '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"First turn done"}],"stopReason":"stop"}}'
      while IFS= read -r steer_line; do
        case "$steer_line" in
          *'"type":"prompt"'*'"streamingBehavior":"steer"'*|*'"streamingBehavior":"steer"'*'"type":"prompt"'*)
            # Previous run settles first, then Pi rejects the steered prompt.
            printf '%s\n' '{"type":"agent_end","messages":[],"willRetry":false}'
            printf '%s\n' '{"type":"agent_settled","aborted":false}'
            printf '%s\n' '{"id":"ti-steer-2","type":"response","command":"prompt","success":false,"error":"Cannot submit a prompt while compaction is in progress."}'
            # Stay open until Rust closes stdin (proving Rust exits on the error response, not EOF).
            while IFS= read -r _; do :; done
            break
            ;;
        esac
      done
      ;;
  esac
done
"#;
        let mock_bin = write_mock_script(&dir, "mock-pi-race-err.sh", script);
        let (store, runtime, session_id) =
            setup_runtime(&dir, mock_bin.to_string_lossy().to_string());

        let store_for_drain = store.clone();
        runtime.set_pending_messages_drainer(Arc::new(move |sid| {
            store_for_drain.drain_pending_messages(sid).unwrap_or_default()
        }));

        let mut rx = runtime.event_sender().subscribe();
        let store_c = store.clone();
        let sid_c = session_id.clone();
        let rt_c = runtime.clone();
        let steer_task = tokio::spawn(async move {
            let mut saw_error = false;
            while let Ok(ev) = rx.recv().await {
                match ev {
                    AgentEvent::MessageAdded { message, .. }
                        if message.role == Role::Assistant
                            && message.content.iter().any(|b| {
                                matches!(b, ContentBlock::Text { text } if text == "First turn done")
                            }) =>
                    {
                        store_c
                            .enqueue_pending_message(&sid_c, &Message::user_text("Steer during compaction"))
                            .expect("enqueue pending steer");
                        rt_c.notify_steer(&sid_c);
                    }
                    AgentEvent::Error { message, .. }
                        if message.contains("compaction is in progress") =>
                    {
                        saw_error = true;
                        break;
                    }
                    _ => {}
                }
            }
            saw_error
        });

        let cfg = AgentRunConfig {
            session_id: session_id.clone(),
            provider_id: RUNTIME_PI.to_string(),
            model_id: "default".to_string(),
            working_dir: dir.clone(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::Ask,
            unattended: false,
            classifier: Default::default(),
            allowed_tools: None,
        };

        let mut history = Vec::new();
        let stop = tokio::time::timeout(
            Duration::from_secs(3),
            runtime.run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("Initial request")],
                CancellationToken::new(),
            ),
        )
        .await
        .expect("turn must not hang when steered prompt errors after agent_settled")
        .expect("turn should return StopReason::Error");
        assert_eq!(stop, StopReason::Error);
        assert!(steer_task.await.expect("steer task joined"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
