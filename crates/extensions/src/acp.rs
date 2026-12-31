//! Agent Client Protocol (ACP) client plumbing: JSON-RPC 2.0 over a child's stdio, plus the
//! mapping from `session/update` notifications to Ti messages. Agent-specific runtimes (see
//! [`crate::agy`]) own the process lifecycle and decide how permission requests are answered.

use chrono::Utc;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use horsie_core::{ContentBlock, Message, Role, ToolCall, ToolResult, Usage, new_id};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{mpsc, oneshot};

/// ACP protocol version this client speaks.
pub const ACP_PROTOCOL_VERSION: u64 = 1;

/// JSON-RPC error from the agent (`code`, `message`).
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

/// `-32002`: unknown session (e.g. a resume id the agent no longer has).
pub const RPC_RESOURCE_NOT_FOUND: i64 = -32002;

pub type RpcResult = std::result::Result<Value, RpcError>;

/// A message the agent sent us that isn't a response: a notification (`id` is `None`) or a
/// request we must answer with [`AcpConnection::respond`].
#[derive(Debug, Clone)]
pub struct Inbound {
    pub id: Option<Value>,
    pub method: String,
    pub params: Value,
}

#[derive(Default)]
struct PendingState {
    closed: bool,
    map: HashMap<u64, oneshot::Sender<RpcResult>>,
}

type Pending = Arc<Mutex<PendingState>>;

/// Writer half of an ACP connection. Responses are routed to [`AcpConnection::request`] callers;
/// everything else arrives on the [`mpsc::UnboundedReceiver<Inbound>`] from [`AcpConnection::new`].
pub struct AcpConnection<W> {
    writer: tokio::sync::Mutex<W>,
    pending: Pending,
    next_id: AtomicU64,
}

impl<W: AsyncWrite + Unpin + Send + 'static> AcpConnection<W> {
    /// Starts reading `reader` (newline-delimited JSON-RPC) in a background task. The inbound
    /// channel closes, and pending requests fail, when the reader hits EOF.
    pub fn new<R: AsyncRead + Unpin + Send + 'static>(
        writer: W,
        reader: R,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<Inbound>) {
        let pending: Pending = Arc::new(Mutex::new(PendingState::default()));
        let (tx, rx) = mpsc::unbounded_channel();
        let reader_pending = pending.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(reader);
            let mut buf = Vec::with_capacity(8192);
            loop {
                buf.clear();
                match lines.read_until(b'\n', &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let line = String::from_utf8_lossy(&buf);
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(line) else {
                    tracing::debug!(line = %line, "ignoring non-JSON ACP line");
                    continue;
                };
                route_incoming(msg, &reader_pending, &tx);
            }
            // EOF: mark closed and fail every request still waiting for a response.
            let waiting: Vec<_> = reader_pending
                .lock()
                .map(|mut g| {
                    g.closed = true;
                    g.map.drain().collect()
                })
                .unwrap_or_default();
            for (_, sender) in waiting {
                let _ = sender.send(Err(RpcError {
                    code: -32000,
                    message: "agent process closed the connection".to_string(),
                }));
            }
        });
        (
            Arc::new(Self {
                writer: tokio::sync::Mutex::new(writer),
                pending,
                next_id: AtomicU64::new(1),
            }),
            rx,
        )
    }

    async fn write(&self, msg: &Value) -> std::io::Result<()> {
        let mut line = serde_json::to_string(msg)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        line.push('\n');
        let mut w = self.writer.lock().await;
        // Bounded: a wedged agent that stops reading must not hang the caller (and every
        // other writer queued on this lock) forever.
        crate::stdin_io::write_all_with_timeout(
            &mut *w,
            line.as_bytes(),
            crate::stdin_io::STDIN_WRITE_TIMEOUT,
        )
        .await
    }

    /// Sends a request; the returned receiver yields its response.
    pub async fn send_request(&self, method: &str, params: Value) -> oneshot::Receiver<RpcResult> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let closed_tx = match self.pending.lock() {
            Ok(mut g) => {
                if g.closed {
                    Some(tx)
                } else {
                    g.map.insert(id, tx);
                    None
                }
            }
            Err(_) => Some(tx),
        };
        if let Some(tx) = closed_tx {
            let _ = tx.send(Err(RpcError {
                code: -32000,
                message: "agent process closed the connection".to_string(),
            }));
            return rx;
        }
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(err) = self.write(&msg).await {
            if let Some(tx) = self.pending.lock().ok().and_then(|mut g| g.map.remove(&id)) {
                let _ = tx.send(Err(RpcError {
                    code: -32000,
                    message: format!("failed to write to agent: {err}"),
                }));
            }
        }
        rx
    }

    /// Sends a request and waits for its response.
    pub async fn request(&self, method: &str, params: Value) -> RpcResult {
        self.send_request(method, params)
            .await
            .await
            .unwrap_or_else(|_| {
                Err(RpcError {
                    code: -32000,
                    message: "agent process closed the connection".to_string(),
                })
            })
    }

    pub async fn notify(&self, method: &str, params: Value) -> std::io::Result<()> {
        self.write(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await
    }

    pub async fn respond(&self, id: Value, result: Value) -> std::io::Result<()> {
        self.write(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
            .await
    }

    pub async fn respond_error(&self, id: Value, code: i64, message: &str) -> std::io::Result<()> {
        self.write(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
            .await
    }
}

fn route_incoming(msg: Value, pending: &Pending, tx: &mpsc::UnboundedSender<Inbound>) {
    let method = msg.get("method").and_then(Value::as_str);
    match method {
        Some(method) => {
            let _ = tx.send(Inbound {
                id: msg.get("id").cloned().filter(|v| !v.is_null()),
                method: method.to_string(),
                params: msg.get("params").cloned().unwrap_or(Value::Null),
            });
        }
        None => {
            let Some(id) = msg.get("id").and_then(Value::as_u64) else {
                return;
            };
            let Some(sender) = pending.lock().ok().and_then(|mut g| g.map.remove(&id)) else {
                return;
            };
            let result = match msg.get("error") {
                Some(err) if !err.is_null() => Err(RpcError {
                    code: err.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                    message: err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error")
                        .to_string(),
                }),
                _ => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = sender.send(result);
        }
    }
}

/// What a `session/update` means for Ti: events to emit and messages to persist, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnOutput {
    TextDelta(String),
    ThinkingDelta(String),
    ToolCallStarted(ToolCall),
    ToolCallFinished(ToolResult),
    /// A completed message to append to the session history.
    Message(Message),
}

/// Folds one ACP turn's `session/update`s into Ti messages: streamed text and thoughts plus tool
/// calls make up an assistant message, which is flushed before the first tool result; each tool
/// result becomes its own message.
#[derive(Default)]
pub struct TurnAccumulator {
    blocks: Vec<ContentBlock>,
    started: HashSet<String>,
    finished: HashSet<String>,
    names: HashMap<String, String>,
}

impl TurnAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Handles a `session/update` notification's `update` object.
    pub fn on_update(&mut self, update: &Value) -> Vec<TurnOutput> {
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("");
        match kind {
            "agent_message_chunk" => {
                let text = content_text(update.get("content"));
                if text.is_empty() {
                    return Vec::new();
                }
                match self.blocks.last_mut() {
                    Some(ContentBlock::Text { text: t }) => t.push_str(&text),
                    _ => self.blocks.push(ContentBlock::Text { text: text.clone() }),
                }
                vec![TurnOutput::TextDelta(text)]
            }
            "agent_thought_chunk" => {
                let text = content_text(update.get("content"));
                if text.is_empty() {
                    return Vec::new();
                }
                match self.blocks.last_mut() {
                    Some(ContentBlock::Thinking { text: t, .. }) => t.push_str(&text),
                    _ => self.blocks.push(ContentBlock::Thinking {
                        text: text.clone(),
                        signature: None,
                    }),
                }
                vec![TurnOutput::ThinkingDelta(text)]
            }
            "tool_call" | "tool_call_update" => self.on_tool_update(update),
            _ => Vec::new(),
        }
    }

    fn on_tool_update(&mut self, update: &Value) -> Vec<TurnOutput> {
        let Some(id) = update.get("toolCallId").and_then(Value::as_str) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some(name) = tool_name(update) {
            self.names.insert(id.to_string(), name);
        }
        if !self.started.contains(id) {
            // Wait for the call itself before announcing it: a bare status update carries no input.
            if update.get("sessionUpdate").and_then(Value::as_str) == Some("tool_call")
                || update.get("rawInput").is_some()
            {
                self.started.insert(id.to_string());
                let call = ToolCall {
                    id: id.to_string(),
                    name: self
                        .names
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| "tool".to_string()),
                    arguments: update
                        .get("rawInput")
                        .cloned()
                        .unwrap_or_else(|| json!({})),
                    provider_meta: BTreeMap::new(),
                };
                self.blocks.push(ContentBlock::ToolCall(call.clone()));
                out.push(TurnOutput::ToolCallStarted(call));
            }
        }
        let status = update.get("status").and_then(Value::as_str).unwrap_or("");
        if matches!(status, "completed" | "failed")
            && self.started.contains(id)
            && self.finished.insert(id.to_string())
        {
            if let Some(msg) = self.flush(None) {
                out.push(TurnOutput::Message(msg));
            }
            let result = ToolResult {
                tool_call_id: id.to_string(),
                tool_name: self
                    .names
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| "tool".to_string()),
                content: vec![ContentBlock::Text {
                    text: tool_output_text(update),
                }],
                is_error: status == "failed",
            };
            out.push(TurnOutput::ToolCallFinished(result.clone()));
            out.push(TurnOutput::Message(Message::tool_result(result)));
        }
        out
    }

    /// Tool calls that started but never finished (e.g. the turn was cancelled).
    pub fn unfinished_tool_calls(&self) -> Vec<String> {
        self.started
            .iter()
            .filter(|id| !self.finished.contains(*id))
            .cloned()
            .collect()
    }

    /// Number of tool calls currently in flight (started and not yet finished).
    pub fn in_flight_tool_call_count(&self) -> usize {
        self.started
            .iter()
            .filter(|id| !self.finished.contains(*id))
            .count()
    }

    /// Closes the pending assistant message, if any.
    pub fn flush(&mut self, usage: Option<Usage>) -> Option<Message> {
        if self.blocks.is_empty() {
            return None;
        }
        Some(Message {
            id: new_id(),
            role: Role::Assistant,
            content: std::mem::take(&mut self.blocks),
            created_at: Utc::now(),
            usage,
            stop_reason: None,
            provider_meta: BTreeMap::new(),
            origin: None,
        })
    }
}

fn tool_name(update: &Value) -> Option<String> {
    // `name` is an agy extension; `title` and `kind` are standard ACP.
    ["name", "title", "kind"]
        .iter()
        .filter_map(|k| update.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::Object(o)) if o.get("type").and_then(Value::as_str) == Some("text") => o
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

fn tool_output_text(update: &Value) -> String {
    match update.get("rawOutput") {
        Some(Value::String(s)) => return s.clone(),
        Some(Value::Null) | None => {}
        Some(other) => {
            if let Some(out) = other.get("output").and_then(Value::as_str) {
                return out.to_string();
            }
            return other.to_string();
        }
    }
    // Standard ACP: `content: [{type: "content", content: {type: "text", text}}]`.
    update
        .get("content")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("content"))
                .map(|c| content_text(Some(c)))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// Parses `usage` from a `session/prompt` response.
pub fn parse_prompt_usage(result: &Value) -> Option<Usage> {
    let u = result.get("usage")?;
    let get = |k: &str| u.get(k).and_then(Value::as_u64);
    let usage = Usage {
        input_tokens: get("inputTokens").unwrap_or(0),
        output_tokens: get("outputTokens").unwrap_or(0),
        cache_read_tokens: get("cachedReadTokens").filter(|v| *v > 0),
        cache_write_tokens: get("cachedWriteTokens").filter(|v| *v > 0),
    };
    if usage.is_empty() { None } else { Some(usage) }
}

/// Builds `session/prompt` content blocks from Ti user messages.
pub fn prompt_blocks(messages: &[Message]) -> Vec<Value> {
    let mut blocks = Vec::new();
    for msg in messages {
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } if !text.is_empty() => {
                    blocks.push(json!({"type": "text", "text": text}));
                }
                ContentBlock::Image(img) if !img.data_base64.is_empty() => {
                    blocks.push(json!({
                        "type": "image",
                        "mimeType": img.media_type,
                        "data": img.data_base64,
                    }));
                }
                ContentBlock::File(f) => {
                    let note = match f.source_path.as_deref() {
                        Some(p) => format!("[Attached file: {} ({})]", f.filename, p.display()),
                        None => format!("[Attached file: {}]", f.filename),
                    };
                    blocks.push(json!({"type": "text", "text": note}));
                }
                _ => {}
            }
        }
    }
    blocks
}

/// Picks the option id for allowing or rejecting a `session/request_permission`.
pub fn pick_permission_option(params: &Value, allow: bool, for_session: bool) -> Option<String> {
    let options = params.get("options")?.as_array()?;
    let kinds: &[&str] = match (allow, for_session) {
        (true, true) => &["allow_always", "allow_once"],
        (true, false) => &["allow_once", "allow_always"],
        (false, _) => &["reject_once", "reject_always"],
    };
    kinds.iter().find_map(|kind| {
        options
            .iter()
            .find(|o| o.get("kind").and_then(Value::as_str) == Some(kind))
            .and_then(|o| o.get("optionId").and_then(Value::as_str))
            .map(str::to_string)
    })
}

/// `session/request_permission` result selecting `option_id`, or `cancelled` without one.
pub fn permission_outcome(option_id: Option<String>) -> Value {
    match option_id {
        Some(id) => json!({"outcome": {"outcome": "selected", "optionId": id}}),
        None => json!({"outcome": {"outcome": "cancelled"}}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn accumulator_streams_text_and_tools_into_messages() {
        let mut acc = TurnAccumulator::new();
        let out = acc.on_update(&json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hmm"}}));
        assert_eq!(out, vec![TurnOutput::ThinkingDelta("hmm".into())]);
        acc.on_update(&json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Hel"}}));
        acc.on_update(&json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "lo"}}));
        let out = acc.on_update(&json!({"sessionUpdate": "tool_call", "toolCallId": "c1", "name": "run_command",
            "title": "ls", "status": "pending", "rawInput": {"CommandLine": "ls"}}));
        assert!(matches!(&out[0], TurnOutput::ToolCallStarted(c) if c.name == "run_command" && c.arguments["CommandLine"] == "ls"));
        assert!(acc.on_update(&json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "in_progress"})).is_empty());
        let out = acc.on_update(&json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed",
            "rawOutput": {"output": "a.txt", "exit_code": 0}}));
        assert_eq!(out.len(), 3);
        let TurnOutput::Message(assistant) = &out[0] else {
            panic!("{out:?}")
        };
        assert_eq!(assistant.role, Role::Assistant);
        assert_eq!(assistant.content.len(), 3);
        assert!(matches!(&assistant.content[1], ContentBlock::Text { text } if text == "Hello"));
        let TurnOutput::ToolCallFinished(res) = &out[1] else {
            panic!()
        };
        assert_eq!(res.tool_name, "run_command");
        assert!(!res.is_error);
        assert!(matches!(&res.content[0], ContentBlock::Text { text } if text == "a.txt"));
        assert!(acc.flush(None).is_none());
        assert!(acc.unfinished_tool_calls().is_empty());
    }

    #[test]
    fn accumulator_handles_failed_call_and_content_output() {
        let mut acc = TurnAccumulator::new();
        let out = acc.on_update(&json!({"sessionUpdate": "tool_call", "toolCallId": "c2", "name": "mcp_ti_space_issues",
            "status": "failed", "rawInput": {"action": "list"},
            "content": [{"type": "content", "content": {"type": "text", "text": "denied"}}]}));
        assert_eq!(out.len(), 4);
        let TurnOutput::ToolCallFinished(res) = &out[2] else {
            panic!("{out:?}")
        };
        assert!(res.is_error);
        assert!(matches!(&res.content[0], ContentBlock::Text { text } if text == "denied"));
    }

    #[test]
    fn permission_options_and_usage() {
        let params = json!({"options": [{"optionId": "allow", "kind": "allow_once"}, {"optionId": "deny", "kind": "reject_once"}]});
        assert_eq!(pick_permission_option(&params, true, false).as_deref(), Some("allow"));
        assert_eq!(pick_permission_option(&params, true, true).as_deref(), Some("allow"));
        assert_eq!(pick_permission_option(&params, false, false).as_deref(), Some("deny"));
        assert_eq!(permission_outcome(None)["outcome"]["outcome"], "cancelled");
        let usage = parse_prompt_usage(&json!({"stopReason": "end_turn", "usage": {"inputTokens": 10, "outputTokens": 2, "cachedReadTokens": 5, "cachedWriteTokens": 0}})).unwrap();
        assert_eq!(
            (usage.input_tokens, usage.output_tokens, usage.cache_read_tokens, usage.cache_write_tokens),
            (10, 2, Some(5), None)
        );
        assert!(parse_prompt_usage(&json!({"stopReason": "end_turn"})).is_none());
    }

    #[tokio::test]
    async fn connection_routes_responses_and_inbound_requests() {
        let (client_side, agent_side) = tokio::io::duplex(1 << 16);
        let (client_read, client_write) = tokio::io::split(client_side);
        let (agent_read, mut agent_write) = tokio::io::split(agent_side);
        let (conn, mut inbound) = AcpConnection::new(client_write, client_read);

        let pending = conn.send_request("initialize", json!({})).await;
        let mut agent_lines = BufReader::new(agent_read).lines();
        let req: Value = serde_json::from_str(&agent_lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(req["method"], "initialize");
        let id = req["id"].clone();
        agent_write
            .write_all(
                format!(
                    "{}\n{}\n",
                    json!({"jsonrpc": "2.0", "method": "session/request_permission", "id": 7, "params": {"x": 1}}),
                    json!({"jsonrpc": "2.0", "id": id, "result": {"ok": true}})
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        assert_eq!(pending.await.unwrap().unwrap()["ok"], true);
        let inb = inbound.recv().await.unwrap();
        assert_eq!((inb.method.as_str(), inb.id.clone()), ("session/request_permission", Some(json!(7))));
        conn.respond(json!(7), json!({"done": true})).await.unwrap();
        let resp: Value = serde_json::from_str(&agent_lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(resp["id"], 7);

        let pending = conn.send_request("session/prompt", json!({})).await;
        drop(agent_write);
        drop(agent_lines);
        let err = pending.await.unwrap().unwrap_err();
        assert_eq!(err.code, -32000);
    }

    #[tokio::test]
    async fn send_request_after_eof_fails_immediately() {
        let (client_side, agent_side) = tokio::io::duplex(1 << 12);
        let (client_read, client_write) = tokio::io::split(client_side);
        let (conn, mut inbound) = AcpConnection::new(client_write, client_read);

        // Close the agent side and wait for the reader task to observe EOF.
        drop(agent_side);
        assert!(inbound.recv().await.is_none());

        let rx = conn.send_request("session/prompt", json!({})).await;
        let err = tokio::time::timeout(std::time::Duration::from_millis(200), rx)
            .await
            .expect("send_request after EOF must not hang")
            .expect("channel should carry RpcError")
            .unwrap_err();
        assert_eq!(err.code, -32000);
        assert!(err.message.contains("closed the connection"));
    }
}
