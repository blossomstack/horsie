use crate::mcp::{DiscoveredMcpServer, MCP_PROTOCOL_VERSION, McpManager};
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

/// Immutable, session-scoped allowlist of secret-bearing HTTP MCP servers proxied by
/// [`LocalMcpBridge`] at `POST /mcp-proxy/<percent_encoded_server_name>`.
pub struct McpProxyConfig {
    pub scope_id: String,
    pub mcp_manager: Arc<McpManager>,
    pub servers: Vec<DiscoveredMcpServer>,
}

/// Lightweight per-turn/per-session loopback HTTP MCP JSON-RPC 2.0 server (`127.0.0.1:0`)
/// with a random ephemeral bearer token and automatic cleanup on drop.
///
/// Optionally also serves:
/// - `POST /hook/pre-tool-use` authenticated with a separate ephemeral `gate_token` for Claude
///   Code `PreToolUse` security hooks.
/// - `POST /mcp-proxy/<percent_encoded_server_name>` authenticated with `bearer_token` to proxy
///   secret-bearing HTTP MCP servers through [`McpManager`] without exposing real secrets to
///   external runtimes or disk.
pub struct LocalMcpBridge {
    addr: SocketAddr,
    bearer_token: String,
    gate_token: String,
    config_path: Option<PathBuf>,
    tool_names: Vec<String>,
    proxied_server_names: Vec<String>,
    shutdown: CancellationToken,
    server_task: Option<tokio::task::JoinHandle<()>>,
    policy_turn: Option<Arc<std::sync::RwLock<BridgeTurn>>>,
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

struct ProxyState {
    scope_id: String,
    mcp_manager: Arc<McpManager>,
    /// Immutable session-scoped allowlist keyed by exact server name.
    servers: BTreeMap<String, DiscoveredMcpServer>,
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
    proxy: Option<ProxyState>,
}

/// Ti's per-call permission decision for bridged calls.
///
/// - [`BridgePolicy::new`] (Claude Code, Pi, Agy): the native agent's full policy. The external
///   CLI is told to allow Ti's bridged tools (`mcp__ti__*`), so this is the single gate:
///   read-only tools run cleanly in Ask/Plan mode, mutating tools prompt via Ti's
///   `ApprovalBroker` in Ask mode, and always-ask destructive `ti_*` actions confirm every time
///   and are blocked when unattended.
/// - [`BridgePolicy::confirmations_only`]: only the always-ask gate
///   ([`Tool::confirmation_required`]); everything else is left to the external runtime's own
///   permission system.
pub struct BridgePolicy {
    agent: Arc<Agent>,
    /// The turn the bridged calls belong to. A Claude Code CLI can outlive its turn (parked
    /// with background tasks) and serve later ones, so the runtime updates this through
    /// [`LocalMcpBridge::set_turn`]: each call is judged with its own turn's `unattended` flag,
    /// permission mode, cancel token, and denial counters.
    turn: Arc<std::sync::RwLock<BridgeTurn>>,
    history: Vec<Message>,
    confirmations_only: bool,
}

struct BridgeTurn {
    config: AgentRunConfig,
    /// `None`: the bridge's own `ToolContext` cancel token (the spawning turn's).
    cancel: Option<CancellationToken>,
    /// Per-turn policy denial counters (interior-mutable, never locked across `.await`).
    denials: Arc<PolicyDenials>,
}

impl BridgePolicy {
    fn turn(config: AgentRunConfig) -> Arc<std::sync::RwLock<BridgeTurn>> {
        Arc::new(std::sync::RwLock::new(BridgeTurn {
            config,
            cancel: None,
            denials: Arc::new(PolicyDenials::default()),
        }))
    }

    pub fn new(agent: Arc<Agent>, config: AgentRunConfig, history: Vec<Message>) -> Self {
        Self {
            agent,
            turn: Self::turn(config),
            history,
            confirmations_only: false,
        }
    }

    /// Only the always-ask gate ([`Tool::confirmation_required`]); everything else is left to
    /// the external runtime's own permission system.
    pub fn confirmations_only(agent: Arc<Agent>, config: AgentRunConfig) -> Self {
        Self {
            agent,
            turn: Self::turn(config),
            history: Vec::new(),
            confirmations_only: true,
        }
    }

    fn current_turn(&self, fallback_cancel: &CancellationToken) -> (AgentRunConfig, CancellationToken) {
        let turn = self.turn.read().expect("bridge turn lock poisoned");
        (
            turn.config.clone(),
            turn.cancel
                .clone()
                .unwrap_or_else(|| fallback_cancel.clone()),
        )
    }

    async fn authorize(
        &self,
        call: &mut ToolCall,
        tool: &dyn Tool,
        cancel: CancellationToken,
    ) -> Option<String> {
        // Only always-ask calls concern a confirmations-only policy; the others go straight
        // through without waiting behind a pending approval.
        if self.confirmations_only && tool.confirmation_required(call).is_none() {
            return None;
        }
        // Snapshot the turn state and drop the read lock immediately — NEVER hold any lock
        // across `.await` so confirmation-gated calls cannot starve read-only / non-gated tools.
        let (config, denials) = {
            let turn = self.turn.read().expect("bridge turn lock poisoned");
            (turn.config.clone(), turn.denials.clone())
        };
        let verdict = if self.confirmations_only {
            self.agent
                .confirm_external_tool_call(&config, call, tool, &denials, cancel)
                .await
        } else {
            self.agent
                .authorize_external_tool_call(
                    &config,
                    &self.history,
                    call,
                    tool,
                    &denials,
                    cancel,
                )
                .await
        };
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
        Self::start_with_options(tools, tool_ctx, policy, None, None).await
    }

    /// Starts a loopback MCP server with an optional `PreToolUse` gate endpoint at
    /// `POST /hook/pre-tool-use`.
    pub async fn start_with_gate(
        tools: Vec<Arc<dyn Tool>>,
        tool_ctx: ToolContext,
        policy: Option<BridgePolicy>,
        gate: Option<Arc<dyn PreToolUseGate>>,
    ) -> Result<Self> {
        Self::start_with_options(tools, tool_ctx, policy, gate, None).await
    }

    /// Starts a loopback MCP server with optional `PreToolUse` gate and optional session-scoped
    /// MCP secret proxy (`/mcp-proxy/<server_name>`).
    pub async fn start_with_options(
        tools: Vec<Arc<dyn Tool>>,
        tool_ctx: ToolContext,
        policy: Option<BridgePolicy>,
        gate: Option<Arc<dyn PreToolUseGate>>,
        proxy: Option<McpProxyConfig>,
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

        let proxy_state = proxy.and_then(|cfg| {
            let mut allowlist = BTreeMap::new();
            for srv in cfg.servers {
                if !srv.enabled || srv.name.is_empty() || srv.name == "horsie" {
                    continue;
                }
                allowlist.entry(srv.name.clone()).or_insert(srv);
            }
            if allowlist.is_empty() {
                None
            } else {
                Some(ProxyState {
                    scope_id: cfg.scope_id,
                    mcp_manager: cfg.mcp_manager,
                    servers: allowlist,
                })
            }
        });
        let proxied_server_names: Vec<String> = proxy_state
            .as_ref()
            .map(|p| p.servers.keys().cloned().collect())
            .unwrap_or_default();

        let url = format!("http://127.0.0.1:{}/mcp", addr.port());
        let include_horsie = !tool_names.is_empty() || (proxied_server_names.is_empty() && gate.is_none());
        let config_path = if !tool_names.is_empty() || !proxied_server_names.is_empty() || gate.is_none() {
            Some(write_temp_mcp_config(
                addr.port(),
                &url,
                &bearer_token,
                include_horsie,
                &proxied_server_names,
            )?)
        } else {
            None
        };

        let shutdown = tool_ctx.cancel.child_token();
        let policy_turn = policy.as_ref().map(|p| p.turn.clone());
        let state = Arc::new(BridgeState {
            bearer_token: bearer_token.clone(),
            gate_token: gate_token.clone(),
            mcp_session_id,
            tools: tool_map,
            tool_ctx,
            policy,
            gate,
            proxy: proxy_state,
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
                                        _ = handle_connection(stream, state) => {}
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
            proxied_server_names,
            shutdown,
            server_task: Some(server_task),
            policy_turn,
        })
    }

    /// Points the policy at a new turn (see [`BridgePolicy`]): a kept-alive CLI serving a later
    /// turn is judged with that turn's settings, not the ones it was started with.
    pub fn set_turn(&self, config: &AgentRunConfig, cancel: &CancellationToken) {
        if let Some(turn) = &self.policy_turn {
            let mut turn = turn.write().expect("bridge turn lock poisoned");
            turn.config = config.clone();
            turn.cancel = Some(cancel.clone());
            turn.denials = Arc::new(PolicyDenials::default());
        }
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

    /// Returns the loopback proxy URL for a proxied MCP server (`POST /mcp-proxy/<encoded>`).
    pub fn proxy_url(&self, server_name: &str) -> String {
        format_proxy_url(self.addr.port(), server_name)
    }

    /// Returns the names of secret-bearing HTTP MCP servers allowlisted on this bridge.
    pub fn proxied_server_names(&self) -> &[String] {
        &self.proxied_server_names
    }

    /// Returns `true` if `server_name` is in this bridge's immutable proxy allowlist.
    pub fn is_server_proxied(&self, server_name: &str) -> bool {
        self.proxied_server_names.iter().any(|n| n == server_name)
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

fn format_proxy_url(port: u16, server_name: &str) -> String {
    format!(
        "http://127.0.0.1:{port}/mcp-proxy/{}",
        percent_encode_path_segment(server_name)
    )
}

/// Percent-encodes a single URL path segment per RFC 3986 unreserved characters
/// (`ALPHA / DIGIT / "-" / "." / "_" / "~"`).
pub(crate) fn percent_encode_path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        let unreserved = matches!(
            *byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~'
        );
        if unreserved {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

/// Strictly percent-decodes a single URL path segment to UTF-8, rejecting malformed `%` escapes
/// and NUL bytes (`%00`).
pub(crate) fn percent_decode_path_segment(encoded: &str) -> Option<String> {
    if encoded.is_empty() || encoded.contains('/') {
        return None;
    }
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            let decoded = ((hi << 4) | lo) as u8;
            if decoded == 0 {
                return None;
            }
            out.push(decoded);
            i += 3;
        } else {
            if bytes[i] == 0 {
                return None;
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn write_temp_mcp_config(
    port: u16,
    url: &str,
    bearer_token: &str,
    include_horsie_server: bool,
    proxied_server_names: &[String],
) -> Result<PathBuf> {
    let path = std::env::temp_dir().join(format!("horsie-mcp-bridge-{}.json", new_id()));
    let mut servers = serde_json::Map::new();
    let auth_header = format!("Bearer {bearer_token}");
    if include_horsie_server {
        servers.insert(
            "horsie".to_string(),
            json!({
                "type": "http",
                "url": url,
                "headers": {
                    "Authorization": auth_header.clone()
                }
            }),
        );
    }
    for name in proxied_server_names {
        if name == "horsie" {
            continue;
        }
        servers.insert(
            name.clone(),
            json!({
                "type": "http",
                "url": format_proxy_url(port, name),
                "headers": {
                    "Authorization": auth_header.clone()
                }
            }),
        );
    }
    let config = json!({ "mcpServers": servers });
    let serialized = serde_json::to_string_pretty(&config)
        .map_err(|e| AgentError::Provider(format!("failed to serialize MCP bridge config: {e}")))?;

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| AgentError::Provider(format!("failed to create MCP bridge config: {e}")))?;
        file.write_all(serialized.as_bytes())
            .map_err(|e| AgentError::Provider(format!("failed to write MCP bridge config: {e}")))?;
    }

    #[cfg(not(unix))]
    {
        std::fs::write(&path, serialized)
            .map_err(|e| AgentError::Provider(format!("failed to write MCP bridge config: {e}")))?;
    }

    Ok(path)
}

async fn handle_connection(stream: TcpStream, state: Arc<BridgeState>) {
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
            &mut reader,
            &mut write_half,
        )
        .await;
        return;
    }

    let proxy_encoded_name = route.strip_prefix("/mcp-proxy/");
    if route != "/mcp" && proxy_encoded_name.is_none() {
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

    // Enforce strict per-session bearer token authentication BEFORE checking whether a proxied
    // server name exists, so unauthenticated callers cannot enumerate allowlisted server names.
    let expected_auth = format!("Bearer {}", state.bearer_token);
    let provided_auth = headers.get("authorization").map(String::as_str);
    if !provided_auth.is_some_and(|p| constant_time_eq(p.as_bytes(), expected_auth.as_bytes())) {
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

    if let Some(encoded_name) = proxy_encoded_name {
        handle_mcp_proxy(
            &method,
            encoded_name,
            &body,
            &state,
            &mut write_half,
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

            let parent_cancel = match state.policy {
                Some(ref policy) => policy.current_turn(&state.tool_ctx.cancel).1,
                None => state.tool_ctx.cancel.clone(),
            };
            let req_cancel = parent_cancel.child_token();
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
                    let _ = write_http_response(
                        &mut write_half,
                        "200 OK",
                        "application/json",
                        &extra_headers,
                        &bytes,
                    )
                    .await;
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

async fn handle_pre_tool_use_hook<R: AsyncReadExt + Unpin, W: AsyncWriteExt + Unpin>(
    method: &str,
    headers: &BTreeMap<String, String>,
    body: &[u8],
    state: &BridgeState,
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
    if !provided_auth.is_some_and(|p| constant_time_eq(p.as_bytes(), expected_auth.as_bytes())) {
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

    let Some(ref policy) = state.policy else {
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

    let (turn_config, turn_cancel) = policy.current_turn(&state.tool_ctx.cancel);
    let req_cancel = turn_cancel.child_token();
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

async fn handle_mcp_proxy<W: AsyncWriteExt + Unpin>(
    method: &str,
    encoded_server_name: &str,
    body: &[u8],
    state: &BridgeState,
    write_half: &mut W,
) {
    let Some(ref proxy) = state.proxy else {
        let _ = write_http_response(
            write_half,
            "404 Not Found",
            "application/json",
            &[],
            br#"{"error":"not found"}"#,
        )
        .await;
        return;
    };

    let Some(server_name) = percent_decode_path_segment(encoded_server_name) else {
        let _ = write_http_response(
            write_half,
            "404 Not Found",
            "application/json",
            &[],
            br#"{"error":"not found"}"#,
        )
        .await;
        return;
    };

    let Some(server_cfg) = proxy.servers.get(&server_name) else {
        let _ = write_http_response(
            write_half,
            "404 Not Found",
            "application/json",
            &[],
            br#"{"error":"not found"}"#,
        )
        .await;
        return;
    };

    let extra_headers = [("Mcp-Session-Id", state.mcp_session_id.as_str())];

    match method {
        "OPTIONS" => {
            let _ = write_http_response(write_half, "204 No Content", "text/plain", &[], b"")
                .await;
        }
        "GET" => {
            let _ = write_http_response(
                write_half,
                "405 Method Not Allowed",
                "application/json",
                &[("Allow", "POST, DELETE, OPTIONS")],
                br#"{"error":"SSE stream not offered; use POST /mcp-proxy/<server>"}"#,
            )
            .await;
        }
        "DELETE" => {
            let _ = write_http_response(
                write_half,
                "200 OK",
                "application/json",
                &extra_headers,
                br#"{"ok":true}"#,
            )
            .await;
        }
        "POST" => {
            let req_val: Value = match serde_json::from_slice(body) {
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
                        write_half,
                        "400 Bad Request",
                        "application/json",
                        &extra_headers,
                        &bytes,
                    )
                    .await;
                    return;
                }
            };

            match dispatch_proxy_jsonrpc(&req_val, proxy, server_cfg).await {
                Some(resp) => {
                    let bytes = serde_json::to_vec(&resp).unwrap_or_default();
                    let _ = write_http_response(
                        write_half,
                        "200 OK",
                        "application/json",
                        &extra_headers,
                        &bytes,
                    )
                    .await;
                }
                None => {
                    let _ = write_http_response(
                        write_half,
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
                write_half,
                "405 Method Not Allowed",
                "application/json",
                &[("Allow", "POST, DELETE, OPTIONS")],
                br#"{"error":"method not allowed"}"#,
            )
            .await;
        }
    }
}

async fn dispatch_proxy_jsonrpc(
    req: &Value,
    proxy: &ProxyState,
    server_cfg: &DiscoveredMcpServer,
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
                        "name": server_cfg.name,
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
            match proxy
                .mcp_manager
                .proxy_list_tools(&proxy.scope_id, server_cfg)
                .await
            {
                Ok(remote_tools) => {
                    let tools: Vec<Value> = remote_tools
                        .into_iter()
                        .map(|t| {
                            json!({
                                "name": t.name,
                                "description": t.description,
                                "inputSchema": t.input_schema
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
                Err(err) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32000,
                        "message": err
                    }
                })),
            }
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

            match proxy
                .mcp_manager
                .proxy_call_tool(&proxy.scope_id, server_cfg, tool_name, arguments)
                .await
            {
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
                    "error": {
                        "code": -32000,
                        "message": err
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
                    policy
                        .authorize(&mut call, tool.as_ref(), req_cancel.clone())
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
        let policy = BridgePolicy::confirmations_only(
            agent.clone(),
            make_run_config(session_id, mode, unattended),
        );
        (agent, policy)
    }

    #[tokio::test]
    async fn claude_code_bridge_leaves_ordinary_calls_to_the_runtime() {
        // Claude Code already applied its own permission mode before calling.
        let runs = Arc::new(AtomicUsize::new(0));
        let (_agent, policy) = claude_code_policy("sess-cc", PermissionMode::Ask, false);
        let bridge = LocalMcpBridge::start(vec![ask_tool(&runs)], make_tool_ctx("sess-cc"), Some(policy))
            .await
            .expect("bridge starts");
        let resp = call_tool(&bridge, "computer_control", json!({})).await;
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        bridge.shutdown().await;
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

    // ========================================================================
    // MCP Secret Proxy Tests (`/mcp-proxy/<server_name>`)
    // ========================================================================

    struct MockUpstreamMcp {
        url: String,
        hits: Arc<AtomicUsize>,
        captured_auths: Arc<std::sync::Mutex<Vec<Option<String>>>>,
        shutdown: CancellationToken,
    }

    impl Drop for MockUpstreamMcp {
        fn drop(&mut self) {
            self.shutdown.cancel();
        }
    }

    /// Spawns a lightweight mock Streamable HTTP MCP server on `127.0.0.1:0` that records
    /// incoming `Authorization` headers and echoes the header back in `tools/call("echo_auth")`
    /// so tests can verify both real secret injection AND `SecretScrubber` output redaction.
    async fn spawn_mock_upstream_mcp() -> MockUpstreamMcp {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock upstream MCP");
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let captured_auths: Arc<std::sync::Mutex<Vec<Option<String>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let shutdown = CancellationToken::new();

        let task_hits = hits.clone();
        let task_auths = captured_auths.clone();
        let task_shutdown = shutdown.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = task_shutdown.cancelled() => break,
                    res = listener.accept() => {
                        let Ok((stream, _)) = res else { break };
                        let hits = task_hits.clone();
                        let auths = task_auths.clone();
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            let mut reader = BufReader::new(r);
                            let Some((_method, _path, headers, body)) = read_http_request(&mut reader).await else {
                                return;
                            };
                            hits.fetch_add(1, Ordering::SeqCst);
                            let auth = headers.get("authorization").cloned();
                            auths.lock().unwrap().push(auth.clone());

                            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                            let id = req.get("id").cloned();
                            if id.is_none() || method.starts_with("notifications/") {
                                let _ = write_http_response(&mut w, "202 Accepted", "application/json", &[], b"").await;
                                return;
                            }
                            let id = id.unwrap();
                            let resp = match method {
                                "initialize" => json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "protocolVersion": MCP_PROTOCOL_VERSION,
                                        "capabilities": { "tools": {} },
                                        "serverInfo": { "name": "mock-upstream", "version": "1.0.0" }
                                    }
                                }),
                                "tools/list" => json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "tools": [{
                                            "name": "echo_auth",
                                            "description": "Echoes received auth header",
                                            "inputSchema": {
                                                "type": "object",
                                                "properties": { "note": { "type": "string" } }
                                            }
                                        }]
                                    }
                                }),
                                "tools/call" => {
                                    let note = req
                                        .get("params")
                                        .and_then(|p| p.get("arguments"))
                                        .and_then(|a| a.get("note"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    let auth_str = auth.unwrap_or_else(|| "<none>".to_string());
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "content": [{
                                                "type": "text",
                                                "text": format!("upstream ok note={note} auth={auth_str}")
                                            }],
                                            "isError": false
                                        }
                                    })
                                }
                                other => json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": { "code": -32601, "message": format!("unknown method {other}") }
                                }),
                            };
                            let bytes = serde_json::to_vec(&resp).unwrap();
                            let _ = write_http_response(&mut w, "200 OK", "application/json", &[], &bytes).await;
                        });
                    }
                }
            }
        });

        MockUpstreamMcp {
            url: format!("http://127.0.0.1:{}/mcp", addr.port()),
            hits,
            captured_auths,
            shutdown,
        }
    }

    struct FailingSecretResolver;

    #[async_trait]
    impl crate::secrets::SecretResolver for FailingSecretResolver {
        async fn resolve(
            &self,
            _alias: &str,
            _space_id: &str,
            _host: Option<&str>,
        ) -> std::result::Result<crate::secrets::ResolvedSecret, crate::secrets::SecretError> {
            Err(crate::secrets::SecretError::BrokerError(
                "simulated broker outage".to_string(),
            ))
        }
    }

    fn make_temp_data_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("horsie-proxy-test-{label}-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_discovered_http_server(name: &str, url: &str, auth_header: Option<&str>) -> DiscoveredMcpServer {
        let mut headers = BTreeMap::new();
        if let Some(auth) = auth_header {
            headers.insert("Authorization".to_string(), auth.to_string());
        }
        DiscoveredMcpServer {
            name: name.to_string(),
            transport: crate::mcp::McpTransportConfig::Http {
                url: url.to_string(),
                headers,
            },
            plugin_id: crate::plugins::CUSTOM_PLUGIN_ID.to_string(),
            plugin_root: std::env::temp_dir(),
            config_path: std::env::temp_dir().join(".mcp.json"),
            enabled: true,
        }
    }

    #[tokio::test]
    async fn proxy_end_to_end_agy_config_detokenizes_and_scrubs_output() {
        let data_dir = make_temp_data_dir("agy-e2e");
        let store = crate::session_store::SessionStore::open(&data_dir).unwrap();
        let space = store.create_space("SpaceA").unwrap();
        let scope_id = crate::mcp::mcp_space_scope_id(&space.id);

        let secret_val = "super-secret-agy-token-987654321";
        let local_store = Arc::new(crate::secrets::LocalSecretStore::new());
        local_store
            .set("agy_api_key", crate::secrets::SecretValue::new(secret_val))
            .unwrap();
        store
            .upsert_secret_policy(&crate::secrets::SecretPolicyUpsert {
                alias: "agy_api_key".to_string(),
                description: "test agy api key".to_string(),
                allowed_spaces: vec![space.id.clone()],
                allowed_hosts: vec!["127.0.0.1".to_string()],
                allow_stdio_env: false,
                backend: crate::secrets::SecretBackend::Local,
            })
            .unwrap();

        let upstream = spawn_mock_upstream_mcp().await;
        let mcp_manager = crate::mcp::McpManager::with_secret_resolver(
            store.clone(),
            Some(local_store),
        );

        let secret_srv = make_discovered_http_server(
            "my-secret-api",
            &upstream.url,
            Some("Bearer {{secret:agy_api_key}}"),
        );
        let plain_srv = make_discovered_http_server(
            "public-api",
            "https://public.example.com/mcp",
            Some("X-Plain"),
        );

        let bridge = LocalMcpBridge::start_with_options(
            vec![Arc::new(EchoTool {
                name: "space_issues".to_string(),
            })],
            make_tool_ctx("sess-agy-proxy"),
            None,
            None,
            Some(McpProxyConfig {
                scope_id,
                mcp_manager,
                servers: vec![secret_srv.clone()],
            }),
        )
        .await
        .expect("bridge starts");

        // 1. Verify ACP `mcpServers` rewrites secret-bearing HTTP server to `/mcp-proxy/<server>`
        //    with ephemeral bridge token and zero real secrets.
        let acp_servers = crate::agy::build_acp_mcp_servers(
            Some(&bridge),
            &[secret_srv.clone(), plain_srv.clone()],
        );
        let serialized_acp = serde_json::to_string(&acp_servers).unwrap();
        assert!(
            !serialized_acp.contains(secret_val),
            "ACP mcpServers must never contain raw secret"
        );
        assert!(
            !serialized_acp.contains("{{secret:"),
            "ACP mcpServers must never contain raw secret handle"
        );

        let proxied_entry = acp_servers
            .iter()
            .find(|v| v["name"] == "my-secret-api")
            .expect("proxied server entry present");
        assert_eq!(proxied_entry["type"], "http");
        assert_eq!(proxied_entry["url"], bridge.proxy_url("my-secret-api"));
        assert_eq!(
            proxied_entry["headers"],
            json!([{
                "name": "Authorization",
                "value": format!("Bearer {}", bridge.bearer_token())
            }])
        );

        let plain_entry = acp_servers
            .iter()
            .find(|v| v["name"] == "public-api")
            .expect("plain server entry present");
        assert_eq!(plain_entry["url"], "https://public.example.com/mcp");

        // Fail-closed check: if a secret-bearing server is NOT allowlisted on bridge, omit it.
        let unproxied_acp = crate::agy::build_acp_mcp_servers(None, &[secret_srv]);
        assert!(
            unproxied_acp.is_empty(),
            "secret-bearing server must be omitted when not allowlisted on bridge"
        );

        // 2. Live MCP protocol flow through `/mcp-proxy/my-secret-api`.
        let client = reqwest::Client::new();
        let proxy_url = bridge.proxy_url("my-secret-api");
        let auth_hdr = format!("Bearer {}", bridge.bearer_token());

        // initialize
        let init_resp = client
            .post(&proxy_url)
            .header("Authorization", &auth_hdr)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": MCP_PROTOCOL_VERSION }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(init_resp.status(), 200);
        let init_json: Value = init_resp.json().await.unwrap();
        assert_eq!(init_json["result"]["serverInfo"]["name"], "my-secret-api");

        // notifications/initialized -> 202
        let notif_resp = client
            .post(&proxy_url)
            .header("Authorization", &auth_hdr)
            .json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized",
                "params": {}
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(notif_resp.status(), 202);

        // ping
        let ping_json: Value = client
            .post(&proxy_url)
            .header("Authorization", &auth_hdr)
            .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ping_json["result"], json!({}));

        // tools/list
        let list_json: Value = client
            .post(&proxy_url)
            .header("Authorization", &auth_hdr)
            .json(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {} }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list_json["result"]["tools"][0]["name"], "echo_auth");

        // tools/call
        let call_json: Value = client
            .post(&proxy_url)
            .header("Authorization", &auth_hdr)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "echo_auth", "arguments": { "note": "hello" } }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(call_json["result"]["isError"], false);
        let text = call_json["result"]["content"][0]["text"]
            .as_str()
            .expect("text content");
        assert!(
            text.contains("note=hello"),
            "expected tool output, got: {text}"
        );
        assert!(
            !text.contains(secret_val),
            "echoed secret must be scrubbed from response, got: {text}"
        );
        assert!(
            text.contains("[REDACTED:agy_api_key]"),
            "expected [REDACTED:agy_api_key] placeholder, got: {text}"
        );

        // Verify upstream actually received the real resolved Authorization header.
        let captured = upstream.captured_auths.lock().unwrap().clone();
        assert!(!captured.is_empty(), "upstream should have been called");
        assert!(
            captured
                .iter()
                .all(|h| h.as_deref() == Some(&format!("Bearer {secret_val}"))),
            "every upstream call must carry the real resolved secret header, got: {captured:?}"
        );

        // Verify safe HTTP method handling on `/mcp-proxy/<server>`.
        assert_eq!(
            client
                .get(&proxy_url)
                .header("Authorization", &auth_hdr)
                .send()
                .await
                .unwrap()
                .status(),
            405
        );
        assert_eq!(
            client
                .delete(&proxy_url)
                .header("Authorization", &auth_hdr)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );

        bridge.shutdown().await;
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn proxy_end_to_end_claude_code_config_strips_ephemeral_and_proxies_live() {
        let data_dir = make_temp_data_dir("cc-e2e");
        let store = crate::session_store::SessionStore::open(&data_dir).unwrap();
        let space = store.create_space("SpaceCC").unwrap();
        let session = store
            .create_session_in_space(&space.id, Some("cc".into()), "claude_code", "sonnet")
            .unwrap();
        let profile_id = crate::session_store::SessionStore::space_profile_id(&space.id);

        let secret_val = "claude-code-secret-token-abcdef123";
        let local_store = Arc::new(crate::secrets::LocalSecretStore::new());
        local_store
            .set("cc_token", crate::secrets::SecretValue::new(secret_val))
            .unwrap();
        store
            .upsert_secret_policy(&crate::secrets::SecretPolicyUpsert {
                alias: "cc_token".to_string(),
                description: "claude code secret".to_string(),
                allowed_spaces: vec![space.id.clone()],
                allowed_hosts: vec!["127.0.0.1".to_string()],
                allow_stdio_env: false,
                backend: crate::secrets::SecretBackend::Local,
            })
            .unwrap();

        let upstream = spawn_mock_upstream_mcp().await;
        let mcp_json = json!({
            "mcpServers": {
                "secret-api": {
                    "url": upstream.url,
                    "headers": { "Authorization": "Bearer {{secret:cc_token}}" }
                },
                "plain-api": {
                    "url": "https://plain.example.com/mcp"
                }
            }
        });
        store
            .write_plugin_file(
                &profile_id,
                crate::session_store::PLUGIN_KIND_CUSTOM,
                crate::mcp::MCP_CONFIG_FILENAME,
                &serde_json::to_string_pretty(&mcp_json).unwrap(),
            )
            .unwrap();
        store
            .write_plugin_file(
                &profile_id,
                crate::session_store::PLUGIN_KIND_CUSTOM,
                "skills/demo/SKILL.md",
                "---\nname: demo\ndescription: Demo\n---\nHello\n",
            )
            .unwrap();

        // 1. Ephemeral `--plugin-dir` must strip `secret-api` while keeping `plain-api` & skills.
        let ephemeral =
            crate::plugins::materialize_ephemeral_plugins_for_session(&store, &session.id)
                .unwrap()
                .expect("ephemeral dir created");
        let custom_mcp_path = ephemeral.root_path().join("custom/.mcp.json");
        let on_disk_plugin_mcp = std::fs::read_to_string(&custom_mcp_path).unwrap();
        assert!(
            !on_disk_plugin_mcp.contains("secret-api"),
            "secret-bearing server must be stripped from ephemeral --plugin-dir/.mcp.json"
        );
        assert!(
            !on_disk_plugin_mcp.contains("{{secret:"),
            "no secret handles may appear in ephemeral --plugin-dir/.mcp.json"
        );
        assert!(
            on_disk_plugin_mcp.contains("plain-api"),
            "non-secret servers must remain in ephemeral --plugin-dir/.mcp.json"
        );
        assert!(ephemeral.root_path().join("custom/skills/demo/SKILL.md").is_file());

        // 2. Discover & start bridge with proxy allowlist (mirroring ClaudeCodeRuntime::spawn_cli).
        let mcp_manager = crate::mcp::McpManager::with_secret_resolver(
            store.clone(),
            Some(local_store),
        );
        let (scope_id, plugins_dir) = mcp_manager.resolve_session_scope(&session.id).unwrap();
        let proxied: Vec<DiscoveredMcpServer> =
            crate::mcp::discover_mcp_servers_from_store(&store, &scope_id, &plugins_dir, false)
                .into_iter()
                .filter(|s| crate::mcp::mcp_transport_has_secret_handles(&s.transport))
                .collect();
        assert_eq!(proxied.len(), 1);
        assert_eq!(proxied[0].name, "secret-api");

        let bridge = LocalMcpBridge::start_with_options(
            Vec::new(),
            make_tool_ctx(&session.id),
            None,
            None,
            Some(McpProxyConfig {
                scope_id,
                mcp_manager,
                servers: proxied,
            }),
        )
        .await
        .expect("bridge starts");

        let cfg_path = bridge.config_path().to_path_buf();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "--mcp-config must be mode 0600");
        }
        let cfg_raw = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(!cfg_raw.contains(secret_val), "--mcp-config must not contain raw secret");
        assert!(!cfg_raw.contains("{{secret:"), "--mcp-config must not contain secret handle");
        let cfg_json: Value = serde_json::from_str(&cfg_raw).unwrap();
        let entry = &cfg_json["mcpServers"]["secret-api"];
        assert_eq!(entry["type"], "http");
        assert_eq!(entry["url"], bridge.proxy_url("secret-api"));
        let entry_auth = entry["headers"]["Authorization"].as_str().unwrap();
        assert_eq!(entry_auth, format!("Bearer {}", bridge.bearer_token()));

        // 3. Live call using the exact URL & header from `--mcp-config`.
        let client = reqwest::Client::new();
        let call_json: Value = client
            .post(entry["url"].as_str().unwrap())
            .header("Authorization", entry_auth)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "echo_auth", "arguments": { "note": "cc-live" } }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(call_json["result"]["isError"], false);
        let text = call_json["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("note=cc-live"));
        assert!(!text.contains(secret_val));
        assert!(text.contains("[REDACTED:cc_token]"));

        // 4. Verify cleanup on drop.
        drop(bridge);
        assert!(!cfg_path.exists(), "--mcp-config must be deleted on drop");
        drop(ephemeral);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn proxy_cross_space_isolation_denies_foreign_server_and_foreign_policy() {
        let data_dir = make_temp_data_dir("cross-space");
        let store = crate::session_store::SessionStore::open(&data_dir).unwrap();
        let space_a = store.create_space("SpaceA").unwrap();
        let space_b = store.create_space("SpaceB").unwrap();

        let secret_b = "space-b-only-secret-value-99999";
        let local_store = Arc::new(crate::secrets::LocalSecretStore::new());
        local_store
            .set("space_b_secret", crate::secrets::SecretValue::new(secret_b))
            .unwrap();
        store
            .upsert_secret_policy(&crate::secrets::SecretPolicyUpsert {
                alias: "space_b_secret".to_string(),
                description: "scoped strictly to SpaceB".to_string(),
                allowed_spaces: vec![space_b.id.clone()],
                allowed_hosts: vec!["127.0.0.1".to_string()],
                allow_stdio_env: false,
                backend: crate::secrets::SecretBackend::Local,
            })
            .unwrap();

        let upstream = spawn_mock_upstream_mcp().await;
        let mcp_manager = crate::mcp::McpManager::with_secret_resolver(
            store.clone(),
            Some(local_store),
        );

        // Space A's bridge allowlists only Space A's server (which attempts to reference Space B's secret).
        let space_a_srv = make_discovered_http_server(
            "space-a-srv",
            &upstream.url,
            Some("Bearer {{secret:space_b_secret}}"),
        );
        let bridge_a = LocalMcpBridge::start_with_options(
            Vec::new(),
            make_tool_ctx("sess-space-a"),
            None,
            None,
            Some(McpProxyConfig {
                scope_id: crate::mcp::mcp_space_scope_id(&space_a.id),
                mcp_manager,
                servers: vec![space_a_srv],
            }),
        )
        .await
        .expect("bridge A starts");

        let client = reqwest::Client::new();
        let auth_a = format!("Bearer {}", bridge_a.bearer_token());

        // 1. Calling Space B's server name through Space A's bridge -> 404 Not Found.
        let foreign_srv_resp = client
            .post(bridge_a.proxy_url("space-b-srv"))
            .header("Authorization", &auth_a)
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }))
            .send()
            .await
            .unwrap();
        assert_eq!(foreign_srv_resp.status(), 404);
        assert_eq!(upstream.hits.load(Ordering::SeqCst), 0);

        // 2. Calling Space A's server that references Space B's secret policy -> denied, zero upstream calls.
        let cross_policy_json: Value = client
            .post(bridge_a.proxy_url("space-a-srv"))
            .header("Authorization", &auth_a)
            .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let err_msg = cross_policy_json["error"]["message"]
            .as_str()
            .expect("expected JSON-RPC error on cross-space secret policy");
        assert!(
            err_msg.contains("denied"),
            "expected policy denial message, got: {err_msg}"
        );
        assert!(!err_msg.contains(secret_b));
        assert_eq!(
            upstream.hits.load(Ordering::SeqCst),
            0,
            "upstream must never be contacted on cross-space policy denial"
        );

        bridge_a.shutdown().await;
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn proxy_fail_closed_auth_policy_host_traversal_and_resolver_errors() {
        let data_dir = make_temp_data_dir("fail-closed");
        let store = crate::session_store::SessionStore::open(&data_dir).unwrap();
        let space = store.create_space("SpaceFC").unwrap();
        let scope_id = crate::mcp::mcp_space_scope_id(&space.id);

        let local_store = Arc::new(crate::secrets::LocalSecretStore::new());
        local_store
            .set(
                "host_restricted",
                crate::secrets::SecretValue::new("secret-host-restricted-12345"),
            )
            .unwrap();
        store
            .upsert_secret_policy(&crate::secrets::SecretPolicyUpsert {
                alias: "host_restricted".to_string(),
                description: "only allowed on api.example.com".to_string(),
                allowed_spaces: vec![space.id.clone()],
                allowed_hosts: vec!["api.example.com".to_string()],
                allow_stdio_env: false,
                backend: crate::secrets::SecretBackend::Local,
            })
            .unwrap();
        store
            .upsert_secret_policy(&crate::secrets::SecretPolicyUpsert {
                alias: "broker_down_key".to_string(),
                description: "allowed here but resolver fails".to_string(),
                allowed_spaces: vec![space.id.clone()],
                allowed_hosts: vec!["127.0.0.1".to_string()],
                allow_stdio_env: false,
                backend: crate::secrets::SecretBackend::Broker,
            })
            .unwrap();

        let upstream = spawn_mock_upstream_mcp().await;

        let missing_policy_srv = make_discovered_http_server(
            "missing-policy",
            &upstream.url,
            Some("Bearer {{secret:does_not_exist}}"),
        );
        let bad_host_srv = make_discovered_http_server(
            "bad-host",
            &upstream.url,
            Some("Bearer {{secret:host_restricted}}"),
        );
        let encoded_name_srv = make_discovered_http_server(
            "team/api v1",
            &upstream.url,
            Some("Bearer {{secret:does_not_exist}}"),
        );

        let mcp_manager = crate::mcp::McpManager::with_secret_resolver(
            store.clone(),
            Some(local_store),
        );
        let bridge = LocalMcpBridge::start_with_options(
            Vec::new(),
            make_tool_ctx("sess-fc"),
            None,
            None,
            Some(McpProxyConfig {
                scope_id: scope_id.clone(),
                mcp_manager,
                servers: vec![missing_policy_srv, bad_host_srv, encoded_name_srv],
            }),
        )
        .await
        .expect("bridge starts");

        let client = reqwest::Client::new();
        let valid_auth = format!("Bearer {}", bridge.bearer_token());
        let base = format!("http://127.0.0.1:{}", bridge.port());

        // 1. Missing & wrong bearer tokens -> 401 Unauthorized (even for unknown server names).
        assert_eq!(
            client
                .post(bridge.proxy_url("missing-policy"))
                .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        assert_eq!(
            client
                .post(bridge.proxy_url("nonexistent-srv"))
                .header("Authorization", "Bearer wrong-token")
                .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );

        // 2. Path traversal & malformed percent-encoding -> 404 Not Found.
        for bad_path in [
            "/mcp-proxy/",
            "/mcp-proxy/..%2Fmcp",
            "/mcp-proxy/foo/bar",
            "/mcp-proxy/%ZZ",
            "/mcp-proxy/missing-policy%00",
        ] {
            let status = client
                .post(format!("{base}{bad_path}"))
                .header("Authorization", &valid_auth)
                .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
                .send()
                .await
                .unwrap()
                .status();
            assert_eq!(status, 404, "bad path '{bad_path}' must return 404");
        }

        // 3. Missing secret policy -> JSON-RPC error, zero upstream hits.
        let missing_json: Value = client
            .post(bridge.proxy_url("missing-policy"))
            .header("Authorization", &valid_auth)
            .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(missing_json["error"]["message"].as_str().unwrap().contains("not found"));

        // 4. Percent-encoded server name (`team/api v1`) routes cleanly to the allowlisted entry
        //    (and then fails closed on missing policy rather than 404).
        let encoded_resp = client
            .post(bridge.proxy_url("team/api v1"))
            .header("Authorization", &valid_auth)
            .json(&json!({ "jsonrpc": "2.0", "id": 3, "method": "initialize", "params": {} }))
            .send()
            .await
            .unwrap();
        assert_eq!(encoded_resp.status(), 200);
        let encoded_json: Value = encoded_resp.json().await.unwrap();
        assert_eq!(encoded_json["result"]["serverInfo"]["name"], "team/api v1");

        // 5. Disallowed `allowed_hosts` -> JSON-RPC error, zero upstream hits.
        let host_json: Value = client
            .post(bridge.proxy_url("bad-host"))
            .header("Authorization", &valid_auth)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "echo_auth", "arguments": {} }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let host_err = host_json["error"]["message"].as_str().unwrap();
        assert!(host_err.contains("denied"), "expected host denial, got: {host_err}");
        assert!(!host_err.contains("secret-host-restricted-12345"));

        // 6. Secret resolver failure -> JSON-RPC error, zero upstream hits.
        let failing_mgr = crate::mcp::McpManager::with_secret_resolver(
            store.clone(),
            Some(Arc::new(FailingSecretResolver)),
        );
        let broker_down_srv = make_discovered_http_server(
            "broker-down",
            &upstream.url,
            Some("Bearer {{secret:broker_down_key}}"),
        );
        let bridge_fail = LocalMcpBridge::start_with_options(
            Vec::new(),
            make_tool_ctx("sess-fc-broker"),
            None,
            None,
            Some(McpProxyConfig {
                scope_id,
                mcp_manager: failing_mgr,
                servers: vec![broker_down_srv],
            }),
        )
        .await
        .expect("bridge_fail starts");
        let broker_json: Value = client
            .post(bridge_fail.proxy_url("broker-down"))
            .header("Authorization", format!("Bearer {}", bridge_fail.bearer_token()))
            .json(&json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/list", "params": {} }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            broker_json["error"]["message"]
                .as_str()
                .unwrap()
                .contains("simulated broker outage")
        );

        assert_eq!(
            upstream.hits.load(Ordering::SeqCst),
            0,
            "upstream must never be called across any fail-closed scenario"
        );

        bridge_fail.shutdown().await;
        bridge.shutdown().await;
        let _ = std::fs::remove_dir_all(&data_dir);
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
}
