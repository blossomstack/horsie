//! SQLite-backed **User Inbox ("For Me")** cross-space action backlog.

use crate::session_store::{SessionStore, write_tx};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use horsie_core::{AgentError, new_id};

/// Default maximum rows returned by [`SessionStore::list_user_inbox_items`].
pub const DEFAULT_USER_INBOX_LIST_LIMIT: usize = 200;
/// Hard ceiling for `limit` in [`SessionStore::list_user_inbox_items`].
pub const MAX_USER_INBOX_LIST_LIMIT: usize = 500;
/// `dedup_key` prefixes reserved for system-managed interactive prompts (`ApprovalBroker` /
/// `QuestionBroker`). Agent-created `horsie_user_inbox` calls must not use these prefixes.
/// One-time migration enforcing "at most one **open** item per `(space_id, dedup_key)`" in the
/// database, not just in `upsert_user_inbox_item`'s lookup.
pub(crate) const USER_INBOX_OPEN_DEDUP_UNIQUE_MIGRATION: &str = "user_inbox_open_dedup_unique";
/// Existing duplicates (open rows sharing a key) would make the index creation fail, so they
/// are resolved first: the most recently updated row (ties: the later insert) stays open and
/// the older copies are dismissed with a note, never deleted.
pub(crate) const USER_INBOX_OPEN_DEDUP_UNIQUE_SCHEMA: &str = "
    UPDATE user_inbox_items
       SET status = 'dismissed',
           resolution_note = COALESCE(
               resolution_note,
               'Dismissed as a duplicate of a newer open item with the same dedup key'
           ),
           resolved_at = COALESCE(resolved_at, strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now'))
     WHERE status = 'open'
       AND dedup_key IS NOT NULL
       AND EXISTS (
           SELECT 1 FROM user_inbox_items newer
            WHERE newer.space_id = user_inbox_items.space_id
              AND newer.dedup_key = user_inbox_items.dedup_key
              AND newer.status = 'open'
              AND (newer.updated_at > user_inbox_items.updated_at
                   OR (newer.updated_at = user_inbox_items.updated_at
                       AND newer.rowid > user_inbox_items.rowid))
       );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_user_inbox_open_dedup
        ON user_inbox_items(space_id, dedup_key)
        WHERE status = 'open';
";

pub const RESERVED_TRANSIENT_USER_INBOX_DEDUP_PREFIXES: &[&str] = &["approval:", "question:"];

/// Returns `true` if `dedup_key` starts with a reserved transient interactive-prompt prefix
/// (`approval:` or `question:`, matched case-insensitively after trimming).
pub fn is_reserved_transient_dedup_key(dedup_key: &str) -> bool {
    let lower = dedup_key.trim().to_ascii_lowercase();
    RESERVED_TRANSIENT_USER_INBOX_DEDUP_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

/// Errors returned by user inbox validation and storage operations.
#[derive(Debug, thiserror::Error)]
pub enum UserInboxError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotFound(String),
    #[error(transparent)]
    Storage(#[from] AgentError),
}

/// Category of a user inbox action item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserInboxKind {
    Decision,
    Approval,
    Credentials,
    Review,
    Action,
}

impl Default for UserInboxKind {
    fn default() -> Self {
        Self::Action
    }
}

impl UserInboxKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Approval => "approval",
            Self::Credentials => "credentials",
            Self::Review => "review",
            Self::Action => "action",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "decision" => Some(Self::Decision),
            "approval" => Some(Self::Approval),
            "credentials" => Some(Self::Credentials),
            "review" => Some(Self::Review),
            "action" => Some(Self::Action),
            _ => None,
        }
    }
}

/// Priority/urgency level of a user inbox action item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserInboxUrgency {
    Low,
    Normal,
    High,
    Urgent,
}

impl Default for UserInboxUrgency {
    fn default() -> Self {
        Self::Normal
    }
}

impl UserInboxUrgency {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::High => "high",
            Self::Urgent => "urgent",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "normal" => Some(Self::Normal),
            "high" => Some(Self::High),
            "urgent" => Some(Self::Urgent),
            _ => None,
        }
    }

    pub fn is_high_priority(&self) -> bool {
        matches!(self, Self::High | Self::Urgent)
    }
}

/// Lifecycle status of a user inbox action item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserInboxStatus {
    Open,
    Done,
    Dismissed,
}

impl Default for UserInboxStatus {
    fn default() -> Self {
        Self::Open
    }
}

impl UserInboxStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Done => "done",
            Self::Dismissed => "dismissed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Some(Self::Open),
            "done" => Some(Self::Done),
            "dismissed" => Some(Self::Dismissed),
            _ => None,
        }
    }
}

/// Persisted user inbox item enriched with space name and icon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInboxItemRecord {
    pub id: String,
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub title: String,
    pub summary: String,
    pub kind: UserInboxKind,
    pub urgency: UserInboxUrgency,
    pub status: UserInboxStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup_key: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
}

/// Input parameters for [`SessionStore::upsert_user_inbox_item`].
#[derive(Debug, Clone)]
pub struct UpsertUserInboxItem {
    pub space_id: String,
    pub bot_id: Option<String>,
    pub session_id: Option<String>,
    pub title: String,
    pub summary: String,
    pub kind: UserInboxKind,
    pub urgency: UserInboxUrgency,
    pub link: Option<String>,
    pub dedup_key: Option<String>,
}

/// Patch parameters for [`SessionStore::update_user_inbox_item`].
#[derive(Debug, Clone, Default)]
pub struct UpdateUserInboxItem {
    pub title: Option<String>,
    pub summary: Option<String>,
    pub kind: Option<UserInboxKind>,
    pub urgency: Option<UserInboxUrgency>,
    /// `None` leaves `link` unchanged; `Some(None)` clears it; `Some(Some(v))` replaces it.
    pub link: Option<Option<String>>,
}

const SELECT_ENRICHED_COLS: &str = "
    u.id,
    u.space_id,
    s.name AS space_name,
    COALESCE(
        (SELECT b.icon FROM bots b WHERE b.id = u.bot_id),
        (SELECT b.icon FROM bots b WHERE b.space_id = u.space_id ORDER BY b.created_at ASC LIMIT 1)
    ) AS space_icon,
    u.bot_id,
    u.session_id,
    u.title,
    u.summary,
    u.kind,
    u.urgency,
    u.status,
    u.link,
    u.resolution_note,
    u.dedup_key,
    u.created_at,
    u.updated_at,
    u.resolved_at,
    COALESCE(
        (SELECT '/api/v1/bots/' || b.id || '/avatar?v=' || ap.avatar_version
         FROM bots b
         JOIN agent_profiles ap ON ap.id = COALESCE(b.agent_profile_id, 'bot:' || b.id)
         WHERE b.id = u.bot_id AND ap.avatar_version IS NOT NULL AND ap.avatar_version != ''),
        (SELECT '/api/v1/bots/' || b.id || '/avatar?v=' || ap.avatar_version
         FROM bots b
         JOIN agent_profiles ap ON ap.id = COALESCE(b.agent_profile_id, 'bot:' || b.id)
         WHERE b.space_id = u.space_id AND ap.avatar_version IS NOT NULL AND ap.avatar_version != ''
         ORDER BY b.created_at ASC LIMIT 1)
    ) AS avatar_url
";

fn row_to_record(row: &Row<'_>) -> rusqlite::Result<UserInboxItemRecord> {
    let kind_raw: String = row.get(8)?;
    let urgency_raw: String = row.get(9)?;
    let status_raw: String = row.get(10)?;
    Ok(UserInboxItemRecord {
        id: row.get(0)?,
        space_id: row.get(1)?,
        space_name: row.get(2)?,
        space_icon: row.get(3)?,
        bot_id: row.get(4)?,
        session_id: row.get(5)?,
        title: row.get(6)?,
        summary: row.get(7)?,
        kind: UserInboxKind::parse(&kind_raw).unwrap_or_default(),
        urgency: UserInboxUrgency::parse(&urgency_raw).unwrap_or_default(),
        status: UserInboxStatus::parse(&status_raw).unwrap_or_default(),
        link: row.get(11)?,
        resolution_note: row.get(12)?,
        dedup_key: row.get(13)?,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
        resolved_at: row.get(16)?,
        avatar_url: row.get(17)?,
    })
}

fn normalize_opt(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn get_by_id_conn(conn: &Connection, id: &str) -> Result<Option<UserInboxItemRecord>, UserInboxError> {
    let sql = format!(
        "SELECT {SELECT_ENRICHED_COLS}
         FROM user_inbox_items u
         LEFT JOIN spaces s ON s.id = u.space_id
         WHERE u.id = ?1"
    );
    conn.query_row(&sql, params![id], row_to_record)
        .optional()
        .map_err(|e| UserInboxError::Storage(AgentError::Storage(format!("get user inbox item: {e}"))))
}

impl SessionStore {
    /// Creates a new open user inbox item, or updates an existing open item in the same space
    /// when `dedup_key` is provided and matches an open item.
    pub fn upsert_user_inbox_item(
        &self,
        input: UpsertUserInboxItem,
    ) -> Result<UserInboxItemRecord, UserInboxError> {
        let title = input.title.trim().to_string();
        if title.is_empty() {
            return Err(UserInboxError::Invalid("title must not be empty".to_string()));
        }
        let summary = input.summary.trim().to_string();
        let bot_id = normalize_opt(input.bot_id.as_deref());
        let session_id = normalize_opt(input.session_id.as_deref());
        let link = normalize_opt(input.link.as_deref());
        let dedup_key = normalize_opt(input.dedup_key.as_deref());
        let now = Utc::now().to_rfc3339();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox upsert tx: {e}")))?;

        let space_exists: bool = tx
            .query_row(
                "SELECT 1 FROM spaces WHERE id = ?1",
                params![&input.space_id],
                |_| Ok(true),
            )
            .optional()
            .map_err(|e| AgentError::Storage(format!("check space exists: {e}")))?
            .unwrap_or(false);
        if !space_exists {
            return Err(UserInboxError::NotFound(format!(
                "space not found: {}",
                input.space_id
            )));
        }

        let existing_id: Option<String> = if let Some(ref key) = dedup_key {
            tx.query_row(
                "SELECT id FROM user_inbox_items
                 WHERE space_id = ?1 AND dedup_key = ?2 AND status = 'open'
                 ORDER BY updated_at DESC
                 LIMIT 1",
                params![&input.space_id, key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| AgentError::Storage(format!("lookup user_inbox dedup_key: {e}")))?
        } else {
            None
        };

        let item_id = if let Some(id) = existing_id {
            tx.execute(
                "UPDATE user_inbox_items
                 SET title = ?1,
                     summary = ?2,
                     kind = ?3,
                     urgency = ?4,
                     link = COALESCE(?5, link),
                     bot_id = COALESCE(?6, bot_id),
                     session_id = COALESCE(?7, session_id),
                     updated_at = ?8
                 WHERE id = ?9",
                params![
                    title,
                    summary,
                    input.kind.as_str(),
                    input.urgency.as_str(),
                    link,
                    bot_id,
                    session_id,
                    now,
                    id,
                ],
            )
            .map_err(|e| AgentError::Storage(format!("update dedup user_inbox item: {e}")))?;
            id
        } else {
            let id = new_id();
            tx.execute(
                "INSERT INTO user_inbox_items
                 (id, space_id, bot_id, session_id, title, summary, kind, urgency, status, link, resolution_note, dedup_key, created_at, updated_at, resolved_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'open', ?9, NULL, ?10, ?11, ?12, NULL)",
                params![
                    id,
                    input.space_id,
                    bot_id,
                    session_id,
                    title,
                    summary,
                    input.kind.as_str(),
                    input.urgency.as_str(),
                    link,
                    dedup_key,
                    now,
                    now,
                ],
            )
            .map_err(|e| AgentError::Storage(format!("insert user_inbox item: {e}")))?;
            id
        };

        let record = get_by_id_conn(&tx, &item_id)?
            .ok_or_else(|| UserInboxError::NotFound(format!("user inbox item not found: {item_id}")))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox upsert: {e}")))?;
        Ok(record)
    }

    /// Updates mutable fields of an existing user inbox item.
    /// When `expected_space_id` is `Some`, returns `NotFound` if the item belongs to another space.
    pub fn update_user_inbox_item(
        &self,
        id: &str,
        expected_space_id: Option<&str>,
        patch: UpdateUserInboxItem,
    ) -> Result<UserInboxItemRecord, UserInboxError> {
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox update tx: {e}")))?;

        let existing = get_by_id_conn(&tx, id)?
            .ok_or_else(|| UserInboxError::NotFound(format!("user inbox item not found: {id}")))?;
        if let Some(space_id) = expected_space_id {
            if existing.space_id != space_id {
                return Err(UserInboxError::NotFound(format!(
                    "user inbox item not found: {id}"
                )));
            }
        }

        let title = match patch.title {
            Some(t) => {
                let trimmed = t.trim().to_string();
                if trimmed.is_empty() {
                    return Err(UserInboxError::Invalid("title must not be empty".to_string()));
                }
                trimmed
            }
            None => existing.title,
        };
        let summary = match patch.summary {
            Some(s) => s.trim().to_string(),
            None => existing.summary,
        };
        let kind = patch.kind.unwrap_or(existing.kind);
        let urgency = patch.urgency.unwrap_or(existing.urgency);
        let link = match patch.link {
            Some(opt) => normalize_opt(opt.as_deref()),
            None => existing.link,
        };
        let now = Utc::now().to_rfc3339();

        tx.execute(
            "UPDATE user_inbox_items
             SET title = ?1,
                 summary = ?2,
                 kind = ?3,
                 urgency = ?4,
                 link = ?5,
                 updated_at = ?6
             WHERE id = ?7",
            params![
                title,
                summary,
                kind.as_str(),
                urgency.as_str(),
                link,
                now,
                id,
            ],
        )
        .map_err(|e| AgentError::Storage(format!("update user_inbox item: {e}")))?;

        let record = get_by_id_conn(&tx, id)?
            .ok_or_else(|| UserInboxError::NotFound(format!("user inbox item not found: {id}")))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox update: {e}")))?;
        Ok(record)
    }

    /// Fetches a single user inbox item by ID, enriched with space name and icon.
    pub fn get_user_inbox_item(&self, id: &str) -> Result<Option<UserInboxItemRecord>, UserInboxError> {
        let conn = self.lock_db();
        get_by_id_conn(&conn, id)
    }

    /// Lists user inbox items matching optional filters, ordered by urgency DESC then `updated_at DESC`.
    pub fn list_user_inbox_items(
        &self,
        status: Option<UserInboxStatus>,
        space_id: Option<&str>,
        urgency: Option<UserInboxUrgency>,
        limit: Option<usize>,
    ) -> Result<Vec<UserInboxItemRecord>, UserInboxError> {
        let limit = limit
            .unwrap_or(DEFAULT_USER_INBOX_LIST_LIMIT)
            .clamp(1, MAX_USER_INBOX_LIST_LIMIT) as i64;
        let status_str = status.map(|s| s.as_str().to_string());
        let space_str = space_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let urgency_str = urgency.map(|u| u.as_str().to_string());

        let sql = format!(
            "SELECT {SELECT_ENRICHED_COLS}
             FROM user_inbox_items u
             LEFT JOIN spaces s ON s.id = u.space_id
             WHERE (?1 IS NULL OR u.status = ?1)
               AND (?2 IS NULL OR u.space_id = ?2)
               AND (?3 IS NULL OR u.urgency = ?3)
             ORDER BY
               CASE u.urgency
                   WHEN 'urgent' THEN 4
                   WHEN 'high' THEN 3
                   WHEN 'normal' THEN 2
                   WHEN 'low' THEN 1
                   ELSE 0
               END DESC,
               u.updated_at DESC,
               u.created_at DESC
             LIMIT ?4"
        );

        let conn = self.lock_db();
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| AgentError::Storage(format!("prepare list_user_inbox_items: {e}")))?;
        let rows = stmt
            .query_map(params![status_str, space_str, urgency_str, limit], row_to_record)
            .map_err(|e| AgentError::Storage(format!("query list_user_inbox_items: {e}")))?;

        let mut items = Vec::new();
        for row in rows {
            items.push(
                row.map_err(|e| AgentError::Storage(format!("read user_inbox row: {e}")))?,
            );
        }
        Ok(items)
    }

    /// Counts open user inbox items (globally or within a single space).
    pub fn count_open_user_inbox_items(&self, space_id: Option<&str>) -> Result<u64, UserInboxError> {
        let space_str = space_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let conn = self.lock_db();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM user_inbox_items
                 WHERE status = 'open' AND (?1 IS NULL OR space_id = ?1)",
                params![space_str],
                |row| row.get(0),
            )
            .map_err(|e| AgentError::Storage(format!("count open user_inbox items: {e}")))?;
        Ok(count.max(0) as u64)
    }

    /// Marks an item `done` or `dismissed` with an optional resolution note.
    pub fn resolve_user_inbox_item(
        &self,
        id: &str,
        expected_space_id: Option<&str>,
        status: UserInboxStatus,
        note: Option<&str>,
    ) -> Result<UserInboxItemRecord, UserInboxError> {
        self.resolve_user_inbox_item_with_transition(id, expected_space_id, status, note)
            .map(|(record, _was_open)| record)
    }

    /// Marks an item `done` or `dismissed` and reports whether it transitioned from `open`.
    pub fn resolve_user_inbox_item_with_transition(
        &self,
        id: &str,
        expected_space_id: Option<&str>,
        status: UserInboxStatus,
        note: Option<&str>,
    ) -> Result<(UserInboxItemRecord, bool), UserInboxError> {
        if !matches!(status, UserInboxStatus::Done | UserInboxStatus::Dismissed) {
            return Err(UserInboxError::Invalid(
                "resolve status must be 'done' or 'dismissed'".to_string(),
            ));
        }

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox resolve tx: {e}")))?;

        let existing = get_by_id_conn(&tx, id)?
            .ok_or_else(|| UserInboxError::NotFound(format!("user inbox item not found: {id}")))?;
        if let Some(space_id) = expected_space_id {
            if existing.space_id != space_id {
                return Err(UserInboxError::NotFound(format!(
                    "user inbox item not found: {id}"
                )));
            }
        }
        let was_open = existing.status == UserInboxStatus::Open;

        let note = normalize_opt(note);
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "UPDATE user_inbox_items
             SET status = ?1,
                 resolution_note = ?2,
                 resolved_at = ?3,
                 updated_at = ?4
             WHERE id = ?5",
            params![status.as_str(), note, now, now, id],
        )
        .map_err(|e| AgentError::Storage(format!("resolve user_inbox item: {e}")))?;

        let record = get_by_id_conn(&tx, id)?
            .ok_or_else(|| UserInboxError::NotFound(format!("user inbox item not found: {id}")))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox resolve: {e}")))?;
        Ok((record, was_open))
    }

    /// Reopens a resolved or dismissed item back to `open`.
    pub fn reopen_user_inbox_item(
        &self,
        id: &str,
        expected_space_id: Option<&str>,
    ) -> Result<UserInboxItemRecord, UserInboxError> {
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox reopen tx: {e}")))?;

        let existing = get_by_id_conn(&tx, id)?
            .ok_or_else(|| UserInboxError::NotFound(format!("user inbox item not found: {id}")))?;
        if let Some(space_id) = expected_space_id {
            if existing.space_id != space_id {
                return Err(UserInboxError::NotFound(format!(
                    "user inbox item not found: {id}"
                )));
            }
        }

        // Only one open item may hold a dedup key (enforced by `idx_user_inbox_open_dedup`).
        if existing.status != UserInboxStatus::Open
            && let Some(key) = existing.dedup_key.as_deref()
        {
            let other_open: Option<String> = tx
                .query_row(
                    "SELECT id FROM user_inbox_items
                     WHERE space_id = ?1 AND dedup_key = ?2 AND status = 'open' AND id != ?3
                     LIMIT 1",
                    params![&existing.space_id, key, id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| AgentError::Storage(format!("lookup user_inbox dedup_key: {e}")))?;
            if let Some(other) = other_open {
                return Err(UserInboxError::Invalid(format!(
                    "cannot reopen: open item {other} already uses dedup key '{key}'; update or resolve that item instead"
                )));
            }
        }

        let now = Utc::now().to_rfc3339();
        tx.execute(
            "UPDATE user_inbox_items
             SET status = 'open',
                 resolution_note = NULL,
                 resolved_at = NULL,
                 updated_at = ?1
             WHERE id = ?2",
            params![now, id],
        )
        .map_err(|e| AgentError::Storage(format!("reopen user_inbox item: {e}")))?;

        let record = get_by_id_conn(&tx, id)?
            .ok_or_else(|| UserInboxError::NotFound(format!("user inbox item not found: {id}")))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox reopen: {e}")))?;
        Ok(record)
    }

    /// Auto-resolves any `open` user inbox items whose `link` matches `link` (or `link#...`).
    /// Returns the newly resolved records.
    pub fn auto_resolve_user_inbox_items_by_link(
        &self,
        link: &str,
        note: Option<&str>,
    ) -> Result<Vec<UserInboxItemRecord>, UserInboxError> {
        let trimmed = link.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let prefix_pattern = format!("{trimmed}#%");
        let note = normalize_opt(note);
        let now = Utc::now().to_rfc3339();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox auto_resolve tx: {e}")))?;

        let ids: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id FROM user_inbox_items
                     WHERE status = 'open'
                       AND (link = ?1 OR link LIKE ?2)",
                )
                .map_err(|e| AgentError::Storage(format!("prepare auto_resolve lookup: {e}")))?;
            let rows = stmt
                .query_map(params![trimmed, prefix_pattern], |row| row.get::<_, String>(0))
                .map_err(|e| AgentError::Storage(format!("query auto_resolve lookup: {e}")))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| AgentError::Storage(format!("read auto_resolve id: {e}")))?);
            }
            out
        };

        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut resolved = Vec::with_capacity(ids.len());
        for id in &ids {
            tx.execute(
                "UPDATE user_inbox_items
                 SET status = 'done',
                     resolution_note = COALESCE(resolution_note, ?1),
                     resolved_at = ?2,
                     updated_at = ?3
                 WHERE id = ?4",
                params![note, now, now, id],
            )
            .map_err(|e| AgentError::Storage(format!("auto_resolve user_inbox item: {e}")))?;
            if let Some(rec) = get_by_id_conn(&tx, id)? {
                resolved.push(rec);
            }
        }

        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox auto_resolve: {e}")))?;
        Ok(resolved)
    }

    /// Marks any `open` user inbox items with an exact `dedup_key` match as `dismissed`.
    /// Returns the newly dismissed records.
    pub fn dismiss_user_inbox_by_dedup_key(
        &self,
        dedup_key: &str,
        note: Option<&str>,
    ) -> Result<Vec<UserInboxItemRecord>, UserInboxError> {
        let trimmed = dedup_key.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let note = normalize_opt(note);
        let now = Utc::now().to_rfc3339();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox dismiss_by_dedup tx: {e}")))?;

        let ids: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id FROM user_inbox_items
                     WHERE status = 'open' AND dedup_key = ?1",
                )
                .map_err(|e| AgentError::Storage(format!("prepare dismiss_by_dedup lookup: {e}")))?;
            let rows = stmt
                .query_map(params![trimmed], |row| row.get::<_, String>(0))
                .map_err(|e| AgentError::Storage(format!("query dismiss_by_dedup lookup: {e}")))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(
                    r.map_err(|e| AgentError::Storage(format!("read dismiss_by_dedup id: {e}")))?,
                );
            }
            out
        };

        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut dismissed = Vec::with_capacity(ids.len());
        for id in &ids {
            tx.execute(
                "UPDATE user_inbox_items
                 SET status = 'dismissed',
                     resolution_note = COALESCE(resolution_note, ?1),
                     resolved_at = ?2,
                     updated_at = ?3
                 WHERE id = ?4",
                params![note, now, now, id],
            )
            .map_err(|e| AgentError::Storage(format!("dismiss_by_dedup user_inbox item: {e}")))?;
            if let Some(rec) = get_by_id_conn(&tx, id)? {
                dismissed.push(rec);
            }
        }

        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox dismiss_by_dedup: {e}")))?;
        Ok(dismissed)
    }

    /// Returns `(id, dedup_key)` pairs for all currently `open` transient `approval:*` or
    /// `question:*` user inbox items (optionally filtered to `space_id`).
    pub fn list_open_transient_user_inbox_items(
        &self,
        space_id: Option<&str>,
    ) -> Result<Vec<(String, String)>, UserInboxError> {
        let conn = self.lock_db();
        let space_filter = normalize_opt(space_id);
        let mut stmt = conn
            .prepare(
                "SELECT id, dedup_key FROM user_inbox_items
                 WHERE status = 'open'
                   AND (?1 IS NULL OR space_id = ?1)
                   AND (dedup_key GLOB 'approval:*' OR dedup_key GLOB 'question:*')",
            )
            .map_err(|e| {
                AgentError::Storage(format!("prepare open transient user_inbox lookup: {e}"))
            })?;
        let rows = stmt
            .query_map(params![space_filter], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| {
                AgentError::Storage(format!("query open transient user_inbox lookup: {e}"))
            })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| {
                AgentError::Storage(format!("read open transient user_inbox row: {e}"))
            })?);
        }
        Ok(out)
    }

    /// Marks any still-`open` user inbox items whose `id` is in `ids` as `dismissed` in a single
    /// `IMMEDIATE` transaction. Returns only the rows that actually transitioned from `open` to
    /// `dismissed`.
    pub fn dismiss_open_user_inbox_items_by_ids(
        &self,
        ids: &[String],
        note: Option<&str>,
    ) -> Result<Vec<UserInboxItemRecord>, UserInboxError> {
        let unique_ids: Vec<&str> = {
            let mut seen = std::collections::HashSet::with_capacity(ids.len());
            ids.iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty() && seen.insert(*s))
                .collect()
        };
        if unique_ids.is_empty() {
            return Ok(Vec::new());
        }

        let note = normalize_opt(note);
        let now = Utc::now().to_rfc3339();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin user_inbox batch dismiss tx: {e}")))?;

        let mut dismissed = Vec::new();
        for id in unique_ids {
            let updated = tx
                .execute(
                    "UPDATE user_inbox_items
                     SET status = 'dismissed',
                         resolution_note = COALESCE(resolution_note, ?1),
                         resolved_at = ?2,
                         updated_at = ?3
                     WHERE id = ?4 AND status = 'open'",
                    params![note, now, now, id],
                )
                .map_err(|e| {
                    AgentError::Storage(format!("batch dismiss user_inbox item: {e}"))
                })?;
            if updated > 0 {
                if let Some(rec) = get_by_id_conn(&tx, id)? {
                    dismissed.push(rec);
                }
            }
        }

        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit user_inbox batch dismiss: {e}")))?;
        Ok(dismissed)
    }

    /// Auto-dismisses any still-open transient `approval:*` or `question:*` user inbox items
    /// belonging to `session_id` (e.g. when a turn ends or is interrupted without emitting
    /// `ApprovalResolved`/`QuestionAnswered`). Returns the newly dismissed records so callers
    /// can broadcast `UserInboxUpdated`. Never touches normal user inbox items.
    pub fn dismiss_open_transient_user_inbox_items_for_session(
        &self,
        session_id: &str,
        note: Option<&str>,
    ) -> Result<Vec<UserInboxItemRecord>, UserInboxError> {
        let trimmed = session_id.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let note = normalize_opt(note);
        let now = Utc::now().to_rfc3339();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn).map_err(|e| {
            AgentError::Storage(format!(
                "begin user_inbox session transient cleanup tx: {e}"
            ))
        })?;

        let ids: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id FROM user_inbox_items
                     WHERE status = 'open'
                       AND session_id = ?1
                       AND (dedup_key GLOB 'approval:*' OR dedup_key GLOB 'question:*')",
                )
                .map_err(|e| {
                    AgentError::Storage(format!("prepare session transient cleanup lookup: {e}"))
                })?;
            let rows = stmt
                .query_map(params![trimmed], |row| row.get::<_, String>(0))
                .map_err(|e| {
                    AgentError::Storage(format!("query session transient cleanup lookup: {e}"))
                })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| {
                    AgentError::Storage(format!("read session transient cleanup id: {e}"))
                })?);
            }
            out
        };

        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut dismissed = Vec::with_capacity(ids.len());
        for id in &ids {
            tx.execute(
                "UPDATE user_inbox_items
                 SET status = 'dismissed',
                     resolution_note = COALESCE(resolution_note, ?1),
                     resolved_at = ?2,
                     updated_at = ?3
                 WHERE id = ?4",
                params![note, now, now, id],
            )
            .map_err(|e| {
                AgentError::Storage(format!("dismiss transient user_inbox item: {e}"))
            })?;
            if let Some(rec) = get_by_id_conn(&tx, id)? {
                dismissed.push(rec);
            }
        }

        tx.commit().map_err(|e| {
            AgentError::Storage(format!(
                "commit user_inbox session transient cleanup: {e}"
            ))
        })?;
        Ok(dismissed)
    }

    /// Auto-dismisses any stale `open` user inbox items whose `dedup_key` starts with
    /// `approval:` or `question:` (used on server startup because in-memory approval and
    /// question brokers do not persist across restarts). Never touches normal user inbox items.
    pub fn dismiss_open_approval_user_inbox_items(
        &self,
        note: Option<&str>,
    ) -> Result<usize, UserInboxError> {
        let note = normalize_opt(note);
        let now = Utc::now().to_rfc3339();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn).map_err(|e| {
            AgentError::Storage(format!("begin user_inbox startup interactive cleanup tx: {e}"))
        })?;
        let count = tx
            .execute(
                "UPDATE user_inbox_items
                 SET status = 'dismissed',
                     resolution_note = COALESCE(resolution_note, ?1),
                     resolved_at = ?2,
                     updated_at = ?3
                 WHERE status = 'open'
                   AND (dedup_key GLOB 'approval:*' OR dedup_key GLOB 'question:*')",
                params![note, now, now],
            )
            .map_err(|e| {
                AgentError::Storage(format!("dismiss open interactive user_inbox items: {e}"))
            })?;
        tx.commit().map_err(|e| {
            AgentError::Storage(format!("commit user_inbox startup interactive cleanup: {e}"))
        })?;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;
    use horsie_core::ThinkingLevel;

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_store(name: &str) -> (TempDir, Arc<SessionStore>) {
        let dir = std::env::temp_dir().join(format!("ti-user-inbox-{name}-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir).unwrap();
        (TempDir(dir), store)
    }

    #[test]
    fn upsert_dedup_sorting_resolve_reopen_and_auto_resolve() {
        let (_dir, store) = temp_store("crud");
        let space_a = store.create_space("Alpha").unwrap();
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
            .unwrap();
        let space_b = store.create_space("Beta").unwrap();

        // Upsert with dedup_key creates an open item enriched with space name & icon
        let first = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space_a.id.clone(),
                bot_id: Some(bot_a.id.clone()),
                session_id: Some(bot_a.session_id.clone()),
                title: "Approve release".to_string(),
                summary: "v1.0 ready".to_string(),
                kind: UserInboxKind::Approval,
                urgency: UserInboxUrgency::Normal,
                link: Some("ti://page/page-1".to_string()),
                dedup_key: Some("release-v1".to_string()),
            })
            .unwrap();
        assert_eq!(first.status, UserInboxStatus::Open);
        assert_eq!(first.space_name.as_deref(), Some("Alpha"));
        assert_eq!(first.space_icon.as_deref(), Some(bot_a.icon.as_str()));

        // Re-upserting with same (space_id, dedup_key) while open updates in place
        let updated = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space_a.id.clone(),
                bot_id: None,
                session_id: None,
                title: "Approve release v1.0.1".to_string(),
                summary: "Updated checklist".to_string(),
                kind: UserInboxKind::Approval,
                urgency: UserInboxUrgency::High,
                link: None,
                dedup_key: Some("release-v1".to_string()),
            })
            .unwrap();
        assert_eq!(updated.id, first.id);
        assert_eq!(updated.title, "Approve release v1.0.1");
        assert_eq!(updated.urgency, UserInboxUrgency::High);
        assert_eq!(updated.link.as_deref(), Some("ti://page/page-1"));
        assert_eq!(updated.bot_id.as_deref(), Some(bot_a.id.as_str()));

        // Same dedup_key in another space creates a separate item
        let urgent_b = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space_b.id.clone(),
                bot_id: None,
                session_id: None,
                title: "Rotate API key".to_string(),
                summary: "Expired".to_string(),
                kind: UserInboxKind::Credentials,
                urgency: UserInboxUrgency::Urgent,
                link: None,
                dedup_key: Some("release-v1".to_string()),
            })
            .unwrap();
        assert_ne!(urgent_b.id, first.id);

        let low_a = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space_a.id.clone(),
                bot_id: Some(bot_a.id.clone()),
                session_id: None,
                title: "Low priority review".to_string(),
                summary: "".to_string(),
                kind: UserInboxKind::Review,
                urgency: UserInboxUrgency::Low,
                link: None,
                dedup_key: None,
            })
            .unwrap();

        // Urgency DESC ordering: Urgent -> High -> Low
        let open = store
            .list_user_inbox_items(Some(UserInboxStatus::Open), None, None, None)
            .unwrap();
        assert_eq!(open.len(), 3);
        assert_eq!(open[0].id, urgent_b.id);
        assert_eq!(open[1].id, first.id);
        assert_eq!(open[2].id, low_a.id);
        assert_eq!(store.count_open_user_inbox_items(None).unwrap(), 3);
        assert_eq!(
            store.count_open_user_inbox_items(Some(&space_a.id)).unwrap(),
            2
        );

        // Auto-resolve by link
        let auto = store
            .auto_resolve_user_inbox_items_by_link("ti://page/page-1", Some("Page submitted"))
            .unwrap();
        assert_eq!(auto.len(), 1);
        assert_eq!(auto[0].id, first.id);
        assert_eq!(auto[0].status, UserInboxStatus::Done);
        assert_eq!(auto[0].resolution_note.as_deref(), Some("Page submitted"));
        assert_eq!(store.count_open_user_inbox_items(None).unwrap(), 2);

        // Reopen restores open status and clears resolution_note/resolved_at
        let reopened = store.reopen_user_inbox_item(&first.id, None).unwrap();
        assert_eq!(reopened.status, UserInboxStatus::Open);
        assert!(reopened.resolution_note.is_none());
        assert!(reopened.resolved_at.is_none());
        assert_eq!(store.count_open_user_inbox_items(None).unwrap(), 3);

        // Resolve as dismissed with note
        let dismissed = store
            .resolve_user_inbox_item(
                &low_a.id,
                Some(&space_a.id),
                UserInboxStatus::Dismissed,
                Some("Not needed"),
            )
            .unwrap();
        assert_eq!(dismissed.status, UserInboxStatus::Dismissed);
        assert_eq!(dismissed.resolution_note.as_deref(), Some("Not needed"));
        assert!(dismissed.resolved_at.is_some());

        // Cross-space update/resolve rejected
        assert!(matches!(
            store.resolve_user_inbox_item(
                &urgent_b.id,
                Some(&space_a.id),
                UserInboxStatus::Done,
                None,
            ),
            Err(UserInboxError::NotFound(_))
        ));
    }

    #[test]
    fn dismiss_by_dedup_key_and_startup_approval_cleanup() {
        let (_dir, store) = temp_store("approval-cleanup");
        let space = store.create_space("Dev").unwrap();

        let normal = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: None,
                title: "Review PR".to_string(),
                summary: "Needs human look".to_string(),
                kind: UserInboxKind::Review,
                urgency: UserInboxUrgency::Normal,
                link: Some("horsie://page/p1".to_string()),
                dedup_key: Some("pr:42".to_string()),
            })
            .unwrap();

        let appr_1 = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-1".to_string()),
                title: "Approval needed: bash".to_string(),
                summary: "ls -la".to_string(),
                kind: UserInboxKind::Approval,
                urgency: UserInboxUrgency::High,
                link: Some("horsie://session/sess-1".to_string()),
                dedup_key: Some("approval:req-1".to_string()),
            })
            .unwrap();

        let appr_2 = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-2".to_string()),
                title: "Approval needed: write_file".to_string(),
                summary: "Cargo.toml".to_string(),
                kind: UserInboxKind::Approval,
                urgency: UserInboxUrgency::High,
                link: Some("horsie://session/sess-2".to_string()),
                dedup_key: Some("approval:req-2".to_string()),
            })
            .unwrap();

        let quest_1 = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-3".to_string()),
                title: "Question: Pick strategy".to_string(),
                summary: "Which approach?".to_string(),
                kind: UserInboxKind::Decision,
                urgency: UserInboxUrgency::High,
                link: Some("horsie://session/sess-3".to_string()),
                dedup_key: Some("question:q-1".to_string()),
            })
            .unwrap();

        let dismissed = store
            .dismiss_user_inbox_by_dedup_key("approval:req-1", Some("Approval resolved"))
            .unwrap();
        assert_eq!(dismissed.len(), 1);
        assert_eq!(dismissed[0].id, appr_1.id);
        assert_eq!(dismissed[0].status, UserInboxStatus::Dismissed);
        assert_eq!(
            dismissed[0].resolution_note.as_deref(),
            Some("Approval resolved")
        );
        assert!(dismissed[0].resolved_at.is_some());

        // Calling again on an already-dismissed key is a no-op
        assert!(
            store
                .dismiss_user_inbox_by_dedup_key("approval:req-1", Some("Again"))
                .unwrap()
                .is_empty()
        );

        // Normal item, appr_2, and quest_1 are still open
        assert_eq!(store.count_open_user_inbox_items(None).unwrap(), 3);

        // Startup cleanup dismisses open approval:* and question:* items
        let cleaned = store
            .dismiss_open_approval_user_inbox_items(Some("Expired on server restart"))
            .unwrap();
        assert_eq!(cleaned, 2);

        let appr_2_after = store.get_user_inbox_item(&appr_2.id).unwrap().unwrap();
        assert_eq!(appr_2_after.status, UserInboxStatus::Dismissed);
        assert_eq!(
            appr_2_after.resolution_note.as_deref(),
            Some("Expired on server restart")
        );

        let quest_1_after = store.get_user_inbox_item(&quest_1.id).unwrap().unwrap();
        assert_eq!(quest_1_after.status, UserInboxStatus::Dismissed);
        assert_eq!(
            quest_1_after.resolution_note.as_deref(),
            Some("Expired on server restart")
        );

        let normal_after = store.get_user_inbox_item(&normal.id).unwrap().unwrap();
        assert_eq!(normal_after.status, UserInboxStatus::Open);
        assert!(normal_after.resolved_at.is_none());
        assert_eq!(store.count_open_user_inbox_items(None).unwrap(), 1);
    }

    #[test]
    fn dismiss_open_transient_for_session_scopes_to_session_and_kind() {
        let (_dir, store) = temp_store("session-transient-cleanup");
        let space = store.create_space("Dev").unwrap();

        let sess_a_appr = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-a".to_string()),
                title: "Approval needed".to_string(),
                summary: "Run bash".to_string(),
                kind: UserInboxKind::Approval,
                urgency: UserInboxUrgency::Urgent,
                link: Some("horsie://session/sess-a".to_string()),
                dedup_key: Some("approval:a-1".to_string()),
            })
            .unwrap();
        let sess_a_q = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-a".to_string()),
                title: "Question".to_string(),
                summary: "Pick one".to_string(),
                kind: UserInboxKind::Decision,
                urgency: UserInboxUrgency::High,
                link: Some("horsie://session/sess-a".to_string()),
                dedup_key: Some("question:a-2".to_string()),
            })
            .unwrap();
        let sess_a_normal = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-a".to_string()),
                title: "Follow up on PR".to_string(),
                summary: "Normal item".to_string(),
                kind: UserInboxKind::Review,
                urgency: UserInboxUrgency::Normal,
                link: None,
                dedup_key: Some("pr:99".to_string()),
            })
            .unwrap();
        let sess_b_q = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-b".to_string()),
                title: "Other session question".to_string(),
                summary: "Keep open".to_string(),
                kind: UserInboxKind::Decision,
                urgency: UserInboxUrgency::High,
                link: Some("horsie://session/sess-b".to_string()),
                dedup_key: Some("question:b-1".to_string()),
            })
            .unwrap();

        let dismissed = store
            .dismiss_open_transient_user_inbox_items_for_session(
                "sess-a",
                Some("Session turn ended"),
            )
            .unwrap();
        assert_eq!(dismissed.len(), 2);
        for rec in &dismissed {
            assert_eq!(rec.status, UserInboxStatus::Dismissed);
            assert_eq!(rec.resolution_note.as_deref(), Some("Session turn ended"));
            assert!(rec.resolved_at.is_some());
        }

        // Idempotent on second call
        assert!(
            store
                .dismiss_open_transient_user_inbox_items_for_session(
                    "sess-a",
                    Some("Session turn ended"),
                )
                .unwrap()
                .is_empty()
        );
        // Empty session_id is a no-op
        assert!(
            store
                .dismiss_open_transient_user_inbox_items_for_session("   ", Some("x"))
                .unwrap()
                .is_empty()
        );

        assert_eq!(
            store
                .get_user_inbox_item(&sess_a_appr.id)
                .unwrap()
                .unwrap()
                .status,
            UserInboxStatus::Dismissed
        );
        assert_eq!(
            store
                .get_user_inbox_item(&sess_a_q.id)
                .unwrap()
                .unwrap()
                .status,
            UserInboxStatus::Dismissed
        );
        assert_eq!(
            store
                .get_user_inbox_item(&sess_a_normal.id)
                .unwrap()
                .unwrap()
                .status,
            UserInboxStatus::Open
        );
        assert_eq!(
            store
                .get_user_inbox_item(&sess_b_q.id)
                .unwrap()
                .unwrap()
                .status,
            UserInboxStatus::Open
        );
    }

    #[test]
    fn transient_prefix_matching_is_case_sensitive_and_batch_dismiss_by_ids_works() {
        let (_dir, store) = temp_store("transient-glob-batch");
        let space = store.create_space("GlobSpace").unwrap();

        let exact_appr = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-1".to_string()),
                title: "Exact approval".to_string(),
                summary: "Transient".to_string(),
                kind: UserInboxKind::Approval,
                urgency: UserInboxUrgency::Urgent,
                link: None,
                dedup_key: Some("approval:abc".to_string()),
            })
            .unwrap();
        let exact_q = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-1".to_string()),
                title: "Exact question".to_string(),
                summary: "Transient".to_string(),
                kind: UserInboxKind::Decision,
                urgency: UserInboxUrgency::High,
                link: None,
                dedup_key: Some("question:xyz".to_string()),
            })
            .unwrap();
        let upper_appr = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-1".to_string()),
                title: "Capitalized Approval key".to_string(),
                summary: "Must not match case-sensitive GLOB".to_string(),
                kind: UserInboxKind::Approval,
                urgency: UserInboxUrgency::Normal,
                link: None,
                dedup_key: Some("Approval:deploy-prod".to_string()),
            })
            .unwrap();
        let upper_q = store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some("sess-1".to_string()),
                title: "Capitalized Question key".to_string(),
                summary: "Must not match case-sensitive GLOB".to_string(),
                kind: UserInboxKind::Decision,
                urgency: UserInboxUrgency::Normal,
                link: None,
                dedup_key: Some("QUESTION:api-design".to_string()),
            })
            .unwrap();

        // list_open_transient_user_inbox_items only returns exact lowercase approval:/question:
        let transients = store
            .list_open_transient_user_inbox_items(Some(&space.id))
            .unwrap();
        assert_eq!(transients.len(), 2);
        let transient_ids: Vec<String> = transients.into_iter().map(|(id, _)| id).collect();
        assert!(transient_ids.contains(&exact_appr.id));
        assert!(transient_ids.contains(&exact_q.id));

        // Batch dismiss by IDs transitions both in a single tx and is idempotent.
        let dismissed = store
            .dismiss_open_user_inbox_items_by_ids(
                &[exact_appr.id.clone(), exact_q.id.clone(), exact_appr.id.clone()],
                Some("No longer pending"),
            )
            .unwrap();
        assert_eq!(dismissed.len(), 2);
        assert!(
            store
                .dismiss_open_user_inbox_items_by_ids(
                    &[exact_appr.id.clone(), exact_q.id.clone()],
                    Some("No longer pending"),
                )
                .unwrap()
                .is_empty()
        );

        // Session cleanup and startup cleanup must NOT touch capitalized legacy keys.
        assert!(
            store
                .dismiss_open_transient_user_inbox_items_for_session("sess-1", Some("Turn ended"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .dismiss_open_approval_user_inbox_items(Some("Restart"))
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .get_user_inbox_item(&upper_appr.id)
                .unwrap()
                .unwrap()
                .status,
            UserInboxStatus::Open
        );
        assert_eq!(
            store
                .get_user_inbox_item(&upper_q.id)
                .unwrap()
                .unwrap()
                .status,
            UserInboxStatus::Open
        );

        // Reserved prefix check is case-insensitive for tool validation.
        assert!(is_reserved_transient_dedup_key("approval:1"));
        assert!(is_reserved_transient_dedup_key("question:1"));
        assert!(is_reserved_transient_dedup_key("Approval:deploy"));
        assert!(is_reserved_transient_dedup_key("  QUESTION:design  "));
        assert!(!is_reserved_transient_dedup_key("deploy-approval:prod"));
        assert!(!is_reserved_transient_dedup_key("decision:api"));
    }

    #[test]
    fn open_dedup_unique_migration_resolves_existing_duplicates_and_enforces_uniqueness() {
        let dir = std::env::temp_dir().join(format!("ti-user-inbox-dedup-mig-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = TempDir(dir.clone());
        let space_id = {
            let store = SessionStore::open(&dir).unwrap();
            store.create_space("Alpha").unwrap().id
        };

        // Simulate a database from before the migration that already holds duplicate open rows.
        {
            let conn = Connection::open(horsie_core::resolve_db_path(&dir)).unwrap();
            conn.execute_batch(&format!(
                "DROP INDEX idx_user_inbox_open_dedup;
                 DELETE FROM migrations WHERE name = '{USER_INBOX_OPEN_DEDUP_UNIQUE_MIGRATION}';"
            ))
            .unwrap();
            let insert = |id: &str, key: Option<&str>, status: &str, updated_at: &str| {
                conn.execute(
                    "INSERT INTO user_inbox_items
                     (id, space_id, title, status, dedup_key, created_at, updated_at)
                     VALUES (?1, ?2, ?1, ?3, ?4, ?5, ?5)",
                    params![id, &space_id, status, key, updated_at],
                )
                .unwrap();
            };
            insert("old", Some("pr:1"), "open", "2026-01-01T00:00:00+00:00");
            insert("newest", Some("pr:1"), "open", "2026-01-03T00:00:00+00:00");
            insert("middle", Some("pr:1"), "open", "2026-01-02T00:00:00+00:00");
            insert("done", Some("pr:1"), "done", "2026-01-04T00:00:00+00:00");
            insert("tie-a", Some("pr:2"), "open", "2026-01-01T00:00:00+00:00");
            insert("tie-b", Some("pr:2"), "open", "2026-01-01T00:00:00+00:00");
            insert("nokey-1", None, "open", "2026-01-01T00:00:00+00:00");
            insert("nokey-2", None, "open", "2026-01-01T00:00:00+00:00");
        }

        // Reopening runs the migration: it must succeed despite the duplicates.
        let store = SessionStore::open(&dir).unwrap();
        let status = |id: &str| store.get_user_inbox_item(id).unwrap().unwrap().status;
        assert_eq!(status("newest"), UserInboxStatus::Open);
        assert_eq!(status("old"), UserInboxStatus::Dismissed);
        assert_eq!(status("middle"), UserInboxStatus::Dismissed);
        assert_eq!(status("done"), UserInboxStatus::Done);
        assert_eq!(status("tie-b"), UserInboxStatus::Open, "ties keep the later insert");
        assert_eq!(status("tie-a"), UserInboxStatus::Dismissed);
        assert_eq!(status("nokey-1"), UserInboxStatus::Open);
        assert_eq!(status("nokey-2"), UserInboxStatus::Open);
        let dismissed = store.get_user_inbox_item("old").unwrap().unwrap();
        assert!(
            dismissed
                .resolution_note
                .as_deref()
                .is_some_and(|n| n.contains("duplicate"))
        );

        // The database itself now rejects a second open row for the same key...
        {
            let conn = Connection::open(horsie_core::resolve_db_path(&dir)).unwrap();
            let dup = conn.execute(
                "INSERT INTO user_inbox_items
                 (id, space_id, title, status, dedup_key, created_at, updated_at)
                 VALUES ('dup', ?1, 'dup', 'open', 'pr:1', 'x', 'x')",
                params![&space_id],
            );
            assert!(dup.is_err(), "unique index must reject duplicate open dedup keys");
        }

        // ...and reopening a resolved copy while another is open is refused cleanly.
        let err = store.reopen_user_inbox_item("old", None).unwrap_err();
        assert!(matches!(err, UserInboxError::Invalid(_)), "got {err:?}");
        store
            .resolve_user_inbox_item("newest", None, UserInboxStatus::Done, None)
            .unwrap();
        assert_eq!(
            store.reopen_user_inbox_item("old", None).unwrap().status,
            UserInboxStatus::Open
        );
    }
}
