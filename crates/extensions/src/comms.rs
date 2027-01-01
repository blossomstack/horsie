//! SQLite-backed inter-space messaging log & thread helpers.

use crate::session_store::{ROOT_SPACE_ID, ROOT_SPACE_NAME, SessionStore, write_tx};
use chrono::{DateTime, Duration, Utc};
use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader};
use horsie_core::{
    AgentError, BotMeta, ContentBlock, MESSAGE_ORIGIN_COMPACTION, MESSAGE_ORIGIN_HUMAN, Message,
    Result, Role, SessionEntry, new_id,
};

/// One-time migration marker for backfilling `comms_feed_items` from `inter_space_messages`
/// and existing session JSONL histories.
pub const COMMS_FEED_ITEMS_BACKFILL_MIGRATION: &str = "comms_feed_items_backfill_v1";

/// Maximum number of inter-space messages allowed in a single thread within
/// [`INTER_SPACE_HOP_WINDOW_SECS`] before the loop guard blocks further delivery.
pub const MAX_INTER_SPACE_HOPS: usize = 10;

/// Secondary cap: maximum number of inter-space messages allowed between any unordered pair
/// of spaces within [`INTER_SPACE_HOP_WINDOW_SECS`] (prevents omitting `thread_id` to
/// ping-pong indefinitely).
pub const MAX_INTER_SPACE_PAIR_HOPS: usize = 24;

/// Rolling time window (in seconds) for loop protection (30 minutes).
pub const INTER_SPACE_HOP_WINDOW_SECS: i64 = 30 * 60;

/// Default maximum number of messages returned by [`SessionStore::list_inter_space_messages`].
pub const DEFAULT_COMMS_LIST_LIMIT: usize = 100;

/// Hard upper bound on `limit` for [`SessionStore::list_inter_space_messages`].
pub const MAX_COMMS_LIST_LIMIT: usize = 500;

/// Classification of an inter-space message logged in `inter_space_messages`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterSpaceMessageKind {
    Request,
    Reply,
    Info,
    Delegation,
    Escalation,
    Report,
}

impl InterSpaceMessageKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Reply => "reply",
            Self::Info => "info",
            Self::Delegation => "delegation",
            Self::Escalation => "escalation",
            Self::Report => "report",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "request" => Some(Self::Request),
            "reply" => Some(Self::Reply),
            "info" => Some(Self::Info),
            "delegation" => Some(Self::Delegation),
            "escalation" => Some(Self::Escalation),
            "report" => Some(Self::Report),
            _ => None,
        }
    }
}

/// Persisted row from the `inter_space_messages` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterSpaceMessageRecord {
    pub id: String,
    pub thread_id: String,
    pub from_space_id: String,
    pub from_bot_id: Option<String>,
    pub to_space_id: String,
    pub to_bot_id: Option<String>,
    pub kind: InterSpaceMessageKind,
    pub subject: String,
    pub body: String,
    pub hop_count: i64,
    pub created_at: String,
}

/// Input parameters for inserting a new row into `inter_space_messages`.
#[derive(Debug, Clone)]
pub struct NewInterSpaceMessage {
    pub id: Option<String>,
    pub thread_id: Option<String>,
    pub from_space_id: String,
    pub from_bot_id: Option<String>,
    pub to_space_id: String,
    pub to_bot_id: Option<String>,
    pub kind: InterSpaceMessageKind,
    pub subject: String,
    pub body: String,
    pub hop_count: i64,
}

/// Guard options evaluated atomically inside [`SessionStore::insert_inter_space_message_checked`].
#[derive(Debug, Clone, Copy)]
pub struct CheckedInsertOptions {
    /// If true and `thread_id` already exists in `inter_space_messages`, require both
    /// `from_space_id` and `to_space_id` to already be participants in that thread.
    pub enforce_participants: bool,
    /// If true, enforce both [`MAX_INTER_SPACE_HOPS`] on the thread and
    /// [`MAX_INTER_SPACE_PAIR_HOPS`] across the unordered `{from_space_id, to_space_id}` pair.
    pub enforce_hop_limits: bool,
}

/// Errors returned by [`SessionStore::insert_inter_space_message_checked`].
#[derive(Debug, thiserror::Error)]
pub enum InsertInterSpaceMessageError {
    #[error(
        "Access denied: cannot post into existing thread '{thread_id}' because both '{from_space_id}' and '{to_space_id}' must already be participants."
    )]
    NotParticipant {
        thread_id: String,
        from_space_id: String,
        to_space_id: String,
    },
    #[error(
        "Loop guard blocked delivery: thread '{thread_id}' already has {existing_hops} hops within the last {} minutes (limit: {max_hops}).",
        INTER_SPACE_HOP_WINDOW_SECS / 60
    )]
    ThreadHopLimitExceeded {
        thread_id: String,
        existing_hops: usize,
        max_hops: usize,
    },
    #[error(
        "Loop guard blocked delivery: space pair '{from_space_id}' ↔ '{to_space_id}' already has {existing_hops} messages within the last {} minutes (limit: {max_hops}).",
        INTER_SPACE_HOP_WINDOW_SECS / 60
    )]
    PairHopLimitExceeded {
        from_space_id: String,
        to_space_id: String,
        existing_hops: usize,
        max_hops: usize,
    },
    #[error(transparent)]
    Storage(#[from] AgentError),
}

fn row_to_record(row: &Row<'_>) -> rusqlite::Result<InterSpaceMessageRecord> {
    let kind_raw: String = row.get(6)?;
    let kind = InterSpaceMessageKind::parse(&kind_raw).unwrap_or(InterSpaceMessageKind::Info);
    Ok(InterSpaceMessageRecord {
        id: row.get(0)?,
        thread_id: row.get(1)?,
        from_space_id: row.get(2)?,
        from_bot_id: row.get(3)?,
        to_space_id: row.get(4)?,
        to_bot_id: row.get(5)?,
        kind,
        subject: row.get(7)?,
        body: row.get(8)?,
        hop_count: row.get(9)?,
        created_at: row.get(10)?,
    })
}

impl SessionStore {
    /// Persists a new inter-space message inside an `IMMEDIATE` SQLite write transaction.
    pub fn insert_inter_space_message(
        &self,
        msg: NewInterSpaceMessage,
    ) -> Result<InterSpaceMessageRecord> {
        self.insert_inter_space_message_checked(
            msg,
            CheckedInsertOptions {
                enforce_participants: false,
                enforce_hop_limits: false,
            },
        )
        .map_err(|e| match e {
            InsertInterSpaceMessageError::Storage(err) => err,
            other => AgentError::Storage(other.to_string()),
        })
    }

    /// Atomically validates thread participation, rolling-window thread hop limit, and
    /// unordered space-pair hop limit before inserting into `inter_space_messages` inside a
    /// single `IMMEDIATE` SQLite write transaction.
    pub fn insert_inter_space_message_checked(
        &self,
        msg: NewInterSpaceMessage,
        opts: CheckedInsertOptions,
    ) -> std::result::Result<InterSpaceMessageRecord, InsertInterSpaceMessageError> {
        let id = msg
            .id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(new_id);
        let thread_id = msg
            .thread_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.clone());
        let created_at = Utc::now().to_rfc3339();
        let cutoff = Utc::now() - Duration::seconds(INTER_SPACE_HOP_WINDOW_SECS);
        let subject = msg.subject.trim().to_string();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("failed to start write tx: {e}")))?;

        let mut existing_thread_hops = 0usize;
        let mut participants = BTreeSet::new();
        let mut thread_exists = false;
        {
            let mut stmt = tx
                .prepare(
                    "SELECT from_space_id, to_space_id, created_at
                     FROM inter_space_messages
                     WHERE thread_id = ?1",
                )
                .map_err(|e| {
                    AgentError::Storage(format!("failed to prepare thread check query: {e}"))
                })?;
            let rows = stmt
                .query_map(params![thread_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| {
                    AgentError::Storage(format!("failed to query existing thread rows: {e}"))
                })?;
            for row in rows {
                let (from_s, to_s, ts) = row.map_err(|e| {
                    AgentError::Storage(format!("failed to read existing thread row: {e}"))
                })?;
                thread_exists = true;
                participants.insert(from_s);
                participants.insert(to_s);
                if let Ok(parsed) = DateTime::parse_from_rfc3339(&ts) {
                    if parsed.with_timezone(&Utc) >= cutoff {
                        existing_thread_hops += 1;
                    }
                }
            }
        }

        if opts.enforce_participants
            && thread_exists
            && (!participants.contains(&msg.from_space_id)
                || !participants.contains(&msg.to_space_id))
        {
            return Err(InsertInterSpaceMessageError::NotParticipant {
                thread_id,
                from_space_id: msg.from_space_id,
                to_space_id: msg.to_space_id,
            });
        }

        if opts.enforce_hop_limits {
            if existing_thread_hops >= MAX_INTER_SPACE_HOPS {
                return Err(InsertInterSpaceMessageError::ThreadHopLimitExceeded {
                    thread_id,
                    existing_hops: existing_thread_hops,
                    max_hops: MAX_INTER_SPACE_HOPS,
                });
            }

            let mut existing_pair_hops = 0usize;
            {
                let mut stmt = tx
                    .prepare(
                        "SELECT created_at FROM inter_space_messages
                         WHERE (from_space_id = ?1 AND to_space_id = ?2)
                            OR (from_space_id = ?2 AND to_space_id = ?1)",
                    )
                    .map_err(|e| {
                        AgentError::Storage(format!("failed to prepare pair hop query: {e}"))
                    })?;
                let rows = stmt
                    .query_map(params![msg.from_space_id, msg.to_space_id], |row| {
                        row.get::<_, String>(0)
                    })
                    .map_err(|e| {
                        AgentError::Storage(format!("failed to query pair hops: {e}"))
                    })?;
                for row in rows {
                    let ts = row.map_err(|e| {
                        AgentError::Storage(format!("failed to read pair hop timestamp: {e}"))
                    })?;
                    if let Ok(parsed) = DateTime::parse_from_rfc3339(&ts) {
                        if parsed.with_timezone(&Utc) >= cutoff {
                            existing_pair_hops += 1;
                        }
                    }
                }
            }

            if existing_pair_hops >= MAX_INTER_SPACE_PAIR_HOPS {
                return Err(InsertInterSpaceMessageError::PairHopLimitExceeded {
                    from_space_id: msg.from_space_id,
                    to_space_id: msg.to_space_id,
                    existing_hops: existing_pair_hops,
                    max_hops: MAX_INTER_SPACE_PAIR_HOPS,
                });
            }
        }

        let hop_count = if opts.enforce_hop_limits || thread_exists {
            (existing_thread_hops + 1) as i64
        } else {
            msg.hop_count.max(1)
        };

        let record = InterSpaceMessageRecord {
            id,
            thread_id,
            from_space_id: msg.from_space_id,
            from_bot_id: msg.from_bot_id,
            to_space_id: msg.to_space_id,
            to_bot_id: msg.to_bot_id,
            kind: msg.kind,
            subject,
            body: msg.body,
            hop_count,
            created_at,
        };

        tx.execute(
            "INSERT INTO inter_space_messages (
                id, thread_id, from_space_id, from_bot_id, to_space_id, to_bot_id,
                kind, subject, body, hop_count, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                record.id,
                record.thread_id,
                record.from_space_id,
                record.from_bot_id,
                record.to_space_id,
                record.to_bot_id,
                record.kind.as_str(),
                record.subject,
                record.body,
                record.hop_count,
                record.created_at,
            ],
        )
        .map_err(|e| AgentError::Storage(format!("failed to insert inter_space_message: {e}")))?;

        let mut spaces = HashMap::new();
        if let Some(info) = load_space_bot_info_in_tx(&tx, &record.from_space_id) {
            spaces.insert(record.from_space_id.clone(), info);
        }
        if record.to_space_id != record.from_space_id {
            if let Some(info) = load_space_bot_info_in_tx(&tx, &record.to_space_id) {
                spaces.insert(record.to_space_id.clone(), info);
            }
        }
        let feed_item = inter_space_record_to_feed_item(&record, &spaces);
        insert_comms_feed_item_in_tx(&tx, &feed_item)?;

        tx.commit().map_err(|e| {
            AgentError::Storage(format!("failed to commit inter_space_message: {e}"))
        })?;
        Ok(record)
    }

    /// Removes a persisted row from `inter_space_messages` (used to roll back if inbox
    /// delivery fails concurrently after a checked insert).
    pub fn delete_inter_space_message(&self, id: &str) -> Result<bool> {
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("failed to start write tx: {e}")))?;
        let deleted = tx
            .execute("DELETE FROM inter_space_messages WHERE id = ?1", params![id])
            .map_err(|e| {
                AgentError::Storage(format!("failed to delete inter_space_message: {e}"))
            })?;
        let _ = tx.execute("DELETE FROM comms_feed_items WHERE id = ?1", params![id]);
        tx.commit().map_err(|e| {
            AgentError::Storage(format!("failed to commit inter_space_message delete: {e}"))
        })?;
        Ok(deleted > 0)
    }

    /// Lists inter-space messages with optional `space_id` (matching sender or recipient) and
    /// `thread_id` filters.
    ///
    /// When `thread_id` is specified, messages are returned chronologically (`ASC`).
    /// Otherwise, messages are returned newest-first (`DESC`) for the read-only feed.
    pub fn list_inter_space_messages(
        &self,
        space_id: Option<&str>,
        thread_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<InterSpaceMessageRecord>> {
        let space_filter = space_id.map(str::trim).filter(|s| !s.is_empty());
        let thread_filter = thread_id.map(str::trim).filter(|s| !s.is_empty());
        let capped_limit = if limit == 0 {
            DEFAULT_COMMS_LIST_LIMIT
        } else {
            limit.min(MAX_COMMS_LIST_LIMIT)
        } as i64;

        let conn = self.lock_db();
        let order = if thread_filter.is_some() {
            "ORDER BY created_at ASC, rowid ASC"
        } else {
            "ORDER BY created_at DESC, rowid DESC"
        };

        let mut clauses: Vec<&str> = Vec::new();
        let mut owned_params: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(tid) = thread_filter {
            clauses.push("thread_id = ?");
            owned_params.push(rusqlite::types::Value::Text(tid.to_string()));
        }
        if let Some(sid) = space_filter {
            clauses.push("(from_space_id = ? OR to_space_id = ?)");
            owned_params.push(rusqlite::types::Value::Text(sid.to_string()));
            owned_params.push(rusqlite::types::Value::Text(sid.to_string()));
        }
        owned_params.push(rusqlite::types::Value::Integer(capped_limit));

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let sql = format!(
            "SELECT id, thread_id, from_space_id, from_bot_id, to_space_id, to_bot_id,
                    kind, subject, body, hop_count, created_at
             FROM inter_space_messages
             {where_sql}
             {order}
             LIMIT ?"
        );

        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| AgentError::Storage(format!("failed to prepare comms query: {e}")))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(owned_params.iter()), row_to_record)
            .map_err(|e| {
                AgentError::Storage(format!("failed to query inter_space_messages: {e}"))
            })?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| {
                AgentError::Storage(format!("failed to read inter_space_message row: {e}"))
            })?);
        }
        Ok(out)
    }

    /// Counts how many messages in `thread_id` were created within the last `window_secs`.
    pub fn count_recent_thread_hops(&self, thread_id: &str, window_secs: i64) -> Result<usize> {
        let tid = thread_id.trim();
        if tid.is_empty() {
            return Ok(0);
        }
        let cutoff = Utc::now() - Duration::seconds(window_secs.max(0));
        let conn = self.lock_db();
        let mut stmt = conn
            .prepare("SELECT created_at FROM inter_space_messages WHERE thread_id = ?1")
            .map_err(|e| {
                AgentError::Storage(format!("failed to prepare thread hop query: {e}"))
            })?;
        let rows = stmt
            .query_map(params![tid], |row| row.get::<_, String>(0))
            .map_err(|e| AgentError::Storage(format!("failed to query thread hops: {e}")))?;

        let mut count = 0usize;
        for row in rows {
            let ts = row
                .map_err(|e| AgentError::Storage(format!("failed to read hop timestamp: {e}")))?;
            if let Ok(parsed) = DateTime::parse_from_rfc3339(&ts) {
                if parsed.with_timezone(&Utc) >= cutoff {
                    count += 1;
                }
            }
        }
        Ok(count)
    }
}

/// Attachment metadata attached to a [`CommsFeedItemRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommsAttachmentRecord {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub url: String,
    pub is_image: bool,
}

/// Inline attachment payload resolved from a Comms-eligible session message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineCommsAttachment {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    pub data_base64: String,
}

/// Unified feed item returned by `GET /api/v1/comms/feed` and emitted over SSE.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommsFeedItemRecord {
    pub id: String,
    /// `"inter_space"` | `"user_to_maintainer"` | `"maintainer_to_user"` | `"user_to_session"` | `"compaction"`.
    pub source_kind: String,
    pub created_at: String,
    /// `"user"` | `"bot"` | `"system"`.
    pub sender_type: String,
    pub sender_name: String,
    pub sender_icon: Option<String>,
    pub sender_space_id: Option<String>,
    pub sender_space_name: Option<String>,
    pub recipient_alias: String,
    pub recipient_space_id: Option<String>,
    pub recipient_space_name: Option<String>,
    pub recipient_session_id: Option<String>,
    pub recipient_session_title: Option<String>,
    pub subject: Option<String>,
    pub body: String,
    pub kind: Option<String>,
    pub thread_id: Option<String>,
    pub hop_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<CommsAttachmentRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routed_by: Option<String>,
}

/// Enrichment metadata for a space and its optional Space Maintainer bot.
#[derive(Debug, Clone)]
pub struct SpaceBotInfo {
    pub space_name: String,
    pub bot_name: String,
    pub bot_icon: Option<String>,
    pub bot_session_id: Option<String>,
}

/// Returns `true` if `msg` is a human-authored `Role::User` message using an allowlist-first
/// policy on `Message.origin`:
/// - When `msg.origin` is present, returns `true` **only** if it equals `MESSAGE_ORIGIN_HUMAN`
///   (`"human"`). Any non-human origin (`"system_inbox"`, `"bot_delegated"`, `"compaction"`, or
///   any future origin) is never attributed to `"You"`.
/// - When `msg.origin` is `None` (pre-migration legacy JSONL rows only):
///   - Returns `false` when `allow_legacy_untagged == false` (coding sessions and live turns).
///   - When `allow_legacy_untagged == true` (pre-migration maintainer session backfill), excludes
///     `<compacted_history` summaries and synthetic Bot Inbox / System envelopes.
pub fn is_human_user_message(msg: &Message, allow_legacy_untagged: bool) -> bool {
    if msg.role != Role::User {
        return false;
    }
    if let Some(origin) = msg.origin.as_deref() {
        return origin == MESSAGE_ORIGIN_HUMAN;
    }
    if !allow_legacy_untagged {
        return false;
    }
    let body = extract_visible_text(msg);
    if body.trim_start().starts_with("<compacted_history") {
        return false;
    }
    !is_synthetic_bot_user_message(&body)
}

/// Parses the compacted message count from a `<compacted_history count="N">...` message body.
/// Returns `Some(count)` when the text begins with `<compacted_history` (defaulting to `0` if
/// the `count` attribute is missing or unparseable), or `None` otherwise.
pub fn parse_compacted_history_count(text: &str) -> Option<usize> {
    let trimmed = text.trim_start();
    if !trimmed.starts_with("<compacted_history") {
        return None;
    }
    let header_end = trimmed.find('>').unwrap_or(trimmed.len());
    let header = &trimmed[..header_end];
    if let Some(idx) = header.find("count=\"") {
        let rest = &header[idx + 7..];
        if let Some(end_quote) = rest.find('"') {
            if let Ok(n) = rest[..end_quote].trim().parse::<usize>() {
                return Some(n);
            }
        }
    }
    Some(0)
}

/// Returns `Some(compacted_count)` if `msg` is a history-compaction summary message (either
/// explicitly tagged with `MESSAGE_ORIGIN_COMPACTION` or a legacy untagged `<compacted_history`
/// entry).
pub fn parse_compacted_history_message(msg: &Message) -> Option<usize> {
    if msg.role != Role::User {
        return None;
    }
    let body = extract_visible_text(msg);
    if msg.origin.as_deref() == Some(MESSAGE_ORIGIN_COMPACTION) {
        return Some(parse_compacted_history_count(&body).unwrap_or(0));
    }
    if msg.origin.is_none() {
        return parse_compacted_history_count(&body);
    }
    None
}

fn format_with_commas(n: usize) -> String {
    let digits = n.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Formats a concise system indicator body for a session compaction event.
pub fn format_compaction_body(count: usize) -> String {
    match count {
        0 => "Compacted earlier messages".to_string(),
        1 => "Compacted 1 earlier message".to_string(),
        n => format!("Compacted {} earlier messages", format_with_commas(n)),
    }
}

/// Returns `true` if a `Role::User` message body is a synthetic Bot Inbox digest/alert,
/// scheduled wake-up, or system envelope that must be excluded from the human comms feed.
pub fn is_synthetic_bot_user_message(text: &str) -> bool {
    let trimmed = text.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    let first_line = trimmed
        .split_once('\n')
        .map(|(first, _)| first)
        .unwrap_or(trimmed)
        .trim();

    // Exact `[System]` / `[System: ...]` prefix check (case-insensitive, byte-safe for UTF-8).
    if first_line
        .as_bytes()
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"[system]") || p.eq_ignore_ascii_case(b"[system:"))
    {
        return true;
    }

    if !first_line.starts_with('[') || !first_line.ends_with(']') {
        return false;
    }
    let inner = &first_line[1..first_line.len() - 1];
    if inner.starts_with("Scheduled wake-up:")
        || inner.starts_with("Bot Inbox Digest:")
        || inner.starts_with("Bot Inbox Urgent Wake-Up:")
    {
        return true;
    }
    if let Some(after_prefix) = inner.strip_prefix("Bot Inbox") {
        // Match structured headers like `[Bot Inbox: ...]` or `[Bot Inbox Alert: ...]`,
        // while avoiding false positives on bare `[Bot Inbox]`.
        if (after_prefix.starts_with(':') || after_prefix.starts_with(' '))
            && after_prefix.contains(':')
        {
            return true;
        }
    }
    false
}

/// Returns `true` if an assistant reply is empty/whitespace-only or a literal
/// `"No response requested."` sentinel that should be omitted from the comms feed.
pub fn is_silent_assistant_reply(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    let normalized = trimmed.trim_end_matches('.');
    normalized.eq_ignore_ascii_case("no response requested")
}

/// Extracts concatenated visible text from a message's [`ContentBlock::Text`] blocks.
pub fn extract_visible_text(msg: &Message) -> String {
    let mut parts = Vec::new();
    for block in &msg.content {
        if let ContentBlock::Text { text } = block {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed);
            }
        }
    }
    parts.join("\n")
}

fn estimated_base64_decoded_len(encoded: &str) -> i64 {
    let trimmed = encoded.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let padding = trimmed
        .bytes()
        .rev()
        .take(2)
        .filter(|&b| b == b'=')
        .count();
    let len = trimmed.len();
    ((len * 3) / 4).saturating_sub(padding) as i64
}

/// Extracts image and file attachment metadata from a message's content blocks
/// for display in the unified comms feed and live SSE events.
///
/// Pure: never touches the filesystem. `is_image` is true only for raster MIME types
/// ([`horsie_core::RasterImageMime`]), matching the upload routes, so SVG is never inline.
pub fn extract_comms_attachments(msg: &Message) -> Vec<CommsAttachmentRecord> {
    let mut out = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::Image(img) => {
                if img.id.trim().is_empty() {
                    continue;
                }
                // Never stat `source_path`: it may be an untrusted client path, and this runs for
                // every live and historical message (A-6).
                let size_bytes = estimated_base64_decoded_len(&img.data_base64);
                out.push(CommsAttachmentRecord {
                    id: img.id.clone(),
                    filename: img.filename.clone().unwrap_or_else(|| "image".to_string()),
                    mime_type: img.media_type.clone(),
                    size_bytes,
                    url: format!("/api/v1/comms/attachments/{}", img.id),
                    is_image: horsie_core::is_raster_image_mime(&img.media_type),
                });
            }
            ContentBlock::File(file) => {
                if file.id.trim().is_empty() {
                    continue;
                }
                out.push(CommsAttachmentRecord {
                    id: file.id.clone(),
                    filename: file.filename.clone(),
                    mime_type: file.media_type.clone(),
                    size_bytes: file.size_bytes as i64,
                    url: format!("/api/v1/comms/attachments/{}", file.id),
                    is_image: horsie_core::is_raster_image_mime(&file.media_type),
                });
            }
            _ => {}
        }
    }
    out
}

fn extract_inline_attachment_from_message(
    msg: &Message,
    attachment_id: &str,
) -> Option<InlineCommsAttachment> {
    for block in &msg.content {
        match block {
            ContentBlock::Image(img) if img.id == attachment_id => {
                if !img.data_base64.trim().is_empty() {
                    return Some(InlineCommsAttachment {
                        id: img.id.clone(),
                        filename: img.filename.clone().unwrap_or_else(|| "image".to_string()),
                        mime_type: img.media_type.clone(),
                        data_base64: img.data_base64.clone(),
                    });
                }
            }
            ContentBlock::File(file) if file.id == attachment_id => {
                if let Some(b64) = file
                    .data_base64
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    return Some(InlineCommsAttachment {
                        id: file.id.clone(),
                        filename: file.filename.clone(),
                        mime_type: file.media_type.clone(),
                        data_base64: b64.to_string(),
                    });
                }
            }
            _ => {}
        }
    }
    None
}

/// Builds a [`CommsFeedItemRecord`] from an [`InterSpaceMessageRecord`] using space/bot metadata.
pub fn inter_space_record_to_feed_item(
    record: &InterSpaceMessageRecord,
    spaces: &HashMap<String, SpaceBotInfo>,
) -> CommsFeedItemRecord {
    let from = spaces.get(&record.from_space_id);
    let to = spaces.get(&record.to_space_id);

    let from_space_name = from
        .map(|s| s.space_name.clone())
        .unwrap_or_else(|| {
            if record.from_space_id == ROOT_SPACE_ID {
                ROOT_SPACE_NAME.to_string()
            } else {
                record.from_space_id.clone()
            }
        });
    let from_icon = from.and_then(|s| s.bot_icon.clone()).or_else(|| {
        (record.from_space_id == ROOT_SPACE_ID).then(|| "🤖".to_string())
    });

    let to_space_name = to
        .map(|s| s.space_name.clone())
        .unwrap_or_else(|| {
            if record.to_space_id == ROOT_SPACE_ID {
                ROOT_SPACE_NAME.to_string()
            } else {
                record.to_space_id.clone()
            }
        });
    let to_session_id = to.and_then(|s| s.bot_session_id.clone());

    let subject = (!record.subject.trim().is_empty()).then(|| record.subject.clone());

    CommsFeedItemRecord {
        id: record.id.clone(),
        source_kind: "inter_space".to_string(),
        created_at: record.created_at.clone(),
        sender_type: "bot".to_string(),
        sender_name: from_space_name.clone(),
        sender_icon: from_icon,
        sender_space_id: Some(record.from_space_id.clone()),
        sender_space_name: Some(from_space_name),
        recipient_alias: format!("@{to_space_name}"),
        recipient_space_id: Some(record.to_space_id.clone()),
        recipient_space_name: Some(to_space_name),
        recipient_session_id: to_session_id,
        recipient_session_title: None,
        subject,
        body: record.body.clone(),
        kind: Some(record.kind.as_str().to_string()),
        thread_id: Some(record.thread_id.clone()),
        hop_count: Some(record.hop_count),
        attachments: Vec::new(),
        routed_by: None,
    }
}

fn normalized_bot_info(space_id: &str, space_name: &str, bot: Option<&BotMeta>) -> SpaceBotInfo {
    let bot_name = bot
        .map(|b| b.name.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if space_id == ROOT_SPACE_ID {
                ROOT_SPACE_NAME.to_string()
            } else {
                space_name.to_string()
            }
        });
    let bot_icon = bot
        .map(|b| b.icon.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| (space_id == ROOT_SPACE_ID).then(|| "🤖".to_string()));
    SpaceBotInfo {
        space_name: space_name.to_string(),
        bot_name,
        bot_icon,
        bot_session_id: bot.map(|b| b.session_id.clone()),
    }
}

fn load_space_bot_info_in_tx(
    tx: &rusqlite::Transaction<'_>,
    space_id: &str,
) -> Option<SpaceBotInfo> {
    let space_name: String = tx
        .query_row(
            "SELECT name FROM spaces WHERE id = ?1",
            params![space_id],
            |row| row.get(0),
        )
        .ok()?;
    let bot_row: Option<(String, String, String)> = tx
        .query_row(
            "SELECT name, icon, session_id FROM bots WHERE space_id = ?1 ORDER BY created_at ASC LIMIT 1",
            params![space_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok();
    let bot_name = bot_row
        .as_ref()
        .map(|(n, _, _)| n.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if space_id == ROOT_SPACE_ID {
                ROOT_SPACE_NAME.to_string()
            } else {
                space_name.clone()
            }
        });
    let bot_icon = bot_row
        .as_ref()
        .map(|(_, icon, _)| icon.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| (space_id == ROOT_SPACE_ID).then(|| "🤖".to_string()));
    let bot_session_id = bot_row.map(|(_, _, sid)| sid);
    Some(SpaceBotInfo {
        space_name,
        bot_name,
        bot_icon,
        bot_session_id,
    })
}

pub(crate) fn insert_comms_feed_item_in_tx(
    tx: &rusqlite::Transaction<'_>,
    item: &CommsFeedItemRecord,
) -> Result<()> {
    insert_comms_feed_item_with_recipient_spaces_in_tx(tx, item, None)
}

pub(crate) fn insert_comms_feed_item_with_recipient_spaces_in_tx(
    tx: &rusqlite::Transaction<'_>,
    item: &CommsFeedItemRecord,
    recipient_space_ids: Option<&[String]>,
) -> Result<()> {
    let attachments_json = serde_json::to_string(&item.attachments).unwrap_or_else(|_| "[]".into());
    let recipient_space_ids_json = recipient_space_ids
        .filter(|ids| !ids.is_empty())
        .and_then(|ids| serde_json::to_string(ids).ok());
    tx.execute(
        "INSERT OR IGNORE INTO comms_feed_items (
            id, source_kind, created_at, sender_type, sender_name, sender_icon,
            sender_space_id, sender_space_name, recipient_alias, recipient_space_id,
            recipient_space_ids, recipient_space_name, recipient_session_id,
            recipient_session_title, subject, body, kind, thread_id, hop_count,
            attachments_json, routed_by
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6,
            ?7, ?8, ?9, ?10,
            ?11, ?12, ?13,
            ?14, ?15, ?16, ?17, ?18, ?19,
            ?20, ?21
        )",
        params![
            item.id,
            item.source_kind,
            item.created_at,
            item.sender_type,
            item.sender_name,
            item.sender_icon,
            item.sender_space_id,
            item.sender_space_name,
            item.recipient_alias,
            item.recipient_space_id,
            recipient_space_ids_json,
            item.recipient_space_name,
            item.recipient_session_id,
            item.recipient_session_title,
            item.subject,
            item.body,
            item.kind,
            item.thread_id,
            item.hop_count,
            attachments_json,
            item.routed_by,
        ],
    )
    .map_err(|e| AgentError::Storage(format!("failed to insert comms_feed_item: {e}")))?;
    Ok(())
}

fn row_to_comms_feed_item(row: &Row<'_>) -> rusqlite::Result<CommsFeedItemRecord> {
    let attachments_json: String = row.get(18)?;
    let attachments: Vec<CommsAttachmentRecord> =
        serde_json::from_str(&attachments_json).unwrap_or_default();
    Ok(CommsFeedItemRecord {
        id: row.get(0)?,
        source_kind: row.get(1)?,
        created_at: row.get(2)?,
        sender_type: row.get(3)?,
        sender_name: row.get(4)?,
        sender_icon: row.get(5)?,
        sender_space_id: row.get(6)?,
        sender_space_name: row.get(7)?,
        recipient_alias: row.get(8)?,
        recipient_space_id: row.get(9)?,
        recipient_space_name: row.get(10)?,
        recipient_session_id: row.get(11)?,
        recipient_session_title: row.get(12)?,
        subject: row.get(13)?,
        body: row.get(14)?,
        kind: row.get(15)?,
        thread_id: row.get(16)?,
        hop_count: row.get(17)?,
        attachments,
        routed_by: row.get(19)?,
    })
}

impl SessionStore {
    /// Builds a `space_id -> SpaceBotInfo` lookup map for all spaces.
    pub fn comms_space_bot_map(&self) -> HashMap<String, SpaceBotInfo> {
        self.list_spaces()
            .unwrap_or_default()
            .into_iter()
            .map(|s| {
                let bot = self.get_space_bot(&s.id).ok().flatten();
                let info = normalized_bot_info(&s.id, &s.name, bot.as_ref());
                (s.id, info)
            })
            .collect()
    }

    /// Persists a single [`CommsFeedItemRecord`] into the append-only `comms_feed_items` table
    /// (`INSERT OR IGNORE`) inside an `IMMEDIATE` SQLite write transaction.
    pub fn insert_comms_feed_item(&self, item: &CommsFeedItemRecord) -> Result<()> {
        self.insert_comms_feed_item_with_recipient_spaces(item, None)
    }

    /// Persists a single [`CommsFeedItemRecord`] with an optional list of target space IDs
    /// (serialized to `recipient_space_ids`) so grouped multi-agent sends match space filters.
    pub fn insert_comms_feed_item_with_recipient_spaces(
        &self,
        item: &CommsFeedItemRecord,
        recipient_space_ids: Option<&[String]>,
    ) -> Result<()> {
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("failed to start write tx: {e}")))?;
        insert_comms_feed_item_with_recipient_spaces_in_tx(&tx, item, recipient_space_ids)?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("failed to commit comms_feed_item: {e}")))?;
        Ok(())
    }

    /// Collects backfill feed items from all existing `inter_space_messages` and uncompacted
    /// session JSONL histories using the allowlist-first origin rule.
    fn collect_backfill_comms_feed_items(&self) -> Result<Vec<CommsFeedItemRecord>> {
        let space_map = self.comms_space_bot_map();
        let mut items: Vec<CommsFeedItemRecord> = Vec::new();

        // 1. All inter-space messages (unbounded)
        let all_inter_space: Vec<InterSpaceMessageRecord> = {
            let conn = self.lock_db();
            let mut stmt = conn
                .prepare(
                    "SELECT id, thread_id, from_space_id, from_bot_id, to_space_id, to_bot_id,
                            kind, subject, body, hop_count, created_at
                     FROM inter_space_messages
                     ORDER BY created_at ASC, rowid ASC",
                )
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "failed to prepare inter_space backfill query: {e}"
                    ))
                })?;
            let rows = stmt
                .query_map([], row_to_record)
                .map_err(|e| {
                    AgentError::Storage(format!("failed to query inter_space backfill rows: {e}"))
                })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| {
                    AgentError::Storage(format!("failed to read inter_space backfill row: {e}"))
                })?);
            }
            out
        };
        for rec in &all_inter_space {
            items.push(inter_space_record_to_feed_item(rec, &space_map));
        }

        // 2 & 3. Maintainer bot sessions
        let mut seen_bot_sessions = BTreeSet::new();
        for (sid, info) in &space_map {
            let Some(bot_session_id) = info.bot_session_id.as_deref() else {
                continue;
            };
            if !self
                .resolve_session_identity(bot_session_id)
                .ok()
                .flatten()
                .is_some_and(|id| id.is_maintainer())
            {
                continue;
            }
            if !seen_bot_sessions.insert(bot_session_id.to_string()) {
                continue;
            }
            let messages = self.load_messages(bot_session_id).unwrap_or_default();
            let mut last_user_was_human = false;
            for msg in &messages {
                match msg.role {
                    Role::User => {
                        if let Some(compacted_count) = parse_compacted_history_message(msg) {
                            last_user_was_human = false;
                            items.push(CommsFeedItemRecord {
                                id: msg.id.clone(),
                                source_kind: "compaction".to_string(),
                                created_at: msg.created_at.to_rfc3339(),
                                sender_type: "system".to_string(),
                                sender_name: "System".to_string(),
                                sender_icon: None,
                                sender_space_id: None,
                                sender_space_name: None,
                                recipient_alias: format!("@{}", info.space_name),
                                recipient_space_id: Some(sid.clone()),
                                recipient_space_name: Some(info.space_name.clone()),
                                recipient_session_id: Some(bot_session_id.to_string()),
                                recipient_session_title: None,
                                subject: None,
                                body: format_compaction_body(compacted_count),
                                kind: None,
                                thread_id: None,
                                hop_count: None,
                                attachments: Vec::new(),
                                routed_by: None,
                            });
                            continue;
                        }
                        if !is_human_user_message(msg, true) {
                            last_user_was_human = false;
                            continue;
                        }
                        let body = extract_visible_text(msg);
                        let attachments = extract_comms_attachments(msg);
                        if body.is_empty() && attachments.is_empty() {
                            last_user_was_human = false;
                            continue;
                        }
                        last_user_was_human = true;
                        items.push(CommsFeedItemRecord {
                            id: msg.id.clone(),
                            source_kind: "user_to_maintainer".to_string(),
                            created_at: msg.created_at.to_rfc3339(),
                            sender_type: "user".to_string(),
                            sender_name: "You".to_string(),
                            sender_icon: None,
                            sender_space_id: None,
                            sender_space_name: None,
                            recipient_alias: format!("@{}", info.space_name),
                            recipient_space_id: Some(sid.clone()),
                            recipient_space_name: Some(info.space_name.clone()),
                            recipient_session_id: Some(bot_session_id.to_string()),
                            recipient_session_title: None,
                            subject: None,
                            body,
                            kind: None,
                            thread_id: None,
                            hop_count: None,
                            attachments,
                            routed_by: None,
                        });
                    }
                    Role::Assistant => {
                        if !last_user_was_human {
                            continue;
                        }
                        let body = extract_visible_text(msg);
                        let attachments = extract_comms_attachments(msg);
                        if is_silent_assistant_reply(&body) && attachments.is_empty() {
                            continue;
                        }
                        items.push(CommsFeedItemRecord {
                            id: msg.id.clone(),
                            source_kind: "maintainer_to_user".to_string(),
                            created_at: msg.created_at.to_rfc3339(),
                            sender_type: "bot".to_string(),
                            sender_name: info.space_name.clone(),
                            sender_icon: info.bot_icon.clone(),
                            sender_space_id: Some(sid.clone()),
                            sender_space_name: Some(info.space_name.clone()),
                            recipient_alias: "@You".to_string(),
                            recipient_space_id: None,
                            recipient_space_name: None,
                            recipient_session_id: Some(bot_session_id.to_string()),
                            recipient_session_title: None,
                            subject: None,
                            body,
                            kind: None,
                            thread_id: None,
                            hop_count: None,
                            attachments,
                            routed_by: None,
                        });
                    }
                    _ => {}
                }
            }
        }

        // 4. Normal space coding sessions (non-bot, non-archived, non-subagent)
        let sessions = self.list_sessions().unwrap_or_default();
        for sess in &sessions {
            if seen_bot_sessions.contains(&sess.id)
                || self
                    .resolve_session_identity(&sess.id)
                    .ok()
                    .flatten()
                    .is_some_and(|id| id.is_any_bot())
            {
                continue;
            }
            let space_name = space_map
                .get(&sess.space_id)
                .map(|s| s.space_name.clone())
                .unwrap_or_else(|| sess.space_id.clone());
            let messages = self.load_messages(&sess.id).unwrap_or_default();
            for msg in &messages {
                if msg.role != Role::User {
                    continue;
                }
                if let Some(compacted_count) = parse_compacted_history_message(msg) {
                    items.push(CommsFeedItemRecord {
                        id: msg.id.clone(),
                        source_kind: "compaction".to_string(),
                        created_at: msg.created_at.to_rfc3339(),
                        sender_type: "system".to_string(),
                        sender_name: "System".to_string(),
                        sender_icon: None,
                        sender_space_id: None,
                        sender_space_name: None,
                        recipient_alias: format!("@{space_name} · {}", sess.title),
                        recipient_space_id: Some(sess.space_id.clone()),
                        recipient_space_name: Some(space_name.clone()),
                        recipient_session_id: Some(sess.id.clone()),
                        recipient_session_title: Some(sess.title.clone()),
                        subject: None,
                        body: format_compaction_body(compacted_count),
                        kind: None,
                        thread_id: None,
                        hop_count: None,
                        attachments: Vec::new(),
                        routed_by: None,
                    });
                    continue;
                }
                if !is_human_user_message(msg, false) {
                    continue;
                }
                let body = extract_visible_text(msg);
                let attachments = extract_comms_attachments(msg);
                if body.is_empty() && attachments.is_empty() {
                    continue;
                }
                items.push(CommsFeedItemRecord {
                    id: msg.id.clone(),
                    source_kind: "user_to_session".to_string(),
                    created_at: msg.created_at.to_rfc3339(),
                    sender_type: "user".to_string(),
                    sender_name: "You".to_string(),
                    sender_icon: None,
                    sender_space_id: None,
                    sender_space_name: None,
                    recipient_alias: format!("@{space_name} · {}", sess.title),
                    recipient_space_id: Some(sess.space_id.clone()),
                    recipient_space_name: Some(space_name.clone()),
                    recipient_session_id: Some(sess.id.clone()),
                    recipient_session_title: Some(sess.title.clone()),
                    subject: None,
                    body,
                    kind: None,
                    thread_id: None,
                    hop_count: None,
                    attachments,
                    routed_by: None,
                });
            }
        }

        Ok(items)
    }

    /// Idempotently backfills `comms_feed_items` from `inter_space_messages` and current
    /// session JSONL histories using `INSERT OR IGNORE`.
    pub fn backfill_comms_feed_from_history(&self) -> Result<usize> {
        let items = self.collect_backfill_comms_feed_items()?;
        let count = items.len();
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("failed to start backfill write tx: {e}")))?;
        for item in &items {
            insert_comms_feed_item_in_tx(&tx, item)?;
        }
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("failed to commit comms backfill: {e}")))?;
        Ok(count)
    }

    /// One-time startup migration that backfills `comms_feed_items` from existing
    /// `inter_space_messages` and JSONL histories and records the migration marker atomically.
    pub(crate) fn migrate_comms_feed_items_v1(&self) -> Result<()> {
        if self.migration_applied(COMMS_FEED_ITEMS_BACKFILL_MIGRATION) {
            return Ok(());
        }
        let items = self.collect_backfill_comms_feed_items()?;
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn).map_err(|e| {
            AgentError::Storage(format!("migration {COMMS_FEED_ITEMS_BACKFILL_MIGRATION}: {e}"))
        })?;
        for item in &items {
            insert_comms_feed_item_in_tx(&tx, item)?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO migrations (name, applied_at) VALUES (?1, ?2)",
            params![COMMS_FEED_ITEMS_BACKFILL_MIGRATION, Utc::now().to_rfc3339()],
        )
        .map_err(|e| {
            AgentError::Storage(format!("migration {COMMS_FEED_ITEMS_BACKFILL_MIGRATION}: {e}"))
        })?;
        tx.commit().map_err(|e| {
            AgentError::Storage(format!("migration {COMMS_FEED_ITEMS_BACKFILL_MIGRATION}: {e}"))
        })?;
        Ok(())
    }

    /// Idempotent startup migration that ensures the optional `routed_by` column exists on
    /// `comms_feed_items` for databases created before Comms auto-routing.
    pub(crate) fn migrate_comms_feed_items_routed_by_v1(&self) -> Result<()> {
        const MIGRATION: &str = "comms_feed_items_routed_by_v1";
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("migration {MIGRATION}: {e}")))?;
        let has_col: bool = {
            let mut stmt = tx
                .prepare("PRAGMA table_info(comms_feed_items)")
                .map_err(|e| AgentError::Storage(format!("migration {MIGRATION}: {e}")))?;
            let names = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .map_err(|e| AgentError::Storage(format!("migration {MIGRATION}: {e}")))?;
            let mut found = false;
            for name in names {
                if name
                    .map_err(|e| AgentError::Storage(format!("migration {MIGRATION}: {e}")))?
                    == "routed_by"
                {
                    found = true;
                    break;
                }
            }
            found
        };
        if !has_col {
            tx.execute("ALTER TABLE comms_feed_items ADD COLUMN routed_by TEXT", [])
                .map_err(|e| AgentError::Storage(format!("migration {MIGRATION}: {e}")))?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO migrations (name, applied_at) VALUES (?1, ?2)",
            params![MIGRATION, Utc::now().to_rfc3339()],
        )
        .map_err(|e| AgentError::Storage(format!("migration {MIGRATION}: {e}")))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("migration {MIGRATION}: {e}")))?;
        Ok(())
    }

    /// Returns the unified comms group-chat feed directly from the append-only SQLite
    /// `comms_feed_items` table (`O(limit)`), surviving session compaction forever.
    ///
    /// Always returned newest-first (`created_at DESC, id DESC`).
    pub fn list_comms_feed(
        &self,
        space_id: Option<&str>,
        thread_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<CommsFeedItemRecord>> {
        let space_filter = space_id.map(str::trim).filter(|s| !s.is_empty());
        let thread_filter = thread_id.map(str::trim).filter(|s| !s.is_empty());
        let capped_limit = if limit == 0 {
            DEFAULT_COMMS_LIST_LIMIT
        } else {
            limit.min(MAX_COMMS_LIST_LIMIT)
        } as i64;

        let conn = self.lock_db();
        let mut clauses: Vec<&str> = Vec::new();
        let mut owned_params: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(tid) = thread_filter {
            clauses.push("thread_id = ?");
            owned_params.push(rusqlite::types::Value::Text(tid.to_string()));
        }
        if let Some(sid) = space_filter {
            clauses.push(
                "(sender_space_id = ? OR recipient_space_id = ? OR recipient_alias = '@all' OR (recipient_space_ids IS NOT NULL AND EXISTS (SELECT 1 FROM json_each(recipient_space_ids) WHERE value = ?)))",
            );
            owned_params.push(rusqlite::types::Value::Text(sid.to_string()));
            owned_params.push(rusqlite::types::Value::Text(sid.to_string()));
            owned_params.push(rusqlite::types::Value::Text(sid.to_string()));
        }
        owned_params.push(rusqlite::types::Value::Integer(capped_limit));

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let sql = format!(
            "SELECT id, source_kind, created_at, sender_type, sender_name, sender_icon,
                    sender_space_id, sender_space_name, recipient_alias, recipient_space_id,
                    recipient_space_name, recipient_session_id, recipient_session_title,
                    subject, body, kind, thread_id, hop_count, attachments_json, routed_by
             FROM comms_feed_items
             {where_sql}
             ORDER BY created_at DESC, id DESC
             LIMIT ?"
        );

        let mut stmt = conn.prepare(&sql).map_err(|e| {
            AgentError::Storage(format!("failed to prepare comms_feed_items query: {e}"))
        })?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(owned_params.iter()),
                row_to_comms_feed_item,
            )
            .map_err(|e| {
                AgentError::Storage(format!("failed to query comms_feed_items: {e}"))
            })?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| {
                AgentError::Storage(format!("failed to read comms_feed_item row: {e}"))
            })?);
        }
        Ok(out)
    }

    /// Resolves an inline base64 attachment (`ContentBlock::Image` or `ContentBlock::File`)
    /// referenced by a Comms feed item (`comms_feed_items`) from the owning session's JSONL
    /// transcript or queued `pending_messages`.
    ///
    /// Strictly scoped to attachments that appear on a persisted `comms_feed_items` row so
    /// non-Comms messages (e.g. subagent or internal synthetic turns) are never exposed.
    pub fn find_comms_inline_attachment(
        &self,
        attachment_id: &str,
    ) -> Result<Option<InlineCommsAttachment>> {
        let id = attachment_id.trim();
        if id.is_empty() {
            return Ok(None);
        }

        let needle = format!("\"{id}\"");
        let (session_order, session_msg_ids): (Vec<String>, HashMap<String, BTreeSet<String>>) = {
            let conn = self.lock_db();
            let mut stmt = conn
                .prepare(
                    "SELECT id, recipient_session_id, attachments_json
                     FROM comms_feed_items
                     WHERE recipient_session_id IS NOT NULL
                       AND attachments_json != '[]'
                       AND instr(attachments_json, ?1) > 0
                     ORDER BY created_at DESC, id DESC
                     LIMIT 20",
                )
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "failed to prepare comms inline attachment query: {e}"
                    ))
                })?;
            let rows = stmt
                .query_map(params![needle], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| {
                    AgentError::Storage(format!("failed to query comms inline attachments: {e}"))
                })?;

            let mut order = Vec::new();
            let mut by_session: HashMap<String, BTreeSet<String>> = HashMap::new();
            for row in rows {
                let (msg_id, session_id, attachments_json) = row.map_err(|e| {
                    AgentError::Storage(format!("failed to read comms inline attachment row: {e}"))
                })?;
                if let Ok(attachments) =
                    serde_json::from_str::<Vec<CommsAttachmentRecord>>(&attachments_json)
                {
                    if attachments.iter().any(|att| att.id == id) {
                        let entry = by_session.entry(session_id.clone()).or_insert_with(|| {
                            order.push(session_id);
                            BTreeSet::new()
                        });
                        entry.insert(msg_id);
                    }
                }
            }
            (order, by_session)
        };

        for session_id in session_order {
            let preferred_ids = &session_msg_ids[&session_id];
            if let Some(meta) = self.get_session(&session_id)? {
                if meta.jsonl_path.exists() {
                    let file = File::open(&meta.jsonl_path)?;
                    let reader = BufReader::new(file);
                    let mut fallback: Option<InlineCommsAttachment> = None;
                    for line in reader.lines() {
                        let line = line?;
                        let trimmed = line.trim();
                        if trimmed.is_empty() || !trimmed.contains(id) {
                            continue;
                        }
                        if let Ok(SessionEntry::Message { message }) =
                            serde_json::from_str::<SessionEntry>(trimmed)
                        {
                            if let Some(found) = extract_inline_attachment_from_message(&message, id)
                            {
                                if preferred_ids.contains(&message.id) {
                                    return Ok(Some(found));
                                }
                                if fallback.is_none() {
                                    fallback = Some(found);
                                }
                            }
                        }
                    }
                    if let Some(found) = fallback {
                        return Ok(Some(found));
                    }
                }
            }

            // Cover messages queued while the session is mid-turn (before JSONL flush).
            if let Ok(pending) = self.list_pending_messages(&session_id) {
                let mut fallback: Option<InlineCommsAttachment> = None;
                for message in &pending {
                    if let Some(found) = extract_inline_attachment_from_message(message, id) {
                        if preferred_ids.contains(&message.id) {
                            return Ok(Some(found));
                        }
                        if fallback.is_none() {
                            fallback = Some(found);
                        }
                    }
                }
                if let Some(found) = fallback {
                    return Ok(Some(found));
                }
            }
        }

        Ok(None)
    }

    /// Returns the distinct, sorted space IDs that have sent or received a message in `thread_id`.
    pub fn get_inter_space_thread_participants(&self, thread_id: &str) -> Result<Vec<String>> {
        let tid = thread_id.trim();
        if tid.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock_db();
        let mut stmt = conn
            .prepare(
                "SELECT from_space_id, to_space_id FROM inter_space_messages WHERE thread_id = ?1",
            )
            .map_err(|e| {
                AgentError::Storage(format!("failed to prepare participants query: {e}"))
            })?;
        let rows = stmt
            .query_map(params![tid], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| {
                AgentError::Storage(format!("failed to query thread participants: {e}"))
            })?;

        let mut participants = BTreeSet::new();
        for row in rows {
            let (from_space, to_space) = row.map_err(|e| {
                AgentError::Storage(format!("failed to read participant row: {e}"))
            })?;
            participants.insert(from_space);
            participants.insert(to_space);
        }
        Ok(participants.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("{prefix}-{}", new_id()));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn feed_item_for(msg: &Message, session_id: &str) -> CommsFeedItemRecord {
        CommsFeedItemRecord {
            id: msg.id.clone(),
            source_kind: "user_to_maintainer".into(),
            created_at: msg.created_at.to_rfc3339(),
            sender_type: "user".into(),
            sender_name: "You".into(),
            sender_icon: None,
            sender_space_id: None,
            sender_space_name: None,
            recipient_alias: "@X".into(),
            recipient_space_id: None,
            recipient_space_name: None,
            recipient_session_id: Some(session_id.into()),
            recipient_session_title: None,
            subject: None,
            body: "queued".into(),
            kind: None,
            thread_id: None,
            hop_count: None,
            attachments: extract_comms_attachments(msg),
            routed_by: None,
        }
    }

    // A-8: cancelling a queued message removes its Comms mirror; nothing else is touched.
    #[test]
    fn cancel_pending_message_removes_ghost_feed_item_scoped_to_session() {
        let dir = TempDir::new("ti-comms-cancel");
        let store = SessionStore::open(&dir.0).expect("open store");
        let space = store.create_space("Queue").expect("space");
        let bot = store
            .ensure_space_bot(&space.id, horsie_core::ThinkingLevel::Medium)
            .expect("bot");
        let other = store.create_space("Other").expect("space");
        let other_bot = store
            .ensure_space_bot(&other.id, horsie_core::ThinkingLevel::Medium)
            .expect("bot");

        let queued = Message::new(Role::User, vec![ContentBlock::Text { text: "queued".into() }]);
        store
            .enqueue_pending_message_with_mode(&bot.session_id, &queued, false)
            .expect("enqueue");
        store
            .insert_comms_feed_item(&feed_item_for(&queued, &bot.session_id))
            .expect("mirror");
        // A delivered message's feed item (no pending row) must survive a bogus cancel.
        let delivered = Message::new(Role::User, vec![ContentBlock::Text { text: "done".into() }]);
        store
            .insert_comms_feed_item(&feed_item_for(&delivered, &bot.session_id))
            .expect("mirror delivered");

        // Wrong session: nothing removed.
        assert!(!store
            .cancel_pending_message(&other_bot.session_id, &queued.id)
            .unwrap());
        assert!(!store
            .cancel_pending_message(&bot.session_id, &delivered.id)
            .unwrap());
        let ids = |store: &SessionStore| -> Vec<String> {
            store
                .list_comms_feed(None, None, 50)
                .unwrap()
                .into_iter()
                .map(|i| i.id)
                .collect()
        };
        assert!(ids(&store).contains(&queued.id));
        assert!(ids(&store).contains(&delivered.id));

        assert!(store.cancel_pending_message(&bot.session_id, &queued.id).unwrap());
        assert!(store.list_pending_messages(&bot.session_id).unwrap().is_empty());
        let remaining = ids(&store);
        assert!(!remaining.contains(&queued.id), "ghost feed item must be gone");
        assert!(remaining.contains(&delivered.id));
    }

    // #HorsieDev/235: on a bot session a user Stop drops interactive queued messages (and their
    // Comms mirrors) in queue order, and leaves unattended rows (inbox wake-ups) queued.
    #[test]
    fn discard_pending_messages_for_stop_keeps_bot_wake_ups() {
        let dir = TempDir::new("ti-comms-discard");
        let store = SessionStore::open(&dir.0).expect("open store");
        let space = store.create_space("Queue").expect("space");
        let bot = store
            .ensure_space_bot(&space.id, horsie_core::ThinkingLevel::Medium)
            .expect("bot");
        let text = |t: &str| Message::new(Role::User, vec![ContentBlock::Text { text: t.into() }]);
        let first = text("first");
        let wake = text("wake-up");
        let second = text("second");
        for (msg, unattended) in [(&first, false), (&wake, true), (&second, false)] {
            store
                .enqueue_pending_message_with_mode(&bot.session_id, msg, unattended)
                .expect("enqueue");
            store
                .insert_comms_feed_item(&feed_item_for(msg, &bot.session_id))
                .expect("mirror");
        }

        let dropped = store
            .discard_pending_messages_for_stop(&bot.session_id, true)
            .unwrap();
        let dropped_ids: Vec<_> = dropped.iter().map(|m| m.id.clone()).collect();
        assert_eq!(dropped_ids, vec![first.id.clone(), second.id.clone()]);
        let left = store.list_pending_messages(&bot.session_id).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, wake.id);
        let feed: Vec<String> = store
            .list_comms_feed(None, None, 50)
            .unwrap()
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert!(!feed.contains(&first.id) && !feed.contains(&second.id));
        assert!(feed.contains(&wake.id));
        assert!(
            store
                .discard_pending_messages_for_stop(&bot.session_id, true)
                .unwrap()
                .is_empty()
        );
    }

    // #HorsieDev/235: on a regular session a user Stop drops unattended rows too (e.g. a queued
    // scheduled task), in run order: interactive first, then unattended.
    #[test]
    fn discard_pending_messages_for_stop_drops_unattended_rows_on_regular_sessions() {
        let dir = TempDir::new("ti-comms-discard-all");
        let store = SessionStore::open(&dir.0).expect("open store");
        let space = store.create_space("Queue").expect("space");
        let sess = store
            .create_session_in_space(&space.id, Some("Work".into()), "demo", "demo-1")
            .expect("session");
        let text = |t: &str| Message::new(Role::User, vec![ContentBlock::Text { text: t.into() }]);
        let task = text("[Scheduled task] nightly sync");
        let user = text("user prompt");
        store
            .enqueue_pending_message_with_mode(&sess.id, &task, true)
            .expect("enqueue task");
        store
            .enqueue_pending_message_with_mode(&sess.id, &user, false)
            .expect("enqueue user");

        let dropped: Vec<_> = store
            .discard_pending_messages_for_stop(&sess.id, false)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(dropped, vec![user.id.clone(), task.id.clone()]);
        assert!(store.list_pending_messages(&sess.id).unwrap().is_empty());
    }

    // #HorsieDev/235: messages popped but never run go back in front of the queue, in order.
    #[test]
    fn requeue_pending_messages_front_keeps_order_ahead_of_newer_rows() {
        let dir = TempDir::new("ti-comms-requeue-front");
        let store = SessionStore::open(&dir.0).expect("open store");
        let space = store.create_space("Queue").expect("space");
        let sess = store
            .create_session_in_space(&space.id, Some("Work".into()), "demo", "demo-1")
            .expect("session");
        let text = |t: &str| Message::new(Role::User, vec![ContentBlock::Text { text: t.into() }]);
        let (a, b, newer) = (text("a"), text("b"), text("newer"));
        store.enqueue_pending_message(&sess.id, &newer).unwrap();
        store
            .requeue_pending_messages_front(&sess.id, &[a.clone(), b.clone()], false)
            .unwrap();
        assert_eq!(store.count_pending_messages(&sess.id, true).unwrap(), 3);
        let order: Vec<_> = std::iter::from_fn(|| {
            store
                .pop_next_pending_message(&sess.id)
                .unwrap()
                .map(|m| m.id)
        })
        .collect();
        assert_eq!(order, vec![a.id, b.id, newer.id]);
    }

    // A-5 / A-6: extraction is pure and classifies SVG as non-image for both block kinds.
    #[test]
    fn extract_comms_attachments_is_pure_and_rejects_svg_as_image() {
        let secret = std::env::temp_dir().join(format!("horsie-secret-{}", new_id()));
        std::fs::write(&secret, vec![0u8; 4321]).unwrap();
        let msg = Message::new(
            Role::User,
            vec![
                ContentBlock::Image(horsie_core::ImageAttachment {
                    id: "svg-img".into(),
                    media_type: "image/svg+xml".into(),
                    data_base64: "PHN2Zy8+".into(),
                    filename: Some("a.svg".into()),
                    source_path: Some(secret.clone()),
                }),
                ContentBlock::File(horsie_core::FileAttachment {
                    id: "svg-file".into(),
                    filename: "b.svg".into(),
                    media_type: "image/svg+xml".into(),
                    size_bytes: 6,
                    source_path: None,
                    text_content: Some("<svg/>".into()),
                    data_base64: None,
                }),
                ContentBlock::Image(horsie_core::ImageAttachment {
                    id: "png".into(),
                    media_type: "image/png".into(),
                    data_base64: "aGk=".into(),
                    filename: None,
                    source_path: None,
                }),
            ],
        );
        let atts = extract_comms_attachments(&msg);
        let _ = std::fs::remove_file(&secret);
        assert_eq!(atts.len(), 3);
        assert!(!atts[0].is_image);
        assert!(!atts[1].is_image);
        assert!(atts[2].is_image);
        assert_eq!(atts[0].size_bytes, 6, "size from inline payload, never from stat");
    }

    #[test]
    fn inter_space_messages_crud_filtering_hops_and_participants() {
        let dir = TempDir::new("ti-comms-store");
        let store = SessionStore::open(&dir.0).expect("open store");

        let m1 = store
            .insert_inter_space_message(NewInterSpaceMessage {
                id: None,
                thread_id: None,
                from_space_id: "space-a".into(),
                from_bot_id: Some("bot-a".into()),
                to_space_id: "space-b".into(),
                to_bot_id: Some("bot-b".into()),
                kind: InterSpaceMessageKind::Request,
                subject: "Need API contract".into(),
                body: "Can you confirm the field names?".into(),
                hop_count: 1,
            })
            .expect("insert m1");
        assert_eq!(m1.thread_id, m1.id);

        let m2 = store
            .insert_inter_space_message(NewInterSpaceMessage {
                id: None,
                thread_id: Some(m1.thread_id.clone()),
                from_space_id: "space-b".into(),
                from_bot_id: Some("bot-b".into()),
                to_space_id: "space-a".into(),
                to_bot_id: Some("bot-a".into()),
                kind: InterSpaceMessageKind::Reply,
                subject: "Re: Need API contract".into(),
                body: "All camelCase.".into(),
                hop_count: 2,
            })
            .expect("insert m2");

        let m3 = store
            .insert_inter_space_message(NewInterSpaceMessage {
                id: None,
                thread_id: None,
                from_space_id: "space-c".into(),
                from_bot_id: Some("bot-c".into()),
                to_space_id: "space-d".into(),
                to_bot_id: Some("bot-d".into()),
                kind: InterSpaceMessageKind::Info,
                subject: "Unrelated".into(),
                body: "Separate thread".into(),
                hop_count: 1,
            })
            .expect("insert m3");

        // Feed order is newest-first (DESC)
        let feed = store
            .list_inter_space_messages(None, None, 10)
            .expect("list feed");
        assert_eq!(feed.len(), 3);
        assert_eq!(feed[0].id, m3.id);
        assert_eq!(feed[1].id, m2.id);
        assert_eq!(feed[2].id, m1.id);

        // Space filter matches either sender or recipient
        let a_feed = store
            .list_inter_space_messages(Some("space-a"), None, 10)
            .expect("list space-a");
        assert_eq!(a_feed.len(), 2);
        assert_eq!(a_feed[0].id, m2.id);
        assert_eq!(a_feed[1].id, m1.id);

        // Thread filter returns chronological order (ASC)
        let thread = store
            .list_inter_space_messages(None, Some(&m1.thread_id), 10)
            .expect("list thread");
        assert_eq!(thread.len(), 2);
        assert_eq!(thread[0].id, m1.id);
        assert_eq!(thread[1].id, m2.id);

        // Limit is respected
        let limited = store
            .list_inter_space_messages(None, None, 1)
            .expect("list limited");
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].id, m3.id);

        // Participants and recent hops
        let participants = store
            .get_inter_space_thread_participants(&m1.thread_id)
            .expect("participants");
        assert_eq!(
            participants,
            vec!["space-a".to_string(), "space-b".to_string()]
        );
        assert_eq!(
            store
                .count_recent_thread_hops(&m1.thread_id, INTER_SPACE_HOP_WINDOW_SECS)
                .expect("hops"),
            2
        );
    }

    #[test]
    fn checked_insert_blocks_non_participants_and_enforces_pair_cap() {
        let dir = TempDir::new("ti-comms-checked");
        let store = SessionStore::open(&dir.0).expect("open store");
        let opts = CheckedInsertOptions {
            enforce_participants: true,
            enforce_hop_limits: true,
        };

        let first = store
            .insert_inter_space_message_checked(
                NewInterSpaceMessage {
                    id: None,
                    thread_id: None,
                    from_space_id: "space-a".into(),
                    from_bot_id: Some("bot-a".into()),
                    to_space_id: "space-b".into(),
                    to_bot_id: Some("bot-b".into()),
                    kind: InterSpaceMessageKind::Request,
                    subject: "Private".into(),
                    body: "Secret thread".into(),
                    hop_count: 1,
                },
                opts,
            )
            .expect("insert first");

        // Space C cannot inject itself into A<->B's thread.
        let err = store
            .insert_inter_space_message_checked(
                NewInterSpaceMessage {
                    id: None,
                    thread_id: Some(first.thread_id.clone()),
                    from_space_id: "space-c".into(),
                    from_bot_id: Some("bot-c".into()),
                    to_space_id: "space-a".into(),
                    to_bot_id: Some("bot-a".into()),
                    kind: InterSpaceMessageKind::Reply,
                    subject: "Spoof".into(),
                    body: "Let me in".into(),
                    hop_count: 1,
                },
                opts,
            )
            .expect_err("must reject non-participant");
        assert!(matches!(
            err,
            InsertInterSpaceMessageError::NotParticipant { .. }
        ));

        // Fill remaining pair quota with fresh threads (omitting thread_id).
        for i in 2..=MAX_INTER_SPACE_PAIR_HOPS {
            let (from, to) = if i % 2 == 0 {
                ("space-b", "space-a")
            } else {
                ("space-a", "space-b")
            };
            store
                .insert_inter_space_message_checked(
                    NewInterSpaceMessage {
                        id: None,
                        thread_id: None,
                        from_space_id: from.into(),
                        from_bot_id: None,
                        to_space_id: to.into(),
                        to_bot_id: None,
                        kind: InterSpaceMessageKind::Info,
                        subject: format!("Ping {i}"),
                        body: "fresh thread".into(),
                        hop_count: 1,
                    },
                    opts,
                )
                .expect("pair message within cap");
        }

        // Next fresh thread between A and B must hit PairHopLimitExceeded.
        let pair_err = store
            .insert_inter_space_message_checked(
                NewInterSpaceMessage {
                    id: None,
                    thread_id: None,
                    from_space_id: "space-a".into(),
                    from_bot_id: None,
                    to_space_id: "space-b".into(),
                    to_bot_id: None,
                    kind: InterSpaceMessageKind::Info,
                    subject: "Too many".into(),
                    body: "over pair cap".into(),
                    hop_count: 1,
                },
                opts,
            )
            .expect_err("must hit pair cap");
        assert!(matches!(
            pair_err,
            InsertInterSpaceMessageError::PairHopLimitExceeded { .. }
        ));
    }

    #[test]
    fn synthetic_filter_and_silent_reply_predicates() {
        assert!(is_synthetic_bot_user_message(
            "[Bot Inbox Digest: 2 new notifications]\n1. Build passed"
        ));
        assert!(is_synthetic_bot_user_message(
            "[Bot Inbox Urgent Wake-Up: 1 notification]\n1. Failure"
        ));
        assert!(is_synthetic_bot_user_message(
            "[Bot Inbox Alert: Disk low]\nOnly 1 GB left"
        ));
        assert!(is_synthetic_bot_user_message(
            "[Scheduled wake-up: Daily check (abc-123)]\nRun diagnostics"
        ));
        assert!(is_synthetic_bot_user_message("[System] server restarted"));
        assert!(is_synthetic_bot_user_message("[system:notice] hello"));

        // Real user messages must NOT be filtered
        assert!(!is_synthetic_bot_user_message("Hello Ti, what's the status?"));
        assert!(!is_synthetic_bot_user_message("[Bot Inbox] what does this do?"));
        assert!(!is_synthetic_bot_user_message("[RFC] Let's redesign comms"));

        // Multi-byte UTF-8 / CJK / emoji strings crossing byte index 8 must never panic
        assert!(!is_synthetic_bot_user_message("你好你好世界"));
        assert!(!is_synthetic_bot_user_message("aéééé"));
        assert!(!is_synthetic_bot_user_message("🚀🎉🔥 status update"));

        assert!(is_silent_assistant_reply(""));
        assert!(is_silent_assistant_reply("   \n\t "));
        assert!(is_silent_assistant_reply("No response requested."));
        assert!(is_silent_assistant_reply("no response requested"));
        assert!(!is_silent_assistant_reply("All checks are green."));
    }

    #[test]
    fn list_comms_feed_merges_all_four_sources_and_filters_noise() {
        use horsie_core::{ThinkingLevel, ToolCall};

        let dir = TempDir::new("ti-comms-feed-merge");
        let store = SessionStore::open(&dir.0).expect("open store");

        let _ti_bot = store
            .ensure_builtin_ti_bot(ThinkingLevel::Medium)
            .expect("ensure Horsie root bot");
        let infra = store.create_space("Infra").expect("create infra space");
        let infra_bot = store
            .ensure_space_bot(&infra.id, ThinkingLevel::Medium)
            .expect("ensure infra bot");
        let mkt = store.create_space("Marketing").expect("create mkt space");
        let _mkt_bot = store
            .ensure_space_bot(&mkt.id, ThinkingLevel::Medium)
            .expect("ensure mkt bot");

        // 1. Inter-space message (Infra -> Ti)
        let inter = store
            .insert_inter_space_message(NewInterSpaceMessage {
                id: None,
                thread_id: Some("thread-1".into()),
                from_space_id: infra.id.clone(),
                from_bot_id: Some(infra_bot.id.clone()),
                to_space_id: ROOT_SPACE_ID.to_string(),
                to_bot_id: Some(_ti_bot.id.clone()),
                kind: InterSpaceMessageKind::Escalation,
                subject: "Deploy blocked".into(),
                body: "Staging cert expired".into(),
                hop_count: 1,
            })
            .expect("insert inter-space");

        // 2. Maintainer bot session: 1 real user message -> tool-only -> silent -> real reply,
        //    followed by synthetic inbox/system wake-ups -> synthetic reply (must be excluded).
        let real_user_to_infra = Message::user_text("Please check staging cert");
        let tool_only_reply = Message::new(
            Role::Assistant,
            vec![ContentBlock::ToolCall(ToolCall {
                id: "tc-1".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"cmd": "ls"}),
                provider_meta: Default::default(),
            })],
        );
        let silent_reply = Message::new(
            Role::Assistant,
            vec![ContentBlock::Text {
                text: "No response requested.".into(),
            }],
        );
        let real_bot_reply = Message::new(
            Role::Assistant,
            vec![ContentBlock::Text {
                text: "Cert renewed and staging is healthy.".into(),
            }],
        );
        let synthetic_inbox =
            Message::user_text("[Bot Inbox Urgent Wake-Up: 1 notification]\n1. Alert");
        let synthetic_inbox_reply = Message::new(
            Role::Assistant,
            vec![ContentBlock::Text {
                text: "All clear after Horsie restart.".into(),
            }],
        );
        let synthetic_sys = Message::user_text("[System] automated ping");
        let synthetic_sys_reply = Message::new(
            Role::Assistant,
            vec![ContentBlock::Text {
                text: "System ping acknowledged.".into(),
            }],
        );
        store
            .append_message(&infra_bot.session_id, &real_user_to_infra)
            .expect("append user_to_maintainer");
        store
            .append_message(&infra_bot.session_id, &tool_only_reply)
            .expect("append tool_only_reply");
        store
            .append_message(&infra_bot.session_id, &silent_reply)
            .expect("append silent_reply");
        store
            .append_message(&infra_bot.session_id, &real_bot_reply)
            .expect("append real_bot_reply");
        store
            .append_message(&infra_bot.session_id, &synthetic_inbox)
            .expect("append synthetic_inbox");
        store
            .append_message(&infra_bot.session_id, &synthetic_inbox_reply)
            .expect("append synthetic_inbox_reply");
        store
            .append_message(&infra_bot.session_id, &synthetic_sys)
            .expect("append synthetic_sys");
        store
            .append_message(&infra_bot.session_id, &synthetic_sys_reply)
            .expect("append synthetic_sys_reply");

        // 4. Normal coding session in Marketing: human, bot_delegated, and legacy untagged messages.
        let coding_sess = store
            .create_session_in_space(&mkt.id, Some("Landing page".into()), "demo", "demo-1")
            .expect("create coding session");
        let coding_user_msg = Message::user_text("Update hero copy");
        let coding_bot_delegated_msg = Message::user_text("Implement footer tweak");
        let coding_legacy_msg = Message::user_text("Legacy untagged prompt");
        store
            .append_message_with_origin(
                &coding_sess.id,
                &coding_user_msg,
                Some(MESSAGE_ORIGIN_HUMAN),
            )
            .expect("append human user_to_session");
        store
            .append_message_with_origin(
                &coding_sess.id,
                &coding_bot_delegated_msg,
                Some(horsie_core::MESSAGE_ORIGIN_BOT_DELEGATED),
            )
            .expect("append bot_delegated user_to_session");
        store
            .append_message(&coding_sess.id, &coding_legacy_msg)
            .expect("append legacy untagged user_to_session");

        // Backfill JSONL histories into comms_feed_items and query the SQLite feed.
        store
            .backfill_comms_feed_from_history()
            .expect("backfill comms feed");

        // Full merged feed: exactly 4 items (no synthetic inbox/replies, no bot_delegated, no legacy untagged)
        let feed = store.list_comms_feed(None, None, 100).expect("list feed");
        assert_eq!(feed.len(), 4, "got feed: {feed:#?}");

        let kinds: Vec<&str> = feed.iter().map(|i| i.source_kind.as_str()).collect();
        assert!(kinds.contains(&"inter_space"));
        assert!(kinds.contains(&"user_to_maintainer"));
        assert!(kinds.contains(&"maintainer_to_user"));
        assert!(kinds.contains(&"user_to_session"));

        let inter_item = feed.iter().find(|i| i.id == inter.id).unwrap();
        assert_eq!(inter_item.recipient_alias, "@Horsie");
        assert_eq!(inter_item.sender_name, "Infra");
        assert_eq!(inter_item.sender_space_name.as_deref(), Some("Infra"));

        let u2m = feed.iter().find(|i| i.id == real_user_to_infra.id).unwrap();
        assert_eq!(u2m.sender_type, "user");
        assert_eq!(u2m.sender_name, "You");
        assert_eq!(u2m.recipient_alias, "@Infra");

        let m2u = feed.iter().find(|i| i.id == real_bot_reply.id).unwrap();
        assert_eq!(m2u.sender_type, "bot");
        assert_eq!(m2u.sender_name, "Infra");
        assert_eq!(m2u.recipient_alias, "@You");

        let u2s = feed.iter().find(|i| i.id == coding_user_msg.id).unwrap();
        assert_eq!(u2s.recipient_alias, "@Marketing · Landing page");
        assert_eq!(u2s.recipient_session_id.as_deref(), Some(coding_sess.id.as_str()));

        // Explicitly confirm excluded messages are absent
        assert!(feed.iter().all(|i| i.id != synthetic_inbox_reply.id));
        assert!(feed.iter().all(|i| i.id != synthetic_sys_reply.id));
        assert!(feed.iter().all(|i| i.id != coding_bot_delegated_msg.id));
        assert!(feed.iter().all(|i| i.id != coding_legacy_msg.id));

        // Verify space_id filter
        let mkt_feed = store
            .list_comms_feed(Some(&mkt.id), None, 100)
            .expect("list mkt feed");
        assert_eq!(mkt_feed.len(), 1);
        assert_eq!(mkt_feed[0].id, coding_user_msg.id);

        // Verify thread_id filter
        let thread_feed = store
            .list_comms_feed(None, Some("thread-1"), 100)
            .expect("list thread feed");
        assert_eq!(thread_feed.len(), 1);
        assert_eq!(thread_feed[0].id, inter.id);
    }

    #[test]
    fn origin_allowlist_never_treats_non_human_as_you() {
        use horsie_core::{
            MESSAGE_ORIGIN_BOT_DELEGATED, MESSAGE_ORIGIN_COMPACTION, MESSAGE_ORIGIN_SYSTEM_INBOX,
        };

        let make = |text: &str, origin: Option<&str>| {
            let mut m = Message::user_text(text);
            m.origin = origin.map(str::to_string);
            m
        };

        // Strict allowlist when origin is present
        assert!(is_human_user_message(&make("hello", Some(MESSAGE_ORIGIN_HUMAN)), false));
        assert!(is_human_user_message(&make("hello", Some(MESSAGE_ORIGIN_HUMAN)), true));
        assert!(!is_human_user_message(&make("hello", Some(MESSAGE_ORIGIN_SYSTEM_INBOX)), false));
        assert!(!is_human_user_message(&make("hello", Some(MESSAGE_ORIGIN_SYSTEM_INBOX)), true));
        assert!(!is_human_user_message(&make("hello", Some(MESSAGE_ORIGIN_BOT_DELEGATED)), false));
        assert!(!is_human_user_message(&make("hello", Some(MESSAGE_ORIGIN_BOT_DELEGATED)), true));
        assert!(!is_human_user_message(&make("hello", Some(MESSAGE_ORIGIN_COMPACTION)), false));
        assert!(!is_human_user_message(&make("hello", Some(MESSAGE_ORIGIN_COMPACTION)), true));
        assert!(!is_human_user_message(&make("hello", Some("future_automated_origin")), false));
        assert!(!is_human_user_message(&make("hello", Some("future_automated_origin")), true));

        // Legacy untagged (origin == None)
        assert!(!is_human_user_message(&make("legacy coding prompt", None), false));
        assert!(is_human_user_message(&make("legacy maintainer prompt", None), true));
        assert!(!is_human_user_message(
            &make("<compacted_history count=\"1170\">\nsummary\n</compacted_history>", None),
            true
        ));
        assert!(!is_human_user_message(
            &make("[Bot Inbox Digest: 1 new notification]\n1. Item", None),
            true
        ));
        assert!(!is_human_user_message(&make("[System] server restarted", None), true));
    }

    #[test]
    fn backfill_converts_legacy_compacted_history_to_system_indicator() {
        use horsie_core::ThinkingLevel;

        let dir = TempDir::new("ti-comms-legacy-compact-backfill");
        let infra_id;
        let legacy_compact_id;
        let real_human_id;
        {
            let store = SessionStore::open(&dir.0).expect("open store");
            let infra = store.create_space("Infra").expect("create infra");
            infra_id = infra.id.clone();
            let infra_bot = store
                .ensure_space_bot(&infra.id, ThinkingLevel::Medium)
                .expect("ensure infra bot");

            // Simulate a pre-migration JSONL with an untagged <compacted_history count="1170">
            // and a real human message.
            let legacy_compact = Message::user_text(
                "<compacted_history count=\"1170\">\n[Compacted 1170 earlier messages]\n</compacted_history>",
            );
            legacy_compact_id = legacy_compact.id.clone();
            let real_human = Message::user_text("Status update please");
            real_human_id = real_human.id.clone();

            store
                .append_message(&infra_bot.session_id, &legacy_compact)
                .expect("append legacy compact");
            store
                .append_message(&infra_bot.session_id, &real_human)
                .expect("append real human");

            // Simulate upgrading from an older DB that did not yet have the backfill migration marker.
            let mut conn = store.lock_db();
            let tx = write_tx(&mut conn).expect("write tx");
            tx.execute(
                "DELETE FROM migrations WHERE name = ?1",
                params![COMMS_FEED_ITEMS_BACKFILL_MIGRATION],
            )
            .expect("delete migration marker");
            tx.commit().expect("commit");
        }

        // Re-opening runs `migrate_comms_feed_items_v1` automatically.
        let store = SessionStore::open(&dir.0).expect("reopen store");
        assert!(store.migration_applied(COMMS_FEED_ITEMS_BACKFILL_MIGRATION));

        let feed = store
            .list_comms_feed(Some(&infra_id), None, 50)
            .expect("list feed");
        assert_eq!(feed.len(), 2, "got feed: {feed:#?}");

        let compact_item = feed
            .iter()
            .find(|i| i.id == legacy_compact_id)
            .expect("compaction indicator present");
        assert_eq!(compact_item.source_kind, "compaction");
        assert_eq!(compact_item.sender_type, "system");
        assert_eq!(compact_item.sender_name, "System");
        assert_eq!(compact_item.recipient_alias, "@Infra");
        assert_eq!(compact_item.body, "Compacted 1,170 earlier messages");

        let human_item = feed
            .iter()
            .find(|i| i.id == real_human_id)
            .expect("human message present");
        assert_eq!(human_item.source_kind, "user_to_maintainer");
        assert_eq!(human_item.sender_type, "user");
        assert_eq!(human_item.sender_name, "You");
    }

    #[test]
    fn compaction_preserves_existing_comms_feed_and_appends_system_indicator() {
        use horsie_core::ThinkingLevel;

        let dir = TempDir::new("ti-comms-survives-compaction");
        let store = SessionStore::open(&dir.0).expect("open store");
        let infra = store.create_space("Infra").expect("create infra");
        let infra_bot = store
            .ensure_space_bot(&infra.id, ThinkingLevel::Medium)
            .expect("ensure infra bot");

        // Persist 6 messages in JSONL and record the first human + reply in comms_feed_items.
        let mut first_human_id = String::new();
        let mut first_reply_id = String::new();
        for i in 0..3 {
            let mut u = Message::user_text(format!("Human question {i}"));
            u.origin = Some(MESSAGE_ORIGIN_HUMAN.to_string());
            let a = Message::new(
                Role::Assistant,
                vec![ContentBlock::Text {
                    text: format!("Maintainer reply {i}"),
                }],
            );
            if i == 0 {
                first_human_id = u.id.clone();
                first_reply_id = a.id.clone();
            }
            store
                .append_message(&infra_bot.session_id, &u)
                .expect("append user");
            store
                .append_message(&infra_bot.session_id, &a)
                .expect("append assistant");
            store
                .insert_comms_feed_item(&CommsFeedItemRecord {
                    id: u.id.clone(),
                    source_kind: "user_to_maintainer".into(),
                    created_at: u.created_at.to_rfc3339(),
                    sender_type: "user".into(),
                    sender_name: "You".into(),
                    sender_icon: None,
                    sender_space_id: None,
                    sender_space_name: None,
                    recipient_alias: "@Infra".into(),
                    recipient_space_id: Some(infra.id.clone()),
                    recipient_space_name: Some("Infra".into()),
                    recipient_session_id: Some(infra_bot.session_id.clone()),
                    recipient_session_title: None,
                    subject: None,
                    body: format!("Human question {i}"),
                    kind: None,
                    thread_id: None,
                    hop_count: None,
                    attachments: Vec::new(),
                    routed_by: None,
                })
                .expect("insert user feed item");
            store
                .insert_comms_feed_item(&CommsFeedItemRecord {
                    id: a.id.clone(),
                    source_kind: "maintainer_to_user".into(),
                    created_at: a.created_at.to_rfc3339(),
                    sender_type: "bot".into(),
                    sender_name: "Infra".into(),
                    sender_icon: Some(infra_bot.icon.clone()),
                    sender_space_id: Some(infra.id.clone()),
                    sender_space_name: Some("Infra".into()),
                    recipient_alias: "@You".into(),
                    recipient_space_id: None,
                    recipient_space_name: None,
                    recipient_session_id: Some(infra_bot.session_id.clone()),
                    recipient_session_title: None,
                    subject: None,
                    body: format!("Maintainer reply {i}"),
                    kind: None,
                    thread_id: None,
                    hop_count: None,
                    attachments: Vec::new(),
                    routed_by: None,
                })
                .expect("insert reply feed item");
        }

        // Compact older messages from JSONL (keep only 2 most recent).
        let (compacted, maybe_indicator) = store
            .compact_session_history_with_feed_item(&infra_bot.session_id, 2, None)
            .expect("compact session");
        assert_eq!(compacted, 4);
        let indicator = maybe_indicator.expect("compaction feed item returned");
        assert_eq!(indicator.source_kind, "compaction");
        assert_eq!(indicator.sender_type, "system");
        assert_eq!(indicator.sender_name, "System");
        assert_eq!(indicator.recipient_alias, "@Infra");
        assert_eq!(indicator.body, "Compacted 4 earlier messages");

        // Verify UI transcript (`load_messages`) preserves all earlier messages intact,
        // while LLM active context (`load_active_context`) starts with the compaction summary
        // carrying explicit MESSAGE_ORIGIN_COMPACTION and omits the compacted messages.
        let full_transcript = store
            .load_messages(&infra_bot.session_id)
            .expect("load full transcript after compaction");
        assert_eq!(full_transcript.len(), 6);
        assert!(full_transcript.iter().any(|m| m.id == first_human_id));
        assert!(full_transcript.iter().any(|m| m.id == first_reply_id));

        let active_context = store
            .load_active_context(&infra_bot.session_id)
            .expect("load active context after compaction");
        assert_eq!(active_context.len(), 3, "1 summary + 2 recent messages");
        assert_eq!(
            active_context[0].origin.as_deref(),
            Some(MESSAGE_ORIGIN_COMPACTION)
        );
        assert!(active_context.iter().all(|m| m.id != first_human_id));
        assert!(active_context.iter().all(|m| m.id != first_reply_id));

        // Verify SQLite comms_feed_items STILL has the earlier human message & maintainer reply,
        // PLUS the compaction system indicator (and never a "You" bubble for the summary).
        let feed = store
            .list_comms_feed(Some(&infra.id), None, 50)
            .expect("list feed after compaction");
        assert_eq!(feed.len(), 7, "6 original items + 1 compaction indicator");
        assert!(feed.iter().any(|i| i.id == first_human_id && i.sender_type == "user"));
        assert!(feed.iter().any(|i| i.id == first_reply_id && i.sender_type == "bot"));
        let persisted_indicator = feed
            .iter()
            .find(|i| i.id == indicator.id)
            .expect("persisted compaction indicator");
        assert_eq!(persisted_indicator.source_kind, "compaction");
        assert_eq!(persisted_indicator.sender_type, "system");
        assert_eq!(persisted_indicator.sender_name, "System");
    }

    #[test]
    fn find_comms_inline_attachment_resolves_jsonl_pending_and_enforces_comms_scope() {
        let dir = TempDir::new("ti-comms-inline-att");
        let store = SessionStore::open(&dir.0).expect("open store");
        let space = store
            .create_space("Photos")
            .expect("create space");
        let bot = store
            .ensure_space_bot(&space.id, horsie_core::ThinkingLevel::Medium)
            .expect("ensure bot");

        // 1. Historical JSONL message with inline base64 ImageAttachment (uppercase UUID like iOS).
        let ios_img_id = "550E8400-E29B-41D4-A716-446655440000";
        let mut msg = Message::new(
            Role::User,
            vec![
                ContentBlock::Text {
                    text: "Check this photo".into(),
                },
                ContentBlock::Image(horsie_core::ImageAttachment {
                    id: ios_img_id.into(),
                    media_type: "image/jpeg".into(),
                    data_base64: "/9j/4AAQSkZJRg==".into(),
                    filename: Some("photo.jpg".into()),
                    source_path: None,
                }),
                // Empty ID should be skipped by extract_comms_attachments.
                ContentBlock::Image(horsie_core::ImageAttachment {
                    id: "   ".into(),
                    media_type: "image/png".into(),
                    data_base64: "iVBORw0KGgo=".into(),
                    filename: Some("empty-id.png".into()),
                    source_path: None,
                }),
            ],
        );
        msg.origin = Some(MESSAGE_ORIGIN_HUMAN.into());
        let extracted = extract_comms_attachments(&msg);
        assert_eq!(extracted.len(), 1);
        assert_eq!(extracted[0].id, ios_img_id);

        store
            .append_message(&bot.session_id, &msg)
            .expect("append jsonl message");
        store
            .backfill_comms_feed_from_history()
            .expect("backfill comms feed");

        let found = store
            .find_comms_inline_attachment(ios_img_id)
            .expect("lookup jsonl inline image")
            .expect("inline image should be found");
        assert_eq!(found.id, ios_img_id);
        assert_eq!(found.filename, "photo.jpg");
        assert_eq!(found.mime_type, "image/jpeg");
        assert_eq!(found.data_base64, "/9j/4AAQSkZJRg==");

        // 2. Queued message in pending_messages (before JSONL flush).
        let pending_img_id = "660E8400-E29B-41D4-A716-446655440001";
        let mut pending_msg = Message::new(
            Role::User,
            vec![ContentBlock::Image(horsie_core::ImageAttachment {
                id: pending_img_id.into(),
                media_type: "image/png".into(),
                data_base64: "iVBORw0KGgo=".into(),
                filename: Some("queued.png".into()),
                source_path: None,
            })],
        );
        pending_msg.origin = Some(MESSAGE_ORIGIN_HUMAN.into());
        store
            .enqueue_pending_message(&bot.session_id, &pending_msg)
            .expect("enqueue pending message");
        store
            .insert_comms_feed_item(&CommsFeedItemRecord {
                id: pending_msg.id.clone(),
                source_kind: "user_to_maintainer".into(),
                created_at: pending_msg.created_at.to_rfc3339(),
                sender_type: "user".into(),
                sender_name: "You".into(),
                sender_icon: None,
                sender_space_id: None,
                sender_space_name: None,
                recipient_alias: "@Photos".into(),
                recipient_space_id: Some(space.id.clone()),
                recipient_space_name: Some("Photos".into()),
                recipient_session_id: Some(bot.session_id.clone()),
                recipient_session_title: None,
                subject: None,
                body: String::new(),
                kind: None,
                thread_id: None,
                hop_count: None,
                attachments: extract_comms_attachments(&pending_msg),
                routed_by: None,
            })
            .expect("insert pending comms feed item");

        let found_pending = store
            .find_comms_inline_attachment(pending_img_id)
            .expect("lookup pending inline image")
            .expect("pending inline image should be found");
        assert_eq!(found_pending.id, pending_img_id);
        assert_eq!(found_pending.filename, "queued.png");
        assert_eq!(found_pending.mime_type, "image/png");

        // 3. Inline image in a message NOT mirrored into comms_feed_items must not be served.
        let private_img_id = "770E8400-E29B-41D4-A716-446655440002";
        let private_msg = Message::new(
            Role::User,
            vec![ContentBlock::Image(horsie_core::ImageAttachment {
                id: private_img_id.into(),
                media_type: "image/jpeg".into(),
                data_base64: "/9j/4AAQSkZJRg==".into(),
                filename: Some("private.jpg".into()),
                source_path: None,
            })],
        );
        store
            .append_message(&bot.session_id, &private_msg)
            .expect("append private message");
        assert!(
            store
                .find_comms_inline_attachment(private_img_id)
                .expect("lookup unmirrored image")
                .is_none(),
            "unmirrored session attachment must not be exposed"
        );
    }
    #[test]
    fn create_bot_maintainer_replies_are_backfilled_into_comms() {
        // #HorsieDev/181 I-1: maintainers created via `create_bot` have `bot-<uuid>` session IDs;
        // their replies must not be dropped by a `bot-space-bot-*` prefix check.
        let dir = TempDir::new("ti-comms-create-bot");
        let store = SessionStore::open(&dir.0).expect("open store");
        let space = store.create_space("Ops").expect("create space");
        let bot = store
            .create_bot(&space.id, "Ops Bot", "🤖", "", None, horsie_core::ThinkingLevel::Medium)
            .expect("create bot");
        assert!(!bot.session_id.starts_with("bot-space-bot-"));

        let user_msg = Message::user_text("Status?");
        let reply = Message::new(
            Role::Assistant,
            vec![ContentBlock::Text {
                text: "All green.".into(),
            }],
        );
        store
            .append_message_with_origin(&bot.session_id, &user_msg, Some(MESSAGE_ORIGIN_HUMAN))
            .expect("append user msg");
        store.append_message(&bot.session_id, &reply).expect("append reply");
        store
            .backfill_comms_feed_from_history()
            .expect("backfill comms feed");

        let feed = store.list_comms_feed(None, None, 100).expect("list feed");
        let m2u = feed
            .iter()
            .find(|i| i.id == reply.id)
            .unwrap_or_else(|| panic!("maintainer reply missing from comms: {feed:#?}"));
        assert_eq!(m2u.source_kind, "maintainer_to_user");
        assert!(feed.iter().any(|i| i.id == user_msg.id && i.source_kind == "user_to_maintainer"));
    }
}
