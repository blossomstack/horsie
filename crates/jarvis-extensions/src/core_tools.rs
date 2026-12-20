use crate::background_jobs::{
    BackgroundJobManager, JobSnapshot, format_elapsed, truncate_output,
};
use async_trait::async_trait;
use jarvis_core::{
    AgentError, Extension, ExtensionContext, QuestionOption, QuestionRequest, Result,
    SUBAGENT_TOOL_NAME, SubagentRequest, Tool, ToolCall, ToolContext, ToolDefinition, ToolResult,
    ToolRisk, new_id,
};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::process::Command;

/// Registers core coding agent tools: `read`, `write`, `edit`, `bash`, `bash_output`,
/// `bash_stop`, `ask_user`, and `subagent`.
pub struct CoreToolsExtension;

impl Extension for CoreToolsExtension {
    fn id(&self) -> &str {
        "jarvis.extension.core_tools"
    }

    fn name(&self) -> &str {
        "Core Coding Tools"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        let jobs = BackgroundJobManager::new();
        ctx.register_tool(Arc::new(ReadTool));
        ctx.register_tool(Arc::new(WriteTool));
        ctx.register_tool(Arc::new(EditTool));
        ctx.register_tool(Arc::new(BashTool { jobs: jobs.clone() }));
        ctx.register_tool(Arc::new(BashOutputTool { jobs: jobs.clone() }));
        ctx.register_tool(Arc::new(BashStopTool { jobs }));
        ctx.register_tool(Arc::new(AskUserTool));
        ctx.register_tool(Arc::new(SubagentTool));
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
    fn risk(&self) -> ToolRisk {
        ToolRisk::ReadOnly
    }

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

struct EditHunk<'a> {
    old_text: &'a str,
    new_text: &'a str,
    replace_all: bool,
}

fn parse_edit_hunks<'a>(args: &'a serde_json::Value) -> std::result::Result<(Vec<EditHunk<'a>>, bool), String> {
    let has_edits = args.get("edits").is_some();
    let has_single = args.get("old_text").is_some() || args.get("new_text").is_some();

    if has_edits && has_single {
        return Err(
            "Provide either top-level old_text/new_text or edits, not both".to_string(),
        );
    }

    if has_edits {
        let Some(arr) = args.get("edits").and_then(|v| v.as_array()) else {
            return Err("Invalid argument: edits must be an array".to_string());
        };
        if arr.is_empty() {
            return Err("Invalid argument: edits array must not be empty".to_string());
        }
        let mut hunks = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                return Err(format!("Edit hunk {idx}: must be an object"));
            };
            let Some(old_text) = obj.get("old_text").and_then(|v| v.as_str()) else {
                return Err(format!("Edit hunk {idx}: missing required string field old_text"));
            };
            let Some(new_text) = obj.get("new_text").and_then(|v| v.as_str()) else {
                return Err(format!("Edit hunk {idx}: missing required string field new_text"));
            };
            let replace_all = match obj.get("replace_all") {
                None => false,
                Some(v) => v
                    .as_bool()
                    .ok_or_else(|| format!("Edit hunk {idx}: replace_all must be a boolean"))?,
            };
            if old_text.is_empty() {
                return Err(format!("Edit hunk {idx}: old_text must not be empty"));
            }
            hunks.push(EditHunk {
                old_text,
                new_text,
                replace_all,
            });
        }
        return Ok((hunks, true));
    }

    if !has_single {
        return Err(
            "Missing required arguments: provide either old_text/new_text or edits".to_string(),
        );
    }

    let Some(old_text) = args.get("old_text").and_then(|v| v.as_str()) else {
        return Err("Missing required argument: old_text".to_string());
    };
    let Some(new_text) = args.get("new_text").and_then(|v| v.as_str()) else {
        return Err("Missing required argument: new_text".to_string());
    };
    let replace_all = match args.get("replace_all") {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| "Invalid argument: replace_all must be a boolean".to_string())?,
    };
    if old_text.is_empty() {
        return Err("old_text must not be empty".to_string());
    }

    Ok((
        vec![EditHunk {
            old_text,
            new_text,
            replace_all,
        }],
        false,
    ))
}

#[async_trait]
impl Tool for EditTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "edit".to_string(),
            description: "Replace exact text in a file. Pass old_text and new_text for a single edit, or edits[] to apply multiple hunks atomically (all-or-nothing). Set replace_all to true to replace every occurrence.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "old_text": { "type": "string", "description": "Exact text to replace (single-hunk mode)" },
                    "new_text": { "type": "string", "description": "Replacement text (single-hunk mode)" },
                    "replace_all": { "type": "boolean", "description": "Replace all occurrences of old_text instead of requiring a unique match (default: false)" },
                    "edits": {
                        "type": "array",
                        "description": "Multiple edits applied atomically in order (all-or-nothing). Mutually exclusive with top-level old_text/new_text.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_text": { "type": "string" },
                                "new_text": { "type": "string" },
                                "replace_all": { "type": "boolean", "description": "Replace all occurrences of old_text (default: false)" }
                            },
                            "required": ["old_text", "new_text"]
                        }
                    }
                },
                "required": ["path"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(path_str) = call.arguments.get("path").and_then(|v| v.as_str()) else {
            return Ok(ToolResult::error(&call.id, "edit", "Missing required argument: path"));
        };
        let (hunks, multi_mode) = match parse_edit_hunks(&call.arguments) {
            Ok(parsed) => parsed,
            Err(msg) => return Ok(ToolResult::error(&call.id, "edit", msg)),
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

        let mut updated = original;
        let mut total_replacements = 0usize;
        for (idx, hunk) in hunks.iter().enumerate() {
            let count = updated.matches(hunk.old_text).count();
            if count == 0 {
                let msg = if multi_mode {
                    format!("Edit hunk {idx}: old_text not found in file")
                } else {
                    "old_text not found in file".to_string()
                };
                return Ok(ToolResult::error(&call.id, "edit", msg));
            }
            if count > 1 && !hunk.replace_all {
                let msg = if multi_mode {
                    format!(
                        "Edit hunk {idx}: old_text matched {count} times; provide more surrounding context or set replace_all: true"
                    )
                } else {
                    format!(
                        "old_text matched {count} times; provide more surrounding context or set replace_all: true"
                    )
                };
                return Ok(ToolResult::error(&call.id, "edit", msg));
            }
            if hunk.replace_all {
                updated = updated.replace(hunk.old_text, hunk.new_text);
                total_replacements += count;
            } else {
                updated = updated.replacen(hunk.old_text, hunk.new_text, 1);
                total_replacements += 1;
            }
        }

        let summary = if hunks.len() == 1 {
            if total_replacements == 1 {
                format!("Updated {} (1 replacement)", path.display())
            } else {
                format!("Updated {} ({total_replacements} replacements)", path.display())
            }
        } else {
            let rep_word = if total_replacements == 1 {
                "replacement"
            } else {
                "replacements"
            };
            format!(
                "Updated {} ({} hunks, {total_replacements} {rep_word})",
                path.display(),
                hunks.len()
            )
        };

        match tokio::fs::write(&path, updated).await {
            Ok(()) => Ok(ToolResult::text(&call.id, "edit", summary)),
            Err(e) => Ok(ToolResult::error(
                &call.id,
                "edit",
                format!("Failed to write {}: {e}", path.display()),
            )),
        }
    }
}

struct BashTool {
    jobs: Arc<BackgroundJobManager>,
}

#[async_trait]
impl Tool for BashTool {
    fn risk(&self) -> ToolRisk {
        ToolRisk::HighRisk
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bash".to_string(),
            description: "Execute a shell command in the session working directory. Set `background: true` for long-running commands (servers, watchers, builds) and inspect them with `bash_output` or stop them with `bash_stop`.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command to run" },
                    "background": {
                        "type": "boolean",
                        "description": "Run the command in the background and immediately return a job_id (default: false)"
                    }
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

        let background = call
            .arguments
            .get("background")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if background {
            match self.jobs.spawn(&ctx.session_id, &ctx.working_dir, cmd_str) {
                Ok(summary) => {
                    let pid_str = summary
                        .pid
                        .map(|p| p.to_string())
                        .unwrap_or_else(|| "unknown".to_string());
                    let text = format!(
                        "Started background job {}\nstatus: {}\npid: {}\ncommand: {}\n\nUse `bash_output` with job_id \"{}\" to check status/output, or `bash_stop` to terminate it.",
                        summary.id,
                        summary.status.label(),
                        pid_str,
                        summary.command,
                        summary.id
                    );
                    return Ok(ToolResult::text(&call.id, "bash", text));
                }
                Err(e) => {
                    return Ok(ToolResult::error(
                        &call.id,
                        "bash",
                        format!("Failed to spawn background command: {e}"),
                    ));
                }
            }
        }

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

        combined = truncate_output(combined);

        if output.status.success() {
            Ok(ToolResult::text(&call.id, "bash", combined))
        } else {
            Ok(ToolResult::error(&call.id, "bash", combined))
        }
    }
}

fn format_job_snapshot(snap: &JobSnapshot) -> String {
    let pid_str = snap
        .pid
        .map(|p| p.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let elapsed = format_elapsed(snap.started_at, snap.finished_at);
    let mut header = format!(
        "job_id: {}\nstatus: {}\npid: {}\nelapsed: {}\ncommand: {}",
        snap.id,
        snap.status.label(),
        pid_str,
        elapsed,
        snap.command
    );
    if snap.output_truncated_head {
        header.push_str("\nnote: earlier output was evicted from the rolling buffer");
    }
    if snap.output.is_empty() {
        format!("{header}\n\n(no new output)")
    } else {
        let body = truncate_output(snap.output.clone());
        format!("{header}\n\n--- output ---\n{body}")
    }
}

struct BashOutputTool {
    jobs: Arc<BackgroundJobManager>,
}

#[async_trait]
impl Tool for BashOutputTool {
    fn risk(&self) -> ToolRisk {
        ToolRisk::ReadOnly
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bash_output".to_string(),
            description: "Inspect status and output of a background command started with `bash(background: true)`. Omit `job_id` to list all background jobs in the current session.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "job_id": {
                        "type": "string",
                        "description": "Background job ID returned by `bash`. Omit to list all jobs in this session."
                    },
                    "wait_secs": {
                        "type": "integer",
                        "description": "Optional seconds (0-60) to wait for new output or job completion before returning (default: 0)."
                    },
                    "from_start": {
                        "type": "boolean",
                        "description": "Return all buffered output from the start instead of only new output since the last read (default: false)."
                    }
                }
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let job_id = call
            .arguments
            .get("job_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let Some(job_id) = job_id else {
            let summaries = self.jobs.list(&ctx.session_id);
            if summaries.is_empty() {
                return Ok(ToolResult::text(
                    &call.id,
                    "bash_output",
                    "No background jobs in this session.",
                ));
            }
            let lines: Vec<String> = summaries
                .into_iter()
                .map(|s| {
                    let pid = s
                        .pid
                        .map(|p| p.to_string())
                        .unwrap_or_else(|| "unknown".to_string());
                    let elapsed = format_elapsed(s.started_at, s.finished_at);
                    format!(
                        "- {} | {} | pid {} | elapsed {} | unread {}B | {}",
                        s.id,
                        s.status.label(),
                        pid,
                        elapsed,
                        s.unread_bytes,
                        s.command
                    )
                })
                .collect();
            return Ok(ToolResult::text(&call.id, "bash_output", lines.join("\n")));
        };

        let wait_secs = call
            .arguments
            .get("wait_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            .min(60);
        let from_start = call
            .arguments
            .get("from_start")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        match self
            .jobs
            .read_output(&ctx.session_id, job_id, from_start, wait_secs, &ctx.cancel)
            .await?
        {
            Some(snap) => Ok(ToolResult::text(
                &call.id,
                "bash_output",
                format_job_snapshot(&snap),
            )),
            None => Ok(ToolResult::error(
                &call.id,
                "bash_output",
                format!("Background job not found in this session: {job_id}"),
            )),
        }
    }
}

struct BashStopTool {
    jobs: Arc<BackgroundJobManager>,
}

#[async_trait]
impl Tool for BashStopTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bash_stop".to_string(),
            description: "Terminate a running background command started with `bash(background: true)` and return its final status and any remaining output.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "job_id": {
                        "type": "string",
                        "description": "Background job ID to stop"
                    }
                },
                "required": ["job_id"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(job_id) = call
            .arguments
            .get("job_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(ToolResult::error(
                &call.id,
                "bash_stop",
                "Missing required argument: job_id",
            ));
        };

        match self
            .jobs
            .stop(&ctx.session_id, job_id, &ctx.cancel)
            .await?
        {
            Some(snap) => Ok(ToolResult::text(
                &call.id,
                "bash_stop",
                format_job_snapshot(&snap),
            )),
            None => Ok(ToolResult::error(
                &call.id,
                "bash_stop",
                format!("Background job not found in this session: {job_id}"),
            )),
        }
    }
}

struct AskUserTool;

#[async_trait]
impl Tool for AskUserTool {
    fn risk(&self) -> ToolRisk {
        ToolRisk::ReadOnly
    }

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

struct SubagentTool;

#[async_trait]
impl Tool for SubagentTool {
    fn risk(&self) -> ToolRisk {
        ToolRisk::ReadOnly
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: SUBAGENT_TOOL_NAME.to_string(),
            description: "Spawn and manage isolated subagents for focused subtasks (e.g., inspecting files, running checks, or making targeted edits). Asynchronous by default: `action: \"spawn\"` launches the subagent in the background, immediately returns its `subagent_id` (`status: \"running\"`), and automatically delivers a completion report back to this session when finished. Pass `wait: true` to block until completion, `action: \"status\"` to inspect one or all subagents, or `action: \"cancel\"` to cancel a running subagent. Subject to the session's max subagent limit."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["spawn", "status", "cancel"],
                        "description": "Operation to perform (default: \"spawn\")."
                    },
                    "task": {
                        "type": "string",
                        "description": "Clear description of the subtask for the subagent to complete (required for action=\"spawn\")."
                    },
                    "subagent_id": {
                        "type": "string",
                        "description": "Target subagent ID (optional for action=\"status\" — omit to list all subagents in this session; required for action=\"cancel\")."
                    },
                    "wait": {
                        "type": "boolean",
                        "description": "If true on action=\"spawn\", run synchronously and block until the subagent finishes (default: false — runs asynchronously in the background)."
                    },
                    "agent": {
                        "type": "string",
                        "description": "Optional name of a custom subagent profile from `<available_subagents>` (loads its system prompt, optional tool allowlist, and optional model override)."
                    },
                    "system_prompt": {
                        "type": "string",
                        "description": "Optional custom instructions or role for the subagent."
                    },
                    "working_dir": {
                        "type": "string",
                        "description": "Optional working directory (relative to session working directory or absolute)."
                    },
                    "provider_id": {
                        "type": "string",
                        "description": "Optional provider ID override (defaults to the parent session's provider)."
                    },
                    "model_id": {
                        "type": "string",
                        "description": "Optional model ID override (defaults to the parent session's model)."
                    },
                    "max_steps": {
                        "type": "integer",
                        "description": "Optional maximum number of tool/model steps for the subagent (default 30)."
                    },
                    "allowed_tools": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of tool names the subagent is permitted to call."
                    }
                }
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(executor) = ctx.subagent_executor.as_ref() else {
            return Ok(ToolResult::error(
                &call.id,
                SUBAGENT_TOOL_NAME,
                "Subagents cannot spawn nested subagents.",
            ));
        };

        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("spawn");

        match action {
            "status" => {
                let subagent_id = call
                    .arguments
                    .get("subagent_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                if let Some(id) = subagent_id {
                    let Some(record) = executor.subagent_status(id) else {
                        return Ok(ToolResult::error(
                            &call.id,
                            SUBAGENT_TOOL_NAME,
                            format!("Unknown subagent_id '{id}' for this session."),
                        ));
                    };
                    let body = serde_json::to_string_pretty(&record)
                        .unwrap_or_else(|_| format!("{record:?}"));
                    Ok(ToolResult::text(&call.id, SUBAGENT_TOOL_NAME, body))
                } else {
                    let records = executor.list_subagents();
                    let (used, limit) = executor.session_usage();
                    let payload = json!({
                        "subagents": records,
                        "session_subagents_used": used,
                        "session_subagents_limit": limit,
                    });
                    let body = serde_json::to_string_pretty(&payload)
                        .unwrap_or_else(|_| payload.to_string());
                    Ok(ToolResult::text(&call.id, SUBAGENT_TOOL_NAME, body))
                }
            }
            "cancel" => {
                let Some(subagent_id) = call
                    .arguments
                    .get("subagent_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        SUBAGENT_TOOL_NAME,
                        "Missing required argument: subagent_id",
                    ));
                };

                let Some((record, was_running)) = executor.cancel_subagent(subagent_id) else {
                    return Ok(ToolResult::error(
                        &call.id,
                        SUBAGENT_TOOL_NAME,
                        format!("Unknown subagent_id '{subagent_id}' for this session."),
                    ));
                };
                let payload = json!({
                    "subagent_id": record.subagent_id,
                    "title": record.title,
                    "status": record.status,
                    "cancelled": was_running,
                });
                let body = serde_json::to_string_pretty(&payload)
                    .unwrap_or_else(|_| payload.to_string());
                Ok(ToolResult::text(&call.id, SUBAGENT_TOOL_NAME, body))
            }
            "spawn" => {
                let Some(task) = call
                    .arguments
                    .get("task")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        SUBAGENT_TOOL_NAME,
                        "Missing required argument: task",
                    ));
                };

                let wait = call
                    .arguments
                    .get("wait")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                let agent = call
                    .arguments
                    .get("agent")
                    .or_else(|| call.arguments.get("profile"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let system_prompt = call
                    .arguments
                    .get("system_prompt")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                let provider_id = call
                    .arguments
                    .get("provider_id")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                let model_id = call
                    .arguments
                    .get("model_id")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                let working_dir = call
                    .arguments
                    .get("working_dir")
                    .and_then(|v| v.as_str())
                    .map(|p| resolve_path(&ctx.working_dir, p));
                let max_steps = call
                    .arguments
                    .get("max_steps")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize);
                let allowed_tools = call
                    .arguments
                    .get("allowed_tools")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|item| item.as_str().map(|s| s.trim().to_string()))
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                    })
                    .filter(|v| !v.is_empty());

                let req = SubagentRequest {
                    task: task.to_string(),
                    agent,
                    system_prompt,
                    provider_id,
                    model_id,
                    working_dir,
                    max_steps,
                    allowed_tools,
                };

                if wait {
                    match executor.run_subagent(&call.id, req).await {
                        Ok(outcome) => {
                            let body = if outcome.summary.trim().is_empty() {
                                "(subagent finished without text output)".to_string()
                            } else {
                                outcome.summary.trim().to_string()
                            };
                            let footer = format!(
                                "[subagent {} | steps: {} | session subagents: {}/{}]",
                                outcome.subagent_id,
                                outcome.steps,
                                outcome.session_subagents_used,
                                outcome.session_subagents_limit,
                            );
                            Ok(ToolResult::text(
                                &call.id,
                                SUBAGENT_TOOL_NAME,
                                format!("{body}\n\n{footer}"),
                            ))
                        }
                        Err(AgentError::Interrupted) => Err(AgentError::Interrupted),
                        Err(err) => Ok(ToolResult::error(
                            &call.id,
                            SUBAGENT_TOOL_NAME,
                            err.to_string(),
                        )),
                    }
                } else {
                    match executor.spawn_subagent(&call.id, req).await {
                        Ok(spawned) => {
                            let body = serde_json::to_string_pretty(&spawned)
                                .unwrap_or_else(|_| format!("{spawned:?}"));
                            Ok(ToolResult::text(&call.id, SUBAGENT_TOOL_NAME, body))
                        }
                        Err(AgentError::Interrupted) => Err(AgentError::Interrupted),
                        Err(err) => Ok(ToolResult::error(
                            &call.id,
                            SUBAGENT_TOOL_NAME,
                            err.to_string(),
                        )),
                    }
                }
            }
            other => Ok(ToolResult::error(
                &call.id,
                SUBAGENT_TOOL_NAME,
                format!("Invalid action '{other}'. Expected one of: spawn, status, cancel."),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jarvis_core::QuestionBroker;
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    fn test_ctx(dir: &Path) -> ToolContext {
        let (tx, _) = broadcast::channel(8);
        ToolContext {
            session_id: "test-session".to_string(),
            working_dir: dir.to_path_buf(),
            cancel: CancellationToken::new(),
            question_broker: QuestionBroker::new(),
            events: tx,
            subagent_executor: None,
        }
    }

    fn make_temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jarvis_edit_tool_test_{name}_{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn edit_call(args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: format!("call_{}", new_id()),
            name: "edit".to_string(),
            arguments: args,
            provider_meta: Default::default(),
        }
    }

    #[tokio::test]
    async fn single_hunk_success_not_found_and_ambiguous() {
        let dir = make_temp_dir("single");
        let file = dir.join("sample.txt");
        tokio::fs::write(&file, "alpha beta alpha\ngamma\n").await.unwrap();
        let ctx = test_ctx(&dir);
        let tool = EditTool;

        // Success
        let res = tool
            .execute(
                &edit_call(json!({
                    "path": "sample.txt",
                    "old_text": "gamma",
                    "new_text": "delta"
                })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "unexpected error: {}", res.text_summary());
        assert!(res.text_summary().contains("1 replacement"));
        assert_eq!(
            tokio::fs::read_to_string(&file).await.unwrap(),
            "alpha beta alpha\ndelta\n"
        );

        // Not found
        let res = tool
            .execute(
                &edit_call(json!({
                    "path": "sample.txt",
                    "old_text": "missing",
                    "new_text": "x"
                })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(res.is_error);
        assert!(res.text_summary().contains("not found"));

        // Ambiguous
        let res = tool
            .execute(
                &edit_call(json!({
                    "path": "sample.txt",
                    "old_text": "alpha",
                    "new_text": "omega"
                })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(res.is_error);
        assert!(res.text_summary().contains("matched 2 times"));
        assert_eq!(
            tokio::fs::read_to_string(&file).await.unwrap(),
            "alpha beta alpha\ndelta\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn single_hunk_replace_all() {
        let dir = make_temp_dir("replace_all");
        let file = dir.join("sample.txt");
        tokio::fs::write(&file, "foo bar foo baz foo\n").await.unwrap();
        let ctx = test_ctx(&dir);
        let tool = EditTool;

        let res = tool
            .execute(
                &edit_call(json!({
                    "path": "sample.txt",
                    "old_text": "foo",
                    "new_text": "qux",
                    "replace_all": true
                })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "unexpected error: {}", res.text_summary());
        assert!(res.text_summary().contains("3 replacements"));
        assert_eq!(
            tokio::fs::read_to_string(&file).await.unwrap(),
            "qux bar qux baz qux\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn multi_hunk_edits_mixed_replace_all() {
        let dir = make_temp_dir("multi");
        let file = dir.join("sample.txt");
        tokio::fs::write(&file, "fn old() { old_var + old_var }\nlet unique = 1;\n")
            .await
            .unwrap();
        let ctx = test_ctx(&dir);
        let tool = EditTool;

        let res = tool
            .execute(
                &edit_call(json!({
                    "path": "sample.txt",
                    "edits": [
                        { "old_text": "let unique = 1;", "new_text": "let unique = 42;" },
                        { "old_text": "old_var", "new_text": "new_var", "replace_all": true }
                    ]
                })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "unexpected error: {}", res.text_summary());
        assert!(res.text_summary().contains("2 hunks"));
        assert!(res.text_summary().contains("3 replacements"));
        assert_eq!(
            tokio::fs::read_to_string(&file).await.unwrap(),
            "fn old() { new_var + new_var }\nlet unique = 42;\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn multi_hunk_atomicity_leaves_file_unchanged_on_failure() {
        let dir = make_temp_dir("atomic");
        let file = dir.join("sample.txt");
        let original = "one\ntwo\ndup dup\n";
        tokio::fs::write(&file, original).await.unwrap();
        let ctx = test_ctx(&dir);
        let tool = EditTool;

        // Second hunk not found
        let res = tool
            .execute(
                &edit_call(json!({
                    "path": "sample.txt",
                    "edits": [
                        { "old_text": "one", "new_text": "ONE" },
                        { "old_text": "nope", "new_text": "NOPE" }
                    ]
                })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(res.is_error);
        assert!(res.text_summary().contains("hunk 1"));
        assert!(res.text_summary().contains("not found"));
        assert_eq!(tokio::fs::read_to_string(&file).await.unwrap(), original);

        // Second hunk ambiguous
        let res = tool
            .execute(
                &edit_call(json!({
                    "path": "sample.txt",
                    "edits": [
                        { "old_text": "one", "new_text": "ONE" },
                        { "old_text": "dup", "new_text": "DUP" }
                    ]
                })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(res.is_error);
        assert!(res.text_summary().contains("hunk 1"));
        assert!(res.text_summary().contains("matched 2 times"));
        assert_eq!(tokio::fs::read_to_string(&file).await.unwrap(), original);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn invalid_arg_combinations_and_empty_old_text() {
        let dir = make_temp_dir("invalid");
        let file = dir.join("sample.txt");
        tokio::fs::write(&file, "hello\n").await.unwrap();
        let ctx = test_ctx(&dir);
        let tool = EditTool;

        // Neither old_text/new_text nor edits
        let res = tool
            .execute(&edit_call(json!({ "path": "sample.txt" })), &ctx)
            .await
            .unwrap();
        assert!(res.is_error);

        // Empty edits array
        let res = tool
            .execute(
                &edit_call(json!({ "path": "sample.txt", "edits": [] })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(res.is_error);
        assert!(res.text_summary().contains("empty"));

        // Both edits and old_text/new_text
        let res = tool
            .execute(
                &edit_call(json!({
                    "path": "sample.txt",
                    "old_text": "hello",
                    "new_text": "world",
                    "edits": [{ "old_text": "hello", "new_text": "world" }]
                })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(res.is_error);
        assert!(res.text_summary().contains("not both"));

        // Empty old_text (single hunk)
        let res = tool
            .execute(
                &edit_call(json!({
                    "path": "sample.txt",
                    "old_text": "",
                    "new_text": "world"
                })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(res.is_error);
        assert!(res.text_summary().contains("must not be empty"));

        // Empty old_text (multi hunk)
        let res = tool
            .execute(
                &edit_call(json!({
                    "path": "sample.txt",
                    "edits": [
                        { "old_text": "hello", "new_text": "hi" },
                        { "old_text": "", "new_text": "x" }
                    ]
                })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(res.is_error);
        assert!(res.text_summary().contains("hunk 1"));
        assert!(res.text_summary().contains("must not be empty"));

        // File untouched
        assert_eq!(tokio::fs::read_to_string(&file).await.unwrap(), "hello\n");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
