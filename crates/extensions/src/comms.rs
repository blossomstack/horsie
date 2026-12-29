//! SQLite-backed inter-space messaging log & thread helpers.

use crate::session_store::{BUILTIN_TI_SESSION_ID, ROOT_SPACE_ID, ROOT_SPACE_NAME, SessionStore, write_tx};
use chrono::{DateTime, Duration, Utc};
use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use ti_core::{
    AgentError, BotMeta, ContentBlock, MESSAGE_ORIGIN_HUMAN, Message, Result, Role, new_id,
};

/// Maximum number of inter-space messages allowed in a single thread within
/// [`INTER_SPACE_HOP_WINDOW_SECS`] before the loop guard blocks further delivery.
pub const MAX_INTER_SPACE_HOPS: usize = 6;

/// Secondary cap: maximum number of inter-space messages allowed between any unordered pair
/// of spaces within [`INTER_SPACE_HOP_WINDOW_SECS`] (prevents omitting `thread_id` to
/// ping-pong indefinitely).
pub const MAX_INTER_SPACE_PAIR_HOPS: usize = 12;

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

/// Unified feed item returned by `GET /api/v1/comms/feed` and emitted over SSE.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommsFeedItemRecord {
    pub id: String,
    /// `"inter_space"` | `"user_to_maintainer"` | `"maintainer_to_user"` | `"user_to_session"`.
    pub source_kind: String,
    pub created_at: String,
    /// `"user"` | `"bot"`.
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
}

/// Enrichment metadata for a space and its optional Space Maintainer bot.
#[derive(Debug, Clone)]
pub struct SpaceBotInfo {
    pub space_name: String,
    pub bot_name: String,
    pub bot_icon: Option<String>,
    pub bot_session_id: Option<String>,
}

/// Returns `true` if `session_id` identifies a built-in maintainer bot session (`bot-ti-root-bot`
/// or `bot-space-bot-*`).
pub fn is_maintainer_bot_session_id(session_id: &str) -> bool {
    session_id == BUILTIN_TI_SESSION_ID || session_id.starts_with("bot-space-bot-")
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
pub fn extract_comms_attachments(msg: &Message) -> Vec<CommsAttachmentRecord> {
    let mut out = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::Image(img) => {
                let size_bytes = img
                    .source_path
                    .as_ref()
                    .and_then(|p| std::fs::metadata(p).ok())
                    .map(|m| m.len() as i64)
                    .unwrap_or_else(|| estimated_base64_decoded_len(&img.data_base64));
                out.push(CommsAttachmentRecord {
                    id: img.id.clone(),
                    filename: img.filename.clone().unwrap_or_else(|| "image".to_string()),
                    mime_type: img.media_type.clone(),
                    size_bytes,
                    url: format!("/api/v1/comms/attachments/{}", img.id),
                    is_image: true,
                });
            }
            ContentBlock::File(file) => {
                out.push(CommsAttachmentRecord {
                    id: file.id.clone(),
                    filename: file.filename.clone(),
                    mime_type: file.media_type.clone(),
                    size_bytes: file.size_bytes as i64,
                    url: format!("/api/v1/comms/attachments/{}", file.id),
                    is_image: file.media_type.to_ascii_lowercase().starts_with("image/"),
                });
            }
            _ => {}
        }
    }
    out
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

fn parse_rfc3339_sort_key(ts: &str) -> (i64, u32) {
    DateTime::parse_from_rfc3339(ts)
        .map(|dt| {
            let utc = dt.with_timezone(&Utc);
            (utc.timestamp(), utc.timestamp_subsec_nanos())
        })
        .unwrap_or((i64::MIN, 0))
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

    /// Returns the unified comms group-chat feed merging:
    /// 1. `inter_space_messages`
    /// 2. Real human `role = 'user'` messages in maintainer bot sessions (excluding synthetic inbox/system wake-ups)
    /// 3. Non-empty, non-`"No response requested."` `role = 'assistant'` replies in maintainer bot sessions
    /// 4. Real human `role = 'user'` messages in normal space coding sessions
    ///
    /// Always returned newest-first (`created_at DESC`, tie-broken deterministically by `id DESC`).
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
        };

        let space_map = self.comms_space_bot_map();
        let mut items: Vec<CommsFeedItemRecord> = Vec::new();

        // 1. Inter-space messages
        let inter_space = self.list_inter_space_messages(space_filter, thread_filter, capped_limit)?;
        for rec in &inter_space {
            items.push(inter_space_record_to_feed_item(rec, &space_map));
        }

        // Sources 2, 3, and 4 do not carry a `thread_id`, so skip them when filtering by thread.
        if thread_filter.is_none() {
            // 2 & 3. Maintainer bot sessions
            let mut seen_bot_sessions = BTreeSet::new();
            for (sid, info) in &space_map {
                if let Some(filter_sid) = space_filter {
                    if sid != filter_sid {
                        continue;
                    }
                }
                let Some(bot_session_id) = info.bot_session_id.as_deref() else {
                    continue;
                };
                if !is_maintainer_bot_session_id(bot_session_id) {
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
                            let body = extract_visible_text(msg);
                            let attachments = extract_comms_attachments(msg);
                            if (body.is_empty() && attachments.is_empty())
                                || is_synthetic_bot_user_message(&body)
                            {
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
                            });
                        }
                        _ => {}
                    }
                }
            }

            // 4. Normal space coding sessions (non-bot, non-archived, non-subagent)
            let sessions = self.list_sessions().unwrap_or_default();
            for sess in &sessions {
                if let Some(filter_sid) = space_filter {
                    if sess.space_id != filter_sid {
                        continue;
                    }
                }
                if seen_bot_sessions.contains(&sess.id) || is_maintainer_bot_session_id(&sess.id) {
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
                    if msg.origin.as_deref() != Some(MESSAGE_ORIGIN_HUMAN) {
                        continue;
                    }
                    let body = extract_visible_text(msg);
                    let attachments = extract_comms_attachments(msg);
                    if (body.is_empty() && attachments.is_empty())
                        || is_synthetic_bot_user_message(&body)
                    {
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
                    });
                }
            }
        }

        // Deterministic newest-first ordering: (timestamp DESC, id DESC).
        items.sort_by(|a, b| {
            let ka = parse_rfc3339_sort_key(&a.created_at);
            let kb = parse_rfc3339_sort_key(&b.created_at);
            kb.cmp(&ka).then_with(|| b.id.cmp(&a.id))
        });
        items.truncate(capped_limit);
        Ok(items)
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
        use ti_core::{ThinkingLevel, ToolCall};

        let dir = TempDir::new("ti-comms-feed-merge");
        let store = SessionStore::open(&dir.0).expect("open store");

        let _ti_bot = store
            .ensure_builtin_ti_bot(ThinkingLevel::Medium)
            .expect("ensure ti bot");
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
                text: "All clear after Ti Agent restart.".into(),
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
                Some(ti_core::MESSAGE_ORIGIN_BOT_DELEGATED),
            )
            .expect("append bot_delegated user_to_session");
        store
            .append_message(&coding_sess.id, &coding_legacy_msg)
            .expect("append legacy untagged user_to_session");

        // Full merged feed: exactly 4 items (no synthetic inbox/replies, no bot_delegated, no legacy untagged)
        let feed = store.list_comms_feed(None, None, 100).expect("list feed");
        assert_eq!(feed.len(), 4, "got feed: {feed:#?}");

        let kinds: Vec<&str> = feed.iter().map(|i| i.source_kind.as_str()).collect();
        assert!(kinds.contains(&"inter_space"));
        assert!(kinds.contains(&"user_to_maintainer"));
        assert!(kinds.contains(&"maintainer_to_user"));
        assert!(kinds.contains(&"user_to_session"));

        let inter_item = feed.iter().find(|i| i.id == inter.id).unwrap();
        assert_eq!(inter_item.recipient_alias, "@Ti");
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
}
