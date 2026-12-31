//! Bounded writes to a child process's stdin.
//!
//! A CLI that stops reading its stdin (wedged, or busy and not draining input) lets the pipe
//! buffer fill up, and then an unbounded `write_all` blocks forever. Such a write sits outside
//! the turn's cancel `select!`, so the whole turn hangs and can't even be interrupted. Every
//! write here gives up after a timeout instead, and the caller treats it like a broken pipe.

use serde_json::Value;
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};

/// How long one line may take to be accepted by the child's stdin.
pub const STDIN_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Writes `payload` as one JSON line and flushes, failing with `TimedOut` after
/// [`STDIN_WRITE_TIMEOUT`].
pub async fn write_json_line<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &Value,
) -> std::io::Result<()> {
    write_json_line_with_timeout(writer, payload, STDIN_WRITE_TIMEOUT).await
}

/// [`write_json_line`] with an explicit timeout.
pub async fn write_json_line_with_timeout<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &Value,
    timeout: Duration,
) -> std::io::Result<()> {
    let mut line = serde_json::to_string(payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    write_all_with_timeout(writer, line.as_bytes(), timeout).await
}

/// `write_all` + `flush`, failing with `TimedOut` after `timeout`.
pub async fn write_all_with_timeout<W: AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
    timeout: Duration,
) -> std::io::Result<()> {
    let write = async {
        writer.write_all(bytes).await?;
        writer.flush().await
    };
    match tokio::time::timeout(timeout, write).await {
        Ok(res) => res,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "child stdin did not accept input within {}s",
                timeout.as_secs_f32()
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn write_times_out_when_the_reader_never_drains() {
        // A 64-byte pipe nobody reads: the second write can never complete.
        let (mut writer, _reader) = tokio::io::duplex(64);
        let big = json!({ "data": "x".repeat(1024) });
        let started = tokio::time::Instant::now();
        let err = write_json_line_with_timeout(&mut writer, &big, Duration::from_millis(100))
            .await
            .expect_err("write must time out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn write_succeeds_when_drained() {
        let (mut writer, mut reader) = tokio::io::duplex(4096);
        write_json_line(&mut writer, &json!({"a": 1}))
            .await
            .unwrap();
        let mut buf = vec![0u8; 16];
        let n = tokio::io::AsyncReadExt::read(&mut reader, &mut buf)
            .await
            .unwrap();
        assert_eq!(&buf[..n], b"{\"a\":1}\n");
    }
}
