use crate::claude_code_gate::{ClaudeCodeGatePluginDir, ClaudeCodePreToolUseGate};
use crate::cli_probe::{
    CLI_PROBE_TIMEOUT, discover_local_claude_models, parse_claude_version, resolve_cli_binary,
    run_cli_capture, version_check_failed_message,
};
use crate::mcp_bridge::{BridgePolicy, LocalMcpBridge, prepare_bridge_context};
use crate::plugins::{EphemeralPluginDir, materialize_ephemeral_plugins_for_session};
use crate::session_store::SessionStore;
use crate::warm_pool::{ActiveTurns, WarmPool};
use async_trait::async_trait;
use chrono::Utc;
use horsie_core::{
    Agent, AgentError, AgentEvent, AgentRunConfig, AgentRuntime, ApprovalBroker, ApprovalDecision,
    ApprovalRequest, ContentBlock, ExtensionHost, ExternalAgentConfig, Message,
    PendingMessagesDrainer, PermissionMode, PolicyDecisionSource, QuestionAnswer, QuestionBroker,
    QuestionOption, QuestionRequest, RUNTIME_CLAUDE_CODE, Result, Role, RuntimeCapabilities,
    RuntimeInfo, RuntimeProbeInfo, StopReason, ThinkingLevel, ToolCall, ToolContext, ToolResult,
    UNATTENDED_QUESTION_REFUSAL, Usage, new_id,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Live resolver for `ExternalAgentsConfig.claude_code` so Settings changes take effect immediately.
pub type ExternalAgentConfigResolver = Arc<dyn Fn() -> ExternalAgentConfig + Send + Sync>;

/// What happened to a CLI kept alive between turns (see [`ClaudeCodeRuntime::set_parked_cli_handler`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParkedCliEvent {
    /// It started work on its own (e.g. a background task finished): the host should run a turn
    /// with no messages to take it, within the wake-up grace period.
    Woke,
    /// It idled past `background_task_timeout_secs` and was killed.
    TimedOut {
        idle: Duration,
        background_tasks: usize,
    },
    /// It exited on its own while parked.
    Exited {
        code: Option<i32>,
        background_tasks: usize,
    },
    /// It woke up, but no turn took it within the wake-up grace period, so it was killed.
    Unclaimed { background_tasks: usize },
}

/// Called with [`ParkedCliEvent`]s for a session. Must not block.
pub type ParkedCliHandler = Arc<dyn Fn(&str, ParkedCliEvent) + Send + Sync>;

/// How long a woken CLI waits for a turn to take it before it's killed.
const WOKEN_GRACE: Duration = Duration::from_secs(60);
/// How long the CLI may sit idle without echoing a message Ti wrote before the turn ends anyway.
const UNECHOED_IDLE_LIMIT: Duration = Duration::from_secs(10 * 60);
/// Default MCP tool and idle timeout (10 minutes) matching the interactive approval window so
/// confirmation-gated Horsie MCP calls do not time out after Claude Code's 60s tool timeout or
/// 300s idle timeout defaults.
const DEFAULT_MCP_TOOL_TIMEOUT_MS: &str = "600000";

/// Windows: Claude Code may only start (or resume) with a trusted Git Bash. Without one it
/// would find some bash itself, maybe a per-user install an agent could replace, and run the
/// Horsie gate hook through it, turning the gate off (#HorsieDev/214 B1). No-op elsewhere.
pub(crate) fn windows_git_bash_preflight() -> Result<()> {
    match horsie_core::git_bash::shell_unavailable_reason() {
        Some(reason) => Err(AgentError::Provider(format!(
            "Claude Code can't start: {reason}. (Horsie refuses to run Claude Code on Windows without a trusted Git Bash, because the security gate runs through it.)"
        ))),
        None => Ok(()),
    }
}

fn apply_mcp_tool_timeout_env(
    cmd: &mut Command,
    existing_timeout: Option<&std::ffi::OsStr>,
    existing_idle_timeout: Option<&std::ffi::OsStr>,
) {
    if existing_timeout.is_none() {
        cmd.env("MCP_TOOL_TIMEOUT", DEFAULT_MCP_TOOL_TIMEOUT_MS);
    }
    if existing_idle_timeout.is_none() {
        cmd.env(
            "CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT",
            DEFAULT_MCP_TOOL_TIMEOUT_MS,
        );
    }
}

/// Keep-alive timings; fields so tests can shorten them.
struct KeepAliveTimings {
    woken_grace: Duration,
    unechoed_idle_limit: Duration,
}

/// External [`AgentRuntime`] backed by the locally installed `claude` CLI (`stream-json`).
pub struct ClaudeCodeRuntime {
    store: Arc<SessionStore>,
    /// Confirms always-ask bridged calls ([`horsie_core::Tool::confirmation_required`]).
    agent: Arc<Agent>,
    extensions: Arc<ExtensionHost>,
    question_broker: Arc<QuestionBroker>,
    approval_broker: Arc<ApprovalBroker>,
    config_resolver: ExternalAgentConfigResolver,
    pending_messages_drainer: RwLock<Option<PendingMessagesDrainer>>,
    events: broadcast::Sender<AgentEvent>,
    active_cancels: ActiveTurns,
    /// CLIs kept alive between turns because background tasks are still running.
    parked: WarmPool<ParkedCli>,
    parked_handler: RwLock<Option<ParkedCliHandler>>,
    timings: Mutex<KeepAliveTimings>,
    me: Weak<Self>,
}

impl ClaudeCodeRuntime {
    pub fn new(
        store: Arc<SessionStore>,
        agent: Arc<Agent>,
        config_resolver: ExternalAgentConfigResolver,
    ) -> Arc<Self> {
        let (events, _) = broadcast::channel(2048);
        Arc::new_cyclic(|me| Self {
            store,
            agent: agent.clone(),
            extensions: agent.extensions.clone(),
            question_broker: agent.question_broker.clone(),
            approval_broker: agent.approval_broker.clone(),
            config_resolver,
            pending_messages_drainer: RwLock::new(None),
            events,
            active_cancels: ActiveTurns::new(),
            parked: WarmPool::new(),
            parked_handler: RwLock::new(None),
            timings: Mutex::new(KeepAliveTimings {
                woken_grace: WOKEN_GRACE,
                unechoed_idle_limit: UNECHOED_IDLE_LIMIT,
            }),
            me: me.clone(),
        })
    }

    pub fn set_pending_messages_drainer(&self, drainer: PendingMessagesDrainer) {
        let mut guard = self
            .pending_messages_drainer
            .write()
            .expect("pending messages drainer lock poisoned");
        *guard = Some(drainer);
    }

    pub fn set_parked_cli_handler(&self, handler: ParkedCliHandler) {
        *self
            .parked_handler
            .write()
            .expect("parked handler lock poisoned") = Some(handler);
    }

    /// Synchronously invalidates and claims the session's kept-alive CLI, if any, so callers
    /// can atomically flip `is_parked(session_id)` to `false` and stop the parked watcher before
    /// asynchronously killing the CLI via [`ParkedCliDiscard::kill`].
    pub fn take_parked_for_discard(&self, session_id: &str) -> Option<ParkedCliDiscard> {
        let slot = self.parked.invalidate(session_id)?;
        // Cancel the watcher synchronously so it takes its `stop.cancelled()` branch instead of
        // emitting a racing `Exited`/`TimedOut` event before `ParkedCliDiscard::kill` runs.
        slot.value.stop.cancel();
        Some(ParkedCliDiscard(slot.value))
    }

    /// Kills the session's kept-alive CLI, if any (e.g. its target or model changed), and
    /// invalidates the session in the pool so a turn that is finishing right now can't park
    /// its CLI after this (see [`WarmPool::invalidate`]).
    pub async fn discard_parked(&self, session_id: &str) {
        if let Some(discard) = self.take_parked_for_discard(session_id) {
            discard.kill().await;
        }
    }

    /// True while a kept-alive CLI is parked waiting on background tasks for `session_id`.
    pub fn is_parked(&self, session_id: &str) -> bool {
        self.parked.contains(session_id)
    }

    /// Keeps `cli` alive after its turn, watched until it wakes up, exits, or idles past
    /// `max_idle`. Refused (the CLI is handed back for the caller to kill) when the session was
    /// cancelled or discarded since the turn started (`turn_epoch`), or the turn's own cancel
    /// token fired: both are checked under the pool lock, so a concurrent cancel either sees
    /// the parked CLI or makes the park fail.
    #[allow(clippy::too_many_arguments)]
    fn park(
        &self,
        session_id: &str,
        cli: LiveCli,
        config: &AgentRunConfig,
        history: &[Message],
        max_idle: Duration,
        turn_epoch: u64,
        turn_cancel: &CancellationToken,
    ) -> std::result::Result<(), LiveCli> {
        let woken_grace = self.timings.lock().expect("timings poisoned").woken_grace;
        let me = self.me.clone();
        let sid = session_id.to_string();
        let parked_cfg = AgentRunConfig {
            unattended: true,
            ..config.clone()
        };
        self.parked
            .park(
                session_id,
                turn_epoch,
                || !turn_cancel.is_cancelled(),
                cli,
                |cli, generation| {
                    // While parked, bridged calls are unattended and cancelled only by the
                    // bridge's own shutdown; the next turn takes over with `set_turn_*`.
                    if let Some(bridge) = &cli.mcp_bridge {
                        bridge.set_turn_with_history(&parked_cfg, &CancellationToken::new(), history);
                    }
                    let stop = CancellationToken::new();
                    let woken = Arc::new(AtomicBool::new(false));
                    // Spawned under the pool lock, so the entry exists before the watcher can
                    // look for it.
                    let task = tokio::spawn(watch_parked_cli(
                        me,
                        sid,
                        generation,
                        cli,
                        ParkedWatch {
                            stop: stop.clone(),
                            woken: woken.clone(),
                            max_idle,
                            woken_grace,
                        },
                    ));
                    ParkedCli { stop, task, woken }
                },
            )
            .map(|_| ())
    }

    /// Takes the session's kept-alive CLI only if it woke up; a CLI still waiting on its
    /// background tasks stays parked.
    async fn take_woken_parked(&self, session_id: &str) -> Option<LiveCli> {
        let slot = self
            .parked
            .take_if(session_id, |p| p.woken.load(Ordering::SeqCst))?;
        slot.value.stop().await
    }

    /// Takes the session's kept-alive CLI, if it's still running.
    async fn take_parked(&self, session_id: &str) -> Option<LiveCli> {
        self.parked.take(session_id)?.value.stop().await
    }

    /// Called by a watcher that is done with its CLI: removes the pool entry only if it is
    /// still the one that watcher was parked under, never a newer CLI of the same session.
    fn forget_parked(&self, session_id: &str, generation: u64) {
        self.parked.remove_if_generation(session_id, generation);
    }

    fn notify_parked(&self, session_id: &str, event: ParkedCliEvent) {
        let handler = self
            .parked_handler
            .read()
            .expect("parked handler lock poisoned")
            .clone();
        match handler {
            Some(h) => h(session_id, event),
            None => tracing::warn!(
                session_id,
                ?event,
                "no handler for a parked claude CLI event"
            ),
        }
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

    /// Starts a `claude` process for `session_id`, with Ti's MCP bridge and session flags.
    async fn spawn_cli(
        &self,
        config: &AgentRunConfig,
        ext_cfg: &ExternalAgentConfig,
        session_id: &str,
        prior_history: &[Message],
        turn_cancel: &CancellationToken,
    ) -> Result<LiveCli> {
        windows_git_bash_preflight()?;
        // Prepare space/bot-scoped system prompt & Horsie workspace/bot tools via ExtensionHost hooks.
        let prepared = prepare_bridge_context(
            &self.extensions,
            session_id,
            config.system_prompt.clone(),
            config.allowed_tools.as_deref(),
        )
        .await?;

        let tool_ctx = ToolContext {
            session_id: session_id.to_string(),
            working_dir: config.working_dir.clone(),
            cancel: turn_cancel.clone(),
            question_broker: self.question_broker.clone(),
            events: self.events.clone(),
            subagent_executor: None,
        };

        // Always start `LocalMcpBridge` with a Ti-managed `PreToolUse` security gate so
        // maintainer read-only boundaries and `<data_dir>` write protection are enforced inside
        // Claude Code CLI (including in `FullAuto` / `bypassPermissions`).
        //
        // When `prepared.bridge_tools` is non-empty, the same bridge also serves Ti's MCP tools
        // (`mcp__ti__*`), which are pre-allowed via `--allowedTools` and authorized inside the
        // bridge by Ti's full `BridgePolicy`.
        let gate_dir_path = ClaudeCodeGatePluginDir::allocate_path();
        let gate = Arc::new(ClaudeCodePreToolUseGate::new(
            self.store.clone(),
            self.approval_broker.clone(),
            self.events.clone(),
            session_id.to_string(),
            gate_dir_path.clone(),
        ));
        let policy = BridgePolicy::new(
            self.agent.clone(),
            config.clone(),
            prior_history.to_vec(),
        );
        let bridge =
            LocalMcpBridge::start_with_gate(prepared.bridge_tools, tool_ctx, Some(policy), Some(gate))
                .await?;
        let gate_plugin_dir =
            ClaudeCodeGatePluginDir::create_at(gate_dir_path, &bridge.gate_url(), bridge.gate_token())?;
        let mcp_bridge = Some(bridge);

        // Resolve binary path, model, existing external_session_id, memory dirs, plugin dirs.
        let binary = resolve_cli_binary(&ext_cfg.binary_path, "claude")
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                if ext_cfg.binary_path.trim().is_empty() {
                    "claude".to_string()
                } else {
                    ext_cfg.binary_path.trim().to_string()
                }
            });
        let model = self.resolve_model(config, ext_cfg);
        let existing_external_id = self
            .store
            .get_session(session_id)
            .ok()
            .flatten()
            .and_then(|s| s.external_session_id)
            .filter(|s| !s.trim().is_empty());

        let mut cmd = Command::new(&binary);
        cmd.current_dir(&config.working_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Read per spawn so a fresh sign-in applies without a restart.
        if let Some(token) = crate::claude_code_auth::load_token(self.store.data_dir()) {
            cmd.env(crate::claude_code_auth::CLAUDE_CODE_OAUTH_TOKEN_ENV, token);
        }

        // Emits `system/session_state_changed`, the CLI's own "turn is over" signal; a `result`
        // alone doesn't mean idle while background tasks or queued input remain. Undocumented;
        // first seen in Claude Code 2.1.325 (older CLIs ignore it, see `IdleTracker`).
        cmd.env("CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS", "1");
        // Windows: Claude Code runs Bash and the gate hook through Git Bash. Always point it at
        // the trusted, protected install, overriding any inherited value: otherwise it would
        // find a per-user bash itself, one an agent could replace (#HorsieDev/214 B1).
        if let Some(git_bash) = horsie_core::git_bash::git_bash() {
            cmd.env(horsie_core::git_bash::GIT_BASH_PATH_ENV, &git_bash.bash);
        }
        apply_mcp_tool_timeout_env(
            &mut cmd,
            std::env::var_os("MCP_TOOL_TIMEOUT").as_deref(),
            std::env::var_os("CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT").as_deref(),
        );

        cmd.arg("-p")
            .arg("--output-format")
            .arg("stream-json")
            .arg("--input-format")
            .arg("stream-json")
            .arg("--verbose")
            .arg("--include-partial-messages")
            // Echoes each stdin message (`isReplay`) once the CLI takes it, so an `idle` that
            // races a just-written message isn't mistaken for the end of the turn.
            .arg("--replay-user-messages");

        if let Some(ref m) = model {
            cmd.arg("--model").arg(m);
        }
        let effective_thinking = config.thinking_level.or(ext_cfg.default_thinking_level);
        for arg in thinking_cli_args(effective_thinking) {
            cmd.arg(arg);
        }
        if let Some(ref ext_id) = existing_external_id {
            cmd.arg("--resume").arg(ext_id);
        }
        let mut system_prompt = prepared.system_prompt.clone();
        if existing_external_id.is_none()
            && let Some(handoff) = crate::agy::format_prior_history_handoff(prior_history)
        {
            system_prompt = Some(match system_prompt.filter(|s| !s.trim().is_empty()) {
                Some(sp) => format!("{sp}\n\n{handoff}"),
                None => handoff,
            });
        }
        if let Some(ref sp) = system_prompt
            && !sp.trim().is_empty()
        {
            cmd.arg("--append-system-prompt").arg(sp);
        }
        for dir in self.collect_additional_dirs(session_id) {
            cmd.arg("--add-dir").arg(dir);
        }
        cmd.arg("--plugin-dir").arg(gate_plugin_dir.path());
        let ephemeral_plugin_dir =
            materialize_ephemeral_plugins_for_session(&self.store, session_id)?;
        if let Some(ref ephemeral) = ephemeral_plugin_dir {
            for plugin_dir in ephemeral.bundle_dirs() {
                cmd.arg("--plugin-dir").arg(plugin_dir);
            }
        }
        if let Some(ref bridge) = mcp_bridge
            && !bridge.tool_names().is_empty()
        {
            cmd.arg("--mcp-config").arg(bridge.config_path());
            if let Some(allowed) = bridge_allowed_tools(bridge.tool_names()) {
                cmd.arg("--allowedTools").arg(allowed);
            }
        }

        let perm_mode = map_permission_mode(config.permission_mode, config.unattended);
        cmd.arg("--permission-mode").arg(perm_mode);

        for arg in &ext_cfg.extra_args {
            let trimmed = arg.trim();
            if !trimmed.is_empty() {
                cmd.arg(trimmed);
            }
        }

        let mut child = cmd.spawn().map_err(|err| {
            AgentError::Provider(format!(
                "Failed to spawn Claude Code CLI ('{binary}'): {err}. Check Settings → Models → External Agents."
            ))
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AgentError::Provider("failed to capture claude stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AgentError::Provider("failed to capture claude stdout".into()))?;
        let stderr = child.stderr.take();

        // Drain stderr concurrently so the child never blocks on stderr pipe buffer.
        let stderr_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stderr_buf = stderr_lines.clone();
        let stderr_task = tokio::spawn(async move {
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

        Ok(LiveCli {
            child,
            stdin,
            stdout: BufReader::new(stdout).lines(),
            buffered: VecDeque::new(),
            stderr_lines,
            stderr_task,
            mcp_bridge,
            _gate_plugin_dir: Some(gate_plugin_dir),
            _ephemeral_plugin_dir: ephemeral_plugin_dir,
            tool_names_by_id: HashMap::new(),
            external_id: existing_external_id,
            idle: IdleTracker::default(),
        })
    }

    fn resolve_model(&self, config: &AgentRunConfig, ext_cfg: &ExternalAgentConfig) -> Option<String> {
        let from_run = config.model_id.trim();
        if !from_run.is_empty() && from_run != "default" && from_run != RUNTIME_CLAUDE_CODE {
            return Some(from_run.to_string());
        }
        if let Ok(Some(meta)) = self.store.get_session(&config.session_id)
            && let horsie_core::AgentTarget::ClaudeCode { model: Some(m) } = meta.target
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

    fn collect_additional_dirs(&self, session_id: &str) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        let mut seen = HashSet::new();

        if !session_id.is_empty()
            && !session_id.contains('/')
            && !session_id.contains('\\')
            && !session_id.contains("..")
        {
            let session_attachments = self.store.session_attachments_dir(session_id);
            let _ = std::fs::create_dir_all(&session_attachments);
            if session_attachments.is_dir() && seen.insert(session_attachments.clone()) {
                dirs.push(session_attachments);
            }
        }

        dirs
    }
}

#[derive(Default)]
struct PendingAssistantMessage {
    api_message_id: Option<String>,
    blocks: Vec<ContentBlock>,
    seen_tool_ids: HashSet<String>,
    usage: Option<Usage>,
}

impl PendingAssistantMessage {
    fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    fn into_message(self) -> Message {
        Message {
            id: new_id(),
            role: Role::Assistant,
            content: self.blocks,
            created_at: Utc::now(),
            usage: self.usage,
            stop_reason: None,
            provider_meta: BTreeMap::new(),
            origin: None,
        }
    }
}

#[async_trait]
impl AgentRuntime for ClaudeCodeRuntime {
    fn id(&self) -> &str {
        RUNTIME_CLAUDE_CODE
    }

    fn info(&self) -> RuntimeInfo {
        RuntimeInfo {
            id: RUNTIME_CLAUDE_CODE.to_string(),
            name: "Claude Code".to_string(),
            description:
                "External Claude Code CLI runtime with streaming NDJSON, session resume, AskUserQuestion bridging, and Local Horsie MCP Tool Bridge."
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
        let (discovered_models, settings_default) = discover_local_claude_models();
        let default_model = ext_cfg
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(settings_default)
            .or_else(|| Some("sonnet".to_string()));

        let Some(binary_path) = resolve_cli_binary(&ext_cfg.binary_path, "claude") else {
            return RuntimeProbeInfo {
                runtime_id: RUNTIME_CLAUDE_CODE.to_string(),
                available: false,
                resolved_binary_path: None,
                version: None,
                discovered_models,
                default_model,
                error: Some(
                    "Claude Code CLI ('claude') not found in PATH or common install locations."
                        .to_string(),
                ),
            };
        };

        let resolved_str = binary_path.to_string_lossy().into_owned();
        match run_cli_capture(&binary_path, &["--version"], CLI_PROBE_TIMEOUT).await {
            Ok(out) => RuntimeProbeInfo {
                runtime_id: RUNTIME_CLAUDE_CODE.to_string(),
                available: true,
                resolved_binary_path: Some(resolved_str),
                version: parse_claude_version(&out),
                discovered_models,
                default_model,
                error: None,
            },
            Err(err) => RuntimeProbeInfo {
                runtime_id: RUNTIME_CLAUDE_CODE.to_string(),
                available: false,
                resolved_binary_path: Some(resolved_str),
                version: None,
                discovered_models,
                default_model,
                error: Some(version_check_failed_message("claude", &binary_path, &err)),
            },
        }
    }

    async fn cancel_session_resources(&self, session_id: &str) {
        self.active_cancels.cancel(session_id);
        self.question_broker.cancel_session(session_id);
        self.approval_broker.cancel_session(session_id);
        self.discard_parked(session_id).await;
    }

    async fn shutdown(&self) {
        for session_id in self.parked.keys() {
            self.discard_parked(&session_id).await;
        }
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
                "Claude Code external runtime is disabled. Enable it in Settings → Models → External Agents."
                    .to_string();
            self.emit(AgentEvent::Error {
                session_id: session_id.clone(),
                message: msg.clone(),
            })
            .await;
            return Err(AgentError::Provider(msg));
        }

        // Captured before anything else: a cancel/discard after this point bumps the epoch and
        // forbids this turn from parking its CLI.
        let turn_epoch = self.parked.epoch(&session_id);
        // A CLI kept alive with background tasks takes the next turn: a user message goes to
        // its stdin, and a wake-up turn (no message) reads what it does on its own.
        // A turn with no messages only takes a CLI that woke up; otherwise nothing runs.
        let parked = if user_messages.is_empty() {
            self.take_woken_parked(&session_id).await
        } else {
            self.take_parked(&session_id).await
        };
        if parked.is_none() && user_messages.is_empty() {
            return Err(AgentError::NoTurn);
        }
        let unechoed_idle_limit = self
            .timings
            .lock()
            .expect("timings poisoned")
            .unechoed_idle_limit;

        let turn_cancel = cancel.child_token();
        let _cancel_guard = self.active_cancels.register(&session_id, turn_cancel.clone());

        self.emit(AgentEvent::TurnStart {
            session_id: session_id.clone(),
        })
        .await;

        let prior_history_len = history.len();
        // Persist and emit incoming user messages.
        for user_msg in &user_messages {
            self.append_and_persist_message(&session_id, history, user_msg.clone())
                .await;
        }

        let mut cli = match parked {
            Some(cli) => {
                // Bridged calls from here on belong to this turn (attended or not, its mode).
                if let Some(bridge) = &cli.mcp_bridge {
                    bridge.set_turn_with_history(config, &turn_cancel, &history[..prior_history_len]);
                }
                cli
            }
            None => match self
                .spawn_cli(
                    config,
                    &ext_cfg,
                    &session_id,
                    &history[..prior_history_len],
                    &turn_cancel,
                )
                .await
            {
                Ok(cli) => cli,
                Err(err) => {
                    self.emit(AgentEvent::Error {
                        session_id: session_id.clone(),
                        message: err.to_string(),
                    })
                    .await;
                    self.emit(AgentEvent::TurnEnd {
                        session_id: session_id.clone(),
                        stop_reason: StopReason::Error,
                    })
                    .await;
                    return Err(err);
                }
            },
        };

        if !user_messages.is_empty()
            && let Err(err) = cli.send_user_messages(&user_messages).await
        {
            let msg = format!("Failed to write prompt to Claude Code stdin: {err}");
            cli.kill().await;
            self.emit(AgentEvent::Error {
                session_id: session_id.clone(),
                message: msg.clone(),
            })
            .await;
            self.emit(AgentEvent::TurnEnd {
                session_id: session_id.clone(),
                stop_reason: StopReason::Error,
            })
            .await;
            return Err(AgentError::Provider(msg));
        }

        let mut pending_assistant: Option<PendingAssistantMessage> = None;
        let mut saw_stream_deltas_for_msg = false;
        let mut emitted_any_assistant_msg = false;
        let mut got_result = false;
        let mut final_stop_reason = StopReason::EndTurn;
        // Any error `result` makes the whole turn an error, even if a later one succeeds.
        let mut turn_had_error = false;
        let mut interrupted = false;
        let mut park = false;
        let LiveCli {
            stdin,
            stdout: stdout_lines,
            buffered,
            mcp_bridge,
            tool_names_by_id,
            external_id: persisted_external_id,
            idle: idle_tracker,
            ..
        } = &mut cli;
        // When the CLI went idle while a message Ti wrote was still unechoed.
        let mut stuck_since: Option<tokio::time::Instant> = None;

        loop {
            if idle_tracker.waiting_on_echo() {
                if stuck_since.is_none() {
                    tracing::warn!(
                        session_id = %session_id,
                        unechoed = idle_tracker.unechoed,
                        "claude CLI is idle but hasn't echoed every message Ti wrote"
                    );
                    stuck_since = Some(tokio::time::Instant::now());
                }
            } else {
                stuck_since = None;
            }
            let stuck_deadline = stuck_since.map(|t| t + unechoed_idle_limit);
            let next_line = if let Some(line) = buffered.pop_front() {
                line
            } else {
                tokio::select! {
                _ = turn_cancel.cancelled() => {
                    interrupted = true;
                    break;
                }
                // Missing echoes would otherwise keep the turn open forever.
                _ = tokio::time::sleep_until(stuck_deadline.unwrap_or_else(tokio::time::Instant::now)),
                    if stuck_deadline.is_some() =>
                {
                    let unechoed = idle_tracker.unechoed;
                    self.emit(AgentEvent::Error {
                        session_id: session_id.clone(),
                        message: format!(
                            "Claude Code stayed idle for {} without confirming {unechoed} message{} Horsie sent; ending the turn.",
                            format_duration(unechoed_idle_limit),
                            if unechoed == 1 { "" } else { "s" },
                        ),
                    })
                    .await;
                    idle_tracker.unechoed = 0;
                    park = idle_tracker.background_tasks > 0;
                    break;
                }
                res = stdout_lines.next_line() => {
                    match res {
                        Ok(Some(line)) => line,
                        Ok(None) => break,
                        Err(err) => {
                            tracing::warn!(session_id = %session_id, error = %err, "error reading claude stdout");
                            break;
                        }
                    }
                }
                }
            };

            let trimmed = next_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let event: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(_) => {
                    tracing::debug!(session_id = %session_id, line = %trimmed, "ignoring non-JSON claude stdout line");
                    continue;
                }
            };

            // Capture session_id whenever emitted so `--resume` works on subsequent turns.
            if let Some(ext_sid) = event
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                && persisted_external_id.as_deref() != Some(ext_sid)
            {
                *persisted_external_id = Some(ext_sid.to_string());
                let _ = self
                    .store
                    .set_session_external_id(&session_id, Some(ext_sid));
            }

            let ev_type = event.get("type").and_then(Value::as_str).unwrap_or("");
            match ev_type {
                "system" => {
                    // `init` session_id already persisted above.
                    if idle_tracker.observe(&event) {
                        // Messages queued in Ti go to the CLI before the turn can end.
                        let steered = self.drain_pending_messages(&session_id);
                        if !steered.is_empty() {
                            for m in &steered {
                                self.append_and_persist_message(&session_id, history, m.clone())
                                    .await;
                            }
                            if write_user_messages(stdin, idle_tracker, &steered)
                                .await
                                .is_ok()
                            {
                                continue;
                            }
                        }
                        // Background tasks left: keep the CLI alive and end this Ti turn.
                        park = idle_tracker.background_tasks > 0;
                        break;
                    }
                }
                "stream_event" => {
                    if let Some(inner) = event.get("event") {
                        let inner_type = inner.get("type").and_then(Value::as_str).unwrap_or("");
                        match inner_type {
                            "message_start" => {
                                saw_stream_deltas_for_msg = false;
                            }
                            "content_block_delta" => {
                                if let Some(delta) = inner.get("delta") {
                                    let delta_type =
                                        delta.get("type").and_then(Value::as_str).unwrap_or("");
                                    if delta_type == "text_delta"
                                        && let Some(text) =
                                            delta.get("text").and_then(Value::as_str)
                                        && !text.is_empty()
                                    {
                                        saw_stream_deltas_for_msg = true;
                                        self.emit(AgentEvent::TextDelta {
                                            session_id: session_id.clone(),
                                            delta: text.to_string(),
                                        })
                                        .await;
                                    } else if delta_type == "thinking_delta"
                                        && let Some(thinking) =
                                            delta.get("thinking").and_then(Value::as_str)
                                        && !thinking.is_empty()
                                    {
                                        saw_stream_deltas_for_msg = true;
                                        self.emit(AgentEvent::ThinkingDelta {
                                            session_id: session_id.clone(),
                                            delta: thinking.to_string(),
                                        })
                                        .await;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "assistant" => {
                    let Some(msg_obj) = event.get("message") else {
                        continue;
                    };
                    let api_msg_id = msg_obj
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_string);

                    // If a new API message started, flush the previous pending assistant message.
                    let should_flush = pending_assistant.as_ref().is_some_and(|p| {
                        p.api_message_id.is_some()
                            && api_msg_id.is_some()
                            && p.api_message_id != api_msg_id
                    });
                    if should_flush
                        && let Some(prev) = pending_assistant.take()
                        && !prev.is_empty()
                    {
                        emitted_any_assistant_msg = true;
                        self.append_and_persist_message(&session_id, history, prev.into_message())
                            .await;
                    }

                    let pending = pending_assistant.get_or_insert_with(|| PendingAssistantMessage {
                        api_message_id: api_msg_id.clone(),
                        ..Default::default()
                    });
                    if pending.api_message_id.is_none() {
                        pending.api_message_id = api_msg_id;
                    }
                    if let Some(usage) = parse_usage(msg_obj.get("usage")) {
                        pending.usage = Some(usage);
                    }

                    if let Some(content_arr) = msg_obj.get("content").and_then(Value::as_array) {
                        for block in content_arr {
                            let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                            match btype {
                                "thinking" => {
                                    if let Some(text) =
                                        block.get("thinking").and_then(Value::as_str)
                                        && !text.is_empty()
                                    {
                                        if !saw_stream_deltas_for_msg {
                                            self.emit(AgentEvent::ThinkingDelta {
                                                session_id: session_id.clone(),
                                                delta: text.to_string(),
                                            })
                                            .await;
                                        }
                                        pending.blocks.push(ContentBlock::Thinking {
                                            text: text.to_string(),
                                            signature: block
                                                .get("signature")
                                                .and_then(Value::as_str)
                                                .map(str::to_string),
                                        });
                                    }
                                }
                                "text" => {
                                    if let Some(text) = block.get("text").and_then(Value::as_str)
                                        && !text.is_empty()
                                    {
                                        if !saw_stream_deltas_for_msg {
                                            self.emit(AgentEvent::TextDelta {
                                                session_id: session_id.clone(),
                                                delta: text.to_string(),
                                            })
                                            .await;
                                        }
                                        pending.blocks.push(ContentBlock::Text {
                                            text: text.to_string(),
                                        });
                                    }
                                }
                                "tool_use" => {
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
                                        .get("input")
                                        .cloned()
                                        .unwrap_or_else(|| json!({}));

                                    if pending.seen_tool_ids.insert(id.clone()) {
                                        tool_names_by_id.insert(id.clone(), name.clone());
                                        let call = ToolCall {
                                            id,
                                            name,
                                            arguments,
                                            provider_meta: BTreeMap::new(),
                                        };
                                        self.emit(AgentEvent::ToolCallStarted {
                                            session_id: session_id.clone(),
                                            call: call.clone(),
                                        })
                                        .await;
                                        pending.blocks.push(ContentBlock::ToolCall(call));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    saw_stream_deltas_for_msg = false;
                }
                "user" => {
                    // Echo of a message Ti wrote (`--replay-user-messages`): already persisted.
                    if event.get("isReplay").and_then(Value::as_bool) == Some(true) {
                        idle_tracker.note_replay();
                        continue;
                    }
                    // Flush any pending assistant message before tool results.
                    if let Some(prev) = pending_assistant.take()
                        && !prev.is_empty()
                    {
                        emitted_any_assistant_msg = true;
                        self.append_and_persist_message(&session_id, history, prev.into_message())
                            .await;
                    }

                    if let Some(content_arr) = event
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .and_then(Value::as_array)
                    {
                        for block in content_arr {
                            if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                                let tool_use_id = block
                                    .get("tool_use_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                let tool_name = tool_names_by_id
                                    .get(&tool_use_id)
                                    .cloned()
                                    .unwrap_or_else(|| "tool".to_string());
                                let content_text = extract_tool_result_text(block.get("content"));
                                let is_error = block
                                    .get("is_error")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);

                                let result = ToolResult {
                                    tool_call_id: tool_use_id,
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
                    }

                    // Mid-loop steering: forward any queued pending messages between tool steps.
                    let steered = self.drain_pending_messages(&session_id);
                    if !steered.is_empty() {
                        for m in &steered {
                            self.append_and_persist_message(&session_id, history, m.clone())
                                .await;
                        }
                        let _ = write_user_messages(stdin, idle_tracker, &steered).await;
                    }
                }
                "control_request" => {
                    let Some(request_id) = event.get("request_id").and_then(Value::as_str) else {
                        continue;
                    };
                    let req = event.get("request").cloned().unwrap_or_else(|| json!({}));
                    let subtype = req.get("subtype").and_then(Value::as_str).unwrap_or("");
                    if subtype == "can_use_tool" {
                        let tool_name = req
                            .get("tool_name")
                            .and_then(Value::as_str)
                            .unwrap_or("tool");
                        let input = req.get("input").cloned().unwrap_or_else(|| json!({}));

                        let control_resp = if tool_name == "AskUserQuestion"
                            || tool_name == "ask_user"
                        {
                            match self
                                .handle_ask_user_question(
                                    &session_id,
                                    &input,
                                    config.unattended,
                                    turn_cancel.clone(),
                                )
                                .await
                            {
                                Ok(resp_body) => {
                                    build_control_response_success(request_id, resp_body)
                                }
                                Err(AgentError::Interrupted) => {
                                    interrupted = true;
                                    break;
                                }
                                Err(err) => build_control_response_error(
                                    request_id,
                                    &format!("AskUserQuestion failed: {err}"),
                                ),
                            }
                        } else if is_bridged_ti_tool(mcp_bridge.as_ref(), tool_name) {
                            // All bridged Ti MCP tools (`mcp__ti__*`) are authorized by Ti's
                            // full `BridgePolicy` inside `LocalMcpBridge`. Allowing them here
                            // avoids double prompts and prevents Claude Code from denying
                            // read-only Ti tools before they reach the bridge.
                            build_control_response_success(
                                request_id,
                                json!({
                                    "behavior": "allow",
                                    "updatedInput": input
                                }),
                            )
                        } else {
                            match self
                                .handle_tool_approval(
                                    &session_id,
                                    tool_name,
                                    &input,
                                    config.unattended,
                                    turn_cancel.clone(),
                                )
                                .await
                            {
                                Ok(resp_body) => {
                                    build_control_response_success(request_id, resp_body)
                                }
                                Err(AgentError::Interrupted) => {
                                    interrupted = true;
                                    break;
                                }
                                Err(err) => build_control_response_error(
                                    request_id,
                                    &format!("Approval failed: {err}"),
                                ),
                            }
                        };

                        if let Err(err) = write_ndjson_line(stdin, &control_resp).await {
                            tracing::warn!(
                                session_id = %session_id,
                                error = %err,
                                "failed to write control_response to claude stdin"
                            );
                        }
                    }
                }
                "result" => {
                    let result_usage = parse_usage(event.get("usage"));
                    let is_error = event
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let result_text = event
                        .get("result")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();

                    if let Some(mut prev) = pending_assistant.take() {
                        if let Some(u) = result_usage.clone() {
                            prev.usage = Some(u);
                        }
                        if !prev.is_empty() {
                            self.append_and_persist_message(
                                &session_id,
                                history,
                                prev.into_message(),
                            )
                            .await;
                        }
                    } else if !emitted_any_assistant_msg && !is_error && !result_text.is_empty() {
                        self.emit(AgentEvent::TextDelta {
                            session_id: session_id.clone(),
                            delta: result_text.clone(),
                        })
                        .await;
                        let msg = Message {
                            id: new_id(),
                            role: Role::Assistant,
                            content: vec![ContentBlock::Text {
                                text: result_text.clone(),
                            }],
                            created_at: Utc::now(),
                            usage: result_usage,
                            stop_reason: None,
                            provider_meta: BTreeMap::new(),
                            origin: None,
                        };
                        self.append_and_persist_message(&session_id, history, msg)
                            .await;
                    }

                    if is_error {
                        let err_msg = if result_text.is_empty() {
                            "Claude Code returned an error result.".to_string()
                        } else {
                            result_text
                        };
                        self.emit(AgentEvent::Error {
                            session_id: session_id.clone(),
                            message: err_msg,
                        })
                        .await;
                        turn_had_error = true;
                    } else {
                        final_stop_reason = map_stop_reason(
                            event.get("stop_reason").and_then(Value::as_str),
                        );
                    }
                    if turn_had_error {
                        final_stop_reason = StopReason::Error;
                    }

                    got_result = true;
                    emitted_any_assistant_msg = false;
                    if idle_tracker.has_state_events {
                        // Background tasks or queued input may still produce more turns;
                        // wait for `idle` (steering is forwarded there).
                        continue;
                    }

                    // If steering messages arrived before turn completion, continue in the same CLI process.
                    let steered = self.drain_pending_messages(&session_id);
                    if !steered.is_empty() && !is_error {
                        for m in &steered {
                            self.append_and_persist_message(&session_id, history, m.clone())
                                .await;
                        }
                        if write_user_messages(stdin, idle_tracker, &steered)
                            .await
                            .is_ok()
                        {
                            continue;
                        }
                    }

                    break;
                }
                _ => {}
            }
        }

        // Flush any trailing assistant message if stdout closed before a `result` event.
        if !interrupted
            && let Some(prev) = pending_assistant.take()
            && !prev.is_empty()
        {
            self.append_and_persist_message(&session_id, history, prev.into_message())
                .await;
        }

        if interrupted || turn_cancel.is_cancelled() {
            cli.kill().await;
            for hook in self.extensions.hooks() {
                let _ = hook.on_interrupted(&session_id).await;
            }
            self.emit(AgentEvent::Interrupted {
                session_id: session_id.clone(),
            })
            .await;
            self.emit(AgentEvent::TurnEnd {
                session_id: session_id.clone(),
                stop_reason: StopReason::Interrupted,
            })
            .await;
            return Ok(StopReason::Interrupted);
        }

        let cli = if park {
            let tasks = cli.idle.background_tasks;
            match self.park(
                &session_id,
                cli,
                config,
                history,
                ext_cfg.background_task_timeout(),
                turn_epoch,
                &turn_cancel,
            ) {
                Ok(()) => {
                    let note = format!(
                        "_{tasks} background task{} still running. This session continues when {} done._",
                        if tasks == 1 { "" } else { "s" },
                        if tasks == 1 { "it is" } else { "they are" },
                    );
                    self.emit(AgentEvent::TextDelta {
                        session_id: session_id.clone(),
                        delta: note.clone(),
                    })
                    .await;
                    self.append_and_persist_message(
                        &session_id,
                        history,
                        Message::assistant(vec![ContentBlock::Text { text: note }]),
                    )
                    .await;
                    self.emit(AgentEvent::TurnEnd {
                        session_id,
                        stop_reason: final_stop_reason.clone(),
                    })
                    .await;
                    return Ok(final_stop_reason);
                }
                // The session was cancelled or discarded while this turn was finishing: the
                // CLI must not outlive it. Shut it down like a CLI that wasn't kept alive.
                Err(cli) => {
                    tracing::info!(
                        session_id = %session_id,
                        "session cancelled while its turn was ending; not keeping the claude CLI alive"
                    );
                    cli
                }
            }
        } else {
            cli
        };

        // Close stdin so Claude Code exits cleanly.
        let LiveCli {
            mut child,
            stdin,
            stderr_lines,
            mut stderr_task,
            mcp_bridge,
            _gate_plugin_dir,
            ..
        } = cli;
        drop(stdin);

        // Wait briefly for graceful exit, then kill/reap if it lingers.
        let exit_status = match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
            Ok(Ok(status)) => Some(status),
            Ok(Err(_)) => None,
            Err(_) => {
                let _ = child.kill().await;
                child.wait().await.ok()
            }
        };

        if let Some(bridge) = mcp_bridge {
            bridge.shutdown().await;
        }
        drop(_gate_plugin_dir);
        if tokio::time::timeout(Duration::from_millis(250), &mut stderr_task)
            .await
            .is_err()
        {
            stderr_task.abort();
        }

        if !got_result {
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
                    format!("Claude Code exited unexpectedly ({code_desc}).")
                } else {
                    format!("Claude Code exited unexpectedly ({code_desc}): {stderr_summary}")
                };
                self.emit(AgentEvent::Error {
                    session_id: session_id.clone(),
                    message: err_msg.clone(),
                })
                .await;
                self.emit(AgentEvent::TurnEnd {
                    session_id: session_id.clone(),
                    stop_reason: StopReason::Error,
                })
                .await;
                return Err(AgentError::Provider(err_msg));
            }
        }

        self.emit(AgentEvent::TurnEnd {
            session_id,
            stop_reason: final_stop_reason.clone(),
        })
        .await;

        Ok(final_stop_reason)
    }
}

/// Tracks when the CLI is idle, from its `system` events. Needs `session_state_changed`, which
/// Claude Code emits with `CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS=1` (seen from 2.1.325); without
/// it the turn ends at the first `result`, as before. `idle` fires after queued input is drained
/// and background agents finish, but not while background Bash runs, so `background_tasks_changed`
/// is tracked too. When a task finishes, the CLI goes `running` again for its notification.
#[derive(Debug, Default)]
struct IdleTracker {
    has_state_events: bool,
    seen_running: bool,
    idle: bool,
    background_tasks: usize,
    /// Messages written to stdin that the CLI hasn't echoed back (`isReplay`) yet.
    unechoed: usize,
}

impl IdleTracker {
    /// Applies a `system` event; true when the CLI is idle with no input outstanding. The caller
    /// checks `background_tasks` to tell a finished turn from one waiting on background work.
    fn observe(&mut self, event: &Value) -> bool {
        match event.get("subtype").and_then(Value::as_str) {
            Some("session_state_changed") => {
                self.has_state_events = true;
                match event.get("state").and_then(Value::as_str) {
                    Some("idle") => self.idle = true,
                    Some(_) => {
                        self.idle = false;
                        self.seen_running = true;
                        return false;
                    }
                    None => return false,
                }
            }
            Some("background_tasks_changed") => {
                self.background_tasks = event
                    .get("tasks")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                // Tasks emptying while idle means a notification turn is about to start.
                return false;
            }
            _ => return false,
        }
        self.idle && self.seen_running && self.unechoed == 0
    }

    /// Idle, but a message Ti wrote hasn't been echoed yet.
    fn waiting_on_echo(&self) -> bool {
        self.idle && self.seen_running && self.unechoed > 0
    }

    fn note_written(&mut self) {
        self.unechoed += 1;
    }

    fn note_replay(&mut self) {
        self.unechoed = self.unechoed.saturating_sub(1);
    }
}

/// A running `claude` process and its stream state; it can outlive one Ti turn.
struct LiveCli {
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    /// Lines read while parked, handled before reading stdout again.
    buffered: VecDeque<String>,
    stderr_lines: Arc<Mutex<Vec<String>>>,
    stderr_task: JoinHandle<()>,
    mcp_bridge: Option<LocalMcpBridge>,
    _gate_plugin_dir: Option<ClaudeCodeGatePluginDir>,
    _ephemeral_plugin_dir: Option<EphemeralPluginDir>,
    tool_names_by_id: HashMap<String, String>,
    external_id: Option<String>,
    idle: IdleTracker,
}

impl LiveCli {
    async fn send_user_messages(&mut self, messages: &[Message]) -> std::io::Result<()> {
        write_user_messages(&mut self.stdin, &mut self.idle, messages).await
    }

    async fn kill(mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        self.stderr_task.abort();
        if let Some(bridge) = self.mcp_bridge.take() {
            bridge.shutdown().await;
        }
        self._gate_plugin_dir.take();
    }
}

/// An invalidated parked CLI slot claimed synchronously by
/// [`ClaudeCodeRuntime::take_parked_for_discard`] for asynchronous shutdown.
pub struct ParkedCliDiscard(ParkedCli);

impl ParkedCliDiscard {
    /// Awaits the cancelled parked watcher and kills the underlying CLI process.
    pub async fn kill(self) {
        if let Some(cli) = self.0.stop().await {
            cli.kill().await;
        }
    }
}

struct ParkedCli {
    stop: CancellationToken,
    task: JoinHandle<Option<LiveCli>>,
    /// Set once the CLI started work on its own; only then may an empty turn take it.
    woken: Arc<AtomicBool>,
}

impl ParkedCli {
    /// Stops the watcher and gets the CLI back, if the watcher hadn't already shut it down.
    async fn stop(self) -> Option<LiveCli> {
        self.stop.cancel();
        self.task.await.ok().flatten()
    }
}

struct ParkedWatch {
    stop: CancellationToken,
    woken: Arc<AtomicBool>,
    max_idle: Duration,
    woken_grace: Duration,
}

async fn write_user_messages(
    stdin: &mut ChildStdin,
    idle: &mut IdleTracker,
    messages: &[Message],
) -> std::io::Result<()> {
    write_ndjson_line(stdin, &encode_user_messages_stream_json(messages)).await?;
    idle.note_written();
    Ok(())
}

/// Watches a parked CLI. Returns it when taken (`stop`), including after it woke up and asked the
/// host for a turn. Kills it when it idles past `max_idle`, exits, or isn't taken within
/// `woken_grace` of waking.
async fn watch_parked_cli(
    runtime: Weak<ClaudeCodeRuntime>,
    session_id: String,
    generation: u64,
    mut cli: LiveCli,
    watch: ParkedWatch,
) -> Option<LiveCli> {
    let ParkedWatch {
        stop,
        woken,
        max_idle,
        woken_grace,
    } = watch;
    let deadline = tokio::time::sleep(max_idle);
    tokio::pin!(deadline);
    loop {
        // `stop` first: a turn that already took this CLI's pool entry always gets it back,
        // even if the idle deadline or an exit raced it.
        tokio::select! {
            biased;
            _ = stop.cancelled() => return Some(cli),
            _ = &mut deadline => {
                let tasks = cli.idle.background_tasks;
                cli.kill().await;
                if let Some(rt) = runtime.upgrade() {
                    rt.forget_parked(&session_id, generation);
                    rt.emit(AgentEvent::Error {
                        session_id: session_id.clone(),
                        message: format!(
                            "Stopped Claude Code after {} idle with {tasks} background task{} still running.",
                            format_duration(max_idle),
                            if tasks == 1 { "" } else { "s" },
                        ),
                    })
                    .await;
                    rt.notify_parked(
                        &session_id,
                        ParkedCliEvent::TimedOut { idle: max_idle, background_tasks: tasks },
                    );
                }
                return None;
            }
            res = cli.stdout.next_line() => match res {
                Ok(Some(line)) => {
                    let woke = serde_json::from_str::<Value>(line.trim()).is_ok_and(|ev| {
                        ev.get("subtype").and_then(Value::as_str) == Some("session_state_changed")
                            && ev.get("state").and_then(Value::as_str) != Some("idle")
                    });
                    cli.buffered.push_back(line);
                    if woke {
                        break;
                    }
                }
                _ => {
                    let tasks = cli.idle.background_tasks;
                    // stdout closed: the process is exiting; reap it for its exit code.
                    let code = match tokio::time::timeout(Duration::from_secs(2), cli.child.wait()).await {
                        Ok(Ok(status)) => status.code(),
                        _ => None,
                    };
                    tracing::info!(session_id = %session_id, ?code, "parked claude CLI exited");
                    cli.kill().await;
                    if let Some(rt) = runtime.upgrade() {
                        rt.forget_parked(&session_id, generation);
                        if code != Some(0) {
                            rt.emit(AgentEvent::Error {
                                session_id: session_id.clone(),
                                message: format!(
                                    "Claude Code exited ({}) while {tasks} background task{} {} running.",
                                    code.map_or("terminated by signal".to_string(), |c| format!("exit code {c}")),
                                    if tasks == 1 { "" } else { "s" },
                                    if tasks == 1 { "was" } else { "were" },
                                ),
                            })
                            .await;
                        }
                        rt.notify_parked(
                            &session_id,
                            ParkedCliEvent::Exited { code, background_tasks: tasks },
                        );
                    }
                    return None;
                }
            },
        }
    }

    // Woke up: ask for a turn, and give it a grace period to take the CLI.
    woken.store(true, Ordering::SeqCst);
    let Some(rt) = runtime.upgrade() else {
        return Some(cli);
    };
    rt.notify_parked(&session_id, ParkedCliEvent::Woke);
    drop(rt);
    tokio::select! {
        biased;
        _ = stop.cancelled() => Some(cli),
        _ = tokio::time::sleep(woken_grace) => {
            tracing::warn!(session_id = %session_id, "woken claude CLI was never taken; stopping it");
            let tasks = cli.idle.background_tasks;
            cli.kill().await;
            if let Some(rt) = runtime.upgrade() {
                rt.forget_parked(&session_id, generation);
                rt.emit(AgentEvent::Error {
                    session_id: session_id.clone(),
                    message: "Claude Code's background work finished, but no turn picked it up; stopped it.".to_string(),
                })
                .await;
                // Tell the host too, like a timeout or exit: otherwise the session's outcome is
                // never reported and a wake-up it queued for this CLI is left behind.
                rt.notify_parked(
                    &session_id,
                    ParkedCliEvent::Unclaimed { background_tasks: tasks },
                );
            }
            None
        }
    }
}

fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 3600 && secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs >= 60 && secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

impl ClaudeCodeRuntime {
    async fn handle_ask_user_question(
        &self,
        session_id: &str,
        input: &Value,
        unattended: bool,
        cancel: CancellationToken,
    ) -> Result<Value> {
        if unattended {
            return Ok(json!({
                "behavior": "deny",
                "message": UNATTENDED_QUESTION_REFUSAL
            }));
        }
        let questions_arr = input
            .get("questions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut answers_map = Map::new();

        if questions_arr.is_empty() {
            // Single-question fallback shape: { prompt / question, options, allow_freeform, allow_multiple }
            let prompt = input
                .get("question")
                .or_else(|| input.get("prompt"))
                .and_then(Value::as_str)
                .unwrap_or("Claude Code is asking for your input:")
                .to_string();
            let options = parse_question_options(input.get("options"));
            let allow_multiple = input
                .get("multiSelect")
                .or_else(|| input.get("allow_multiple"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let q_req = QuestionRequest {
                id: new_id(),
                session_id: session_id.to_string(),
                tool_call_id: new_id(),
                prompt: prompt.clone(),
                options: options.clone(),
                allow_multiple,
                allow_freeform: true,
            };
            let ans = self
                .question_broker
                .ask(q_req, &self.events, cancel)
                .await?;
            if ans.declined {
                return Ok(json!({
                    "behavior": "deny",
                    "message": "User declined to answer."
                }));
            }
            answers_map.insert(prompt, Value::String(format_question_answer(&ans, &options)));
        } else {
            for q in &questions_arr {
                let prompt = q
                    .get("question")
                    .or_else(|| q.get("prompt"))
                    .and_then(Value::as_str)
                    .unwrap_or("Please choose an option:")
                    .to_string();
                let options = parse_question_options(q.get("options"));
                let allow_multiple = q
                    .get("multiSelect")
                    .or_else(|| q.get("allow_multiple"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let q_req = QuestionRequest {
                    id: new_id(),
                    session_id: session_id.to_string(),
                    tool_call_id: new_id(),
                    prompt: prompt.clone(),
                    options: options.clone(),
                    allow_multiple,
                    allow_freeform: true,
                };
                let ans = self
                    .question_broker
                    .ask(q_req, &self.events, cancel.clone())
                    .await?;
                if ans.declined {
                    return Ok(json!({
                        "behavior": "deny",
                        "message": "User declined to answer."
                    }));
                }
                answers_map.insert(prompt, Value::String(format_question_answer(&ans, &options)));
            }
        }

        let mut updated = input.clone();
        if let Some(obj) = updated.as_object_mut() {
            obj.insert("answers".to_string(), Value::Object(answers_map));
        }

        Ok(json!({
            "behavior": "allow",
            "updatedInput": updated
        }))
    }

    async fn handle_tool_approval(
        &self,
        session_id: &str,
        tool_name: &str,
        input: &Value,
        unattended: bool,
        cancel: CancellationToken,
    ) -> Result<Value> {
        if unattended {
            return Ok(json!({
                "behavior": "deny",
                "message": "Tool approval denied automatically in unattended mode."
            }));
        }
        // "Allow for this session" given earlier for this exact request.
        if self
            .approval_broker
            .is_exactly_allowed_for_session(session_id, tool_name, input)
        {
            return Ok(json!({
                "behavior": "allow",
                "updatedInput": input
            }));
        }

        let req = ApprovalRequest {
            id: new_id(),
            session_id: session_id.to_string(),
            tool_call_id: new_id(),
            tool_name: tool_name.to_string(),
            reason: format!(
                "Claude Code requested permission to run `{}`.",
                summarize_tool_input(tool_name, input)
            ),
            arguments: input.clone(),
            source: PolicyDecisionSource::Rule,
        };

        let decision = self
            .approval_broker
            .request(req, &self.events, cancel)
            .await?;
        match decision {
            ApprovalDecision::AllowForSession => {
                self.approval_broker
                    .record_exact_session_allowance(session_id, tool_name, input);
                Ok(json!({
                    "behavior": "allow",
                    "updatedInput": input
                }))
            }
            ApprovalDecision::AllowOnce => Ok(json!({
                "behavior": "allow",
                "updatedInput": input
            })),
            ApprovalDecision::Deny(reason) => Ok(json!({
                "behavior": "deny",
                "message": if reason.trim().is_empty() {
                    "Permission denied by user.".to_string()
                } else {
                    reason
                }
            })),
        }
    }
}

/// Pre-allows Horsie's own MCP bridge tools (`mcp__horsie__*`) in Claude Code so Claude Code
/// forwards them to `LocalMcpBridge` instead of denying them in Ask/dontAsk mode.
/// Horsie's full [`BridgePolicy`] enforces permissions inside the bridge; non-Horsie tools
/// (`Bash`, `Edit`, `Write`, other MCP servers) remain governed by Claude Code's mode.
fn bridge_allowed_tools(tool_names: &[String]) -> Option<String> {
    (!tool_names.is_empty()).then(|| "mcp__horsie__*".to_string())
}

/// True when `tool_name` refers to a tool served by the session's [`LocalMcpBridge`]
/// (`mcp__horsie__<name>` or legacy `mcp__ti__<name>`).
fn is_bridged_ti_tool(bridge: Option<&LocalMcpBridge>, tool_name: &str) -> bool {
    let Some(bridge) = bridge else {
        return false;
    };
    let Some(name) = tool_name
        .strip_prefix("mcp__horsie__")
        .or_else(|| tool_name.strip_prefix("mcp__ti__"))
    else {
        return false;
    };
    bridge.tool_names().iter().any(|t| t == name)
}

pub fn map_permission_mode(mode: PermissionMode, unattended: bool) -> &'static str {
    match mode {
        PermissionMode::Plan => "plan",
        PermissionMode::Ask => {
            if unattended {
                "dontAsk"
            } else {
                "manual"
            }
        }
        PermissionMode::Auto => "auto",
        PermissionMode::FullAuto => "bypassPermissions",
    }
}

/// Maps Horsie `ThinkingLevel` to Claude Code's `--effort <level>` value.
/// `ThinkingLevel::Off` returns `None` because `claude --effort` only accepts
/// `low | medium | high | xhigh | max`.
pub fn map_effort_level(level: ThinkingLevel) -> Option<&'static str> {
    match level {
        ThinkingLevel::Off => None,
        ThinkingLevel::Low => Some("low"),
        ThinkingLevel::Medium => Some("medium"),
        ThinkingLevel::High => Some("high"),
    }
}

/// Builds `--effort <level>` CLI args for `claude` when applicable.
pub fn thinking_cli_args(level: Option<ThinkingLevel>) -> Vec<String> {
    match level.and_then(map_effort_level) {
        Some(effort) => vec!["--effort".to_string(), effort.to_string()],
        None => Vec::new(),
    }
}

fn map_stop_reason(reason: Option<&str>) -> StopReason {
    match reason {
        Some("end_turn") => StopReason::EndTurn,
        Some("max_tokens") => StopReason::MaxTokens,
        Some("tool_use") => StopReason::ToolUse,
        _ => StopReason::EndTurn,
    }
}

fn parse_usage(val: Option<&Value>) -> Option<Usage> {
    let obj = val?.as_object()?;
    let uncached_input = obj
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = obj
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = obj
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write = obj
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_input = uncached_input
        .saturating_add(cache_read)
        .saturating_add(cache_write);
    if total_input == 0 && output_tokens == 0 {
        return None;
    }
    Some(Usage {
        input_tokens: total_input,
        output_tokens,
        cache_read_tokens: (cache_read > 0).then_some(cache_read),
        cache_write_tokens: (cache_write > 0).then_some(cache_write),
    })
}

fn extract_tool_result_text(val: Option<&Value>) -> String {
    match val {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|item| {
                if let Some(s) = item.as_str() {
                    Some(s.to_string())
                } else {
                    item.get("text").and_then(Value::as_str).map(str::to_string)
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
    }
}

fn encode_user_messages_stream_json(messages: &[Message]) -> Value {
    let mut has_rich_blocks = false;
    for msg in messages {
        for b in &msg.content {
            if matches!(b, ContentBlock::Image(_)) {
                has_rich_blocks = true;
            }
        }
    }

    if !has_rich_blocks {
        let mut parts = Vec::new();
        for msg in messages {
            for b in &msg.content {
                match b {
                    ContentBlock::Text { text } if !text.trim().is_empty() => {
                        parts.push(text.clone());
                    }
                    ContentBlock::File(f) => {
                        let path_note = f
                            .source_path
                            .as_deref()
                            .map(|p| format!(" ({})", p.display()))
                            .unwrap_or_default();
                        parts.push(format!("[Attached file: {}{path_note}]", f.filename));
                    }
                    _ => {}
                }
            }
        }
        return json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": parts.join("\n\n")
            }
        });
    }

    let mut content_blocks = Vec::new();
    for msg in messages {
        for b in &msg.content {
            match b {
                ContentBlock::Text { text } if !text.trim().is_empty() => {
                    content_blocks.push(json!({ "type": "text", "text": text }));
                }
                ContentBlock::Image(img) => {
                    content_blocks.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": img.media_type,
                            "data": img.data_base64
                        }
                    }));
                }
                ContentBlock::File(f) => {
                    let path_note = f
                        .source_path
                        .as_deref()
                        .map(|p| format!(" ({})", p.display()))
                        .unwrap_or_default();
                    content_blocks.push(json!({
                        "type": "text",
                        "text": format!("[Attached file: {}{path_note}]", f.filename)
                    }));
                }
                _ => {}
            }
        }
    }

    json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": content_blocks
        }
    })
}

/// Bounded (see [`crate::stdin_io`]): a CLI that stops reading stdin can't hang the turn.
async fn write_ndjson_line(stdin: &mut ChildStdin, payload: &Value) -> std::io::Result<()> {
    crate::stdin_io::write_json_line(stdin, payload).await
}

fn parse_question_options(val: Option<&Value>) -> Vec<QuestionOption> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let label = item.get("label").and_then(Value::as_str)?.to_string();
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("opt_{idx}"));
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(QuestionOption {
                id,
                label,
                description,
            })
        })
        .collect()
}

fn format_question_answer(answer: &QuestionAnswer, options: &[QuestionOption]) -> String {
    let mut selected_labels: Vec<String> = answer
        .selected_options
        .iter()
        .map(|id| {
            options
                .iter()
                .find(|o| o.id == *id)
                .map(|o| o.label.clone())
                .unwrap_or_else(|| id.clone())
        })
        .collect();
    if let Some(ref freeform) = answer.freeform_text
        && !freeform.trim().is_empty()
    {
        selected_labels.push(freeform.trim().to_string());
    }
    selected_labels.join(", ")
}

fn summarize_tool_input(tool_name: &str, input: &Value) -> String {
    if let Some(cmd) = input.get("command").and_then(Value::as_str) {
        return format!("{tool_name}: {cmd}");
    }
    if let Some(path) = input
        .get("file_path")
        .or_else(|| input.get("path"))
        .and_then(Value::as_str)
    {
        return format!("{tool_name}: {path}");
    }
    format!("{tool_name}({})", input)
}

fn build_control_response_success(request_id: &str, response: Value) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": response
        }
    })
}

fn build_control_response_error(request_id: &str, error: &str) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "error",
            "request_id": request_id,
            "error": error
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_store::SessionStoreExtension;
    use horsie_core::{ClassifierConfig, ProviderRegistry, ToolRegistry};
    use std::path::Path;

    #[test]
    fn all_ti_bridge_tools_are_pre_allowed_and_not_native_tools() {
        let names: Vec<String> = ["ask_user", "space_issues", "ti_spaces"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let allowed = bridge_allowed_tools(&names);
        assert_eq!(allowed.as_deref(), Some("mcp__horsie__*"));
        assert_eq!(bridge_allowed_tools(&names[1..]).as_deref(), Some("mcp__horsie__*"));
        assert_eq!(bridge_allowed_tools(&[]), None);
        let allowed_str = allowed.unwrap();
        assert!(!allowed_str.contains("Bash"));
        assert!(!allowed_str.contains("Edit"));
        assert!(!allowed_str.contains("Write"));
    }

    /// #HorsieDev/214 B1: on Windows without a trusted Git Bash, a Claude Code turn (start or
    /// resume) fails before any process starts, with the reason. Elsewhere the preflight is a
    /// no-op.
    #[tokio::test]
    async fn claude_code_refuses_to_start_without_a_trusted_git_bash() {
        if !cfg!(windows) {
            assert!(windows_git_bash_preflight().is_ok());
            return;
        }
        let dir = make_temp_dir("ti-cc-no-git-bash");
        let marker = dir.join("cli-was-started");
        let (_store, runtime, session_id) = build_runtime(&dir, marker.clone());
        horsie_core::git_bash::simulate_missing_git_bash_on_this_thread(true);
        let mut history = Vec::new();
        let result = runtime
            .run_turn_with_messages(
                &make_run_config(&session_id, &dir),
                &mut history,
                vec![Message::user_text("hi")],
                CancellationToken::new(),
            )
            .await;
        horsie_core::git_bash::simulate_missing_git_bash_on_this_thread(false);
        let err = result.expect_err("Claude Code must not start without a trusted Git Bash");
        let text = err.to_string();
        assert!(
            text.contains("Claude Code can't start") && text.contains(horsie_core::git_bash::GIT_BASH_MISSING),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ti_auto_maps_to_claude_code_auto() {
        assert_eq!(map_permission_mode(PermissionMode::Auto, false), "auto");
        assert_eq!(map_permission_mode(PermissionMode::Auto, true), "auto");
    }

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", new_id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    fn write_executable_script(dir: &PathBuf, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod +x");
        path
    }

    fn build_runtime(
        dir: &PathBuf,
        binary_path: PathBuf,
    ) -> (Arc<SessionStore>, Arc<ClaudeCodeRuntime>, String) {
        build_runtime_with_timeout(dir, binary_path, None)
    }

    fn build_runtime_with_timeout(
        dir: &PathBuf,
        binary_path: PathBuf,
        background_task_timeout_secs: Option<u64>,
    ) -> (Arc<SessionStore>, Arc<ClaudeCodeRuntime>, String) {
        let store = SessionStore::open(dir).expect("open store");
        let extensions = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        extensions
            .register_extension(Arc::new(SessionStoreExtension::new(store.clone())))
            .expect("register session store ext");

        let session = store
            .create_session_in_space(
                &store.list_user_spaces().unwrap()[0].id,
                Some("CC Test".to_string()),
                RUNTIME_CLAUDE_CODE,
                "sonnet",
            )
            .expect("create session");

        let bin_str = binary_path.to_string_lossy().to_string();
        let resolver: ExternalAgentConfigResolver = Arc::new(move || ExternalAgentConfig {
            enabled: true,
            binary_path: bin_str.clone(),
            default_model: Some("sonnet".to_string()),
            default_thinking_level: None,
            models: vec!["sonnet".to_string()],
            extra_args: Vec::new(),
            background_task_timeout_secs,
        });

        let runtime = ClaudeCodeRuntime::new(
            store.clone(),
            Agent::new(extensions),
            resolver,
        );
        (store, runtime, session.id)
    }

    fn make_run_config(session_id: &str, working_dir: &PathBuf) -> AgentRunConfig {
        AgentRunConfig {
            session_id: session_id.to_string(),
            provider_id: RUNTIME_CLAUDE_CODE.to_string(),
            model_id: "sonnet".to_string(),
            working_dir: working_dir.clone(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 1,
            permission_mode: PermissionMode::Auto,
            unattended: false,
            classifier: ClassifierConfig::default(),
            allowed_tools: None,
        }
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_streams_ndjson_persists_external_id_and_resumes() {
        let dir = make_temp_dir("ti-cc-stream");
        let args_log = dir.join("args.log");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, sys

with open({args_log:?}, "a") as f:
    f.write(" ".join(sys.argv[1:]) + "\n")

line = sys.stdin.readline()
print(json.dumps({{"type":"system","subtype":"init","session_id":"cc-ext-42","model":"claude-sonnet"}}), flush=True)
print(json.dumps({{"type":"stream_event","event":{{"type":"message_start"}}}}), flush=True)
print(json.dumps({{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"thinking_delta","thinking":"pondering..."}}}}}}), flush=True)
print(json.dumps({{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Hello "}}}}}}), flush=True)
print(json.dumps({{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"world!"}}}}}}), flush=True)
print(json.dumps({{"type":"assistant","message":{{"id":"msg_1","content":[{{"type":"thinking","thinking":"pondering..."}},{{"type":"text","text":"Hello world!"}},{{"type":"tool_use","id":"toolu_1","name":"Read","input":{{"file_path":"README.md"}}}}],"usage":{{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":100}}}}}}), flush=True)
print(json.dumps({{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"toolu_1","content":"readme contents","is_error":False}}]}}}}), flush=True)
print(json.dumps({{"type":"assistant","message":{{"id":"msg_2","content":[{{"type":"text","text":"Done!"}}],"usage":{{"input_tokens":20,"output_tokens":8}}}}}}), flush=True)
print(json.dumps({{"type":"result","subtype":"success","session_id":"cc-ext-42","stop_reason":"end_turn","is_error":False,"result":"Done!","usage":{{"input_tokens":20,"output_tokens":8,"cache_read_input_tokens":100}}}}), flush=True)
"#
        );
        let mock_bin = write_executable_script(&dir, "mock-claude.py", &script);
        let (store, runtime, session_id) = build_runtime(&dir, mock_bin);

        let mut rx = runtime.event_sender().subscribe();
        let cfg = make_run_config(&session_id, &dir);
        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("Hi")],
                CancellationToken::new(),
            )
            .await
            .expect("first turn succeeds");
        assert_eq!(stop, StopReason::EndTurn);

        // Verify external_session_id was persisted in SessionStore.
        let reloaded = store
            .get_session(&session_id)
            .expect("get session")
            .expect("session exists");
        assert_eq!(reloaded.external_session_id.as_deref(), Some("cc-ext-42"));

        // Verify streamed events.
        let mut thinking_deltas = String::new();
        let mut text_deltas = String::new();
        let mut saw_tool_start = false;
        let mut saw_tool_finish = false;
        let mut saw_turn_end = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                AgentEvent::ThinkingDelta { delta, .. } => thinking_deltas.push_str(&delta),
                AgentEvent::TextDelta { delta, .. } => text_deltas.push_str(&delta),
                AgentEvent::ToolCallStarted { call, .. } => {
                    assert_eq!(call.name, "Read");
                    saw_tool_start = true;
                }
                AgentEvent::ToolCallFinished { result, .. } => {
                    assert_eq!(result.tool_name, "Read");
                    assert_eq!(result.text_summary(), "readme contents");
                    saw_tool_finish = true;
                }
                AgentEvent::TurnEnd { stop_reason, .. } => {
                    assert_eq!(stop_reason, StopReason::EndTurn);
                    saw_turn_end = true;
                }
                _ => {}
            }
        }
        assert_eq!(thinking_deltas, "pondering...");
        assert!(text_deltas.contains("Hello world!"));
        assert!(saw_tool_start);
        assert!(saw_tool_finish);
        assert!(saw_turn_end);

        // Verify messages were persisted to SessionStore.
        let persisted = store.load_messages(&session_id).expect("load messages");
        assert_eq!(persisted.len(), 4); // user, assistant(msg_1), tool_result, assistant(msg_2)
        assert_eq!(persisted[3].usage.as_ref().map(|u| u.output_tokens), Some(8));

        // Second turn should automatically pass `--resume cc-ext-42`.
        let stop2 = runtime
            .run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("Follow up")],
                CancellationToken::new(),
            )
            .await
            .expect("second turn succeeds");
        assert_eq!(stop2, StopReason::EndTurn);

        let logged = std::fs::read_to_string(&args_log).expect("read args log");
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(!lines[0].contains("--resume"));
        assert!(lines[1].contains("--resume cc-ext-42"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Helpers for fake CLIs that speak the session-state protocol (see `IdleTracker`).
    const FAKE_CLI_PRELUDE: &str = r#"#!/usr/bin/env python3
import json, os, sys, time

def emit(obj):
    print(json.dumps(obj), flush=True)

def state(s):
    emit({"type": "system", "subtype": "session_state_changed", "state": s})

def tasks(n):
    emit({"type": "system", "subtype": "background_tasks_changed",
          "tasks": [{"task_id": "t%d" % i, "task_type": "local_bash"} for i in range(n)]})

def say(text):
    emit({"type": "assistant", "message": {"id": "m%d" % time.time_ns(),
          "content": [{"type": "text", "text": text}]}})
    emit({"type": "result", "subtype": "success", "session_id": "cc-fake", "stop_reason": "end_turn",
          "is_error": False, "result": text})

def fail(text):
    emit({"type": "result", "subtype": "error_during_execution", "session_id": "cc-fake",
          "is_error": True, "result": text})

def read_user():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    msg = json.loads(line)["message"]
    emit({"type": "user", "isReplay": True, "message": msg})
    return msg["content"]

def log(name, text):
    with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), name), "a") as f:
        f.write(text + "\n")

log("pids.log", str(os.getpid()))
"#;

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    fn write_fake_cli(dir: &PathBuf, name: &str, body: &str) -> PathBuf {
        write_executable_script(dir, name, &format!("{FAKE_CLI_PRELUDE}{body}"))
    }

    fn read_log(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap_or_default()
    }

    fn message_texts(store: &SessionStore, session_id: &str) -> Vec<String> {
        store
            .load_messages(session_id)
            .expect("load messages")
            .iter()
            .map(|m| m.plain_text())
            .collect()
    }

    fn count_events(
        rx: &mut broadcast::Receiver<AgentEvent>,
        pred: impl Fn(&AgentEvent) -> bool,
    ) -> usize {
        let mut n = 0;
        while let Ok(ev) = rx.try_recv() {
            if pred(&ev) {
                n += 1;
            }
        }
        n
    }

    fn is_turn_end(ev: &AgentEvent) -> bool {
        matches!(ev, AgentEvent::TurnEnd { .. })
    }

    fn process_alive(pid: &str) -> bool {
        std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Parked-CLI events go to a channel; the test runs the wake-up turn itself, as the server would.
    fn wakeup_channel(
        runtime: &ClaudeCodeRuntime,
    ) -> tokio::sync::mpsc::UnboundedReceiver<(String, ParkedCliEvent)> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        runtime.set_parked_cli_handler(Arc::new(move |sid, event| {
            let _ = tx.send((sid.to_string(), event));
        }));
        rx
    }

    async fn next_parked_event(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<(String, ParkedCliEvent)>,
    ) -> (String, ParkedCliEvent) {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("parked CLI event arrives")
            .expect("handler alive")
    }

    fn is_parked(runtime: &ClaudeCodeRuntime, session_id: &str) -> bool {
        runtime.parked.contains(session_id)
    }

    async fn wait_until(mut cond: impl FnMut() -> bool) {
        for _ in 0..100 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("condition never held");
    }

    async fn run_turn(
        runtime: &ClaudeCodeRuntime,
        cfg: &AgentRunConfig,
        messages: Vec<Message>,
    ) -> StopReason {
        let mut history = Vec::new();
        runtime
            .run_turn_with_messages(cfg, &mut history, messages, CancellationToken::new())
            .await
            .expect("turn succeeds")
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_keeps_cli_with_background_task_and_resumes_on_wakeup() {
        let dir = make_temp_dir("ti-cc-bg");
        // Real CLI order: `idle` fires while background Bash runs; when the task finishes the
        // CLI goes `running` on its own for the notification.
        let script = r#"
read_user()
state("running")
emit({"type": "system", "subtype": "init", "session_id": "cc-fake"})
tasks(1)
say("STARTED")
state("idle")
time.sleep(0.5)
emit({"type": "system", "subtype": "task_notification", "task_id": "t0", "status": "completed"})
tasks(0)
state("running")
say("done")
state("idle")
for _ in sys.stdin:
    pass
log("exit.log", "clean")
"#;
        let bin = write_fake_cli(&dir, "fake-claude-bg.py", script);
        let (store, runtime, session_id) = build_runtime(&dir, bin);
        let mut wakeups = wakeup_channel(&runtime);
        let mut rx = runtime.event_sender().subscribe();
        let cfg = make_run_config(&session_id, &dir);

        let stop = run_turn(&runtime, &cfg, vec![Message::user_text("Start a task")]).await;
        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(count_events(&mut rx, is_turn_end), 1);
        assert_eq!(
            message_texts(&store, &session_id),
            [
                "Start a task",
                "STARTED",
                "_1 background task still running. This session continues when it is done._"
            ]
        );
        let pid = read_log(&dir, "pids.log");
        assert!(process_alive(&pid), "CLI is kept alive while its task runs");

        let woken = next_parked_event(&mut wakeups).await;
        assert_eq!(woken, (session_id.clone(), ParkedCliEvent::Woke));
        let stop = run_turn(&runtime, &cfg, Vec::new()).await;
        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(count_events(&mut rx, is_turn_end), 1);
        assert_eq!(message_texts(&store, &session_id).last().unwrap(), "done");
        assert_eq!(
            read_log(&dir, "exit.log"),
            "clean\n",
            "CLI exits on stdin EOF"
        );
        assert_eq!(read_log(&dir, "pids.log").lines().count(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_stops_cli_idle_past_background_task_timeout() {
        let dir = make_temp_dir("ti-cc-bg-cap");
        let script = r#"
read_user()
state("running")
tasks(1)
say("serving")
state("idle")
time.sleep(60)
"#;
        let bin = write_fake_cli(&dir, "fake-claude-forever.py", script);
        let (_store, runtime, session_id) = build_runtime_with_timeout(&dir, bin, Some(1));
        let mut _wakeups = wakeup_channel(&runtime);
        let mut rx = runtime.event_sender().subscribe();
        let cfg = make_run_config(&session_id, &dir);

        let started = std::time::Instant::now();
        let stop = run_turn(&runtime, &cfg, vec![Message::user_text("Start a server")]).await;
        assert_eq!(stop, StopReason::EndTurn);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "turn ends at idle"
        );

        let notice = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(AgentEvent::Error { message, .. }) = rx.recv().await {
                    return message;
                }
            }
        })
        .await
        .expect("timeout notice");
        assert_eq!(
            notice,
            "Stopped Claude Code after 1s idle with 1 background task still running."
        );
        assert!(!process_alive(&read_log(&dir, "pids.log")));
        assert!(runtime.take_parked(&session_id).await.is_none());
        assert_eq!(
            next_parked_event(&mut _wakeups).await,
            (
                session_id.clone(),
                ParkedCliEvent::TimedOut {
                    idle: Duration::from_secs(1),
                    background_tasks: 1
                }
            )
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_sends_user_message_to_kept_alive_cli_and_interrupt_kills_it() {
        let dir = make_temp_dir("ti-cc-bg-reuse");
        let script = r#"
read_user()
state("running")
tasks(1)
say("STARTED")
state("idle")
while True:
    text = read_user()
    state("running")
    say("got: " + text)
    state("idle")
"#;
        let bin = write_fake_cli(&dir, "fake-claude-reuse.py", script);
        let (store, runtime, session_id) = build_runtime(&dir, bin);
        let _wakeups = wakeup_channel(&runtime);
        let mut rx = runtime.event_sender().subscribe();
        let cfg = make_run_config(&session_id, &dir);

        run_turn(&runtime, &cfg, vec![Message::user_text("Start a task")]).await;
        let stop = run_turn(&runtime, &cfg, vec![Message::user_text("status?")]).await;
        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(count_events(&mut rx, is_turn_end), 2);
        let texts = message_texts(&store, &session_id);
        assert_eq!(&texts[3..5], ["status?", "got: status?"]);
        let pids = read_log(&dir, "pids.log");
        assert_eq!(pids.lines().count(), 1, "same CLI process for both turns");

        // Stop / archive / delete reach the runtime through `cancel_session_resources`.
        runtime.cancel_session_resources(&session_id).await;
        assert!(!process_alive(&pids));
        assert!(runtime.take_parked(&session_id).await.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_shutdown_kills_kept_alive_cli() {
        let dir = make_temp_dir("ti-cc-bg-shutdown");
        let script = r#"
read_user()
state("running")
tasks(2)
say("STARTED")
state("idle")
time.sleep(60)
"#;
        let bin = write_fake_cli(&dir, "fake-claude-shutdown.py", script);
        let (store, runtime, session_id) = build_runtime(&dir, bin);
        let cfg = make_run_config(&session_id, &dir);

        run_turn(&runtime, &cfg, vec![Message::user_text("Start tasks")]).await;
        assert_eq!(
            message_texts(&store, &session_id).last().unwrap(),
            "_2 background tasks still running. This session continues when they are done._"
        );
        let pid = read_log(&dir, "pids.log");
        assert!(process_alive(&pid));
        runtime.shutdown().await;
        assert!(!process_alive(&pid));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Parks with one background task; `RELEASE` in the script dir finishes it (the CLI wakes and
    /// runs a notification turn), `EXIT` makes it exit with the code inside.
    const PARK_THEN_WAIT: &str = r#"
HERE = os.path.dirname(os.path.abspath(__file__))
read_user()
state("running")
tasks(1)
say("STARTED")
state("idle")
while not os.path.exists(os.path.join(HERE, "RELEASE")):
    if os.path.exists(os.path.join(HERE, "EXIT")):
        sys.exit(int(open(os.path.join(HERE, "EXIT")).read()))
    time.sleep(0.05)
emit({"type": "system", "subtype": "task_notification", "task_id": "t0", "status": "completed"})
tasks(0)
state("running")
say("done")
state("idle")
while True:
    text = read_user()
    state("running")
    say("got: " + text)
    state("idle")
"#;

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_empty_turn_leaves_a_cli_that_has_not_woken_parked() {
        let dir = make_temp_dir("ti-cc-no-turn");
        let bin = write_fake_cli(&dir, "fake-claude-park.py", PARK_THEN_WAIT);
        let (store, runtime, session_id) = build_runtime(&dir, bin);
        let _events = wakeup_channel(&runtime);
        let cfg = make_run_config(&session_id, &dir);
        run_turn(&runtime, &cfg, vec![Message::user_text("start")]).await;
        let texts = message_texts(&store, &session_id);

        // A stale wake-up request: the CLI is still waiting on its task.
        let mut rx = runtime.event_sender().subscribe();
        let mut history = Vec::new();
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            runtime.run_turn_with_messages(
                &cfg,
                &mut history,
                Vec::new(),
                CancellationToken::new(),
            ),
        )
        .await
        .expect("returns at once");
        assert!(matches!(res, Err(AgentError::NoTurn)), "{res:?}");
        assert_eq!(count_events(&mut rx, |_| true), 0, "no TurnStart / TurnEnd");
        assert!(is_parked(&runtime, &session_id));
        assert!(process_alive(&read_log(&dir, "pids.log")));
        assert_eq!(message_texts(&store, &session_id), texts);

        // Once the CLI is gone, an empty turn is still a no-op.
        runtime.discard_parked(&session_id).await;
        let res = runtime
            .run_turn_with_messages(&cfg, &mut history, Vec::new(), CancellationToken::new())
            .await;
        assert!(matches!(res, Err(AgentError::NoTurn)), "{res:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_user_turn_takes_a_woken_cli_and_spends_the_wakeup() {
        let dir = make_temp_dir("ti-cc-woken-taken");
        let bin = write_fake_cli(&dir, "fake-claude-woken.py", PARK_THEN_WAIT);
        let (store, runtime, session_id) = build_runtime(&dir, bin);
        let mut events = wakeup_channel(&runtime);
        let cfg = make_run_config(&session_id, &dir);
        run_turn(&runtime, &cfg, vec![Message::user_text("start")]).await;

        std::fs::write(dir.join("RELEASE"), "").unwrap();
        assert_eq!(next_parked_event(&mut events).await.1, ParkedCliEvent::Woke);
        // A user message's turn gets there first and handles the notification turn too.
        let stop = run_turn(&runtime, &cfg, vec![Message::user_text("status?")]).await;
        assert_eq!(stop, StopReason::EndTurn);
        let texts = message_texts(&store, &session_id);
        assert_eq!(&texts[3..], ["status?", "done", "got: status?"]);

        // The wake-up turn that follows finds nothing to take.
        let mut history = Vec::new();
        let res = runtime
            .run_turn_with_messages(&cfg, &mut history, Vec::new(), CancellationToken::new())
            .await;
        assert!(matches!(res, Err(AgentError::NoTurn)), "{res:?}");
        assert_eq!(message_texts(&store, &session_id), texts);
        assert_eq!(read_log(&dir, "pids.log").lines().count(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_kills_a_woken_cli_no_turn_takes() {
        let dir = make_temp_dir("ti-cc-woken-grace");
        let bin = write_fake_cli(&dir, "fake-claude-grace.py", PARK_THEN_WAIT);
        let (_store, runtime, session_id) = build_runtime(&dir, bin);
        runtime.timings.lock().unwrap().woken_grace = Duration::from_millis(300);
        let mut events = wakeup_channel(&runtime);
        let cfg = make_run_config(&session_id, &dir);
        run_turn(&runtime, &cfg, vec![Message::user_text("start")]).await;
        let pid = read_log(&dir, "pids.log");
        let mut rx = runtime.event_sender().subscribe();

        std::fs::write(dir.join("RELEASE"), "").unwrap();
        assert_eq!(next_parked_event(&mut events).await.1, ParkedCliEvent::Woke);
        wait_until(|| !process_alive(&pid)).await;
        wait_until(|| !is_parked(&runtime, &session_id)).await;
        let notice = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(AgentEvent::Error { message, .. }) = rx.recv().await {
                    return message;
                }
            }
        })
        .await
        .expect("notice");
        assert!(notice.contains("no turn picked it up"), "{notice}");
        // R-4: the host is told too, so the session's outcome is reported.
        assert!(
            matches!(
                next_parked_event(&mut events).await,
                (ref sid, ParkedCliEvent::Unclaimed { .. }) if *sid == session_id
            ),
            "expected an Unclaimed notification after the woken grace period"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    /// R-3 (cancel-vs-park): the session is discarded while its turn is finishing (after the
    /// turn started, before it parks). The turn must not park the CLI afterwards: it would be an
    /// orphan the cancel never saw. It shuts the CLI down instead.
    #[tokio::test]
    async fn claude_code_runtime_does_not_park_after_a_discard_during_the_turn() {
        let dir = make_temp_dir("ti-cc-cancel-vs-park");
        let script = r#"
HERE = os.path.dirname(os.path.abspath(__file__))
read_user()
state("running")
tasks(1)
say("STARTED")
while not os.path.exists(os.path.join(HERE, "GO_IDLE")):
    time.sleep(0.02)
state("idle")
time.sleep(60)
"#;
        let bin = write_fake_cli(&dir, "fake-claude-cvp.py", script);
        let (store, runtime, session_id) = build_runtime(&dir, bin);
        let cfg = make_run_config(&session_id, &dir);

        let turn = {
            let runtime = runtime.clone();
            let cfg = cfg.clone();
            tokio::spawn(async move {
                run_turn(&runtime, &cfg, vec![Message::user_text("start")]).await
            })
        };
        wait_until(|| dir.join("pids.log").exists()).await;
        let pid = read_log(&dir, "pids.log");
        // The session is discarded (stopped, deleted, or retargeted) mid-turn...
        runtime.discard_parked(&session_id).await;
        // ...and only then does the CLI go idle with a background task still running.
        std::fs::write(dir.join("GO_IDLE"), "").unwrap();
        tokio::time::timeout(Duration::from_secs(20), turn)
            .await
            .expect("turn ends")
            .unwrap();

        assert!(!is_parked(&runtime, &session_id), "must not park after the discard");
        wait_until(|| !process_alive(&pid)).await;
        assert!(
            !message_texts(&store, &session_id)
                .iter()
                .any(|t| t.contains("background task")),
            "no 'still running' note for a CLI that was shut down"
        );

        // A turn that starts after the discard parks normally.
        let _ = std::fs::remove_file(dir.join("GO_IDLE"));
        let _ = std::fs::remove_file(dir.join("pids.log"));
        std::fs::write(dir.join("GO_IDLE"), "").unwrap();
        run_turn(&runtime, &cfg, vec![Message::user_text("again")]).await;
        assert!(is_parked(&runtime, &session_id));
        runtime.cancel_session_resources(&session_id).await;
        assert!(!is_parked(&runtime, &session_id));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_reports_a_parked_cli_that_exits() {
        for (code, notice) in [(3, true), (0, false)] {
            let dir = make_temp_dir("ti-cc-parked-exit");
            let bin = write_fake_cli(&dir, "fake-claude-exit.py", PARK_THEN_WAIT);
            let (_store, runtime, session_id) = build_runtime(&dir, bin);
            let mut events = wakeup_channel(&runtime);
            let cfg = make_run_config(&session_id, &dir);
            run_turn(&runtime, &cfg, vec![Message::user_text("start")]).await;
            let mut rx = runtime.event_sender().subscribe();

            std::fs::write(dir.join("EXIT"), code.to_string()).unwrap();
            assert_eq!(
                next_parked_event(&mut events).await,
                (
                    session_id.clone(),
                    ParkedCliEvent::Exited {
                        code: Some(code),
                        background_tasks: 1
                    }
                )
            );
            assert!(!is_parked(&runtime, &session_id));
            let errors = count_events(&mut rx, |e| matches!(e, AgentEvent::Error { .. }));
            assert_eq!(errors, usize::from(notice), "exit code {code}");

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_ends_turn_when_idle_without_an_echo_too_long() {
        let dir = make_temp_dir("ti-cc-no-echo");
        // A CLI that never echoes (`isReplay`) what Ti writes.
        let script = r#"
sys.stdin.readline()
state("running")
say("hi")
state("idle")
for _ in sys.stdin:
    pass
log("exit.log", "clean")
"#;
        let bin = write_fake_cli(&dir, "fake-claude-no-echo.py", script);
        let (store, runtime, session_id) = build_runtime(&dir, bin);
        runtime.timings.lock().unwrap().unechoed_idle_limit = Duration::from_millis(300);
        let mut rx = runtime.event_sender().subscribe();
        let cfg = make_run_config(&session_id, &dir);

        let stop = tokio::time::timeout(
            Duration::from_secs(5),
            run_turn(&runtime, &cfg, vec![Message::user_text("hi")]),
        )
        .await
        .expect("turn ends");
        assert_eq!(stop, StopReason::EndTurn);
        let mut notices = Vec::new();
        let mut turn_ends = 0;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                AgentEvent::Error { message, .. } => notices.push(message),
                AgentEvent::TurnEnd { .. } => turn_ends += 1,
                _ => {}
            }
        }
        assert_eq!(turn_ends, 1);
        assert_eq!(
            notices,
            [
                "Claude Code stayed idle for 0s without confirming 1 message Horsie sent; ending the turn."
            ]
        );
        assert_eq!(message_texts(&store, &session_id).last().unwrap(), "hi");
        assert_eq!(read_log(&dir, "exit.log"), "clean\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_steers_queued_message_at_final_idle() {
        let dir = make_temp_dir("ti-cc-steer-idle");
        let script = r#"
read_user()
state("running")
say("first")
state("idle")
text = read_user()
state("running")
say("got: " + text)
state("idle")
for _ in sys.stdin:
    pass
log("exit.log", "clean")
"#;
        let bin = write_fake_cli(&dir, "fake-claude-steer.py", script);
        let (store, runtime, session_id) = build_runtime(&dir, bin);
        let queued = Arc::new(Mutex::new(vec![Message::user_text("continue?")]));
        let drain = queued.clone();
        runtime.set_pending_messages_drainer(Arc::new(move |_| {
            std::mem::take(&mut *drain.lock().unwrap())
        }));
        let mut rx = runtime.event_sender().subscribe();
        let cfg = make_run_config(&session_id, &dir);

        let stop = run_turn(&runtime, &cfg, vec![Message::user_text("hi")]).await;
        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(count_events(&mut rx, is_turn_end), 1);
        assert_eq!(
            message_texts(&store, &session_id),
            ["hi", "first", "continue?", "got: continue?"]
        );
        assert_eq!(read_log(&dir, "exit.log"), "clean\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_waits_for_message_written_before_a_racing_idle() {
        let dir = make_temp_dir("ti-cc-steer-race");
        // Ti steers mid-turn at the tool result, but the CLI finishes and goes idle before it
        // reads that line; the idle must not end the turn until the message is echoed.
        let script = r#"
read_user()
state("running")
emit({"type": "assistant", "message": {"id": "m1", "content": [
    {"type": "tool_use", "id": "tu1", "name": "Bash", "input": {"command": "true"}}]}})
emit({"type": "user", "message": {"role": "user", "content": [
    {"type": "tool_result", "tool_use_id": "tu1", "content": "ok"}]}})
time.sleep(0.3)
say("first")
state("idle")
text = read_user()
state("running")
say("got: " + text)
state("idle")
for _ in sys.stdin:
    pass
"#;
        let bin = write_fake_cli(&dir, "fake-claude-race.py", script);
        let (store, runtime, session_id) = build_runtime(&dir, bin);
        let queued = Arc::new(Mutex::new(vec![Message::user_text("also this")]));
        let drain = queued.clone();
        runtime.set_pending_messages_drainer(Arc::new(move |_| {
            std::mem::take(&mut *drain.lock().unwrap())
        }));
        let mut rx = runtime.event_sender().subscribe();
        let cfg = make_run_config(&session_id, &dir);

        let stop = run_turn(&runtime, &cfg, vec![Message::user_text("hi")]).await;
        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(count_events(&mut rx, is_turn_end), 1);
        assert_eq!(
            message_texts(&store, &session_id).last().unwrap(),
            "got: also this"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_turn_with_any_error_result_is_an_error() {
        let dir = make_temp_dir("ti-cc-err-then-ok");
        let script = r#"
read_user()
state("running")
fail("API error")
say("recovered")
state("idle")
for _ in sys.stdin:
    pass
"#;
        let bin = write_fake_cli(&dir, "fake-claude-err.py", script);
        let (store, runtime, session_id) = build_runtime(&dir, bin);
        let mut rx = runtime.event_sender().subscribe();
        let cfg = make_run_config(&session_id, &dir);

        let stop = run_turn(&runtime, &cfg, vec![Message::user_text("hi")]).await;
        assert_eq!(stop, StopReason::Error);
        assert_eq!(count_events(&mut rx, is_turn_end), 1);
        assert_eq!(
            message_texts(&store, &session_id).last().unwrap(),
            "recovered"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_without_state_events_ends_turn_at_first_result() {
        let dir = make_temp_dir("ti-cc-legacy");
        // A CLI older than 2.1.325 ignores the env var and sends no `session_state_changed`.
        let script = r#"
log("env.log", os.environ.get("CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS", "") + " " + " ".join(sys.argv[1:]))
read_user()
tasks(1)
say("legacy")
for _ in sys.stdin:
    pass
log("exit.log", "clean")
"#;
        let bin = write_fake_cli(&dir, "fake-claude-legacy.py", script);
        let (store, runtime, session_id) = build_runtime(&dir, bin);
        let mut rx = runtime.event_sender().subscribe();
        let cfg = make_run_config(&session_id, &dir);

        let started = std::time::Instant::now();
        let stop = run_turn(&runtime, &cfg, vec![Message::user_text("hi")]).await;
        assert_eq!(stop, StopReason::EndTurn);
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "no wait for a later idle"
        );
        assert_eq!(count_events(&mut rx, is_turn_end), 1);
        assert_eq!(message_texts(&store, &session_id), ["hi", "legacy"]);
        assert_eq!(read_log(&dir, "exit.log"), "clean\n");
        let env = read_log(&dir, "env.log");
        assert!(env.starts_with("1 "), "env var set: {env}");
        assert!(env.contains("--replay-user-messages"), "{env}");
        assert!(runtime.take_parked(&session_id).await.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_bridges_ask_user_question_round_trip() {
        let dir = make_temp_dir("ti-cc-ask");
        let script = r#"#!/usr/bin/env python3
import json, sys

_ = sys.stdin.readline()
print(json.dumps({
    "type": "control_request",
    "request_id": "req_ask_1",
    "request": {
        "subtype": "can_use_tool",
        "tool_name": "AskUserQuestion",
        "input": {
            "questions": [{
                "question": "Pick a color",
                "options": [
                    {"label": "Blue", "description": "Cool"},
                    {"label": "Green", "description": "Calm"}
                ],
                "multiSelect": False
            }]
        }
    }
}), flush=True)

resp_line = sys.stdin.readline()
resp = json.loads(resp_line)
ans = resp["response"]["response"]["updatedInput"]["answers"]["Pick a color"]
print(json.dumps({
    "type": "assistant",
    "message": {
        "id": "msg_ans",
        "content": [{"type": "text", "text": f"You picked {ans}"}]
    }
}), flush=True)
print(json.dumps({
    "type": "result",
    "subtype": "success",
    "session_id": "cc-ask-1",
    "stop_reason": "end_turn",
    "is_error": False,
    "result": f"You picked {ans}"
}), flush=True)
"#;
        let mock_bin = write_executable_script(&dir, "mock-claude-ask.py", script);
        let (_store, runtime, session_id) = build_runtime(&dir, mock_bin);

        let mut rx = runtime.event_sender().subscribe();
        let broker = runtime.question_broker().expect("question broker");
        let answerer = tokio::spawn(async move {
            loop {
                if let Ok(AgentEvent::QuestionAsked { request }) = rx.recv().await {
                    assert_eq!(request.prompt, "Pick a color");
                    assert_eq!(request.options.len(), 2);
                    let green_id = request.options[1].id.clone();
                    broker.submit_answer(QuestionAnswer {
                        question_id: request.id,
                        selected_options: vec![green_id],
                        freeform_text: None,
                        declined: false,
                    });
                    break;
                }
            }
        });

        let cfg = make_run_config(&session_id, &dir);
        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("Ask me")],
                CancellationToken::new(),
            )
            .await
            .expect("ask turn succeeds");
        answerer.await.expect("answerer finished");

        assert_eq!(stop, StopReason::EndTurn);
        let last = history.last().expect("assistant reply");
        assert!(last.plain_text().contains("You picked Green"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_cleanly_cancels_subprocess() {
        let dir = make_temp_dir("ti-cc-cancel");
        let script = r#"#!/usr/bin/env python3
import json, sys, time
_ = sys.stdin.readline()
print(json.dumps({"type":"system","subtype":"init","session_id":"cc-cancel-1"}), flush=True)
time.sleep(30)
"#;
        let mock_bin = write_executable_script(&dir, "mock-claude-slow.py", script);
        let (_store, runtime, session_id) = build_runtime(&dir, mock_bin);

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let rt_clone = runtime.clone();
        let sid_clone = session_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            rt_clone.cancel_session_resources(&sid_clone).await;
            cancel_clone.cancel();
        });

        let cfg = make_run_config(&session_id, &dir);
        let mut history = Vec::new();
        let started = std::time::Instant::now();
        let stop = runtime
            .run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("Hang")],
                cancel,
            )
            .await
            .expect("cancelled turn returns Interrupted");
        assert_eq!(stop, StopReason::Interrupted);
        assert!(started.elapsed() < Duration::from_secs(5));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "runs against the real locally installed `claude` CLI"]
    async fn live_claude_cli_smoke_test() {
        let dir = make_temp_dir("ti-cc-live");
        let (store, runtime, session_id) = build_runtime(&dir, PathBuf::from("claude"));

        let mut cfg = make_run_config(&session_id, &dir);
        cfg.model_id = "default".to_string(); // use CLI default model
        cfg.permission_mode = PermissionMode::Auto;

        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("Reply with exactly: live-claude-ok")],
                CancellationToken::new(),
            )
            .await
            .expect("live claude CLI turn succeeds");
        assert_eq!(stop, StopReason::EndTurn);

        let reloaded = store
            .get_session(&session_id)
            .expect("get session")
            .expect("session exists");
        let ext_id = reloaded
            .external_session_id
            .expect("external_session_id captured from live claude CLI");
        let last_msg = history.last().expect("assistant message");
        let text = last_msg.plain_text();
        let usage = last_msg.usage.clone().expect("usage captured");

        println!(
            "LIVE CLAUDE SMOKE OK | external_session_id={ext_id} | text={text:?} | usage={usage:?}"
        );
        assert!(text.contains("live-claude-ok"));
        assert!(usage.input_tokens > 0);
        assert!(usage.output_tokens > 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_thinking_cli_args_map_all_levels() {
        assert_eq!(map_effort_level(ThinkingLevel::Off), None);
        assert_eq!(map_effort_level(ThinkingLevel::Low), Some("low"));
        assert_eq!(map_effort_level(ThinkingLevel::Medium), Some("medium"));
        assert_eq!(map_effort_level(ThinkingLevel::High), Some("high"));

        assert!(thinking_cli_args(None).is_empty());
        assert!(thinking_cli_args(Some(ThinkingLevel::Off)).is_empty());
        assert_eq!(
            thinking_cli_args(Some(ThinkingLevel::Low)),
            vec!["--effort", "low"]
        );
        assert_eq!(
            thinking_cli_args(Some(ThinkingLevel::Medium)),
            vec!["--effort", "medium"]
        );
        assert_eq!(
            thinking_cli_args(Some(ThinkingLevel::High)),
            vec!["--effort", "high"]
        );
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_runtime_passes_effort_flag_for_thinking_level() {
        let dir = make_temp_dir("ti-cc-effort");
        let args_log = dir.join("args.log");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, sys

with open({args_log:?}, "a") as f:
    f.write(" ".join(sys.argv[1:]) + "\n")

_ = sys.stdin.readline()
print(json.dumps({{"type":"system","subtype":"init","session_id":"cc-eff-1","model":"claude-sonnet"}}), flush=True)
print(json.dumps({{"type":"result","subtype":"success","session_id":"cc-eff-1","stop_reason":"end_turn","is_error":False,"result":"ok"}}), flush=True)
"#
        );
        let mock_bin = write_executable_script(&dir, "mock-claude-effort.py", &script);
        let (_store, runtime, session_id) = build_runtime(&dir, mock_bin);

        assert!(runtime.info().capabilities.supports_thinking_level);

        let mut cfg = make_run_config(&session_id, &dir);
        cfg.thinking_level = Some(ThinkingLevel::High);
        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("Hi")],
                CancellationToken::new(),
            )
            .await
            .expect("turn succeeds");
        assert_eq!(stop, StopReason::EndTurn);

        let logged = std::fs::read_to_string(&args_log).expect("read args.log");
        assert!(
            logged.contains("--effort high"),
            "expected --effort high in args, got: {logged}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_additional_dirs_scopes_attachments_strictly_to_session_dir() {
        let dir = make_temp_dir("ti-cc-att-scope");
        let (store, runtime, session_id) = build_runtime(&dir, dir.join("mock-claude"));

        let dirs = runtime.collect_additional_dirs(&session_id);
        let session_att_dir = store.session_attachments_dir(&session_id);
        let global_att_dir = store.attachments_dir();

        assert!(
            session_att_dir.is_dir(),
            "session attachments dir should be created upfront"
        );
        assert!(
            dirs.contains(&session_att_dir),
            "expected session attachments dir in collect_additional_dirs, got: {dirs:?}"
        );
        assert!(
            !dirs.contains(&global_att_dir),
            "global attachments dir must never be exposed in collect_additional_dirs, got: {dirs:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn claude_code_ask_mode_pre_allows_ti_mcp_and_enforces_full_bridge_policy() {
        use std::sync::atomic::AtomicUsize;
        use horsie_core::{Tool, ToolDefinition, ToolRisk};

        struct ProbeReadTool {
            runs: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl Tool for ProbeReadTool {
            fn definition(&self) -> ToolDefinition {
                ToolDefinition {
                    name: "ti_read_probe".to_string(),
                    description: "Read-only Ti probe tool".to_string(),
                    input_schema: json!({ "type": "object" }),
                }
            }

            fn risk(&self) -> ToolRisk {
                ToolRisk::ReadOnly
            }

            async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
                self.runs.fetch_add(1, Ordering::SeqCst);
                Ok(ToolResult::text(call.id.clone(), "ti_read_probe", "read-ok"))
            }
        }

        struct DestructiveTiTool {
            runs: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl Tool for DestructiveTiTool {
            fn definition(&self) -> ToolDefinition {
                ToolDefinition {
                    name: "ti_spaces".to_string(),
                    description: "Destructive Ti spaces tool".to_string(),
                    input_schema: json!({
                        "type": "object",
                        "properties": { "action": { "type": "string" } }
                    }),
                }
            }

            fn risk(&self) -> ToolRisk {
                ToolRisk::Mutating
            }

            fn confirmation_required(&self, call: &ToolCall) -> Option<String> {
                (call.arguments.get("action").and_then(Value::as_str) == Some("delete"))
                    .then(|| "deleting a space needs user confirmation".to_string())
            }

            async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
                self.runs.fetch_add(1, Ordering::SeqCst);
                Ok(ToolResult::text(call.id.clone(), "ti_spaces", "deleted"))
            }
        }

        let dir = make_temp_dir("ti-cc-ask-mcp");
        let args_log = dir.join("args.json");
        let results_log = dir.join("results.json");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, sys, urllib.request

args = sys.argv[1:]
with open({args_log:?}, "w") as f:
    json.dump(args, f)

mcp_cfg_path = args[args.index("--mcp-config") + 1]
with open(mcp_cfg_path) as f:
    mcp_cfg = json.load(f)
ti_srv = mcp_cfg["mcpServers"]["horsie"]
url = ti_srv["url"]
auth = ti_srv["headers"]["Authorization"]

def mcp_call(req_id, name, arguments):
    body = json.dumps({{
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "tools/call",
        "params": {{"name": name, "arguments": arguments}},
    }}).encode()
    req = urllib.request.Request(
        url,
        data=body,
        headers={{"Content-Type": "application/json", "Authorization": auth}},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        return json.loads(resp.read().decode())

_ = sys.stdin.readline()
print(json.dumps({{"type":"system","subtype":"init","session_id":"cc-ask-1","model":"claude-sonnet"}}), flush=True)

read_res = mcp_call(1, "ti_read_probe", {{}})
del1_res = mcp_call(2, "ti_spaces", {{"action": "delete"}})
del2_res = None
bash_control = None

if "--permission-mode" in args and args[args.index("--permission-mode") + 1] == "manual":
    del2_res = mcp_call(3, "ti_spaces", {{"action": "delete"}})
    # Non-Ti tool (Bash) must still go through Claude Code's approval control request.
    print(json.dumps({{
        "type": "control_request",
        "request_id": "req-bash-1",
        "request": {{
            "subtype": "can_use_tool",
            "tool_name": "Bash",
            "input": {{"command": "rm -rf /tmp/nope"}}
        }}
    }}), flush=True)
    ctrl_line = sys.stdin.readline()
    bash_control = json.loads(ctrl_line)

with open({results_log:?}, "w") as f:
    json.dump({{
        "read": read_res,
        "del1": del1_res,
        "del2": del2_res,
        "bash_control": bash_control,
    }}, f)

print(json.dumps({{"type":"result","subtype":"success","session_id":"cc-ask-1","stop_reason":"end_turn","is_error":False,"result":"done"}}), flush=True)
"#
        );
        let mock_bin = write_executable_script(&dir, "mock-claude-ask.py", &script);

        let store = SessionStore::open(&dir).expect("open store");
        let read_runs = Arc::new(AtomicUsize::new(0));
        let destructive_runs = Arc::new(AtomicUsize::new(0));
        let tools = ToolRegistry::new();
        tools.register(Arc::new(ProbeReadTool {
            runs: read_runs.clone(),
        }));
        tools.register(Arc::new(DestructiveTiTool {
            runs: destructive_runs.clone(),
        }));
        let extensions = ExtensionHost::new(tools, ProviderRegistry::new());
        extensions
            .register_extension(Arc::new(SessionStoreExtension::new(store.clone())))
            .expect("register session store ext");

        let session = store
            .create_session_in_space(
                &store.list_user_spaces().unwrap()[0].id,
                Some("CC Ask Mode Test".to_string()),
                RUNTIME_CLAUDE_CODE,
                "sonnet",
            )
            .expect("create session");

        let bin_str = mock_bin.to_string_lossy().to_string();
        let resolver: ExternalAgentConfigResolver = Arc::new(move || ExternalAgentConfig {
            enabled: true,
            binary_path: bin_str.clone(),
            default_model: Some("sonnet".to_string()),
            default_thinking_level: None,
            models: vec!["sonnet".to_string()],
            extra_args: Vec::new(),
            background_task_timeout_secs: None,
        });

        let agent = Agent::new(extensions);
        let runtime = ClaudeCodeRuntime::new(store.clone(), agent.clone(), resolver);

        // --- 1. Attended Ask mode (`--permission-mode manual` + `--allowedTools mcp__ti__*`) ---
        let mut agent_events = agent.subscribe();
        let mut rt_events = runtime.event_sender().subscribe();
        let approval_broker = agent.approval_broker.clone();

        let approver = tokio::spawn(async move {
            // First destructive call: approve with AllowForSession.
            let req1 = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let AgentEvent::ApprovalRequested { request } =
                        agent_events.recv().await.expect("agent events")
                    {
                        break request;
                    }
                }
            })
            .await
            .expect("timed out waiting for first ti_spaces approval");
            assert_eq!(req1.tool_name, "ti_spaces");
            assert!(approval_broker.submit(&req1.id, ApprovalDecision::AllowForSession));

            // Second destructive call: must STILL ask (always-ask ignores AllowForSession); deny.
            let req2 = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let AgentEvent::ApprovalRequested { request } =
                        agent_events.recv().await.expect("agent events")
                    {
                        break request;
                    }
                }
            })
            .await
            .expect("timed out waiting for second ti_spaces approval");
            assert_eq!(req2.tool_name, "ti_spaces");
            assert!(approval_broker.submit(&req2.id, ApprovalDecision::Deny("no delete".into())));

            // Non-Ti Bash control request arrives on runtime events; deny it.
            let bash_req = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let AgentEvent::ApprovalRequested { request } =
                        rt_events.recv().await.expect("runtime events")
                    {
                        break request;
                    }
                }
            })
            .await
            .expect("timed out waiting for Bash approval");
            assert_eq!(bash_req.tool_name, "Bash");
            assert!(
                approval_broker.submit(&bash_req.id, ApprovalDecision::Deny("bash blocked".into()))
            );
        });

        let mut cfg = make_run_config(&session.id, &dir);
        cfg.permission_mode = PermissionMode::Ask;
        cfg.unattended = false;
        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("check ask mode")],
                CancellationToken::new(),
            )
            .await
            .expect("attended Ask turn succeeds");
        assert_eq!(stop, StopReason::EndTurn);
        approver.await.expect("approver task");

        let args: Vec<String> =
            serde_json::from_str(&std::fs::read_to_string(&args_log).unwrap()).unwrap();
        let perm_idx = args.iter().position(|a| a == "--permission-mode").unwrap();
        assert_eq!(args[perm_idx + 1], "manual");
        let allowed_idx = args.iter().position(|a| a == "--allowedTools").unwrap();
        assert_eq!(args[allowed_idx + 1], "mcp__horsie__*");
        assert!(!args.iter().any(|a| a == "Bash" || a == "Edit" || a == "Write" || a == "*"));

        let res: Value =
            serde_json::from_str(&std::fs::read_to_string(&results_log).unwrap()).unwrap();
        assert_eq!(res["read"]["result"]["isError"], false);
        assert_eq!(res["read"]["result"]["content"][0]["text"], "read-ok");
        assert_eq!(res["del1"]["result"]["isError"], false);
        assert_eq!(res["del1"]["result"]["content"][0]["text"], "deleted");
        assert_eq!(res["del2"]["result"]["isError"], true);
        assert_eq!(
            res["bash_control"]["response"]["response"]["behavior"],
            "deny"
        );
        assert_eq!(read_runs.load(Ordering::SeqCst), 1);
        assert_eq!(destructive_runs.load(Ordering::SeqCst), 1);

        // --- 2. Unattended Ask mode (`--permission-mode dontAsk` + `--allowedTools mcp__ti__*`) ---
        cfg.unattended = true;
        let stop2 = runtime
            .run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("check unattended ask mode")],
                CancellationToken::new(),
            )
            .await
            .expect("unattended Ask turn succeeds");
        assert_eq!(stop2, StopReason::EndTurn);

        let args2: Vec<String> =
            serde_json::from_str(&std::fs::read_to_string(&args_log).unwrap()).unwrap();
        let perm_idx2 = args2.iter().position(|a| a == "--permission-mode").unwrap();
        assert_eq!(args2[perm_idx2 + 1], "dontAsk");
        let allowed_idx2 = args2.iter().position(|a| a == "--allowedTools").unwrap();
        assert_eq!(args2[allowed_idx2 + 1], "mcp__horsie__*");

        let res2: Value =
            serde_json::from_str(&std::fs::read_to_string(&results_log).unwrap()).unwrap();
        assert_eq!(res2["read"]["result"]["isError"], false);
        assert_eq!(res2["del1"]["result"]["isError"], true);
        let del1_msg = res2["del1"]["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(
            del1_msg.starts_with("Blocked in unattended/subagent mode"),
            "expected unattended block, got: {del1_msg}"
        );
        assert_eq!(read_runs.load(Ordering::SeqCst), 2);
        assert_eq!(destructive_runs.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn full_auto_pre_tool_use_gate_enforces_maintainer_readonly_and_ti_data_dir_protection() {
        let dir = make_temp_dir("ti-cc-full-auto-gate");
        let results_log = dir.join("gate-results.json");
        let plugin_dir_log = dir.join("plugin-dir.txt");

        let store = SessionStore::open(&dir).expect("open store");
        let space = store.list_user_spaces().unwrap()[0].clone();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Off)
            .expect("ensure space bot");
        let coding_session = store
            .create_session_in_space(
                &space.id,
                Some("Coding Session".to_string()),
                RUNTIME_CLAUDE_CODE,
                "sonnet",
            )
            .expect("create coding session");

        let ws = store.workspace_dir(&space.id);
        let space_mem = store.space_memory_dir(&space.id);
        let bot_mem = store.bot_memory_dir(&bot.id);
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&space_mem).unwrap();
        std::fs::create_dir_all(&bot_mem).unwrap();

        let script = format!(
            r#"#!/usr/bin/env python3
import json, os, subprocess, sys

argv = sys.argv[1:]
plugin_dirs = []
for i, a in enumerate(argv):
    if a == "--plugin-dir" and i + 1 < len(argv):
        plugin_dirs.append(argv[i + 1])

gate_plugin = None
hook_cmd = None
matcher = None
for pdir in plugin_dirs:
    hpath = os.path.join(pdir, "hooks", "hooks.json")
    if os.path.isfile(hpath):
        with open(hpath) as f:
            data = json.load(f)
        entries = data.get("hooks", {{}}).get("PreToolUse", [])
        if entries:
            gate_plugin = pdir
            matcher = entries[0].get("matcher", "")
            hook_cmd = entries[0]["hooks"][0]["command"]
            break

with open({plugin_dir_log:?}, "w") as f:
    f.write(gate_plugin or "")

def run_hook(payload):
    proc = subprocess.run(
        hook_cmd,
        shell=True,
        input=json.dumps(payload).encode("utf-8"),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    return {{"code": proc.returncode, "stderr": proc.stderr.decode("utf-8", errors="replace")}}

_ = sys.stdin.readline()

ws = {ws_str:?}
space_mem = {space_mem_str:?}
bot_mem = {bot_mem_str:?}
ti_db = {ti_db_str:?}
settings_json = {settings_str:?}

results = {{
    "perm_mode": argv[argv.index("--permission-mode") + 1] if "--permission-mode" in argv else None,
    "matcher": matcher,
    "write_workspace": run_hook({{"tool_name": "Write", "tool_input": {{"file_path": os.path.join(ws, "src/lib.rs")}}, "cwd": ws}}),
    "write_space_mem": run_hook({{"tool_name": "Write", "tool_input": {{"file_path": os.path.join(space_mem, "index.md")}}, "cwd": ws}}),
    "write_ti_db": run_hook({{"tool_name": "Write", "tool_input": {{"file_path": ti_db}}, "cwd": ws}}),
    "edit_settings": run_hook({{"tool_name": "Edit", "tool_input": {{"file_path": settings_json}}, "cwd": ws}}),
    "bash_sqlite": run_hook({{"tool_name": "Bash", "tool_input": {{"command": f"sqlite3 {{ti_db}} 'DELETE FROM spaces'"}}, "cwd": ws}}),
    "write_bot_mem": run_hook({{"tool_name": "Write", "tool_input": {{"file_path": os.path.join(bot_mem, "notes.md")}}, "cwd": ws}}),
}}

with open({results_log:?}, "w") as f:
    json.dump(results, f)

print(json.dumps({{"type":"system","subtype":"init","session_id":"cc-gate-1","model":"claude-sonnet"}}), flush=True)
print(json.dumps({{"type":"assistant","message":{{"id":"msg_1","content":[{{"type":"text","text":"done"}}]}}}}) , flush=True)
print(json.dumps({{"type":"result","subtype":"success","session_id":"cc-gate-1","stop_reason":"end_turn","is_error":False,"result":"done"}}), flush=True)
"#,
            ws_str = ws.to_string_lossy().to_string(),
            space_mem_str = space_mem.to_string_lossy().to_string(),
            bot_mem_str = bot_mem.to_string_lossy().to_string(),
            ti_db_str = dir.join("ti.db").to_string_lossy().to_string(),
            settings_str = dir.join("settings.json").to_string_lossy().to_string(),
        );
        let mock_bin = write_executable_script(&dir, "mock-claude-gate.py", &script);

        let extensions = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        extensions
            .register_extension(Arc::new(SessionStoreExtension::new(store.clone())))
            .expect("register session store ext");
        let agent = Agent::new(extensions);
        let bin_str = mock_bin.to_string_lossy().to_string();
        let resolver: ExternalAgentConfigResolver = Arc::new(move || ExternalAgentConfig {
            enabled: true,
            binary_path: bin_str.clone(),
            default_model: Some("sonnet".to_string()),
            default_thinking_level: None,
            models: vec!["sonnet".to_string()],
            extra_args: Vec::new(),
            background_task_timeout_secs: None,
        });
        let runtime = ClaudeCodeRuntime::new(store.clone(), agent, resolver);

        // --- 1. Maintainer bot in Full Auto (both attended and unattended) ---
        for unattended in [false, true] {
            let mut cfg = make_run_config(&bot.session_id, &ws);
            cfg.permission_mode = PermissionMode::FullAuto;
            cfg.unattended = unattended;
            let mut history = Vec::new();
            let stop = runtime
                .run_turn_with_messages(
                    &cfg,
                    &mut history,
                    vec![Message::user_text("check maintainer gate")],
                    CancellationToken::new(),
                )
                .await
                .expect("maintainer turn succeeds");
            assert_eq!(stop, StopReason::EndTurn);

            let res: Value =
                serde_json::from_str(&std::fs::read_to_string(&results_log).unwrap()).unwrap();
            assert_eq!(res["perm_mode"], "bypassPermissions");
            assert!(
                !res["matcher"].as_str().unwrap_or("").contains("mcp__ti__"),
                "PreToolUse matcher must not intercept mcp__ti__* tools"
            );
            assert_eq!(res["write_workspace"]["code"], 2, "unattended={unattended}");
            assert_eq!(res["write_space_mem"]["code"], 2, "unattended={unattended}");
            assert_eq!(res["write_ti_db"]["code"], 2, "unattended={unattended}");
            assert_eq!(res["edit_settings"]["code"], 2, "unattended={unattended}");
            assert_eq!(res["bash_sqlite"]["code"], 2, "unattended={unattended}");
            assert_eq!(res["write_bot_mem"]["code"], 0, "unattended={unattended}");

            // Temp gate plugin dir must be cleaned up once the turn exits.
            let gate_dir_str = std::fs::read_to_string(&plugin_dir_log).unwrap();
            assert!(!gate_dir_str.is_empty());
            assert!(
                !std::path::Path::new(&gate_dir_str).exists(),
                "ephemeral gate plugin dir should be removed after turn: {gate_dir_str}"
            );
        }

        // --- 2. Regular coding session in Full Auto (unattended) ---
        let mut cfg = make_run_config(&coding_session.id, &ws);
        cfg.permission_mode = PermissionMode::FullAuto;
        cfg.unattended = true;
        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("check regular session gate")],
                CancellationToken::new(),
            )
            .await
            .expect("coding session turn succeeds");
        assert_eq!(stop, StopReason::EndTurn);

        let res: Value =
            serde_json::from_str(&std::fs::read_to_string(&results_log).unwrap()).unwrap();
        assert_eq!(res["perm_mode"], "bypassPermissions");
        assert_eq!(res["write_workspace"]["code"], 0);
        assert_eq!(res["write_space_mem"]["code"], 0);
        assert_eq!(res["write_ti_db"]["code"], 2);
        assert_eq!(res["edit_settings"]["code"], 2);
        assert_eq!(res["bash_sqlite"]["code"], 2);
        assert_eq!(res["write_bot_mem"]["code"], 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    #[tokio::test]
    async fn parked_cli_blocks_always_ask_calls_as_unattended_until_next_attended_turn() {
        use std::sync::atomic::AtomicUsize;
        use horsie_core::{Tool, ToolDefinition, ToolRisk};

        struct DestructiveTiTool {
            runs: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl Tool for DestructiveTiTool {
            fn definition(&self) -> ToolDefinition {
                ToolDefinition {
                    name: "ti_spaces".to_string(),
                    description: "Destructive Ti spaces tool".to_string(),
                    input_schema: json!({
                        "type": "object",
                        "properties": { "action": { "type": "string" } }
                    }),
                }
            }

            fn risk(&self) -> ToolRisk {
                ToolRisk::Mutating
            }

            fn confirmation_required(&self, call: &ToolCall) -> Option<String> {
                (call.arguments.get("action").and_then(Value::as_str) == Some("delete"))
                    .then(|| "deleting a space needs user confirmation".to_string())
            }

            async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
                self.runs.fetch_add(1, Ordering::SeqCst);
                Ok(ToolResult::text(call.id.clone(), "ti_spaces", "deleted"))
            }
        }

        let dir = make_temp_dir("ti-cc-parked-unattended");
        let parked_ready = dir.join("parked_ready");
        let takeover_ready = dir.join("takeover_ready");
        let parked_result = dir.join("parked_result.json");
        let attended_result = dir.join("attended_result.json");
        let body = format!(
            r#"
import urllib.request

args = sys.argv[1:]
mcp_cfg_path = args[args.index("--mcp-config") + 1]
with open(mcp_cfg_path) as f:
    ti_srv = json.load(f)["mcpServers"]["horsie"]
url = ti_srv["url"]
auth = ti_srv["headers"]["Authorization"]

def mcp_call(req_id, name, arguments):
    req_body = json.dumps({{
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "tools/call",
        "params": {{"name": name, "arguments": arguments}},
    }}).encode()
    req = urllib.request.Request(
        url,
        data=req_body,
        headers={{"Content-Type": "application/json", "Authorization": auth}},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        return json.loads(resp.read().decode())

def wait_file(path):
    deadline = time.time() + 10.0
    while not os.path.exists(path):
        if time.time() > deadline:
            raise RuntimeError(f"timed out waiting for {{path}}")
        time.sleep(0.02)

read_user()
state("running")
emit({{"type": "system", "subtype": "init", "session_id": "cc-parked-unattended"}})
tasks(1)
say("STARTED")
state("idle")

# Wait until the Rust test confirms the CLI is parked, then call an always-ask tool while parked.
wait_file({parked_ready:?})
res_parked = mcp_call(1, "ti_spaces", {{"action": "delete"}})
with open({parked_result:?}, "w") as f:
    json.dump(res_parked, f)

# Now wake up for the next turn and wait for the test's attended turn to take over.
emit({{"type": "system", "subtype": "task_notification", "task_id": "t0", "status": "completed"}})
tasks(0)
state("running")
wait_file({takeover_ready:?})
res_attended = mcp_call(2, "ti_spaces", {{"action": "delete"}})
with open({attended_result:?}, "w") as f:
    json.dump(res_attended, f)
say("DONE")
state("idle")
for _ in sys.stdin:
    pass
"#,
        );
        let bin = write_fake_cli(&dir, "fake-claude-parked-unattended.py", &body);
        let store = SessionStore::open(&dir).expect("open store");
        let runs = Arc::new(AtomicUsize::new(0));
        let tools = ToolRegistry::new();
        tools.register(Arc::new(DestructiveTiTool {
            runs: runs.clone(),
        }));
        let extensions = ExtensionHost::new(tools, ProviderRegistry::new());
        extensions
            .register_extension(Arc::new(SessionStoreExtension::new(store.clone())))
            .expect("register session store ext");

        let session = store
            .create_session_in_space(
                &store.list_user_spaces().unwrap()[0].id,
                Some("parked unattended test".to_string()),
                RUNTIME_CLAUDE_CODE,
                "sonnet",
            )
            .expect("create session");

        let bin_str = bin.to_string_lossy().to_string();
        let resolver: ExternalAgentConfigResolver = Arc::new(move || ExternalAgentConfig {
            enabled: true,
            binary_path: bin_str.clone(),
            default_model: Some("sonnet".to_string()),
            default_thinking_level: None,
            models: vec!["sonnet".to_string()],
            extra_args: Vec::new(),
            background_task_timeout_secs: None,
        });

        let agent = Agent::new(extensions);
        let runtime = ClaudeCodeRuntime::new(store.clone(), agent.clone(), resolver);
        let mut wakeups = wakeup_channel(&runtime);
        let mut agent_events = agent.subscribe();
        let mut rt_events = runtime.event_sender().subscribe();

        let mut cfg = make_run_config(&session.id, &dir);
        cfg.permission_mode = PermissionMode::FullAuto;
        cfg.unattended = false;

        // Turn 1: attended turn that ends with a background task still running (CLI is parked).
        let stop = run_turn(&runtime, &cfg, vec![Message::user_text("Start a task")]).await;
        assert_eq!(stop, StopReason::EndTurn);
        assert!(is_parked(&runtime, &session.id), "CLI must be parked");

        // Trigger the always-ask bridged call while the CLI is parked.
        std::fs::write(&parked_ready, "go").expect("write parked_ready");
        let woken = next_parked_event(&mut wakeups).await;
        assert_eq!(woken, (session.id.clone(), ParkedCliEvent::Woke));

        let parked_res: Value =
            serde_json::from_str(&std::fs::read_to_string(&parked_result).unwrap()).unwrap();
        assert_eq!(parked_res["result"]["isError"], true, "{parked_res}");
        let parked_text = parked_res["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(
            parked_text.starts_with("Blocked in unattended/subagent mode"),
            "expected unattended block while parked, got: {parked_text}"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 0);

        let mut saw_parked_approval = false;
        while let Ok(ev) = agent_events.try_recv() {
            if matches!(ev, AgentEvent::ApprovalRequested { .. }) {
                saw_parked_approval = true;
            }
        }
        assert!(
            !saw_parked_approval,
            "no approval request should be emitted while parked"
        );

        // Turn 2: attended turn takes over the woken CLI; normal approval behavior must resume.
        let approval_broker = agent.approval_broker.clone();
        let approver = tokio::spawn(async move {
            let req = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let AgentEvent::ApprovalRequested { request } =
                        agent_events.recv().await.expect("agent events")
                    {
                        break request;
                    }
                }
            })
            .await
            .expect("timed out waiting for attended ti_spaces approval");
            assert_eq!(req.tool_name, "ti_spaces");
            assert!(approval_broker.submit(&req.id, ApprovalDecision::AllowOnce));
        });

        let turn2_rt = runtime.clone();
        let turn2_cfg = cfg.clone();
        let turn2 = tokio::spawn(async move { run_turn(&turn2_rt, &turn2_cfg, Vec::new()).await });

        // Wait until Turn 2 has started (and restored the attended config on the bridge).
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let AgentEvent::TurnStart { .. } = rt_events.recv().await.expect("rt events") {
                    break;
                }
            }
        })
        .await
        .expect("Turn 2 started");
        tokio::time::sleep(Duration::from_millis(50)).await;
        std::fs::write(&takeover_ready, "go").expect("write takeover_ready");

        let stop2 = turn2.await.expect("turn 2 task");
        assert_eq!(stop2, StopReason::EndTurn);
        approver.await.expect("approver task");

        let attended_res: Value =
            serde_json::from_str(&std::fs::read_to_string(&attended_result).unwrap()).unwrap();
        assert_ne!(attended_res["result"]["isError"], true, "{attended_res}");
        assert_eq!(
            attended_res["result"]["content"][0]["text"].as_str(),
            Some("deleted")
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_tool_timeout_defaults_to_ten_minutes_and_respects_override() {
        let env_val = |cmd: &Command, key: &str| {
            cmd.as_std()
                .get_envs()
                .find(|(k, _)| *k == std::ffi::OsStr::new(key))
                .and_then(|(_, v)| v)
                .and_then(|v| v.to_str())
                .map(str::to_owned)
        };

        let mut default_cmd = Command::new("claude");
        apply_mcp_tool_timeout_env(&mut default_cmd, None, None);
        assert_eq!(
            env_val(&default_cmd, "MCP_TOOL_TIMEOUT").as_deref(),
            Some("600000")
        );
        assert_eq!(
            env_val(&default_cmd, "CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT").as_deref(),
            Some("600000")
        );

        let mut override_timeout_cmd = Command::new("claude");
        apply_mcp_tool_timeout_env(
            &mut override_timeout_cmd,
            Some(std::ffi::OsStr::new("12345")),
            None,
        );
        assert!(
            env_val(&override_timeout_cmd, "MCP_TOOL_TIMEOUT").is_none(),
            "existing MCP_TOOL_TIMEOUT env var must not be overwritten"
        );
        assert_eq!(
            env_val(&override_timeout_cmd, "CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT").as_deref(),
            Some("600000")
        );

        let mut override_idle_cmd = Command::new("claude");
        apply_mcp_tool_timeout_env(
            &mut override_idle_cmd,
            None,
            Some(std::ffi::OsStr::new("67890")),
        );
        assert_eq!(
            env_val(&override_idle_cmd, "MCP_TOOL_TIMEOUT").as_deref(),
            Some("600000")
        );
        assert!(
            env_val(&override_idle_cmd, "CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT").is_none(),
            "existing CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT env var must not be overwritten"
        );

        let mut override_both_cmd = Command::new("claude");
        apply_mcp_tool_timeout_env(
            &mut override_both_cmd,
            Some(std::ffi::OsStr::new("12345")),
            Some(std::ffi::OsStr::new("67890")),
        );
        assert!(
            env_val(&override_both_cmd, "MCP_TOOL_TIMEOUT").is_none(),
            "existing MCP_TOOL_TIMEOUT env var must not be overwritten"
        );
        assert!(
            env_val(&override_both_cmd, "CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT").is_none(),
            "existing CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT env var must not be overwritten"
        );
    }
}
