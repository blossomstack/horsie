use async_trait::async_trait;
use horsie_core::{
    AgentError, ContentBlock, ModelCapabilities, ModelEventStream, ModelInfo, ModelProvider,
    ModelRequest, ModelStreamEvent, Result, Role, StopReason, new_id,
};
use serde_json::json;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Local zero-config demo provider so Ti Agent can be tested immediately without API keys.
/// Exercises streaming thoughts, grouped tool calls, `ask_user` questions, attachments, and interrupts.
pub struct DemoProvider;

impl DemoProvider {
    pub fn new() -> Self {
        Self
    }
}

impl Default for DemoProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ModelProvider for DemoProvider {
    fn id(&self) -> &str {
        "demo"
    }

    fn name(&self) -> &str {
        "Demo (Local Offline)"
    }

    fn models(&self) -> Vec<ModelInfo> {
        vec![ModelInfo {
            id: "ti-demo-v1".to_string(),
            name: "Ti Agent Demo v1".to_string(),
            provider_id: "demo".to_string(),
            context_window: Some(32_000),
            capabilities: ModelCapabilities::default(),
        }]
    }

    async fn stream(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelEventStream> {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<ModelStreamEvent>>(64);

        let last_msg = request.messages.last().cloned();
        let last_is_tool = last_msg
            .as_ref()
            .map(|m| m.role == Role::Tool)
            .unwrap_or(false);

        // Collect the trailing run of consecutive user messages (if any) so batched
        // queued user messages are all visible in a single turn.
        let mut trailing_user_msgs = Vec::new();
        for msg in request.messages.iter().rev() {
            if msg.role == Role::User {
                trailing_user_msgs.push(msg.clone());
            } else if !trailing_user_msgs.is_empty() {
                break;
            }
        }
        trailing_user_msgs.reverse();

        let prompt_lower = trailing_user_msgs
            .iter()
            .map(|m| m.plain_text().to_lowercase())
            .collect::<Vec<_>>()
            .join("\n");

        let attachment_summary: Vec<String> = trailing_user_msgs
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|block| match block {
                ContentBlock::Image(img) => Some(format!(
                    "image `{}` ({})",
                    img.filename.as_deref().unwrap_or("unnamed"),
                    img.media_type
                )),
                ContentBlock::File(f) => Some(format!(
                    "file `{}` ({} bytes)",
                    f.filename, f.size_bytes
                )),
                _ => None,
            })
            .collect();

        tokio::spawn(async move {
            let send = |ev: ModelStreamEvent| {
                let tx = tx.clone();
                async move { tx.send(Ok(ev)).await.is_ok() }
            };

            // If we just received a tool result, summarize it and finish.
            if last_is_tool {
                let tool_summary = last_msg
                    .as_ref()
                    .and_then(|m| m.content.first())
                    .and_then(|b| match b {
                        ContentBlock::ToolResult(r) => Some((r.tool_name.clone(), r.text_summary())),
                        _ => None,
                    });

                let _ = send(ModelStreamEvent::ThinkingDelta(
                    "Reviewing the tool output and preparing a concise response.\n".to_string(),
                ))
                .await;
                if sleep_or_cancel(Duration::from_millis(180), &cancel).await.is_err() {
                    let _ = tx.send(Err(AgentError::Interrupted)).await;
                    return;
                }

                let reply = match tool_summary {
                    Some((name, text)) => {
                        let preview: String = text.chars().take(600).collect();
                        format!(
                            "Completed `{name}`.\n\nResult summary:\n```\n{preview}\n```\n\n\
                            Tip: Click the collapsed thought/tool group above to inspect the full reasoning and tool call details."
                        )
                    }
                    None => "Tool completed.".to_string(),
                };

                let chars: Vec<char> = reply.chars().collect();
                for chunk in chars.chunks(24) {
                    if sleep_or_cancel(Duration::from_millis(15), &cancel).await.is_err() {
                        let _ = tx.send(Err(AgentError::Interrupted)).await;
                        return;
                    }
                    let text: String = chunk.iter().collect();
                    let _ = send(ModelStreamEvent::TextDelta(text)).await;
                }

                let _ = send(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                })
                .await;
                return;
            }

            // Stream a short thinking trace first.
            let thoughts = [
                "Analyzing the user's request... ",
                "Checking available tools and workspace context. ",
                "Deciding the best next action.\n",
            ];
            for t in thoughts {
                if sleep_or_cancel(Duration::from_millis(140), &cancel).await.is_err() {
                    let _ = tx.send(Err(AgentError::Interrupted)).await;
                    return;
                }
                let _ = send(ModelStreamEvent::ThinkingDelta(t.to_string())).await;
            }

            // Interactive question demo
            if prompt_lower.contains("question") || prompt_lower.contains("ask") {
                let id = format!("call_{}", new_id());
                let _ = send(ModelStreamEvent::ToolCallStart {
                    id: id.clone(),
                    name: "ask_user".to_string(),
                })
                .await;
                let args = json!({
                    "prompt": "### Choose an implementation strategy\n\nPlease pick the **preferred** direction (*you can change this later*):\n\n1. Review the `Cargo.toml` dependencies\n2. Decide on the rollout scope:\n   - **Minimal** for quick iteration\n   - **Full** for production tooling\n\n```rust\nlet mode = Mode::Minimal;\n```",
                    "options": [
                        { "id": "minimal", "label": "Minimal prototype", "description": "Keep **dependencies** small and iterate fast with `cargo check`." },
                        { "id": "full", "label": "Full-featured", "description": "Include extra *tooling*, CI checks, and `release` configuration." }
                    ],
                    "allow_multiple": false,
                    "allow_freeform": true
                });
                let _ = send(ModelStreamEvent::ToolCallArgsDelta {
                    id: id.clone(),
                    delta: args.to_string(),
                })
                .await;
                let _ = send(ModelStreamEvent::ToolCallEnd { id }).await;
                let _ = send(ModelStreamEvent::Done {
                    stop_reason: StopReason::ToolUse,
                })
                .await;
                return;
            }

            // Slow / interrupt demo
            if prompt_lower.contains("slow") || prompt_lower.contains("interrupt") {
                for step in 1..=20 {
                    if sleep_or_cancel(Duration::from_millis(350), &cancel).await.is_err() {
                        let _ = tx.send(Err(AgentError::Interrupted)).await;
                        return;
                    }
                    let _ = send(ModelStreamEvent::TextDelta(format!(
                        "Working on step {step}/20... (click Stop to interrupt)\n"
                    )))
                    .await;
                }
                let _ = send(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                })
                .await;
                return;
            }

            // Tool call demo (runs real `bash` tool!)
            if prompt_lower.contains("ls")
                || prompt_lower.contains("files")
                || prompt_lower.contains("tool")
                || prompt_lower.contains("check")
            {
                let id = format!("call_{}", new_id());
                let _ = send(ModelStreamEvent::ToolCallStart {
                    id: id.clone(),
                    name: "bash".to_string(),
                })
                .await;
                let args = json!({ "command": "ls -la" });
                let _ = send(ModelStreamEvent::ToolCallArgsDelta {
                    id: id.clone(),
                    delta: args.to_string(),
                })
                .await;
                let _ = send(ModelStreamEvent::ToolCallEnd { id }).await;
                let _ = send(ModelStreamEvent::Done {
                    stop_reason: StopReason::ToolUse,
                })
                .await;
                return;
            }

            // Default helpful response
            let mut reply = String::from("Hi! I'm **Ti Agent** running on the local `demo` provider.\n\n");
            if !attachment_summary.is_empty() {
                reply.push_str(&format!(
                    "I received your attachments: {}.\n\n",
                    attachment_summary.join(", ")
                ));
            }
            reply.push_str(
                "Try any of these prompts right now:\n\
                 • \"check files\" — runs a real tool call (grouped & collapsed with thoughts)\n\
                 • \"ask me a question\" — renders an interactive question card\n\
                 • \"slow task\" — streams slowly so you can test the Stop/Interrupt button\n\
                 • Attach an image or file with the Attach button\n\
                 • Or switch to OpenAI Compatible / Anthropic in the sidebar!",
            );

            let chars: Vec<char> = reply.chars().collect();
            for chunk in chars.chunks(20) {
                if sleep_or_cancel(Duration::from_millis(16), &cancel).await.is_err() {
                    let _ = tx.send(Err(AgentError::Interrupted)).await;
                    return;
                }
                let text: String = chunk.iter().collect();
                let _ = send(ModelStreamEvent::TextDelta(text)).await;
            }

            let _ = send(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            })
            .await;
        });

        let stream = futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        Ok(Box::pin(stream))
    }
}

async fn sleep_or_cancel(duration: Duration, cancel: &CancellationToken) -> Result<()> {
    tokio::select! {
        _ = cancel.cancelled() => Err(AgentError::Interrupted),
        _ = tokio::time::sleep(duration) => Ok(()),
    }
}
