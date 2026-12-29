//! SQLite-backed inter-space messaging log & thread helpers.

use crate::session_store::{SessionStore, write_tx};
use chrono::{DateTime, Duration, Utc};
use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use ti_core::{AgentError, Result, new_id};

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
}
