use jarvis_core::{
    ContentBlock, FileAttachment, ImageAttachment, Message, QuestionOption, QuestionRequest, Role,
    ToolCall,
};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct GroupedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub output: Option<String>,
    pub is_error: bool,
    pub running: bool,
}

#[derive(Debug, Clone)]
pub enum ActivityEntry {
    Thought { id: String, text: String },
    ToolCall(GroupedToolCall),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskUserStatus {
    Pending,
    Answered(String),
    Declined,
}

#[derive(Debug, Clone)]
pub enum TimelineItem {
    UserMessage {
        id: String,
        message_id: String,
        text: String,
        images: Vec<ImageAttachment>,
        files: Vec<FileAttachment>,
        pending: bool,
    },
    /// Chronologically ordered thoughts + tool calls (collapsed by default in the UI).
    ActivityGroup {
        id: String,
        entries: Vec<ActivityEntry>,
        in_progress: bool,
        live_status: Option<String>,
    },
    /// Standalone interactive `ask_user` prompt (never grouped into `ActivityGroup`).
    AskUser {
        id: String,
        prompt: String,
        options: Vec<QuestionOption>,
        allow_multiple: bool,
        allow_freeform: bool,
        status: AskUserStatus,
    },
    AssistantText {
        id: String,
        text: String,
    },
    Notice {
        id: String,
        text: String,
        is_error: bool,
    },
}

fn compact_preview(s: &str, max_chars: usize) -> String {
    let line = s
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut out: String = line.chars().take(max_chars).collect();
    if line.chars().count() > max_chars {
        out.push('…');
    }
    out
}

pub fn tool_call_brief(name: &str, arguments_json: &str) -> String {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(arguments_json) {
        let key = match name {
            "bash" => Some("command"),
            "read" | "write" | "edit" => Some("path"),
            "ask_user" => Some("prompt"),
            _ => None,
        };
        if let Some(k) = key {
            if let Some(s) = val.get(k).and_then(|v| v.as_str()) {
                return compact_preview(s, 72);
            }
        }
    }
    compact_preview(arguments_json, 72)
}

impl TimelineItem {
    pub fn activity_summary(
        entries: &[ActivityEntry],
        in_progress: bool,
        live_status: Option<&str>,
    ) -> String {
        let mut thought_count = 0usize;
        let mut tool_names: Vec<&str> = Vec::new();
        for e in entries {
            match e {
                ActivityEntry::Thought { .. } => thought_count += 1,
                ActivityEntry::ToolCall(tc) => tool_names.push(tc.name.as_str()),
            }
        }

        let mut parts = Vec::new();
        if thought_count > 0 {
            if thought_count == 1 {
                parts.push("1 thought".to_string());
            } else {
                parts.push(format!("{thought_count} thoughts"));
            }
        }
        if !tool_names.is_empty() {
            let label = if tool_names.len() == 1 {
                format!("1 tool call ({})", tool_names[0])
            } else {
                format!("{} tool calls", tool_names.len())
            };
            parts.push(label);
        }

        let base = if parts.is_empty() {
            "Activity".to_string()
        } else {
            parts.join(" · ")
        };

        if let Some(status) = live_status {
            format!("{base}  ·  ◌ {status}")
        } else if in_progress {
            format!("{base}  ·  ◌ running…")
        } else {
            base
        }
    }
}

fn parse_ask_user_args(
    args: &serde_json::Value,
) -> (String, Vec<QuestionOption>, bool, bool) {
    let prompt = args
        .get("prompt")
        .and_then(|v| v.as_str())
        .unwrap_or("Please provide input:")
        .to_string();

    let options: Vec<QuestionOption> = args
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

    let allow_multiple = args
        .get("allow_multiple")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let allow_freeform = args
        .get("allow_freeform")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    (prompt, options, allow_multiple, allow_freeform)
}

fn format_ask_user_result(raw: &str, options: &[QuestionOption]) -> AskUserStatus {
    let trimmed = raw.trim();
    if trimmed.starts_with("User declined") || trimmed == "(declined)" {
        return AskUserStatus::Declined;
    }
    let body = trimmed.strip_prefix("User answered: ").unwrap_or(trimmed);
    if body.is_empty() || body == "(no response)" || body == "(declined)" {
        return AskUserStatus::Declined;
    }

    // Resolve option IDs back to human-friendly labels when possible.
    let resolved_parts: Vec<String> = body
        .split(" — ")
        .map(|segment| {
            let subparts: Vec<String> = segment
                .split(", ")
                .map(|token| {
                    options
                        .iter()
                        .find(|o| o.id == token)
                        .map(|o| o.label.clone())
                        .unwrap_or_else(|| token.to_string())
                })
                .collect();
            subparts.join(", ")
        })
        .collect();

    AskUserStatus::Answered(resolved_parts.join(" — "))
}

fn flush_activity_entries(
    items: &mut Vec<TimelineItem>,
    group_id: String,
    entries: &mut Vec<ActivityEntry>,
    running_status: &mut Option<String>,
) {
    if entries.is_empty() {
        return;
    }
    let moved = std::mem::take(entries);
    let status = running_status.take();
    let any_running = status.is_some();
    if let Some(TimelineItem::ActivityGroup {
        entries: existing,
        in_progress,
        live_status,
        ..
    }) = items.last_mut()
    {
        existing.extend(moved);
        if any_running {
            *in_progress = true;
            *live_status = status;
        }
    } else {
        items.push(TimelineItem::ActivityGroup {
            id: group_id,
            entries: moved,
            in_progress: any_running,
            live_status: status,
        });
    }
}

/// Converts raw provider-agnostic `Message` history + live streaming buffers + queued pending
/// messages into timeline items, preserving exact chronological order of thoughts and tool calls
/// inside each `ActivityGroup`, keeping `ask_user` calls ungrouped, and always placing pending
/// user messages at the very end.
pub fn build_timeline(
    messages: &[Message],
    live_thinking: &str,
    live_text: &str,
    live_running_tool: Option<&ToolCall>,
    pending_question: Option<&QuestionRequest>,
    notices: &[(String, bool)],
    pending_messages: &[Message],
) -> Vec<TimelineItem> {
    let mut tool_results: HashMap<&str, (String, bool)> = HashMap::new();
    for msg in messages {
        if msg.role == Role::Tool {
            for block in &msg.content {
                if let ContentBlock::ToolResult(res) = block {
                    tool_results.insert(
                        res.tool_call_id.as_str(),
                        (res.text_summary(), res.is_error),
                    );
                }
            }
        }
    }

    let mut items: Vec<TimelineItem> = Vec::new();

    for msg in messages {
        match msg.role {
            Role::System | Role::Tool => {}
            Role::User => {
                let mut text_parts = Vec::new();
                let mut images = Vec::new();
                let mut files = Vec::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text } => text_parts.push(text.as_str()),
                        ContentBlock::Image(img) => images.push(img.clone()),
                        ContentBlock::File(file) => files.push(file.clone()),
                        _ => {}
                    }
                }
                items.push(TimelineItem::UserMessage {
                    id: format!("user-{}", msg.id),
                    message_id: msg.id.clone(),
                    text: text_parts.join("\n"),
                    images,
                    files,
                    pending: false,
                });
            }
            Role::Assistant => {
                let mut msg_entries = Vec::new();
                let mut msg_texts = Vec::new();
                let mut thought_idx = 0usize;
                let mut group_idx = 0usize;
                let mut text_idx = 0usize;
                let mut running_status: Option<String> = None;

                // Preserve exact block order as emitted by the model!
                for block in &msg.content {
                    match block {
                        ContentBlock::Thinking { text, .. } => {
                            if !text.trim().is_empty() {
                                msg_entries.push(ActivityEntry::Thought {
                                    id: format!("{}-th-{}", msg.id, thought_idx),
                                    text: text.clone(),
                                });
                                thought_idx += 1;
                            }
                        }
                        ContentBlock::ToolCall(tc) if tc.name == "ask_user" => {
                            // Never group `ask_user` inside ActivityGroup: flush any preceding
                            // entries/text first, then emit a standalone AskUser timeline item.
                            flush_activity_entries(
                                &mut items,
                                format!("group-{}-{group_idx}", msg.id),
                                &mut msg_entries,
                                &mut running_status,
                            );
                            group_idx += 1;

                            if !msg_texts.is_empty() {
                                items.push(TimelineItem::AssistantText {
                                    id: format!("text-{}-{text_idx}", msg.id),
                                    text: std::mem::take(&mut msg_texts).join("\n"),
                                });
                                text_idx += 1;
                            }

                            let (mut prompt, mut options, mut allow_multiple, mut allow_freeform) =
                                parse_ask_user_args(&tc.arguments);
                            if let Some(pq) = pending_question.filter(|q| q.tool_call_id == tc.id) {
                                prompt = pq.prompt.clone();
                                options = pq.options.clone();
                                allow_multiple = pq.allow_multiple;
                                allow_freeform = pq.allow_freeform;
                            }

                            let status = match tool_results.get(tc.id.as_str()) {
                                Some((out, _)) => format_ask_user_result(out, &options),
                                None => {
                                    let is_pending = pending_question
                                        .map(|q| q.tool_call_id == tc.id)
                                        .unwrap_or(false)
                                        || live_running_tool
                                            .map(|rt| rt.id == tc.id)
                                            .unwrap_or(false);
                                    if is_pending {
                                        AskUserStatus::Pending
                                    } else {
                                        AskUserStatus::Declined
                                    }
                                }
                            };

                            items.push(TimelineItem::AskUser {
                                id: format!("ask-{}", tc.id),
                                prompt,
                                options,
                                allow_multiple,
                                allow_freeform,
                                status,
                            });
                        }
                        ContentBlock::ToolCall(tc) => {
                            let (output, is_error, running) =
                                match tool_results.get(tc.id.as_str()) {
                                    Some((out, err)) => (Some(out.clone()), *err, false),
                                    None => {
                                        let is_running = live_running_tool
                                            .map(|rt| rt.id == tc.id)
                                            .unwrap_or(false);
                                        (None, false, is_running)
                                    }
                                };
                            let args_pretty = serde_json::to_string_pretty(&tc.arguments)
                                .unwrap_or_else(|_| tc.arguments.to_string());
                            if running {
                                let brief = tool_call_brief(&tc.name, &args_pretty);
                                running_status = Some(format!("{}: {brief}", tc.name));
                            }
                            msg_entries.push(ActivityEntry::ToolCall(GroupedToolCall {
                                id: tc.id.clone(),
                                name: tc.name.clone(),
                                arguments: args_pretty,
                                output,
                                is_error,
                                running,
                            }));
                        }
                        ContentBlock::Text { text } => {
                            if !text.trim().is_empty() {
                                msg_texts.push(text.clone());
                            }
                        }
                        _ => {}
                    }
                }

                flush_activity_entries(
                    &mut items,
                    if group_idx == 0 {
                        format!("group-{}", msg.id)
                    } else {
                        format!("group-{}-{group_idx}", msg.id)
                    },
                    &mut msg_entries,
                    &mut running_status,
                );

                if !msg_texts.is_empty() {
                    items.push(TimelineItem::AssistantText {
                        id: if text_idx == 0 {
                            format!("text-{}", msg.id)
                        } else {
                            format!("text-{}-{text_idx}", msg.id)
                        },
                        text: msg_texts.join("\n"),
                    });
                }
            }
        }
    }

    // Live streaming thinking delta
    if !live_thinking.trim().is_empty() {
        let status = format!("Thinking: {}", compact_preview(live_thinking, 64));
        let live_entry = ActivityEntry::Thought {
            id: "live-thought".to_string(),
            text: live_thinking.to_string(),
        };
        if let Some(TimelineItem::ActivityGroup {
            entries,
            in_progress,
            live_status,
            ..
        }) = items.last_mut()
        {
            entries.push(live_entry);
            *in_progress = true;
            *live_status = Some(status);
        } else {
            items.push(TimelineItem::ActivityGroup {
                id: "group-live".to_string(),
                entries: vec![live_entry],
                in_progress: true,
                live_status: Some(status),
            });
        }
    }

    // Live streaming assistant text
    if !live_text.is_empty() {
        items.push(TimelineItem::AssistantText {
            id: "text-live".to_string(),
            text: live_text.to_string(),
        });
    }

    for (idx, (text, is_error)) in notices.iter().enumerate() {
        items.push(TimelineItem::Notice {
            id: format!("notice-{idx}"),
            text: text.clone(),
            is_error: *is_error,
        });
    }

    // Stacked pending user messages always appear at the very end of the session timeline
    for msg in pending_messages {
        let mut text_parts = Vec::new();
        let mut images = Vec::new();
        let mut files = Vec::new();
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } => text_parts.push(text.as_str()),
                ContentBlock::Image(img) => images.push(img.clone()),
                ContentBlock::File(file) => files.push(file.clone()),
                _ => {}
            }
        }
        items.push(TimelineItem::UserMessage {
            id: format!("pending-user-{}", msg.id),
            message_id: msg.id.clone(),
            text: text_parts.join("\n"),
            images,
            files,
            pending: true,
        });
    }

    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_messages_always_appear_at_end_of_timeline() {
        let history = vec![
            Message::user_text("first question"),
            Message::assistant(vec![ContentBlock::Text {
                text: "working on it".to_string(),
            }]),
        ];
        let pending = vec![
            Message::user_text("queued follow-up 1"),
            Message::user_text("queued follow-up 2"),
        ];
        let notices = vec![("some notice".to_string(), false)];

        let items = build_timeline(
            &history,
            "still thinking...",
            "streaming reply...",
            None,
            None,
            &notices,
            &pending,
        );

        assert!(items.len() >= 5);
        let tail = &items[items.len() - 2..];
        match &tail[0] {
            TimelineItem::UserMessage { text, pending, .. } => {
                assert_eq!(text, "queued follow-up 1");
                assert!(*pending);
            }
            other => panic!("expected pending UserMessage, got {other:?}"),
        }
        match &tail[1] {
            TimelineItem::UserMessage { text, pending, .. } => {
                assert_eq!(text, "queued follow-up 2");
                assert!(*pending);
            }
            other => panic!("expected pending UserMessage, got {other:?}"),
        }
    }

    #[test]
    fn ask_user_is_never_grouped_and_tracks_pending_answered_declined() {
        use jarvis_core::ToolResult;
        use serde_json::json;
        use std::collections::BTreeMap;

        let ask_call_1 = ToolCall {
            id: "call_ask_1".to_string(),
            name: "ask_user".to_string(),
            arguments: json!({
                "prompt": "Pick a mode",
                "options": [
                    { "id": "fast", "label": "Fast mode", "description": "Quick" },
                    { "id": "safe", "label": "Safe mode" }
                ],
                "allow_multiple": false,
                "allow_freeform": true
            }),
            provider_meta: BTreeMap::new(),
        };
        let ask_call_2 = ToolCall {
            id: "call_ask_2".to_string(),
            name: "ask_user".to_string(),
            arguments: json!({ "prompt": "Another question?" }),
            provider_meta: BTreeMap::new(),
        };
        let read_call = ToolCall {
            id: "call_read".to_string(),
            name: "read".to_string(),
            arguments: json!({ "path": "Cargo.toml" }),
            provider_meta: BTreeMap::new(),
        };

        let history = vec![
            Message::assistant(vec![
                ContentBlock::Thinking {
                    text: "Let me check".to_string(),
                    signature: None,
                },
                ContentBlock::ToolCall(ask_call_1),
                ContentBlock::ToolCall(read_call),
            ]),
            Message::tool_result(ToolResult::text(
                "call_ask_1",
                "ask_user",
                "User answered: fast",
            )),
            Message::tool_result(ToolResult::text("call_read", "read", "ok")),
            Message::assistant(vec![ContentBlock::ToolCall(ask_call_2)]),
        ];

        let pending_q = QuestionRequest {
            id: "q2".to_string(),
            session_id: "s1".to_string(),
            tool_call_id: "call_ask_2".to_string(),
            prompt: "Another question?".to_string(),
            options: vec![],
            allow_multiple: false,
            allow_freeform: true,
        };

        // Case 1: call_ask_1 answered (resolved to label), call_ask_2 pending
        let items = build_timeline(&history, "", "", None, Some(&pending_q), &[], &[]);
        assert_eq!(items.len(), 4);
        assert!(matches!(items[0], TimelineItem::ActivityGroup { .. }));
        match &items[1] {
            TimelineItem::AskUser { prompt, status, .. } => {
                assert_eq!(prompt, "Pick a mode");
                assert_eq!(*status, AskUserStatus::Answered("Fast mode".to_string()));
            }
            other => panic!("expected AskUser at index 1, got {other:?}"),
        }
        assert!(matches!(items[2], TimelineItem::ActivityGroup { .. }));
        match &items[3] {
            TimelineItem::AskUser { status, .. } => {
                assert_eq!(*status, AskUserStatus::Pending);
            }
            other => panic!("expected pending AskUser at index 3, got {other:?}"),
        }

        // Case 2: call_ask_2 has no result and is no longer pending -> Declined
        let items_after_interrupt = build_timeline(&history, "", "", None, None, &[], &[]);
        match &items_after_interrupt[3] {
            TimelineItem::AskUser { status, .. } => {
                assert_eq!(*status, AskUserStatus::Declined);
            }
            other => panic!("expected declined AskUser, got {other:?}"),
        }
    }
}
