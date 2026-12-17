use async_trait::async_trait;
use jarvis_core::{
    AgentError, Extension, ExtensionContext, QuestionOption, QuestionRequest, Result, Tool,
    ToolCall, ToolContext, ToolDefinition, ToolResult, new_id,
};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::process::Command;

/// Registers core coding agent tools: `read`, `write`, `edit`, `bash`, and `ask_user`.
pub struct CoreToolsExtension;

impl Extension for CoreToolsExtension {
    fn id(&self) -> &str {
        "jarvis.extension.core_tools"
    }

    fn name(&self) -> &str {
        "Core Coding Tools"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_tool(Arc::new(ReadTool));
        ctx.register_tool(Arc::new(WriteTool));
        ctx.register_tool(Arc::new(EditTool));
        ctx.register_tool(Arc::new(BashTool));
        ctx.register_tool(Arc::new(AskUserTool));
        Ok(())
    }
}

fn resolve_path(working_dir: &Path, path_str: &str) -> PathBuf {
    let p = Path::new(path_str);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        working_dir.join(p)
    }
}

struct ReadTool;

#[async_trait]
impl Tool for ReadTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "read".to_string(),
            description: "Read the contents of a text file with optional line offset and limit."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path (relative to working directory or absolute)" },
                    "offset": { "type": "integer", "description": "1-based starting line number" },
                    "limit": { "type": "integer", "description": "Maximum number of lines to read" }
                },
                "required": ["path"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(path_str) = call.arguments.get("path").and_then(|v| v.as_str()) else {
            return Ok(ToolResult::error(&call.id, "read", "Missing required argument: path"));
        };
        let path = resolve_path(&ctx.working_dir, path_str);
        let content = match tokio::fs::read_to_string(&path).await {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::error(
                    &call.id,
                    "read",
                    format!("Failed to read {}: {e}", path.display()),
                ));
            }
        };

        let offset = call
            .arguments
            .get("offset")
            .and_then(|v| v.as_u64())
            .unwrap_or(1)
            .max(1) as usize;
        let limit = call
            .arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(400) as usize;

        let lines: Vec<String> = content
            .lines()
            .enumerate()
            .skip(offset - 1)
            .take(limit)
            .map(|(idx, line)| format!("{:>4} | {line}", idx + 1))
            .collect();

        Ok(ToolResult::text(&call.id, "read", lines.join("\n")))
    }
}

struct WriteTool;

#[async_trait]
impl Tool for WriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write".to_string(),
            description: "Write or overwrite a file with the provided content.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Destination file path" },
                    "content": { "type": "string", "description": "Full content to write" }
                },
                "required": ["path", "content"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(path_str) = call.arguments.get("path").and_then(|v| v.as_str()) else {
            return Ok(ToolResult::error(&call.id, "write", "Missing required argument: path"));
        };
        let Some(content) = call.arguments.get("content").and_then(|v| v.as_str()) else {
            return Ok(ToolResult::error(&call.id, "write", "Missing required argument: content"));
        };

        let path = resolve_path(&ctx.working_dir, path_str);
        if let Some(parent) = path.parent() {
            if let Err(e) = tokio::fs::create_dir_all(parent).await {
                return Ok(ToolResult::error(
                    &call.id,
                    "write",
                    format!("Failed to create parent directory: {e}"),
                ));
            }
        }
        match tokio::fs::write(&path, content).await {
            Ok(()) => Ok(ToolResult::text(
                &call.id,
                "write",
                format!("Wrote {} bytes to {}", content.len(), path.display()),
            )),
            Err(e) => Ok(ToolResult::error(
                &call.id,
                "write",
                format!("Failed to write {}: {e}", path.display()),
            )),
        }
    }
}

struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "edit".to_string(),
            description: "Replace an exact unique text snippet in a file.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "old_text": { "type": "string" },
                    "new_text": { "type": "string" }
                },
                "required": ["path", "old_text", "new_text"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(path_str) = call.arguments.get("path").and_then(|v| v.as_str()) else {
            return Ok(ToolResult::error(&call.id, "edit", "Missing required argument: path"));
        };
        let Some(old_text) = call.arguments.get("old_text").and_then(|v| v.as_str()) else {
            return Ok(ToolResult::error(&call.id, "edit", "Missing required argument: old_text"));
        };
        let Some(new_text) = call.arguments.get("new_text").and_then(|v| v.as_str()) else {
            return Ok(ToolResult::error(&call.id, "edit", "Missing required argument: new_text"));
        };

        let path = resolve_path(&ctx.working_dir, path_str);
        let original = match tokio::fs::read_to_string(&path).await {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::error(
                    &call.id,
                    "edit",
                    format!("Failed to read {}: {e}", path.display()),
                ));
            }
        };

        let count = original.matches(old_text).count();
        if count == 0 {
            return Ok(ToolResult::error(
                &call.id,
                "edit",
                "old_text not found in file",
            ));
        }
        if count > 1 {
            return Ok(ToolResult::error(
                &call.id,
                "edit",
                format!("old_text matched {count} times; provide more surrounding context"),
            ));
        }

        let updated = original.replacen(old_text, new_text, 1);
        match tokio::fs::write(&path, updated).await {
            Ok(()) => Ok(ToolResult::text(
                &call.id,
                "edit",
                format!("Updated {}", path.display()),
            )),
            Err(e) => Ok(ToolResult::error(
                &call.id,
                "edit",
                format!("Failed to write {}: {e}", path.display()),
            )),
        }
    }
}

struct BashTool;

#[async_trait]
impl Tool for BashTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bash".to_string(),
            description: "Execute a shell command in the session working directory.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command to run" }
                },
                "required": ["command"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(cmd_str) = call.arguments.get("command").and_then(|v| v.as_str()) else {
            return Ok(ToolResult::error(
                &call.id,
                "bash",
                "Missing required argument: command",
            ));
        };

        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-lc")
            .arg(cmd_str)
            .current_dir(&ctx.working_dir)
            .kill_on_drop(true);

        let output = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                return Err(AgentError::Interrupted);
            }
            res = cmd.output() => match res {
                Ok(o) => o,
                Err(e) => {
                    return Ok(ToolResult::error(
                        &call.id,
                        "bash",
                        format!("Failed to spawn command: {e}"),
                    ));
                }
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut combined = String::new();
        if !stdout.is_empty() {
            combined.push_str(&stdout);
        }
        if !stderr.is_empty() {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str("[stderr]\n");
            combined.push_str(&stderr);
        }
        if combined.trim().is_empty() {
            combined = format!("(exit code: {})", output.status.code().unwrap_or(-1));
        }

        // Truncate overly long outputs to keep context tidy.
        const MAX_CHARS: usize = 24_000;
        if combined.chars().count() > MAX_CHARS {
            let truncated: String = combined.chars().take(MAX_CHARS).collect();
            combined = format!("{truncated}\n... [truncated]");
        }

        if output.status.success() {
            Ok(ToolResult::text(&call.id, "bash", combined))
        } else {
            Ok(ToolResult::error(&call.id, "bash", combined))
        }
    }
}

struct AskUserTool;

#[async_trait]
impl Tool for AskUserTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "ask_user".to_string(),
            description: "Ask the user a clarifying question rendered interactively in the UI."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Question to display to the user" },
                    "options": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string" },
                                "label": { "type": "string" },
                                "description": { "type": "string" }
                            },
                            "required": ["id", "label"]
                        }
                    },
                    "allow_multiple": { "type": "boolean" },
                    "allow_freeform": { "type": "boolean" }
                },
                "required": ["prompt"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let prompt = call
            .arguments
            .get("prompt")
            .and_then(|v| v.as_str())
            .unwrap_or("Please provide input:")
            .to_string();

        let options: Vec<QuestionOption> = call
            .arguments
            .get("options")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let id = item.get("id")?.as_str()?.to_string();
                        let label = item.get("label")?.as_str()?.to_string();
                        let description = item
                            .get("description")
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string);
                        Some(QuestionOption {
                            id,
                            label,
                            description,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let allow_multiple = call
            .arguments
            .get("allow_multiple")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let allow_freeform = call
            .arguments
            .get("allow_freeform")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        let req = QuestionRequest {
            id: new_id(),
            session_id: ctx.session_id.clone(),
            tool_call_id: call.id.clone(),
            prompt,
            options,
            allow_multiple,
            allow_freeform,
        };

        let answer = ctx
            .question_broker
            .ask(req, &ctx.events, ctx.cancel.clone())
            .await?;

        if answer.declined {
            return Ok(ToolResult::text(
                &call.id,
                "ask_user",
                "User declined to answer.",
            ));
        }

        Ok(ToolResult::text(
            &call.id,
            "ask_user",
            format!("User answered: {}", answer.display_text()),
        ))
    }
}
