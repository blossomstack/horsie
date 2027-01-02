//! Antigravity CLI runtime: drives `agy acp` over the Agent Client Protocol (see [`crate::acp`]).
//!
//! Keeps one `agy acp` process alive per active session (with idle TTL eviction, immediate teardown
//! on `cancel_session_resources`, and clean reaping on `shutdown`) so consecutive turns reuse the
//! warm connection without cold-spawning `agy` and contending on the system keyring. On cold start
//! or respawn, the conversation is reattached with `session/resume` (no history replay) from the
//! session's `external_session_id`.
//!
//! Horsie external-runtime integration:
//! - **MCP**: Ti's session-scoped tools (`space_issues`, `space_sessions`, `bot_inbox`, `schedule`,
//!   `ti_*`, `ask_user`, etc.) are served over [`LocalMcpBridge`] (`name: "ti"`, eagerly loaded),
//!   and space/bot `.mcp.json` servers are forwarded natively in ACP `mcpServers`.
//! - **Skills, `agent.md`, Memories**: [`prepare_bridge_context`] runs all `before_model_request`
//!   hooks (injecting `AGENT.md`, bot `agent.md`, space/bot memory indexes, skills, subagents, and
//!   custom-plugin instructions) into `_meta.antigravity.systemPrompt.append`, while
//!   `additionalDirectories` grants workspace access to memory, plugin/skill, and bot directories.
//! - **Permissions & Approvals**: Ti bridge tools are authorized through Ti's [`BridgePolicy`];
//!   all other agy tools follow Ti's [`PermissionMode`] and interactive [`ApprovalBroker`].

use crate::acp::{
    ACP_PROTOCOL_VERSION, AcpConnection, Inbound, RPC_RESOURCE_NOT_FOUND, RpcError, RpcResult,
    TurnAccumulator, TurnOutput, parse_prompt_usage, permission_outcome, pick_permission_option,
    prompt_blocks,
};
use crate::agy_auth::check_agy_auth_status;
use crate::claude_code::ExternalAgentConfigResolver;
use crate::cli_probe::{
    CLI_PROBE_TIMEOUT, parse_agy_models, parse_agy_version, resolve_cli_binary, run_cli_capture,
    version_check_failed_message,
};
use crate::mcp::{DiscoveredMcpServer, McpTransportConfig, discover_mcp_servers_from_store};
use crate::mcp_bridge::{BridgePolicy, LocalMcpBridge, prepare_bridge_context};
use crate::session_store::SessionStore;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;
use horsie_core::{
    AGY_STANDARD_MODELS, Agent, AgentError, AgentEvent, AgentRunConfig, AgentRuntime,
    ApprovalBroker, ApprovalDecision, ApprovalRequest, ExtensionHost, ExternalAgentConfig, Message,
    PendingMessagesDrainer, PermissionMode, PluginProfileOwner, PolicyDecisionSource,
    QuestionBroker, RUNTIME_AGY, Result, RuntimeCapabilities, RuntimeInfo, RuntimeProbeInfo,
    StopReason, ThinkingLevel, Tool, ToolContext, new_id,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// Name of Ti's MCP bridge server as registered with agy.
const TI_MCP_SERVER: &str = "horsie";
/// How long a cancelled turn may take to report `cancelled` before the process is killed.
const CANCEL_GRACE: Duration = Duration::from_secs(5);
/// Timeout for setup requests (`initialize`, `session/new`, ...), which start agy's backend.
const SETUP_TIMEOUT: Duration = Duration::from_secs(120);
/// Timeout for `agy models` during probe (may cold-start the CLI auth/model check).
const MODELS_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Default backoff before retrying a transient `Authentication required` error at boot.
const DEFAULT_AUTH_RETRY_BACKOFF: Duration = Duration::from_millis(1500);
/// Default idle TTL for kept-alive `agy acp` processes.
const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(15 * 60);
/// Default idle-hang watchdog timeout for active `agy acp` turns (10 minutes).
pub const DEFAULT_IDLE_HANG_TIMEOUT: Duration = Duration::from_secs(600);
/// Environment variable overriding [`DEFAULT_IDLE_HANG_TIMEOUT`] in seconds.
pub const ACP_IDLE_HANG_TIMEOUT_ENV: &str = "HORSIE_ACP_IDLE_HANG_TIMEOUT_SECS";
/// Stable error message marker emitted when the ACP idle-hang watchdog terminates a wedged turn.
pub const ACP_IDLE_HANG_ERROR_MARKER: &str = "ACP turn idle-hang watchdog";
/// Internal JSON-RPC error code used when a turn is aborted by the ACP idle-hang watchdog.
const RPC_IDLE_HANG_TIMEOUT: i64 = -32099;
/// Maximum size of prior Ti session history handed off when starting a fresh agy conversation
/// (e.g. after switching a session or bot from Claude Code / Native / Pi to Antigravity).
const MAX_HANDOFF_HISTORY_BYTES: usize = 24 * 1024;

/// Returns `true` when an error message came from the ACP idle-hang watchdog.
pub fn is_acp_idle_hang_message(msg: &str) -> bool {
    msg.contains(ACP_IDLE_HANG_ERROR_MARKER)
}

fn default_idle_hang_timeout() -> Duration {
    std::env::var(ACP_IDLE_HANG_TIMEOUT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_IDLE_HANG_TIMEOUT)
}

type Conn = AcpConnection<ChildStdin>;

#[derive(Debug, Clone, Copy)]
struct AgyTimings {
    auth_retry_backoff: Duration,
    idle_ttl: Duration,
    idle_hang_timeout: Duration,
    cancel_grace: Duration,
}

impl Default for AgyTimings {
    fn default() -> Self {
        Self {
            auth_retry_backoff: DEFAULT_AUTH_RETRY_BACKOFF,
            idle_ttl: DEFAULT_IDLE_TTL,
            idle_hang_timeout: default_idle_hang_timeout(),
            cancel_grace: CANCEL_GRACE,
        }
    }
}

struct ActiveWorker {
    cancel: CancellationToken,
    force_kill: CancellationToken,
    pid: Option<u32>,
}

/// External [`AgentRuntime`] backed by the Antigravity CLI (`agy acp`).
pub struct AgyRuntime {
    store: Arc<SessionStore>,
    agent: Arc<Agent>,
    extensions: Arc<ExtensionHost>,
    question_broker: Arc<QuestionBroker>,
    approval_broker: Arc<ApprovalBroker>,
    config_resolver: ExternalAgentConfigResolver,
    pending_messages_drainer: RwLock<Option<PendingMessagesDrainer>>,
    mcp_manager: RwLock<Option<Arc<crate::mcp::McpManager>>>,
    events: broadcast::Sender<AgentEvent>,
    active_workers: Mutex<HashMap<String, ActiveWorker>>,
    steer_notifiers: Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
    kept_alive: Arc<Mutex<HashMap<String, KeptAliveEntry>>>,
    next_kept_alive_gen: AtomicU64,
    timings: Mutex<AgyTimings>,
}

/// How a `session/request_permission` is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionRoute {
    /// Allowed without asking.
    Allow,
    /// Rejected without asking (unattended runs).
    Deny,
    /// Ask the user through Ti's approval broker.
    AskUser,
}

/// Routes an agy permission request. Ti's own bridge tools are always allowed here: the bridge
/// applies Ti's policy itself (including the always-ask confirmation for destructive `ti_*`
/// actions), so asking at the agy level too would double-prompt or, unattended, block them.
pub fn permission_route(
    tool_call: &Value,
    mode: PermissionMode,
    unattended: bool,
) -> PermissionRoute {
    if is_ti_bridge_tool(tool_call) || mode == PermissionMode::FullAuto {
        PermissionRoute::Allow
    } else if unattended {
        PermissionRoute::Deny
    } else {
        PermissionRoute::AskUser
    }
}

/// True for calls into Ti's MCP bridge: `mcp_ti_<tool>` (eager tools) or agy's lazy
/// `call_mcp_tool` with `ServerName: "ti"`.
pub fn is_ti_bridge_tool(tool_call: &Value) -> bool {
    let name = tool_call.get("name").and_then(Value::as_str).unwrap_or("");
    if name.starts_with(&format!("mcp_{TI_MCP_SERVER}_")) {
        return true;
    }
    name == "call_mcp_tool"
        && tool_call
            .get("rawInput")
            .or_else(|| tool_call.get("args"))
            .and_then(|a| a.get("ServerName"))
            .and_then(Value::as_str)
            == Some(TI_MCP_SERVER)
}

/// Ti permission mode -> agy session mode (`default`, `accept-edits`, `auto`, `plan`).
pub fn map_agy_mode(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Plan => "plan",
        PermissionMode::Ask => "default",
        PermissionMode::Auto | PermissionMode::FullAuto => "auto",
    }
}

/// Ti thinking level -> agy's `thought_level` config option.
pub fn map_agy_thought_level(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off | ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
    }
}

/// Builds the ACP `mcpServers` list combining Ti's loopback MCP bridge with any enabled
/// space- or bot-scoped `.mcp.json` servers.
pub fn build_acp_mcp_servers(
    bridge: Option<&LocalMcpBridge>,
    extra_servers: &[DiscoveredMcpServer],
) -> Vec<Value> {
    partition_acp_mcp_servers(bridge, extra_servers).0
}

/// Partitions scoped `.mcp.json` servers into ACP `mcpServers` entries and servers skipped because
/// they contain `{{secret:}}` handles (which are unsupported in the `agy` runtime).
fn partition_acp_mcp_servers(
    bridge: Option<&LocalMcpBridge>,
    extra_servers: &[DiscoveredMcpServer],
) -> (Vec<Value>, Vec<DiscoveredMcpServer>) {
    let mut out = Vec::new();
    let mut skipped_secret_servers = Vec::new();
    if let Some(b) = bridge {
        out.push(json!({
            "type": "http",
            "name": TI_MCP_SERVER,
            "url": b.url(),
            "headers": [{"name": "Authorization", "value": format!("Bearer {}", b.bearer_token())}],
        }));
    }
    for srv in extra_servers {
        if !srv.enabled || srv.name == TI_MCP_SERVER {
            continue;
        }
        // agy is its own MCP client: filling `{{secret:}}` handles here would hand plaintext to
        // it, outside Horsie's per-connection scrubber, redirect guard, and origin check
        // (#HorsieDev/262). Such servers are unsupported in this runtime.
        if crate::mcp::config_has_secret_handles(&srv.transport) {
            tracing::warn!(
                server = %srv.name,
                "MCP server uses secret handles, which are unsupported in the agy runtime; skipping it"
            );
            skipped_secret_servers.push(srv.clone());
            continue;
        }
        match &srv.transport {
            McpTransportConfig::Stdio { command, args, env } => {
                let env_list: Vec<Value> = env
                    .iter()
                    .map(|(k, v)| json!({"name": k, "value": v}))
                    .collect();
                out.push(json!({
                    "name": srv.name,
                    "command": command,
                    "args": args,
                    "env": env_list,
                }));
            }
            McpTransportConfig::Http { url, headers } => {
                let header_list: Vec<Value> = headers
                    .iter()
                    .map(|(k, v)| json!({"name": k, "value": v}))
                    .collect();
                out.push(json!({
                    "type": "http",
                    "name": srv.name,
                    "url": url,
                    "headers": header_list,
                }));
            }
        }
    }
    (out, skipped_secret_servers)
}

struct ActiveWorkerGuard<'a> {
    map: &'a Mutex<HashMap<String, ActiveWorker>>,
    session_id: String,
}

impl Drop for ActiveWorkerGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.map.lock() {
            guard.remove(&self.session_id);
        }
    }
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

enum PromptEnd {
    Done(Value),
    Failed(RpcError),
    Cancelled,
    IdleHang {
        idle_duration: Duration,
        worker_pid: Option<u32>,
    },
}

/// Identity key for reusing a kept-alive `agy acp` process across turns.
/// Intentionally keyed only on `(external_session_id, binary, working_dir)` — never on
/// `system_prompt` (e.g. `memory/index.md` edits) — so the live conversation preserves its
/// prompt prefix and KV cache without accidental respawns.
#[derive(Debug, Clone, PartialEq, Eq)]
struct KeepAliveKey {
    external_session_id: String,
    binary: String,
    working_dir: PathBuf,
}

struct BootSpec {
    binary: String,
    extra_args: Vec<String>,
    working_dir: PathBuf,
    system_prompt: Option<String>,
    additional_dirs: Vec<String>,
}

struct LiveAgyProcess {
    child: Child,
    conn: Arc<Conn>,
    inbound: mpsc::UnboundedReceiver<Inbound>,
    stderr_tail: Arc<Mutex<Vec<String>>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    bridge: Option<LocalMcpBridge>,
    key: KeepAliveKey,
}

impl LiveAgyProcess {
    fn is_alive(&mut self) -> bool {
        if self.inbound.is_closed() {
            return false;
        }
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn shutdown_resources(self) {
        let Self {
            conn,
            stderr_task,
            bridge,
            ..
        } = self;
        drop(conn);
        if let Some(mut task) = stderr_task
            && tokio::time::timeout(Duration::from_millis(200), &mut task)
                .await
                .is_err()
        {
            task.abort();
        }
        if let Some(b) = bridge {
            b.shutdown().await;
        }
    }

    async fn kill(self) -> String {
        let Self {
            mut child,
            conn,
            stderr_tail,
            stderr_task,
            bridge,
            ..
        } = self;
        drop(conn);
        let _ = child.kill().await;
        let _ = child.wait().await;
        if let Some(mut task) = stderr_task
            && tokio::time::timeout(Duration::from_millis(200), &mut task)
                .await
                .is_err()
        {
            task.abort();
        }
        if let Some(b) = bridge {
            b.shutdown().await;
        }
        stderr_tail.lock().map(|g| g.join("\n")).unwrap_or_default()
    }
}

struct KeptAliveEntry {
    generation: u64,
    pid: Option<u32>,
    take: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<Option<LiveAgyProcess>>,
}

async fn watch_idle_agy(
    pool: Weak<Mutex<HashMap<String, KeptAliveEntry>>>,
    session_id: String,
    generation: u64,
    mut proc: LiveAgyProcess,
    idle_ttl: Duration,
    mut take_rx: oneshot::Receiver<()>,
) -> Option<LiveAgyProcess> {
    let sleep = tokio::time::sleep(idle_ttl);
    tokio::pin!(sleep);
    tokio::select! {
        biased;
        res = &mut take_rx => {
            if res.is_ok() {
                Some(proc)
            } else {
                proc.kill().await;
                None
            }
        }
        status = proc.child.wait() => {
            tracing::info!(session_id = %session_id, ?status, "kept-alive agy acp exited while idle");
            proc.shutdown_resources().await;
            if let Some(pool) = pool.upgrade()
                && let Ok(mut guard) = pool.lock()
                && guard.get(&session_id).map(|e| e.generation) == Some(generation)
            {
                guard.remove(&session_id);
            }
            None
        }
        _ = &mut sleep => {
            tracing::info!(
                session_id = %session_id,
                idle_secs = idle_ttl.as_secs(),
                "evicting idle kept-alive agy acp process"
            );
            proc.kill().await;
            if let Some(pool) = pool.upgrade()
                && let Ok(mut guard) = pool.lock()
                && guard.get(&session_id).map(|e| e.generation) == Some(generation)
            {
                guard.remove(&session_id);
            }
            None
        }
    }
}

enum BootError {
    Spawn(String),
    Rpc { err: RpcError, stderr_tail: String },
}

impl AgyRuntime {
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
            mcp_manager: RwLock::new(None),
            events,
            active_workers: Mutex::new(HashMap::new()),
            steer_notifiers: Mutex::new(HashMap::new()),
            kept_alive: Arc::new(Mutex::new(HashMap::new())),
            next_kept_alive_gen: AtomicU64::new(1),
            timings: Mutex::new(AgyTimings::default()),
        })
    }

    /// Wires [`crate::mcp::McpManager`] so skipped `{{secret:}}` MCP servers surface
    /// `unsupported_runtime` on their server snapshots (Design v3 B2).
    pub fn set_mcp_manager(&self, mcp_manager: Arc<crate::mcp::McpManager>) {
        *self.mcp_manager.write().expect("mcp_manager poisoned") = Some(mcp_manager);
    }

    /// Overrides the idle-hang watchdog timeout for active ACP turns.
    pub fn set_idle_hang_timeout(&self, timeout: Duration) {
        self.timings
            .lock()
            .expect("timings poisoned")
            .idle_hang_timeout = timeout;
    }

    /// Returns the configured idle-hang watchdog timeout for active ACP turns.
    pub fn idle_hang_timeout(&self) -> Duration {
        self.timings
            .lock()
            .expect("timings poisoned")
            .idle_hang_timeout
    }

    /// Overrides the grace period waited after `session/cancel` before force-killing the worker.
    pub fn set_cancel_grace(&self, grace: Duration) {
        self.timings.lock().expect("timings poisoned").cancel_grace = grace;
    }

    /// Returns the grace period waited after `session/cancel` before force-killing the worker.
    pub fn cancel_grace(&self) -> Duration {
        self.timings.lock().expect("timings poisoned").cancel_grace
    }

    /// Forcefully cancels any active turn (bypassing `session/cancel` grace) and terminates/evicts
    /// any active or kept-alive `agy acp` worker for `session_id`. Returns the worker PID if one
    /// was known.
    pub async fn force_reset_worker(&self, session_id: &str) -> Option<u32> {
        let active_pid = {
            let guard = self.active_workers.lock().expect("active_workers poisoned");
            if let Some(worker) = guard.get(session_id) {
                worker.force_kill.cancel();
                worker.cancel.cancel();
                worker.pid
            } else {
                None
            }
        };
        self.question_broker.cancel_session(session_id);
        self.approval_broker.cancel_session(session_id);
        let parked_pid = self.discard_kept_alive_with_pid(session_id).await;
        active_pid.or(parked_pid)
    }

    async fn take_entry(mut entry: KeptAliveEntry) -> Option<LiveAgyProcess> {
        if let Some(tx) = entry.take.take() {
            let _ = tx.send(());
        }
        entry.task.await.ok().flatten()
    }

    async fn reap_entry(entry: KeptAliveEntry) {
        if let Some(proc) = Self::take_entry(entry).await {
            proc.kill().await;
        }
    }

    async fn take_kept_alive(&self, session_id: &str) -> Option<LiveAgyProcess> {
        let entry = self
            .kept_alive
            .lock()
            .expect("kept_alive poisoned")
            .remove(session_id)?;
        Self::take_entry(entry).await
    }

    async fn discard_kept_alive_with_pid(&self, session_id: &str) -> Option<u32> {
        let entry = self
            .kept_alive
            .lock()
            .expect("kept_alive poisoned")
            .remove(session_id)?;
        let pid = entry.pid;
        if let Some(proc) = Self::take_entry(entry).await {
            let actual_pid = proc.child.id().or(pid);
            proc.kill().await;
            return actual_pid;
        }
        pid
    }

    async fn discard_kept_alive(&self, session_id: &str) {
        let _ = self.discard_kept_alive_with_pid(session_id).await;
    }

    async fn park_kept_alive(
        &self,
        session_id: &str,
        proc: LiveAgyProcess,
        config: &AgentRunConfig,
        turn_cancel: &CancellationToken,
    ) {
        if turn_cancel.is_cancelled() {
            proc.kill().await;
            return;
        }
        let idle_ttl = self.timings.lock().expect("timings poisoned").idle_ttl;
        let generation = self.next_kept_alive_gen.fetch_add(1, Ordering::Relaxed);
        let (take_tx, take_rx) = oneshot::channel();
        let pool_weak = Arc::downgrade(&self.kept_alive);
        let sid = session_id.to_string();

        // Re-check turn_cancel while holding the pool lock so cancel_session_resources
        // (which cancels active_cancels first, then discards from kept_alive) can never
        // miss a newly parked process.
        let replaced = {
            let mut guard = self.kept_alive.lock().expect("kept_alive poisoned");
            if turn_cancel.is_cancelled() {
                drop(guard);
                proc.kill().await;
                return;
            }
            if let Some(bridge) = &proc.bridge {
                let mut parked_cfg = config.clone();
                parked_cfg.unattended = true;
                bridge.set_turn(&parked_cfg, &CancellationToken::new());
            }
            let pid = proc.child.id();
            let task = tokio::spawn(watch_idle_agy(
                pool_weak,
                sid.clone(),
                generation,
                proc,
                idle_ttl,
                take_rx,
            ));
            guard.insert(
                sid,
                KeptAliveEntry {
                    generation,
                    pid,
                    take: Some(take_tx),
                    task,
                },
            )
        };
        if let Some(old) = replaced {
            Self::reap_entry(old).await;
        }
    }

    #[cfg(test)]
    fn set_timings(&self, auth_retry_backoff: Duration, idle_ttl: Duration) {
        let mut t = self.timings.lock().expect("timings poisoned");
        t.auth_retry_backoff = auth_retry_backoff;
        t.idle_ttl = idle_ttl;
    }

    pub fn set_pending_messages_drainer(&self, drainer: PendingMessagesDrainer) {
        *self
            .pending_messages_drainer
            .write()
            .expect("pending messages drainer lock poisoned") = Some(drainer);
    }

    fn drain_pending_messages(&self, session_id: &str) -> Vec<Message> {
        let drainer = self
            .pending_messages_drainer
            .read()
            .expect("pending messages drainer lock poisoned")
            .clone();
        drainer.map(|f| f(session_id)).unwrap_or_default()
    }

    /// Wakes an active `agy` turn so it drains and steers newly enqueued pending messages
    /// mid-turn without polling.
    pub fn notify_pending_message(&self, session_id: &str) {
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

    /// Drains matching pending messages and steers them into the active `agy acp` turn via a
    /// concurrent `session/prompt`.
    ///
    /// Per empirical `agy acp` 1.6.4 probing, sending a second `session/prompt` while the first
    /// is in flight immediately resolves the first with `end_turn` and transfers ownership of the
    /// active turn and any in-flight tool calls to the new prompt without cancelling them.
    async fn try_steer(
        &self,
        conn: &Conn,
        acc: &mut TurnAccumulator,
        history: &mut Vec<Message>,
        session_id: &str,
        agy_session: &str,
        cancel: &CancellationToken,
    ) -> Option<oneshot::Receiver<RpcResult>> {
        if cancel.is_cancelled() || self.is_waiting_for_input(session_id) {
            return None;
        }
        let steered = self.drain_pending_messages(session_id);
        if steered.is_empty() {
            return None;
        }
        // Flush any assistant text / tool calls accumulated so far before persisting the steered
        // user message so transcript ordering stays chronological. `TurnAccumulator::flush` keeps
        // started/finished/names intact so in-flight tool call completions still match.
        if let Some(msg) = acc.flush(None) {
            self.append_and_persist_message(session_id, history, msg)
                .await;
        }
        for m in &steered {
            self.append_and_persist_message(session_id, history, m.clone())
                .await;
        }
        let prompt = prompt_blocks(&steered);
        Some(
            conn.send_request(
                "session/prompt",
                json!({"sessionId": agy_session, "prompt": prompt}),
            )
            .await,
        )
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

    async fn apply_outputs(
        &self,
        session_id: &str,
        history: &mut Vec<Message>,
        outputs: Vec<TurnOutput>,
    ) {
        let sid = session_id.to_string();
        for out in outputs {
            match out {
                TurnOutput::TextDelta(delta) => {
                    self.emit(AgentEvent::TextDelta {
                        session_id: sid.clone(),
                        delta,
                    })
                    .await
                }
                TurnOutput::ThinkingDelta(delta) => {
                    self.emit(AgentEvent::ThinkingDelta {
                        session_id: sid.clone(),
                        delta,
                    })
                    .await
                }
                TurnOutput::ToolCallStarted(call) => {
                    self.emit(AgentEvent::ToolCallStarted {
                        session_id: sid.clone(),
                        call,
                    })
                    .await
                }
                TurnOutput::ToolCallFinished(result) => {
                    self.emit(AgentEvent::ToolCallFinished {
                        session_id: sid.clone(),
                        result,
                    })
                    .await
                }
                TurnOutput::Message(msg) => {
                    self.append_and_persist_message(session_id, history, msg)
                        .await
                }
            }
        }
    }

    fn resolve_model(
        &self,
        config: &AgentRunConfig,
        ext_cfg: &ExternalAgentConfig,
    ) -> Option<String> {
        let from_run = config.model_id.trim();
        if !from_run.is_empty() && from_run != "default" && from_run != RUNTIME_AGY {
            return Some(from_run.to_string());
        }
        if let Ok(Some(meta)) = self.store.get_session(&config.session_id)
            && let horsie_core::AgentTarget::Agy { model: Some(m) } = meta.target
        {
            let m = m.trim();
            if !m.is_empty() && m != "default" {
                return Some(m.to_string());
            }
        }
        ext_cfg
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// Extra workspace roots exposed to agy so it can read/write session attachments without
    /// permission blocks. Memory and plugins are managed exclusively via `ti_memory` / `ti_plugins`
    /// MCP tools (never mounted from `~/.ti/...` on disk).
    fn additional_dirs(&self, session_id: &str) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        let mut seen = HashSet::new();
        let mut push_dir = |dir: PathBuf| {
            if dir.is_dir() && seen.insert(dir.clone()) {
                dirs.push(dir);
            }
        };

        if !session_id.is_empty()
            && !session_id.contains('/')
            && !session_id.contains('\\')
            && !session_id.contains("..")
        {
            let session_attachments = self.store.session_attachments_dir(session_id);
            let _ = std::fs::create_dir_all(&session_attachments);
            push_dir(session_attachments);
        }

        dirs
    }

    /// Discovers enabled `.mcp.json` servers strictly scoped to the session's bot or space
    /// directly from SQLite (`agent_plugin_files` + `agent_plugin_state`), returning the scope ID
    /// alongside the servers so skipped secret-bearing servers can be surfaced on snapshots.
    fn collect_scoped_mcp_servers(
        &self,
        session_id: &str,
    ) -> (Option<String>, Vec<DiscoveredMcpServer>) {
        let (profile_id, plugins_root) = match self.store.session_plugin_profile_owner(session_id) {
            Some(PluginProfileOwner::Bot { bot_id }) => (
                SessionStore::bot_profile_id(&bot_id),
                self.store.bot_plugins_dir(&bot_id),
            ),
            Some(PluginProfileOwner::Space { space_id }) => (
                SessionStore::space_profile_id(&space_id),
                self.store.space_plugins_dir(&space_id),
            ),
            None => return (None, Vec::new()),
        };
        let servers = discover_mcp_servers_from_store(&self.store, &profile_id, &plugins_root, false);
        (Some(profile_id), servers)
    }

    async fn record_skipped_secret_servers(
        &self,
        scope_id: Option<&str>,
        skipped: &[DiscoveredMcpServer],
    ) {
        let Some(scope_id) = scope_id else { return };
        if skipped.is_empty() {
            return;
        }
        let mcp = self
            .mcp_manager
            .read()
            .expect("mcp_manager poisoned")
            .clone();
        let Some(mcp) = mcp else { return };
        for srv in skipped {
            mcp.record_unsupported_runtime(scope_id, srv).await;
        }
    }

    async fn fail_turn(&self, session_id: &str, msg: String) -> Result<StopReason> {
        self.emit(AgentEvent::Error {
            session_id: session_id.to_string(),
            message: msg.clone(),
        })
        .await;
        self.emit(AgentEvent::TurnEnd {
            session_id: session_id.to_string(),
            stop_reason: StopReason::Error,
        })
        .await;
        Err(AgentError::Provider(msg))
    }

    /// Answers a `session/request_permission` (see [`permission_route`]).
    async fn answer_permission(
        &self,
        conn: &Conn,
        req: Inbound,
        config: &AgentRunConfig,
        cancel: &CancellationToken,
    ) {
        let Some(id) = req.id else { return };
        let tool_call = req.params.get("toolCall").cloned().unwrap_or(Value::Null);
        let route = permission_route(&tool_call, config.permission_mode, config.unattended);
        let option = match route {
            PermissionRoute::Allow => pick_permission_option(&req.params, true, false),
            PermissionRoute::Deny => pick_permission_option(&req.params, false, false),
            PermissionRoute::AskUser => {
                let tool_name = tool_call
                    .get("name")
                    .or_else(|| tool_call.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let title = tool_call
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(&tool_name);
                let request = ApprovalRequest {
                    id: new_id(),
                    session_id: config.session_id.clone(),
                    tool_call_id: tool_call
                        .get("toolCallId")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(new_id),
                    tool_name: tool_name.clone(),
                    reason: format!("Antigravity wants to run: {title}"),
                    arguments: tool_call.get("rawInput").cloned().unwrap_or_else(|| json!({})),
                    source: PolicyDecisionSource::Rule,
                };
                match self
                    .approval_broker
                    .request(request, &self.events, cancel.clone())
                    .await
                {
                    Ok(ApprovalDecision::AllowOnce) => {
                        pick_permission_option(&req.params, true, false)
                    }
                    Ok(ApprovalDecision::AllowForSession) => {
                        pick_permission_option(&req.params, true, true)
                    }
                    Ok(ApprovalDecision::Deny(_)) => {
                        pick_permission_option(&req.params, false, false)
                    }
                    Err(_) => None,
                }
            }
        };
        if let Err(err) = conn.respond(id, permission_outcome(option)).await {
            tracing::warn!(session_id = %config.session_id, error = %err, "failed to answer agy permission request");
        }
    }

    /// Creates or reattaches the agy conversation; returns its session id.
    ///
    /// If `session/resume` fails because agy cannot read/find the stored conversation (e.g. a
    /// stale ID or an ID from another runtime), tries `session/load` (draining any replayed
    /// notifications so Ti's transcript isn't duplicated) and falls back to `session/new` with
    /// prior Ti conversation history handed off seamlessly in the system prompt.
    #[allow(clippy::too_many_arguments)]
    async fn open_session(
        &self,
        conn: &Conn,
        inbound: &mut mpsc::UnboundedReceiver<Inbound>,
        session_id: &str,
        cwd: &str,
        mcp_servers: Value,
        mut meta: Value,
        system_prompt: Option<&str>,
        prior_history: &[Message],
        additional_dirs: Vec<String>,
        cancel: &CancellationToken,
    ) -> std::result::Result<String, RpcError> {
        let existing = self
            .store
            .get_session(session_id)
            .ok()
            .flatten()
            .and_then(|s| s.external_session_id)
            .filter(|s| !s.trim().is_empty());

        if let Some(sp) = system_prompt.filter(|s| !s.trim().is_empty()) {
            meta["antigravity"]["systemPrompt"] = json!({"append": sp});
        }

        let mut base_params = json!({"cwd": cwd, "mcpServers": mcp_servers, "_meta": meta.clone()});
        if !additional_dirs.is_empty() {
            base_params["additionalDirectories"] = json!(additional_dirs);
        }

        if let Some(ext_id) = existing {
            let mut resume = base_params.clone();
            resume["sessionId"] = json!(ext_id);
            match with_timeout(conn.request("session/resume", resume), cancel).await {
                Ok(_) => return Ok(ext_id),
                Err(err) if is_recoverable_resume_error(&err) => {
                    tracing::warn!(
                        session_id,
                        external = %ext_id,
                        error = %err,
                        "agy session/resume failed; trying session/load before starting a fresh conversation"
                    );
                    let mut load = base_params.clone();
                    load["sessionId"] = json!(ext_id);
                    match load_session_draining_replay(conn, inbound, load, cancel).await {
                        Ok(_) => return Ok(ext_id),
                        Err(load_err) if is_recoverable_resume_error(&load_err) => {
                            tracing::warn!(
                                session_id,
                                external = %ext_id,
                                error = %load_err,
                                "agy conversation not found; starting a new conversation with Ti history handoff"
                            );
                        }
                        Err(load_err) => return Err(load_err),
                    }
                }
                Err(err) => return Err(err),
            }
        }

        // Fresh agy conversation: if this Ti session already has prior turns (e.g. switched
        // from Claude Code / Native / Pi, or recovered from a missing agy session), hand off
        // recent conversation context so switching runtimes is seamless.
        if let Some(handoff) = format_prior_history_handoff(prior_history) {
            let combined = match system_prompt.filter(|s| !s.trim().is_empty()) {
                Some(sp) => format!("{sp}\n\n{handoff}"),
                None => handoff,
            };
            meta["antigravity"]["systemPrompt"] = json!({"append": combined});
            base_params["_meta"] = meta;
        }

        let res = with_timeout(conn.request("session/new", base_params), cancel).await?;
        let ext_id = res
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError {
                code: -32603,
                message: "session/new returned no sessionId".into(),
            })?
            .to_string();
        let _ = self.store.set_session_external_id(session_id, Some(&ext_id));
        Ok(ext_id)
    }

    /// Sends one `session/prompt` and pumps updates, permission requests, and mid-turn steered
    /// prompts until the active prompt completes.
    #[allow(clippy::too_many_arguments)]
    async fn run_prompt(
        &self,
        conn: &Conn,
        inbound: &mut mpsc::UnboundedReceiver<Inbound>,
        acc: &mut TurnAccumulator,
        history: &mut Vec<Message>,
        config: &AgentRunConfig,
        agy_session: &str,
        prompt: Vec<Value>,
        cancel: &CancellationToken,
        force_kill: &CancellationToken,
        worker_pid: Option<u32>,
        steer_notify: &tokio::sync::Notify,
    ) -> PromptEnd {
        let session_id = config.session_id.as_str();
        let mut response = conn
            .send_request(
                "session/prompt",
                json!({"sessionId": agy_session, "prompt": prompt}),
            )
            .await;
        let mut cancel_deadline: Option<tokio::time::Instant> = None;
        let mut last_activity_at = tokio::time::Instant::now();
        let mut inbound_open = true;
        loop {
            let idle_hang_timeout = self.idle_hang_timeout();
            let watchdog_deadline = last_activity_at + idle_hang_timeout;
            let deadline = async {
                match cancel_deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                _ = force_kill.cancelled() => {
                    return PromptEnd::Cancelled;
                }
                // The prompt's response right after `force_kill`: once agy has answered, the
                // turn is over. Polling it after cancel / grace deadline / idle watchdog let a
                // timer that fired in the same poll discard a finished turn (or force-kill a
                // worker that had already answered, reported as an idle hang).
                res = &mut response => {
                    while let Ok(msg) = inbound.try_recv() {
                        if msg.method == "session/update" && let Some(update) = msg.params.get("update") {
                            let outputs = acc.on_update(update);
                            self.apply_outputs(session_id, history, outputs).await;
                        }
                    }
                    return match res {
                        Ok(Ok(v)) if cancel.is_cancelled() || v.get("stopReason").and_then(Value::as_str) == Some("cancelled") => {
                            let _ = v;
                            PromptEnd::Cancelled
                        }
                        Ok(Ok(v)) => PromptEnd::Done(v),
                        Ok(Err(e)) if cancel.is_cancelled() => {
                            let _ = e;
                            PromptEnd::Cancelled
                        }
                        Ok(Err(e)) => PromptEnd::Failed(e),
                        Err(_) => PromptEnd::Failed(RpcError {
                            code: -32000,
                            message: "agent process closed the connection".into(),
                        }),
                    };
                }
                _ = cancel.cancelled(), if cancel_deadline.is_none() => {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        conn.notify("session/cancel", json!({"sessionId": agy_session})),
                    )
                    .await;
                    cancel_deadline = Some(tokio::time::Instant::now() + self.cancel_grace());
                }
                _ = deadline => return PromptEnd::Cancelled,
                msg = inbound.recv(), if inbound_open => {
                    let Some(msg) = msg else {
                        inbound_open = false;
                        continue;
                    };
                    last_activity_at = tokio::time::Instant::now();
                    match msg.method.as_str() {
                        "session/update" => {
                            if let Some(update) = msg.params.get("update") {
                                let outputs = acc.on_update(update);
                                let tool_finished = outputs
                                    .iter()
                                    .any(|o| matches!(o, TurnOutput::ToolCallFinished(_)));
                                self.apply_outputs(session_id, history, outputs).await;
                                if tool_finished
                                    && cancel_deadline.is_none()
                                    && let Some(next_rx) = self
                                        .try_steer(conn, acc, history, session_id, agy_session, cancel)
                                        .await
                                {
                                    // Drop superseded receiver; agy immediately resolves the prior
                                    // prompt with `end_turn` on handoff and continues under next_rx.
                                    response = next_rx;
                                    last_activity_at = tokio::time::Instant::now();
                                }
                            }
                        }
                        "session/request_permission" => {
                            self.answer_permission(conn, msg, config, cancel).await;
                            last_activity_at = tokio::time::Instant::now();
                        }
                        _ => {
                            if let Some(id) = msg.id {
                                let _ = conn.respond_error(id, -32601, "method not supported by Ti").await;
                            }
                        }
                    }
                }
                _ = steer_notify.notified(), if cancel_deadline.is_none() => {
                    if let Some(next_rx) = self
                        .try_steer(conn, acc, history, session_id, agy_session, cancel)
                        .await
                    {
                        response = next_rx;
                        last_activity_at = tokio::time::Instant::now();
                    }
                }
                _ = tokio::time::sleep_until(watchdog_deadline), if cancel_deadline.is_none() => {
                    let in_flight = acc.in_flight_tool_call_count();
                    let waiting = self.is_waiting_for_input(session_id);
                    if in_flight > 0 || waiting {
                        tracing::debug!(
                            session_id,
                            worker_pid = ?worker_pid,
                            in_flight_tool_calls = in_flight,
                            waiting_for_input = waiting,
                            "ACP idle-hang watchdog deferred while waiting on tool call or user input"
                        );
                        last_activity_at = tokio::time::Instant::now();
                    } else {
                        let idle_duration = last_activity_at.elapsed();
                        let bot_id = self
                            .store
                            .get_bot_by_session_id(session_id)
                            .ok()
                            .flatten()
                            .map(|b| b.id);
                        tracing::warn!(
                            session_id,
                            bot_id = bot_id.as_deref().unwrap_or(""),
                            worker_pid = ?worker_pid,
                            idle_secs = idle_duration.as_secs(),
                            idle_ms = idle_duration.as_millis() as u64,
                            timeout_secs = idle_hang_timeout.as_secs(),
                            "ACP turn idle-hang watchdog triggered; terminating wedged agy acp worker"
                        );
                        return PromptEnd::IdleHang {
                            idle_duration,
                            worker_pid,
                        };
                    }
                }
            }
        }
    }
}

async fn with_timeout<F: std::future::Future<Output = std::result::Result<Value, RpcError>>>(
    fut: F,
    cancel: &CancellationToken,
) -> std::result::Result<Value, RpcError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(RpcError {
            code: -32800,
            message: "cancelled".into(),
        }),
        res = tokio::time::timeout(SETUP_TIMEOUT, fut) => res.unwrap_or_else(|_| {
            Err(RpcError {
                code: -32000,
                message: format!("agy did not answer within {}s", SETUP_TIMEOUT.as_secs()),
            })
        }),
    }
}

/// True when a `session/resume` or `session/load` error indicates the stored conversation ID
/// does not exist or cannot be read by agy (e.g. a stale ID or another runtime's UUID).
pub fn is_recoverable_resume_error(err: &RpcError) -> bool {
    if err.code == RPC_RESOURCE_NOT_FOUND {
        return true;
    }
    let msg = err.message.to_ascii_lowercase();
    msg.contains("failed to read session")
        || msg.contains("session not found")
        || msg.contains("no such session")
        || msg.contains("session/load")
}

/// True when an ACP boot error (`initialize`, `session/resume`, `session/load`, `session/new`)
/// indicates a transient `Authentication required` / `auth_required` failure.
pub fn is_auth_required_error(err: &RpcError) -> bool {
    let msg = err.message.to_ascii_lowercase();
    msg.contains("authentication required")
        || msg.contains("auth_required")
        || msg.contains("auth required")
}

fn is_connection_closed_error(err: &RpcError) -> bool {
    err.code == -32000
        && (err.message.contains("closed the connection")
            || err.message.contains("failed to write to agent"))
}

async fn check_auth_status_cancellable(binary: &Path, cancel: &CancellationToken) -> Option<bool> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        ok = check_agy_auth_status(binary) => Some(ok),
    }
}

/// Calls `session/load` while discarding any replayed `session/update` notifications so old
/// history already stored in Ti isn't duplicated into the transcript.
async fn load_session_draining_replay(
    conn: &Conn,
    inbound: &mut mpsc::UnboundedReceiver<Inbound>,
    params: Value,
    cancel: &CancellationToken,
) -> std::result::Result<Value, RpcError> {
    let mut response = conn.send_request("session/load", params).await;
    let deadline = tokio::time::Instant::now() + SETUP_TIMEOUT;
    let mut inbound_open = true;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(RpcError {
                    code: -32800,
                    message: "cancelled".into(),
                });
            }
            _ = tokio::time::sleep_until(deadline) => {
                return Err(RpcError {
                    code: -32000,
                    message: format!("agy did not answer within {}s", SETUP_TIMEOUT.as_secs()),
                });
            }
            msg = inbound.recv(), if inbound_open => {
                match msg {
                    Some(m) => {
                        if let Some(id) = m.id {
                            let _ = conn.respond_error(id, -32601, "method not supported during session/load").await;
                        }
                    }
                    None => inbound_open = false,
                }
            }
            res = &mut response => {
                while inbound.try_recv().is_ok() {}
                return res.unwrap_or_else(|_| {
                    Err(RpcError {
                        code: -32000,
                        message: "agent process closed the connection".into(),
                    })
                });
            }
        }
    }
}

/// Formats prior Ti session messages into a bounded handoff block when starting a fresh agy
/// conversation for an existing session (e.g. after switching from Claude Code or Native).
pub fn format_prior_history_handoff(prior_history: &[Message]) -> Option<String> {
    use horsie_core::{ContentBlock, Role};

    let mut entries: Vec<String> = Vec::new();
    for msg in prior_history {
        let mut parts: Vec<String> = Vec::new();
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } => {
                    let t = text.trim();
                    if !t.is_empty() {
                        parts.push(t.to_string());
                    }
                }
                ContentBlock::ToolCall(tc) => {
                    parts.push(format!("[Called tool `{}`]", tc.name));
                }
                ContentBlock::ToolResult(tr) => {
                    let status = if tr.is_error { "error" } else { "ok" };
                    let snippet: String = tr
                        .content
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    let snippet = snippet.trim();
                    if snippet.is_empty() {
                        parts.push(format!("[Tool `{}` result: {status}]", tr.tool_name));
                    } else {
                        let clipped = truncate_utf8(snippet, 300);
                        let ellipsis = if clipped.len() < snippet.len() { "…" } else { "" };
                        parts.push(format!(
                            "[Tool `{}` result ({status}): {clipped}{ellipsis}]",
                            tr.tool_name
                        ));
                    }
                }
                ContentBlock::File(f) => {
                    parts.push(format!("[Attached file: {}]", f.filename));
                }
                ContentBlock::Image(_) => {
                    parts.push("[Attached image]".to_string());
                }
                ContentBlock::Question(q) => {
                    parts.push(format!("[Asked user: {}]", q.prompt));
                }
                ContentBlock::QuestionAnswer(a) => {
                    let ans = a
                        .freeform_text
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| a.selected_options.join(", "));
                    if !ans.is_empty() {
                        parts.push(format!("[User answered: {ans}]"));
                    }
                }
                ContentBlock::Thinking { .. } => {}
            }
        }
        if parts.is_empty() {
            continue;
        }
        let role = match msg.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
            Role::Tool => "Tool",
            Role::System => "System",
        };
        let body = parts.join("\n");
        let clipped = truncate_utf8(&body, 3000);
        let ellipsis = if clipped.len() < body.len() { "…" } else { "" };
        entries.push(format!("[{role}]: {clipped}{ellipsis}"));
    }

    if entries.is_empty() {
        return None;
    }

    // Keep the most recent entries within the handoff byte budget.
    let mut kept: Vec<&str> = Vec::new();
    let mut total_bytes = 0usize;
    let mut truncated = false;
    for entry in entries.iter().rev() {
        let needed = entry.len() + 2;
        if total_bytes + needed > MAX_HANDOFF_HISTORY_BYTES && !kept.is_empty() {
            truncated = true;
            break;
        }
        total_bytes += needed;
        kept.push(entry.as_str());
    }
    kept.reverse();

    let prefix = if truncated {
        "... [earlier turns omitted] ...\n\n"
    } else {
        ""
    };
    Some(format!(
        "<prior_conversation_history note=\"This Ti session previously ran on another runtime or conversation and was seamlessly handed off. Continue naturally with full awareness of the prior conversation.\">\n{prefix}{}\n</prior_conversation_history>",
        kept.join("\n\n")
    ))
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn map_stop_reason(raw: Option<&str>) -> StopReason {
    match raw {
        Some("max_tokens") => StopReason::MaxTokens,
        Some("cancelled") => StopReason::Interrupted,
        Some("refusal") => StopReason::Error,
        _ => StopReason::EndTurn,
    }
}

#[async_trait]
impl AgentRuntime for AgyRuntime {
    fn id(&self) -> &str {
        RUNTIME_AGY
    }

    fn info(&self) -> RuntimeInfo {
        RuntimeInfo {
            id: RUNTIME_AGY.to_string(),
            name: "Antigravity".to_string(),
            description: "Antigravity CLI (agy) over the Agent Client Protocol, with Ti's MCP tool bridge, space/bot MCP servers, skills, AGENT.md, memories, and Ti approvals.".to_string(),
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
        let default_model = ext_cfg.default_model.clone().filter(|s| !s.trim().is_empty());
        let Some(binary) = resolve_cli_binary(&ext_cfg.binary_path, "agy") else {
            return RuntimeProbeInfo {
                runtime_id: RUNTIME_AGY.to_string(),
                available: false,
                resolved_binary_path: None,
                version: None,
                discovered_models: Vec::new(),
                default_model,
                error: Some(
                    "Antigravity CLI ('agy') not found in PATH or common install locations."
                        .to_string(),
                ),
            };
        };
        let (ver, models) = tokio::join!(
            run_cli_capture(&binary, &["--version"], CLI_PROBE_TIMEOUT),
            run_cli_capture(&binary, &["models"], MODELS_PROBE_TIMEOUT),
        );
        let discovered_models = models
            .as_deref()
            .map(parse_agy_models)
            .ok()
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| AGY_STANDARD_MODELS.iter().map(|m| m.to_string()).collect());
        RuntimeProbeInfo {
            runtime_id: RUNTIME_AGY.to_string(),
            available: ver.is_ok(),
            resolved_binary_path: Some(binary.to_string_lossy().into_owned()),
            version: ver.as_deref().ok().and_then(parse_agy_version),
            discovered_models,
            default_model,
            error: ver
                .err()
                .map(|err| version_check_failed_message("agy", &binary, &err)),
        }
    }

    async fn cancel_session_resources(&self, session_id: &str) {
        if let Ok(guard) = self.active_workers.lock()
            && let Some(worker) = guard.get(session_id)
        {
            worker.cancel.cancel();
        }
        self.question_broker.cancel_session(session_id);
        self.approval_broker.cancel_session(session_id);
        self.discard_kept_alive(session_id).await;
    }

    async fn shutdown(&self) {
        let entries: Vec<KeptAliveEntry> = {
            let mut guard = self.kept_alive.lock().expect("kept_alive poisoned");
            guard.drain().map(|(_, e)| e).collect()
        };
        for entry in entries {
            Self::reap_entry(entry).await;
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
            let msg = "Antigravity (agy) runtime is disabled. Enable it in Settings → External Agents.".to_string();
            self.emit(AgentEvent::Error {
                session_id: session_id.clone(),
                message: msg.clone(),
            })
            .await;
            return Err(AgentError::Provider(msg));
        }

        let turn_cancel = cancel.child_token();
        let force_kill = CancellationToken::new();
        self.active_workers
            .lock()
            .expect("active_workers poisoned")
            .insert(
                session_id.clone(),
                ActiveWorker {
                    cancel: turn_cancel.clone(),
                    force_kill: force_kill.clone(),
                    pid: None,
                },
            );
        let _worker_guard = ActiveWorkerGuard {
            map: &self.active_workers,
            session_id: session_id.clone(),
        };

        self.emit(AgentEvent::TurnStart {
            session_id: session_id.clone(),
        })
        .await;
        let prior_history_len = history.len();
        for msg in &user_messages {
            self.append_and_persist_message(&session_id, history, msg.clone())
                .await;
        }

        let binary = resolve_cli_binary(&ext_cfg.binary_path, "agy")
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| match ext_cfg.binary_path.trim() {
                "" => "agy".to_string(),
                b => b.to_string(),
            });

        let reused = match self.take_kept_alive(&session_id).await {
            Some(mut proc) => {
                let desired_key = self
                    .store
                    .get_session(&session_id)
                    .ok()
                    .flatten()
                    .and_then(|s| s.external_session_id)
                    .filter(|s| !s.trim().is_empty())
                    .map(|external_session_id| KeepAliveKey {
                        external_session_id,
                        binary: binary.clone(),
                        working_dir: config.working_dir.clone(),
                    });
                if proc.is_alive() && desired_key.as_ref() == Some(&proc.key) {
                    while proc.inbound.try_recv().is_ok() {}
                    if let Ok(mut tail) = proc.stderr_tail.lock() {
                        tail.clear();
                    }
                    if let Some(bridge) = &proc.bridge {
                        bridge.set_turn_with_history(
                            config,
                            &turn_cancel,
                            &history[..prior_history_len],
                        );
                    }
                    match self
                        .configure_session(
                            &proc.conn,
                            &proc.key.external_session_id,
                            config,
                            &ext_cfg,
                            &turn_cancel,
                        )
                        .await
                    {
                        Ok(()) => {
                            tracing::debug!(
                                session_id = %session_id,
                                pid = proc.child.id(),
                                agy_session = %proc.key.external_session_id,
                                "reusing kept-alive agy acp process"
                            );
                            Some(proc)
                        }
                        Err(err)
                            if !turn_cancel.is_cancelled() && is_connection_closed_error(&err) =>
                        {
                            tracing::info!(
                                session_id = %session_id,
                                error = %err,
                                "kept-alive agy acp closed before turn; respawning with session/resume"
                            );
                            let _ = proc.kill().await;
                            None
                        }
                        Err(_) if turn_cancel.is_cancelled() => {
                            let _ = proc.kill().await;
                            return self.finish_interrupted(&session_id).await;
                        }
                        Err(err) => {
                            let stderr_tail = proc.kill().await;
                            return self
                                .fail_turn(&session_id, format_rpc_error(&err, &stderr_tail))
                                .await;
                        }
                    }
                } else {
                    tracing::debug!(
                        session_id = %session_id,
                        alive = proc.is_alive(),
                        "discarding kept-alive agy acp process (stale or exited)"
                    );
                    let _ = proc.kill().await;
                    None
                }
            }
            None => None,
        };

        let mut proc = match reused {
            Some(p) => p,
            None => {
                // Run all Ti `before_model_request` hooks: injects AGENT.md, bot agent.md,
                // space/bot memories, skills, subagents, custom plugin guidance, and collects
                // Ti bridge tools.
                let prepared = match prepare_bridge_context(
                    &self.extensions,
                    &session_id,
                    config.system_prompt.clone(),
                    config.allowed_tools.as_deref(),
                )
                .await
                {
                    Ok(prepared) => prepared,
                    Err(_) if turn_cancel.is_cancelled() => {
                        return self.finish_interrupted(&session_id).await;
                    }
                    Err(err) => return self.fail_turn(&session_id, err.to_string()).await,
                };
                let extra_args: Vec<String> = ext_cfg
                    .extra_args
                    .iter()
                    .map(|a| a.trim())
                    .filter(|a| !a.is_empty())
                    .map(str::to_string)
                    .collect();
                let (mcp_scope_id, scoped_mcp) = self.collect_scoped_mcp_servers(&session_id);
                let additional_dirs: Vec<String> = self
                    .additional_dirs(&session_id)
                    .into_iter()
                    .map(|d| d.to_string_lossy().into_owned())
                    .collect();
                let boot_spec = BootSpec {
                    binary: binary.clone(),
                    extra_args,
                    working_dir: config.working_dir.clone(),
                    system_prompt: prepared.system_prompt,
                    additional_dirs,
                };
                let prior_snapshot = history[..prior_history_len].to_vec();
                match self
                    .boot_process_with_auth_retry(
                        config,
                        &ext_cfg,
                        &boot_spec,
                        mcp_scope_id.as_deref(),
                        &scoped_mcp,
                        &prepared.bridge_tools,
                        history,
                        &prior_snapshot,
                        &turn_cancel,
                    )
                    .await
                {
                    Ok(p) => p,
                    Err(_) if turn_cancel.is_cancelled() => {
                        return self.finish_interrupted(&session_id).await;
                    }
                    Err(BootError::Spawn(msg)) => {
                        return self.fail_turn(&session_id, msg).await;
                    }
                    Err(BootError::Rpc { err, stderr_tail }) => {
                        return self
                            .fail_turn(&session_id, format_rpc_error(&err, &stderr_tail))
                            .await;
                    }
                }
            }
        };

        let worker_pid = proc.child.id();
        if let Ok(mut guard) = self.active_workers.lock()
            && let Some(worker) = guard.get_mut(&session_id)
        {
            worker.pid = worker_pid;
        }
        if turn_cancel.is_cancelled() || force_kill.is_cancelled() {
            let _ = proc.kill().await;
            return self.finish_interrupted(&session_id).await;
        }

        let agy_session_id = proc.key.external_session_id.clone();
        let outcome = self
            .drive_prompts(
                &proc.conn,
                &mut proc.inbound,
                history,
                config,
                &agy_session_id,
                user_messages,
                &turn_cancel,
                &force_kill,
                worker_pid,
            )
            .await;

        match outcome {
            Ok(stop) if stop == StopReason::Interrupted => {
                let _ = proc.kill().await;
                self.finish_interrupted(&session_id).await
            }
            Err(_) if turn_cancel.is_cancelled() => {
                let _ = proc.kill().await;
                self.finish_interrupted(&session_id).await
            }
            Ok(stop) => {
                self.park_kept_alive(&session_id, proc, config, &turn_cancel)
                    .await;
                self.emit(AgentEvent::TurnEnd {
                    session_id,
                    stop_reason: stop.clone(),
                })
                .await;
                Ok(stop)
            }
            Err(err) => {
                let stderr_tail = proc.kill().await;
                self.fail_turn(&session_id, format_rpc_error(&err, &stderr_tail))
                    .await
            }
        }
    }
}

fn format_rpc_error(err: &RpcError, stderr_tail: &str) -> String {
    if err.code == -32000 && !stderr_tail.trim().is_empty() {
        format!("Antigravity CLI: {}\n{stderr_tail}", err.message)
    } else {
        format!("Antigravity CLI: {}", err.message)
    }
}

impl AgyRuntime {
    async fn finish_interrupted(&self, session_id: &str) -> Result<StopReason> {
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

    /// Spawns a fresh `agy acp` process, performs `initialize`, opens/resumes the session,
    /// and applies mode/model/thinking configuration.
    #[allow(clippy::too_many_arguments)]
    async fn spawn_and_open_session(
        &self,
        config: &AgentRunConfig,
        ext_cfg: &ExternalAgentConfig,
        boot: &BootSpec,
        mcp_scope_id: Option<&str>,
        scoped_mcp: &[DiscoveredMcpServer],
        bridge_tools: &[Arc<dyn Tool>],
        history: &[Message],
        prior_snapshot: &[Message],
        cancel: &CancellationToken,
    ) -> std::result::Result<LiveAgyProcess, BootError> {
        let session_id = config.session_id.as_str();
        let bridge = if bridge_tools.is_empty() {
            None
        } else {
            let tool_ctx = ToolContext {
                session_id: session_id.to_string(),
                working_dir: config.working_dir.clone(),
                cancel: CancellationToken::new(),
                question_broker: self.question_broker.clone(),
                events: self.events.clone(),
                subagent_executor: None,
            };
            let policy = BridgePolicy::new(self.agent.clone(), config.clone(), history.to_vec());
            let b = LocalMcpBridge::start(bridge_tools.to_vec(), tool_ctx, Some(policy))
                .await
                .map_err(|e| BootError::Spawn(e.to_string()))?;
            b.set_turn(config, cancel);
            Some(b)
        };

        let mut cmd = Command::new(&boot.binary);
        cmd.arg("acp")
            .current_dir(&boot.working_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for arg in &boot.extra_args {
            cmd.arg(arg);
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                if let Some(b) = bridge {
                    b.shutdown().await;
                }
                return Err(BootError::Spawn(format!(
                    "Failed to start Antigravity CLI ('{}'): {err}. Check Settings → External Agents.",
                    boot.binary
                )));
            }
        };
        if let Ok(mut guard) = self.active_workers.lock()
            && let Some(worker) = guard.get_mut(session_id)
        {
            worker.pid = child.id();
        }
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr_tail: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stderr_task = child.stderr.take().map(|stderr| {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let mut g = tail.lock().expect("stderr tail poisoned");
                    if g.len() >= 30 {
                        g.remove(0);
                    }
                    g.push(line);
                }
            })
        });
        let (conn, mut inbound) = AcpConnection::new(stdin, stdout);

        let setup_res: std::result::Result<String, RpcError> = async {
            with_timeout(
                conn.request(
                    "initialize",
                    json!({
                        "protocolVersion": ACP_PROTOCOL_VERSION,
                        "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
                        "clientInfo": {"name": "ti", "version": env!("CARGO_PKG_VERSION")},
                    }),
                ),
                cancel,
            )
            .await?;

            let (mcp_servers, skipped_secret_servers) =
                partition_acp_mcp_servers(bridge.as_ref(), scoped_mcp);
            self.record_skipped_secret_servers(mcp_scope_id, &skipped_secret_servers)
                .await;
            let mut meta = json!({"antigravity": {}});
            if bridge.is_some() {
                // Load Ti's tools eagerly, so they're named `mcp_ti_<tool>` and always visible.
                meta["antigravity"]["eagerMcpServers"] = json!([TI_MCP_SERVER]);
            }
            let cwd = boot.working_dir.to_string_lossy().into_owned();
            let agy_session = self
                .open_session(
                    &conn,
                    &mut inbound,
                    session_id,
                    &cwd,
                    json!(mcp_servers),
                    meta,
                    boot.system_prompt.as_deref(),
                    prior_snapshot,
                    boot.additional_dirs.clone(),
                    cancel,
                )
                .await?;
            self.configure_session(&conn, &agy_session, config, ext_cfg, cancel)
                .await?;
            Ok(agy_session)
        }
        .await;

        match setup_res {
            Ok(external_session_id) => Ok(LiveAgyProcess {
                child,
                conn,
                inbound,
                stderr_tail,
                stderr_task,
                bridge,
                key: KeepAliveKey {
                    external_session_id,
                    binary: boot.binary.clone(),
                    working_dir: boot.working_dir.clone(),
                },
            }),
            Err(err) => {
                let proc = LiveAgyProcess {
                    child,
                    conn,
                    inbound,
                    stderr_tail,
                    stderr_task,
                    bridge,
                    key: KeepAliveKey {
                        external_session_id: String::new(),
                        binary: boot.binary.clone(),
                        working_dir: boot.working_dir.clone(),
                    },
                };
                let tail = proc.kill().await;
                Err(BootError::Rpc {
                    err,
                    stderr_tail: tail,
                })
            }
        }
    }

    /// Boots a fresh `agy acp` process, retrying once after a short backoff if boot fails with
    /// a transient `Authentication required` / `auth_required` error (e.g. macOS Keychain contention).
    #[allow(clippy::too_many_arguments)]
    async fn boot_process_with_auth_retry(
        &self,
        config: &AgentRunConfig,
        ext_cfg: &ExternalAgentConfig,
        boot: &BootSpec,
        mcp_scope_id: Option<&str>,
        scoped_mcp: &[DiscoveredMcpServer],
        bridge_tools: &[Arc<dyn Tool>],
        history: &[Message],
        prior_snapshot: &[Message],
        cancel: &CancellationToken,
    ) -> std::result::Result<LiveAgyProcess, BootError> {
        let session_id = config.session_id.as_str();
        let backoff = self.timings.lock().expect("timings poisoned").auth_retry_backoff;

        for attempt in 0..2 {
            match self
                .spawn_and_open_session(
                    config,
                    ext_cfg,
                    boot,
                    mcp_scope_id,
                    scoped_mcp,
                    bridge_tools,
                    history,
                    prior_snapshot,
                    cancel,
                )
                .await
            {
                Ok(proc) => return Ok(proc),
                Err(BootError::Spawn(msg)) => return Err(BootError::Spawn(msg)),
                Err(BootError::Rpc { err, stderr_tail }) => {
                    if !is_auth_required_error(&err) || cancel.is_cancelled() {
                        return Err(BootError::Rpc { err, stderr_tail });
                    }
                    let auth_status_ok =
                        check_auth_status_cancellable(Path::new(&boot.binary), cancel).await;
                    if cancel.is_cancelled() {
                        return Err(BootError::Rpc {
                            err: RpcError {
                                code: -32800,
                                message: "cancelled".into(),
                            },
                            stderr_tail,
                        });
                    }
                    tracing::warn!(
                        session_id,
                        attempt = attempt + 1,
                        max_attempts = 2,
                        error = %err,
                        ?auth_status_ok,
                        stderr_tail = %stderr_tail,
                        "agy boot failed with auth_required"
                    );
                    if attempt == 0 {
                        tracing::info!(
                            session_id,
                            backoff_ms = backoff.as_millis() as u64,
                            "retrying agy acp boot once after transient auth_required"
                        );
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                return Err(BootError::Rpc {
                                    err: RpcError {
                                        code: -32800,
                                        message: "cancelled".into(),
                                    },
                                    stderr_tail,
                                });
                            }
                            _ = tokio::time::sleep(backoff) => {}
                        }
                        continue;
                    }
                    return Err(BootError::Rpc { err, stderr_tail });
                }
            }
        }
        unreachable!("boot loop always returns within 2 attempts")
    }

    async fn configure_session(
        &self,
        conn: &Conn,
        agy_session: &str,
        config: &AgentRunConfig,
        ext_cfg: &ExternalAgentConfig,
        cancel: &CancellationToken,
    ) -> std::result::Result<(), RpcError> {
        with_timeout(
            conn.request(
                "session/set_mode",
                json!({"sessionId": agy_session, "modeId": map_agy_mode(config.permission_mode)}),
            ),
            cancel,
        )
        .await?;
        if let Some(model) = self.resolve_model(config, ext_cfg) {
            with_timeout(
                conn.request(
                    "session/set_model",
                    json!({"sessionId": agy_session, "modelId": model}),
                ),
                cancel,
            )
            .await?;
        }
        if let Some(level) = config.thinking_level.or(ext_cfg.default_thinking_level) {
            if let Err(err) = with_timeout(
                conn.request(
                    "session/set_config_option",
                    json!({"sessionId": agy_session, "configId": "thought_level", "value": map_agy_thought_level(level)}),
                ),
                cancel,
            )
            .await
            {
                if cancel.is_cancelled() || err.code == -32800 || is_connection_closed_error(&err) {
                    return Err(err);
                }
                tracing::debug!(
                    session_id = %agy_session,
                    error = %err,
                    "ignoring non-fatal session/set_config_option error"
                );
            }
        }
        Ok(())
    }

    /// Sends prompts on an initialized/configured session until done or interrupted.
    #[allow(clippy::too_many_arguments)]
    async fn drive_prompts(
        &self,
        conn: &Conn,
        inbound: &mut mpsc::UnboundedReceiver<Inbound>,
        history: &mut Vec<Message>,
        config: &AgentRunConfig,
        agy_session: &str,
        user_messages: Vec<Message>,
        cancel: &CancellationToken,
        force_kill: &CancellationToken,
        worker_pid: Option<u32>,
    ) -> std::result::Result<StopReason, RpcError> {
        let session_id = config.session_id.as_str();
        let steer_notify = Arc::new(tokio::sync::Notify::new());
        self.steer_notifiers
            .lock()
            .expect("steer_notifiers poisoned")
            .insert(session_id.to_string(), steer_notify.clone());
        let _steer_guard = SteerNotifyGuard {
            map: &self.steer_notifiers,
            session_id: session_id.to_string(),
            notify: steer_notify.clone(),
        };
        let mut acc = TurnAccumulator::new();
        let mut prompt = prompt_blocks(&user_messages);
        loop {
            match self
                .run_prompt(
                    conn,
                    inbound,
                    &mut acc,
                    history,
                    config,
                    agy_session,
                    prompt,
                    cancel,
                    force_kill,
                    worker_pid,
                    &steer_notify,
                )
                .await
            {
                PromptEnd::Cancelled => {
                    if let Some(msg) = acc.flush(None) {
                        self.append_and_persist_message(session_id, history, msg)
                            .await;
                    }
                    return Ok(StopReason::Interrupted);
                }
                PromptEnd::IdleHang {
                    idle_duration,
                    worker_pid,
                } => {
                    if let Some(msg) = acc.flush(None) {
                        self.append_and_persist_message(session_id, history, msg)
                            .await;
                    }
                    let pid_str = worker_pid
                        .map(|p| format!(" (worker pid {p})"))
                        .unwrap_or_default();
                    return Err(RpcError {
                        code: RPC_IDLE_HANG_TIMEOUT,
                        message: format!(
                            "{ACP_IDLE_HANG_ERROR_MARKER}: turn had no activity for {}s{pid_str}; terminated wedged agy acp worker",
                            idle_duration.as_secs(),
                        ),
                    });
                }
                PromptEnd::Failed(err) => {
                    if let Some(msg) = acc.flush(None) {
                        self.append_and_persist_message(session_id, history, msg)
                            .await;
                    }
                    return Err(err);
                }
                PromptEnd::Done(result) => {
                    let mut stop = map_stop_reason(result.get("stopReason").and_then(Value::as_str));
                    if let Some(mut msg) = acc.flush(parse_prompt_usage(&result)) {
                        msg.stop_reason = Some(stop.clone());
                        self.append_and_persist_message(session_id, history, msg)
                            .await;
                    }
                    let queued = self.drain_pending_messages(session_id);
                    if queued.is_empty() || stop != StopReason::EndTurn {
                        if stop == StopReason::ToolUse {
                            stop = StopReason::EndTurn;
                        }
                        return Ok(stop);
                    }
                    for m in &queued {
                        self.append_and_persist_message(session_id, history, m.clone())
                            .await;
                    }
                    prompt = prompt_blocks(&queued);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_context::SessionContextExtension;
    use crate::session_store::SessionStoreExtension;
    use std::path::Path;
    use horsie_core::{AgentTarget, ContentBlock, ProviderRegistry, Role, ToolRegistry};
    use crate::mcp::parse_mcp_json;

    #[test]
    fn servers_with_secret_handles_are_not_handed_to_agy() {
        let servers = parse_mcp_json(
            r#"{"mcpServers":{
                "plain":{"url":"https://a.example/mcp","headers":{"X-Api":"literal"}},
                "hdr":{"url":"https://b.example/mcp","headers":{"Authorization":"Bearer {{secret:b.token}}"}},
                "env":{"command":"srv","env":{"TOKEN":"{{secret:c.token}}"}},
                "arg":{"command":"srv","args":["--t={{secret:d.token}}"]}
            }}"#,
            Path::new("/tmp"),
            Path::new("/tmp/.mcp.json"),
            "direct",
            true,
        )
        .unwrap();
        let out = build_acp_mcp_servers(None, &servers);
        let names: Vec<&str> = out.iter().filter_map(|v| v["name"].as_str()).collect();
        assert_eq!(names, vec!["plain"]);
        assert!(!serde_json::to_string(&out).unwrap().contains("{{secret:"));
    }

    #[tokio::test]
    async fn skipped_secret_servers_surface_unsupported_runtime_on_snapshot() {
        let dir = std::env::temp_dir().join(format!("agy-secret-snap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("AgySecretSpace").unwrap();
        let sess = store
            .create_session_with_target(&space.id, Some("agy-test".into()), AgentTarget::agy(None))
            .unwrap();
        let profile_id = SessionStore::space_profile_id(&space.id);
        store
            .write_plugin_file(
                &profile_id,
                crate::session_store::PLUGIN_KIND_CUSTOM,
                crate::mcp::MCP_CONFIG_FILENAME,
                &json!({
                    "mcpServers": {
                        "plain": { "url": "https://a.example/mcp" },
                        "secret-srv": {
                            "url": "https://b.example/mcp",
                            "headers": { "Authorization": "Bearer {{secret:gh.token}}" }
                        }
                    }
                })
                .to_string(),
            )
            .unwrap();

        let mcp = crate::mcp::McpManager::new(store.clone());
        let extensions = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        let runtime = AgyRuntime::new(
            store.clone(),
            Agent::new(extensions),
            Arc::new(ExternalAgentConfig::default_agy),
        );
        runtime.set_mcp_manager(mcp.clone());

        let (scope_id, discovered) = runtime.collect_scoped_mcp_servers(&sess.id);
        let (acp_servers, skipped) = partition_acp_mcp_servers(None, &discovered);
        assert_eq!(acp_servers.len(), 1);
        assert_eq!(acp_servers[0]["name"], "plain");
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].name, "secret-srv");

        runtime
            .record_skipped_secret_servers(scope_id.as_deref(), &skipped)
            .await;

        let snaps = mcp
            .scope_snapshots(&profile_id, &store.space_plugins_dir(&space.id))
            .await;
        let secret_snap = snaps.iter().find(|s| s.name == "secret-srv").unwrap();
        assert!(
            matches!(secret_snap.status, crate::mcp::McpServerStatus::Error(ref e) if e.contains("unsupported_runtime")),
            "expected unsupported_runtime error status, got: {:?}",
            secret_snap.status
        );
        let issue = secret_snap
            .secret_issue
            .as_ref()
            .expect("secret_issue must be populated");
        assert_eq!(issue.space_id, space.id);
        assert_eq!(issue.name, "gh.token");
        assert_eq!(issue.code, "unsupported_runtime");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ti_bridge_tools_are_always_allowed() {
        let eager = json!({"name": "mcp_horsie_space_issues", "rawInput": {"action": "delete"}});
        let lazy = json!({"name": "call_mcp_tool", "rawInput": {"ServerName": "horsie", "ToolName": "horsie_spaces"}});
        let other_mcp = json!({"name": "call_mcp_tool", "rawInput": {"ServerName": "github"}});
        let shell = json!({"name": "run_command", "rawInput": {"CommandLine": "rm -rf x"}});
        for mode in [
            PermissionMode::Ask,
            PermissionMode::Auto,
            PermissionMode::Plan,
            PermissionMode::FullAuto,
        ] {
            for unattended in [false, true] {
                assert_eq!(permission_route(&eager, mode, unattended), PermissionRoute::Allow);
                assert_eq!(permission_route(&lazy, mode, unattended), PermissionRoute::Allow);
            }
        }
        assert_eq!(permission_route(&shell, PermissionMode::Ask, false), PermissionRoute::AskUser);
        assert_eq!(permission_route(&other_mcp, PermissionMode::Auto, false), PermissionRoute::AskUser);
        assert_eq!(permission_route(&shell, PermissionMode::Ask, true), PermissionRoute::Deny);
        assert_eq!(permission_route(&shell, PermissionMode::FullAuto, true), PermissionRoute::Allow);
    }

    #[test]
    fn mode_level_and_model_mapping() {
        assert_eq!(map_agy_mode(PermissionMode::Ask), "default");
        assert_eq!(map_agy_mode(PermissionMode::Plan), "plan");
        assert_eq!(map_agy_mode(PermissionMode::FullAuto), "auto");
        assert_eq!(map_agy_thought_level(ThinkingLevel::Off), "low");
        assert_eq!(
            parse_agy_models(
                "Fetching available models...\ngemini-4-neon-high\tGemini Neon (High)\nclaude-opus-5-5-low\tClaude\n"
            ),
            vec!["gemini-4-neon-high", "claude-opus-5-5-low"]
        );
    }

    fn temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn write_script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-agy");
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn setup(data_dir: &Path, binary: &Path) -> (Arc<SessionStore>, Arc<AgyRuntime>, String, String) {
        let store = SessionStore::open(data_dir).unwrap();
        let extensions = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        extensions
            .register_extension(Arc::new(SessionStoreExtension::new(store.clone())))
            .unwrap();
        extensions
            .register_extension(Arc::new(SessionContextExtension::new(store.clone())))
            .unwrap();
        let space_id = store.list_user_spaces().unwrap()[0].id.clone();
        let meta = store
            .create_session_with_target(
                &space_id,
                Some("agy".into()),
                AgentTarget::agy(Some("gemini-4-carbon-medium".into())),
            )
            .unwrap();
        let mut cfg = ExternalAgentConfig::default_agy();
        cfg.enabled = true;
        cfg.binary_path = binary.to_string_lossy().into_owned();
        let runtime = AgyRuntime::new(
            store.clone(),
            Agent::new(extensions),
            Arc::new(move || cfg.clone()),
        );
        (store, runtime, space_id, meta.id)
    }

    fn run_config(session_id: &str, dir: &Path, mode: PermissionMode) -> AgentRunConfig {
        AgentRunConfig {
            session_id: session_id.to_string(),
            provider_id: RUNTIME_AGY.into(),
            model_id: "default".into(),
            working_dir: dir.to_path_buf(),
            system_prompt: Some("Ti system prompt".into()),
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: mode,
            unattended: false,
            classifier: Default::default(),
            allowed_tools: None,
        }
    }

    #[cfg(unix)]
    const FAKE_AGY: &str = r#"#!/bin/sh
LOG="$(dirname "$0")/requests.log"
echo "argv: $*" >> "$LOG"
id_of() { printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  echo "$line" >> "$LOG"
  id=$(id_of "$line")
  case "$line" in
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":1}}" ;;
    *'"method":"session/resume"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"error\":{\"code\":-32603,\"message\":\"Failed to read session stale-id; retry, or load it with session/load\"}}" ;;
    *'"method":"session/load"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"error\":{\"code\":-32002,\"message\":\"Session not found: stale-id\"}}" ;;
    *'"method":"session/new"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessionId\":\"agy-sess-1\"}}" ;;
    *'"method":"session/set_'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/cancel"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$PROMPT_ID,\"result\":{\"stopReason\":\"cancelled\"}}" ;;
    *'"method":"session/prompt"'*)
      PROMPT_ID=$id
      case "$line" in
        *SLOW*) echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-sess-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"working"}}}}' ;;
        *)
          echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-sess-1","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"thinking..."}}}}'
          echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-sess-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hello "}}}}'
          echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-sess-1","update":{"sessionUpdate":"tool_call","toolCallId":"c1","name":"run_command","title":"ls","status":"pending","rawInput":{"CommandLine":"ls"}}}}'
          echo '{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"sessionId":"agy-sess-1","toolCall":{"toolCallId":"c1","name":"mcp_horsie_space_issues","rawInput":{}},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"},{"optionId":"deny","name":"Deny","kind":"reject_once"}]}}'
          ;;
      esac ;;
    *'"id":900'*)
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-sess-1","update":{"sessionUpdate":"tool_call_update","toolCallId":"c1","status":"completed","rawOutput":{"output":"a.txt","exit_code":0}}}}'
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-sess-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}}'
      echo "{\"jsonrpc\":\"2.0\",\"id\":$PROMPT_ID,\"result\":{\"stopReason\":\"end_turn\",\"usage\":{\"inputTokens\":12,\"outputTokens\":3}}}" ;;
  esac
done
"#;

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_agy_turn_forwards_context_skills_mcp_agent_md_and_memories() {
        let dir = temp_dir("ti-agy-context");
        let script = write_script(&dir, FAKE_AGY);
        let (store, runtime, space_id, session_id) = setup(&dir.join("data"), &script);
        let workspace_dir = store.workspace_dir(&space_id);
        std::fs::create_dir_all(&workspace_dir).unwrap();
        // AGENT.md in workspace
        std::fs::write(workspace_dir.join("AGENT.md"), "Always follow space rules.").unwrap();
        // Space skill
        // Space plugin skill & .mcp.json (SQLite-backed)
        let space_profile = SessionStore::space_profile_id(&space_id);
        store
            .write_plugin_file(
                &space_profile,
                crate::session_store::PLUGIN_KIND_DIRECT,
                "skills/deploy-helper/SKILL.md",
                "---\nname: deploy-helper\ndescription: Helps deploy safely.\n---\nRun checks first.\n",
            )
            .unwrap();
        // Space .mcp.json (stdio + http)
        store
            .write_plugin_file(
                &space_profile,
                crate::session_store::PLUGIN_KIND_DIRECT,
                ".mcp.json",
                r#"{"mcpServers":{"docs":{"command":"npx","args":["-y","docs-mcp"],"env":{"KEY":"VAL"}},"remote":{"url":"https://example.test/mcp","headers":{"X-Api":"secret"}}}}"#,
            )
            .unwrap();
        // Space memory (SQLite-backed)
        store.ensure_space_memory(&space_id, "Default").unwrap();
        store
            .write_space_memory_index(&space_id, "- [arch.md](arch.md) — Architecture notes.\n")
            .unwrap();

        store
            .set_session_external_id(&session_id, Some("stale-id"))
            .unwrap();
        let mut events = runtime.event_sender().subscribe();
        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &workspace_dir, PermissionMode::Ask),
                &mut history,
                vec![Message::user_text("list files")],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(stop, StopReason::EndTurn);

        assert_eq!(history.len(), 4, "{history:#?}");
        assert_eq!(history[1].role, Role::Assistant);
        assert!(matches!(&history[1].content[1], ContentBlock::Text { text } if text == "Hello "));
        assert!(matches!(&history[1].content[2], ContentBlock::ToolCall(c) if c.name == "run_command"));
        assert!(matches!(&history[3].content[0], ContentBlock::Text { text } if text == "done"));
        assert_eq!(history[3].usage.as_ref().map(|u| u.input_tokens), Some(12));

        let mut kinds = Vec::new();
        while let Ok(ev) = events.try_recv() {
            kinds.push(match ev {
                AgentEvent::TextDelta { .. } => "text",
                AgentEvent::ThinkingDelta { .. } => "thinking",
                AgentEvent::ToolCallStarted { .. } => "tool_start",
                AgentEvent::ToolCallFinished { .. } => "tool_end",
                AgentEvent::TurnEnd { .. } => "turn_end",
                _ => continue,
            });
        }
        assert_eq!(
            kinds,
            ["thinking", "text", "tool_start", "tool_end", "text", "turn_end"]
        );

        let meta = store.get_session(&session_id).unwrap().unwrap();
        assert_eq!(meta.external_session_id.as_deref(), Some("agy-sess-1"));
        let log = std::fs::read_to_string(dir.join("requests.log")).unwrap();
        assert!(log.contains("argv: acp"));
        assert!(log.contains(r#""sessionId":"stale-id""#), "{log}");
        // Verify AGENT.md, skills, memories, and MCP servers all reached agy
        assert!(log.contains("Always follow space rules."), "AGENT.md missing: {log}");
        assert!(log.contains("deploy-helper"), "skill missing: {log}");
        assert!(log.contains("Architecture notes."), "memory missing: {log}");
        assert!(log.contains(r#""name":"docs""#), "stdio MCP missing: {log}");
        assert!(log.contains(r#""name":"remote""#), "http MCP missing: {log}");
        assert!(log.contains(r#""additionalDirectories""#), "additionalDirectories missing: {log}");
        assert!(
            !log.contains(&store.space_memory_dir(&space_id).display().to_string()),
            "space memory dir must not be mounted in additionalDirectories: {log}"
        );
        assert!(
            !log.contains(&store.space_plugins_dir(&space_id).display().to_string()),
            "space plugins dir must not be mounted in additionalDirectories: {log}"
        );
        assert!(log.contains(r#""modeId":"default""#));
        assert!(log.contains(r#""modelId":"gemini-4-carbon-medium""#));
        assert!(log.contains(r#""optionId":"allow""#), "{log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_agy_cancel_sends_session_cancel() {
        let dir = temp_dir("ti-agy-cancel");
        let script = write_script(&dir, FAKE_AGY);
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);
        let mut events = runtime.event_sender().subscribe();
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        let cancel_task = tokio::spawn(async move {
            let saw_working = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match events.recv().await {
                        Ok(AgentEvent::TextDelta { delta, .. }) if delta == "working" => {
                            return true;
                        }
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return false,
                    }
                }
            })
            .await
            .unwrap_or(false);
            c2.cancel();
            saw_working
        });
        let mut history = Vec::new();
        let stop = tokio::time::timeout(
            Duration::from_secs(10),
            runtime.run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("SLOW task")],
                cancel,
            ),
        )
        .await
        .expect("cancel must not hang")
        .unwrap();
        assert!(cancel_task.await.unwrap(), "expected 'working' TextDelta before cancel");
        assert_eq!(stop, StopReason::Interrupted);
        assert!(matches!(&history.last().unwrap().content[0], ContentBlock::Text { text } if text == "working"));
        let log = std::fs::read_to_string(dir.join("requests.log")).unwrap();
        assert!(log.contains(r#""method":"session/cancel""#));
        assert!(log.contains(r#""modeId":"auto""#));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_binary_fails_the_turn() {
        let dir = temp_dir("ti-agy-missing");
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &dir.join("no-such-agy"));
        let mut history = Vec::new();
        let err = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::Ask),
                &mut history,
                vec![Message::user_text("hi")],
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Failed to start Antigravity CLI"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bot_session_forwards_bot_agent_md_memory_skills_mcp_and_isolates_from_space() {
        let dir = temp_dir("ti-agy-bot");
        let script = write_script(&dir, FAKE_AGY);
        let (store, runtime, space_id, _coding_session_id) = setup(&dir.join("data"), &script);

        // Space-only skill & MCP (must NOT leak into bot session).
        let space_profile = SessionStore::space_profile_id(&space_id);
        store
            .write_plugin_file(
                &space_profile,
                crate::session_store::PLUGIN_KIND_DIRECT,
                "skills/space-only-skill/SKILL.md",
                "---\nname: space-only-skill\ndescription: Coding sessions only.\n---\nBody\n",
            )
            .unwrap();
        store
            .write_plugin_file(
                &space_profile,
                crate::session_store::PLUGIN_KIND_DIRECT,
                ".mcp.json",
                r#"{"mcpServers":{"space_only_mcp":{"url":"https://space.test/mcp"}}}"#,
            )
            .unwrap();

        let bot = store
            .create_bot(
                &space_id,
                "Release Bot",
                "🤖",
                "Always double-check release tags.",
                Some(AgentTarget::agy(Some("gemini-4-neon-high".into()))),
                ThinkingLevel::High,
            )
            .unwrap();
        store.ensure_bot_memory(&bot.id, &bot.name).unwrap();
        store
            .write_bot_memory_index(&bot.id, "- [releases.md](releases.md) — Release log.\n")
            .unwrap();
        let bot_profile = SessionStore::bot_profile_id(&bot.id);
        store
            .write_plugin_file(
                &bot_profile,
                crate::session_store::PLUGIN_KIND_DIRECT,
                "skills/release-check/SKILL.md",
                "---\nname: release-check\ndescription: Verify release checklist.\n---\nCheck git tag.\n",
            )
            .unwrap();
        store
            .write_plugin_file(
                &bot_profile,
                crate::session_store::PLUGIN_KIND_DIRECT,
                ".mcp.json",
                r#"{"mcpServers":{"bot_only_mcp":{"url":"https://bot.test/mcp"}}}"#,
            )
            .unwrap();

        let workspace_dir = store.workspace_dir(&space_id);
        std::fs::create_dir_all(&workspace_dir).unwrap();
        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &run_config(&bot.session_id, &workspace_dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("check release")],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(stop, StopReason::EndTurn);

        let log = std::fs::read_to_string(dir.join("requests.log")).unwrap();
        assert!(log.contains("Always double-check release tags."), "bot agent.md missing: {log}");
        assert!(log.contains("Release log."), "bot memory missing: {log}");
        assert!(log.contains("release-check"), "bot skill missing: {log}");
        assert!(log.contains(r#""name":"bot_only_mcp""#), "bot MCP missing: {log}");
        assert!(
            !log.contains(&store.bot_plugins_dir(&bot.id).display().to_string()),
            "bot plugins dir must not be mounted in additionalDirectories: {log}"
        );
        assert!(
            !log.contains(&store.bot_memory_dir(&bot.id).display().to_string()),
            "bot memory dir must not be mounted in additionalDirectories: {log}"
        );
        // Strict bot isolation: no space skill or space MCP server.
        assert!(!log.contains("space-only-skill"), "space skill leaked into bot: {log}");
        assert!(!log.contains("space_only_mcp"), "space MCP leaked into bot: {log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runtime_switch_recovers_from_failed_resume_and_hands_off_prior_history() {
        let dir = temp_dir("ti-agy-handoff");
        let script = write_script(&dir, FAKE_AGY);
        let (store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);
        // Simulate a session that previously ran on Claude Code with a Claude Code UUID.
        store
            .set_session_external_id(&session_id, Some("855d086f-4554-4918-a43a-cfef11b0fe94"))
            .unwrap();
        let mut history = vec![
            Message::user_text("We decided to use SQLite WAL mode."),
            Message::assistant(vec![ContentBlock::Text {
                text: "Got it — I will keep SQLite WAL mode enabled.".into(),
            }]),
        ];

        let stop = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("Continue from where we left off.")],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(stop, StopReason::EndTurn);

        // New agy conversation ID replaced the foreign Claude Code UUID.
        let meta = store.get_session(&session_id).unwrap().unwrap();
        assert_eq!(meta.external_session_id.as_deref(), Some("agy-sess-1"));
        let log = std::fs::read_to_string(dir.join("requests.log")).unwrap();
        assert!(log.contains(r#""method":"session/resume""#), "{log}");
        assert!(log.contains(r#""method":"session/load""#), "{log}");
        assert!(log.contains(r#""method":"session/new""#), "{log}");
        assert!(log.contains("prior_conversation_history"), "missing handoff: {log}");
        assert!(log.contains("We decided to use SQLite WAL mode."), "missing user history: {log}");
        assert!(log.contains("Got it — I will keep SQLite WAL mode enabled."), "missing assistant history: {log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_exit_mid_prompt_returns_error_promptly() {
        let dir = temp_dir("ti-agy-crash");
        let crash_script = r#"#!/bin/sh
id_of() { printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":1}}" ;;
    *'"method":"session/new"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessionId\":\"agy-crash-1\"}}" ;;
    *'"method":"session/set_'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/prompt"'*)
      echo "fatal: simulated crash" >&2
      exit 1
      ;;
  esac
done
"#;
        let script = write_script(&dir, crash_script);
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);
        let mut history = Vec::new();
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            runtime.run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("crash now")],
                CancellationToken::new(),
            ),
        )
        .await
        .expect("mid-prompt crash must not hang in select loop")
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("closed the connection"), "{msg}");
        assert!(msg.contains("simulated crash"), "{msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_during_setup_interrupts_promptly() {
        let dir = temp_dir("ti-agy-cancel-setup");
        let script = write_script(&dir, "#!/bin/sh\nsleep 30\n");
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            c2.cancel();
        });
        let mut history = Vec::new();
        let stop = tokio::time::timeout(
            Duration::from_secs(5),
            runtime.run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("hi")],
                cancel,
            ),
        )
        .await
        .expect("cancel during setup must not wait for SETUP_TIMEOUT")
        .unwrap();
        assert_eq!(stop, StopReason::Interrupted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn boot_auth_required_retries_once_and_succeeds() {
        let dir = temp_dir("ti-agy-auth-retry-ok");
        let script_body = r#"#!/bin/sh
DIR="$(dirname "$0")"
if [ "$1" = "login" ] && [ "$2" = "--status" ]; then
  echo "checked" >> "$DIR/auth_status.log"
  exit 0
fi
COUNT_FILE="$DIR/spawns.count"
N=0
if [ -f "$COUNT_FILE" ]; then N=$(cat "$COUNT_FILE"); fi
N=$((N + 1))
echo "$N" > "$COUNT_FILE"
id_of() { printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":1}}" ;;
    *'"method":"session/new"'*)
      if [ "$N" -eq 1 ]; then
        echo "boot.go:103] Silent sign-in failed; auth_required" >&2
        echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"error\":{\"code\":-32000,\"message\":\"Authentication required\"}}"
      else
        echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessionId\":\"agy-retry-ok\"}}"
      fi ;;
    *'"method":"session/set_'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/prompt"'*)
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-retry-ok","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"recovered"}}}}'
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"stopReason\":\"end_turn\"}}" ;;
  esac
done
"#;
        let script = write_script(&dir, script_body);
        let (store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);
        runtime.set_timings(Duration::from_millis(50), DEFAULT_IDLE_TTL);

        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("hello")],
                CancellationToken::new(),
            )
            .await
            .expect("transient auth_required on first spawn should recover via retry");
        assert_eq!(stop, StopReason::EndTurn);
        assert!(matches!(
            &history.last().unwrap().content[0],
            ContentBlock::Text { text } if text == "recovered"
        ));
        let spawns: usize = std::fs::read_to_string(dir.join("spawns.count"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(spawns, 2, "expected exactly 2 spawns (1 failure + 1 retry)");
        assert!(
            dir.join("auth_status.log").exists(),
            "expected diagnostic `agy login --status` check"
        );
        let meta = store.get_session(&session_id).unwrap().unwrap();
        assert_eq!(meta.external_session_id.as_deref(), Some("agy-retry-ok"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn boot_auth_required_fails_after_second_consecutive_error() {
        let dir = temp_dir("ti-agy-auth-retry-fail");
        let script_body = r#"#!/bin/sh
DIR="$(dirname "$0")"
if [ "$1" = "login" ] && [ "$2" = "--status" ]; then
  echo "checked" >> "$DIR/auth_status.log"
  exit 1
fi
COUNT_FILE="$DIR/spawns.count"
N=0
if [ -f "$COUNT_FILE" ]; then N=$(cat "$COUNT_FILE"); fi
N=$((N + 1))
echo "$N" > "$COUNT_FILE"
id_of() { printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":1}}" ;;
    *'"method":"session/new"'*)
      echo "boot.go:103] Silent sign-in failed (attempt $N)" >&2
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"error\":{\"code\":-32000,\"message\":\"Authentication required\"}}" ;;
  esac
done
"#;
        let script = write_script(&dir, script_body);
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);
        runtime.set_timings(Duration::from_millis(50), DEFAULT_IDLE_TTL);

        let mut history = Vec::new();
        let err = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("hello")],
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Authentication required"), "{msg}");
        assert!(msg.contains("Silent sign-in failed (attempt 2)"), "{msg}");
        let spawns: usize = std::fs::read_to_string(dir.join("spawns.count"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(spawns, 2, "must retry exactly once before failing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn pid_is_alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    #[cfg(unix)]
    const KEEPALIVE_FAKE_AGY: &str = r#"#!/bin/sh
DIR="$(dirname "$0")"
LOG="$DIR/requests.log"
echo "$$" >> "$DIR/pids.log"
id_of() { printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  echo "pid=$$ $line" >> "$LOG"
  id=$(id_of "$line")
  case "$line" in
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":1}}" ;;
    *'"method":"session/resume"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/new"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessionId\":\"agy-ka-1\"}}" ;;
    *'"method":"session/set_'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/prompt"'*)
      echo "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"agy-ka-1\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{\"type\":\"text\",\"text\":\"reply-from-$$\"}}}}"
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"stopReason\":\"end_turn\"}}" ;;
  esac
done
"#;

    #[cfg(unix)]
    #[tokio::test]
    async fn keepalive_reuses_same_pid_across_consecutive_turns() {
        let dir = temp_dir("ti-agy-ka-reuse");
        let script = write_script(&dir, KEEPALIVE_FAKE_AGY);
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);

        let mut history = Vec::new();
        let stop1 = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("turn 1")],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(stop1, StopReason::EndTurn);
        let reply1 = match &history.last().unwrap().content[0] {
            ContentBlock::Text { text } => text.clone(),
            other => panic!("unexpected content: {other:?}"),
        };

        // Change system_prompt between turns (e.g. memory/index.md edit): the kept-alive
        // process must still be reused so the conversation keeps its prompt prefix / KV cache.
        let mut cfg2 = run_config(&session_id, &dir, PermissionMode::FullAuto);
        cfg2.system_prompt = Some("Updated Ti system prompt after memory edit".into());
        let stop2 = runtime
            .run_turn_with_messages(
                &cfg2,
                &mut history,
                vec![Message::user_text("turn 2")],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(stop2, StopReason::EndTurn);
        let reply2 = match &history.last().unwrap().content[0] {
            ContentBlock::Text { text } => text.clone(),
            other => panic!("unexpected content: {other:?}"),
        };

        assert_eq!(reply1, reply2, "consecutive turns must reuse the same agy acp PID");
        let pids: Vec<String> = std::fs::read_to_string(dir.join("pids.log"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(pids.len(), 1, "expected only 1 spawn, got {pids:?}");

        // Turn 2 must go directly to session/prompt: 0 extra session/new, 0 extra session/resume.
        let log = std::fs::read_to_string(dir.join("requests.log")).unwrap();
        assert_eq!(
            log.matches(r#""method":"session/new""#).count(),
            1,
            "expected exactly 1 session/new across both turns: {log}"
        );
        assert_eq!(
            log.matches(r#""method":"session/resume""#).count(),
            0,
            "expected 0 session/resume on warm kept-alive turn: {log}"
        );
        assert_eq!(
            log.matches(r#""method":"session/prompt""#).count(),
            2,
            "expected 2 session/prompt calls across both turns: {log}"
        );

        runtime.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_session_resources_kills_kept_alive_process() {
        let dir = temp_dir("ti-agy-ka-cancel");
        let script = write_script(&dir, KEEPALIVE_FAKE_AGY);
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);

        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("turn 1")],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(stop, StopReason::EndTurn);

        let pid: u32 = std::fs::read_to_string(dir.join("pids.log"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(pid_is_alive(pid), "expected kept-alive agy pid {pid} to be alive");

        runtime.cancel_session_resources(&session_id).await;
        assert!(
            !pid_is_alive(pid),
            "cancel_session_resources must kill and reap kept-alive pid {pid}"
        );
        assert!(
            runtime.kept_alive.lock().unwrap().is_empty(),
            "kept_alive pool must be empty after cancel_session_resources"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mid_idle_child_exit_transparently_respawns_with_session_resume() {
        let dir = temp_dir("ti-agy-ka-respawn");
        let script = write_script(&dir, KEEPALIVE_FAKE_AGY);
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);

        let mut history = Vec::new();
        let stop1 = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("turn 1")],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(stop1, StopReason::EndTurn);

        let pid1: u32 = std::fs::read_to_string(dir.join("pids.log"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(pid_is_alive(pid1), "expected pid {pid1} alive before external kill");

        // Simulate the kept-alive agy process dying while idle between turns.
        let status = std::process::Command::new("kill")
            .args(["-9", &pid1.to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        // Wait briefly for the watcher to reap it (and verify pool self-cleans).
        for _ in 0..40 {
            if !pid_is_alive(pid1) && runtime.kept_alive.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!pid_is_alive(pid1));

        let stop2 = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("turn 2 after crash")],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(stop2, StopReason::EndTurn);

        let pids: Vec<u32> = std::fs::read_to_string(dir.join("pids.log"))
            .unwrap()
            .lines()
            .map(|l| l.trim().parse().unwrap())
            .collect();
        assert_eq!(pids.len(), 2, "expected respawn after mid-idle death: {pids:?}");
        assert_ne!(pids[0], pids[1]);

        let log = std::fs::read_to_string(dir.join("requests.log")).unwrap();
        assert!(
            log.contains(r#""method":"session/resume""#) && log.contains(r#""sessionId":"agy-ka-1""#),
            "expected transparent session/resume on respawn: {log}"
        );

        runtime.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_reaps_all_kept_alive_processes() {
        let dir = temp_dir("ti-agy-ka-shutdown");
        let script = write_script(&dir, KEEPALIVE_FAKE_AGY);
        let (store, runtime, space_id, session1) = setup(&dir.join("data"), &script);
        let session2 = store
            .create_session_with_target(
                &space_id,
                Some("agy-2".into()),
                AgentTarget::agy(Some("gemini-4-carbon-medium".into())),
            )
            .unwrap()
            .id;

        let mut h1 = Vec::new();
        let mut h2 = Vec::new();
        assert_eq!(
            runtime
                .run_turn_with_messages(
                    &run_config(&session1, &dir, PermissionMode::FullAuto),
                    &mut h1,
                    vec![Message::user_text("s1")],
                    CancellationToken::new(),
                )
                .await
                .unwrap(),
            StopReason::EndTurn
        );
        assert_eq!(
            runtime
                .run_turn_with_messages(
                    &run_config(&session2, &dir, PermissionMode::FullAuto),
                    &mut h2,
                    vec![Message::user_text("s2")],
                    CancellationToken::new(),
                )
                .await
                .unwrap(),
            StopReason::EndTurn
        );

        let pids: Vec<u32> = std::fs::read_to_string(dir.join("pids.log"))
            .unwrap()
            .lines()
            .map(|l| l.trim().parse().unwrap())
            .collect();
        assert_eq!(pids.len(), 2);
        assert!(pid_is_alive(pids[0]) && pid_is_alive(pids[1]));

        runtime.shutdown().await;
        assert!(!pid_is_alive(pids[0]), "pid {} must be reaped by shutdown", pids[0]);
        assert!(!pid_is_alive(pids[1]), "pid {} must be reaped by shutdown", pids[1]);
        assert!(runtime.kept_alive.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn idle_ttl_evicts_and_kills_kept_alive_process() {
        let dir = temp_dir("ti-agy-ka-ttl");
        let script = write_script(&dir, KEEPALIVE_FAKE_AGY);
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);
        runtime.set_timings(Duration::from_millis(50), Duration::from_millis(150));

        let mut history = Vec::new();
        assert_eq!(
            runtime
                .run_turn_with_messages(
                    &run_config(&session_id, &dir, PermissionMode::FullAuto),
                    &mut history,
                    vec![Message::user_text("turn 1")],
                    CancellationToken::new(),
                )
                .await
                .unwrap(),
            StopReason::EndTurn
        );

        let pid: u32 = std::fs::read_to_string(dir.join("pids.log"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(pid_is_alive(pid));

        for _ in 0..80 {
            if !pid_is_alive(pid) && runtime.kept_alive.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!pid_is_alive(pid), "idle TTL should kill and reap pid {pid}");
        assert!(runtime.kept_alive.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn additional_dirs_scopes_attachments_strictly_to_session_dir() {
        let dir = temp_dir("ti-agy-att-scope");
        let fake_bin = dir.join("fake-agy");
        let (store, runtime, _space_id, session_id) = setup(&dir.join("data"), &fake_bin);

        let dirs = runtime.additional_dirs(&session_id);
        let session_att_dir = store.session_attachments_dir(&session_id);
        let global_att_dir = store.attachments_dir();

        assert!(
            session_att_dir.is_dir(),
            "session attachments dir should be created upfront"
        );
        assert!(
            dirs.contains(&session_att_dir),
            "expected session attachments dir in additional_dirs, got: {dirs:?}"
        );
        assert!(
            !dirs.contains(&global_att_dir),
            "global attachments dir must never be exposed in additional_dirs, got: {dirs:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    const STEER_FAKE_AGY: &str = r#"#!/usr/bin/env python3
import json, os, sys, threading, time

log_path = os.path.join(os.getcwd(), "wire.log")
lock = threading.Lock()
def record(obj):
    with lock:
        with open(log_path, "a") as f:
            f.write(json.dumps(obj) + "\n")

def send(obj):
    with lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

active_prompt = None
tool_done = threading.Event()
cancelled = threading.Event()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    record({"dir": "in", "msg": msg})
    method = msg.get("method")
    mid = msg.get("id")
    params = msg.get("params", {})

    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": "agy-steer-1"}})
    elif method == "session/set_mode" or method == "session/set_model" or method == "session/set_config_option":
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
    elif method == "session/cancel":
        cancelled.set()
        if active_prompt is not None:
            send({"jsonrpc": "2.0", "id": active_prompt, "result": {"stopReason": "cancelled"}})
            active_prompt = None
    elif method == "session/prompt":
        text = "".join(b.get("text", "") for b in params.get("prompt", []) if b.get("type") == "text")
        if active_prompt is not None:
            # Exact agy acp 1.6.4 handoff behavior: immediately resolve prior prompt with end_turn
            # while leaving the in-flight tool call running under the new prompt.
            old_id = active_prompt
            active_prompt = mid
            send({"jsonrpc": "2.0", "id": old_id, "result": {"stopReason": "end_turn"}})
            if "hang-after-steer" in text:
                def wait_cancel(pid=mid):
                    cancelled.wait(timeout=10)
                threading.Thread(target=wait_cancel, daemon=True).start()
            else:
                def finish_with_steer(pid=mid, steer_text=text):
                    time.sleep(0.08)
                    send({"jsonrpc": "2.0", "method": "session/update", "params": {
                        "sessionId": "agy-steer-1",
                        "update": {
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": "tc-1",
                            "name": "run_command",
                            "status": "completed",
                            "rawOutput": {"output": "DONE_SLEEP", "exit_code": 0}
                        }
                    }})
                    time.sleep(0.02)
                    send({"jsonrpc": "2.0", "method": "session/update", "params": {
                        "sessionId": "agy-steer-1",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": f"RESULT:{steer_text}"}
                        }
                    }})
                    send({"jsonrpc": "2.0", "id": pid, "result": {"stopReason": "end_turn"}})
                threading.Thread(target=finish_with_steer, daemon=True).start()
        elif text == "start-tool":
            active_prompt = mid
            send({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "agy-steer-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-1",
                    "name": "run_command",
                    "status": "in_progress",
                    "rawInput": {"CommandLine": "sleep 1"}
                }
            }})
        elif text == "tool-completes-then-finish":
            active_prompt = mid
            def run_tool_then_finish(pid=mid):
                global active_prompt
                send({"jsonrpc": "2.0", "method": "session/update", "params": {
                    "sessionId": "agy-steer-1",
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "tc-2",
                        "name": "run_command",
                        "status": "in_progress",
                        "rawInput": {"CommandLine": "echo hi"}
                    }
                }})
                time.sleep(0.05)
                send({"jsonrpc": "2.0", "method": "session/update", "params": {
                    "sessionId": "agy-steer-1",
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "tc-2",
                        "name": "run_command",
                        "status": "completed",
                        "rawOutput": {"output": "hi", "exit_code": 0}
                    }
                }})
                time.sleep(0.08)
                if active_prompt == pid:
                    send({"jsonrpc": "2.0", "method": "session/update", "params": {
                        "sessionId": "agy-steer-1",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": "FIRST_DONE"}
                        }
                    }})
                    send({"jsonrpc": "2.0", "id": pid, "result": {"stopReason": "end_turn"}})
                    active_prompt = None
            threading.Thread(target=run_tool_then_finish, daemon=True).start()
        elif text == "finish-fast":
            send({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "agy-steer-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "FAST_REPLY"}
                }
            }})
            send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
        else:
            send({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "agy-steer-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": f"ECHO:{text}"}
                }
            }})
            send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
"#;

    #[cfg(unix)]
    #[tokio::test]
    async fn mid_turn_steer_via_notify_hands_off_running_tool_call() {
        let dir = temp_dir("ti-agy-steer-notify");
        let script = write_script(&dir, STEER_FAKE_AGY);
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);

        let queue: Arc<Mutex<Vec<Message>>> = Arc::new(Mutex::new(Vec::new()));
        let queue_for_drain = queue.clone();
        runtime.set_pending_messages_drainer(Arc::new(move |_| {
            std::mem::take(&mut *queue_for_drain.lock().unwrap())
        }));

        let mut rx = runtime.event_sender().subscribe();
        let rt_clone = runtime.clone();
        let sid_clone = session_id.clone();
        let queue_clone = queue.clone();
        let steer_task = tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                if let AgentEvent::ToolCallStarted { .. } = ev {
                    queue_clone
                        .lock()
                        .unwrap()
                        .push(Message::user_text("BANANA_STEER_42"));
                    rt_clone.notify_pending_message(&sid_clone);
                    break;
                }
            }
        });

        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("start-tool")],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        steer_task.await.unwrap();
        assert_eq!(stop, StopReason::EndTurn);

        let texts: Vec<String> = history
            .iter()
            .filter_map(|m| match m.role {
                Role::Assistant => Some(
                    m.content
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            })
            .filter(|s| !s.is_empty())
            .collect();
        assert!(
            texts.iter().any(|t| t.contains("RESULT:BANANA_STEER_42")),
            "expected steered reply in history, got: {history:?}"
        );
        // The in-flight tool call started before steering must still finish cleanly.
        assert!(
            history.iter().any(|m| {
                m.content.iter().any(|b| {
                    matches!(b, ContentBlock::ToolResult(tr) if tr.tool_call_id == "tc-1")
                })
            }),
            "expected tool result for tc-1 after steer handoff, got: {history:?}"
        );
        // Steered user message must appear once and only once.
        let steered_count = history
            .iter()
            .filter(|m| {
                m.role == Role::User
                    && m.content.iter().any(|b| {
                        matches!(b, ContentBlock::Text { text } if text == "BANANA_STEER_42")
                    })
            })
            .count();
        assert_eq!(steered_count, 1);

        runtime.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mid_turn_steer_on_tool_completion_without_notify() {
        let dir = temp_dir("ti-agy-steer-tool-done");
        let script = write_script(&dir, STEER_FAKE_AGY);
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);

        let queue: Arc<Mutex<Vec<Message>>> = Arc::new(Mutex::new(Vec::new()));
        let queue_for_drain = queue.clone();
        runtime.set_pending_messages_drainer(Arc::new(move |_| {
            std::mem::take(&mut *queue_for_drain.lock().unwrap())
        }));

        let mut rx = runtime.event_sender().subscribe();
        let queue_clone = queue.clone();
        let enqueue_task = tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                if let AgentEvent::ToolCallStarted { .. } = ev {
                    // Enqueue WITHOUT calling notify_pending_message; tool completion should drain it.
                    queue_clone
                        .lock()
                        .unwrap()
                        .push(Message::user_text("TOOL_BOUNDARY_STEER"));
                    break;
                }
            }
        });

        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("tool-completes-then-finish")],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        enqueue_task.await.unwrap();
        assert_eq!(stop, StopReason::EndTurn);

        assert!(
            history.iter().any(|m| {
                m.role == Role::Assistant
                    && m.content.iter().any(|b| {
                        matches!(b, ContentBlock::Text { text } if text.contains("RESULT:TOOL_BOUNDARY_STEER"))
                    })
            }),
            "expected tool-boundary steer response in history, got: {history:?}"
        );

        runtime.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mid_turn_steer_cancel_interrupts_steered_prompt() {
        let dir = temp_dir("ti-agy-steer-cancel");
        let script = write_script(&dir, STEER_FAKE_AGY);
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);

        let queue: Arc<Mutex<Vec<Message>>> = Arc::new(Mutex::new(Vec::new()));
        let queue_for_drain = queue.clone();
        runtime.set_pending_messages_drainer(Arc::new(move |_| {
            std::mem::take(&mut *queue_for_drain.lock().unwrap())
        }));

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let rt_clone = runtime.clone();
        let sid_clone = session_id.clone();
        let queue_clone = queue.clone();
        let mut rx = runtime.event_sender().subscribe();
        let steer_then_cancel = tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                if let AgentEvent::ToolCallStarted { .. } = ev {
                    queue_clone
                        .lock()
                        .unwrap()
                        .push(Message::user_text("hang-after-steer"));
                    rt_clone.notify_pending_message(&sid_clone);
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    cancel_clone.cancel();
                    break;
                }
            }
        });

        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("start-tool")],
                cancel,
            )
            .await
            .unwrap();
        steer_then_cancel.await.unwrap();
        assert_eq!(stop, StopReason::Interrupted);

        runtime.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mid_turn_steer_waits_when_question_is_pending() {
        let dir = temp_dir("ti-agy-steer-wait-input");
        let script = write_script(&dir, STEER_FAKE_AGY);
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);

        let drain_calls = Arc::new(AtomicU64::new(0));
        let drain_calls_c = drain_calls.clone();
        let queue: Arc<Mutex<Vec<Message>>> =
            Arc::new(Mutex::new(vec![Message::user_text("QUEUED_WHILE_ASKING")]));
        let queue_c = queue.clone();
        runtime.set_pending_messages_drainer(Arc::new(move |_| {
            drain_calls_c.fetch_add(1, Ordering::Relaxed);
            std::mem::take(&mut *queue_c.lock().unwrap())
        }));

        // Register a pending question so is_waiting_for_input() is true.
        let q_cancel = CancellationToken::new();
        let q_req = horsie_core::QuestionRequest {
            id: new_id(),
            session_id: session_id.clone(),
            tool_call_id: "q-tc".into(),
            prompt: "Pick one?".into(),
            options: vec![],
            allow_multiple: false,
            allow_freeform: true,
        };
        let broker = runtime.question_broker.clone();
        let ev_tx = runtime.event_sender();
        let q_task = tokio::spawn(async move { broker.ask(q_req, &ev_tx, q_cancel.clone()).await });
        for _ in 0..40 {
            if runtime.is_waiting_for_input(&session_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(runtime.is_waiting_for_input(&session_id));

        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("finish-fast")],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(stop, StopReason::EndTurn);
        // Should NOT have steered mid-turn while a question was pending: FAST_REPLY completes
        // before QUEUED_WHILE_ASKING runs as a follow-up prompt in drive_prompts.
        assert_eq!(drain_calls.load(Ordering::Relaxed), 2);
        let assistant_texts: Vec<String> = history
            .iter()
            .filter_map(|m| {
                (m.role == Role::Assistant).then(|| {
                    m.content
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>()
                })
            })
            .collect();
        assert_eq!(
            assistant_texts,
            vec!["FAST_REPLY", "ECHO:QUEUED_WHILE_ASKING"],
            "expected queued message to run after finish-fast via drive_prompts"
        );

        runtime.question_broker.cancel_session(&session_id);
        let _ = q_task.await;
        runtime.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mid_turn_steer_respects_unattended_mode_drainer_isolation() {
        let dir = temp_dir("ti-agy-steer-unattended");
        let script = write_script(&dir, STEER_FAKE_AGY);
        let (store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);

        // Wire the same mode-filtered drainer ServerState uses: current turn is unattended=true.
        let store_for_drain = store.clone();
        runtime.set_pending_messages_drainer(Arc::new(move |sid| {
            store_for_drain
                .drain_pending_messages_for_mode(sid, true)
                .unwrap_or_default()
        }));

        // Enqueue an interactive user message (unattended=false) during the unattended turn.
        let mut rx = runtime.event_sender().subscribe();
        let store_c = store.clone();
        let sid_c = session_id.clone();
        let rt_c = runtime.clone();
        let enqueue_task = tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                if let AgentEvent::ToolCallStarted { .. } = ev {
                    store_c
                        .enqueue_pending_message_with_mode(
                            &sid_c,
                            &Message::user_text("INTERACTIVE_SHOULD_NOT_STEER"),
                            false,
                        )
                        .unwrap();
                    rt_c.notify_pending_message(&sid_c);
                    break;
                }
            }
        });

        let mut cfg = run_config(&session_id, &dir, PermissionMode::FullAuto);
        cfg.unattended = true;
        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &cfg,
                &mut history,
                vec![Message::user_text("tool-completes-then-finish")],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        enqueue_task.await.unwrap();
        assert_eq!(stop, StopReason::EndTurn);

        // The unattended turn must finish with FIRST_DONE and leave the interactive message queued.
        assert!(
            history.iter().any(|m| {
                m.role == Role::Assistant
                    && m.content.iter().any(|b| {
                        matches!(b, ContentBlock::Text { text } if text.contains("FIRST_DONE"))
                    })
            }),
            "expected unattended turn to finish without steering interactive message, got: {history:?}"
        );
        let remaining = store.list_pending_messages(&session_id).unwrap();
        assert_eq!(remaining.len(), 1);
        assert!(remaining[0].content.iter().any(|b| {
            matches!(b, ContentBlock::Text { text } if text == "INTERACTIVE_SHOULD_NOT_STEER")
        }));

        runtime.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mid_turn_steer_end_of_turn_race_delivers_once() {
        let dir = temp_dir("ti-agy-steer-eot-race");
        let script = write_script(&dir, STEER_FAKE_AGY);
        let (store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);

        let store_for_drain = store.clone();
        runtime.set_pending_messages_drainer(Arc::new(move |sid| {
            store_for_drain.drain_pending_messages(sid).unwrap_or_default()
        }));

        // Enqueue without notifying right before the fast turn starts so it lands at end-of-turn.
        store
            .enqueue_pending_message_with_mode(
                &session_id,
                &Message::user_text("EOT_RACE_MSG"),
                false,
            )
            .unwrap();

        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("finish-fast")],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(stop, StopReason::EndTurn);

        let user_count = history
            .iter()
            .filter(|m| {
                m.role == Role::User
                    && m.content.iter().any(|b| {
                        matches!(b, ContentBlock::Text { text } if text == "EOT_RACE_MSG")
                    })
            })
            .count();
        assert_eq!(user_count, 1, "EOT_RACE_MSG must be delivered exactly once");
        assert!(store.list_pending_messages(&session_id).unwrap().is_empty());

        runtime.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn idle_hang_watchdog_kills_wedged_worker_and_emits_error_and_turn_end() {
        let dir = temp_dir("ti-agy-watchdog-hang");
        let script_body = r#"#!/bin/sh
DIR="$(dirname "$0")"
echo "$$" >> "$DIR/pids.log"
COUNT_FILE="$DIR/spawns.count"
N=0
if [ -f "$COUNT_FILE" ]; then N=$(cat "$COUNT_FILE"); fi
N=$((N + 1))
echo "$N" > "$COUNT_FILE"
id_of() { printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":1}}" ;;
    *'"method":"session/resume"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/new"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessionId\":\"agy-wd-1\"}}" ;;
    *'"method":"session/set_'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/prompt"'*)
      if [ "$N" -eq 1 ]; then
        # Simulate agy acp deadlock: never send session/prompt response or updates.
        :
      else
        echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-wd-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"fresh-worker-ok"}}}}'
        echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"stopReason\":\"end_turn\"}}"
      fi ;;
  esac
done
"#;
        let script = write_script(&dir, script_body);
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);
        runtime.set_idle_hang_timeout(Duration::from_millis(200));

        let mut events = runtime.event_sender().subscribe();
        let mut history = Vec::new();
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            runtime.run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("wedge turn")],
                CancellationToken::new(),
            ),
        )
        .await
        .expect("idle-hang watchdog must fire promptly")
        .unwrap_err();

        let msg = err.to_string();
        assert!(
            is_acp_idle_hang_message(&msg),
            "expected idle-hang error marker, got: {msg}"
        );

        let mut saw_error = false;
        let mut saw_turn_end_error = false;
        while let Ok(ev) = events.try_recv() {
            match ev {
                AgentEvent::Error { message, .. } if is_acp_idle_hang_message(&message) => {
                    saw_error = true;
                }
                AgentEvent::TurnEnd {
                    stop_reason: StopReason::Error,
                    ..
                } => {
                    saw_turn_end_error = true;
                }
                _ => {}
            }
        }
        assert!(saw_error, "expected AgentEvent::Error on idle-hang");
        assert!(
            saw_turn_end_error,
            "expected AgentEvent::TurnEnd(Error) on idle-hang"
        );

        let pids: Vec<u32> = std::fs::read_to_string(dir.join("pids.log"))
            .unwrap()
            .lines()
            .map(|l| l.trim().parse().unwrap())
            .collect();
        assert_eq!(pids.len(), 1);
        assert!(
            !pid_is_alive(pids[0]),
            "wedged worker PID {} must be killed and reaped",
            pids[0]
        );

        // Next turn must spawn a fresh worker (wedged worker was evicted from kept_alive).
        let stop = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("second turn")],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(stop, StopReason::EndTurn);
        assert!(matches!(
            &history.last().unwrap().content[0],
            ContentBlock::Text { text } if text == "fresh-worker-ok"
        ));
        let pids2: Vec<u32> = std::fs::read_to_string(dir.join("pids.log"))
            .unwrap()
            .lines()
            .map(|l| l.trim().parse().unwrap())
            .collect();
        assert_eq!(pids2.len(), 2, "expected fresh spawn on second turn: {pids2:?}");
        assert_ne!(pids2[0], pids2[1]);

        runtime.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn idle_hang_watchdog_does_not_fire_during_streaming_activity() {
        let dir = temp_dir("ti-agy-watchdog-stream");
        let script_body = r#"#!/bin/sh
id_of() { printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":1}}" ;;
    *'"method":"session/new"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessionId\":\"agy-stream-1\"}}" ;;
    *'"method":"session/set_'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/prompt"'*)
      for i in 1 2 3 4; do
        sleep 0.3
        echo "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"agy-stream-1\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{\"type\":\"text\",\"text\":\"c$i-\"}}}}"
      done
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"stopReason\":\"end_turn\"}}" ;;
  esac
done
"#;
        let script = write_script(&dir, script_body);
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);
        // Total stream time ~1.2s > 1s timeout, but gap between chunks (~300ms) < 1s.
        // Generous margins: slow CI runners can stall the script for a few hundred ms.
        runtime.set_idle_hang_timeout(Duration::from_millis(1000));

        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("stream slowly")],
                CancellationToken::new(),
            )
            .await
            .expect("active streaming must reset idle-hang watchdog");
        assert_eq!(stop, StopReason::EndTurn);
        assert!(matches!(
            &history.last().unwrap().content[0],
            ContentBlock::Text { text } if text == "c1-c2-c3-c4-"
        ));

        runtime.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn idle_hang_watchdog_does_not_fire_while_tool_call_in_flight() {
        let dir = temp_dir("ti-agy-watchdog-tool");
        let script_body = r#"#!/bin/sh
id_of() { printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":1}}" ;;
    *'"method":"session/new"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessionId\":\"agy-tool-1\"}}" ;;
    *'"method":"session/set_'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/prompt"'*)
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-tool-1","update":{"sessionUpdate":"tool_call","toolCallId":"build-1","name":"run_command","title":"cargo build","status":"pending","rawInput":{"CommandLine":"cargo build"}}}}'
      sleep 1.6
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-tool-1","update":{"sessionUpdate":"tool_call_update","toolCallId":"build-1","status":"completed","rawOutput":{"output":"built ok","exit_code":0}}}}'
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-tool-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"build complete"}}}}'
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"stopReason\":\"end_turn\"}}" ;;
  esac
done
"#;
        let script = write_script(&dir, script_body);
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);
        // Tool takes 1.6s with zero intermediate notifications (> 750ms idle-hang timeout).
        runtime.set_idle_hang_timeout(Duration::from_millis(750));

        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("run long build")],
                CancellationToken::new(),
            )
            .await
            .expect("in-flight tool call must suppress idle-hang watchdog");
        assert_eq!(stop, StopReason::EndTurn);
        assert!(matches!(
            &history.last().unwrap().content[0],
            ContentBlock::Text { text } if text == "build complete"
        ));

        runtime.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn idle_hang_watchdog_does_not_fire_while_waiting_for_ask_user() {
        let dir = temp_dir("ti-agy-watchdog-ask-user");
        let release_file = dir.join("release.flag");
        let script_body = format!(
            r#"#!/bin/sh
RELEASE="{}"
id_of() {{ printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }}
while IFS= read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"method":"initialize"'*) echo "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"protocolVersion\":1}}}}" ;;
    *'"method":"session/new"'*) echo "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"sessionId\":\"agy-ask-1\"}}}}" ;;
    *'"method":"session/set_'*) echo "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{}}}}" ;;
    *'"method":"session/prompt"'*)
      echo '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"agy-ask-1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"asking"}}}}}}}}'
      while [ ! -f "$RELEASE" ]; do sleep 0.05; done
      echo '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"agy-ask-1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":" answered"}}}}}}}}'
      echo "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"stopReason\":\"end_turn\"}}}}" ;;
  esac
done
"#,
            release_file.display()
        );
        let script = write_script(&dir, &script_body);
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);
        runtime.set_idle_hang_timeout(Duration::from_millis(750));

        // Register a pending ask_user question on the session's QuestionBroker.
        let qb = runtime.question_broker().unwrap();
        let events_tx = runtime.event_sender();
        let q_cancel = CancellationToken::new();
        let q_sid = session_id.clone();
        let q_id = new_id();
        let q_id_for_answer = q_id.clone();
        let q_handle = tokio::spawn({
            let qb = qb.clone();
            async move {
                qb.ask(
                    horsie_core::QuestionRequest {
                        id: q_id,
                        session_id: q_sid,
                        tool_call_id: "tc-ask-1".into(),
                        prompt: "Proceed?".into(),
                        options: Vec::new(),
                        allow_multiple: false,
                        allow_freeform: true,
                    },
                    &events_tx,
                    q_cancel,
                )
                .await
            }
        });

        // Wait until question is registered as pending.
        tokio::time::timeout(Duration::from_secs(2), async {
            while qb.pending_for_session(&session_id).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("question should become pending");

        // Release after 1.6s (> 2x idle_hang_timeout) so the watchdog would have fired if not suppressed.
        let release_clone = release_file.clone();
        let qb_clone = qb.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1600)).await;
            let _ = qb_clone.submit_answer(horsie_core::QuestionAnswer {
                question_id: q_id_for_answer,
                selected_options: Vec::new(),
                freeform_text: Some("yes".into()),
                declined: false,
            });
            std::fs::write(&release_clone, "go").unwrap();
        });

        let mut history = Vec::new();
        let stop = runtime
            .run_turn_with_messages(
                &run_config(&session_id, &dir, PermissionMode::FullAuto),
                &mut history,
                vec![Message::user_text("need user input")],
                CancellationToken::new(),
            )
            .await
            .expect("waiting on ask_user must suppress idle-hang watchdog");
        assert_eq!(stop, StopReason::EndTurn);
        let _ = q_handle.await;

        runtime.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn force_reset_worker_kills_wedged_active_worker_bypassing_cancel_grace() {
        let dir = temp_dir("ti-agy-force-reset");
        let script_body = r#"#!/bin/sh
DIR="$(dirname "$0")"
echo "$$" > "$DIR/worker.pid"
id_of() { printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":1}}" ;;
    *'"method":"session/new"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessionId\":\"agy-wedge-1\"}}" ;;
    *'"method":"session/set_'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/prompt"'*)
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-wedge-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"wedged"}}}}'
      ;;
    *'"method":"session/cancel"'*)
      # Intentionally ignore session/cancel to simulate a wedged worker.
      ;;
  esac
done
"#;
        let script = write_script(&dir, script_body);
        let (_store, runtime, _space_id, session_id) = setup(&dir.join("data"), &script);
        // Long cancel_grace so we prove force_reset_worker bypasses it.
        runtime.set_cancel_grace(Duration::from_secs(30));

        let mut events = runtime.event_sender().subscribe();
        let rt_for_turn = runtime.clone();
        let sid_for_turn = session_id.clone();
        let dir_for_turn = dir.clone();
        let turn_handle = tokio::spawn(async move {
            let mut history = Vec::new();
            rt_for_turn
                .run_turn_with_messages(
                    &run_config(&sid_for_turn, &dir_for_turn, PermissionMode::FullAuto),
                    &mut history,
                    vec![Message::user_text("wedge")],
                    CancellationToken::new(),
                )
                .await
        });

        // Wait until worker emits "wedged" chunk so we know it is inside run_prompt.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match events.recv().await {
                    Ok(AgentEvent::TextDelta { delta, .. }) if delta == "wedged" => break,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => panic!("events closed"),
                }
            }
        })
        .await
        .expect("expected 'wedged' delta");

        let expected_pid: u32 = std::fs::read_to_string(dir.join("worker.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(pid_is_alive(expected_pid));

        let killed_pid = runtime.force_reset_worker(&session_id).await;
        assert_eq!(killed_pid, Some(expected_pid));

        let stop = tokio::time::timeout(Duration::from_secs(2), turn_handle)
            .await
            .expect("force_reset_worker must bypass 30s cancel_grace")
            .unwrap()
            .unwrap();
        assert_eq!(stop, StopReason::Interrupted);
        assert!(
            !pid_is_alive(expected_pid),
            "wedged worker PID {expected_pid} must be dead after force_reset_worker"
        );

        runtime.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
