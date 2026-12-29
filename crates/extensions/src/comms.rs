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

/// Rolling time window (in seconds) for [`MAX_INTER_SPACE_HOPS`] loop protection (30 minutes).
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
        let hop_count = msg.hop_count.max(1);
        let subject = msg.subject.trim().to_string();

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

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("failed to start write tx: {e}")))?;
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
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("failed to commit inter_space_message: {e}")))?;
        Ok(record)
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
            .map_err(|e| AgentError::Storage(format!("failed to query inter_space_messages: {e}")))?;

        let mut out = Vec::new();
        for row in rows {
            out.push(
                row.map_err(|e| {
                    AgentError::Storage(format!("failed to read inter_space_message row: {e}"))
                })?,
            );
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
        assert_eq!(participants, vec!["space-a".to_string(), "space-b".to_string()]);
        assert_eq!(
            store
                .count_recent_thread_hops(&m1.thread_id, INTER_SPACE_HOP_WINDOW_SECS)
                .expect("hops"),
            2
        );
    }
}
