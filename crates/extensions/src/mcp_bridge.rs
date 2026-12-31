use crate::mcp::MCP_PROTOCOL_VERSION;
use async_trait::async_trait;
use horsie_core::{
    Agent, AgentError, AgentRunConfig, ContentBlock, ExtensionHost, Message, ModelRequest,
    PolicyDenials, Result, Tool, ToolCall, ToolContext, new_id,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

/// Core coding tools that external CLI runtimes (like Claude Code) already provide natively
/// and therefore must NOT be duplicated over the Local Ti Agent MCP Tool Bridge.
pub const CORE_NATIVE_TOOLS: &[&str] = &[
    "read",
    "write",
    "edit",
    "bash",
    "bash_output",
    "bash_stop",
    "subagent",
];

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Session-scoped context resolved through `ExtensionHost`'s `before_model_request` hook pipeline.
pub struct PreparedBridgeContext {
    pub system_prompt: Option<String>,
    pub bridge_tools: Vec<Arc<dyn Tool>>,
}

/// Runs all registered `ExtensionHost` `before_model_request` hooks for `session_id` to obtain:
/// 1. The strictly space/bot-scoped system prompt (memory index, custom plugins, bot rules, etc.).
/// 2. The strictly space/bot-scoped Ti Agent workspace/bot tools (`space_issues`, `space_sessions`,
///    `bot_inbox`, `schedule`, `ti_*`, embedder tools, etc.) excluding core coding tools
///    that external CLIs already provide natively.
pub async fn prepare_bridge_context(
    extensions: &ExtensionHost,
    session_id: &str,
    base_system_prompt: Option<String>,
    allowed_tools: Option<&[String]>,
) -> Result<PreparedBridgeContext> {
    let mut req = ModelRequest {
        model: String::new(),
        system_prompt: base_system_prompt,
        messages: Vec::new(),
        tools: extensions.tools.definitions(),
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        provider_options: BTreeMap::new(),
    };

    for hook in extensions.hooks() {
        let _ = hook.before_model_request(session_id, &mut req).await?;
    }

    let core_set: HashSet<&str> = CORE_NATIVE_TOOLS.iter().copied().collect();
    let allow_set: Option<HashSet<String>> = allowed_tools.map(|list| {
        list.iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    });

    let mut bridge_tools = Vec::new();
    let mut seen = HashSet::new();
    for def in req.tools {
        if core_set.contains(def.name.as_str()) {
            continue;
        }
        if let Some(ref allowed) = allow_set
            && !allowed.contains(&def.name.to_ascii_lowercase())
        {
            continue;
        }
        if !seen.insert(def.name.clone()) {
            continue;
        }
        if let Ok(tool) = extensions.tools.get(&def.name) {
            bridge_tools.push(tool);
        }
    }

    Ok(PreparedBridgeContext {
        system_prompt: req.system_prompt,
        bridge_tools,
    })
}

/// Lightweight per-turn/per-session loopback HTTP MCP JSON-RPC 2.0 server (`127.0.0.1:0`)
/// with a random ephemeral bearer token and automatic cleanup on drop.
///
/// Optionally also serves a `POST /hook/pre-tool-use` endpoint authenticated with a separate
/// ephemeral `gate_token` for Claude Code `PreToolUse` security hooks.
pub struct LocalMcpBridge {
    addr: SocketAddr,
    bearer_token: String,
    gate_token: String,
    config_path: Option<PathBuf>,
    tool_names: Vec<String>,
    shutdown: CancellationToken,
    server_task: Option<tokio::task::JoinHandle<()>>,
    turn: Arc<TurnCell>,
    tools_listed: tokio::sync::watch::Receiver<bool>,
}

/// Asynchronous evaluator invoked by `POST /hook/pre-tool-use` on [`LocalMcpBridge`].
///
/// Returning `Ok(())` allows the tool call; returning `Err(reason)` blocks it with HTTP 403.
#[async_trait]
pub trait PreToolUseGate: Send + Sync {
    async fn evaluate(
        &self,
        payload: &Value,
        turn_config: &AgentRunConfig,
        cancel: CancellationToken,
    ) -> std::result::Result<(), String>;
}

struct BridgeState {
    bearer_token: String,
    gate_token: String,
    mcp_session_id: String,
    tools: BTreeMap<String, Arc<dyn Tool>>,
    tool_ctx: ToolContext,
    /// `None`: no Ti gate at all (tests only); every runtime passes a policy.
    policy: Option<BridgePolicy>,
    gate: Option<Arc<dyn PreToolUseGate>>,
    turn: Arc<TurnCell>,
    /// Set once a client received a `tools/list` response, i.e. it knows the bridged tools.
    tools_listed: tokio::sync::watch::Sender<bool>,
}

/// Ti's per-call permission decision for bridged calls.
///
/// [`BridgePolicy::new`] (Claude Code, Pi, Agy) runs the native agent's full policy, including
/// all `SessionIdentity`-bound `before_tool_call` hooks (`SpaceBotGateHook`,
/// `TiAdminToolGateHook`, `ServerControlGateHook`). The external CLI is told to allow Ti's
/// bridged tools (`mcp__ti__*`), so this is the single gate: read-only tools run cleanly in
/// Ask/Plan mode, mutating tools prompt via Ti's `ApprovalBroker` in Ask mode, and always-ask
/// destructive `ti_*` actions confirm every time and are blocked when unattended.
///
/// The config and history given here only seed the bridge's first [`BridgeTurn`]; a CLI that
/// outlives its turn (parked with background tasks, or a kept-alive ACP worker) is moved to
/// later turns with [`LocalMcpBridge::set_turn_with_history`].
pub struct BridgePolicy {
    agent: Arc<Agent>,
    initial_config: AgentRunConfig,
    initial_history: Vec<Message>,
}

/// Everything about the turn the bridged calls currently belong to, in one place so it can
/// never be half-updated: permission config (`unattended`, mode), cancel token, policy denial
/// counters, and the conversation history the classifier sees.
struct BridgeTurn {
    /// `None` only for policy-less test bridges.
    config: Option<AgentRunConfig>,
    cancel: CancellationToken,
    /// Per-turn policy denial counters (interior-mutable, never locked across `.await`).
    denials: Arc<PolicyDenials>,
    history: Arc<[Message]>,
}

/// The bridge's current [`BridgeTurn`] plus a change signal, so a call that started under one
/// turn is cancelled by whichever turn is current when the user interrupts.
struct TurnCell {
    turn: std::sync::RwLock<BridgeTurn>,
    changed: tokio::sync::watch::Sender<u64>,
}

impl TurnCell {
    fn new(turn: BridgeTurn) -> Self {
        Self {
            turn: std::sync::RwLock::new(turn),
            changed: tokio::sync::watch::Sender::new(0),
        }
    }

    /// Snapshots the turn and releases the lock immediately: the lock is NEVER held across
    /// `.await`, so a confirmation-gated call can't starve other calls or `set_turn`.
    fn snapshot(&self) -> TurnSnapshot {
        let turn = self.turn.read().unwrap_or_else(|e| e.into_inner());
        TurnSnapshot {
            config: turn.config.clone(),
            cancel: turn.cancel.clone(),
            denials: turn.denials.clone(),
            history: turn.history.clone(),
        }
    }

    fn replace(&self, update: impl FnOnce(&mut BridgeTurn)) {
        {
            let mut turn = self.turn.write().unwrap_or_else(|e| e.into_inner());
            update(&mut turn);
        }
        self.changed.send_modify(|g| *g = g.wrapping_add(1));
    }

    /// A token cancelled as soon as the bridge's *current* turn is cancelled, following
    /// [`LocalMcpBridge::set_turn`] switches, or when `shutdown` fires. The follower task ends
    /// with the returned guard.
    fn follow_cancel(self: &Arc<Self>, shutdown: &CancellationToken) -> FollowedCancel {
        let token = shutdown.child_token();
        let cell = self.clone();
        let target = token.clone();
        let mut changed = self.changed.subscribe();
        let task = tokio::spawn(async move {
            loop {
                changed.borrow_and_update();
                let current = cell.snapshot().cancel;
                // A turn switch is handled before the old token's cancellation: when both are
                // pending (the switch and then the end of the old turn), the call belongs to
                // the new turn and must not be cancelled by the old one.
                tokio::select! {
                    biased;
                    _ = target.cancelled() => return,
                    res = changed.changed() => {
                        if res.is_err() {
                            return;
                        }
                    }
                    _ = current.cancelled() => {
                        if changed.has_changed().unwrap_or(false) {
                            continue;
                        }
                        target.cancel();
                        return;
                    }
                }
            }
        });
        FollowedCancel { token, task }
    }
}

struct TurnSnapshot {
    config: Option<AgentRunConfig>,
    cancel: CancellationToken,
    denials: Arc<PolicyDenials>,
    history: Arc<[Message]>,
}

/// Per-request cancel token that follows the bridge's current turn (see
/// [`TurnCell::follow_cancel`]); stops its follower task on drop.
struct FollowedCancel {
    token: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FollowedCancel {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl BridgePolicy {
    pub fn new(agent: Arc<Agent>, config: AgentRunConfig, history: Vec<Message>) -> Self {
        Self {
            agent,
            initial_config: config,
            initial_history: history,
        }
    }

    async fn authorize(
        &self,
        call: &mut ToolCall,
        tool: &dyn Tool,
        turn: &TurnSnapshot,
        cancel: CancellationToken,
    ) -> Option<String> {
        let config = turn.config.as_ref().unwrap_or(&self.initial_config);
        let verdict = self
            .agent
            .authorize_external_tool_call(config, &turn.history, call, tool, &turn.denials, cancel)
            .await;
        match verdict {
            Ok(verdict) => verdict,
            Err(AgentError::Interrupted) => Some("Tool call cancelled.".to_string()),
            Err(err) => Some(err.to_string()),
        }
    }
}

impl LocalMcpBridge {
    /// Starts a loopback MCP server exposing ONLY `tools` with `tool_ctx`, and writes a
    /// private temporary `--mcp-config` JSON file pointing to `http://127.0.0.1:<port>/mcp`.
    pub async fn start(
        tools: Vec<Arc<dyn Tool>>,
        tool_ctx: ToolContext,
        policy: Option<BridgePolicy>,
    ) -> Result<Self> {
        Self::start_with_gate(tools, tool_ctx, policy, None).await
    }

    /// Starts a loopback MCP server with an optional `PreToolUse` gate endpoint at
    /// `POST /hook/pre-tool-use`.
    ///
    /// The first turn's cancel token is `tool_ctx.cancel`. The server itself lives exactly as
    /// long as the bridge (until [`Self::shutdown`] or drop), never tied to that first turn: a
    /// kept-alive CLI keeps using it in later turns.
    pub async fn start_with_gate(
        tools: Vec<Arc<dyn Tool>>,
        tool_ctx: ToolContext,
        policy: Option<BridgePolicy>,
        gate: Option<Arc<dyn PreToolUseGate>>,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| AgentError::Provider(format!("failed to bind local MCP bridge: {e}")))?;
        let addr = listener
            .local_addr()
            .map_err(|e| AgentError::Provider(format!("failed to read MCP bridge addr: {e}")))?;

        let bearer_token = format!("{}-{}", new_id(), new_id());
        let gate_token = format!("{}-{}", new_id(), new_id());
        let mcp_session_id = new_id();

        let mut tool_map = BTreeMap::new();
        for tool in tools {
            let name = tool.definition().name;
            tool_map.insert(name, tool);
        }
        let tool_names: Vec<String> = tool_map.keys().cloned().collect();

        let url = format!("http://127.0.0.1:{}/mcp", addr.port());
        let config_path = if !tool_names.is_empty() || gate.is_none() {
            Some(write_temp_mcp_config(&url, &bearer_token)?)
        } else {
            None
        };

        let shutdown = CancellationToken::new();
        let turn = Arc::new(TurnCell::new(BridgeTurn {
            config: policy.as_ref().map(|p| p.initial_config.clone()),
            cancel: tool_ctx.cancel.clone(),
            denials: Arc::new(PolicyDenials::default()),
            history: policy
                .as_ref()
                .map(|p| Arc::from(p.initial_history.as_slice()))
                .unwrap_or_else(|| Arc::from(Vec::new())),
        }));
        let (tools_listed_tx, tools_listed) = tokio::sync::watch::channel(false);
        let state = Arc::new(BridgeState {
            bearer_token: bearer_token.clone(),
            gate_token: gate_token.clone(),
            mcp_session_id,
            tools: tool_map,
            tool_ctx,
            policy,
            gate,
            turn: turn.clone(),
            tools_listed: tools_listed_tx,
        });

        let accept_shutdown = shutdown.clone();
        let server_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = accept_shutdown.cancelled() => break,
                    accept_res = listener.accept() => {
                        match accept_res {
                            Ok((stream, _peer)) => {
                                let state = state.clone();
                                let conn_shutdown = accept_shutdown.clone();
                                tokio::spawn(async move {
                                    tokio::select! {
                                        _ = conn_shutdown.cancelled() => {}
                                        _ = handle_connection(stream, state, conn_shutdown.clone()) => {}
                                    }
                                });
                            }
                            Err(err) => {
                                tracing::debug!(error = %err, "local MCP bridge accept error");
                                break;
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            addr,
            bearer_token,
            gate_token,
            config_path,
            tool_names,
            shutdown,
            server_task: Some(server_task),
            turn,
            tools_listed,
        })
    }

    /// Resolves once an MCP client has received this bridge's `tools/list` response, i.e. the
    /// CLI has (or is about to have) the bridged `mcp__ti__*` tools registered. Never resolves
    /// if no client lists the tools (callers bound it with a timeout) or the bridge shut down.
    pub async fn wait_for_tools_listed(&self) {
        let mut rx = self.tools_listed.clone();
        if rx.wait_for(|listed| *listed).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Whether an MCP client has received this bridge's `tools/list` response.
    pub fn tools_listed(&self) -> bool {
        *self.tools_listed.borrow()
    }

    /// Moves the bridge to a new turn (see [`BridgePolicy`]) keeping its history: a kept-alive
    /// CLI serving a later turn is judged with that turn's settings, not the ones it was
    /// started with, and its in-flight calls are cancelled when that turn is.
    pub fn set_turn(&self, config: &AgentRunConfig, cancel: &CancellationToken) {
        self.turn.replace(|turn| {
            turn.config = Some(config.clone());
            turn.cancel = cancel.clone();
            turn.denials = Arc::new(PolicyDenials::default());
        });
    }

    /// Like [`Self::set_turn`], and also refreshes the conversation history the policy
    /// classifier sees, so a reused CLI isn't judged against the history it was spawned with.
    pub fn set_turn_with_history(
        &self,
        config: &AgentRunConfig,
        cancel: &CancellationToken,
        history: &[Message],
    ) {
        self.turn.replace(|turn| {
            turn.config = Some(config.clone());
            turn.cancel = cancel.clone();
            turn.denials = Arc::new(PolicyDenials::default());
            turn.history = Arc::from(history);
        });
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.addr.port())
    }

    pub fn bearer_token(&self) -> &str {
        &self.bearer_token
    }

    pub fn gate_url(&self) -> String {
        format!("http://127.0.0.1:{}/hook/pre-tool-use", self.addr.port())
    }

    pub fn gate_token(&self) -> &str {
        &self.gate_token
    }

    pub fn config_path(&self) -> &Path {
        self.config_path
            .as_deref()
            .expect("MCP config path requested when no MCP tools were configured")
    }

    pub fn config_path_opt(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    pub fn tool_names(&self) -> &[String] {
        &self.tool_names
    }

    /// Explicitly shuts down the loopback server and removes the temporary config file.
    pub async fn shutdown(mut self) {
        self.shutdown.cancel();
        if let Some(handle) = self.server_task.take() {
            let _ = handle.await;
        }
        if let Some(ref path) = self.config_path {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for LocalMcpBridge {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(handle) = self.server_task.take() {
            handle.abort();
        }
        if let Some(ref path) = self.config_path {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Default per-server MCP bridge timeout (10 minutes, in ms) so confirmation-gated
/// Horsie MCP calls do not abort after Claude Code's 300s idle timeout.
const DEFAULT_MCP_BRIDGE_TIMEOUT_MS: u64 = 600_000;

fn write_temp_mcp_config(url: &str, bearer_token: &str) -> Result<PathBuf> {
    let path = std::env::temp_dir().join(format!("horsie-mcp-bridge-{}.json", new_id()));
    let config = json!({
        "mcpServers": {
            "horsie": {
                "type": "http",
                "url": url,
                "timeout": DEFAULT_MCP_BRIDGE_TIMEOUT_MS,
                "headers": {
                    "Authorization": format!("Bearer {bearer_token}")
                }
            }
        }
    });
    let serialized = serde_json::to_string_pretty(&config)
        .map_err(|e| AgentError::Provider(format!("failed to serialize MCP bridge config: {e}")))?;
    write_private_file(&path, serialized.as_bytes())
        .map_err(|e| AgentError::Provider(format!("failed to write MCP bridge config: {e}")))?;
    Ok(path)
}

/// Creates `path` (which must not exist yet) readable by the owner only, and writes `contents`.
///
/// The file holds a bearer token, so it is created with mode `0o600` in the same `open(2)`
/// call, never world-readable even for an instant (a separate `chmod` after writing left a
/// window in which any local user could read it from the shared temp dir), and `create_new`
/// refuses to follow a symlink or reuse a file planted at that path.
pub(crate) fn write_private_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

async fn handle_connection(stream: TcpStream, state: Arc<BridgeState>, shutdown: CancellationToken) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let Some((method, path, headers, body)) = read_http_request(&mut reader).await else {
        return;
    };

    let route = path.split('?').next().unwrap_or(&path);
    if route == "/hook/pre-tool-use" {
        handle_pre_tool_use_hook(
            &method,
            &headers,
            &body,
            &state,
            &shutdown,
            &mut reader,
            &mut write_half,
        )
        .await;
        return;
    }
    if route != "/mcp" {
        let _ = write_http_response(
            &mut write_half,
            "404 Not Found",
            "application/json",
            &[],
            br#"{"error":"not found"}"#,
        )
        .await;
        return;
    }

    // Enforce strict per-session bearer token authentication.
    let expected_auth = format!("Bearer {}", state.bearer_token);
    let provided_auth = headers.get("authorization").map(String::as_str);
    if provided_auth != Some(expected_auth.as_str()) {
        let _ = write_http_response(
            &mut write_half,
            "401 Unauthorized",
            "application/json",
            &[("WWW-Authenticate", "Bearer")],
            br#"{"error":"unauthorized"}"#,
        )
        .await;
        return;
    }

    let extra_headers = [("Mcp-Session-Id", state.mcp_session_id.as_str())];

    match method.as_str() {
        "OPTIONS" => {
            let _ = write_http_response(&mut write_half, "204 No Content", "text/plain", &[], b"")
                .await;
        }
        "GET" => {
            let _ = write_http_response(
                &mut write_half,
                "405 Method Not Allowed",
                "application/json",
                &[("Allow", "POST, DELETE, OPTIONS")],
                br#"{"error":"SSE stream not offered; use POST /mcp"}"#,
            )
            .await;
        }
        "DELETE" => {
            let _ = write_http_response(
                &mut write_half,
                "200 OK",
                "application/json",
                &extra_headers,
                br#"{"ok":true}"#,
            )
            .await;
        }
        "POST" => {
            let req_val: Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(err) => {
                    let payload = json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": {
                            "code": -32700,
                            "message": format!("Parse error: {err}")
                        }
                    });
                    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
                    let _ = write_http_response(
                        &mut write_half,
                        "400 Bad Request",
                        "application/json",
                        &extra_headers,
                        &bytes,
                    )
                    .await;
                    return;
                }
            };

            // Follows the bridge's current turn for the whole call, so interrupting the turn
            // that is current *now* cancels a call that started under an earlier one.
            let followed = state.turn.follow_cancel(&shutdown);
            let req_cancel = followed.token.clone();
            let dispatch_fut = dispatch_jsonrpc(&req_val, &state, req_cancel.clone());
            tokio::pin!(dispatch_fut);
            let response = tokio::select! {
                resp = &mut dispatch_fut => resp,
                _ = wait_for_peer_disconnect(&mut reader) => {
                    // Client timed out or closed its TCP connection: cancel immediately so any
                    // pending approval/question or tool wait releases without leaking state.
                    req_cancel.cancel();
                    return;
                }
            };

            match response {
                Some(resp) => {
                    let bytes = serde_json::to_vec(&resp).unwrap_or_default();
                    let written = write_http_response(
                        &mut write_half,
                        "200 OK",
                        "application/json",
                        &extra_headers,
                        &bytes,
                    )
                    .await;
                    if written.is_ok()
                        && req_val.get("method").and_then(Value::as_str) == Some("tools/list")
                        && resp.get("result").is_some()
                    {
                        state.tools_listed.send_replace(true);
                    }
                }
                None => {
                    let _ = write_http_response(
                        &mut write_half,
                        "202 Accepted",
                        "application/json",
                        &extra_headers,
                        b"",
                    )
                    .await;
                }
            }
        }
        _ => {
            let _ = write_http_response(
                &mut write_half,
                "405 Method Not Allowed",
                "application/json",
                &[("Allow", "POST, DELETE, OPTIONS")],
                br#"{"error":"method not allowed"}"#,
            )
            .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_pre_tool_use_hook<R: AsyncReadExt + Unpin, W: AsyncWriteExt + Unpin>(
    method: &str,
    headers: &BTreeMap<String, String>,
    body: &[u8],
    state: &Arc<BridgeState>,
    shutdown: &CancellationToken,
    reader: &mut R,
    write_half: &mut W,
) {
    let Some(ref gate) = state.gate else {
        let _ = write_http_response(
            write_half,
            "404 Not Found",
            "text/plain; charset=utf-8",
            &[],
            b"PreToolUse gate is not enabled on this bridge.",
        )
        .await;
        return;
    };

    if method != "POST" {
        let _ = write_http_response(
            write_half,
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            &[("Allow", "POST")],
            b"Method not allowed; use POST /hook/pre-tool-use.",
        )
        .await;
        return;
    }

    let expected_auth = format!("Bearer {}", state.gate_token);
    let provided_auth = headers.get("authorization").map(String::as_str);
    if provided_auth != Some(expected_auth.as_str()) {
        let _ = write_http_response(
            write_half,
            "401 Unauthorized",
            "text/plain; charset=utf-8",
            &[("WWW-Authenticate", "Bearer")],
            b"Unauthorized PreToolUse gate request.",
        )
        .await;
        return;
    }

    let payload: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(err) => {
            let msg = format!("Invalid PreToolUse hook payload ({err}); blocking tool call.");
            let _ = write_http_response(
                write_half,
                "403 Forbidden",
                "text/plain; charset=utf-8",
                &[],
                msg.as_bytes(),
            )
            .await;
            return;
        }
    };

    let Some(turn_config) = state.turn.snapshot().config else {
        let _ = write_http_response(
            write_half,
            "403 Forbidden",
            "text/plain; charset=utf-8",
            &[],
            b"PreToolUse gate missing turn policy; blocking tool call.",
        )
        .await;
        return;
    };

    let followed = state.turn.follow_cancel(shutdown);
    let req_cancel = followed.token.clone();
    let eval_fut = gate.evaluate(&payload, &turn_config, req_cancel.clone());
    tokio::pin!(eval_fut);
    let eval_result = tokio::select! {
        res = &mut eval_fut => res,
        _ = wait_for_peer_disconnect(reader) => {
            req_cancel.cancel();
            return;
        }
    };
    match eval_result {
        Ok(()) => {
            let _ = write_http_response(
                write_half,
                "200 OK",
                "application/json",
                &[],
                br#"{"ok":true}"#,
            )
            .await;
        }
        Err(reason) => {
            let _ = write_http_response(
                write_half,
                "403 Forbidden",
                "text/plain; charset=utf-8",
                &[],
                reason.as_bytes(),
            )
            .await;
        }
    }
}

async fn dispatch_jsonrpc(
    req: &Value,
    state: &BridgeState,
    req_cancel: CancellationToken,
) -> Option<Value> {
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let id = req.get("id").cloned();

    // JSON-RPC notifications (no id, or notifications/*) receive 202 Accepted with no body.
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap_or(Value::Null);

    match method {
        "initialize" => {
            let protocol_version = req
                .get("params")
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(MCP_PROTOCOL_VERSION);
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": protocol_version,
                    "capabilities": {
                        "tools": {
                            "listChanged": false
                        }
                    },
                    "serverInfo": {
                        "name": "ti-mcp-bridge",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }))
        }
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        })),
        "tools/list" => {
            let tools: Vec<Value> = state
                .tools
                .values()
                .map(|tool| {
                    let def = tool.definition();
                    json!({
                        "name": def.name,
                        "description": def.description,
                        "inputSchema": def.input_schema
                    })
                })
                .collect();
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": tools
                }
            }))
        }
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
            let tool_name = match params.get("name").and_then(Value::as_str) {
                Some(n) if !n.trim().is_empty() => n,
                _ => {
                    return Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32602,
                            "message": "Missing required parameter 'name'"
                        }
                    }));
                }
            };
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));

            let Some(tool) = state.tools.get(tool_name) else {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32602,
                        "message": format!("Tool '{tool_name}' is not available in this session")
                    }
                }));
            };

            let mut call = ToolCall {
                id: format!("mcp-{}", new_id()),
                name: tool_name.to_string(),
                arguments,
                provider_meta: BTreeMap::new(),
            };

            let refusal = match state.policy {
                Some(ref policy) => {
                    let turn = state.turn.snapshot();
                    policy
                        .authorize(&mut call, tool.as_ref(), &turn, req_cancel.clone())
                        .await
                }
                None => None,
            };
            if let Some(msg) = refusal {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": msg }],
                        "isError": true
                    }
                }));
            }

            let mut call_ctx = state.tool_ctx.clone();
            call_ctx.cancel = req_cancel;
            match tool.execute(&call, &call_ctx).await {
                Ok(res) => {
                    let mut content = Vec::new();
                    for block in res.content {
                        match block {
                            ContentBlock::Text { text } => {
                                content.push(json!({
                                    "type": "text",
                                    "text": text
                                }));
                            }
                            ContentBlock::Image(img) => {
                                content.push(json!({
                                    "type": "image",
                                    "data": img.data_base64,
                                    "mimeType": img.media_type
                                }));
                            }
                            _ => {}
                        }
                    }
                    if content.is_empty() {
                        content.push(json!({ "type": "text", "text": "" }));
                    }
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": content,
                            "isError": res.is_error
                        }
                    }))
                }
                Err(err) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{
                            "type": "text",
                            "text": format!("Tool execution error: {err}")
                        }],
                        "isError": true
                    }
                })),
            }
        }
        other => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {other}")
            }
        })),
    }
}

async fn read_http_request<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> Option<(String, String, BTreeMap<String, String>, Vec<u8>)> {
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line).await.ok()?;
    if n == 0 {
        return None;
    }
    let mut parts = request_line.trim_end_matches(['\r', '\n']).split_whitespace();
    let method = parts.next()?.to_ascii_uppercase();
    let path = parts.next()?.to_string();

    let mut headers = BTreeMap::new();
    let mut header_bytes = request_line.len();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).await.ok()?;
        if read == 0 {
            break;
        }
        header_bytes += read;
        if header_bytes > MAX_HEADER_BYTES {
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

    let body = if is_chunked {
        read_chunked_body(reader).await?
    } else if let Some(len_str) = headers.get("content-length") {
        let len: usize = len_str.parse().ok()?;
        if len > MAX_BODY_BYTES {
            return None;
        }
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).await.ok()?;
        buf
    } else {
        Vec::new()
    };

    Some((method, path, headers, body))
}

async fn read_chunked_body<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        if reader.read_line(&mut size_line).await.ok()? == 0 {
            return None;
        }
        let size_hex = size_line
            .trim()
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_len = usize::from_str_radix(size_hex, 16).ok()?;
        if chunk_len == 0 {
            // Drain trailing CRLF / trailer headers.
            loop {
                let mut trailer = String::new();
                if reader.read_line(&mut trailer).await.ok()? == 0
                    || trailer.trim_end_matches(['\r', '\n']).is_empty()
                {
                    break;
                }
            }
            break;
        }
        if out.len().saturating_add(chunk_len) > MAX_BODY_BYTES {
            return None;
        }
        let mut chunk = vec![0u8; chunk_len];
        reader.read_exact(&mut chunk).await.ok()?;
        out.extend_from_slice(&chunk);
        // Consume trailing CRLF after chunk data.
        let mut crlf = String::new();
        let _ = reader.read_line(&mut crlf).await.ok()?;
    }
    Some(out)
}

/// Resolves as soon as the HTTP peer closes or resets the TCP connection.
async fn wait_for_peer_disconnect<R: AsyncReadExt + Unpin>(reader: &mut R) {
    let mut buf = [0u8; 64];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

async fn write_http_response<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        header.push_str(&format!("{k}: {v}\r\n"));
    }
    header.push_str("\r\n");
    writer.write_all(header.as_bytes()).await?;
    if !body.is_empty() {
        writer.write_all(body).await?;
    }
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use horsie_core::{
        AgentEvent, ApprovalDecision, ClassifierConfig, Extension, ExtensionContext, Hook,
        HookAction, PermissionMode, ProviderRegistry, QuestionBroker, RuleOutcome, ToolDefinition,
        ToolRegistry, ToolResult, ToolRisk,
    };
    use tokio::sync::broadcast;

    struct EchoTool {
        name: String,
    }

    #[async_trait]
    impl Tool for EchoTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.name.clone(),
                description: format!("Test tool {}", self.name),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "msg": { "type": "string" }
                    },
                    "required": ["msg"]
                }),
            }
        }

        async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
            let msg = call
                .arguments
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(ToolResult::text(
                call.id.clone(),
                self.name.clone(),
                format!("session={} msg={}", ctx.session_id, msg),
            ))
        }
    }

    fn make_tool_ctx(session_id: &str) -> ToolContext {
        let (tx, _) = broadcast::channel(32);
        ToolContext {
            session_id: session_id.to_string(),
            working_dir: std::env::temp_dir(),
            cancel: CancellationToken::new(),
            question_broker: QuestionBroker::new(),
            events: tx,
            subagent_executor: None,
        }
    }

    fn make_run_config(session_id: &str, mode: PermissionMode, unattended: bool) -> AgentRunConfig {
        AgentRunConfig {
            session_id: session_id.to_string(),
            provider_id: "external".to_string(),
            model_id: "external".to_string(),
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
        }
    }

    fn make_policy(
        session_id: &str,
        mode: PermissionMode,
        unattended: bool,
    ) -> (Arc<Agent>, BridgePolicy) {
        let agent = Agent::new(ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new()));
        let policy = BridgePolicy::new(
            agent.clone(),
            make_run_config(session_id, mode, unattended),
            Vec::new(),
        );
        (agent, policy)
    }

    async fn call_tool(bridge: &LocalMcpBridge, name: &str, arguments: Value) -> Value {
        reqwest::Client::new()
            .post(bridge.url())
            .header("Authorization", format!("Bearer {}", bridge.bearer_token()))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments }
            }))
            .send()
            .await
            .expect("send tools/call")
            .json()
            .await
            .expect("tools/call json")
    }

    /// Counts executions; `rule` stands in for a tool-specific `permission_rule`.
    struct GatedTool {
        name: &'static str,
        risk: ToolRisk,
        rule: Option<fn() -> RuleOutcome>,
        /// Stands in for `confirmation_required` (always-ask, e.g. a destructive `ti_*` call).
        confirm: Option<&'static str>,
        runs: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for GatedTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.name.to_string(),
                description: "gated test tool".to_string(),
                input_schema: json!({ "type": "object" }),
            }
        }

        fn risk(&self) -> ToolRisk {
            self.risk
        }

        fn permission_rule(&self, _mode: PermissionMode, _call: &ToolCall) -> Option<RuleOutcome> {
            self.rule.map(|r| r())
        }

        fn confirmation_required(&self, _call: &ToolCall) -> Option<String> {
            self.confirm.map(str::to_string)
        }

        async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResult::text(call.id.clone(), self.name, "ran"))
        }
    }

    fn ask_tool(runs: &Arc<AtomicUsize>) -> Arc<dyn Tool> {
        Arc::new(GatedTool {
            name: "computer_control",
            risk: ToolRisk::HighRisk,
            rule: Some(|| RuleOutcome::AskUser("input actions need approval".to_string())),
            confirm: None,
            runs: runs.clone(),
        })
    }

    async fn next_approval(
        rx: &mut broadcast::Receiver<AgentEvent>,
    ) -> horsie_core::ApprovalRequest {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let AgentEvent::ApprovalRequested { request } = rx.recv().await.expect("events") {
                    break request;
                }
            }
        })
        .await
        .expect("timed out waiting for ApprovalRequested")
    }

    fn always_ask_tool(runs: &Arc<AtomicUsize>) -> Arc<dyn Tool> {
        Arc::new(GatedTool {
            name: "ti_spaces",
            risk: ToolRisk::Mutating,
            rule: None,
            confirm: Some("deleting a space needs the user's confirmation"),
            runs: runs.clone(),
        })
    }

    fn claude_code_policy(
        session_id: &str,
        mode: PermissionMode,
        unattended: bool,
    ) -> (Arc<Agent>, BridgePolicy) {
        let agent = Agent::new(ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new()));
        let policy = BridgePolicy::new(
            agent.clone(),
            make_run_config(session_id, mode, unattended),
            Vec::new(),
        );
        (agent, policy)
    }

    #[tokio::test]
    async fn claude_code_bridge_enforces_before_tool_call_hooks() {
        struct BlockAllHook;

        #[async_trait]
        impl horsie_core::Hook for BlockAllHook {
            fn id(&self) -> &str {
                "test.block_all"
            }

            async fn before_tool_call(
                &self,
                _session_id: &str,
                call: &mut ToolCall,
            ) -> horsie_core::Result<horsie_core::HookAction> {
                Ok(horsie_core::HookAction::Block(format!(
                    "blocked by hook: {}",
                    call.name
                )))
            }
        }

        let runs = Arc::new(AtomicUsize::new(0));
        let host = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        struct TestExt;
        impl horsie_core::Extension for TestExt {
            fn id(&self) -> &str {
                "test.block_ext"
            }
            fn name(&self) -> &str {
                "Test Block Ext"
            }
            fn register(
                &self,
                ctx: &mut horsie_core::ExtensionContext<'_>,
            ) -> horsie_core::Result<()> {
                ctx.register_hook(Arc::new(BlockAllHook));
                Ok(())
            }
        }
        host.register_extension(Arc::new(TestExt)).unwrap();
        let agent = Agent::new(host);
        let policy = BridgePolicy::new(
            agent.clone(),
            make_run_config("sess-cc-hook", PermissionMode::FullAuto, false),
            Vec::new(),
        );
        let bridge = LocalMcpBridge::start(
            vec![ask_tool(&runs)],
            make_tool_ctx("sess-cc-hook"),
            Some(policy),
        )
        .await
        .expect("bridge starts");
        let resp = call_tool(&bridge, "computer_control", json!({})).await;
        assert_eq!(resp["result"]["isError"], true);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            text.contains("blocked by hook: computer_control"),
            "unexpected bridge error: {text}"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        bridge.shutdown().await;

        // The narrower confirmation-only entry point must not bypass hooks either.
        let tool = ask_tool(&runs);
        let call = ToolCall {
            id: "c-confirm".into(),
            name: "computer_control".into(),
            arguments: json!({}),
            provider_meta: Default::default(),
        };
        let verdict = agent
            .confirm_external_tool_call(
                &make_run_config("sess-cc-hook", PermissionMode::FullAuto, false),
                &call,
                tool.as_ref(),
                &horsie_core::PolicyDenials::default(),
                CancellationToken::new(),
            )
            .await
            .expect("confirm_external_tool_call");
        assert!(
            verdict.as_deref().is_some_and(|m| m.contains("blocked by hook")),
            "hook must block confirm_external_tool_call, got {verdict:?}"
        );
    }

    /// Review blocker 1: a Claude Code session in Full Auto (`bypassPermissions`) must still
    /// confirm always-ask calls with the user through Ti, and each call is asked on its own:
    /// "Allow for this session" approves only that call.
    #[tokio::test]
    async fn claude_code_bridge_confirms_always_ask_calls_in_full_auto() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (agent, policy) = claude_code_policy("sess-cc-full", PermissionMode::FullAuto, false);
        let mut events = agent.subscribe();
        let bridge = Arc::new(
            LocalMcpBridge::start(vec![always_ask_tool(&runs)], make_tool_ctx("sess-cc-full"), Some(policy))
                .await
                .expect("bridge starts"),
        );

        for _ in 0..2 {
            let b = bridge.clone();
            let call = tokio::spawn(async move {
                call_tool(&b, "ti_spaces", json!({ "action": "delete", "space_id": "x" })).await
            });
            let request = next_approval(&mut events).await;
            assert_eq!(request.tool_name, "ti_spaces");
            assert!(agent.approval_broker.submit(&request.id, ApprovalDecision::AllowForSession));
            let resp = call.await.expect("join");
            assert_eq!(resp["result"]["isError"], false);
        }
        // Both calls were asked: the first "Allow for this session" did not cover the second.
        assert_eq!(runs.load(Ordering::SeqCst), 2);

        let b = bridge.clone();
        let call = tokio::spawn(async move {
            call_tool(&b, "ti_spaces", json!({ "action": "delete", "space_id": "y" })).await
        });
        let request = next_approval(&mut events).await;
        assert!(agent.approval_broker.submit(&request.id, ApprovalDecision::Deny(String::new())));
        let resp = call.await.expect("join");
        assert_eq!(resp["result"]["isError"], true);
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    /// Review blockers 1 and 2: an unattended Claude Code turn (inbox wake, schedule) in Full
    /// Auto is blocked on always-ask calls, even with a session allowance on record.
    #[tokio::test]
    async fn claude_code_bridge_blocks_unattended_always_ask_calls_despite_allowance() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (agent, policy) = claude_code_policy("sess-cc-wake", PermissionMode::FullAuto, true);
        let call = ToolCall {
            id: "c".into(),
            name: "ti_spaces".into(),
            arguments: json!({ "action": "delete", "space_id": "x" }),
            provider_meta: Default::default(),
        };
        agent.approval_broker.record_session_allowance("sess-cc-wake", &call);
        let bridge =
            LocalMcpBridge::start(vec![always_ask_tool(&runs)], make_tool_ctx("sess-cc-wake"), Some(policy))
                .await
                .expect("bridge starts");
        let resp = call_tool(&bridge, "ti_spaces", json!({ "action": "delete", "space_id": "x" })).await;
        assert_eq!(resp["result"]["isError"], true);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("Blocked in unattended/subagent mode"), "{text}");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        bridge.shutdown().await;
    }

    /// A Claude Code CLI kept alive past its turn serves later turns: each bridged call is
    /// judged with the current turn's settings (here an unattended wake), not the spawning one's.
    #[tokio::test]
    async fn claude_code_bridge_judges_calls_with_the_current_turn() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (_agent, policy) = claude_code_policy("sess-cc-parked", PermissionMode::FullAuto, false);
        let bridge =
            LocalMcpBridge::start(vec![always_ask_tool(&runs)], make_tool_ctx("sess-cc-parked"), Some(policy))
                .await
                .expect("bridge starts");
        bridge.set_turn(
            &make_run_config("sess-cc-parked", PermissionMode::FullAuto, true),
            &CancellationToken::new(),
        );
        let resp = call_tool(&bridge, "ti_spaces", json!({ "action": "delete", "space_id": "x" })).await;
        assert_eq!(resp["result"]["isError"], true);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("Blocked in unattended/subagent mode"), "{text}");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        bridge.shutdown().await;
    }

    /// The Pi bridge (full native policy) applies the same always-ask gate.
    #[tokio::test]
    async fn pi_bridge_blocks_unattended_always_ask_calls_despite_allowance() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (agent, policy) = make_policy("sess-pi-wake", PermissionMode::FullAuto, true);
        let call = ToolCall {
            id: "c".into(),
            name: "ti_spaces".into(),
            arguments: json!({ "action": "delete", "space_id": "x" }),
            provider_meta: Default::default(),
        };
        agent.approval_broker.record_session_allowance("sess-pi-wake", &call);
        let bridge =
            LocalMcpBridge::start(vec![always_ask_tool(&runs)], make_tool_ctx("sess-pi-wake"), Some(policy))
                .await
                .expect("bridge starts");
        let resp = call_tool(&bridge, "ti_spaces", json!({ "action": "delete", "space_id": "x" })).await;
        assert_eq!(resp["result"]["isError"], true);
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn bridged_ask_call_is_denied_when_unattended() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (_agent, policy) = make_policy("sess-unattended", PermissionMode::Ask, true);
        let bridge =
            LocalMcpBridge::start(vec![ask_tool(&runs)], make_tool_ctx("sess-unattended"), Some(policy))
                .await
                .expect("bridge starts");

        let resp = call_tool(&bridge, "computer_control", json!({ "action": "click" })).await;
        assert_eq!(resp["result"]["isError"], true);
        assert_eq!(
            resp["result"]["content"][0]["text"],
            "Blocked in unattended/subagent mode (requires user approval): input actions need approval"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn bridged_ask_call_waits_for_user_approval() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (agent, policy) = make_policy("sess-attended", PermissionMode::Ask, false);
        let mut events = agent.subscribe();
        let bridge = Arc::new(
            LocalMcpBridge::start(vec![ask_tool(&runs)], make_tool_ctx("sess-attended"), Some(policy))
                .await
                .expect("bridge starts"),
        );

        // Approve: the tool runs.
        let b = bridge.clone();
        let call = tokio::spawn(async move { call_tool(&b, "computer_control", json!({})).await });
        let request = next_approval(&mut events).await;
        assert_eq!(request.session_id, "sess-attended");
        assert_eq!(request.tool_name, "computer_control");
        assert_eq!(runs.load(Ordering::SeqCst), 0, "must not run before approval");
        assert!(agent.approval_broker.submit(&request.id, ApprovalDecision::AllowOnce));
        let resp = call.await.expect("join");
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(resp["result"]["content"][0]["text"], "ran");
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // Deny: the tool does not run and the user's reason comes back.
        let b = bridge.clone();
        let call = tokio::spawn(async move { call_tool(&b, "computer_control", json!({})).await });
        let request = next_approval(&mut events).await;
        assert!(
            agent
                .approval_broker
                .submit(&request.id, ApprovalDecision::Deny("not now".to_string()))
        );
        let resp = call.await.expect("join");
        assert_eq!(resp["result"]["isError"], true);
        assert_eq!(resp["result"]["content"][0]["text"], "Denied by user: not now");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn bridged_call_the_policy_allows_runs_without_approval() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (agent, policy) = make_policy("sess-allowed", PermissionMode::Ask, false);
        let mut events = agent.subscribe();
        let tool: Arc<dyn Tool> = Arc::new(GatedTool {
            name: "space_notes",
            risk: ToolRisk::ReadOnly,
            rule: None,
            confirm: None,
            runs: runs.clone(),
        });
        let bridge = LocalMcpBridge::start(vec![tool], make_tool_ctx("sess-allowed"), Some(policy))
            .await
            .expect("bridge starts");

        let resp = call_tool(&bridge, "space_notes", json!({})).await;
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        while let Ok(ev) = events.try_recv() {
            assert!(
                !matches!(ev, AgentEvent::ApprovalRequested { .. }),
                "allowed call must not ask"
            );
        }
        bridge.shutdown().await;
    }

    /// Pi only declares bridged tools it listed before its prompt started, so runtimes wait for
    /// this signal: it fires on a served `tools/list`, not on `initialize` or rejected requests.
    #[tokio::test]
    async fn mcp_bridge_signals_when_tools_are_listed() {
        let tool: Arc<dyn Tool> = Arc::new(EchoTool {
            name: "bot_inbox".to_string(),
        });
        let (_agent, policy) = make_policy("sess-listed", PermissionMode::FullAuto, false);
        let bridge = LocalMcpBridge::start(vec![tool], make_tool_ctx("sess-listed"), Some(policy))
            .await
            .expect("bridge starts");
        let client = reqwest::Client::new();
        let auth = format!("Bearer {}", bridge.bearer_token());
        assert!(!bridge.tools_listed());

        let unauth = client
            .post(bridge.url())
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
            .send()
            .await
            .expect("send unauth");
        assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);
        let init = client
            .post(bridge.url())
            .header("Authorization", &auth)
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{}}))
            .send()
            .await
            .expect("send initialize");
        assert!(init.status().is_success());
        assert!(!bridge.tools_listed(), "initialize alone does not list the tools");
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                bridge.wait_for_tools_listed()
            )
            .await
            .is_err()
        );

        let list: Value = client
            .post(bridge.url())
            .header("Authorization", &auth)
            .json(&json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}))
            .send()
            .await
            .expect("send tools/list")
            .json()
            .await
            .expect("tools/list json");
        assert_eq!(list["result"]["tools"][0]["name"], "bot_inbox");
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            bridge.wait_for_tools_listed(),
        )
        .await
        .expect("tools/list fires the signal");
        assert!(bridge.tools_listed());
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn mcp_bridge_initialize_list_call_auth_and_teardown() {
        let tool_a: Arc<dyn Tool> = Arc::new(EchoTool {
            name: "space_issues".to_string(),
        });
        let (_agent, policy) = make_policy("sess-space-a", PermissionMode::FullAuto, false);
        let bridge = LocalMcpBridge::start(vec![tool_a], make_tool_ctx("sess-space-a"), Some(policy))
            .await
            .expect("bridge starts");

        let config_path = bridge.config_path().to_path_buf();
        assert!(config_path.exists());
        let cfg_text = std::fs::read_to_string(&config_path).expect("read config");
        let cfg_json: Value = serde_json::from_str(&cfg_text).expect("valid json");
        assert_eq!(cfg_json["mcpServers"]["horsie"]["type"], "http");
        assert_eq!(cfg_json["mcpServers"]["horsie"]["url"], bridge.url());
        assert_eq!(
            cfg_json["mcpServers"]["horsie"]["timeout"],
            DEFAULT_MCP_BRIDGE_TIMEOUT_MS
        );

        let client = reqwest::Client::new();

        // 1. Missing or invalid bearer token returns 401 Unauthorized.
        let unauth = client
            .post(bridge.url())
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
            .send()
            .await
            .expect("send unauth");
        assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        let wrong_token = client
            .post(bridge.url())
            .header("Authorization", "Bearer wrong-token")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
            .send()
            .await
            .expect("send wrong token");
        assert_eq!(wrong_token.status(), reqwest::StatusCode::UNAUTHORIZED);

        let auth_header = format!("Bearer {}", bridge.bearer_token());

        // 2. initialize
        let init_resp: Value = client
            .post(bridge.url())
            .header("Authorization", &auth_header)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-03-26" }
            }))
            .send()
            .await
            .expect("init")
            .json()
            .await
            .expect("init json");
        assert_eq!(init_resp["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init_resp["result"]["serverInfo"]["name"], "ti-mcp-bridge");

        // 3. notifications/initialized -> 202 Accepted
        let notif_resp = client
            .post(bridge.url())
            .header("Authorization", &auth_header)
            .json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .send()
            .await
            .expect("notif");
        assert_eq!(notif_resp.status(), reqwest::StatusCode::ACCEPTED);

        // 4. tools/list only exposes scoped tools
        let list_resp: Value = client
            .post(bridge.url())
            .header("Authorization", &auth_header)
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .send()
            .await
            .expect("list")
            .json()
            .await
            .expect("list json");
        let tools = list_resp["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "space_issues");

        // 5. tools/call forwards to tool.execute with real session_id
        let call_resp: Value = client
            .post(bridge.url())
            .header("Authorization", &auth_header)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "space_issues",
                    "arguments": { "msg": "hello-mcp" }
                }
            }))
            .send()
            .await
            .expect("call")
            .json()
            .await
            .expect("call json");
        assert_eq!(call_resp["result"]["isError"], false);
        assert_eq!(
            call_resp["result"]["content"][0]["text"],
            "session=sess-space-a msg=hello-mcp"
        );

        // 6. Disallowed / out-of-scope tool is rejected cleanly
        let denied_resp: Value = client
            .post(bridge.url())
            .header("Authorization", &auth_header)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "bot_inbox",
                    "arguments": {}
                }
            }))
            .send()
            .await
            .expect("denied")
            .json()
            .await
            .expect("denied json");
        assert_eq!(denied_resp["error"]["code"], -32602);

        // 7. Clean teardown removes temp config file and closes listener
        let url = bridge.url();
        bridge.shutdown().await;
        assert!(!config_path.exists());
        assert!(client.post(url).send().await.is_err());
    }

    struct BotOnlyHook;

    #[async_trait]
    impl Hook for BotOnlyHook {
        fn id(&self) -> &str {
            "test.bot_only"
        }

        async fn before_model_request(
            &self,
            session_id: &str,
            request: &mut ModelRequest,
        ) -> Result<HookAction> {
            if session_id != "bot-session" {
                request.tools.retain(|t| t.name != "bot_inbox");
            }
            request.system_prompt = Some(format!("prompt-for-{session_id}"));
            Ok(HookAction::Continue)
        }
    }

    struct TestExt;

    impl Extension for TestExt {
        fn id(&self) -> &str {
            "test.ext"
        }

        fn name(&self) -> &str {
            "Test Ext"
        }

        fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
            for core in [
                "read",
                "write",
                "edit",
                "bash",
                "bash_output",
                "bash_stop",
                "subagent",
            ] {
                ctx.register_tool(Arc::new(EchoTool {
                    name: core.to_string(),
                }));
            }
            ctx.register_tool(Arc::new(EchoTool {
                name: "ask_user".to_string(),
            }));
            ctx.register_tool(Arc::new(EchoTool {
                name: "space_issues".to_string(),
            }));
            ctx.register_tool(Arc::new(EchoTool {
                name: "bot_inbox".to_string(),
            }));
            ctx.register_tool(Arc::new(EchoTool {
                name: "schedule".to_string(),
            }));
            ctx.register_hook(Arc::new(BotOnlyHook));
            Ok(())
        }
    }

    #[tokio::test]
    async fn prepare_bridge_context_enforces_isolation_and_excludes_core_tools() {
        let host = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        host.register_extension(Arc::new(TestExt)).expect("register");

        // Coding session: includes `ask_user`, excludes native core tools AND `bot_inbox` (filtered by hook)
        let coding = prepare_bridge_context(&host, "coding-session", None, None)
            .await
            .expect("prepare coding");
        assert_eq!(
            coding.system_prompt.as_deref(),
            Some("prompt-for-coding-session")
        );
        let coding_names: Vec<String> = coding
            .bridge_tools
            .iter()
            .map(|t| t.definition().name)
            .collect();
        assert_eq!(coding_names, vec!["ask_user", "schedule", "space_issues"]);

        // Bot session with explicit allowlist: sees `bot_inbox` only
        let allow = vec!["bot_inbox".to_string(), "bash".to_string()];
        let bot = prepare_bridge_context(&host, "bot-session", None, Some(&allow))
            .await
            .expect("prepare bot");
        let bot_names: Vec<String> = bot
            .bridge_tools
            .iter()
            .map(|t| t.definition().name)
            .collect();
        assert_eq!(bot_names, vec!["bot_inbox"]);
    }

    #[tokio::test]
    async fn mcp_bridge_ask_user_triggers_question_broker_and_returns_answer() {
        use horsie_core::{AgentEvent, QuestionAnswer};

        let host = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        host.register_extension(Arc::new(crate::CoreToolsExtension))
            .expect("register core tools");

        let prepared = prepare_bridge_context(&host, "sess-ask-user", None, None)
            .await
            .expect("prepare bridge context");
        let names: Vec<String> = prepared
            .bridge_tools
            .iter()
            .map(|t| t.definition().name)
            .collect();
        assert_eq!(names, vec!["ask_user"]);

        let (events_tx, mut events_rx) = broadcast::channel(32);
        let broker = QuestionBroker::new();
        let tool_ctx = ToolContext {
            session_id: "sess-ask-user".to_string(),
            working_dir: std::env::temp_dir(),
            cancel: CancellationToken::new(),
            question_broker: broker.clone(),
            events: events_tx,
            subagent_executor: None,
        };

        let (_agent, policy) = make_policy("sess-ask-user", PermissionMode::Ask, false);
        let bridge = LocalMcpBridge::start(prepared.bridge_tools, tool_ctx, Some(policy))
            .await
            .expect("bridge starts");

        let url = bridge.url();
        let auth_header = format!("Bearer {}", bridge.bearer_token());
        let client = reqwest::Client::new();

        // Spawn HTTP tools/call for ask_user while we answer it via QuestionBroker.
        let call_task = tokio::spawn(async move {
            client
                .post(&url)
                .header("Authorization", &auth_header)
                .json(&json!({
                    "jsonrpc": "2.0",
                    "id": 7,
                    "method": "tools/call",
                    "params": {
                        "name": "ask_user",
                        "arguments": {
                            "prompt": "Which deploy target?",
                            "options": [
                                { "id": "staging", "label": "Staging" },
                                { "id": "prod", "label": "Production" }
                            ],
                            "allow_multiple": false,
                            "allow_freeform": true
                        }
                    }
                }))
                .send()
                .await
                .expect("send ask_user call")
                .json::<Value>()
                .await
                .expect("parse ask_user response")
        });

        let asked_req = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match events_rx.recv().await.expect("event channel open") {
                    AgentEvent::QuestionAsked { request } => break request,
                    _ => continue,
                }
            }
        })
        .await
        .expect("timed out waiting for AgentEvent::QuestionAsked");

        assert_eq!(asked_req.session_id, "sess-ask-user");
        assert_eq!(asked_req.prompt, "Which deploy target?");
        assert_eq!(asked_req.options.len(), 2);
        assert_eq!(asked_req.options[0].id, "staging");
        assert_eq!(asked_req.options[1].id, "prod");

        let submitted = broker.submit_answer(QuestionAnswer {
            question_id: asked_req.id.clone(),
            selected_options: vec!["staging".to_string()],
            freeform_text: None,
            declined: false,
        });
        assert!(submitted, "submit_answer should succeed");

        let resp = tokio::time::timeout(std::time::Duration::from_secs(5), call_task)
            .await
            .expect("call task timed out")
            .expect("call task joined");

        assert_eq!(resp["id"], 7);
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(
            resp["result"]["content"][0]["text"],
            "User answered: staging"
        );

        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn set_turn_resets_policy_denials_circuit_breaker() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (_agent, policy) = claude_code_policy("sess-denial-reset", PermissionMode::FullAuto, true);
        let bridge = LocalMcpBridge::start(
            vec![always_ask_tool(&runs)],
            make_tool_ctx("sess-denial-reset"),
            Some(policy),
        )
        .await
        .expect("bridge starts");

        // Trigger the per-turn circuit breaker in turn 1.
        let mut hit_breaker = false;
        for _ in 0..10 {
            let resp = call_tool(
                &bridge,
                "ti_spaces",
                json!({ "action": "delete", "space_id": "x" }),
            )
            .await;
            assert_eq!(resp["result"]["isError"], true);
            let text = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
            if text.starts_with("Safety circuit breaker triggered") {
                hit_breaker = true;
                break;
            }
        }
        assert!(hit_breaker, "expected circuit breaker to trip in turn 1");

        // Advance to turn 2: denial counters must reset so the first call is NOT circuit-broken.
        let next_cfg = make_run_config("sess-denial-reset", PermissionMode::FullAuto, true);
        let next_cancel = CancellationToken::new();
        bridge.set_turn(&next_cfg, &next_cancel);

        let resp = call_tool(
            &bridge,
            "ti_spaces",
            json!({ "action": "delete", "space_id": "x" }),
        )
        .await;
        assert_eq!(resp["result"]["isError"], true);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            text.starts_with("Blocked in unattended/subagent mode"),
            "expected fresh denial counter after set_turn, got: {text}"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 0);

        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn full_bridge_policy_ask_mode_allows_readonly_and_gates_destructive_ti_tools() {
        let ro_runs = Arc::new(AtomicUsize::new(0));
        let mut_runs = Arc::new(AtomicUsize::new(0));
        let dest_runs = Arc::new(AtomicUsize::new(0));

        let ro_tool: Arc<dyn Tool> = Arc::new(GatedTool {
            name: "ti_server_status",
            risk: ToolRisk::ReadOnly,
            rule: None,
            confirm: None,
            runs: ro_runs.clone(),
        });
        let mut_tool: Arc<dyn Tool> = Arc::new(GatedTool {
            name: "ti_settings",
            risk: ToolRisk::Mutating,
            rule: None,
            confirm: None,
            runs: mut_runs.clone(),
        });
        let dest_tool = always_ask_tool(&dest_runs);

        // Attended Ask mode: read-only runs without approval; mutating and destructive gate via ApprovalBroker.
        let (agent, policy) = make_policy("sess-ask-full", PermissionMode::Ask, false);
        let mut events = agent.subscribe();
        let bridge = Arc::new(
            LocalMcpBridge::start(
                vec![ro_tool, mut_tool, dest_tool],
                make_tool_ctx("sess-ask-full"),
                Some(policy),
            )
            .await
            .expect("bridge starts"),
        );

        // 1. Read-only tool runs cleanly without asking.
        let resp = call_tool(&bridge, "ti_server_status", json!({})).await;
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(ro_runs.load(Ordering::SeqCst), 1);
        while let Ok(ev) = events.try_recv() {
            assert!(
                !matches!(ev, AgentEvent::ApprovalRequested { .. }),
                "read-only tool must not prompt in Ask mode"
            );
        }

        // 2. Ordinary mutating tool asks in Ask mode; AllowForSession covers a second call.
        let b = bridge.clone();
        let call = tokio::spawn(async move {
            call_tool(&b, "ti_settings", json!({ "action": "update" })).await
        });
        let req = next_approval(&mut events).await;
        assert_eq!(req.tool_name, "ti_settings");
        assert!(agent.approval_broker.submit(&req.id, ApprovalDecision::AllowForSession));
        let resp = call.await.expect("join");
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(mut_runs.load(Ordering::SeqCst), 1);

        let resp2 = call_tool(&bridge, "ti_settings", json!({ "action": "update" })).await;
        assert_eq!(resp2["result"]["isError"], false);
        assert_eq!(mut_runs.load(Ordering::SeqCst), 2);

        // 3. Destructive always-ask `ti_*` tool asks every time, even after AllowForSession.
        for _ in 0..2 {
            let b = bridge.clone();
            let call = tokio::spawn(async move {
                call_tool(&b, "ti_spaces", json!({ "action": "delete", "space_id": "s1" })).await
            });
            let req = next_approval(&mut events).await;
            assert_eq!(req.tool_name, "ti_spaces");
            assert!(agent.approval_broker.submit(&req.id, ApprovalDecision::AllowForSession));
            let resp = call.await.expect("join");
            assert_eq!(resp["result"]["isError"], false);
        }
        assert_eq!(dest_runs.load(Ordering::SeqCst), 2);

        // 4. Switch to unattended Ask mode via set_turn: read-only still works, destructive blocked.
        bridge.set_turn(
            &make_run_config("sess-ask-full", PermissionMode::Ask, true),
            &CancellationToken::new(),
        );
        let ro_unattended = call_tool(&bridge, "ti_server_status", json!({})).await;
        assert_eq!(ro_unattended["result"]["isError"], false);
        assert_eq!(ro_runs.load(Ordering::SeqCst), 2);

        let dest_unattended =
            call_tool(&bridge, "ti_spaces", json!({ "action": "delete", "space_id": "s1" })).await;
        assert_eq!(dest_unattended["result"]["isError"], true);
        let msg = dest_unattended["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(
            msg.starts_with("Blocked in unattended/subagent mode"),
            "expected unattended block, got: {msg}"
        );
        assert_eq!(dest_runs.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn parallel_confirmation_calls_do_not_starve_readonly_tool_and_clean_up_on_timeout() {
        let session_id = "sess-confirm-starvation";
        let secrets_runs = Arc::new(AtomicUsize::new(0));
        let bots_runs = Arc::new(AtomicUsize::new(0));
        let status_runs = Arc::new(AtomicUsize::new(0));

        let secrets_tool: Arc<dyn Tool> = Arc::new(GatedTool {
            name: "horsie_secrets",
            risk: ToolRisk::Mutating,
            rule: None,
            confirm: Some("secret policy mutation requires explicit user confirmation"),
            runs: secrets_runs.clone(),
        });
        let bots_tool: Arc<dyn Tool> = Arc::new(GatedTool {
            name: "horsie_bots",
            risk: ToolRisk::Mutating,
            rule: None,
            confirm: Some("updating readonly_bin_scripts requires explicit user confirmation"),
            runs: bots_runs.clone(),
        });
        let status_tool: Arc<dyn Tool> = Arc::new(GatedTool {
            name: "horsie_server_status",
            risk: ToolRisk::ReadOnly,
            rule: None,
            confirm: None,
            runs: status_runs.clone(),
        });

        // Full BridgePolicy::new (confirmations_only = false), matching Claude Code / Pi / Agy.
        let (agent, policy) = make_policy(session_id, PermissionMode::FullAuto, false);
        let mut events = agent.subscribe();
        let bridge = Arc::new(
            LocalMcpBridge::start(
                vec![secrets_tool, bots_tool, status_tool],
                make_tool_ctx(session_id),
                Some(policy),
            )
            .await
            .expect("bridge starts"),
        );

        // Fire 4 parallel confirmation-gated MCP calls (2x horsie_secrets + 2x horsie_bots)
        // with short HTTP timeouts simulating MCP client timeouts.
        let timeout_client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(350))
            .build()
            .expect("client");
        let mut handles = Vec::new();
        for (idx, (tool_name, args)) in [
            ("horsie_secrets", json!({ "action": "upsert_policy", "alias": "k1" })),
            ("horsie_secrets", json!({ "action": "upsert_policy", "alias": "k2" })),
            ("horsie_bots", json!({ "action": "update", "readonly_bin_scripts": ["a"] })),
            ("horsie_bots", json!({ "action": "update", "readonly_bin_scripts": ["b"] })),
        ]
        .into_iter()
        .enumerate()
        {
            let client = timeout_client.clone();
            let url = bridge.url();
            let token = bridge.bearer_token().to_string();
            handles.push(tokio::spawn(async move {
                client
                    .post(url)
                    .header("Authorization", format!("Bearer {token}"))
                    .json(&json!({
                        "jsonrpc": "2.0",
                        "id": idx + 1,
                        "method": "tools/call",
                        "params": { "name": tool_name, "arguments": args }
                    }))
                    .send()
                    .await
            }));
        }

        // Wait until the first confirmation call is actively parked in ApprovalBroker.
        let first_req = next_approval(&mut events).await;
        assert!(
            first_req.tool_name == "horsie_secrets" || first_req.tool_name == "horsie_bots"
        );

        // While all 4 confirmation-gated calls are waiting, a read-only call on the SAME
        // bridge MUST succeed immediately without blocking behind ApprovalBroker.
        let status_resp = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            call_tool(&bridge, "horsie_server_status", json!({})),
        )
        .await
        .expect("read-only horsie_server_status starved behind confirmation calls");
        assert_eq!(status_resp["result"]["isError"], false);
        assert_eq!(status_runs.load(Ordering::SeqCst), 1);

        // Wait for all 4 confirmation-gated clients to time out and drop their TCP sockets.
        for h in handles {
            let res = h.await.expect("join");
            assert!(res.is_err(), "expected confirmation-gated HTTP call to time out");
        }

        // Pending approvals must be cleaned up promptly once the HTTP clients disconnect.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while agent.approval_broker.pending_for_session(session_id).is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("stale pending approval leaked after all 4 confirmation clients timed out");

        assert_eq!(secrets_runs.load(Ordering::SeqCst), 0);
        assert_eq!(bots_runs.load(Ordering::SeqCst), 0);

        // Post-timeout: read-only calls still succeed immediately...
        let status_after = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            call_tool(&bridge, "horsie_server_status", json!({})),
        )
        .await
        .expect("read-only call wedged after confirmation timeouts");
        assert_eq!(status_after["result"]["isError"], false);
        assert_eq!(status_runs.load(Ordering::SeqCst), 2);

        // Drain any events emitted while the 4 timed-out calls were unwinding before starting
        // the fresh confirmation-gated call.
        while events.try_recv().is_ok() {}

        // ...and a fresh confirmation-gated call prompts cleanly and executes when approved.
        let b = bridge.clone();
        let fresh_call = tokio::spawn(async move {
            call_tool(
                &b,
                "horsie_secrets",
                json!({ "action": "upsert_policy", "alias": "k_after" }),
            )
            .await
        });
        let fresh_req = next_approval(&mut events).await;
        assert_eq!(fresh_req.tool_name, "horsie_secrets");
        assert_eq!(fresh_req.arguments["alias"], "k_after");
        assert!(
            agent
                .approval_broker
                .submit(&fresh_req.id, ApprovalDecision::AllowOnce)
        );
        let fresh_resp = fresh_call.await.expect("join fresh call");
        assert_eq!(fresh_resp["result"]["isError"], false);
        assert_eq!(secrets_runs.load(Ordering::SeqCst), 1);
        assert!(agent.approval_broker.pending_for_session(session_id).is_none());
    }

    #[tokio::test]
    async fn parallel_confirmation_calls_serialize_cleanly_when_resolved_sequentially() {
        let session_id = "sess-confirm-serial";
        let secrets_runs = Arc::new(AtomicUsize::new(0));
        let bots_runs = Arc::new(AtomicUsize::new(0));
        let status_runs = Arc::new(AtomicUsize::new(0));

        let secrets_tool: Arc<dyn Tool> = Arc::new(GatedTool {
            name: "horsie_secrets",
            risk: ToolRisk::Mutating,
            rule: None,
            confirm: Some("secret policy mutation requires explicit user confirmation"),
            runs: secrets_runs.clone(),
        });
        let bots_tool: Arc<dyn Tool> = Arc::new(GatedTool {
            name: "horsie_bots",
            risk: ToolRisk::Mutating,
            rule: None,
            confirm: Some("updating readonly_bin_scripts requires explicit user confirmation"),
            runs: bots_runs.clone(),
        });
        let status_tool: Arc<dyn Tool> = Arc::new(GatedTool {
            name: "horsie_server_status",
            risk: ToolRisk::ReadOnly,
            rule: None,
            confirm: None,
            runs: status_runs.clone(),
        });

        let (agent, policy) = make_policy(session_id, PermissionMode::FullAuto, false);
        let mut events = agent.subscribe();
        let bridge = Arc::new(
            LocalMcpBridge::start(
                vec![secrets_tool, bots_tool, status_tool],
                make_tool_ctx(session_id),
                Some(policy),
            )
            .await
            .expect("bridge starts"),
        );

        let mut handles = Vec::new();
        for (tool_name, args) in [
            ("horsie_secrets", json!({ "action": "upsert_policy", "alias": "s1" })),
            ("horsie_secrets", json!({ "action": "upsert_policy", "alias": "s2" })),
            ("horsie_bots", json!({ "action": "update", "readonly_bin_scripts": ["x"] })),
            ("horsie_bots", json!({ "action": "update", "readonly_bin_scripts": ["y"] })),
        ] {
            let b = bridge.clone();
            handles.push(tokio::spawn(async move {
                call_tool(&b, tool_name, args).await
            }));
        }

        // Resolve all 4 prompts one by one (3 approved, 1 denied) while confirming that a
        // read-only call succeeds immediately in between.
        for i in 0..4 {
            let req = next_approval(&mut events).await;
            if i == 0 {
                let status_resp = tokio::time::timeout(
                    std::time::Duration::from_millis(500),
                    call_tool(&bridge, "horsie_server_status", json!({})),
                )
                .await
                .expect("read-only call blocked while confirmation prompt was active");
                assert_eq!(status_resp["result"]["isError"], false);
            }
            let decision = if i == 2 {
                ApprovalDecision::Deny("not now".to_string())
            } else {
                ApprovalDecision::AllowOnce
            };
            assert!(agent.approval_broker.submit(&req.id, decision));
        }

        let mut ok_count = 0usize;
        let mut err_count = 0usize;
        for h in handles {
            let resp = tokio::time::timeout(std::time::Duration::from_secs(5), h)
                .await
                .expect("call timed out")
                .expect("join");
            if resp["result"]["isError"] == false {
                ok_count += 1;
            } else {
                err_count += 1;
            }
        }
        assert_eq!(ok_count, 3);
        assert_eq!(err_count, 1);
        assert_eq!(
            secrets_runs.load(Ordering::SeqCst) + bots_runs.load(Ordering::SeqCst),
            3
        );
        assert_eq!(status_runs.load(Ordering::SeqCst), 1);
        assert!(agent.approval_broker.pending_for_session(session_id).is_none());
    }

    /// Read-only tool that runs until its call's cancel token fires.
    struct WaitForCancelTool {
        started: tokio::sync::mpsc::UnboundedSender<()>,
    }

    #[async_trait]
    impl Tool for WaitForCancelTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "slow_probe".to_string(),
                description: "waits for cancellation".to_string(),
                input_schema: json!({ "type": "object" }),
            }
        }

        fn risk(&self) -> ToolRisk {
            ToolRisk::ReadOnly
        }

        async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
            let _ = self.started.send(());
            ctx.cancel.cancelled().await;
            Ok(ToolResult::text(call.id.clone(), "slow_probe", "cancelled"))
        }
    }

    /// R-1: a bridged call that started under one turn (e.g. while the CLI was parked) is
    /// cancelled by the turn that is current when the user interrupts, not by the old one.
    #[tokio::test]
    async fn bridged_call_follows_the_current_turn_for_cancellation() {
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_agent, policy) = make_policy("sess-follow", PermissionMode::FullAuto, false);
        let mut tool_ctx = make_tool_ctx("sess-follow");
        let turn_a = CancellationToken::new();
        tool_ctx.cancel = turn_a.clone();
        let bridge = Arc::new(
            LocalMcpBridge::start(
                vec![Arc::new(WaitForCancelTool {
                    started: started_tx,
                })],
                tool_ctx,
                Some(policy),
            )
            .await
            .expect("start bridge"),
        );

        let b = bridge.clone();
        let call = tokio::spawn(async move { call_tool(&b, "slow_probe", json!({})).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), started_rx.recv())
            .await
            .expect("tool started");

        // The next turn takes over the CLI; the old turn's token no longer governs the call.
        let turn_b = CancellationToken::new();
        let history = vec![Message::user_text("latest")];
        bridge.set_turn_with_history(
            &make_run_config("sess-follow", PermissionMode::FullAuto, false),
            &turn_b,
            &history,
        );
        assert_eq!(bridge.turn.snapshot().history.len(), 1, "history refreshed");
        turn_a.cancel();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!call.is_finished(), "a finished turn must not cancel the current one's call");

        turn_b.cancel();
        let resp = tokio::time::timeout(std::time::Duration::from_secs(5), call)
            .await
            .expect("interrupting the current turn cancels the in-flight bridged call")
            .unwrap();
        assert_eq!(resp["result"]["content"][0]["text"], "cancelled");
    }

    /// R-1: a bridge outlives the turn it was started in (kept-alive CLIs reuse it), so
    /// cancelling that first turn must not shut the server down.
    #[tokio::test]
    async fn bridge_server_is_not_tied_to_its_first_turn() {
        let (_agent, policy) = make_policy("sess-life", PermissionMode::FullAuto, false);
        let mut tool_ctx = make_tool_ctx("sess-life");
        let first_turn = CancellationToken::new();
        tool_ctx.cancel = first_turn.clone();
        let bridge = LocalMcpBridge::start(
            vec![Arc::new(EchoTool {
                name: "echo".to_string(),
            })],
            tool_ctx,
            Some(policy),
        )
        .await
        .expect("start bridge");
        first_turn.cancel();
        bridge.set_turn(
            &make_run_config("sess-life", PermissionMode::FullAuto, true),
            &CancellationToken::new(),
        );
        let resp = call_tool(&bridge, "echo", json!({"msg": "still here"})).await;
        assert_eq!(
            resp["result"]["content"][0]["text"],
            "session=sess-life msg=still here"
        );
    }

    /// P-3 over the bridge: `ask_user` from an unattended turn (e.g. a parked CLI) is refused
    /// immediately instead of waiting forever for an answer.
    #[tokio::test]
    async fn bridged_ask_user_is_refused_when_unattended() {
        let host = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        host.register_extension(Arc::new(crate::CoreToolsExtension))
            .expect("register core tools");
        let prepared = prepare_bridge_context(&host, "sess-unatt-ask", None, None)
            .await
            .expect("prepare bridge context");
        let tool_ctx = make_tool_ctx("sess-unatt-ask");
        let broker = tool_ctx.question_broker.clone();
        let (_agent, policy) = make_policy("sess-unatt-ask", PermissionMode::FullAuto, true);
        let bridge = LocalMcpBridge::start(prepared.bridge_tools, tool_ctx, Some(policy))
            .await
            .expect("start bridge");
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            call_tool(&bridge, "ask_user", json!({"prompt": "Which branch?"})),
        )
        .await
        .expect("unattended ask_user must not hang");
        assert_eq!(resp["result"]["isError"], true);
        assert_eq!(
            resp["result"]["content"][0]["text"],
            horsie_core::UNATTENDED_QUESTION_REFUSAL
        );
        assert!(broker.pending_for_session("sess-unatt-ask").is_none());
    }

    /// Bearer-token TOCTOU: the MCP config holding the bearer token is owner-only from creation,
    /// and an existing file (or planted symlink) at the path is never reused.
    #[cfg(unix)]
    #[tokio::test]
    async fn mcp_config_with_bearer_token_is_created_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let bridge = LocalMcpBridge::start(
            vec![Arc::new(EchoTool {
                name: "echo".to_string(),
            })],
            make_tool_ctx("sess-mode"),
            None,
        )
        .await
        .expect("start bridge");
        let mode = std::fs::metadata(bridge.config_path())
            .expect("config exists")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "config mode was {:o}", mode & 0o777);
        let contents = std::fs::read_to_string(bridge.config_path()).unwrap();
        assert!(contents.contains(bridge.bearer_token()));

        let planted = std::env::temp_dir().join(format!("horsie-planted-{}", new_id()));
        std::fs::write(&planted, "attacker").unwrap();
        let err = write_private_file(&planted, b"secret").expect_err("must not reuse a file");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&planted).unwrap(), "attacker");
        let _ = std::fs::remove_file(&planted);
    }
}
