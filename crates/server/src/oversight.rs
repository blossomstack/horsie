//! The Horsie root bot's oversight of every space (#HorsieDev/8).
//!
//! - `ti_spaces_overview` (Horsie root bot only): every space's issues, running sessions, and maintainer.
//! - `ti_delegate` (Horsie root bot only): queues a task in a space maintainer's inbox. The maintainer
//!   still owns its space; when its turn on the task ends, the outcome comes back to the Ti
//!   bot's inbox ([`report_delegations`]).
//! - Forwarding: space events at or above the Horsie root bot's `forward_min_severity` (default urgent)
//!   are copied into the Horsie root bot's inbox ([`forward_space_event`]). They never wake it on their
//!   own: they go out with its next digest ([`wakes_immediately`]).
//! - `escalate_to_horsie` (other spaces' maintainers): a message into the Horsie root bot's inbox.

use crate::bot_inbox_tool::extract_session_finish_snippet;
use crate::ti_tools::{TiAdminContext, TiStateChange};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use horsie_core::{
    BotInboxSettings, BotMeta, Extension, ExtensionContext, Hook, HookAction, InboxMessage,
    InboxSeverity, IssueStatus, ModelRequest, ROOT_SPACE_ID, Result, SpaceMeta, Tool, ToolCall,
    ToolContext, ToolDefinition, ToolResult, ToolRisk,
};
use horsie_extensions::{
    CheckedInsertOptions, InsertInterSpaceMessageError, InterSpaceMessageKind,
    NewInterSpaceMessage, SessionStore,
};

pub const TI_SPACES_OVERVIEW_TOOL_NAME: &str = "horsie_spaces_overview";
pub const TI_DELEGATE_TOOL_NAME: &str = "horsie_delegate";
pub const ESCALATE_TOOL_NAME: &str = "escalate_to_horsie";

/// Source of space events copied into the Horsie root bot's inbox.
pub const FORWARDED_SOURCE: &str = "space_event";
/// Source of a task the Horsie root bot queued in a maintainer's inbox.
pub const DELEGATION_SOURCE: &str = "ti_bot";
/// Source of what a maintainer sends the Horsie root bot (escalations, reports, delegation outcomes).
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

/// A space by id or (case-insensitive) name (also accepting legacy root aliases `"Ti"` and
/// `"__ti_root__"`).
pub fn resolve_space(store: &SessionStore, reference: &str) -> Option<SpaceMeta> {
    let reference = reference.trim();
    if reference.is_empty() {
        return None;
    }
    if horsie_core::is_root_space_id(reference) {
        return store.get_space(ROOT_SPACE_ID).ok().flatten();
    }
    if let Ok(Some(space)) = store.get_space(reference) {
        return Some(space);
    }
    let spaces = store.list_spaces().ok()?;
    if let Some(found) = spaces
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(reference))
    {
        return Some(found.clone());
    }
    if reference.eq_ignore_ascii_case(horsie_core::LEGACY_ROOT_SPACE_NAME) {
        return store.get_space(ROOT_SPACE_ID).ok().flatten();
    }
    None
}

/// Whether `msg` wakes its bot right away. Events forwarded from other spaces never do: they
/// ride with the Horsie root bot's next digest, so one urgent burst somewhere doesn't keep waking it.
pub fn wakes_immediately(settings: &BotInboxSettings, msg: &InboxMessage) -> bool {
    msg.source != FORWARDED_SOURCE && settings.should_wake_immediately(&msg.event_type, msg.severity)
}

// ============================================================================
// Forwarding space events to the Horsie root bot
// ============================================================================

/// Copies a space event into the Horsie root bot's inbox when its severity reaches the Horsie root bot's
/// `forward_min_severity` (default `urgent`; configurable with `bot_inbox` `update_settings`).
/// Root-space events are already the Horsie root bot's own and are not copied. The copy keeps the
/// event type (so the Horsie root bot's mutes apply) and names the space.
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
/// Horsie root bot's own). `severity` decides how soon it wakes the maintainer (by its own settings).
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
        "Horsie (the root bot) delegated this task to you (delegation id: {delegation_id}):\n\n{task}\n\n\
         You own this space: plan and carry it out as you see fit (issues, coding sessions). \
         Your reply at the end of this turn goes back to Horsie. When the task is done later, \
         or you are blocked or need a user decision, tell Horsie with `{ESCALATE_TOOL_NAME}` \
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
            &format!("Task from Horsie: {title}"),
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

/// Reports the outcome of a maintainer's turn to the Horsie root bot, once per delegated task among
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

/// What a maintainer tells the Horsie root bot with [`escalate`].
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

/// Sends `summary` from `maintainer` (another space's maintainer) to the Horsie root bot's inbox.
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
        return Err("The Horsie root bot can't escalate to itself.".to_string());
    }
    let summary = summary.trim();
    if summary.is_empty() {
        return Err("`summary` must not be empty.".to_string());
    }
    let ti = ti_bot(store).ok_or_else(|| "The Horsie root bot was not found.".to_string())?;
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
        .ok_or_else(|| "The Horsie root bot is paused; the escalation was dropped.".to_string())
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
            Ok(Some(InboxSeverity::Low)) => {
                return error(
                    "Invalid `severity` 'low': delegated tasks must be info, warning, or urgent."
                        .to_string(),
                );
            }
            Ok(s) => s.unwrap_or(InboxSeverity::Urgent),
            Err(e) => return error(e),
        };
        match delegate_task(&self.admin.store, space, str_arg(call, "title"), task, severity) {
            Ok(d) => {
                if let Ok(record) = self.admin.store.insert_inter_space_message(NewInterSpaceMessage {
                    id: None,
                    thread_id: Some(d.delegation_id.clone()),
                    from_space_id: ROOT_SPACE_ID.to_string(),
                    from_bot_id: ti_bot(&self.admin.store).map(|b| b.id),
                    to_space_id: d.space.id.clone(),
                    to_bot_id: Some(d.maintainer.id.clone()),
                    kind: InterSpaceMessageKind::Delegation,
                    subject: str_arg(call, "title")
                        .map(|t| truncate_chars(t, 120))
                        .unwrap_or_else(|| truncate_chars(task.lines().next().unwrap_or(task), 80)),
                    body: task.to_string(),
                    hop_count: 1,
                }) {
                    self.admin
                        .emit(TiStateChange::InterSpaceMessageCreated { message: record });
                }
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
            description: "Tell the Horsie root bot (which oversees every space) something that needs it: \
                a decision only the user can make, a blocker (e.g. on another space), or a report \
                on a task it delegated to you (pass its `delegation_id`). It lands in the Horsie root bot's \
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
                        "description": "The delegation id, when this is about a task the Horsie root bot delegated."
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
        let summary_str = str_arg(call, "summary").unwrap_or_default();
        let details_str = str_arg(call, "details");
        let delegation_id_str = str_arg(call, "delegation_id");
        let msg_kind = match kind {
            EscalationKind::Report => InterSpaceMessageKind::Report,
            EscalationKind::NeedsUserDecision | EscalationKind::Blocked => {
                InterSpaceMessageKind::Escalation
            }
        };
        let log_body = match details_str {
            Some(d) => format!("{summary_str}\n\n{d}"),
            None => summary_str.to_string(),
        };
        // Validate ownership of any supplied `delegation_id` atomically BEFORE sending the
        // inbox message to the Horsie root bot, so a forged delegation_id from another space cannot
        // inject into or spoof another space's delegation thread.
        let logged_record = if !summary_str.trim().is_empty() {
            match self.admin.store.insert_inter_space_message_checked(
                NewInterSpaceMessage {
                    id: None,
                    thread_id: delegation_id_str.map(ToString::to_string),
                    from_space_id: maintainer.space_id.clone(),
                    from_bot_id: Some(maintainer.id.clone()),
                    to_space_id: ROOT_SPACE_ID.to_string(),
                    to_bot_id: ti_bot(&self.admin.store).map(|b| b.id),
                    kind: msg_kind,
                    subject: truncate_chars(summary_str, 120),
                    body: log_body,
                    hop_count: 1,
                },
                CheckedInsertOptions {
                    enforce_participants: true,
                    enforce_hop_limits: false,
                },
            ) {
                Ok(r) => Some(r),
                Err(InsertInterSpaceMessageError::NotParticipant { thread_id, .. }) => {
                    return error(format!(
                        "Access denied: your space is not a participant in delegation/thread '{thread_id}'."
                    ));
                }
                Err(e) => return error(e.to_string()),
            }
        } else {
            None
        };
        match escalate(
            &self.admin.store,
            &maintainer,
            kind,
            summary_str,
            details_str,
            delegation_id_str,
            severity,
        ) {
            Ok(msg) => {
                if let Some(record) = logged_record {
                    self.admin
                        .emit(TiStateChange::InterSpaceMessageCreated { message: record });
                }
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
            Err(e) => {
                if let Some(record) = logged_record {
                    let _ = self.admin.store.delete_inter_space_message(&record.id);
                }
                error(e)
            }
        }
    }
}

const ESCALATE_ONLY_MAINTAINERS: &str =
    "`escalate_to_horsie` is only available to space maintainer bots (other than the Horsie root bot).";

/// The maintainer bot behind `session_id`, when it maintains a space other than the root.
fn other_space_maintainer(store: &SessionStore, session_id: &str) -> Option<BotMeta> {
    let identity = store.resolve_session_identity(session_id).ok().flatten()?;
    match identity.caller_scope() {
        horsie_core::CallerScope::SpaceMaintainer { bot_id, .. } => {
            store.get_bot(&bot_id).ok().flatten()
        }
        horsie_core::CallerScope::RootAdmin { .. }
        | horsie_core::CallerScope::SpaceCoding { .. }
        | horsie_core::CallerScope::LegacyBotOnly { .. } => None,
    }
}

/// Shows `escalate_to_horsie` only to other spaces' maintainers. (`ti_*` tools are gated to the
/// Horsie root bot by `ti_tools`' gate.)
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

/// Registers the oversight tools: `ti_spaces_overview`, `ti_delegate`, `escalate_to_horsie`.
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
        "Horsie Root Bot Oversight of Spaces"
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

/// Mentioned in `bot_inbox`'s description for the Horsie root bot's forwarding setting.
pub const FORWARD_SETTING_HELP: &str = "For `update_settings` (Horsie root bot only): lowest severity of \
    other spaces' events copied into your inbox (default urgent; `off` stops forwarding). They \
    go out with your digests.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot_inbox_tool::{
        BotInboxExtension, BotInboxWakeupMode, claim_bot_inbox_wakeup, claim_due_digest_wakeups,
        enqueue_space_session_event,
    };
    use crate::settings::SettingsService;
    use crate::ti_tools::TiAdminExtension;
    use chrono::Duration;
    use std::collections::HashSet;
    use std::path::PathBuf;
    use horsie_core::{
        ContentBlock, ExtensionHost, Message, ProviderRegistry, QuestionBroker, Role,
        ThinkingLevel, ToolRegistry,
    };
    use horsie_extensions::BUILTIN_TI_SESSION_ID;
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("{prefix}-{}", horsie_core::new_id()));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Harness {
        _dir: TempDir,
        store: Arc<SessionStore>,
        admin: Arc<TiAdminContext>,
        changes_rx: broadcast::Receiver<TiStateChange>,
        host: Arc<ExtensionHost>,
    }

    impl Harness {
        fn new() -> Self {
            let dir = TempDir::new("ti-oversight-test");
            let store = SessionStore::open(&dir.0).expect("open store");
            store
                .ensure_space_bot(ROOT_SPACE_ID, ThinkingLevel::Medium)
                .expect("ensure Horsie root bot");
            let (changes_tx, changes_rx) = broadcast::channel(64);
            let providers = ProviderRegistry::new();
            let settings = SettingsService::load(store.clone(), providers.clone(), changes_tx.clone());
            let admin = TiAdminContext::new(store.clone(), settings, changes_tx);
            let tools = ToolRegistry::new();
            let host = ExtensionHost::new(tools, providers);
            host.register_extension(Arc::new(TiAdminExtension::new(admin.clone())))
                .expect("register ti admin");
            host.register_extension(Arc::new(OversightExtension::new(admin.clone())))
                .expect("register oversight");
            host.register_extension(Arc::new(BotInboxExtension::new(store.clone())))
                .expect("register bot inbox");
            Self {
                _dir: dir,
                store,
                admin,
                changes_rx,
                host,
            }
        }

        fn ti_bot(&self) -> BotMeta {
            self.store
                .get_space_bot(ROOT_SPACE_ID)
                .unwrap()
                .expect("Horsie root bot")
        }

        fn create_space_with_maintainer(&self, name: &str) -> (SpaceMeta, BotMeta) {
            let space = self.store.create_space(name).expect("create space");
            let bot = self
                .store
                .ensure_space_bot(&space.id, ThinkingLevel::Medium)
                .expect("create maintainer");
            (space, bot)
        }

        async fn call_tool(
            &self,
            session_id: &str,
            tool_name: &str,
            arguments: Value,
        ) -> ToolResult {
            let tool = self.host.tools.get(tool_name).expect("tool registered");
            let call = ToolCall {
                id: format!("call-{}", horsie_core::new_id()),
                name: tool_name.to_string(),
                arguments,
                provider_meta: Default::default(),
            };
            let (events, _) = broadcast::channel(8);
            let ctx = ToolContext {
                session_id: session_id.to_string(),
                working_dir: self.admin.data_dir.clone(),
                cancel: CancellationToken::new(),
                question_broker: QuestionBroker::new(),
                events,
                subagent_executor: None,
            };
            tool.execute(&call, &ctx).await.expect("tool execute")
        }

        async fn run_before_model_request(&self, session_id: &str, req: &mut ModelRequest) {
            for hook in self.host.hooks() {
                hook.before_model_request(session_id, req).await.unwrap();
            }
        }

        async fn run_before_tool_call(&self, session_id: &str, call: &mut ToolCall) -> HookAction {
            for hook in self.host.hooks() {
                let action = hook.before_tool_call(session_id, call).await.unwrap();
                if matches!(action, HookAction::Block(_)) {
                    return action;
                }
            }
            HookAction::Continue
        }
    }

    fn result_text(res: &ToolResult) -> String {
        res.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn parse_json(res: &ToolResult) -> Value {
        let text = result_text(res);
        assert!(!res.is_error, "expected ok tool result, got error: {text}");
        serde_json::from_str(&text).expect("valid json result")
    }

    #[tokio::test]
    async fn overview_lists_spaces_issues_running_sessions_and_maintainer() {
        let h = Harness::new();
        let (alpha, alpha_bot) = h.create_space_with_maintainer("Alpha");
        let (beta, beta_bot) = h.create_space_with_maintainer("Beta");

        // Issues in Alpha across all 4 columns.
        h.store
            .create_issue(&alpha.id, "Todo 1", "", IssueStatus::Todo, None)
            .unwrap();
        h.store
            .create_issue(&alpha.id, "In progress 1", "", IssueStatus::InProgress, None)
            .unwrap();
        h.store
            .create_issue(&alpha.id, "Review 1", "", IssueStatus::Review, None)
            .unwrap();
        h.store
            .create_issue(&alpha.id, "Done 1", "", IssueStatus::Done, None)
            .unwrap();

        // Coding session + assistant reply on Alpha's maintainer.
        let coding = h
            .store
            .create_session_in_space(&alpha.id, Some("Fix login".into()), "demo", "demo-1")
            .unwrap();
        h.store
            .append_message(
                &alpha_bot.session_id,
                &Message::new(
                    Role::Assistant,
                    vec![ContentBlock::Text {
                        text: "Opened PR #12 for login.".into(),
                    }],
                ),
            )
            .unwrap();
        h.store
            .enqueue_bot_inbox_message(
                &alpha_bot.id,
                "system",
                "session_finished",
                InboxSeverity::Info,
                "Done",
                "body",
                "{}",
            )
            .unwrap();
        h.store.set_bot_paused(&beta_bot.id, true, Utc::now()).unwrap();

        // Without running sessions probe, `running` is null.
        let no_probe = parse_json(
            &h.call_tool(
                BUILTIN_TI_SESSION_ID,
                TI_SPACES_OVERVIEW_TOOL_NAME,
                json!({ "space": "alpha" }),
            )
            .await,
        );
        let alpha_view = &no_probe["spaces"][0];
        assert!(alpha_view["sessions"]["running"].is_null());
        assert!(alpha_view["maintainer"]["running"].is_null());

        // Wire probe reporting `coding` and `alpha_bot.session_id` as running.
        let running_ids: HashSet<String> =
            [coding.id.clone(), alpha_bot.session_id.clone()].into_iter().collect();
        h.store
            .set_running_sessions_probe(Arc::new(move || running_ids.clone()));

        let all = parse_json(
            &h.call_tool(
                BUILTIN_TI_SESSION_ID,
                TI_SPACES_OVERVIEW_TOOL_NAME,
                json!({ "issue_limit": 2 }),
            )
            .await,
        );
        let spaces = all["spaces"].as_array().unwrap();
        assert_eq!(spaces[0]["space_id"], ROOT_SPACE_ID);
        assert_eq!(spaces[0]["is_root"], true);

        let a = spaces.iter().find(|s| s["space_id"] == alpha.id).unwrap();
        assert_eq!(a["issues"]["todo"], 1);
        assert_eq!(a["issues"]["in_progress"], 1);
        assert_eq!(a["issues"]["review"], 1);
        assert_eq!(a["issues"]["done"], 1);
        assert_eq!(a["issues"]["open_not_shown"], 1);
        let open = a["issues"]["open"].as_array().unwrap();
        assert_eq!(open.len(), 2);
        assert_eq!(open[0]["status"], "in_progress");
        assert_eq!(open[1]["status"], "review");
        assert_eq!(a["sessions"]["running"].as_array().unwrap().len(), 1);
        assert_eq!(a["sessions"]["running"][0]["id"], coding.id);
        assert_eq!(a["maintainer"]["paused"], false);
        assert_eq!(a["maintainer"]["running"], true);
        assert_eq!(a["maintainer"]["unread_inbox"], 1);
        assert_eq!(a["maintainer"]["last_reply"], "Opened PR #12 for login.");

        let b = spaces.iter().find(|s| s["space_id"] == beta.id).unwrap();
        assert_eq!(b["maintainer"]["paused"], true);
        assert_eq!(b["maintainer"]["running"], false);

        // Unknown space returns tool error.
        let missing = h
            .call_tool(
                BUILTIN_TI_SESSION_ID,
                TI_SPACES_OVERVIEW_TOOL_NAME,
                json!({ "space": "does-not-exist" }),
            )
            .await;
        assert!(missing.is_error);
        assert!(result_text(&missing).contains("not found"));
    }

    #[tokio::test]
    async fn delegate_queues_task_in_maintainer_inbox_and_validates_target() {
        let mut h = Harness::new();
        let (alpha, alpha_bot) = h.create_space_with_maintainer("Alpha");
        let (paused_space, paused_bot) = h.create_space_with_maintainer("PausedSpace");
        h.store.set_bot_paused(&paused_bot.id, true, Utc::now()).unwrap();

        let res = parse_json(
            &h.call_tool(
                BUILTIN_TI_SESSION_ID,
                TI_DELEGATE_TOOL_NAME,
                json!({
                    "space": "alpha",
                    "title": "Fix flaky test",
                    "task": "Investigate and fix the flaky test in auth.",
                    "severity": "warning"
                }),
            )
            .await,
        );
        let delegation_id = res["delegation_id"].as_str().unwrap();
        assert!(!delegation_id.is_empty());
        assert_eq!(res["space_id"], alpha.id);
        assert_eq!(res["maintainer"]["bot_id"], alpha_bot.id);
        assert_eq!(res["severity"], "warning");

        // Broadcast notifications fired: inter-space log event + inbox update for Alpha's maintainer.
        match h.changes_rx.try_recv().expect("inter-space message event") {
            TiStateChange::InterSpaceMessageCreated { message } => {
                assert_eq!(message.thread_id, delegation_id);
                assert_eq!(message.kind, InterSpaceMessageKind::Delegation);
                assert_eq!(message.to_space_id, alpha.id);
            }
            other => panic!("unexpected change: {other:?}"),
        }
        match h.changes_rx.try_recv().expect("inbox update event") {
            TiStateChange::BotInboxUpdated { bot_id } => assert_eq!(bot_id, alpha_bot.id),
            other => panic!("unexpected change: {other:?}"),
        }

        let msgs = h.store.list_bot_inbox_messages(&alpha_bot.id, true, 10).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].source, DELEGATION_SOURCE);
        assert_eq!(msgs[0].event_type, DELEGATED_TASK_EVENT_TYPE);
        assert_eq!(msgs[0].severity, InboxSeverity::Warning);
        assert!(msgs[0].title.contains("Fix flaky test"));
        assert!(msgs[0].body.contains(delegation_id));
        let meta: Value = serde_json::from_str(&msgs[0].metadata_json).unwrap();
        assert_eq!(meta["delegation_id"], delegation_id);
        assert_eq!(meta["space_id"], alpha.id);

        // Reject root space by name or id.
        for root_ref in ["Ti", ROOT_SPACE_ID] {
            let err = h
                .call_tool(
                    BUILTIN_TI_SESSION_ID,
                    TI_DELEGATE_TOOL_NAME,
                    json!({ "space": root_ref, "task": "Do it" }),
                )
                .await;
            assert!(err.is_error, "root space '{root_ref}' must be rejected");
        }

        // Reject paused maintainer, unknown space, empty task, invalid severity.
        let paused_err = h
            .call_tool(
                BUILTIN_TI_SESSION_ID,
                TI_DELEGATE_TOOL_NAME,
                json!({ "space": paused_space.id, "task": "Work" }),
            )
            .await;
        assert!(paused_err.is_error);
        assert!(result_text(&paused_err).contains("paused"));

        let empty_err = h
            .call_tool(
                BUILTIN_TI_SESSION_ID,
                TI_DELEGATE_TOOL_NAME,
                json!({ "space": "alpha", "task": "   " }),
            )
            .await;
        assert!(empty_err.is_error);

        for bad_sev in ["critical", "low"] {
            let sev_err = h
                .call_tool(
                    BUILTIN_TI_SESSION_ID,
                    TI_DELEGATE_TOOL_NAME,
                    json!({ "space": "alpha", "task": "Work", "severity": bad_sev }),
                )
                .await;
            assert!(sev_err.is_error, "severity '{bad_sev}' must be rejected");
        }
    }

    #[test]
    fn report_delegations_sends_finished_stopped_and_failed_outcomes() {
        let h = Harness::new();
        let ti = h.ti_bot();
        let (_alpha, alpha_bot) = h.create_space_with_maintainer("Alpha");

        let d = delegate_task(
            &h.store,
            "Alpha",
            Some("Audit deps"),
            "Run cargo audit.",
            InboxSeverity::Urgent,
        )
        .unwrap();
        let non_delegation = h
            .store
            .enqueue_bot_inbox_message(
                &alpha_bot.id,
                "system",
                "session_finished",
                InboxSeverity::Info,
                "Other",
                "body",
                "{}",
            )
            .unwrap()
            .unwrap();

        h.store
            .append_message(
                &alpha_bot.session_id,
                &Message::new(
                    Role::Assistant,
                    vec![ContentBlock::Text {
                        text: "No advisories found.".into(),
                    }],
                ),
            )
            .unwrap();

        let consumed = vec![d.message.clone(), non_delegation];

        // 1. Finished normally -> Info with reply snippet.
        let finished = report_delegations(
            &h.store,
            &alpha_bot,
            &consumed,
            &DelegationTurnOutcome::Finished {
                stopped_by_user: false,
            },
        );
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].bot_id, ti.id);
        assert_eq!(finished[0].source, MAINTAINER_SOURCE);
        assert_eq!(finished[0].event_type, DELEGATION_FINISHED_EVENT_TYPE);
        assert_eq!(finished[0].severity, InboxSeverity::Info);
        assert!(finished[0].title.contains("[Alpha]"));
        assert!(finished[0].body.contains(&d.delegation_id));
        assert!(finished[0].body.contains("No advisories found."));

        // 2. Stopped by user -> Info noting user stop.
        let stopped = report_delegations(
            &h.store,
            &alpha_bot,
            &consumed,
            &DelegationTurnOutcome::Finished {
                stopped_by_user: true,
            },
        );
        assert_eq!(stopped.len(), 1);
        assert_eq!(stopped[0].event_type, DELEGATION_FINISHED_EVENT_TYPE);
        assert!(stopped[0].body.contains("stopped by the user"));

        // 3. Failed -> Urgent with error and retry timestamp.
        let retry_at = Utc::now() + Duration::seconds(60);
        let failed = report_delegations(
            &h.store,
            &alpha_bot,
            &consumed,
            &DelegationTurnOutcome::Failed {
                error: "rate limited".into(),
                retry_at,
            },
        );
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].event_type, DELEGATION_FAILED_EVENT_TYPE);
        assert_eq!(failed[0].severity, InboxSeverity::Urgent);
        assert!(failed[0].body.contains("rate limited"));

        // 4. Root bot never reports delegations to itself.
        let root_none = report_delegations(
            &h.store,
            &ti,
            &consumed,
            &DelegationTurnOutcome::Finished {
                stopped_by_user: false,
            },
        );
        assert!(root_none.is_empty());
    }

    #[tokio::test]
    async fn escalate_to_ti_routes_from_maintainers_and_rejects_others() {
        let mut h = Harness::new();
        let ti = h.ti_bot();
        let (alpha, alpha_bot) = h.create_space_with_maintainer("Alpha");
        let regular = h
            .store
            .create_session_in_space(&alpha.id, Some("Regular".into()), "demo", "demo-1")
            .unwrap();

        // Maintainer escalates needs_user_decision -> urgent `escalation`.
        let esc = parse_json(
            &h.call_tool(
                &alpha_bot.session_id,
                ESCALATE_TOOL_NAME,
                json!({
                    "kind": "needs_user_decision",
                    "summary": "Should we drop SQLite 3.35 support?",
                    "details": "Option A: keep compat. Option B: drop it."
                }),
            )
            .await,
        );
        assert_eq!(esc["sent"], true);
        assert_eq!(esc["event_type"], ESCALATION_EVENT_TYPE);
        assert_eq!(esc["severity"], "urgent");

        match h.changes_rx.try_recv().expect("inter-space message event") {
            TiStateChange::InterSpaceMessageCreated { message } => {
                assert_eq!(message.kind, InterSpaceMessageKind::Escalation);
                assert_eq!(message.from_space_id, alpha.id);
                assert_eq!(message.to_space_id, ROOT_SPACE_ID);
            }
            other => panic!("unexpected change: {other:?}"),
        }
        match h.changes_rx.try_recv().expect("ti inbox event") {
            TiStateChange::BotInboxUpdated { bot_id } => assert_eq!(bot_id, ti.id),
            other => panic!("unexpected change: {other:?}"),
        }

        // Maintainer sends report with delegation_id -> info `maintainer_report`.
        let rep = parse_json(
            &h.call_tool(
                &alpha_bot.session_id,
                ESCALATE_TOOL_NAME,
                json!({
                    "kind": "report",
                    "summary": "PR #55 merged and verified.",
                    "delegation_id": "del-123"
                }),
            )
            .await,
        );
        assert_eq!(rep["event_type"], MAINTAINER_REPORT_EVENT_TYPE);
        assert_eq!(rep["severity"], "info");

        let ti_msgs = h.store.list_bot_inbox_messages(&ti.id, true, 10).unwrap();
        assert_eq!(ti_msgs.len(), 2);
        assert!(ti_msgs.iter().any(|m| {
            m.event_type == ESCALATION_EVENT_TYPE
                && m.source == MAINTAINER_SOURCE
                && m.title.contains("[Alpha]")
                && m.body.contains("Option A")
        }));
        assert!(ti_msgs.iter().any(|m| {
            m.event_type == MAINTAINER_REPORT_EVENT_TYPE
                && m.body.contains("del-123")
        }));

        // Horsie root bot itself and regular sessions are rejected.
        let ti_err = h
            .call_tool(
                BUILTIN_TI_SESSION_ID,
                ESCALATE_TOOL_NAME,
                json!({ "kind": "blocked", "summary": "self" }),
            )
            .await;
        assert!(ti_err.is_error);

        let reg_err = h
            .call_tool(
                &regular.id,
                ESCALATE_TOOL_NAME,
                json!({ "kind": "blocked", "summary": "regular" }),
            )
            .await;
        assert!(reg_err.is_error);

        // Paused Horsie root bot drops escalation with an error.
        h.store.set_bot_paused(&ti.id, true, Utc::now()).unwrap();
        let paused_err = h
            .call_tool(
                &alpha_bot.session_id,
                ESCALATE_TOOL_NAME,
                json!({ "kind": "blocked", "summary": "waiting" }),
            )
            .await;
        assert!(paused_err.is_error);
        assert!(result_text(&paused_err).contains("paused"));
    }

    #[tokio::test]
    async fn gates_isolate_oversight_tools_by_role() {
        let h = Harness::new();
        let (alpha, alpha_bot) = h.create_space_with_maintainer("Alpha");
        let regular = h
            .store
            .create_session_in_space(&alpha.id, Some("Regular".into()), "demo", "demo-1")
            .unwrap();

        let make_req = || ModelRequest {
            model: "demo-1".into(),
            system_prompt: None,
            messages: vec![],
            tools: h.host.tools.definitions(),
            thinking_level: Some(ThinkingLevel::Off),
            max_tokens: None,
            temperature: None,
            provider_options: Default::default(),
        };

        // 1. Horsie root bot sees ti_spaces_overview & ti_delegate, NOT escalate_to_horsie.
        let mut ti_req = make_req();
        h.run_before_model_request(BUILTIN_TI_SESSION_ID, &mut ti_req)
            .await;
        let ti_names: Vec<&str> = ti_req.tools.iter().map(|t| t.name.as_str()).collect();
        assert!(ti_names.contains(&TI_SPACES_OVERVIEW_TOOL_NAME));
        assert!(ti_names.contains(&TI_DELEGATE_TOOL_NAME));
        assert!(!ti_names.contains(&ESCALATE_TOOL_NAME));

        let mut esc_call = ToolCall {
            id: "c1".into(),
            name: ESCALATE_TOOL_NAME.into(),
            arguments: json!({ "kind": "blocked", "summary": "x" }),
            provider_meta: Default::default(),
        };
        assert!(matches!(
            h.run_before_tool_call(BUILTIN_TI_SESSION_ID, &mut esc_call)
                .await,
            HookAction::Block(_)
        ));

        // 2. Space maintainer sees escalate_to_horsie, NOT ti_spaces_overview / ti_delegate.
        let mut maint_req = make_req();
        h.run_before_model_request(&alpha_bot.session_id, &mut maint_req)
            .await;
        let maint_names: Vec<&str> = maint_req.tools.iter().map(|t| t.name.as_str()).collect();
        assert!(maint_names.contains(&ESCALATE_TOOL_NAME));
        assert!(!maint_names.contains(&TI_SPACES_OVERVIEW_TOOL_NAME));
        assert!(!maint_names.contains(&TI_DELEGATE_TOOL_NAME));

        for blocked in [TI_SPACES_OVERVIEW_TOOL_NAME, TI_DELEGATE_TOOL_NAME] {
            let mut call = ToolCall {
                id: "c2".into(),
                name: blocked.into(),
                arguments: json!({}),
                provider_meta: Default::default(),
            };
            assert!(matches!(
                h.run_before_tool_call(&alpha_bot.session_id, &mut call)
                    .await,
                HookAction::Block(_)
            ));
        }

        // 3. Regular coding session sees NONE of the three and is blocked from all three.
        let mut reg_req = make_req();
        h.run_before_model_request(&regular.id, &mut reg_req).await;
        let reg_names: Vec<&str> = reg_req.tools.iter().map(|t| t.name.as_str()).collect();
        assert!(!reg_names.contains(&TI_SPACES_OVERVIEW_TOOL_NAME));
        assert!(!reg_names.contains(&TI_DELEGATE_TOOL_NAME));
        assert!(!reg_names.contains(&ESCALATE_TOOL_NAME));

        for blocked in [
            TI_SPACES_OVERVIEW_TOOL_NAME,
            TI_DELEGATE_TOOL_NAME,
            ESCALATE_TOOL_NAME,
        ] {
            let mut call = ToolCall {
                id: "c3".into(),
                name: blocked.into(),
                arguments: json!({}),
                provider_meta: Default::default(),
            };
            assert!(matches!(
                h.run_before_tool_call(&regular.id, &mut call).await,
                HookAction::Block(_)
            ));
        }
    }

    #[tokio::test]
    async fn forwarding_respects_threshold_digest_only_wakeup_and_bot_inbox_settings() {
        let h = Harness::new();
        let ti = h.ti_bot();
        let (alpha, alpha_bot) = h.create_space_with_maintainer("Alpha");
        let alpha_sess = h
            .store
            .create_session_in_space(&alpha.id, Some("Build".into()), "demo", "demo-1")
            .unwrap();
        let root_sess = h
            .store
            .create_session_in_space(ROOT_SPACE_ID, Some("Root work".into()), "demo", "demo-1")
            .unwrap();

        // Default: urgent forwarded, info not forwarded, root space not duplicated.
        enqueue_space_session_event(
            &h.store,
            &alpha_sess,
            "session_finished",
            InboxSeverity::Info,
            "Session finished: Build",
            "ok",
            json!({}),
        );
        assert!(h.store.list_bot_inbox_messages(&ti.id, true, 10).unwrap().is_empty());

        enqueue_space_session_event(
            &h.store,
            &alpha_sess,
            "session_failed",
            InboxSeverity::Urgent,
            "Session failed: Build",
            "boom",
            json!({}),
        );
        let forwarded = h.store.list_bot_inbox_messages(&ti.id, true, 10).unwrap();
        assert_eq!(forwarded.len(), 1);
        assert_eq!(forwarded[0].source, FORWARDED_SOURCE);
        assert_eq!(forwarded[0].event_type, "session_failed");
        assert_eq!(forwarded[0].severity, InboxSeverity::Urgent);
        assert!(forwarded[0].title.starts_with("[Alpha] "));
        let meta: Value = serde_json::from_str(&forwarded[0].metadata_json).unwrap();
        assert_eq!(meta["forwarded"], true);
        assert_eq!(meta["space_id"], alpha.id);

        // Forwarded urgent events never wake Horsie root bot immediately, only on digest.
        let ti_settings = h.store.get_bot_inbox_settings(&ti.id).unwrap();
        assert!(!wakes_immediately(&ti_settings, &forwarded[0]));
        assert!(
            claim_bot_inbox_wakeup(
                &h.store,
                &ti.id,
                BotInboxWakeupMode::Immediate,
                false,
                Utc::now()
            )
            .unwrap()
            .is_none()
        );
        let due = claim_due_digest_wakeups(
            &h.store,
            Utc::now() + Duration::seconds(ti_settings.digest_interval_secs as i64 + 1),
        );
        assert!(due.iter().any(|w| w.bot.id == ti.id && w.is_digest));

        // Root-space session failure lands once in Horsie root bot's inbox (not forwarded/duplicated).
        enqueue_space_session_event(
            &h.store,
            &root_sess,
            "session_failed",
            InboxSeverity::Urgent,
            "Session failed: Root work",
            "root boom",
            json!({}),
        );
        let root_unread: Vec<_> = h
            .store
            .list_bot_inbox_messages(&ti.id, true, 20)
            .unwrap()
            .into_iter()
            .filter(|m| m.title.contains("Root work"))
            .collect();
        assert_eq!(root_unread.len(), 1);
        assert_ne!(root_unread[0].source, FORWARDED_SOURCE);

        // `bot_inbox` get_settings / update_settings exposes `forward_min_severity` only on Horsie root bot.
        let ti_get = parse_json(
            &h.call_tool(
                BUILTIN_TI_SESSION_ID,
                "bot_inbox",
                json!({ "action": "get_settings" }),
            )
            .await,
        );
        assert_eq!(ti_get["forward_min_severity"], "urgent");

        let maint_get = parse_json(
            &h.call_tool(
                &alpha_bot.session_id,
                "bot_inbox",
                json!({ "action": "get_settings" }),
            )
            .await,
        );
        assert!(maint_get.get("forward_min_severity").is_none());

        let maint_upd = h
            .call_tool(
                &alpha_bot.session_id,
                "bot_inbox",
                json!({ "action": "update_settings", "forward_min_severity": "info" }),
            )
            .await;
        assert!(maint_upd.is_error);

        // Lower threshold to `info` -> info events are now forwarded.
        let ti_upd = parse_json(
            &h.call_tool(
                BUILTIN_TI_SESSION_ID,
                "bot_inbox",
                json!({ "action": "update_settings", "forward_min_severity": "info" }),
            )
            .await,
        );
        assert_eq!(ti_upd["forward_min_severity"], "info");

        enqueue_space_session_event(
            &h.store,
            &alpha_sess,
            "session_finished",
            InboxSeverity::Info,
            "Session finished: Build 2",
            "ok 2",
            json!({}),
        );
        assert!(
            h.store
                .list_bot_inbox_messages(&ti.id, true, 50)
                .unwrap()
                .iter()
                .any(|m| m.source == FORWARDED_SOURCE && m.title.contains("Build 2"))
        );

        // Turn forwarding `off` -> even urgent events are not forwarded.
        let ti_off = parse_json(
            &h.call_tool(
                BUILTIN_TI_SESSION_ID,
                "bot_inbox",
                json!({ "action": "update_settings", "forward_min_severity": "off" }),
            )
            .await,
        );
        assert_eq!(ti_off["forward_min_severity"], "off");

        enqueue_space_session_event(
            &h.store,
            &alpha_sess,
            "session_failed",
            InboxSeverity::Urgent,
            "Session failed: Build 3",
            "boom 3",
            json!({}),
        );
        assert!(
            !h.store
                .list_bot_inbox_messages(&ti.id, true, 50)
                .unwrap()
                .iter()
                .any(|m| m.title.contains("Build 3"))
        );

        // Re-enable `urgent` and pause Alpha's maintainer: urgent failure is STILL forwarded to Horsie root bot.
        parse_json(
            &h.call_tool(
                BUILTIN_TI_SESSION_ID,
                "bot_inbox",
                json!({ "action": "update_settings", "forward_min_severity": "urgent" }),
            )
            .await,
        );
        h.store.set_bot_paused(&alpha_bot.id, true, Utc::now()).unwrap();
        let maint_msg = enqueue_space_session_event(
            &h.store,
            &alpha_sess,
            "session_failed",
            InboxSeverity::Urgent,
            "Session failed: Build 4",
            "boom 4",
            json!({}),
        );
        assert!(maint_msg.is_none());
        assert!(
            h.store
                .list_bot_inbox_messages(&ti.id, true, 50)
                .unwrap()
                .iter()
                .any(|m| m.source == FORWARDED_SOURCE && m.title.contains("Build 4"))
        );
    }
}
