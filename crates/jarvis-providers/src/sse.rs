use futures::{Stream, StreamExt};
use jarvis_core::{AgentError, Result};
use std::pin::Pin;

#[derive(Debug, Clone)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Converts a byte stream into parsed Server-Sent Events (`data:` / `event:`),
/// buffering raw bytes until line boundaries so multi-byte UTF-8 characters are never split.
pub fn parse_sse_stream<S, B>(byte_stream: S) -> Pin<Box<dyn Stream<Item = Result<SseEvent>> + Send>>
where
    B: AsRef<[u8]> + Send + 'static,
    S: Stream<Item = std::result::Result<B, reqwest::Error>> + Send + 'static,
{
    let stream = futures::stream::unfold(
        (
            Box::pin(byte_stream),
            Vec::<u8>::new(),
            None::<String>,
            Vec::<String>::new(),
        ),
        |(mut inner, mut buf, mut current_event, mut data_lines)| async move {
            loop {
                if let Some(newline_pos) = buf.iter().position(|&b| b == b'\n') {
                    let mut raw_line: Vec<u8> = buf.drain(..=newline_pos).collect();
                    raw_line.pop(); // remove '\n'
                    if raw_line.last() == Some(&b'\r') {
                        raw_line.pop();
                    }
                    let line = String::from_utf8_lossy(&raw_line).into_owned();

                    if line.is_empty() {
                        if !data_lines.is_empty() {
                            let data = data_lines.join("\n");
                            data_lines.clear();
                            let event = current_event.take();
                            return Some((
                                Ok(SseEvent { event, data }),
                                (inner, buf, current_event, data_lines),
                            ));
                        }
                        current_event = None;
                        continue;
                    }

                    if line.starts_with(':') {
                        continue;
                    }

                    if let Some(rest) = line.strip_prefix("event:") {
                        current_event = Some(rest.trim().to_string());
                    } else if let Some(rest) = line.strip_prefix("data:") {
                        let value = rest.strip_prefix(' ').unwrap_or(rest);
                        data_lines.push(value.to_string());
                    }
                    continue;
                }

                match inner.next().await {
                    Some(Ok(bytes)) => {
                        buf.extend_from_slice(bytes.as_ref());
                    }
                    Some(Err(err)) => {
                        return Some((
                            Err(AgentError::Provider(format!("SSE stream error: {err}"))),
                            (inner, buf, current_event, data_lines),
                        ));
                    }
                    None => {
                        if !buf.is_empty() {
                            let line = String::from_utf8_lossy(&buf).into_owned();
                            buf.clear();
                            if let Some(rest) = line.strip_prefix("data:") {
                                let value = rest.strip_prefix(' ').unwrap_or(rest);
                                data_lines.push(value.to_string());
                            }
                        }
                        if !data_lines.is_empty() {
                            let data = data_lines.join("\n");
                            data_lines.clear();
                            let event = current_event.take();
                            return Some((
                                Ok(SseEvent { event, data }),
                                (inner, buf, current_event, data_lines),
                            ));
                        }
                        return None;
                    }
                }
            }
        },
    );

    Box::pin(stream)
}
