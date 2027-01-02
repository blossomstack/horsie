#![allow(dead_code)]
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use horsie_core::{
    BotInboxSettings, BotMeta, ROOT_SPACE_ID, Extension, ExtensionContext, Hook, HookAction, InboxMessage, InboxSeverity, IssueMeta,
    IssueStatus, Message, ModelRequest, Result, Role, SessionMeta, StopReason, Tool, ToolCall,
    ToolContext, ToolDefinition, ToolResult, ToolRisk,
};
use horsie_extensions::{ScheduledTask, SessionStore};
use serde_json::{Value, json};
use std::sync::Arc;

pub const BOT_INBOX_TOOL_NAME: &str = "bot_inbox";
pub const APP_STARTED_EVENT_TYPE: &str = "app_started";
pub const BOT_RESUMED_EVENT_TYPE: &str = "bot_resumed";
pub const SCHEDULE_FIRED_EVENT_TYPE: &str = "schedule_fired";
pub const ISSUE_CREATED_EVENT_TYPE: &str = "issue_created";
pub const ISSUE_UPDATED_EVENT_TYPE: &str = "issue_updated";
pub const ISSUE_MOVED_EVENT_TYPE: &str = "issue_moved";
pub const ISSUE_REORDERED_EVENT_TYPE: &str = "issue_reordered";
pub const ISSUE_DELETED_EVENT_TYPE: &str = "issue_deleted";
pub const SESSION_FINISHED_EVENT_TYPE: &str = "session_finished";
pub const SESSION_FAILED_EVENT_TYPE: &str = "session_failed";
pub const SESSION_INTERRUPTED_EVENT_TYPE: &str = "session_interrupted";
pub const SESSION_WAITING_FOR_INPUT_EVENT_TYPE: &str = "session_waiting_for_input";

/// Controls whether wake-up evaluation checks for an immediate threshold breach or a periodic digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotInboxWakeupMode {
    Immediate,
    Digest,
}

/// A claimed, coalesced inbox wake-up ready to dispatch to a bot session.
#[derive(Debug, Clone)]
pub struct BotInboxWakeup {
    pub bot: BotMeta,
    pub messages: Vec<InboxMessage>,
    pub prompt: String,
    pub is_digest: bool,
}

/// Formats one or more inbox messages into a single clean wake-up prompt for the bot.
pub fn format_coalesced_wakeup(messages: &[InboxMessage], is_digest: bool) -> String {
    let header = if is_digest {
        format!(
            "[Bot Inbox Digest: {} new notification{}]",
            messages.len(),
            if messages.len() == 1 { "" } else { "s" }
        )
    } else {
        let label = if messages.iter().any(|m| m.severity == InboxSeverity::Urgent) {
            "Bot Inbox Urgent Wake-Up"
        } else {
            "Bot Inbox Wake-Up"
        };
        format!(
            "[{label}: {} notification{}]",
            messages.len(),
            if messages.len() == 1 { "" } else { "s" }
        )
    };

    let mut lines = Vec::with_capacity(messages.len() + 3);
    lines.push(header);
    for (idx, msg) in messages.iter().enumerate() {
        let ts = msg.created_at.format("%Y-%m-%d %H:%M:%S UTC");
        let mut entry = format!(
            "{}. [{}][{}] {} (id: {}, at: {})",
            idx + 1,
            msg.severity.as_str().to_uppercase(),
            msg.event_type,
            msg.title,
            msg.id,
            ts,
        );
        let trimmed_body = msg.body.trim();
        if !trimmed_body.is_empty() {
            for line in trimmed_body.lines() {
                if line.trim().is_empty() {
                    entry.push('\n');
                } else {
                    entry.push_str("\n   ");
                    entry.push_str(line);
                }
            }
        }
        lines.push(entry);
    }
    lines.join("\n\n")
}

/// Evaluates whether `bot_id` should wake up now under `mode`, and if so claims all pending
/// un-notified, un-muted inbox messages by setting `notified_at` (and `last_digest_at` for digests).
///
/// - When `bot_is_idle == true`, any un-muted un-notified message qualifies for immediate wake-up
///   as long as `digest_interval_secs > 0` OR the event satisfies [`crate::oversight::wakes_immediately`].
/// - When `bot_is_idle == false`, `Immediate` mode only wakes if at least one message satisfies
///   [`crate::oversight::wakes_immediately`] (threshold breach, un-muted `session_finished`, or
///   un-muted communication events), while `Digest` mode waits for `is_digest_due`.
/// - `Low` and muted messages never cause a wake-up on their own; they are only delivered along
///   with a message that does.
/// - Never wakes a paused bot (`bot.paused == true`) or an archived bot session.
pub fn claim_bot_inbox_wakeup(
    store: &SessionStore,
    bot_id: &str,
    mode: BotInboxWakeupMode,
    bot_is_idle: bool,
    now: DateTime<Utc>,
) -> Result<Option<BotInboxWakeup>> {
    let Some(bot) = store.get_bot(bot_id)? else {
        return Ok(None);
    };
    if bot.paused {
        return Ok(None);
    }
    if let Some(session) = store.get_session(&bot.session_id)? {
        if session.archived_at.is_some() {
            return Ok(None);
        }
    }

    let settings = store.get_bot_inbox_settings(bot_id)?;
    let unnotified = store.list_unnotified_bot_inbox_messages(bot_id)?;
    let deliverable: Vec<InboxMessage> = unnotified
        .into_iter()
        .filter(|m| !settings.is_event_muted(&m.event_type))
        .collect();

    // Low events ride along in a digest but never start one.
    let Some(oldest_trigger) = deliverable
        .iter()
        .filter(|m| settings.can_trigger_wakeup(&m.event_type, m.severity))
        .map(|m| m.created_at)
        .min()
    else {
        return Ok(None);
    };

    let has_immediate = deliverable
        .iter()
        .any(|m| crate::oversight::wakes_immediately(&settings, m));

    let is_digest = match mode {
        BotInboxWakeupMode::Immediate => {
            if has_immediate {
                false
            } else if bot_is_idle && settings.digest_interval_secs > 0 {
                true
            } else {
                return Ok(None);
            }
        }
        BotInboxWakeupMode::Digest => {
            if has_immediate {
                false
            } else if bot_is_idle && settings.digest_interval_secs > 0 {
                true
            } else {
                if !settings.is_digest_due(oldest_trigger, now) {
                    return Ok(None);
                }
                true
            }
        }
    };

    let ids: Vec<String> = deliverable.iter().map(|m| m.id.clone()).collect();
    store.mark_bot_inbox_notified(bot_id, &ids, now)?;
    if is_digest {
        let _ = store.update_bot_inbox_settings(bot_id, None, None, None, Some(now));
    }

    let prompt = format_coalesced_wakeup(&deliverable, is_digest);
    Ok(Some(BotInboxWakeup {
        bot,
        messages: deliverable,
        prompt,
        is_digest,
    }))
}

/// Scans all unpaused bots with un-notified inbox items and claims any due digest (or pending
/// immediate) wake-ups.
pub fn claim_due_digest_wakeups(store: &SessionStore, now: DateTime<Utc>) -> Vec<BotInboxWakeup> {
    let Ok(bots) = store.list_bots_with_unnotified_inbox() else {
        return Vec::new();
    };
    let mut wakeups = Vec::new();
    for bot in bots {
        if let Ok(Some(wakeup)) =
            claim_bot_inbox_wakeup(store, &bot.id, BotInboxWakeupMode::Digest, false, now)
        {
            wakeups.push(wakeup);
        }
    }
    wakeups
}

/// Messages queued by a space event: the space maintainer's copy (unless missing or paused) and
/// any copy forwarded into the Horsie root bot's inbox.
#[derive(Debug, Clone, Default)]
pub struct EnqueuedSpaceEvent {
    pub maintainer: Option<InboxMessage>,
    pub forwarded: Option<InboxMessage>,
}

impl EnqueuedSpaceEvent {
    /// One message to pass to `ServerState::deliver_bot_inbox_event`: the maintainer's copy when
    /// present (delivery also notifies the Horsie root bot for non-root spaces), otherwise the forwarded
    /// Horsie root bot copy so live SSE updates still fire when the source maintainer is paused.
    pub fn delivery_target(self) -> Option<InboxMessage> {
        self.maintainer.or(self.forwarded)
    }
}

/// Enqueues a space coding session lifecycle event into that space's Space Maintainer bot inbox,
/// and copies it to the Horsie root bot when it's severe enough ([`crate::oversight::forward_space_event`]).
///
/// Skips bot sessions and subagent sessions (`parent_session_id.is_some()`). Root-space sessions
/// go to the root space's maintainer, the built-in Horsie root bot. Returns the maintainer's message.
pub fn enqueue_space_session_event(
    store: &SessionStore,
    session: &SessionMeta,
    event_type: &str,
    severity: InboxSeverity,
    title: &str,
    body: &str,
    extra_metadata: Value,
) -> Option<InboxMessage> {
    enqueue_space_session_event_with_forwarded(
        store,
        session,
        event_type,
        severity,
        title,
        body,
        extra_metadata,
    )
    .maintainer
}

/// Like [`enqueue_space_session_event`], but also returns any copy forwarded into the Horsie root bot's
/// inbox (even when the source space maintainer is missing or paused).
pub fn enqueue_space_session_event_with_forwarded(
    store: &SessionStore,
    session: &SessionMeta,
    event_type: &str,
    severity: InboxSeverity,
    title: &str,
    body: &str,
    extra_metadata: Value,
) -> EnqueuedSpaceEvent {
    if session.parent_session_id.is_some()
        || store
            .get_bot_by_session_id(&session.id)
            .ok()
            .flatten()
            .is_some()
    {
        return EnqueuedSpaceEvent::default();
    }
    let mut meta = match extra_metadata {
        Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    meta.insert("session_id".to_string(), json!(session.id));
    meta.insert("space_id".to_string(), json!(session.space_id));
    meta.insert("title".to_string(), json!(session.title));
    let forwarded = crate::oversight::forward_space_event(
        store,
        &session.space_id,
        event_type,
        severity,
        title,
        body,
        &meta,
    );

    let Some(bot) = store.get_space_bot(&session.space_id).ok().flatten() else {
        return EnqueuedSpaceEvent {
            maintainer: None,
            forwarded,
        };
    };
    if bot.paused {
        return EnqueuedSpaceEvent {
            maintainer: None,
            forwarded,
        };
    }
    let metadata_json = Value::Object(meta).to_string();

    let maintainer = store
        .enqueue_bot_inbox_message(
            &bot.id,
            "session_event",
            event_type,
            severity,
            title,
            body,
            &metadata_json,
        )
        .ok()
        .flatten();
    EnqueuedSpaceEvent {
        maintainer,
        forwarded,
    }
}

/// Longest final-message summary carried in a `session_finished` body; the maintainer can read the
/// full session with `space_sessions` if it needs more.
pub const SESSION_FINISH_SUMMARY_MAX_CHARS: usize = 2000;

/// How a space session's turn ended, as reported to the Space Maintainer bot's inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTurnOutcome {
    Finished,
    Failed(String),
    Interrupted,
}

impl SessionTurnOutcome {
    /// Maps a runtime's stop reason to an outcome. `error` is the turn's error text, if any.
    pub fn from_stop_reason(stop_reason: &StopReason, error: Option<String>) -> Self {
        match stop_reason {
            StopReason::EndTurn | StopReason::ToolUse => Self::Finished,
            StopReason::Interrupted => Self::Interrupted,
            StopReason::MaxTokens | StopReason::Other(_) => Self::Failed(
                turn_end_failure_notice(stop_reason).unwrap_or_else(|| "Turn stopped.".to_string()),
            ),
            StopReason::Error => {
                Self::Failed(error.unwrap_or_else(|| "The turn ended with an error.".to_string()))
            }
        }
    }
}

/// The failure notice for non-error stop reasons that still count as a failed turn.
///
/// `StopReason::Error` returns `None`: the runtime reports its own error text.
pub fn turn_end_failure_notice(stop_reason: &StopReason) -> Option<String> {
    match stop_reason {
        StopReason::MaxTokens => {
            Some("Stopped: model reached maximum output token limit (MAX_TOKENS).".to_string())
        }
        StopReason::Other(reason) => Some(format!("Stopped unexpectedly: {reason}")),
        StopReason::EndTurn
        | StopReason::ToolUse
        | StopReason::Interrupted
        | StopReason::Error => None,
    }
}

/// The trimmed text of the last non-empty assistant message, capped at
/// [`SESSION_FINISH_SUMMARY_MAX_CHARS`].
pub fn extract_session_finish_snippet(messages: &[Message]) -> String {
    let text = messages
        .iter()
        .rev()
        .filter(|m| m.role == Role::Assistant)
        .map(|m| m.plain_text().trim().to_string())
        .find(|text| !text.is_empty())
        .unwrap_or_default();
    if text.chars().count() <= SESSION_FINISH_SUMMARY_MAX_CHARS {
        return text;
    }
    let mut capped: String = text.chars().take(SESSION_FINISH_SUMMARY_MAX_CHARS).collect();
    capped.push('…');
    capped
}

/// Formats the `session_finished` body for empty, single-line, and multi-line summaries.
pub fn format_session_finish_body(session_title: &str, session_id: &str, summary: &str) -> String {
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        format!("Session '{session_title}' (id: {session_id}) completed its turn.")
    } else if trimmed.contains('\n') {
        format!(
            "Session '{session_title}' (id: {session_id}) completed its turn.\nSummary:\n{trimmed}"
        )
    } else {
        format!(
            "Session '{session_title}' (id: {session_id}) completed its turn.\nSummary: {trimmed}"
        )
    }
}

/// Enqueues `session_finished` (Info), `session_interrupted` (Info, a user pressed Stop), or
/// `session_failed` (Urgent) for a space session's turn into the Space Maintainer bot's inbox.
/// Same skips as [`enqueue_space_session_event`].
pub fn enqueue_session_turn_outcome(
    store: &SessionStore,
    session: &SessionMeta,
    outcome: &SessionTurnOutcome,
) -> Option<InboxMessage> {
    enqueue_session_turn_outcome_with_forwarded(store, session, outcome).maintainer
}

/// Like [`enqueue_session_turn_outcome`], but also returns any copy forwarded into the Horsie root bot's
/// inbox (even when the source space maintainer is missing or paused).
pub fn enqueue_session_turn_outcome_with_forwarded(
    store: &SessionStore,
    session: &SessionMeta,
    outcome: &SessionTurnOutcome,
) -> EnqueuedSpaceEvent {
    match outcome {
        SessionTurnOutcome::Finished => {
            let messages = store.load_messages(&session.id).unwrap_or_default();
            let snippet = extract_session_finish_snippet(&messages);
            let body = format_session_finish_body(&session.title, &session.id, &snippet);
            enqueue_space_session_event_with_forwarded(
                store,
                session,
                SESSION_FINISHED_EVENT_TYPE,
                InboxSeverity::Info,
                &format!("Session finished: {}", session.title),
                &body,
                json!({ "summary": snippet }),
            )
        }
        SessionTurnOutcome::Failed(error) => enqueue_space_session_event_with_forwarded(
            store,
            session,
            SESSION_FAILED_EVENT_TYPE,
            InboxSeverity::Urgent,
            &format!("Session failed: {}", session.title),
            &format!(
                "Session '{}' (id: {}) failed with an error:\n{}",
                session.title, session.id, error
            ),
            json!({ "error": error }),
        ),
        SessionTurnOutcome::Interrupted => enqueue_space_session_event_with_forwarded(
            store,
            session,
            SESSION_INTERRUPTED_EVENT_TYPE,
            InboxSeverity::Info,
            &format!("Session interrupted: {}", session.title),
            &format!(
                "Session '{}' (id: {}) was stopped by the user before it finished its turn.",
                session.title, session.id
            ),
            json!({}),
        ),
    }
}

/// Enqueues an `Urgent` `session_interrupted` event for a session whose turn was still running
/// when the server last stopped (crash, restart, or deploy), so the space maintainer wakes up and
/// resumes the cut-off work, even when it muted `app_started`. Same skips and root-bot forwarding
/// as [`enqueue_space_session_event_with_forwarded`].
pub fn enqueue_session_interrupted_by_restart(
    store: &SessionStore,
    session: &SessionMeta,
    turn_started_at: DateTime<Utc>,
    restarted_at: DateTime<Utc>,
) -> EnqueuedSpaceEvent {
    let started = turn_started_at.format("%Y-%m-%d %H:%M:%S UTC");
    let restarted = restarted_at.format("%Y-%m-%d %H:%M:%S UTC");
    enqueue_space_session_event_with_forwarded(
        store,
        session,
        SESSION_INTERRUPTED_EVENT_TYPE,
        InboxSeverity::Urgent,
        &format!("Session interrupted: {}", session.title),
        &format!(
            "Session '{}' (id: {}) was cut off mid-turn by a Horsie restart: its turn started at {started} and Horsie restarted at {restarted}. The session is now idle; check its last output and resume or re-run the unfinished work.",
            session.title, session.id
        ),
        json!({
            "reason": "server_restart",
            "turn_started_at": turn_started_at.to_rfc3339(),
            "restarted_at": restarted_at.to_rfc3339(),
        }),
    )
}

/// Maximum length of an approval brief or question prompt embedded in a `session_waiting_for_input`
/// inbox event.
pub const SESSION_WAITING_BRIEF_MAX_CHARS: usize = 300;

/// Why a space session is blocked waiting for user input, as reported to the Space Maintainer
/// bot's inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitingForInputKind {
    Approval {
        request_id: String,
        tool_name: String,
        reason: String,
        brief: String,
    },
    Question {
        request_id: String,
        prompt: String,
    },
}

impl WaitingForInputKind {
    fn request_id(&self) -> &str {
        match self {
            Self::Approval { request_id, .. } | Self::Question { request_id, .. } => request_id,
        }
    }
}

fn truncate_waiting_text(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max).collect();
    out.push('…');
    out
}

/// Extracts a concise human-readable brief from a tool approval's arguments.
pub fn format_approval_brief(tool_name: &str, arguments: &Value) -> String {
    for key in ["command", "path", "file_path", "action", "query", "url"] {
        if let Some(val) = arguments
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return truncate_waiting_text(val, SESSION_WAITING_BRIEF_MAX_CHARS);
        }
    }
    match arguments {
        Value::Null => tool_name.to_string(),
        Value::Object(map) if map.is_empty() => tool_name.to_string(),
        other => truncate_waiting_text(&other.to_string(), SESSION_WAITING_BRIEF_MAX_CHARS),
    }
}

fn has_unread_waiting_for_input(
    store: &SessionStore,
    bot_id: &str,
    session_id: &str,
    request_id: &str,
) -> bool {
    let Ok(messages) = store.list_bot_inbox_messages(bot_id, true, 100) else {
        return false;
    };
    messages.into_iter().any(|m| {
        if m.event_type != SESSION_WAITING_FOR_INPUT_EVENT_TYPE {
            return false;
        }
        serde_json::from_str::<Value>(&m.metadata_json)
            .ok()
            .is_some_and(|meta| {
                meta.get("session_id").and_then(Value::as_str) == Some(session_id)
                    && meta.get("request_id").and_then(Value::as_str) == Some(request_id)
            })
    })
}

/// Enqueues an `Urgent` `session_waiting_for_input` event for a space session blocked on a tool
/// approval or `ask_user` question into the Space Maintainer bot's inbox (and forwards to the Ti
/// bot per [`crate::oversight::forward_space_event`]).
///
/// Skips bot sessions, subagent sessions, archived sessions, and the root space (`__ti_root__`).
/// Deduplicates repeated notifications while an unread event for the same `(session_id,
/// request_id)` is already queued.
pub fn enqueue_session_waiting_for_input_with_forwarded(
    store: &SessionStore,
    session: &SessionMeta,
    kind: &WaitingForInputKind,
) -> EnqueuedSpaceEvent {
    if session.space_id == ROOT_SPACE_ID
        || session.archived_at.is_some()
        || session.parent_session_id.is_some()
        || store
            .get_bot_by_session_id(&session.id)
            .ok()
            .flatten()
            .is_some()
    {
        return EnqueuedSpaceEvent::default();
    }

    let request_id = kind.request_id();
    let maintainer = store.get_space_bot(&session.space_id).ok().flatten();
    if let Some(ref bot) = maintainer {
        if !bot.paused && has_unread_waiting_for_input(store, &bot.id, &session.id, request_id) {
            return EnqueuedSpaceEvent::default();
        }
    }
    let maintainer_missing_or_paused = maintainer.as_ref().is_none_or(|b| b.paused);
    if maintainer_missing_or_paused {
        if let Ok(Some(ti)) = store.get_space_bot(ROOT_SPACE_ID) {
            if has_unread_waiting_for_input(store, &ti.id, &session.id, request_id) {
                return EnqueuedSpaceEvent::default();
            }
        }
    }

    let (title, body, extra_metadata) = match kind {
        WaitingForInputKind::Approval {
            request_id,
            tool_name,
            reason,
            brief,
        } => {
            let trimmed_brief = brief.trim();
            let body = if trimmed_brief.is_empty() || trimmed_brief == tool_name {
                format!(
                    "Session '{}' (id: {}) is blocked waiting for tool approval: `{tool_name}` ({reason}).",
                    session.title, session.id
                )
            } else {
                format!(
                    "Session '{}' (id: {}) is blocked waiting for tool approval: `{tool_name}` ({reason}).\n{trimmed_brief}",
                    session.title, session.id
                )
            };
            (
                format!("Session waiting for approval: {}", session.title),
                body,
                json!({
                    "kind": "approval",
                    "request_id": request_id,
                    "tool_name": tool_name,
                    "reason": reason,
                    "brief": trimmed_brief,
                }),
            )
        }
        WaitingForInputKind::Question { request_id, prompt } => {
            let trimmed_prompt = truncate_waiting_text(prompt, SESSION_WAITING_BRIEF_MAX_CHARS);
            (
                format!("Session waiting for answer: {}", session.title),
                format!(
                    "Session '{}' (id: {}) is blocked waiting for an answer to `ask_user`:\n{trimmed_prompt}",
                    session.title, session.id
                ),
                json!({
                    "kind": "question",
                    "request_id": request_id,
                    "prompt": trimmed_prompt,
                }),
            )
        }
    };

    enqueue_space_session_event_with_forwarded(
        store,
        session,
        SESSION_WAITING_FOR_INPUT_EVENT_TYPE,
        InboxSeverity::Urgent,
        &title,
        &body,
        extra_metadata,
    )
}

/// Enqueues a fired schedule notification into a bot's persistent inbox.
///
/// Returns `None` if `task.session_id` does not belong to a bot or if the bot is paused.
pub fn enqueue_bot_schedule_fired(
    store: &SessionStore,
    task: &ScheduledTask,
) -> Option<InboxMessage> {
    let bot = store.get_bot_by_session_id(&task.session_id).ok().flatten()?;
    if bot.paused {
        return None;
    }

    let title = task
        .label
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .unwrap_or(&task.id)
        .to_string();

    let metadata_json = json!({
        "schedule_id": task.id,
        "label": task.label,
        "run_count": task.run_count,
    })
    .to_string();

    store
        .enqueue_bot_inbox_message(
            &bot.id,
            "schedule",
            SCHEDULE_FIRED_EVENT_TYPE,
            task.severity,
            &title,
            &task.prompt,
            &metadata_json,
        )
        .ok()
        .flatten()
}

/// Enqueues a user-initiated issue lifecycle event into that space's Space Maintainer bot inbox,
/// and copies it to the Horsie root bot when it's severe enough ([`crate::oversight::forward_space_event`]).
///
/// Returns `None` if the space has no maintainer bot or the bot is paused.
pub fn enqueue_space_issue_event(
    store: &SessionStore,
    issue: &IssueMeta,
    event_type: &str,
    severity: InboxSeverity,
    title: &str,
    body: &str,
    extra_metadata: Value,
) -> Option<InboxMessage> {
    enqueue_space_issue_event_with_forwarded(
        store,
        issue,
        event_type,
        severity,
        title,
        body,
        extra_metadata,
    )
    .maintainer
}

/// Like [`enqueue_space_issue_event`], but also returns any copy forwarded into the Horsie root bot's
/// inbox (even when the source space maintainer is missing or paused).
pub fn enqueue_space_issue_event_with_forwarded(
    store: &SessionStore,
    issue: &IssueMeta,
    event_type: &str,
    severity: InboxSeverity,
    title: &str,
    body: &str,
    extra_metadata: Value,
) -> EnqueuedSpaceEvent {
    let mut meta = match extra_metadata {
        Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    meta.insert("issue_id".to_string(), json!(issue.id));
    meta.insert("issue_number".to_string(), json!(issue.number));
    meta.insert("space_id".to_string(), json!(issue.space_id));
    meta.insert("title".to_string(), json!(issue.title));
    let forwarded = crate::oversight::forward_space_event(
        store,
        &issue.space_id,
        event_type,
        severity,
        title,
        body,
        &meta,
    );

    let Some(bot) = store.get_space_bot(&issue.space_id).ok().flatten() else {
        return EnqueuedSpaceEvent {
            maintainer: None,
            forwarded,
        };
    };
    if bot.paused {
        return EnqueuedSpaceEvent {
            maintainer: None,
            forwarded,
        };
    }
    let metadata_json = Value::Object(meta).to_string();

    let maintainer = store
        .enqueue_bot_inbox_message(
            &bot.id,
            "issue_event",
            event_type,
            severity,
            title,
            body,
            &metadata_json,
        )
        .ok()
        .flatten();
    EnqueuedSpaceEvent {
        maintainer,
        forwarded,
    }
}

/// Emits an `issue_created` inbox event when the user creates an issue in the UI.
pub fn enqueue_issue_created(store: &SessionStore, issue: &IssueMeta) -> Option<InboxMessage> {
    let title = format!("Issue #{} created: {}", issue.number, issue.title);
    let body = format!(
        "User created issue #{} \"{}\" in {} (position {}, id: {}).",
        issue.number,
        issue.title,
        issue.status.label(),
        issue.position,
        issue.id,
    );
    enqueue_space_issue_event(
        store,
        issue,
        ISSUE_CREATED_EVENT_TYPE,
        InboxSeverity::Info,
        &title,
        &body,
        json!({
            "status": issue.status.as_str(),
            "position": issue.position,
        }),
    )
}

/// Emits an `issue_updated` inbox event when the user edits an issue's title or description.
/// `Low`: it never wakes the bot on its own.
///
/// Returns `None` if `changed_fields` is empty.
pub fn enqueue_issue_updated(
    store: &SessionStore,
    issue: &IssueMeta,
    changed_fields: &[&str],
) -> Option<InboxMessage> {
    if changed_fields.is_empty() {
        return None;
    }
    let fields_summary = changed_fields.join(", ");
    let title = format!("Issue #{} updated: {}", issue.number, issue.title);
    let body = format!(
        "User updated issue #{} \"{}\" (changed: {}, status: {}, id: {}).",
        issue.number,
        issue.title,
        fields_summary,
        issue.status.label(),
        issue.id,
    );
    enqueue_space_issue_event(
        store,
        issue,
        ISSUE_UPDATED_EVENT_TYPE,
        InboxSeverity::Low,
        &title,
        &body,
        json!({
            "status": issue.status.as_str(),
            "changed_fields": changed_fields,
        }),
    )
}

/// Emits an `issue_moved` inbox event when the user moves an issue across columns.
///
/// Moving an issue into `in_progress` uses `InboxSeverity::Warning`; moves to other statuses
/// use `InboxSeverity::Info`. Returns `None` if `from_status == issue.status`.
pub fn enqueue_issue_moved(
    store: &SessionStore,
    issue: &IssueMeta,
    from_status: IssueStatus,
) -> Option<InboxMessage> {
    if from_status == issue.status {
        return None;
    }
    let severity = if issue.status == IssueStatus::InProgress {
        InboxSeverity::Warning
    } else {
        InboxSeverity::Info
    };
    let title = format!(
        "Issue #{} moved to {}: {}",
        issue.number,
        issue.status.label(),
        issue.title,
    );
    let body = format!(
        "User moved issue #{} \"{}\" from {} to {} (position {}, id: {}).",
        issue.number,
        issue.title,
        from_status.label(),
        issue.status.label(),
        issue.position,
        issue.id,
    );
    enqueue_space_issue_event(
        store,
        issue,
        ISSUE_MOVED_EVENT_TYPE,
        severity,
        &title,
        &body,
        json!({
            "from_status": from_status.as_str(),
            "to_status": issue.status.as_str(),
            "position": issue.position,
        }),
    )
}

/// Emits an `issue_reordered` inbox event when the user drags an issue to a new position within
/// the same column.
///
/// `Low` (and muted by default): it never wakes the bot on its own.
/// Returns `None` if `from_position == issue.position`.
/// Coalesces consecutive unread `issue_reordered` events for the same `issue_id` and column by
/// updating the existing unread inbox row in place, preserving the original `from_position` and
/// updating `to_position` to the latest position.
pub fn enqueue_issue_reordered(
    store: &SessionStore,
    issue: &IssueMeta,
    from_position: i64,
) -> Option<InboxMessage> {
    if from_position == issue.position {
        return None;
    }
    let bot = store.get_space_bot(&issue.space_id).ok().flatten()?;
    if bot.paused {
        return None;
    }

    let status_str = issue.status.as_str();
    let existing = store
        .list_bot_inbox_messages(&bot.id, true, 100)
        .ok()
        .and_then(|msgs| {
            msgs.into_iter().find(|m| {
                if m.event_type != ISSUE_REORDERED_EVENT_TYPE {
                    return false;
                }
                let Ok(meta) = serde_json::from_str::<Value>(&m.metadata_json) else {
                    return false;
                };
                meta.get("issue_id").and_then(|v| v.as_str()) == Some(issue.id.as_str())
                    && meta.get("status").and_then(|v| v.as_str()) == Some(status_str)
            })
        });

    let effective_from = existing
        .as_ref()
        .and_then(|m| serde_json::from_str::<Value>(&m.metadata_json).ok())
        .and_then(|meta| meta.get("from_position").and_then(|v| v.as_i64()))
        .unwrap_or(from_position);
    let to_position = issue.position;

    let title = format!(
        "Issue #{} reordered in {}: {}",
        issue.number,
        issue.status.label(),
        issue.title,
    );
    let body = format!(
        "User reordered issue #{} \"{}\" in {} from position {} to {} (id: {}).",
        issue.number,
        issue.title,
        issue.status.label(),
        effective_from,
        to_position,
        issue.id,
    );
    let metadata_json = json!({
        "issue_id": issue.id,
        "issue_number": issue.number,
        "space_id": issue.space_id,
        "title": issue.title,
        "status": status_str,
        "from_position": effective_from,
        "to_position": to_position,
    })
    .to_string();

    if let Some(prev) = existing {
        if let Ok(Some(updated)) = store.update_unread_bot_inbox_message(
            &bot.id,
            &prev.id,
            InboxSeverity::Low,
            &title,
            &body,
            &metadata_json,
        ) {
            return Some(updated);
        }
    }

    store
        .enqueue_bot_inbox_message(
            &bot.id,
            "issue_event",
            ISSUE_REORDERED_EVENT_TYPE,
            InboxSeverity::Low,
            &title,
            &body,
            &metadata_json,
        )
        .ok()
        .flatten()
}

/// Emits an `issue_deleted` inbox event when the user deletes an issue in the UI.
pub fn enqueue_issue_deleted(store: &SessionStore, issue: &IssueMeta) -> Option<InboxMessage> {
    let title = format!("Issue #{} deleted: {}", issue.number, issue.title);
    let body = format!(
        "User deleted issue #{} \"{}\" (was in {}, id: {}).",
        issue.number,
        issue.title,
        issue.status.label(),
        issue.id,
    );
    enqueue_space_issue_event(
        store,
        issue,
        ISSUE_DELETED_EVENT_TYPE,
        InboxSeverity::Info,
        &title,
        &body,
        json!({
            "status": issue.status.as_str(),
        }),
    )
}

/// Metadata included in the `app_started` bot inbox event emitted once on Horsie startup.
#[derive(Debug, Clone)]
pub struct AppStartedMetadata {
    pub started_at: DateTime<Utc>,
    pub pid: u32,
    pub version: String,
    pub git_commit: Option<String>,
}

impl AppStartedMetadata {
    pub fn current() -> Self {
        let git_commit = option_env!("TI_GIT_COMMIT")
            .or(option_env!("GIT_COMMIT"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Self {
            started_at: Utc::now(),
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            git_commit,
        }
    }
}

/// Severity of the `app_started` event for `space_id`'s maintainer.
///
/// A restart only wakes a bot with something to recover: the Horsie root bot (fleet oversight) and the
/// maintainers of `wake_spaces` (spaces with a turn cut off by the restart, which also get an
/// urgent `session_interrupted` per session) get `Urgent`. Everyone else gets `Low`: kept in the
/// inbox and delivered with the next wake-up, but never waking the bot on its own. (`Info` would
/// still start a digest wake-up for an idle bot.)
pub fn app_started_severity(
    space_id: &str,
    wake_spaces: &std::collections::HashSet<String>,
) -> InboxSeverity {
    if space_id == ROOT_SPACE_ID || wake_spaces.contains(space_id) {
        InboxSeverity::Urgent
    } else {
        InboxSeverity::Low
    }
}

/// Enqueues an `app_started` inbox event to every Space Maintainer Bot's inbox on startup.
///
/// Targets every space's maintainer bot (`store.list_spaces()`), the root space's built-in Horsie root bot
/// included, at [`app_started_severity`], while respecting each bot's `muted_event_types` (e.g.,
/// if `"app_started"` is muted) and dropping events for paused bots (`bot.paused == true`).
pub fn enqueue_app_started_events(
    store: &SessionStore,
    meta: &AppStartedMetadata,
    wake_spaces: &std::collections::HashSet<String>,
) -> Vec<InboxMessage> {
    let Ok(spaces) = store.list_spaces() else {
        return Vec::new();
    };

    let started_at_rfc3339 = meta.started_at.to_rfc3339();
    let started_at_human = meta.started_at.format("%Y-%m-%d %H:%M:%S UTC");
    let version_display = match meta.git_commit.as_deref() {
        Some(commit) => format!("v{} ({commit})", meta.version),
        None => format!("v{}", meta.version),
    };

    let mut enqueued = Vec::new();
    for space in spaces {
        let Ok(Some(bot)) = store.get_space_bot(&space.id) else {
            continue;
        };
        if bot.paused {
            continue;
        }

        let title = format!("Horsie started ({version_display})");
        let body = format!(
            "Horsie {version_display} started at {started_at_human} (PID {}). Review any in-progress work, open issues, or pending sessions in space '{}' and resume as needed.",
            meta.pid, space.name
        );

        let mut payload = serde_json::Map::new();
        payload.insert("event".to_string(), json!(APP_STARTED_EVENT_TYPE));
        payload.insert("started_at".to_string(), json!(started_at_rfc3339));
        payload.insert("pid".to_string(), json!(meta.pid));
        payload.insert("version".to_string(), json!(meta.version));
        if let Some(ref commit) = meta.git_commit {
            payload.insert("git_commit".to_string(), json!(commit));
        }
        payload.insert("space_id".to_string(), json!(space.id));
        payload.insert("space_name".to_string(), json!(space.name));
        let metadata_json = Value::Object(payload).to_string();

        if let Ok(Some(msg)) = store.enqueue_bot_inbox_message(
            &bot.id,
            "system",
            APP_STARTED_EVENT_TYPE,
            app_started_severity(&space.id, wake_spaces),
            &title,
            &body,
            &metadata_json,
        ) {
            enqueued.push(msg);
        }
    }

    enqueued
}

/// Enqueues an urgent `bot_resumed` inbox event when a paused bot transitions back to active
/// (`paused: true -> false`), so the bot wakes immediately to catch up on any work, sessions,
/// or issues that changed while it was paused.
///
/// Guards against paused bots (`bot.paused == true`), uses `InboxSeverity::Urgent` so it triggers
/// an immediate wake-up under default `BotInboxSettings`, and respects `muted_event_types`.
pub fn enqueue_bot_resumed_event(
    store: &SessionStore,
    bot: &BotMeta,
    reason: &str,
) -> Option<InboxMessage> {
    if bot.paused {
        return None;
    }

    let resumed_at = Utc::now();
    let resumed_at_rfc3339 = resumed_at.to_rfc3339();
    let resumed_at_human = resumed_at.format("%Y-%m-%d %H:%M:%S UTC");
    let reason_clean = reason.trim();
    let reason_value = if reason_clean.is_empty() {
        "manual"
    } else {
        reason_clean
    };
    let reason_display = reason_value.replace('_', " ");

    let title = format!("Bot resumed: {} ({})", bot.name, reason_display);
    let body = format!(
        "Bot '{}' was resumed ({}) at {resumed_at_human}. Review any in-progress work, open issues, or pending sessions that changed while paused and resume as needed.",
        bot.name, reason_display
    );

    let metadata_json = json!({
        "bot_id": bot.id,
        "space_id": bot.space_id,
        "reason": reason_value,
        "resumed_at": resumed_at_rfc3339,
    })
    .to_string();

    store
        .enqueue_bot_inbox_message(
            &bot.id,
            "system",
            BOT_RESUMED_EVENT_TYPE,
            InboxSeverity::Urgent,
            &title,
            &body,
            &metadata_json,
        )
        .ok()
        .flatten()
}

// ============================================================================
// Gate Hook: expose `bot_inbox` to all bot sessions and hide from non-bot sessions
// ============================================================================

struct BotInboxGateHook {
    store: Arc<SessionStore>,
}

#[async_trait]
impl Hook for BotInboxGateHook {
    fn id(&self) -> &str {
        "ti.bot_inbox_gate"
    }

    async fn before_model_request(
        &self,
        session_id: &str,
        request: &mut ModelRequest,
    ) -> Result<HookAction> {
        let is_bot_session = self
            .store
            .resolve_session_identity(session_id)
            .ok()
            .flatten()
            .is_some_and(|id| id.is_any_bot());
        if !is_bot_session {
            request.tools.retain(|t| t.name != BOT_INBOX_TOOL_NAME);
        }
        Ok(HookAction::Continue)
    }

    async fn before_tool_call(
        &self,
        session_id: &str,
        call: &mut ToolCall,
    ) -> Result<HookAction> {
        if call.name == BOT_INBOX_TOOL_NAME {
            let is_bot_session = self
                .store
                .resolve_session_identity(session_id)
                .ok()
                .flatten()
                .is_some_and(|id| id.is_any_bot());
            if !is_bot_session {
                return Ok(HookAction::Block(
                    "The `bot_inbox` tool is only available to bot sessions.".to_string(),
                ));
            }
        }
        Ok(HookAction::Continue)
    }
}

// ============================================================================
// Tool: `bot_inbox`
// ============================================================================

struct BotInboxTool {
    store: Arc<SessionStore>,
}

impl BotInboxTool {
    /// The bot's settings as JSON; the built-in Horsie root bot's include `forward_min_severity`.
    fn settings_payload(
        &self,
        bot: &BotMeta,
        is_root_admin: bool,
        settings: &BotInboxSettings,
    ) -> Result<Value> {
        let mut payload = serde_json::to_value(settings).unwrap_or(Value::Null);
        if is_root_admin {
            let forward = self.store.get_bot_inbox_forward_min_severity(&bot.id)?;
            if let Value::Object(map) = &mut payload {
                map.insert(
                    "forward_min_severity".to_string(),
                    json!(forward.map_or("off", |s| s.as_str())),
                );
            }
        }
        Ok(payload)
    }
}

#[async_trait]
impl Tool for BotInboxTool {
    fn risk(&self) -> ToolRisk {
        ToolRisk::Mutating
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: BOT_INBOX_TOOL_NAME.to_string(),
            description: "Inspect and acknowledge messages in your own bot inbox, and configure your automatic notification/wake-up settings. Automatic wake-up delivery is at-least-once: if the server crashes or is killed between a finished turn and its settle commit, unacknowledged events are redelivered with a redelivery note — check what was already done before repeating any non-idempotent action.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "ack", "get_settings", "update_settings"],
                        "description": "Operation to perform on your bot inbox."
                    },
                    "unread_only": {
                        "type": "boolean",
                        "description": "For `list`: only return unacknowledged messages (default: true)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "description": "For `list`: maximum number of messages to return (default: 20)."
                    },
                    "message_id": {
                        "type": "string",
                        "description": "For `ack`: ID of a single inbox message to acknowledge."
                    },
                    "all": {
                        "type": "boolean",
                        "description": "For `ack`: set to true to acknowledge all unread messages in your inbox."
                    },
                    "immediate_min_severity": {
                        "type": "string",
                        "enum": ["low", "info", "warning", "urgent"],
                        "description": "For `update_settings`: minimum severity that triggers an immediate wake-up (un-muted `session_finished` and communication events above `low` always wake immediately)."
                    },
                    "digest_interval_secs": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "For `update_settings`: periodic digest interval in seconds (0 = pull-only, no automatic digest; un-muted `session_finished` and communication events still wake immediately — mute them to opt out)."
                    },
                    "muted_event_types": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "For `update_settings`: list of event types ignored for automatic wake-ups (e.g. [\"session_created\"])."
                    },
                    "forward_min_severity": {
                        "type": "string",
                        "enum": ["low", "info", "warning", "urgent", "off"],
                        "description": crate::oversight::FORWARD_SETTING_HELP
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(identity) = self.store.resolve_session_identity(&ctx.session_id)? else {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                "The `bot_inbox` tool is only available to bot sessions.",
            ));
        };
        let is_root_admin = identity.is_root_admin();
        let Some(bot_id) = identity.bot_id() else {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                "The `bot_inbox` tool is only available to bot sessions.",
            ));
        };
        let Some(bot) = self.store.get_bot(bot_id)? else {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                "The `bot_inbox` tool is only available to bot sessions.",
            ));
        };

        let args = &call.arguments;
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();

        match action {
            "list" => {
                let unread_only = args
                    .get("unread_only")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let limit = args
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(20)
                    .clamp(1, 100) as usize;

                let messages = self
                    .store
                    .list_bot_inbox_messages(&bot.id, unread_only, limit)?;
                let payload = json!({
                    "bot_id": bot.id,
                    "unread_only": unread_only,
                    "count": messages.len(),
                    "messages": messages,
                });
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
                ))
            }
            "ack" => {
                let ack_all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
                if ack_all {
                    let acked_count = self.store.ack_all_bot_inbox_messages(&bot.id)?;
                    let payload = json!({
                        "bot_id": bot.id,
                        "acked_all": true,
                        "acked_count": acked_count,
                    });
                    return Ok(ToolResult::text(
                        &call.id,
                        &call.name,
                        serde_json::to_string_pretty(&payload)
                            .unwrap_or_else(|_| payload.to_string()),
                    ));
                }

                let Some(message_id) = args
                    .get("message_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Action `ack` requires either `message_id` or `all: true`.",
                    ));
                };

                let acked = self.store.ack_bot_inbox_message(&bot.id, message_id)?;
                if !acked {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Inbox message '{message_id}' was not found in your inbox."),
                    ));
                }
                let payload = json!({
                    "bot_id": bot.id,
                    "acked": true,
                    "message_id": message_id,
                });
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
                ))
            }
            "get_settings" => {
                let settings = self.store.get_bot_inbox_settings(&bot.id)?;
                let payload = self.settings_payload(&bot, is_root_admin, &settings)?;
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
                ))
            }
            "update_settings" => {
                let immediate_min_severity = match args.get("immediate_min_severity") {
                    Some(v) => {
                        let Some(s) = v.as_str() else {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "`immediate_min_severity` must be a string: low, info, warning, or urgent.",
                            ));
                        };
                        let Some(sev) = InboxSeverity::parse(s) else {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!(
                                    "Invalid `immediate_min_severity`: '{s}'. Expected one of: low, info, warning, urgent."
                                ),
                            ));
                        };
                        Some(sev)
                    }
                    None => None,
                };

                let digest_interval_secs = match args.get("digest_interval_secs") {
                    Some(v) => {
                        let Some(n) = v.as_u64() else {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "`digest_interval_secs` must be a non-negative integer (0 = pull-only).",
                            ));
                        };
                        Some(n)
                    }
                    None => None,
                };

                let muted_event_types = match args.get("muted_event_types") {
                    Some(v) => {
                        let Some(arr) = v.as_array() else {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "`muted_event_types` must be an array of strings.",
                            ));
                        };
                        let mut list = Vec::with_capacity(arr.len());
                        for item in arr {
                            let Some(s) = item.as_str() else {
                                return Ok(ToolResult::error(
                                    &call.id,
                                    &call.name,
                                    "Each entry in `muted_event_types` must be a string.",
                                ));
                            };
                            let trimmed = s.trim();
                            if !trimmed.is_empty()
                                && !list.iter().any(|existing: &String| {
                                    existing.eq_ignore_ascii_case(trimmed)
                                })
                            {
                                list.push(trimmed.to_string());
                            }
                        }
                        Some(list)
                    }
                    None => None,
                };

                let forward_min_severity = match args.get("forward_min_severity") {
                    None => None,
                    Some(_) if !is_root_admin => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            "`forward_min_severity` is a setting of the Horsie root bot only.",
                        ));
                    }
                    Some(v) => match v.as_str().map(str::trim) {
                        Some(s) if s.eq_ignore_ascii_case("off") => Some(None),
                        Some(s) if InboxSeverity::parse(s).is_some() => {
                            Some(InboxSeverity::parse(s))
                        }
                        _ => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                "`forward_min_severity` must be one of: low, info, warning, urgent, off.",
                            ));
                        }
                    },
                };

                let updated = self.store.update_bot_inbox_settings(
                    &bot.id,
                    immediate_min_severity,
                    digest_interval_secs,
                    muted_event_types,
                    None,
                )?;
                if let Some(min) = forward_min_severity {
                    self.store.set_bot_inbox_forward_min_severity(&bot.id, min)?;
                }
                let payload = self.settings_payload(&bot, is_root_admin, &updated)?;
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
                ))
            }
            other => Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!(
                    "Unknown action '{other}'. Expected one of: list, ack, get_settings, update_settings."
                ),
            )),
        }
    }
}

// ============================================================================
// Extension registration
// ============================================================================

pub struct BotInboxExtension {
    store: Arc<SessionStore>,
}

impl BotInboxExtension {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }
}

impl Extension for BotInboxExtension {
    fn id(&self) -> &str {
        "ti.extension.bot_inbox"
    }

    fn name(&self) -> &str {
        "Bot Inbox & Self-Configurable Notifications"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_hook(Arc::new(BotInboxGateHook {
            store: self.store.clone(),
        }));
        ctx.register_tool(Arc::new(BotInboxTool {
            store: self.store.clone(),
        }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use horsie_core::{
        BotInboxSettings, ExtensionHost, ProviderRegistry, QuestionBroker, ThinkingLevel,
        ToolRegistry,
    };
    use horsie_extensions::{BUILTIN_TI_BOT_ID, BUILTIN_TI_SESSION_ID};
    use std::path::PathBuf;
    use tokio_util::sync::CancellationToken;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ti_bot_inbox_test_{name}_{}",
            horsie_core::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_tool_ctx(session_id: &str, working_dir: &PathBuf) -> ToolContext {
        let (events, _) = tokio::sync::broadcast::channel(16);
        ToolContext {
            session_id: session_id.to_string(),
            working_dir: working_dir.clone(),
            cancel: CancellationToken::new(),
            question_broker: QuestionBroker::new(),
            events,
            subagent_executor: None,
        }
    }

    fn make_call(arguments: Value) -> ToolCall {
        ToolCall {
            id: "call-1".into(),
            name: BOT_INBOX_TOOL_NAME.into(),
            arguments,
            provider_meta: std::collections::BTreeMap::new(),
        }
    }

    fn make_req(tools: Vec<ToolDefinition>) -> ModelRequest {
        ModelRequest {
            model: "gpt-4o".into(),
            system_prompt: None,
            messages: vec![],
            tools,
            max_tokens: None,
            temperature: None,
            thinking_level: Some(ThinkingLevel::Off),
            provider_options: std::collections::BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn bot_inbox_gate_exposes_to_all_bots_and_blocks_regular_sessions() {
        let dir = temp_dir("gate");
        let store = SessionStore::open(&dir).unwrap();
        let _ti_bot = store
            .ensure_builtin_ti_bot(ThinkingLevel::Medium)
            .unwrap();
        let space = store.create_space("Alpha").unwrap();
        let space_bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        let regular_session = store
            .create_session_in_space(
                &space.id,
                Some("Work".into()),
                "openai",
                "gpt-4o",
            )
            .unwrap();

        let host = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        host.register_extension(Arc::new(BotInboxExtension::new(store.clone())))
            .unwrap();

        let all_defs = host.tools.definitions();
        assert!(all_defs.iter().any(|d| d.name == BOT_INBOX_TOOL_NAME));

        // Regular session: tool hidden in model request and blocked in before_tool_call
        let mut req = make_req(all_defs.clone());
        for hook in host.hooks() {
            hook.before_model_request(&regular_session.id, &mut req)
                .await
                .unwrap();
        }
        assert!(!req.tools.iter().any(|d| d.name == BOT_INBOX_TOOL_NAME));

        let mut call = make_call(json!({ "action": "get_settings" }));
        let mut blocked = false;
        for hook in host.hooks() {
            if matches!(
                hook.before_tool_call(&regular_session.id, &mut call)
                    .await
                    .unwrap(),
                HookAction::Block(_)
            ) {
                blocked = true;
            }
        }
        assert!(blocked);

        // Space Maintainer bot & built-in Horsie root bot both retain `bot_inbox`
        for bot_sess in [
            &space_bot.session_id,
            &BUILTIN_TI_SESSION_ID.to_string(),
        ] {
            let mut req = make_req(all_defs.clone());
            for hook in host.hooks() {
                hook.before_model_request(bot_sess, &mut req).await.unwrap();
            }
            assert!(req.tools.iter().any(|d| d.name == BOT_INBOX_TOOL_NAME));

            let mut call = make_call(json!({ "action": "get_settings" }));
            for hook in host.hooks() {
                let action = hook.before_tool_call(bot_sess, &mut call).await.unwrap();
                assert!(matches!(action, HookAction::Continue));
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bot_inbox_tool_actions_and_isolation() {
        let dir = temp_dir("tool_actions");
        let store = SessionStore::open(&dir).unwrap();
        let _ti_bot = store
            .ensure_builtin_ti_bot(ThinkingLevel::Medium)
            .unwrap();
        let space = store.create_space("Beta").unwrap();
        let space_bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();

        let tool = BotInboxTool {
            store: store.clone(),
        };
        let bot_ctx = make_tool_ctx(&space_bot.session_id, &dir);
        let ti_ctx = make_tool_ctx(BUILTIN_TI_SESSION_ID, &dir);

        // Default settings
        let res = tool
            .execute(&make_call(json!({ "action": "get_settings" })), &bot_ctx)
            .await
            .unwrap();
        assert!(!res.is_error);
        let settings: BotInboxSettings = serde_json::from_str(&res.text_summary()).unwrap();
        assert_eq!(settings.immediate_min_severity, InboxSeverity::Urgent);
        assert_eq!(settings.digest_interval_secs, 60);
        assert_eq!(settings.muted_event_types, vec!["session_created", "issue_reordered"]);

        // Update settings
        let res = tool
            .execute(
                &make_call(json!({
                    "action": "update_settings",
                    "immediate_min_severity": "warning",
                    "digest_interval_secs": 120,
                    "muted_event_types": ["session_created", "session_finished"]
                })),
                &bot_ctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error);
        let updated: BotInboxSettings = serde_json::from_str(&res.text_summary()).unwrap();
        assert_eq!(updated.immediate_min_severity, InboxSeverity::Warning);
        assert_eq!(updated.digest_interval_secs, 120);
        assert_eq!(
            updated.muted_event_types,
            vec!["session_created", "session_finished"]
        );

        // Enqueue messages for space_bot and ti_bot
        let m1 = store
            .enqueue_bot_inbox_message(
                &space_bot.id,
                "session_event",
                "session_finished",
                InboxSeverity::Info,
                "Finished A",
                "Summary A",
                "{}",
            )
            .unwrap()
            .unwrap();
        let m2 = store
            .enqueue_bot_inbox_message(
                &space_bot.id,
                "session_event",
                "session_failed",
                InboxSeverity::Urgent,
                "Failed B",
                "Error B",
                "{}",
            )
            .unwrap()
            .unwrap();
        let ti_msg = store
            .enqueue_bot_inbox_message(
                BUILTIN_TI_BOT_ID,
                "system",
                "message",
                InboxSeverity::Info,
                "Horsie Note",
                "Body",
                "{}",
            )
            .unwrap()
            .unwrap();

        // List unread for space_bot should only show space_bot's 2 messages
        let res = tool
            .execute(&make_call(json!({ "action": "list" })), &bot_ctx)
            .await
            .unwrap();
        assert!(!res.is_error);
        let list_val: Value = serde_json::from_str(&res.text_summary()).unwrap();
        assert_eq!(list_val["count"], 2);

        // Cross-bot ack must fail (space_bot cannot ack Horsie's message)
        let cross = tool
            .execute(
                &make_call(json!({ "action": "ack", "message_id": ti_msg.id })),
                &bot_ctx,
            )
            .await
            .unwrap();
        assert!(cross.is_error);

        // Ack single message
        let ack1 = tool
            .execute(
                &make_call(json!({ "action": "ack", "message_id": m1.id })),
                &bot_ctx,
            )
            .await
            .unwrap();
        assert!(!ack1.is_error);

        let res = tool
            .execute(
                &make_call(json!({ "action": "list", "unread_only": true })),
                &bot_ctx,
            )
            .await
            .unwrap();
        let list_val: Value = serde_json::from_str(&res.text_summary()).unwrap();
        assert_eq!(list_val["count"], 1);
        assert_eq!(list_val["messages"][0]["id"], m2.id);

        // List all (unread_only: false) returns both
        let res = tool
            .execute(
                &make_call(json!({ "action": "list", "unread_only": false })),
                &bot_ctx,
            )
            .await
            .unwrap();
        let list_val: Value = serde_json::from_str(&res.text_summary()).unwrap();
        assert_eq!(list_val["count"], 2);

        // Ack all remaining
        let ack_all = tool
            .execute(
                &make_call(json!({ "action": "ack", "all": true })),
                &bot_ctx,
            )
            .await
            .unwrap();
        assert!(!ack_all.is_error);
        let ack_val: Value = serde_json::from_str(&ack_all.text_summary()).unwrap();
        assert_eq!(ack_val["acked_count"], 1);

        // Horsie root bot still has its unread message untouched
        let ti_list = tool
            .execute(&make_call(json!({ "action": "list" })), &ti_ctx)
            .await
            .unwrap();
        let jval: Value = serde_json::from_str(&ti_list.text_summary()).unwrap();
        assert_eq!(jval["count"], 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn low_events_never_start_a_wakeup_but_ride_along() {
        let dir = temp_dir("low_rule");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Low").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        // Even with the immediate threshold at Low, Low never wakes the bot.
        store
            .update_bot_inbox_settings(&bot.id, Some(InboxSeverity::Low), None, None, None)
            .unwrap();

        let low = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "issue_event",
                ISSUE_UPDATED_EVENT_TYPE,
                InboxSeverity::Low,
                "Issue #1 updated: x",
                "",
                "{}",
            )
            .unwrap()
            .unwrap();
        let later = low.created_at + Duration::seconds(3600);
        for mode in [BotInboxWakeupMode::Immediate, BotInboxWakeupMode::Digest] {
            for idle in [false, true] {
                assert!(
                    claim_bot_inbox_wakeup(&store, &bot.id, mode, idle, later)
                        .unwrap()
                        .is_none(),
                    "Low alone woke the bot ({mode:?}, idle={idle})"
                );
            }
        }

        let info = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "issue_event",
                ISSUE_CREATED_EVENT_TYPE,
                InboxSeverity::Info,
                "Issue #2 created: y",
                "",
                "{}",
            )
            .unwrap()
            .unwrap();
        let wakeup = claim_bot_inbox_wakeup(
            &store,
            &bot.id,
            BotInboxWakeupMode::Immediate,
            false,
            info.created_at,
        )
        .unwrap()
        .expect("Info wakes the bot");
        let ids: Vec<&str> = wakeup.messages.iter().map(|m| m.id.as_str()).collect();
        assert!(ids.contains(&low.id.as_str()), "Low rides along: {ids:?}");
        assert!(ids.contains(&info.id.as_str()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wakeup_policy_respects_pause_mute_severity_and_digest_pacing() {
        let dir = temp_dir("policy");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Gamma").unwrap();
        let mut bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();

        // 1. Muted event (`session_created` is muted by default) should not trigger immediate or digest
        let created_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "session_event",
                "session_created",
                InboxSeverity::Info,
                "Created",
                "Body",
                "{}",
            )
            .unwrap()
            .unwrap();
        let now = created_msg.created_at + Duration::seconds(120);
        assert!(
            claim_bot_inbox_wakeup(&store, &bot.id, BotInboxWakeupMode::Immediate, false, now)
                .unwrap()
                .is_none()
        );
        assert!(
            claim_bot_inbox_wakeup(&store, &bot.id, BotInboxWakeupMode::Digest, false, now)
                .unwrap()
                .is_none()
        );
        // Still queryable in inbox
        assert_eq!(
            store.list_bot_inbox_messages(&bot.id, true, 10).unwrap().len(),
            1
        );

        // 2. Non-urgent un-muted event (`issue_created`, Info) does not wake immediately while busy,
        //    waits for digest_interval_secs (60s), then coalesces in a digest.
        let fin_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "issue_event",
                "issue_created",
                InboxSeverity::Info,
                "Finished",
                "Done",
                "{}",
            )
            .unwrap()
            .unwrap();
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Immediate,
                false,
                fin_msg.created_at + Duration::seconds(1),
            )
            .unwrap()
            .is_none()
        );
        // Too early for digest (30s < 60s)
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Digest,
                false,
                fin_msg.created_at + Duration::seconds(30),
            )
            .unwrap()
            .is_none()
        );
        // Due at 60s
        let digest_time = fin_msg.created_at + Duration::seconds(60);
        let wakeup =
            claim_bot_inbox_wakeup(&store, &bot.id, BotInboxWakeupMode::Digest, false, digest_time)
                .unwrap()
                .expect("digest should fire at 60s");
        assert!(wakeup.is_digest);
        assert_eq!(wakeup.messages.len(), 1);
        assert_eq!(wakeup.messages[0].id, fin_msg.id);
        let settings = store.get_bot_inbox_settings(&bot.id).unwrap();
        assert!(settings.last_digest_at.is_some());

        // Second digest call should return None (already marked notified_at)
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Digest,
                false,
                digest_time + Duration::seconds(120),
            )
            .unwrap()
            .is_none()
        );

        // 3. Urgent event coalesces with any pending non-urgent un-muted items immediately
        let info_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "issue_event",
                "issue_created",
                InboxSeverity::Info,
                "Finished 2",
                "Summary 2",
                "{}",
            )
            .unwrap()
            .unwrap();
        let urgent_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "session_event",
                "session_failed",
                InboxSeverity::Urgent,
                "Failed 2",
                "Boom",
                "{}",
            )
            .unwrap()
            .unwrap();

        // Pause bot -> must NOT wake, and any new notifications arriving while paused are dropped
        bot.paused = true;
        store.update_bot(&bot).unwrap();
        assert!(
            store
                .enqueue_bot_inbox_message(
                    &bot.id,
                    "session_event",
                    "session_failed",
                    InboxSeverity::Urgent,
                    "Dropped While Paused",
                    "Should never be queued",
                    "{}",
                )
                .unwrap()
                .is_none()
        );
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Immediate,
                true,
                urgent_msg.created_at + Duration::seconds(1),
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            store.list_unnotified_bot_inbox_messages(&bot.id).unwrap().len(),
            3 // muted created_msg + pre-pause info_msg + pre-pause urgent_msg (dropped msg excluded)
        );

        // Resume bot -> immediate wake-up coalesces only pre-pause info_msg + urgent_msg
        bot.paused = false;
        store.update_bot(&bot).unwrap();
        let imm = claim_bot_inbox_wakeup(
            &store,
            &bot.id,
            BotInboxWakeupMode::Immediate,
            false,
            urgent_msg.created_at + Duration::seconds(2),
        )
        .unwrap()
        .expect("urgent wake-up should fire once resumed");
        assert!(!imm.is_digest);
        assert_eq!(imm.messages.len(), 2);
        assert_eq!(imm.messages[0].id, info_msg.id);
        assert_eq!(imm.messages[1].id, urgent_msg.id);
        assert!(imm.prompt.contains("Finished 2"));
        assert!(imm.prompt.contains("Failed 2"));
        assert!(!imm.prompt.contains("Dropped While Paused"));

        // 4. Pull-only mode (`digest_interval_secs = 0`) never fires digest
        store
            .update_bot_inbox_settings(&bot.id, None, Some(0), None, None)
            .unwrap();
        let pull_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "issue_event",
                "issue_created",
                InboxSeverity::Info,
                "Pull Only",
                "Wait",
                "{}",
            )
            .unwrap()
            .unwrap();
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Digest,
                false,
                pull_msg.created_at + Duration::seconds(3600),
            )
            .unwrap()
            .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enqueue_space_session_event_filters_bots_and_subagents() {
        let dir = temp_dir("lifecycle_filter");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Delta").unwrap();
        let space_bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        let regular = store
            .create_session_in_space(
                &space.id,
                Some("Feature X".into()),
                "openai",
                "gpt-4o",
            )
            .unwrap();
        let bot_session = store.get_session(&space_bot.session_id).unwrap().unwrap();
        let mut subagent = regular.clone();
        subagent.parent_session_id = Some(regular.id.clone());

        assert!(
            enqueue_space_session_event(
                &store,
                &bot_session,
                "session_finished",
                InboxSeverity::Info,
                "Bot finished",
                "",
                json!({}),
            )
            .is_none()
        );
        assert!(
            enqueue_space_session_event(
                &store,
                &subagent,
                "session_finished",
                InboxSeverity::Info,
                "Subagent finished",
                "",
                json!({}),
            )
            .is_none()
        );

        let msg = enqueue_space_session_event(
            &store,
            &regular,
            "session_finished",
            InboxSeverity::Info,
            "Session finished: Feature X",
            "Implemented Feature X",
            json!({}),
        )
        .expect("regular coding session should enqueue to Space Maintainer bot inbox");
        assert_eq!(msg.bot_id, space_bot.id);
        assert_eq!(msg.event_type, "session_finished");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enqueue_app_started_events_targets_every_space_maintainer_including_ti_bot() {
        let dir = temp_dir("app_started_all_bots");
        let store = SessionStore::open(&dir).unwrap();
        let ti_bot = store
            .ensure_builtin_ti_bot(ThinkingLevel::Medium)
            .unwrap();
        let default_bot = store
            .ensure_space_bot(&store.list_user_spaces().unwrap()[0].id, ThinkingLevel::Medium)
            .unwrap();
        let space_a = store.create_space("Alpha").unwrap();
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
            .unwrap();
        let space_b = store.create_space("Beta").unwrap();
        let bot_b = store
            .ensure_space_bot(&space_b.id, ThinkingLevel::Medium)
            .unwrap();

        let started_at = Utc::now();
        let meta = AppStartedMetadata {
            started_at,
            pid: 4242,
            version: "0.2.0".to_string(),
            git_commit: Some("abc1234".to_string()),
        };

        let wake_spaces = std::collections::HashSet::from([space_a.id.clone()]);
        let enqueued = enqueue_app_started_events(&store, &meta, &wake_spaces);
        assert_eq!(enqueued.len(), 4);

        let enqueued_bot_ids: Vec<&str> = enqueued.iter().map(|m| m.bot_id.as_str()).collect();
        assert!(enqueued_bot_ids.contains(&default_bot.id.as_str()));
        assert!(enqueued_bot_ids.contains(&bot_a.id.as_str()));
        assert!(enqueued_bot_ids.contains(&bot_b.id.as_str()));
        // The root space's maintainer, the built-in Horsie root bot, gets it too.
        assert!(enqueued_bot_ids.contains(&ti_bot.id.as_str()));
        let ti_msgs = store.list_bot_inbox_messages(&ti_bot.id, true, 10).unwrap();
        assert_eq!(ti_msgs.len(), 1);
        assert!(ti_msgs[0].body.contains("space 'Horsie'"));
        assert_eq!(ti_msgs[0].severity, InboxSeverity::Urgent);
        // A space with nothing to recover gets it at `Low`.
        let bot_b_msgs = store.list_bot_inbox_messages(&bot_b.id, true, 10).unwrap();
        assert_eq!(bot_b_msgs[0].severity, InboxSeverity::Low);

        // Verify payload & metadata for one Space Maintainer bot
        let bot_a_msgs = store.list_bot_inbox_messages(&bot_a.id, true, 10).unwrap();
        assert_eq!(bot_a_msgs.len(), 1);
        let msg = &bot_a_msgs[0];
        assert_eq!(msg.source, "system");
        assert_eq!(msg.event_type, APP_STARTED_EVENT_TYPE);
        assert_eq!(msg.severity, InboxSeverity::Urgent);
        assert!(msg.title.contains("v0.2.0 (abc1234)"));
        assert!(msg.body.contains("PID 4242"));
        assert!(msg.body.contains("Alpha"));

        let parsed: Value = serde_json::from_str(&msg.metadata_json).unwrap();
        assert_eq!(parsed["event"], APP_STARTED_EVENT_TYPE);
        assert_eq!(parsed["pid"], 4242);
        assert_eq!(parsed["version"], "0.2.0");
        assert_eq!(parsed["git_commit"], "abc1234");
        assert_eq!(parsed["space_id"], space_a.id);
        assert_eq!(parsed["space_name"], "Alpha");
        assert_eq!(parsed["started_at"], started_at.to_rfc3339());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_started_wakes_a_space_with_interrupted_work_immediately() {
        let dir = temp_dir("app_started_immediate_default");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Work").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();

        // Confirm default settings are untouched
        let defaults = store.get_bot_inbox_settings(&bot.id).unwrap();
        assert_eq!(defaults.immediate_min_severity, InboxSeverity::Urgent);
        assert!(!defaults.is_event_muted(APP_STARTED_EVENT_TYPE));

        let meta = AppStartedMetadata {
            started_at: Utc::now(),
            pid: 1001,
            version: "0.1.0".to_string(),
            git_commit: None,
        };
        let wake_spaces = std::collections::HashSet::from([space.id.clone()]);
        let enqueued = enqueue_app_started_events(&store, &meta, &wake_spaces);
        assert!(enqueued.iter().any(|m| m.bot_id == bot.id));

        let now = Utc::now();
        let wakeup =
            claim_bot_inbox_wakeup(&store, &bot.id, BotInboxWakeupMode::Immediate, true, now)
                .unwrap()
                .expect("app_started should trigger an immediate wake-up under default settings");
        assert!(!wakeup.is_digest);
        assert_eq!(wakeup.messages.len(), 1);
        assert_eq!(wakeup.messages[0].event_type, APP_STARTED_EVENT_TYPE);
        assert!(wakeup.prompt.contains("app_started"));

        // Second claim immediately or via digest returns None (no double-triggering)
        assert!(
            claim_bot_inbox_wakeup(&store, &bot.id, BotInboxWakeupMode::Immediate, true, now)
                .unwrap()
                .is_none()
        );
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Digest,
                true,
                now + chrono::Duration::seconds(120),
            )
            .unwrap()
            .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_started_does_not_wake_an_idle_space() {
        let dir = temp_dir("app_started_idle_space");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Idle").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        let meta = AppStartedMetadata {
            started_at: Utc::now(),
            pid: 1002,
            version: "0.1.0".to_string(),
            git_commit: None,
        };
        let enqueued = enqueue_app_started_events(&store, &meta, &Default::default());
        let msg = enqueued
            .iter()
            .find(|m| m.bot_id == bot.id)
            .expect("queued");
        assert_eq!(msg.severity, InboxSeverity::Low);

        // Neither an immediate nor a digest wake-up, even for an idle bot, long after.
        let later = Utc::now() + chrono::Duration::hours(1);
        for mode in [BotInboxWakeupMode::Immediate, BotInboxWakeupMode::Digest] {
            assert!(
                claim_bot_inbox_wakeup(&store, &bot.id, mode, true, later)
                    .unwrap()
                    .is_none()
            );
        }
        // It rides along with the next real wake-up.
        store
            .enqueue_bot_inbox_message(
                &bot.id,
                "user",
                "message",
                InboxSeverity::Urgent,
                "t",
                "b",
                "{}",
            )
            .unwrap();
        let wakeup =
            claim_bot_inbox_wakeup(&store, &bot.id, BotInboxWakeupMode::Immediate, true, later)
                .unwrap()
                .expect("urgent message wakes the bot");
        assert!(
            wakeup
                .messages
                .iter()
                .any(|m| m.event_type == APP_STARTED_EVENT_TYPE)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_interrupted_by_restart_wakes_maintainer_even_with_app_started_muted() {
        let dir = temp_dir("session_interrupted_restart");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Busy").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        store
            .update_bot_inbox_settings(&bot.id, None, None, Some(vec!["app_started".into()]), None)
            .unwrap();
        let session = store
            .create_session_in_space(&space.id, Some("Refactor".to_string()), "openai", "gpt-4o")
            .unwrap();
        let started = Utc::now() - chrono::Duration::minutes(5);
        let restarted = Utc::now();

        let msg = enqueue_session_interrupted_by_restart(&store, &session, started, restarted)
            .maintainer
            .expect("queued for the maintainer");
        assert_eq!(msg.bot_id, bot.id);
        assert_eq!(msg.event_type, SESSION_INTERRUPTED_EVENT_TYPE);
        assert_eq!(msg.severity, InboxSeverity::Urgent);
        assert_eq!(msg.title, "Session interrupted: Refactor");
        assert!(msg.body.contains(&session.id));
        assert!(msg.body.contains("restart"));
        let meta: Value = serde_json::from_str(&msg.metadata_json).unwrap();
        assert_eq!(meta["session_id"], session.id);
        assert_eq!(meta["space_id"], space.id);
        assert_eq!(meta["reason"], "server_restart");
        assert_eq!(meta["turn_started_at"], started.to_rfc3339());

        let wake_spaces = std::collections::HashSet::from([space.id.clone()]);
        enqueue_app_started_events(&store, &AppStartedMetadata::current(), &wake_spaces);
        let wakeup = claim_bot_inbox_wakeup(
            &store,
            &bot.id,
            BotInboxWakeupMode::Immediate,
            true,
            Utc::now(),
        )
        .unwrap()
        .expect("session_interrupted wakes the maintainer");
        assert!(!wakeup.is_digest);
        let types: Vec<&str> = wakeup
            .messages
            .iter()
            .map(|m| m.event_type.as_str())
            .collect();
        assert_eq!(types, vec![SESSION_INTERRUPTED_EVENT_TYPE]);

        // A bot's own backing session is never reported.
        let bot_session = store.get_session(&bot.session_id).unwrap().unwrap();
        assert!(
            enqueue_session_interrupted_by_restart(&store, &bot_session, started, restarted)
                .maintainer
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_started_respects_muted_event_types_and_paused_bots() {
        let dir = temp_dir("app_started_muted_and_paused");
        let store = SessionStore::open(&dir).unwrap();

        let muted_space = store.create_space("MutedSpace").unwrap();
        let muted_bot = store
            .ensure_space_bot(&muted_space.id, ThinkingLevel::Medium)
            .unwrap();
        store
            .update_bot_inbox_settings(
                &muted_bot.id,
                None,
                None,
                Some(vec!["session_created".into(), "APP_STARTED".into()]),
                None,
            )
            .unwrap();

        let paused_space = store.create_space("PausedSpace").unwrap();
        let mut paused_bot = store
            .ensure_space_bot(&paused_space.id, ThinkingLevel::Medium)
            .unwrap();
        paused_bot.paused = true;
        store.update_bot(&paused_bot).unwrap();

        let meta = AppStartedMetadata {
            started_at: Utc::now(),
            pid: 7777,
            version: "0.1.0".to_string(),
            git_commit: None,
        };
        let wake_spaces =
            std::collections::HashSet::from([muted_space.id.clone(), paused_space.id.clone()]);
        let enqueued = enqueue_app_started_events(&store, &meta, &wake_spaces);
        assert!(enqueued.iter().any(|m| m.bot_id == muted_bot.id));
        assert!(
            !enqueued.iter().any(|m| m.bot_id == paused_bot.id),
            "paused bot must drop app_started event instead of queuing it"
        );

        let now = Utc::now();
        // Muted bot: stored in inbox, but never wakes (neither immediate nor digest)
        assert_eq!(
            store
                .list_bot_inbox_messages(&muted_bot.id, true, 10)
                .unwrap()
                .len(),
            1
        );
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &muted_bot.id,
                BotInboxWakeupMode::Immediate,
                true,
                now,
            )
            .unwrap()
            .is_none()
        );
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &muted_bot.id,
                BotInboxWakeupMode::Digest,
                true,
                now + chrono::Duration::seconds(120),
            )
            .unwrap()
            .is_none()
        );

        // Paused bot: dropped completely (inbox empty), and resuming does NOT flood it
        assert!(
            store
                .list_bot_inbox_messages(&paused_bot.id, false, 10)
                .unwrap()
                .is_empty()
        );
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &paused_bot.id,
                BotInboxWakeupMode::Immediate,
                true,
                now,
            )
            .unwrap()
            .is_none()
        );

        // Also verify space session lifecycle events are dropped while paused
        let coding_session = store
            .create_session_in_space(
                &paused_space.id,
                Some("Coding".to_string()),
                "openai",
                "gpt-4o",
            )
            .unwrap();
        assert!(
            enqueue_space_session_event(
                &store,
                &coding_session,
                "session_failed",
                InboxSeverity::Urgent,
                "Build failed",
                "Details",
                json!({}),
            )
            .is_none()
        );

        // Resume paused_bot -> still no stale notifications or wake-ups!
        store.set_bot_paused(&paused_bot.id, false, now).unwrap();
        assert!(
            store
                .list_bot_inbox_messages(&paused_bot.id, false, 10)
                .unwrap()
                .is_empty()
        );
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &paused_bot.id,
                BotInboxWakeupMode::Immediate,
                true,
                now + chrono::Duration::seconds(1),
            )
            .unwrap()
            .is_none()
        );
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &paused_bot.id,
                BotInboxWakeupMode::Digest,
                true,
                now + chrono::Duration::seconds(120),
            )
            .unwrap()
            .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enqueue_bot_resumed_event_enqueues_urgent_with_metadata_and_wakes_immediately() {
        let dir = temp_dir("bot_resumed_urgent_wakeup");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("ResumeSpace").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();

        let now = Utc::now();
        store.set_bot_paused(&bot.id, true, now).unwrap();
        let resumed_bot = store
            .set_bot_paused(&bot.id, false, now + chrono::Duration::seconds(5))
            .unwrap()
            .unwrap();
        assert!(!resumed_bot.paused);

        let msg = enqueue_bot_resumed_event(&store, &resumed_bot, "working_hours")
            .expect("should enqueue bot_resumed for active bot");
        assert_eq!(msg.bot_id, resumed_bot.id);
        assert_eq!(msg.source, "system");
        assert_eq!(msg.event_type, BOT_RESUMED_EVENT_TYPE);
        assert_eq!(msg.severity, InboxSeverity::Urgent);
        assert_eq!(
            msg.title,
            format!("Bot resumed: {} (working hours)", resumed_bot.name)
        );
        assert!(msg.body.contains("working hours"));
        assert!(msg.body.contains(&resumed_bot.name));

        let parsed: Value = serde_json::from_str(&msg.metadata_json).unwrap();
        assert_eq!(parsed["bot_id"], resumed_bot.id);
        assert_eq!(parsed["space_id"], space.id);
        assert_eq!(parsed["reason"], "working_hours");
        assert!(parsed["resumed_at"].as_str().is_some());

        // Triggers immediate urgent wake-up even if bot_is_idle == false
        let wakeup = claim_bot_inbox_wakeup(
            &store,
            &resumed_bot.id,
            BotInboxWakeupMode::Immediate,
            false,
            Utc::now(),
        )
        .unwrap()
        .expect("bot_resumed (URGENT) must trigger immediate wake-up");
        assert!(!wakeup.is_digest);
        assert_eq!(wakeup.messages.len(), 1);
        assert_eq!(wakeup.messages[0].event_type, BOT_RESUMED_EVENT_TYPE);
        assert!(wakeup.prompt.contains("[Bot Inbox Urgent Wake-Up:"));
        assert!(wakeup.prompt.contains("[URGENT][bot_resumed]"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enqueue_bot_resumed_event_skips_paused_bot_and_respects_muted_event_types() {
        let dir = temp_dir("bot_resumed_guards");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("ResumeGuards").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();

        let now = Utc::now();
        let paused_bot = store.set_bot_paused(&bot.id, true, now).unwrap().unwrap();
        assert!(paused_bot.paused);

        // Guard: must skip if bot.paused == true
        assert!(enqueue_bot_resumed_event(&store, &paused_bot, "manual").is_none());
        assert!(
            store
                .list_bot_inbox_messages(&paused_bot.id, true, 10)
                .unwrap()
                .is_empty()
        );

        // Unpause bot, but mute `bot_resumed`
        let active_bot = store
            .set_bot_paused(&bot.id, false, now + chrono::Duration::seconds(2))
            .unwrap()
            .unwrap();
        store
            .update_bot_inbox_settings(
                &active_bot.id,
                None,
                None,
                Some(vec![BOT_RESUMED_EVENT_TYPE.to_string()]),
                None,
            )
            .unwrap();

        let msg = enqueue_bot_resumed_event(&store, &active_bot, "manual")
            .expect("message still recorded in inbox");
        assert_eq!(msg.event_type, BOT_RESUMED_EVENT_TYPE);

        // Muted event must NOT trigger immediate or digest wake-up
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &active_bot.id,
                BotInboxWakeupMode::Immediate,
                true,
                Utc::now(),
            )
            .unwrap()
            .is_none()
        );
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &active_bot.id,
                BotInboxWakeupMode::Digest,
                true,
                Utc::now() + chrono::Duration::seconds(120),
            )
            .unwrap()
            .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn idle_bot_wakes_immediately_on_info_but_not_on_low_alone() {
        let dir = temp_dir("idle_immediate_low_info");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("IdleImmediate").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();

        // Default settings: immediate_min_severity = Urgent, digest_interval_secs = 60
        let low_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "session_event",
                "session_finished",
                InboxSeverity::Low,
                "Low priority update",
                "Details",
                "{}",
            )
            .unwrap()
            .unwrap();

        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Immediate,
                true,
                low_msg.created_at + Duration::seconds(1),
            )
            .unwrap()
            .is_none(),
            "Low never wakes the bot on its own, even when idle"
        );

        // Info wakes an idle bot immediately, and the queued Low rides along
        let info_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "issue_event",
                "issue_created",
                InboxSeverity::Info,
                "Info update",
                "Done",
                "{}",
            )
            .unwrap()
            .unwrap();
        let wakeup2 = claim_bot_inbox_wakeup(
            &store,
            &bot.id,
            BotInboxWakeupMode::Immediate,
            true,
            info_msg.created_at + Duration::seconds(1),
        )
        .unwrap()
        .expect("idle bot should wake immediately on un-muted info notification");
        assert!(wakeup2.is_digest);
        let ids: Vec<&str> = wakeup2.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec![low_msg.id.as_str(), info_msg.id.as_str()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_finished_wakes_immediately_unless_muted() {
        let dir = temp_dir("session_finished_immediate");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("ImmediateFinished").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();

        let defaults = store.get_bot_inbox_settings(&bot.id).unwrap();
        assert_eq!(defaults.immediate_min_severity, InboxSeverity::Urgent);
        assert!(defaults.is_event_muted("session_created"));
        assert!(defaults.is_event_muted("issue_reordered"));

        // Ordinary Info event still waits for digest when bot is not idle.
        let ordinary_info = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "issue_event",
                "issue_created",
                InboxSeverity::Info,
                "Issue created",
                "New issue",
                "{}",
            )
            .unwrap()
            .unwrap();
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Immediate,
                false,
                ordinary_info.created_at + Duration::seconds(1),
            )
            .unwrap()
            .is_none(),
            "ordinary Info event must wait for digest when immediate_min_severity is Urgent"
        );

        // session_finished (Info) triggers an immediate wake-up (is_digest == false)
        // even with immediate_min_severity == Urgent and bot_is_idle == false.
        let finished = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "session_event",
                SESSION_FINISHED_EVENT_TYPE,
                InboxSeverity::Info,
                "Session finished: Fix bug",
                "Completed turn",
                "{}",
            )
            .unwrap()
            .unwrap();
        let wakeup = claim_bot_inbox_wakeup(
            &store,
            &bot.id,
            BotInboxWakeupMode::Immediate,
            false,
            finished.created_at + Duration::seconds(1),
        )
        .unwrap()
        .expect("session_finished should trigger an immediate wake-up by default");
        assert!(!wakeup.is_digest);
        let ids: Vec<&str> = wakeup.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec![ordinary_info.id.as_str(), finished.id.as_str()]);

        // Forwarded session_finished copies never wake immediately.
        let mut forwarded = finished.clone();
        forwarded.source = crate::oversight::FORWARDED_SOURCE.to_string();
        assert!(!crate::oversight::wakes_immediately(&defaults, &forwarded));

        // Explicitly muting session_finished prevents immediate (and digest) wake-up.
        store
            .update_bot_inbox_settings(
                &bot.id,
                Some(InboxSeverity::Urgent),
                None,
                Some(vec![
                    "session_created".to_string(),
                    "issue_reordered".to_string(),
                    SESSION_FINISHED_EVENT_TYPE.to_string(),
                ]),
                None,
            )
            .unwrap();
        let muted_finished = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "session_event",
                SESSION_FINISHED_EVENT_TYPE,
                InboxSeverity::Info,
                "Session finished: Muted",
                "Should not wake",
                "{}",
            )
            .unwrap()
            .unwrap();
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Immediate,
                true,
                muted_finished.created_at + Duration::seconds(1),
            )
            .unwrap()
            .is_none(),
            "muted session_finished must not wake immediately"
        );
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Digest,
                true,
                muted_finished.created_at + Duration::seconds(120),
            )
            .unwrap()
            .is_none(),
            "muted session_finished must not trigger a digest"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn idle_bot_in_pull_only_mode_defers_info_but_wakes_on_urgent() {
        let dir = temp_dir("idle_pull_only");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("PullOnlyIdle").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();

        store
            .update_bot_inbox_settings(&bot.id, None, Some(0), None, None)
            .unwrap();

        let info_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "issue_event",
                "issue_created",
                InboxSeverity::Info,
                "Pull-only info",
                "Wait",
                "{}",
            )
            .unwrap()
            .unwrap();

        // Pull-only mode (digest_interval_secs == 0): idle bot must NOT wake on Info (< Urgent)
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Immediate,
                true,
                info_msg.created_at + Duration::seconds(1),
            )
            .unwrap()
            .is_none()
        );
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Digest,
                true,
                info_msg.created_at + Duration::seconds(3600),
            )
            .unwrap()
            .is_none()
        );

        // Urgent notification DOES wake even in pull-only mode, coalescing pending un-muted items
        let urgent_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "session_event",
                "session_failed",
                InboxSeverity::Urgent,
                "Critical failure",
                "Boom",
                "{}",
            )
            .unwrap()
            .unwrap();
        let wakeup = claim_bot_inbox_wakeup(
            &store,
            &bot.id,
            BotInboxWakeupMode::Immediate,
            true,
            urgent_msg.created_at + Duration::seconds(1),
        )
        .unwrap()
        .expect("urgent notification should wake pull-only idle bot");
        assert!(!wakeup.is_digest);
        assert_eq!(wakeup.messages.len(), 2);
        assert_eq!(wakeup.messages[0].id, info_msg.id);
        assert_eq!(wakeup.messages[1].id, urgent_msg.id);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn idle_bot_respects_paused_muted_and_archived_session() {
        let dir = temp_dir("idle_guards");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("IdleGuards").unwrap();
        let mut bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();

        // 1. Muted event type (`session_created` is muted by default) does NOT wake even when idle
        let muted_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "session_event",
                "session_created",
                InboxSeverity::Urgent,
                "Created",
                "Body",
                "{}",
            )
            .unwrap()
            .unwrap();
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Immediate,
                true,
                muted_msg.created_at + Duration::seconds(1),
            )
            .unwrap()
            .is_none()
        );

        // 2. Paused bot does NOT wake even when idle with un-muted pending messages
        let info_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "issue_event",
                "issue_created",
                InboxSeverity::Info,
                "Pending before pause",
                "Body",
                "{}",
            )
            .unwrap()
            .unwrap();
        bot.paused = true;
        store.update_bot(&bot).unwrap();
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Immediate,
                true,
                info_msg.created_at + Duration::seconds(1),
            )
            .unwrap()
            .is_none()
        );

        // 3. Unpausing while idle immediately flushes pending un-notified un-muted message
        bot.paused = false;
        store.update_bot(&bot).unwrap();
        let flushed = claim_bot_inbox_wakeup(
            &store,
            &bot.id,
            BotInboxWakeupMode::Immediate,
            true,
            info_msg.created_at + Duration::seconds(2),
        )
        .unwrap()
        .expect("unpausing while idle should flush pending un-notified message");
        assert!(flushed.is_digest);
        assert_eq!(flushed.messages.len(), 1);
        assert_eq!(flushed.messages[0].id, info_msg.id);

        // 4. Archived bot session does NOT wake even when idle
        let archived_msg = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "session_event",
                "session_failed",
                InboxSeverity::Urgent,
                "After archive",
                "Body",
                "{}",
            )
            .unwrap()
            .unwrap();
        // Bot backing sessions can no longer be archived (#HorsieDev/181 I-2), but legacy DBs may
        // still contain archived ones; simulate that state directly.
        assert!(store.archive_session(&bot.session_id).is_err());
        rusqlite::Connection::open(horsie_core::resolve_db_path(&dir))
            .expect("open sqlite db")
            .execute(
                "UPDATE sessions SET archived_at = ?1 WHERE id = ?2",
                rusqlite::params![Utc::now().to_rfc3339(), bot.session_id],
            )
            .expect("simulate archived bot session");
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Immediate,
                true,
                archived_msg.created_at + Duration::seconds(1),
            )
            .unwrap()
            .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn busy_bot_defers_info_and_flushes_immediately_when_transitioning_to_idle() {
        let dir = temp_dir("busy_to_idle_flush");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("BusyToIdle").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();

        // While busy (`bot_is_idle == false`), ordinary Info notifications coalesce and wait
        let info1 = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "issue_event",
                "issue_created",
                InboxSeverity::Info,
                "Session A finished",
                "Summary A",
                "{}",
            )
            .unwrap()
            .unwrap();
        let info2 = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "issue_event",
                "issue_updated",
                InboxSeverity::Low,
                "Session B finished",
                "Summary B",
                "{}",
            )
            .unwrap()
            .unwrap();
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Immediate,
                false,
                info2.created_at + Duration::seconds(1),
            )
            .unwrap()
            .is_none()
        );

        // Transitioning to idle (`bot_is_idle == true`) flushes both immediately without waiting 60s
        let flushed = claim_bot_inbox_wakeup(
            &store,
            &bot.id,
            BotInboxWakeupMode::Immediate,
            true,
            info2.created_at + Duration::seconds(2),
        )
        .unwrap()
        .expect("transitioning to idle should immediately flush pending notifications");
        assert!(flushed.is_digest);
        assert_eq!(flushed.messages.len(), 2);
        assert_eq!(flushed.messages[0].id, info1.id);
        assert_eq!(flushed.messages[1].id, info2.id);

        // Busy bot still wakes immediately on Urgent (>= immediate_min_severity)
        let urgent = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "session_event",
                "session_failed",
                InboxSeverity::Urgent,
                "Session C failed",
                "Error",
                "{}",
            )
            .unwrap()
            .unwrap();
        let imm = claim_bot_inbox_wakeup(
            &store,
            &bot.id,
            BotInboxWakeupMode::Immediate,
            false,
            urgent.created_at + Duration::seconds(1),
        )
        .unwrap()
        .expect("busy bot should still wake immediately on urgent notifications");
        assert!(!imm.is_digest);
        assert_eq!(imm.messages.len(), 1);
        assert_eq!(imm.messages[0].id, urgent.id);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_coalesced_wakeup_preserves_full_multiline_body_cleanly() {
        let long_body = format!(
            "Session 'Refactor' (id: s1) completed its turn.\r\nSummary:\r\n- Item 1: {}\r\n\r\n- Item 2: {}",
            "x".repeat(200),
            "y".repeat(250),
        );
        let msg = InboxMessage {
            id: "msg-multiline".to_string(),
            bot_id: "bot-1".to_string(),
            source: "session_event".to_string(),
            event_type: "session_finished".to_string(),
            severity: InboxSeverity::Info,
            title: "Session finished: Refactor".to_string(),
            body: long_body,
            metadata_json: "{}".to_string(),
            created_at: Utc::now(),
            notified_at: None,
            acked_at: None,
        };

        let digest = format_coalesced_wakeup(&[msg], true);
        assert!(digest.contains(&"x".repeat(200)));
        assert!(digest.contains(&"y".repeat(250)));
        assert!(!digest.contains('\r'), "CRLF should be normalized to LF");
        // Blank lines inside multi-line bodies should not have dangling trailing indentation
        assert!(
            !digest.lines().any(|line| !line.is_empty() && line.trim().is_empty()),
            "blank lines should not contain trailing spaces"
        );
    }

    #[test]
    fn user_issue_events_enqueue_expected_payloads_and_severities() {
        let dir = temp_dir("user_issue_events");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("KanbanSpace").unwrap();
        let mut bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();

        // 1. issue_created
        let issue = store
            .create_issue(&space.id, "Add dark mode", "", IssueStatus::Todo, None)
            .unwrap();
        let created_msg =
            enqueue_issue_created(&store, &issue).expect("issue_created should be enqueued");
        assert_eq!(created_msg.bot_id, bot.id);
        assert_eq!(created_msg.source, "issue_event");
        assert_eq!(created_msg.event_type, ISSUE_CREATED_EVENT_TYPE);
        assert_eq!(created_msg.severity, InboxSeverity::Info);
        assert!(created_msg.title.contains(&format!("#{}", issue.number)));
        assert!(created_msg.title.contains("Add dark mode"));
        let created_meta: Value = serde_json::from_str(&created_msg.metadata_json).unwrap();
        assert_eq!(created_meta["issue_id"], issue.id);
        assert_eq!(created_meta["issue_number"], issue.number);
        assert_eq!(created_meta["title"], "Add dark mode");
        assert_eq!(created_meta["status"], "todo");
        assert_eq!(created_meta["position"], 0);

        // 2. issue_updated (empty changed_fields -> no-op; non-empty -> Low)
        assert!(enqueue_issue_updated(&store, &issue, &[]).is_none());
        let mut edited = issue.clone();
        edited.title = "Add dark mode theme".to_string();
        edited.description = "Support system preference".to_string();
        store.update_issue(&edited).unwrap();
        let updated_msg = enqueue_issue_updated(&store, &edited, &["title", "description"])
            .expect("issue_updated should be enqueued");
        assert_eq!(updated_msg.event_type, ISSUE_UPDATED_EVENT_TYPE);
        assert_eq!(updated_msg.severity, InboxSeverity::Low);
        assert!(updated_msg.body.contains("title, description"));
        let updated_meta: Value = serde_json::from_str(&updated_msg.metadata_json).unwrap();
        assert_eq!(updated_meta["issue_id"], edited.id);
        assert_eq!(updated_meta["issue_number"], edited.number);
        assert_eq!(updated_meta["title"], "Add dark mode theme");
        assert_eq!(
            updated_meta["changed_fields"],
            json!(["title", "description"])
        );

        // 3. issue_moved -> same status is no-op; to in_progress is Warning; to review is Info
        assert!(enqueue_issue_moved(&store, &edited, IssueStatus::Todo).is_none());
        let moved_wip = store
            .move_issue_to_position(&edited.id, IssueStatus::InProgress, None)
            .unwrap();
        let wip_msg = enqueue_issue_moved(&store, &moved_wip, IssueStatus::Todo)
            .expect("move to in_progress should be enqueued");
        assert_eq!(wip_msg.event_type, ISSUE_MOVED_EVENT_TYPE);
        assert_eq!(wip_msg.severity, InboxSeverity::Warning);
        assert!(wip_msg.title.contains("In Progress"));
        let wip_meta: Value = serde_json::from_str(&wip_msg.metadata_json).unwrap();
        assert_eq!(wip_meta["issue_id"], moved_wip.id);
        assert_eq!(wip_meta["from_status"], "todo");
        assert_eq!(wip_meta["to_status"], "in_progress");
        assert_eq!(wip_meta["position"], 0);

        let moved_review = store
            .move_issue_to_position(&moved_wip.id, IssueStatus::Review, None)
            .unwrap();
        let review_msg = enqueue_issue_moved(&store, &moved_review, IssueStatus::InProgress)
            .expect("move to review should be enqueued");
        assert_eq!(review_msg.event_type, ISSUE_MOVED_EVENT_TYPE);
        assert_eq!(review_msg.severity, InboxSeverity::Info);
        let review_meta: Value = serde_json::from_str(&review_msg.metadata_json).unwrap();
        assert_eq!(review_meta["from_status"], "in_progress");
        assert_eq!(review_meta["to_status"], "review");
        assert_eq!(review_meta["position"], 0);

        // 4. issue_deleted
        store.delete_issue(&moved_review.id).unwrap();
        let deleted_msg = enqueue_issue_deleted(&store, &moved_review)
            .expect("issue_deleted should be enqueued");
        assert_eq!(deleted_msg.event_type, ISSUE_DELETED_EVENT_TYPE);
        assert_eq!(deleted_msg.severity, InboxSeverity::Info);
        let deleted_meta: Value = serde_json::from_str(&deleted_msg.metadata_json).unwrap();
        assert_eq!(deleted_meta["issue_id"], moved_review.id);
        assert_eq!(deleted_meta["issue_number"], moved_review.number);
        assert_eq!(deleted_meta["title"], "Add dark mode theme");
        assert_eq!(deleted_meta["status"], "review");

        // 5. Paused bot drops issue events cleanly
        bot.paused = true;
        store.update_bot(&bot).unwrap();
        let issue2 = store
            .create_issue(&space.id, "While paused", "", IssueStatus::Todo, None)
            .unwrap();
        assert!(enqueue_issue_created(&store, &issue2).is_none());
        assert!(enqueue_issue_updated(&store, &issue2, &["title"]).is_none());
        assert!(enqueue_issue_deleted(&store, &issue2).is_none());

        // 6. Muted event type is skipped for wake-up
        bot.paused = false;
        store.update_bot(&bot).unwrap();
        store.ack_all_bot_inbox_messages(&bot.id).unwrap();
        store
            .update_bot_inbox_settings(
                &bot.id,
                Some(InboxSeverity::Warning),
                None,
                Some(vec![ISSUE_CREATED_EVENT_TYPE.to_string()]),
                None,
            )
            .unwrap();
        let muted_issue = store
            .create_issue(&space.id, "Muted create", "", IssueStatus::Todo, None)
            .unwrap();
        assert!(enqueue_issue_created(&store, &muted_issue).is_some());
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Immediate,
                true,
                Utc::now(),
            )
            .unwrap()
            .is_none(),
            "muted issue_created must not trigger wake-up"
        );

        // Unmuted Warning (`issue_moved` -> `in_progress`) wakes even a busy bot when threshold is Warning
        let wip2 = store
            .move_issue_to_position(&muted_issue.id, IssueStatus::InProgress, None)
            .unwrap();
        assert!(enqueue_issue_moved(&store, &wip2, IssueStatus::Todo).is_some());
        let wakeup = claim_bot_inbox_wakeup(
            &store,
            &bot.id,
            BotInboxWakeupMode::Immediate,
            false,
            Utc::now(),
        )
        .unwrap()
        .expect("Warning issue_moved to in_progress should wake busy bot at Warning threshold");
        assert!(!wakeup.is_digest);
        assert_eq!(wakeup.messages.len(), 1);
        assert_eq!(wakeup.messages[0].event_type, ISSUE_MOVED_EVENT_TYPE);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue_reordered_coalesces_unread_rows_and_skips_noop() {
        let dir = temp_dir("issue_reordered_coalesce");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("ReorderSpace").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();

        let i1 = store
            .create_issue(&space.id, "First", "", IssueStatus::Todo, None)
            .unwrap();
        let i2 = store
            .create_issue(&space.id, "Second", "", IssueStatus::Todo, None)
            .unwrap();
        let _i3 = store
            .create_issue(&space.id, "Third", "", IssueStatus::Todo, None)
            .unwrap();

        // No-op when from_position == to_position
        assert!(enqueue_issue_reordered(&store, &i1, i1.position).is_none());

        // Drag #1 from 0 -> 2
        let i1_pos2 = store.reorder_issue(&i1.id, 2).unwrap();
        let r1 = enqueue_issue_reordered(&store, &i1_pos2, 0)
            .expect("first reorder should enqueue a message");
        assert_eq!(r1.event_type, ISSUE_REORDERED_EVENT_TYPE);
        assert_eq!(r1.severity, InboxSeverity::Low);
        let m1: Value = serde_json::from_str(&r1.metadata_json).unwrap();
        assert_eq!(m1["issue_id"], i1.id);
        assert_eq!(m1["from_position"], 0);
        assert_eq!(m1["to_position"], 2);

        // Rapidly drag #1 again from 2 -> 1 while unread -> coalesces into same row, preserving from_position=0
        let i1_pos1 = store.reorder_issue(&i1.id, 1).unwrap();
        let r2 = enqueue_issue_reordered(&store, &i1_pos1, 2)
            .expect("second reorder should coalesce into existing unread message");
        assert_eq!(r2.id, r1.id, "should update existing unread row in place");
        let m2: Value = serde_json::from_str(&r2.metadata_json).unwrap();
        assert_eq!(m2["issue_id"], i1.id);
        assert_eq!(m2["from_position"], 0);
        assert_eq!(m2["to_position"], 1);
        assert!(r2.body.contains("from position 0 to 1"));

        let unread = store.list_bot_inbox_messages(&bot.id, true, 50).unwrap();
        assert_eq!(unread.len(), 1, "coalesced reorders must not spam duplicate rows");

        // Reordering a different issue (#2) creates its own separate unread row
        let i2_pos2 = store.reorder_issue(&i2.id, 2).unwrap();
        let r_other = enqueue_issue_reordered(&store, &i2_pos2, 0)
            .expect("different issue should enqueue its own reorder message");
        assert_ne!(r_other.id, r1.id);
        let unread = store.list_bot_inbox_messages(&bot.id, true, 50).unwrap();
        assert_eq!(unread.len(), 2);

        // After acknowledging #1's reorder message, a subsequent reorder creates a fresh row
        store.ack_bot_inbox_message(&bot.id, &r1.id).unwrap();
        let i1_pos0 = store.reorder_issue(&i1.id, 0).unwrap();
        let r3 = enqueue_issue_reordered(&store, &i1_pos0, 1)
            .expect("reorder after ack should create a fresh row");
        assert_ne!(r3.id, r1.id);
        let m3: Value = serde_json::from_str(&r3.metadata_json).unwrap();
        assert_eq!(m3["from_position"], 1);
        assert_eq!(m3["to_position"], 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bot_schedule_fired_routes_through_inbox_respecting_severity_muting_pause_and_non_bot_sessions() {
        use chrono::Duration;
        use horsie_extensions::ScheduleKind;

        let dir = temp_dir("schedule_fired_inbox_routing");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("SchedInboxSpace").unwrap();
        let mut bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        let regular_session = store
            .create_session_in_space(
                &space.id,
                Some("Regular Coding Session".into()),
                "openai",
                "gpt-4o",
            )
            .unwrap();

        let t0 = Utc::now();

        let make_task = |id: &str,
                         session_id: &str,
                         label: Option<&str>,
                         prompt: &str,
                         severity: InboxSeverity,
                         run_count: u64| ScheduledTask {
            id: id.to_string(),
            session_id: session_id.to_string(),
            label: label.map(ToString::to_string),
            prompt: prompt.to_string(),
            kind: ScheduleKind::Interval { interval_secs: 60 },
            next_run_at: Some(t0 + Duration::seconds(60)),
            last_run_at: Some(t0),
            run_count,
            max_runs: None,
            enabled: true,
            paused_by_bot: false,
            severity,
            created_at: t0,
        };

        // 1. Regular (non-bot) session: enqueue_bot_schedule_fired returns None so direct wake-up stays intact
        let regular_task = make_task(
            "sched_reg1",
            &regular_session.id,
            Some("Regular Timer"),
            "check build",
            InboxSeverity::Urgent,
            1,
        );
        assert!(
            enqueue_bot_schedule_fired(&store, &regular_task).is_none(),
            "non-bot session schedule must not route into bot inbox"
        );
        assert!(
            store
                .list_bot_inbox_messages(&bot.id, false, 20)
                .unwrap()
                .is_empty()
        );

        // 2. Urgent bot schedule -> enqueues with expected fields and wakes even a busy bot immediately
        let urgent_task = make_task(
            "sched_urg1",
            &bot.session_id,
            Some("Production Watchdog"),
            "Verify deployment health now",
            InboxSeverity::Urgent,
            3,
        );
        let msg_urgent = enqueue_bot_schedule_fired(&store, &urgent_task)
            .expect("bot schedule should enqueue into bot inbox");
        assert_eq!(msg_urgent.bot_id, bot.id);
        assert_eq!(msg_urgent.source, "schedule");
        assert_eq!(msg_urgent.event_type, SCHEDULE_FIRED_EVENT_TYPE);
        assert_eq!(msg_urgent.severity, InboxSeverity::Urgent);
        assert_eq!(msg_urgent.title, "Production Watchdog");
        assert_eq!(msg_urgent.body, "Verify deployment health now");
        let meta: Value = serde_json::from_str(&msg_urgent.metadata_json).unwrap();
        assert_eq!(meta["schedule_id"], "sched_urg1");
        assert_eq!(meta["label"], "Production Watchdog");
        assert_eq!(meta["run_count"], 3);

        let urgent_wakeup = claim_bot_inbox_wakeup(
            &store,
            &bot.id,
            BotInboxWakeupMode::Immediate,
            false, // bot is busy
            t0,
        )
        .unwrap()
        .expect("urgent schedule must wake even a busy bot immediately");
        assert!(!urgent_wakeup.is_digest);
        assert_eq!(urgent_wakeup.messages.len(), 1);
        assert_eq!(urgent_wakeup.messages[0].id, msg_urgent.id);

        // 3. Info / Low bot schedules when busy -> do NOT wake immediately; batch into next due digest
        let info_task = make_task(
            "sched_inf1",
            &bot.session_id,
            None, // verifies title falls back to task.id when label is None
            "Review backlog triage",
            InboxSeverity::Info,
            1,
        );
        let low_task = make_task(
            "sched_low1",
            &bot.session_id,
            Some("   "), // verifies whitespace-only label falls back to task.id
            "Clean up old notes",
            InboxSeverity::Low,
            2,
        );
        let msg_info = enqueue_bot_schedule_fired(&store, &info_task).unwrap();
        let msg_low = enqueue_bot_schedule_fired(&store, &low_task).unwrap();
        assert_eq!(msg_info.title, "sched_inf1");
        assert_eq!(msg_low.title, "sched_low1");

        // Busy bot in Immediate mode -> waits for digest
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Immediate,
                false,
                t0 + Duration::seconds(5),
            )
            .unwrap()
            .is_none(),
            "info/low schedules must not immediately wake a busy bot under default Urgent threshold"
        );

        // Digest tick after digest_interval_secs (default 60s) -> coalesces both into a single digest
        let digest_wakeup = claim_bot_inbox_wakeup(
            &store,
            &bot.id,
            BotInboxWakeupMode::Digest,
            false,
            t0 + Duration::seconds(120),
        )
        .unwrap()
        .expect("info/low schedules should batch into due digest");
        assert!(digest_wakeup.is_digest);
        assert_eq!(digest_wakeup.messages.len(), 2);

        // 4. Muting `schedule_fired` prevents automatic wake-ups while still storing the inbox item
        store
            .update_bot_inbox_settings(
                &bot.id,
                None,
                None,
                Some(vec![SCHEDULE_FIRED_EVENT_TYPE.to_string()]),
                None,
            )
            .unwrap();
        let muted_task = make_task(
            "sched_mut1",
            &bot.session_id,
            Some("Muted Urgent"),
            "Should stay silent",
            InboxSeverity::Urgent,
            1,
        );
        let msg_muted = enqueue_bot_schedule_fired(&store, &muted_task).unwrap();
        assert_eq!(msg_muted.event_type, SCHEDULE_FIRED_EVENT_TYPE);
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Immediate,
                true, // even when idle
                t0 + Duration::seconds(130),
            )
            .unwrap()
            .is_none(),
            "muted schedule_fired must not trigger immediate wake-up"
        );
        assert!(
            claim_bot_inbox_wakeup(
                &store,
                &bot.id,
                BotInboxWakeupMode::Digest,
                true,
                t0 + Duration::seconds(300),
            )
            .unwrap()
            .is_none(),
            "muted schedule_fired must not trigger digest wake-up"
        );

        // 5. Paused bot -> enqueue_bot_schedule_fired returns None
        store
            .update_bot_inbox_settings(&bot.id, None, None, Some(vec![]), None)
            .unwrap();
        bot.paused = true;
        store.update_bot(&bot).unwrap();
        let paused_task = make_task(
            "sched_pau1",
            &bot.session_id,
            Some("While Paused"),
            "Should not enqueue",
            InboxSeverity::Urgent,
            1,
        );
        assert!(
            enqueue_bot_schedule_fired(&store, &paused_task).is_none(),
            "paused bot must not enqueue fired schedules"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_session_finish_snippet_uses_last_assistant_text_and_caps_it() {
        use horsie_core::ToolCall as Call;
        let summary = "Detailed summary ".repeat(30);
        let tool_only = Message::new(
            Role::Assistant,
            vec![horsie_core::ContentBlock::ToolCall(Call {
                id: "call_1".to_string(),
                name: "read".to_string(),
                arguments: json!({ "path": "Cargo.toml" }),
                provider_meta: Default::default(),
            })],
        );
        let messages = vec![
            Message::user_text("Run checks"),
            Message::assistant(vec![horsie_core::ContentBlock::Text {
                text: format!("\n  {summary}  \n"),
            }]),
            tool_only,
        ];
        assert_eq!(extract_session_finish_snippet(&messages), summary.trim());

        let blank = vec![Message::assistant(vec![horsie_core::ContentBlock::Text {
            text: "  \n\t ".to_string(),
        }])];
        assert!(extract_session_finish_snippet(&blank).is_empty());

        let long = vec![Message::assistant(vec![horsie_core::ContentBlock::Text {
            text: "x".repeat(SESSION_FINISH_SUMMARY_MAX_CHARS + 50),
        }])];
        let capped = extract_session_finish_snippet(&long);
        assert_eq!(capped.chars().count(), SESSION_FINISH_SUMMARY_MAX_CHARS + 1);
        assert!(capped.ends_with('…'));
    }

    #[test]
    fn format_session_finish_body_handles_empty_single_and_multiline_summaries() {
        assert_eq!(
            format_session_finish_body("Build", "sess-1", "   "),
            "Session 'Build' (id: sess-1) completed its turn."
        );
        assert_eq!(
            format_session_finish_body("Build", "sess-1", "  All tests pass.  "),
            "Session 'Build' (id: sess-1) completed its turn.\nSummary: All tests pass."
        );
        assert_eq!(
            format_session_finish_body("Build", "sess-1", "Line 1\n\nLine 2"),
            "Session 'Build' (id: sess-1) completed its turn.\nSummary:\nLine 1\n\nLine 2"
        );
    }

    #[test]
    fn turn_outcome_maps_every_stop_reason() {
        assert_eq!(
            turn_end_failure_notice(&StopReason::MaxTokens).as_deref(),
            Some("Stopped: model reached maximum output token limit (MAX_TOKENS).")
        );
        assert_eq!(
            turn_end_failure_notice(&StopReason::Other("max_steps_reached (100)".into())).as_deref(),
            Some("Stopped unexpectedly: max_steps_reached (100)")
        );
        for reason in [
            StopReason::EndTurn,
            StopReason::ToolUse,
            StopReason::Interrupted,
            StopReason::Error,
        ] {
            assert_eq!(turn_end_failure_notice(&reason), None);
        }

        use SessionTurnOutcome::*;
        assert_eq!(SessionTurnOutcome::from_stop_reason(&StopReason::EndTurn, None), Finished);
        assert_eq!(SessionTurnOutcome::from_stop_reason(&StopReason::ToolUse, None), Finished);
        assert_eq!(
            SessionTurnOutcome::from_stop_reason(&StopReason::Interrupted, None),
            Interrupted
        );
        assert_eq!(
            SessionTurnOutcome::from_stop_reason(&StopReason::Error, Some("boom".into())),
            Failed("boom".into())
        );
        assert!(matches!(
            SessionTurnOutcome::from_stop_reason(&StopReason::MaxTokens, None),
            Failed(ref m) if m.contains("MAX_TOKENS")
        ));
    }
}
