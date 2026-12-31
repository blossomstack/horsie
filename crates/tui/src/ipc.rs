use crate::protocol::{IpcRequest, IpcResponse};
use anyhow::{Context, Result};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// Envelope delivered from the Unix socket server to the TUI main loop.
pub struct IncomingIpc {
    pub request: IpcRequest,
    pub reply: oneshot::Sender<IpcResponse>,
}

/// Handle to the running IPC listener; removes the socket file on drop.
pub struct IpcServerHandle {
    socket_path: PathBuf,
    cancel: CancellationToken,
}

impl Drop for IpcServerHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

/// Starts a newline-delimited JSON Unix domain socket server for launchers & `horsie-ctl`.
pub fn start_ipc_server(
    socket_path: PathBuf,
    tx: mpsc::UnboundedSender<IncomingIpc>,
) -> Result<IpcServerHandle> {
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create parent dir for {}", socket_path.display()))?;
    }
    if socket_path.exists() {
        let _ = std::fs::remove_file(&socket_path);
    }

    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("bind Unix socket at {}", socket_path.display()))?;
    let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));

    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();

    tokio::spawn(async move {
        loop {
            let accept = tokio::select! {
                _ = task_cancel.cancelled() => break,
                res = listener.accept() => res,
            };

            let (stream, _) = match accept {
                Ok(pair) => pair,
                Err(err) => {
                    tracing::warn!(error = %err, "IPC accept error");
                    continue;
                }
            };

            let tx_conn = tx.clone();
            tokio::spawn(async move {
                if let Err(err) = handle_connection(stream, tx_conn).await {
                    tracing::debug!(error = %err, "IPC connection closed");
                }
            });
        }
    });

    Ok(IpcServerHandle {
        socket_path,
        cancel,
    })
}

async fn handle_connection(
    stream: UnixStream,
    tx: mpsc::UnboundedSender<IncomingIpc>,
) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<IpcRequest>(trimmed) {
            Ok(request) => {
                let (reply_tx, reply_rx) = oneshot::channel();
                if tx
                    .send(IncomingIpc {
                        request,
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    IpcResponse::Error {
                        message: "horsie-tui is shutting down".to_string(),
                    }
                } else {
                    reply_rx.await.unwrap_or_else(|_| IpcResponse::Error {
                        message: "horsie-tui dropped IPC reply".to_string(),
                    })
                }
            }
            Err(err) => IpcResponse::Error {
                message: format!("invalid IPC request: {err}"),
            },
        };

        let mut encoded = serde_json::to_string(&response)?;
        encoded.push('\n');
        writer.write_all(encoded.as_bytes()).await?;
        writer.flush().await?;
    }

    Ok(())
}

/// Sends a single IPC request to a running `horsie-tui` instance and waits for the response.
pub async fn send_ipc_request(socket_path: &Path, request: &IpcRequest) -> Result<IpcResponse> {
    let stream = UnixStream::connect(socket_path).await.with_context(|| {
        format!(
            "could not connect to horsie-tui socket at {} (is horsie-tui running?)",
            socket_path.display()
        )
    })?;

    let (reader, mut writer) = stream.into_split();
    let mut encoded = serde_json::to_string(request)?;
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).await?;
    writer.flush().await?;

    let mut line = String::new();
    let mut buf_reader = BufReader::new(reader);
    buf_reader.read_line(&mut line).await?;
    if line.trim().is_empty() {
        anyhow::bail!("horsie-tui closed connection without sending a response");
    }
    let resp: IpcResponse = serde_json::from_str(line.trim())
        .with_context(|| format!("failed to decode IPC response: {line}"))?;
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::AppCommand;

    #[tokio::test]
    async fn ipc_roundtrip_ping_and_command() {
        let dir = std::env::temp_dir().join(format!("horsie-tui-ipc-test-{}", std::process::id()));
        let sock = dir.join("test.sock");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _server = start_ipc_server(sock.clone(), tx).expect("start ipc");

        let handler = tokio::spawn(async move {
            while let Some(inc) = rx.recv().await {
                let resp = match inc.request {
                    IpcRequest::Ping => IpcResponse::Pong,
                    IpcRequest::Command {
                        command: AppCommand::ShowSpaces,
                    } => IpcResponse::Pong,
                    _ => IpcResponse::Error {
                        message: "unexpected".into(),
                    },
                };
                let _ = inc.reply.send(resp);
            }
        });

        let pong = send_ipc_request(&sock, &IpcRequest::Ping)
            .await
            .expect("ping");
        assert!(matches!(pong, IpcResponse::Pong));

        let cmd = send_ipc_request(
            &sock,
            &IpcRequest::Command {
                command: AppCommand::ShowSpaces,
            },
        )
        .await
        .expect("cmd");
        assert!(matches!(cmd, IpcResponse::Pong));

        handler.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
