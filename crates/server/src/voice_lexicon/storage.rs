//! Isolated SQLite storage for the opt-in `voice_lexicon` module (#HorsieDev/265).
//!
//! Owns three derived tables (`voice_lexicon_state`, `voice_lexicon_terms`,
//! `voice_lexicon_confusions`) created via an idempotent migration and never
//! mutates core Horsie tables (`spaces`, `sessions`, `issues`).

use chrono::{DateTime, Utc};
use horsie_core::{AgentError, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Scope identifier for global terms and confusions.
pub const GLOBAL_SCOPE: &str = "global";

/// Maximum stored derived terms retained per scope to bound database growth.
pub const MAX_STORED_TERMS_PER_SCOPE: usize = 5_000;

/// Maximum total stored confusion pairs across all scopes.
pub const MAX_STORED_CONFUSIONS: usize = 1_000;

/// Maximum character length for `heard` / `intended` confusion strings.
pub const MAX_CONFUSION_TEXT_CHARS: usize = 128;

/// Maximum UTF-8 byte length for `heard` / `intended` confusion strings.
pub const MAX_CONFUSION_TEXT_BYTES: usize = 512;

/// Exponential recency decay half-life in days.
pub const RECENCY_HALF_LIFE_DAYS: f64 = 14.0;

const VOICE_LEXICON_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS voice_lexicon_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    enabled INTEGER NOT NULL DEFAULT 0,
    extractor_version TEXT NOT NULL DEFAULT 'v1',
    doc_count INTEGER NOT NULL DEFAULT 0,
    cursor_json TEXT NOT NULL DEFAULT '{}',
    updated_at TEXT,
    last_error TEXT
);
INSERT OR IGNORE INTO voice_lexicon_state (id, enabled, extractor_version, doc_count, cursor_json)
VALUES (1, 0, 'v1', 0, '{}');

CREATE TABLE IF NOT EXISTS voice_lexicon_terms (
    scope TEXT NOT NULL,
    norm_term TEXT NOT NULL,
    display_term TEXT NOT NULL,
    tf REAL NOT NULL DEFAULT 0.0,
    df INTEGER NOT NULL DEFAULT 0,
    shape_boost REAL NOT NULL DEFAULT 1.0,
    pmi_boost REAL NOT NULL DEFAULT 1.0,
    score REAL NOT NULL DEFAULT 0.0,
    last_seen_at TEXT NOT NULL,
    source_kind TEXT NOT NULL DEFAULT 'message',
    PRIMARY KEY (scope, norm_term)
);
CREATE INDEX IF NOT EXISTS idx_voice_lexicon_terms_scope_score
    ON voice_lexicon_terms(scope, score DESC);

CREATE TABLE IF NOT EXISTS voice_lexicon_confusions (
    scope TEXT NOT NULL,
    heard_norm TEXT NOT NULL,
    intended_norm TEXT NOT NULL,
    heard TEXT NOT NULL,
    intended TEXT NOT NULL,
    count INTEGER NOT NULL DEFAULT 1,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope, heard_norm, intended_norm)
);
CREATE INDEX IF NOT EXISTS idx_voice_lexicon_confusions_scope_count
    ON voice_lexicon_confusions(scope, count DESC, updated_at DESC);
";

/// Formats a space scope key (`"space:<space_id>"`).
pub fn space_scope(space_id: &str) -> String {
    format!("space:{space_id}")
}

/// Per-session incremental cursor position in its JSONL transcript.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCursor {
    pub lines_read: usize,
    #[serde(default)]
    pub byte_offset: u64,
    #[serde(default)]
    pub message_count: usize,
    pub updated_at: String,
}

/// Incremental cursor persisted in `voice_lexicon_state.cursor_json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LexiconCursor {
    #[serde(default)]
    pub sessions: BTreeMap<String, SessionCursor>,
    /// Last seen `(space_id -> name)` so renamed/new spaces are re-indexed.
    #[serde(default)]
    pub spaces: BTreeMap<String, String>,
    /// Last seen `(issue_id -> updated_at)` so new/edited issues are indexed incrementally.
    #[serde(default)]
    pub issues: BTreeMap<String, String>,
}

/// Snapshot of `voice_lexicon_state`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexiconStateSnapshot {
    pub enabled: bool,
    pub extractor_version: String,
    pub doc_count: u64,
    pub cursor: LexiconCursor,
    pub updated_at: Option<String>,
    pub last_error: Option<String>,
}

/// Row stored in `voice_lexicon_terms`.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredTerm {
    pub scope: String,
    pub norm_term: String,
    pub display_term: String,
    pub tf: f64,
    pub df: u64,
    pub shape_boost: f64,
    pub pmi_boost: f64,
    pub score: f64,
    pub last_seen_at: String,
    pub source_kind: String,
}

/// Batch delta to merge into `voice_lexicon_terms`.
#[derive(Debug, Clone)]
pub struct TermDelta {
    pub scope: String,
    pub norm_term: String,
    pub display_term: String,
    pub tf_delta: f64,
    pub df_delta: u64,
    pub shape_boost: f64,
    pub pmi_boost: f64,
    pub last_seen_at: DateTime<Utc>,
    pub source_kind: &'static str,
}

/// Row stored in `voice_lexicon_confusions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredConfusion {
    pub scope: String,
    pub heard: String,
    pub intended: String,
    pub count: u64,
    pub updated_at: String,
}

/// Validation & state errors for `voice_lexicon` operations.
#[derive(Debug, thiserror::Error)]
pub enum VoiceLexiconError {
    #[error("voice lexicon is disabled")]
    Disabled,
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotFound(String),
    #[error(transparent)]
    Storage(#[from] AgentError),
}

/// Thread-safe SQLite store owning the `voice_lexicon_*` tables.
pub struct VoiceLexiconStore {
    db: Mutex<Connection>,
}

impl VoiceLexiconStore {
    /// Open (or initialize) the `voice_lexicon_*` tables in `data_dir`'s SQLite database.
    pub fn open_in_data_dir(data_dir: impl AsRef<Path>) -> Result<Arc<Self>> {
        let data_dir = data_dir.as_ref();
        std::fs::create_dir_all(data_dir)?;
        Self::open(horsie_core::resolve_db_path(data_dir))
    }

    /// Open (or initialize) the `voice_lexicon_*` tables at `db_path`.
    pub fn open(db_path: impl AsRef<Path>) -> Result<Arc<Self>> {
        let conn = Connection::open(db_path.as_ref())
            .map_err(|e| AgentError::Storage(format!("failed to open voice_lexicon sqlite db: {e}")))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;",
        )
        .map_err(|e| {
            AgentError::Storage(format!("failed to configure voice_lexicon sqlite pragmas: {e}"))
        })?;
        Self::init_schema(&conn)?;
        Ok(Arc::new(Self {
            db: Mutex::new(conn),
        }))
    }

    /// Open an isolated in-memory store (for unit tests).
    pub fn open_in_memory() -> Result<Arc<Self>> {
        let conn = Connection::open_in_memory().map_err(|e| {
            AgentError::Storage(format!("failed to open in-memory voice_lexicon db: {e}"))
        })?;
        Self::init_schema(&conn)?;
        Ok(Arc::new(Self {
            db: Mutex::new(conn),
        }))
    }

    fn init_schema(conn: &Connection) -> Result<()> {
        conn.execute_batch(VOICE_LEXICON_SCHEMA).map_err(|e| {
            AgentError::Storage(format!("failed to initialize voice_lexicon schema: {e}"))
        })?;
        Ok(())
    }

    fn lock_conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.db
            .lock()
            .map_err(|_| AgentError::Storage("voice_lexicon db mutex poisoned".to_string()))
    }

    fn write_tx<'a>(conn: &'a mut Connection) -> Result<Transaction<'a>> {
        conn.transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| AgentError::Storage(format!("failed to begin voice_lexicon tx: {e}")))
    }

    /// Returns the current `voice_lexicon_state` row.
    pub fn get_state(&self) -> Result<LexiconStateSnapshot> {
        let conn = self.lock_conn()?;
        Self::get_state_conn(&conn)
    }

    fn get_state_conn(conn: &Connection) -> Result<LexiconStateSnapshot> {
        let row = conn
            .query_row(
                "SELECT enabled, extractor_version, doc_count, cursor_json, updated_at, last_error
                 FROM voice_lexicon_state WHERE id = 1",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)? != 0,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?.max(0) as u64,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))
                },
            )
            .map_err(|e| AgentError::Storage(format!("failed to read voice_lexicon_state: {e}")))?;

        let cursor = serde_json::from_str::<LexiconCursor>(&row.3).unwrap_or_default();
        Ok(LexiconStateSnapshot {
            enabled: row.0,
            extractor_version: row.1,
            doc_count: row.2,
            cursor,
            updated_at: row.4,
            last_error: row.5,
        })
    }

    /// Returns whether `voice_lexicon` is currently enabled.
    pub fn is_enabled(&self) -> Result<bool> {
        Ok(self.get_state()?.enabled)
    }

    /// Persists the `enabled` flag and returns the updated state snapshot.
    pub fn set_enabled(&self, enabled: bool) -> Result<LexiconStateSnapshot> {
        let mut conn = self.lock_conn()?;
        let tx = Self::write_tx(&mut conn)?;
        tx.execute(
            "UPDATE voice_lexicon_state SET enabled = ?1 WHERE id = 1",
            params![if enabled { 1 } else { 0 }],
        )
        .map_err(|e| AgentError::Storage(format!("failed to update voice_lexicon enabled: {e}")))?;
        let snapshot = Self::get_state_conn(&tx)?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("failed to commit set_enabled: {e}")))?;
        Ok(snapshot)
    }

    /// Total distinct stored term rows and confusion rows.
    pub fn counts(&self) -> Result<(u64, u64)> {
        let conn = self.lock_conn()?;
        let term_count: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT norm_term) FROM voice_lexicon_terms",
                [],
                |r| r.get(0),
            )
            .map_err(|e| AgentError::Storage(format!("failed to count voice_lexicon_terms: {e}")))?;
        let confusion_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM voice_lexicon_confusions", [], |r| {
                r.get(0)
            })
            .map_err(|e| {
                AgentError::Storage(format!("failed to count voice_lexicon_confusions: {e}"))
            })?;
        Ok((term_count.max(0) as u64, confusion_count.max(0) as u64))
    }

    /// Applies an incremental batch of term deltas, advances the cursor & doc count,
    /// recomputes TF-IDF * recency * boost scores, and prunes each scope to its cap.
    pub fn apply_incremental_batch(
        &self,
        extractor_version: &str,
        new_doc_count: u64,
        deltas: &[TermDelta],
        new_cursor: &LexiconCursor,
        now: DateTime<Utc>,
    ) -> Result<LexiconStateSnapshot> {
        let mut conn = self.lock_conn()?;
        let tx = Self::write_tx(&mut conn)?;

        let prev_state = Self::get_state_conn(&tx)?;
        if !prev_state.enabled {
            // Respect a concurrent disable that raced with the analyzer pass.
            return Ok(prev_state);
        }

        let new_total_docs = prev_state.doc_count.saturating_add(new_doc_count);
        let idf_docs = new_total_docs.max(1);
        let now_str = now.to_rfc3339();
        let cursor_json = serde_json::to_string(new_cursor).map_err(|e| {
            AgentError::Storage(format!("failed to serialize voice_lexicon cursor: {e}"))
        })?;

        let mut touched_scopes = std::collections::HashSet::new();

        for delta in deltas {
            if delta.norm_term.is_empty() || delta.tf_delta <= 0.0 {
                continue;
            }
            touched_scopes.insert(delta.scope.clone());
            let seen_str = delta.last_seen_at.to_rfc3339();

            let existing: Option<(String, f64, i64, f64, f64, String, String)> = tx
                .query_row(
                    "SELECT display_term, tf, df, shape_boost, pmi_boost, last_seen_at, source_kind
                     FROM voice_lexicon_terms
                     WHERE scope = ?1 AND norm_term = ?2",
                    params![delta.scope, delta.norm_term],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| {
                    AgentError::Storage(format!("failed to read voice_lexicon_terms row: {e}"))
                })?;

            if let Some((
                prev_display,
                prev_tf,
                prev_df,
                prev_shape,
                prev_pmi,
                prev_seen,
                prev_source,
            )) = existing
            {
                let merged_tf = prev_tf + delta.tf_delta;
                let merged_df = (prev_df.max(0) as u64).saturating_add(delta.df_delta.max(1));
                let merged_shape = prev_shape.max(delta.shape_boost);
                let merged_pmi = prev_pmi.max(delta.pmi_boost);
                let merged_display = prefer_display_term(&prev_display, &delta.display_term);
                let merged_seen = if seen_str > prev_seen {
                    seen_str
                } else {
                    prev_seen
                };
                let merged_source = prefer_source_kind(&prev_source, delta.source_kind);
                let score = compute_term_score(
                    merged_tf,
                    merged_df,
                    idf_docs,
                    merged_shape,
                    merged_pmi,
                    &merged_seen,
                    now,
                );
                tx.execute(
                    "UPDATE voice_lexicon_terms
                     SET display_term = ?1, tf = ?2, df = ?3, shape_boost = ?4, pmi_boost = ?5,
                         score = ?6, last_seen_at = ?7, source_kind = ?8
                     WHERE scope = ?9 AND norm_term = ?10",
                    params![
                        merged_display,
                        merged_tf,
                        merged_df as i64,
                        merged_shape,
                        merged_pmi,
                        score,
                        merged_seen,
                        merged_source,
                        delta.scope,
                        delta.norm_term,
                    ],
                )
                .map_err(|e| {
                    AgentError::Storage(format!("failed to update voice_lexicon_terms row: {e}"))
                })?;
            } else {
                let df = delta.df_delta.max(1);
                let score = compute_term_score(
                    delta.tf_delta,
                    df,
                    idf_docs,
                    delta.shape_boost,
                    delta.pmi_boost,
                    &seen_str,
                    now,
                );
                tx.execute(
                    "INSERT INTO voice_lexicon_terms
                     (scope, norm_term, display_term, tf, df, shape_boost, pmi_boost, score, last_seen_at, source_kind)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        delta.scope,
                        delta.norm_term,
                        delta.display_term,
                        delta.tf_delta,
                        df as i64,
                        delta.shape_boost,
                        delta.pmi_boost,
                        score,
                        seen_str,
                        delta.source_kind,
                    ],
                )
                .map_err(|e| {
                    AgentError::Storage(format!("failed to insert voice_lexicon_terms row: {e}"))
                })?;
            }
        }

        // Prune touched scopes to MAX_STORED_TERMS_PER_SCOPE by score DESC.
        for scope in touched_scopes {
            tx.execute(
                "DELETE FROM voice_lexicon_terms
                 WHERE scope = ?1 AND norm_term NOT IN (
                     SELECT norm_term FROM voice_lexicon_terms
                     WHERE scope = ?1
                     ORDER BY score DESC, norm_term ASC
                     LIMIT ?2
                 )",
                params![scope, MAX_STORED_TERMS_PER_SCOPE as i64],
            )
            .map_err(|e| {
                AgentError::Storage(format!("failed to prune voice_lexicon_terms: {e}"))
            })?;
        }

        tx.execute(
            "UPDATE voice_lexicon_state
             SET extractor_version = ?1, doc_count = ?2, cursor_json = ?3,
                 updated_at = ?4, last_error = NULL
             WHERE id = 1",
            params![extractor_version, new_total_docs as i64, cursor_json, now_str],
        )
        .map_err(|e| AgentError::Storage(format!("failed to update voice_lexicon_state: {e}")))?;

        let snapshot = Self::get_state_conn(&tx)?;
        tx.commit().map_err(|e| {
            AgentError::Storage(format!("failed to commit voice_lexicon batch: {e}"))
        })?;
        Ok(snapshot)
    }

    /// Queries top terms for a given scope, ordered by score descending.
    pub fn list_top_terms(&self, scope: &str, limit: usize) -> Result<Vec<StoredTerm>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT scope, norm_term, display_term, tf, df, shape_boost, pmi_boost,
                        score, last_seen_at, source_kind
                 FROM voice_lexicon_terms
                 WHERE scope = ?1
                 ORDER BY score DESC, norm_term ASC
                 LIMIT ?2",
            )
            .map_err(|e| AgentError::Storage(format!("failed to prepare list_top_terms: {e}")))?;

        let rows = stmt
            .query_map(params![scope, limit as i64], |r| {
                Ok(StoredTerm {
                    scope: r.get(0)?,
                    norm_term: r.get(1)?,
                    display_term: r.get(2)?,
                    tf: r.get(3)?,
                    df: r.get::<_, i64>(4)?.max(0) as u64,
                    shape_boost: r.get(5)?,
                    pmi_boost: r.get(6)?,
                    score: r.get(7)?,
                    last_seen_at: r.get(8)?,
                    source_kind: r.get(9)?,
                })
            })
            .map_err(|e| AgentError::Storage(format!("failed to query list_top_terms: {e}")))?;

        let mut out = Vec::new();
        for row in rows {
            out.push(
                row.map_err(|e| AgentError::Storage(format!("failed to decode term row: {e}")))?,
            );
        }
        Ok(out)
    }

    /// Records or increments a user confusion pair (`heard -> intended`).
    ///
    /// Rejects writes with [`VoiceLexiconError::Disabled`] when disabled, validates
    /// bounds/content, and caps total stored pairs at [`MAX_STORED_CONFUSIONS`].
    pub fn record_confusion(
        &self,
        heard: &str,
        intended: &str,
        space_id: Option<&str>,
    ) -> std::result::Result<StoredConfusion, VoiceLexiconError> {
        let heard = validate_confusion_field("heard", heard)?;
        let intended = validate_confusion_field("intended", intended)?;
        let heard_norm = heard.to_lowercase();
        let intended_norm = intended.to_lowercase();
        if heard_norm == intended_norm {
            return Err(VoiceLexiconError::Invalid(
                "heard and intended must differ".to_string(),
            ));
        }

        let scope = match space_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(sid) => {
                if sid.len() > 128 || sid.chars().any(|c| c.is_control()) {
                    return Err(VoiceLexiconError::Invalid("invalid space_id".to_string()));
                }
                space_scope(sid)
            }
            None => GLOBAL_SCOPE.to_string(),
        };

        let mut conn = self.lock_conn()?;
        let tx = Self::write_tx(&mut conn)?;

        let state = Self::get_state_conn(&tx)?;
        if !state.enabled {
            return Err(VoiceLexiconError::Disabled);
        }

        let now_str = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO voice_lexicon_confusions
             (scope, heard_norm, intended_norm, heard, intended, count, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)
             ON CONFLICT(scope, heard_norm, intended_norm) DO UPDATE SET
                 heard = excluded.heard,
                 intended = excluded.intended,
                 count = voice_lexicon_confusions.count + 1,
                 updated_at = excluded.updated_at",
            params![scope, heard_norm, intended_norm, heard, intended, now_str],
        )
        .map_err(|e| AgentError::Storage(format!("failed to upsert voice_lexicon_confusions: {e}")))?;

        // Enforce global cap on total stored confusion pairs while never evicting the
        // newly upserted row (prevents QueryReturnedNoRows when 1,000 existing rows have count >= 2).
        tx.execute(
            "DELETE FROM voice_lexicon_confusions
             WHERE NOT (scope = ?1 AND heard_norm = ?2 AND intended_norm = ?3)
               AND rowid NOT IN (
                   SELECT rowid FROM voice_lexicon_confusions
                   WHERE NOT (scope = ?1 AND heard_norm = ?2 AND intended_norm = ?3)
                   ORDER BY count DESC, updated_at DESC
                   LIMIT ?4
               )",
            params![
                scope,
                heard_norm,
                intended_norm,
                (MAX_STORED_CONFUSIONS.saturating_sub(1)) as i64
            ],
        )
        .map_err(|e| AgentError::Storage(format!("failed to prune voice_lexicon_confusions: {e}")))?;

        let record = tx
            .query_row(
                "SELECT scope, heard, intended, count, updated_at
                 FROM voice_lexicon_confusions
                 WHERE scope = ?1 AND heard_norm = ?2 AND intended_norm = ?3",
                params![scope, heard_norm, intended_norm],
                |r| {
                    Ok(StoredConfusion {
                        scope: r.get(0)?,
                        heard: r.get(1)?,
                        intended: r.get(2)?,
                        count: r.get::<_, i64>(3)?.max(0) as u64,
                        updated_at: r.get(4)?,
                    })
                },
            )
            .map_err(|e| AgentError::Storage(format!("failed to read saved confusion: {e}")))?;

        tx.commit().map_err(|e| {
            AgentError::Storage(format!("failed to commit record_confusion: {e}"))
        })?;
        Ok(record)
    }

    /// Lists stored confusions matching `space_id` (if given) plus global confusions,
    /// deduplicating by `(heard_norm, intended_norm)` and summing counts.
    pub fn list_confusions(&self, space_id: Option<&str>, limit: usize) -> Result<Vec<StoredConfusion>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.lock_conn()?;
        let space_scope_key = space_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(space_scope);

        let mut stmt = if space_scope_key.is_some() {
            conn.prepare(
                "SELECT scope, heard, intended, count, updated_at
                 FROM voice_lexicon_confusions
                 WHERE scope = ?1 OR scope = ?2
                 ORDER BY count DESC, updated_at DESC",
            )
        } else {
            conn.prepare(
                "SELECT scope, heard, intended, count, updated_at
                 FROM voice_lexicon_confusions
                 ORDER BY count DESC, updated_at DESC",
            )
        }
        .map_err(|e| AgentError::Storage(format!("failed to prepare list_confusions: {e}")))?;

        let mut raw = Vec::new();
        if let Some(ref s_scope) = space_scope_key {
            let rows = stmt
                .query_map(params![s_scope, GLOBAL_SCOPE], |r| {
                    Ok(StoredConfusion {
                        scope: r.get(0)?,
                        heard: r.get(1)?,
                        intended: r.get(2)?,
                        count: r.get::<_, i64>(3)?.max(0) as u64,
                        updated_at: r.get(4)?,
                    })
                })
                .map_err(|e| AgentError::Storage(format!("failed to query confusions: {e}")))?;
            for row in rows {
                raw.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
            }
        } else {
            let rows = stmt
                .query_map([], |r| {
                    Ok(StoredConfusion {
                        scope: r.get(0)?,
                        heard: r.get(1)?,
                        intended: r.get(2)?,
                        count: r.get::<_, i64>(3)?.max(0) as u64,
                        updated_at: r.get(4)?,
                    })
                })
                .map_err(|e| AgentError::Storage(format!("failed to query confusions: {e}")))?;
            for row in rows {
                raw.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
            }
        }

        // Merge same (heard_norm, intended_norm) across space + global scopes.
        let mut merged: BTreeMap<(String, String), StoredConfusion> = BTreeMap::new();
        for item in raw {
            let key = (item.heard.to_lowercase(), item.intended.to_lowercase());
            merged
                .entry(key)
                .and_modify(|existing| {
                    existing.count = existing.count.saturating_add(item.count);
                    if item.updated_at > existing.updated_at {
                        existing.updated_at = item.updated_at.clone();
                        existing.heard = item.heard.clone();
                        existing.intended = item.intended.clone();
                    }
                })
                .or_insert(item);
        }

        let mut out: Vec<StoredConfusion> = merged.into_values().collect();
        out.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.heard.cmp(&b.heard))
        });
        out.truncate(limit);
        Ok(out)
    }

    /// Wipes all derived terms and confusions and resets the incremental cursor & doc count.
    /// Preserves the `enabled` setting.
    pub fn reset_all(&self) -> Result<LexiconStateSnapshot> {
        let mut conn = self.lock_conn()?;
        let tx = Self::write_tx(&mut conn)?;
        tx.execute("DELETE FROM voice_lexicon_terms", [])
            .map_err(|e| AgentError::Storage(format!("failed to wipe voice_lexicon_terms: {e}")))?;
        tx.execute("DELETE FROM voice_lexicon_confusions", [])
            .map_err(|e| {
                AgentError::Storage(format!("failed to wipe voice_lexicon_confusions: {e}"))
            })?;
        tx.execute(
            "UPDATE voice_lexicon_state
             SET doc_count = 0, cursor_json = '{}', updated_at = NULL, last_error = NULL
             WHERE id = 1",
            [],
        )
        .map_err(|e| AgentError::Storage(format!("failed to reset voice_lexicon_state: {e}")))?;
        let snapshot = Self::get_state_conn(&tx)?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("failed to commit reset_all: {e}")))?;
        Ok(snapshot)
    }
}

fn validate_confusion_field(field: &str, raw: &str) -> std::result::Result<String, VoiceLexiconError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(VoiceLexiconError::Invalid(format!(
            "{field} must not be empty"
        )));
    }
    if trimmed.chars().count() > MAX_CONFUSION_TEXT_CHARS || trimmed.len() > MAX_CONFUSION_TEXT_BYTES
    {
        return Err(VoiceLexiconError::Invalid(format!(
            "{field} exceeds maximum length of {MAX_CONFUSION_TEXT_CHARS} characters"
        )));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(VoiceLexiconError::Invalid(format!(
            "{field} must not contain control characters"
        )));
    }
    Ok(trimmed.to_string())
}

/// Computes TF-IDF * exponential recency decay * shape boost * PMI boost.
pub fn compute_term_score(
    tf: f64,
    df: u64,
    total_docs: u64,
    shape_boost: f64,
    pmi_boost: f64,
    last_seen_at: &str,
    now: DateTime<Utc>,
) -> f64 {
    let tf_component = (1.0 + tf.max(0.0).ln_1p()).max(0.1);
    let idf_component = ((total_docs.max(1) as f64 + 1.0) / (df.max(1) as f64 + 1.0)).ln() + 1.0;

    let age_days = DateTime::parse_from_rfc3339(last_seen_at)
        .ok()
        .map(|ts| {
            let secs = (now - ts.with_timezone(&Utc)).num_seconds().max(0) as f64;
            secs / 86_400.0
        })
        .unwrap_or(0.0);
    let decay = (-age_days * std::f64::consts::LN_2 / RECENCY_HALF_LIFE_DAYS).exp();

    tf_component * idf_component * decay * shape_boost.max(0.1) * pmi_boost.max(0.1)
}

/// Prefers the surface form with richer casing/punctuation (e.g. `TinyASR` over `tinyasr`,
/// `#HorsieDev/265` over `horsiedev/265`).
fn prefer_display_term(existing: &str, candidate: &str) -> String {
    let existing_rich = display_richness(existing);
    let candidate_rich = display_richness(candidate);
    if candidate_rich > existing_rich {
        candidate.to_string()
    } else {
        existing.to_string()
    }
}

fn display_richness(s: &str) -> usize {
    let mut score = 0;
    if s.starts_with('#') {
        score += 4;
    }
    let has_upper = s.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = s.chars().any(|c| c.is_ascii_lowercase());
    if has_upper && has_lower {
        score += 3;
    } else if has_upper {
        score += 2;
    }
    if s.contains('_') || s.contains('-') || s.contains('/') {
        score += 1;
    }
    score
}

fn prefer_source_kind(existing: &str, candidate: &str) -> String {
    fn rank(s: &str) -> u8 {
        match s {
            "space" => 4,
            "issue_title" => 3,
            "message" => 2,
            "issue_body" => 1,
            _ => 0,
        }
    }
    if rank(candidate) > rank(existing) {
        candidate.to_string()
    } else {
        existing.to_string()
    }
}
