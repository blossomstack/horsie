//! The Ti bot's oversight of every space (#TiAgent/8).
//!
//! - `ti_spaces_overview` (Ti bot only): every space's issues, running sessions, and maintainer.
//! - `ti_delegate` (Ti bot only): queues a task in a space maintainer's inbox. The maintainer
//!   still owns its space; when its turn on the task ends, the outcome comes back to the Ti
//!   bot's inbox ([`report_delegations`]).
//! - Forwarding: space events at or above the Ti bot's `forward_min_severity` (default urgent)
//!   are copied into the Ti bot's inbox ([`forward_space_event`]). They never wake it on their
//!   own: they go out with its next digest ([`wakes_immediately`]).
//! - `escalate_to_ti` (other spaces' maintainers): a message into the Ti bot's inbox.

use crate::bot_inbox_tool::extract_session_finish_snippet;
use crate::ti_tools::{TiAdminContext, TiStateChange};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use ti_core::{
    BotInboxSettings, BotMeta, Extension, ExtensionContext, Hook, HookAction, InboxMessage,
    InboxSeverity, IssueStatus, ModelRequest, ROOT_SPACE_ID, Result, SpaceMeta, Tool, ToolCall,
    ToolContext, ToolDefinition, ToolResult, ToolRisk,
};
use ti_extensions::SessionStore;

pub const TI_SPACES_OVERVIEW_TOOL_NAME: &str = "ti_spaces_overview";
pub const TI_DELEGATE_TOOL_NAME: &str = "ti_delegate";
pub const ESCALATE_TOOL_NAME: &str = "escalate_to_ti";

/// Source of space events copied into the Ti bot's inbox.
pub const FORWARDED_SOURCE: &str = "space_event";
/// Source of a task the Ti bot queued in a maintainer's inbox.
pub const DELEGATION_SOURCE: &str = "ti_bot";
/// Source of what a maintainer sends the Ti bot (escalations, reports, delegation outcomes).
pub const MAINTAINER_SOURCE: &str = "maintainer";

pub const DELEGATED_TASK_EVENT_TYPE: &str = "delegated_task";
pub const DELEGATION_FINISHED_EVENT_TYPE: &str = "delegation_finished";
pub const DELEGATION_FAILED_EVENT_TYPE: &str = "delegation_failed";
pub const ESCALATION_EVENT_TYPE: &str = "escalation";
pub const MAINTAINER_REPORT_EVENT_TYPE: &str = "maintainer_report";

/// Longest maintainer reply carried in an overview or a delegation outcome.
const REPLY_SNIPPET_MAX_CHARS: usize = 600;

fn ti_bot(store: &SessionStore) -> Option<BotMeta> {
    store.get_space_bot(ROOT_SPACE_ID).ok().flatten()
}

fn truncate_chars(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

fn space_name(store: &SessionStore, space_id: &str) -> String {
    store
        .get_space(space_id)
        .ok()
        .flatten()
        .map_or_else(|| space_id.to_string(), |s| s.name)
}

/// A space by id or (case-insensitive) name.
pub fn resolve_space(store: &SessionStore, reference: &str) -> Option<SpaceMeta> {
    let reference = reference.trim();
    if reference.is_empty() {
        return None;
    }
    if let Ok(Some(space)) = store.get_space(reference) {
        return Some(space);
    }
    store
        .list_spaces()
        .ok()?
        .into_iter()
        .find(|s| s.name.eq_ignore_ascii_case(reference))
}

/// Whether `msg` wakes its bot right away. Events forwarded from other spaces never do: they
/// ride with the Ti bot's next digest, so one urgent burst somewhere doesn't keep waking it.
pub fn wakes_immediately(settings: &BotInboxSettings, msg: &InboxMessage) -> bool {
    msg.source != FORWARDED_SOURCE && settings.should_wake_immediately(&msg.event_type, msg.severity)
}

// ============================================================================
// Forwarding space events to the Ti bot
// ============================================================================

/// Copies a space event into the Ti bot's inbox when its severity reaches the Ti bot's
/// `forward_min_severity` (default `urgent`; configurable with `bot_inbox` `update_settings`).
/// Root-space events are already the Ti bot's own and are not copied. The copy keeps the
/// event type (so the Ti bot's mutes apply) and names the space.
pub fn forward_space_event(
    store: &SessionStore,
    space_id: &str,
    event_type: &str,
    severity: InboxSeverity,
    title: &str,
    body: &str,
    metadata: &Map<String, Value>,
) -> Option<InboxMessage> {
    if space_id == ROOT_SPACE_ID {
        return None;
    }
    let ti = ti_bot(store)?;
    let min = store.get_bot_inbox_forward_min_severity(&ti.id).ok()??;
    if severity < min {
        return None;
    }
    let name = space_name(store, space_id);
    let mut meta = metadata.clone();
    meta.insert("space_id".to_string(), json!(space_id));
    meta.insert("space_name".to_string(), json!(name));
    meta.insert("forwarded".to_string(), json!(true));
    store
        .enqueue_bot_inbox_message(
            &ti.id,
            FORWARDED_SOURCE,
            event_type,
            severity,
            &format!("[{name}] {title}"),
            body,
            &Value::Object(meta).to_string(),
        )
        .ok()
        .flatten()
}

// ============================================================================
// Delegation
// ============================================================================

/// A task queued in a maintainer's inbox by [`delegate_task`].
#[derive(Debug, Clone)]
pub struct Delegation {
    pub delegation_id: String,
    pub space: SpaceMeta,
    pub maintainer: BotMeta,
    pub message: InboxMessage,
}

/// Queues `task` in the inbox of `space_ref`'s maintainer (any space but the root, which is the
/// Ti bot's own). `severity` decides how soon it wakes the maintainer (by its own settings).
pub fn delegate_task(
    store: &SessionStore,
    space_ref: &str,
    title: Option<&str>,
    task: &str,
    severity: InboxSeverity,
) -> std::result::Result<Delegation, String> {
    let task = task.trim();
    if task.is_empty() {
        return Err("`task` must not be empty.".to_string());
    }
    let space =
        resolve_space(store, space_ref).ok_or_else(|| format!("Space '{space_ref}' not found."))?;
    if space.is_root() {
        return Err(
            "The root space \"Ti\" is your own space: handle the task yourself.".to_string(),
        );
    }
    let maintainer = store
        .get_space_bot(&space.id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Space '{}' has no maintainer bot.", space.name))?;
    if maintainer.paused {
        return Err(format!(
            "{} (the maintainer of '{}') is paused. Resume it with `ti_bots` first, or ask the user.",
            maintainer.name, space.name
        ));
    }
    let title = title
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| truncate_chars(t, 120))
        .unwrap_or_else(|| truncate_chars(task.lines().next().unwrap_or(task), 80));
    let delegation_id = uuid::Uuid::new_v4().to_string();
    let body = format!(
        "The Ti bot delegated this task to you (delegation id: {delegation_id}):\n\n{task}\n\n\
         You own this space: plan and carry it out as you see fit (issues, coding sessions). \
         Your reply at the end of this turn goes back to the Ti bot. When the task is done later, \
         or you are blocked or need a user decision, tell the Ti bot with `{ESCALATE_TOOL_NAME}` \
         (`delegation_id`: \"{delegation_id}\")."
    );
    let metadata = json!({
        "delegation_id": delegation_id,
        "space_id": space.id,
        "task_title": title,
    });
    let message = store
        .enqueue_bot_inbox_message(
            &maintainer.id,
            DELEGATION_SOURCE,
            DELEGATED_TASK_EVENT_TYPE,
            severity,
            &format!("Task from the Ti bot: {title}"),
            &body,
            &metadata.to_string(),
        )
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{} could not take the task (paused or removed).", maintainer.name))?;
    Ok(Delegation {
        delegation_id,
        space,
        maintainer,
        message,
    })
}

/// How a maintainer's turn that saw delegated tasks ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DelegationTurnOutcome {
    /// The turn finished (`stopped_by_user`: a user pressed Stop).
    Finished { stopped_by_user: bool },
    /// The turn failed; the task is delivered to the maintainer again at `retry_at`.
    Failed {
        error: String,
        retry_at: DateTime<Utc>,
    },
}

/// Reports the outcome of a maintainer's turn to the Ti bot, once per delegated task among
/// `consumed` (the inbox events that turn saw): `delegation_finished` (info) with the
/// maintainer's reply, or `delegation_failed` (urgent).
pub fn report_delegations(
    store: &SessionStore,
    maintainer: &BotMeta,
    consumed: &[InboxMessage],
    outcome: &DelegationTurnOutcome,
) -> Vec<InboxMessage> {
    if maintainer.space_id == ROOT_SPACE_ID {
        return Vec::new();
    }
    let tasks: Vec<&InboxMessage> = consumed
        .iter()
        .filter(|m| m.event_type == DELEGATED_TASK_EVENT_TYPE && m.source == DELEGATION_SOURCE)
        .collect();
    if tasks.is_empty() {
        return Vec::new();
    }
    let Some(ti) = ti_bot(store) else {
        return Vec::new();
    };
    let name = space_name(store, &maintainer.space_id);
    let reply = match outcome {
        DelegationTurnOutcome::Finished {
            stopped_by_user: false,
        } => {
            let messages = store.load_messages(&maintainer.session_id).unwrap_or_default();
            truncate_chars(&extract_session_finish_snippet(&messages), REPLY_SNIPPET_MAX_CHARS)
        }
        _ => String::new(),
    };
    let mut out = Vec::new();
    for task in tasks {
        let meta: Value = serde_json::from_str(&task.metadata_json).unwrap_or(Value::Null);
        let delegation_id = meta
            .get("delegation_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let task_title = meta
            .get("task_title")
            .and_then(Value::as_str)
            .unwrap_or(task.title.as_str());
        let (event_type, severity, title, body) = match outcome {
            DelegationTurnOutcome::Finished { stopped_by_user } => {
                let body = if *stopped_by_user {
                    format!(
                        "{} was stopped by the user while working on the task (delegation id: {delegation_id}).",
                        maintainer.name
                    )
                } else if reply.is_empty() {
                    format!(
                        "{} finished its turn on the task without a reply (delegation id: {delegation_id}).",
                        maintainer.name
                    )
                } else {
                    format!(
                        "{} finished its turn on the task (delegation id: {delegation_id}).\nReply:\n{reply}",
                        maintainer.name
                    )
                };
                (
                    DELEGATION_FINISHED_EVENT_TYPE,
                    InboxSeverity::Info,
                    format!("[{name}] Maintainer took the task: {task_title}"),
                    body,
                )
            }
            DelegationTurnOutcome::Failed { error, retry_at } => (
                DELEGATION_FAILED_EVENT_TYPE,
                InboxSeverity::Urgent,
                format!("[{name}] Maintainer failed on the task: {task_title}"),
                format!(
                    "{}'s turn on the task failed (delegation id: {delegation_id}):\n{error}\n\
                     It will be delivered to {} again at {}.",
                    maintainer.name,
                    maintainer.name,
                    retry_at.format("%Y-%m-%d %H:%M:%S UTC")
                ),
            ),
        };
        let metadata = json!({
            "delegation_id": delegation_id,
            "space_id": maintainer.space_id,
            "space_name": name,
            "bot_id": maintainer.id,
            "task_message_id": task.id,
        });
        if let Ok(Some(msg)) = store.enqueue_bot_inbox_message(
            &ti.id,
            MAINTAINER_SOURCE,
            event_type,
            severity,
            &title,
            &body,
            &metadata.to_string(),
        ) {
            out.push(msg);
        }
    }
    out
}

// ============================================================================
// Escalation
// ============================================================================

/// What a maintainer tells the Ti bot with [`escalate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalationKind {
    NeedsUserDecision,
    Blocked,
    Report,
}

impl EscalationKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "needs_user_decision" => Some(Self::NeedsUserDecision),
            "blocked" => Some(Self::Blocked),
            "report" => Some(Self::Report),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::NeedsUserDecision => "needs_user_decision",
            Self::Blocked => "blocked",
            Self::Report => "report",
        }
    }

    fn default_severity(self) -> InboxSeverity {
        match self {
            Self::NeedsUserDecision | Self::Blocked => InboxSeverity::Urgent,
            Self::Report => InboxSeverity::Info,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::NeedsUserDecision => "Needs a user decision",
            Self::Blocked => "Blocked",
            Self::Report => "Report",
        }
    }
}

/// Sends `summary` from `maintainer` (another space's maintainer) to the Ti bot's inbox.
pub fn escalate(
    store: &SessionStore,
    maintainer: &BotMeta,
    kind: EscalationKind,
    summary: &str,
    details: Option<&str>,
    delegation_id: Option<&str>,
    severity: Option<InboxSeverity>,
) -> std::result::Result<InboxMessage, String> {
    if maintainer.space_id == ROOT_SPACE_ID {
        return Err("The Ti bot can't escalate to itself.".to_string());
    }
    let summary = summary.trim();
    if summary.is_empty() {
        return Err("`summary` must not be empty.".to_string());
    }
    let ti = ti_bot(store).ok_or_else(|| "The Ti bot was not found.".to_string())?;
    let name = space_name(store, &maintainer.space_id);
    let delegation_id = delegation_id.map(str::trim).filter(|s| !s.is_empty());
    let event_type = match kind {
        EscalationKind::Report => MAINTAINER_REPORT_EVENT_TYPE,
        _ => ESCALATION_EVENT_TYPE,
    };
    let mut body = format!("From {} (maintainer of '{name}'):\n{summary}", maintainer.name);
    if let Some(details) = details.map(str::trim).filter(|s| !s.is_empty()) {
        body.push_str("\n\n");
        body.push_str(details);
    }
    if let Some(id) = delegation_id {
        body.push_str(&format!("\n\n(delegation id: {id})"));
    }
    let metadata = json!({
        "space_id": maintainer.space_id,
        "space_name": name,
        "bot_id": maintainer.id,
        "kind": kind.as_str(),
        "delegation_id": delegation_id,
    });
    store
        .enqueue_bot_inbox_message(
            &ti.id,
            MAINTAINER_SOURCE,
            event_type,
            severity.unwrap_or(kind.default_severity()),
            &format!("[{name}] {}: {}", kind.label(), truncate_chars(summary, 120)),
            &body,
            &metadata.to_string(),
        )
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "The Ti bot is paused; the escalation was dropped.".to_string())
}

// ============================================================================
// Cross-space overview
// ============================================================================

fn status_str(status: IssueStatus) -> &'static str {
    match status {
        IssueStatus::Todo => "todo",
        IssueStatus::InProgress => "in_progress",
        IssueStatus::Review => "review",
        IssueStatus::Done => "done",
    }
}

/// The status of every space (or of `only`): open issues (in progress, review, then todo; up
/// to `issue_limit`), issue counts, active and running sessions, and the maintainer's state
/// and last reply.
pub fn spaces_overview(
    store: &SessionStore,
    only: Option<&SpaceMeta>,
    issue_limit: usize,
) -> Result<Value> {
    let spaces = match only {
        Some(space) => vec![space.clone()],
        None => store.list_spaces()?,
    };
    let running = store.running_session_ids();
    let mut out = Vec::with_capacity(spaces.len());
    for space in spaces {
        let issues = store.list_issues_in_space(&space.id)?;
        let count = |status| issues.iter().filter(|i| i.status == status).count();
        let mut open: Vec<_> = issues
            .iter()
            .filter(|i| i.status != IssueStatus::Done)
            .collect();
        // Stable: keeps the board's order within a column.
        open.sort_by_key(|i| match i.status {
            IssueStatus::InProgress => 0,
            IssueStatus::Review => 1,
            _ => 2,
        });
        let open_issues: Vec<Value> = open
            .iter()
            .take(issue_limit)
            .map(|i| {
                json!({
                    "ref": format!("#{}/{}", space.name, i.number),
                    "title": i.title,
                    "status": status_str(i.status),
                })
            })
            .collect();

        let sessions = store.list_sessions_in_space(&space.id)?;
        let running_sessions: Option<Vec<Value>> = running.as_ref().map(|ids| {
            sessions
                .iter()
                .filter(|s| ids.contains(&s.id))
                .map(|s| json!({ "id": s.id, "title": s.title, "updated_at": s.updated_at }))
                .collect()
        });

        let maintainer = store.get_space_bot(&space.id)?.map(|bot| {
            let session = store.get_session(&bot.session_id).ok().flatten();
            let messages = store.load_messages(&bot.session_id).unwrap_or_default();
            let unread = store
                .list_bot_inbox_messages(&bot.id, true, 1000)
                .map(|m| m.len())
                .unwrap_or(0);
            json!({
                "bot_id": bot.id,
                "name": bot.name,
                "paused": bot.paused,
                "running": running.as_ref().map(|ids| ids.contains(&bot.session_id)),
                "unread_inbox": unread,
                "last_active_at": session.map(|s| s.updated_at),
                "last_reply": truncate_chars(
                    &extract_session_finish_snippet(&messages),
                    REPLY_SNIPPET_MAX_CHARS,
                ),
            })
        });

        out.push(json!({
            "space_id": space.id,
            "name": space.name,
            "is_root": space.is_root(),
            "issues": {
                "todo": count(IssueStatus::Todo),
                "in_progress": count(IssueStatus::InProgress),
                "review": count(IssueStatus::Review),
                "done": count(IssueStatus::Done),
                "open": open_issues,
                "open_not_shown": open.len().saturating_sub(issue_limit),
            },
            "sessions": {
                "active": sessions.len(),
                // `null` when this process runs no sessions (nothing reports them).
                "running": running_sessions,
            },
            "maintainer": maintainer,
        }));
    }
    Ok(json!({ "spaces": out }))
}

// ============================================================================
// Tools
// ============================================================================

fn json_text(call: &ToolCall, payload: &Value) -> ToolResult {
    ToolResult::text(
        &call.id,
        &call.name,
        serde_json::to_string_pretty(payload).unwrap_or_else(|_| payload.to_string()),
    )
}

fn str_arg<'a>(call: &'a ToolCall, key: &str) -> Option<&'a str> {
    call.arguments
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn severity_arg(call: &ToolCall) -> std::result::Result<Option<InboxSeverity>, String> {
    match str_arg(call, "severity") {
        None => Ok(None),
        Some(s) => InboxSeverity::parse(s)
            .map(Some)
            .ok_or_else(|| format!("Invalid `severity` '{s}': expected low, info, warning, or urgent.")),
    }
}

struct TiSpacesOverviewTool {
    store: Arc<SessionStore>,
}

#[async_trait]
impl Tool for TiSpacesOverviewTool {
    fn risk(&self) -> ToolRisk {
        ToolRisk::ReadOnly
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: TI_SPACES_OVERVIEW_TOOL_NAME.to_string(),
            description: "What's going on in every space: open issues (in progress, review, todo), \
                active and running coding sessions, and each space maintainer's state (paused, \
                running, unread inbox, last reply). Read-only; use `ti_delegate` to get a space's \
                maintainer to do something."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "space": {
                        "type": "string",
                        "description": "Only this space (id or name). Default: every space, the root space first."
                    },
                    "issue_limit": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 100,
                        "description": "Most open issues listed per space (default 10)."
                    }
                }
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
        let only = match str_arg(call, "space") {
            Some(reference) => match resolve_space(&self.store, reference) {
                Some(space) => Some(space),
                None => {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Space '{reference}' not found."),
                    ));
                }
            },
            None => None,
        };
        let issue_limit = call
            .arguments
            .get("issue_limit")
            .and_then(Value::as_u64)
            .unwrap_or(10)
            .min(100) as usize;
        let payload = spaces_overview(&self.store, only.as_ref(), issue_limit)?;
        Ok(json_text(call, &payload))
    }
}

struct TiDelegateTool {
    admin: Arc<TiAdminContext>,
}

#[async_trait]
impl Tool for TiDelegateTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: TI_DELEGATE_TOOL_NAME.to_string(),
            description: "Delegate a task to another space's maintainer bot: the task goes into \
                its inbox and wakes it (by its own inbox settings). The maintainer owns its space \
                and decides how to do the task (issues, coding sessions). When its turn on the \
                task ends, its reply comes back to your inbox (`delegation_finished` / \
                `delegation_failed`); later progress arrives via its escalations and reports."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "space": {
                        "type": "string",
                        "description": "Target space (id or name). Not the root space \"Ti\"."
                    },
                    "task": {
                        "type": "string",
                        "description": "What the maintainer should do, with the context it needs."
                    },
                    "title": {
                        "type": "string",
                        "description": "Short title (default: the task's first line)."
                    },
                    "severity": {
                        "type": "string",
                        "enum": ["info", "warning", "urgent"],
                        "description": "Inbox severity (default urgent: wakes the maintainer right away)."
                    }
                },
                "required": ["space", "task"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
        let error = |msg: String| Ok(ToolResult::error(&call.id, &call.name, msg));
        let Some(space) = str_arg(call, "space") else {
            return error("`space` is required.".to_string());
        };
        let Some(task) = str_arg(call, "task") else {
            return error("`task` is required.".to_string());
        };
        let severity = match severity_arg(call) {
            Ok(s) => s.unwrap_or(InboxSeverity::Urgent),
            Err(e) => return error(e),
        };
        match delegate_task(&self.admin.store, space, str_arg(call, "title"), task, severity) {
            Ok(d) => {
                self.admin.emit(TiStateChange::BotInboxUpdated {
                    bot_id: d.maintainer.id.clone(),
                });
                Ok(json_text(
                    call,
                    &json!({
                        "delegation_id": d.delegation_id,
                        "space_id": d.space.id,
                        "space_name": d.space.name,
                        "maintainer": { "bot_id": d.maintainer.id, "name": d.maintainer.name },
                        "inbox_message_id": d.message.id,
                        "severity": d.message.severity,
                    }),
                ))
            }
            Err(e) => error(e),
        }
    }
}

struct EscalateToTiTool {
    admin: Arc<TiAdminContext>,
}

#[async_trait]
impl Tool for EscalateToTiTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: ESCALATE_TOOL_NAME.to_string(),
            description: "Tell the Ti bot (which oversees every space) something that needs it: \
                a decision only the user can make, a blocker (e.g. on another space), or a report \
                on a task it delegated to you (pass its `delegation_id`). It lands in the Ti bot's \
                inbox; urgent ones wake it. You still own your space."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "kind": {
                        "type": "string",
                        "enum": ["needs_user_decision", "blocked", "report"],
                        "description": "needs_user_decision / blocked (urgent by default), or report (info: progress or a delegated task done)."
                    },
                    "summary": {
                        "type": "string",
                        "description": "One or two sentences: what you need, or what happened."
                    },
                    "details": {
                        "type": "string",
                        "description": "Context: options, what you tried, links, issue refs."
                    },
                    "delegation_id": {
                        "type": "string",
                        "description": "The delegation id, when this is about a task the Ti bot delegated."
                    },
                    "severity": {
                        "type": "string",
                        "enum": ["low", "info", "warning", "urgent"],
                        "description": "Overrides the kind's default severity."
                    }
                },
                "required": ["kind", "summary"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let error = |msg: String| Ok(ToolResult::error(&call.id, &call.name, msg));
        let Some(maintainer) = other_space_maintainer(&self.admin.store, &ctx.session_id) else {
            return error(ESCALATE_ONLY_MAINTAINERS.to_string());
        };
        let Some(kind) = str_arg(call, "kind").and_then(EscalationKind::parse) else {
            return error(
                "`kind` must be one of: needs_user_decision, blocked, report.".to_string(),
            );
        };
        let severity = match severity_arg(call) {
            Ok(s) => s,
            Err(e) => return error(e),
        };
        match escalate(
            &self.admin.store,
            &maintainer,
            kind,
            str_arg(call, "summary").unwrap_or_default(),
            str_arg(call, "details"),
            str_arg(call, "delegation_id"),
            severity,
        ) {
            Ok(msg) => {
                self.admin.emit(TiStateChange::BotInboxUpdated {
                    bot_id: msg.bot_id.clone(),
                });
                Ok(json_text(
                    call,
                    &json!({
                        "sent": true,
                        "inbox_message_id": msg.id,
                        "event_type": msg.event_type,
                        "severity": msg.severity,
                    }),
                ))
            }
            Err(e) => error(e),
        }
    }
}

const ESCALATE_ONLY_MAINTAINERS: &str =
    "`escalate_to_ti` is only available to space maintainer bots (other than the Ti bot).";

/// The maintainer bot behind `session_id`, when it maintains a space other than the root.
fn other_space_maintainer(store: &SessionStore, session_id: &str) -> Option<BotMeta> {
    let bot = store.get_bot_by_session_id(session_id).ok().flatten()?;
    if bot.space_id == ROOT_SPACE_ID {
        return None;
    }
    let maintainer = store.get_space_bot(&bot.space_id).ok().flatten()?;
    (maintainer.id == bot.id).then_some(bot)
}

/// Shows `escalate_to_ti` only to other spaces' maintainers. (`ti_*` tools are gated to the
/// Ti bot by `ti_tools`' gate.)
struct EscalateGateHook {
    store: Arc<SessionStore>,
}

#[async_trait]
impl Hook for EscalateGateHook {
    fn id(&self) -> &str {
        "ti.escalate_gate"
    }

    async fn before_model_request(
        &self,
        session_id: &str,
        request: &mut ModelRequest,
    ) -> Result<HookAction> {
        if other_space_maintainer(&self.store, session_id).is_none() {
            request.tools.retain(|t| t.name != ESCALATE_TOOL_NAME);
        }
        Ok(HookAction::Continue)
    }

    async fn before_tool_call(
        &self,
        session_id: &str,
        call: &mut ToolCall,
    ) -> Result<HookAction> {
        if call.name == ESCALATE_TOOL_NAME
            && other_space_maintainer(&self.store, session_id).is_none()
        {
            return Ok(HookAction::Block(ESCALATE_ONLY_MAINTAINERS.to_string()));
        }
        Ok(HookAction::Continue)
    }
}

/// Registers the oversight tools: `ti_spaces_overview`, `ti_delegate`, `escalate_to_ti`.
pub struct OversightExtension {
    admin: Arc<TiAdminContext>,
}

impl OversightExtension {
    pub fn new(admin: Arc<TiAdminContext>) -> Self {
        Self { admin }
    }
}

impl Extension for OversightExtension {
    fn id(&self) -> &str {
        "ti.extension.oversight"
    }

    fn name(&self) -> &str {
        "Ti Bot Oversight of Spaces"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_hook(Arc::new(EscalateGateHook {
            store: self.admin.store.clone(),
        }));
        ctx.register_tool(Arc::new(TiSpacesOverviewTool {
            store: self.admin.store.clone(),
        }));
        ctx.register_tool(Arc::new(TiDelegateTool {
            admin: self.admin.clone(),
        }));
        ctx.register_tool(Arc::new(EscalateToTiTool {
            admin: self.admin.clone(),
        }));
        Ok(())
    }
}

/// Mentioned in `bot_inbox`'s description for the Ti bot's forwarding setting.
pub const FORWARD_SETTING_HELP: &str = "For `update_settings` (Ti bot only): lowest severity of \
    other spaces' events copied into your inbox (default urgent; `off` stops forwarding). They \
    go out with your digests.";
