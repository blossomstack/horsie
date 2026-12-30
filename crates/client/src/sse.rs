use crate::transport::{ClientTransport, TransportRequest, TransportStreamResponse};
use futures::StreamExt;
use horsie_api::events::ServerEvent;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Connection state of a [`EventSubscription`] SSE stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Connected,
    Reconnecting { attempt: u32, reason: String },
    Disconnected { reason: String },
}

/// Item emitted by [`crate::TiClient::subscribe_events`].
#[derive(Debug, Clone)]
pub enum StreamItem {
    State(ConnectionState),
    Event(ServerEvent),
}

/// Handle to an active auto-reconnecting SSE event subscription.
///
/// Dropping this handle cancels the background SSE task cleanly.
pub struct EventSubscription {
    rx: mpsc::UnboundedReceiver<StreamItem>,
    cancel: CancellationToken,
}

impl EventSubscription {
    pub(crate) fn new(
        rx: mpsc::UnboundedReceiver<StreamItem>,
        cancel: CancellationToken,
    ) -> Self {
        Self { rx, cancel }
    }

    /// Receive the next state change or [`ServerEvent`], or `None` once closed.
    pub async fn recv(&mut self) -> Option<StreamItem> {
        self.rx.recv().await
    }

    /// Try to receive without awaiting.
    pub fn try_recv(&mut self) -> Result<StreamItem, mpsc::error::TryRecvError> {
        self.rx.try_recv()
    }

    /// Split into the raw receiver and cancellation token.
    pub fn into_parts(self) -> (mpsc::UnboundedReceiver<StreamItem>, CancellationToken) {
        let cancel = self.cancel.clone();
        // Prevent Drop from cancelling immediately by replacing with a fresh uncancelled token.
        let mut this = std::mem::ManuallyDrop::new(self);
        // SAFETY: `this.rx` is moved out once and `this` is never dropped.
        let rx = unsafe { std::ptr::read(&this.rx) };
        unsafe { std::ptr::drop_in_place(&mut this.cancel) };
        (rx, cancel)
    }

    /// Explicitly cancel the background SSE loop.
    pub fn close(&self) {
        self.cancel.cancel();
    }
}

impl Drop for EventSubscription {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Incremental parser for `text/event-stream` byte chunks.
#[derive(Default)]
pub(crate) struct SseParser {
    buffer: String,
    data_lines: Vec<String>,
}

impl SseParser {
    /// Push a chunk of UTF-8 bytes and return all complete `data:` payloads.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        let chunk = String::from_utf8_lossy(bytes);
        self.buffer.push_str(&chunk);

        let mut frames = Vec::new();
        while let Some(newline_pos) = self.buffer.find('\n') {
            let mut line = self.buffer[..newline_pos].to_string();
            self.buffer.drain(..=newline_pos);
            if line.ends_with('\r') {
                line.pop();
            }

            if line.is_empty() {
                if !self.data_lines.is_empty() {
                    frames.push(self.data_lines.join("\n"));
                    self.data_lines.clear();
                }
                continue;
            }

            if line.starts_with(':') {
                // SSE comment / keep-alive
                continue;
            }

            if let Some(rest) = line.strip_prefix("data:") {
                let value = rest.strip_prefix(' ').unwrap_or(rest);
                self.data_lines.push(value.to_string());
            }
        }
        frames
    }
}

fn backoff_duration(attempt: u32) -> Duration {
    // 200ms, 400ms, 800ms, 1.6s, 3.2s, capped at 5s
    let shift = attempt.saturating_sub(1).min(5);
    let ms = 200u64.saturating_mul(1u64 << shift).min(5_000);
    Duration::from_millis(ms)
}

pub(crate) enum SseTarget {
    Http(reqwest::Url),
    InProcess(String),
}

async fn open_sse_stream(
    transport: &ClientTransport,
    target: &SseTarget,
) -> Result<TransportStreamResponse, String> {
    match (transport, target) {
        (
            ClientTransport::Http {
                client, token, ..
            },
            SseTarget::Http(url),
        ) => {
            let mut req = client
                .get(url.clone())
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .header(reqwest::header::CACHE_CONTROL, "no-cache");
            if let Some(tok) = token {
                req = req.bearer_auth(tok);
            }
            let resp = req.send().await.map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            let headers = resp
                .headers()
                .iter()
                .filter_map(|(k, v)| {
                    v.to_str()
                        .ok()
                        .map(|vs| (k.as_str().to_string(), vs.to_string()))
                })
                .collect();
            let body = resp
                .bytes_stream()
                .map(|chunk| chunk.map(|b| b.to_vec()).map_err(|e| e.to_string()))
                .boxed();
            Ok(TransportStreamResponse {
                status,
                headers,
                body,
            })
        }
        (
            ClientTransport::InProcess { transport, token },
            SseTarget::InProcess(path_and_query),
        ) => {
            let mut headers = vec![
                ("accept".to_string(), "text/event-stream".to_string()),
                ("cache-control".to_string(), "no-cache".to_string()),
            ];
            if let Some(tok) = token {
                headers.push(("authorization".to_string(), format!("Bearer {tok}")));
            }
            let req = TransportRequest {
                method: "GET".to_string(),
                path_and_query: path_and_query.clone(),
                headers,
                body: Vec::new(),
            };
            transport.send_stream(req).await
        }
        _ => Err("mismatched SSE transport and target".to_string()),
    }
}

pub(crate) async fn run_sse_loop(
    transport: ClientTransport,
    target: SseTarget,
    tx: mpsc::UnboundedSender<StreamItem>,
    cancel: CancellationToken,
) {
    let mut attempt: u32 = 0;

    loop {
        if cancel.is_cancelled() || tx.is_closed() {
            let _ = tx.send(StreamItem::State(ConnectionState::Disconnected {
                reason: "cancelled".to_string(),
            }));
            return;
        }

        let response = tokio::select! {
            _ = cancel.cancelled() => {
                let _ = tx.send(StreamItem::State(ConnectionState::Disconnected {
                    reason: "cancelled".to_string(),
                }));
                return;
            }
            res = open_sse_stream(&transport, &target) => res,
        };

        let resp = match response {
            Ok(resp) => resp,
            Err(err) => {
                attempt = attempt.saturating_add(1);
                let reason = format!("connection error: {err}");
                if tx
                    .send(StreamItem::State(ConnectionState::Reconnecting {
                        attempt,
                        reason,
                    }))
                    .is_err()
                {
                    return;
                }
                if !wait_or_cancel(backoff_duration(attempt), &cancel).await {
                    let _ = tx.send(StreamItem::State(ConnectionState::Disconnected {
                        reason: "cancelled".to_string(),
                    }));
                    return;
                }
                continue;
            }
        };

        let status = resp.status;
        if status == 401 || status == 403 {
            let _ = tx.send(StreamItem::State(ConnectionState::Disconnected {
                reason: format!("authentication failed (HTTP {status})"),
            }));
            return;
        }

        if !resp.is_success() {
            attempt = attempt.saturating_add(1);
            let reason = format!("server returned HTTP {status}");
            if tx
                .send(StreamItem::State(ConnectionState::Reconnecting {
                    attempt,
                    reason,
                }))
                .is_err()
            {
                return;
            }
            if !wait_or_cancel(backoff_duration(attempt), &cancel).await {
                let _ = tx.send(StreamItem::State(ConnectionState::Disconnected {
                    reason: "cancelled".to_string(),
                }));
                return;
            }
            continue;
        }

        // Connected!
        attempt = 0;
        if tx
            .send(StreamItem::State(ConnectionState::Connected))
            .is_err()
        {
            return;
        }

        let mut parser = SseParser::default();
        let mut bytes_stream = resp.body;
        let disconnect_reason: String;

        loop {
            let next_chunk = tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = tx.send(StreamItem::State(ConnectionState::Disconnected {
                        reason: "cancelled".to_string(),
                    }));
                    return;
                }
                chunk = bytes_stream.next() => chunk,
            };

            match next_chunk {
                Some(Ok(bytes)) => {
                    for payload in parser.push(&bytes) {
                        match serde_json::from_str::<ServerEvent>(&payload) {
                            Ok(event) => {
                                if tx.send(StreamItem::Event(event)).is_err() {
                                    return;
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    payload = %payload,
                                    "failed to decode SSE ServerEvent"
                                );
                            }
                        }
                    }
                }
                Some(Err(err)) => {
                    disconnect_reason = format!("stream read error: {err}");
                    break;
                }
                None => {
                    disconnect_reason = "server closed event stream".to_string();
                    break;
                }
            }
        }

        attempt = attempt.saturating_add(1);
        if tx
            .send(StreamItem::State(ConnectionState::Reconnecting {
                attempt,
                reason: disconnect_reason,
            }))
            .is_err()
        {
            return;
        }
        if !wait_or_cancel(backoff_duration(attempt), &cancel).await {
            let _ = tx.send(StreamItem::State(ConnectionState::Disconnected {
                reason: "cancelled".to_string(),
            }));
            return;
        }
    }
}

async fn wait_or_cancel(duration: Duration, cancel: &CancellationToken) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(duration) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_handles_partial_chunks_crlf_comments_and_multiline_data() {
        let mut parser = SseParser::default();
        assert!(parser.push(b": keep-alive\n\n").is_empty());

        let frames1 = parser.push(b"data: {\"a\":1}\r\n\r\ndata: line1\n");
        assert_eq!(frames1, vec![r#"{"a":1}"#]);

        let frames2 = parser.push(b"data: line2\n\n");
        assert_eq!(frames2, vec!["line1\nline2"]);
    }
}
