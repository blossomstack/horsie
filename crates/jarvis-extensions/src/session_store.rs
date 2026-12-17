use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use jarvis_core::{
    AgentError, BotMeta, Extension, ExtensionContext, Hook, Message, ProjectMeta, Result, Role,
    SessionEntry, SessionId, SessionMeta, SpaceMeta, ThinkingLevel, new_id,
};
use rusqlite::{Connection, params};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const DEFAULT_SPACE_ID: &str = "default";

/// Stores spaces, projects, and session index/metadata in SQLite,
/// and session history in per-session `.jsonl` files.
pub struct SessionStore {
    db: Mutex<Connection>,
    sessions_dir: PathBuf,
    bots_dir: PathBuf,
}

impl SessionStore {
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Arc<Self>> {
        let data_dir = data_dir.as_ref();
        let sessions_dir = data_dir.join("sessions");
        let bots_dir = data_dir.join("bots");
        std::fs::create_dir_all(&sessions_dir)?;
        std::fs::create_dir_all(&bots_dir)?;

        let db_path = data_dir.join("jarvis.db");
        let conn = Connection::open(&db_path)
            .map_err(|e| AgentError::Storage(format!("failed to open sqlite db: {e}")))?;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS spaces (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                created_at TEXT NOT NULL,
                default_provider_id TEXT,
                default_model_id TEXT,
                default_thinking_level TEXT,
                default_project_id TEXT
            );
            CREATE TABLE IF NOT EXISTS projects (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                path TEXT NOT NULL UNIQUE,
                created_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                space_id TEXT NOT NULL DEFAULT 'default',
                project_id TEXT,
                title TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                provider_id TEXT NOT NULL,
                model_id TEXT NOT NULL,
                working_dir TEXT NOT NULL,
                jsonl_path TEXT NOT NULL,
                message_count INTEGER NOT NULL DEFAULT 0,
                archived_at TEXT,
                is_bot INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_sessions_updated ON sessions(updated_at DESC);
            CREATE TABLE IF NOT EXISTS pending_messages (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                id TEXT NOT NULL UNIQUE,
                session_id TEXT NOT NULL,
                message_json TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_pending_messages_session ON pending_messages(session_id, seq ASC);
            CREATE TABLE IF NOT EXISTS bots (
                id TEXT PRIMARY KEY,
                space_id TEXT NOT NULL DEFAULT 'default',
                session_id TEXT NOT NULL UNIQUE,
                name TEXT NOT NULL,
                icon TEXT NOT NULL DEFAULT '🤖',
                provider_id TEXT NOT NULL,
                model_id TEXT NOT NULL,
                thinking_level TEXT NOT NULL DEFAULT 'medium',
                working_dir TEXT NOT NULL,
                bot_dir TEXT NOT NULL,
                auto_compact_threshold INTEGER NOT NULL DEFAULT 40,
                paused INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_bots_space ON bots(space_id, created_at ASC);
            CREATE TABLE IF NOT EXISTS issues (
                id TEXT PRIMARY KEY,
                space_id TEXT NOT NULL DEFAULT 'default',
                title TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'todo',
                assigned_bot_id TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_issues_space ON issues(space_id, updated_at DESC);",
        )
        .map_err(|e| AgentError::Storage(format!("failed to init sqlite schema: {e}")))?;

        // Non-destructive migration for existing jarvis.db files created before spaces/projects/archiving/bots
        let _ = conn.execute("ALTER TABLE spaces ADD COLUMN default_provider_id TEXT", []);
        let _ = conn.execute("ALTER TABLE spaces ADD COLUMN default_model_id TEXT", []);
        let _ = conn.execute("ALTER TABLE spaces ADD COLUMN default_thinking_level TEXT", []);
        let _ = conn.execute("ALTER TABLE spaces ADD COLUMN default_project_id TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE sessions ADD COLUMN space_id TEXT NOT NULL DEFAULT 'default'",
            [],
        );
        let _ = conn.execute("ALTER TABLE sessions ADD COLUMN project_id TEXT", []);
        let _ = conn.execute("ALTER TABLE sessions ADD COLUMN archived_at TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE sessions ADD COLUMN is_bot INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_sessions_space ON sessions(space_id, updated_at DESC)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_sessions_archived ON sessions(archived_at)",
            [],
        );

        // Ensure at least one default space exists
        let space_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM spaces", [], |r| r.get(0))
            .unwrap_or(0);
        if space_count == 0 {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO spaces (id, name, created_at) VALUES (?1, ?2, ?3)",
                params![DEFAULT_SPACE_ID, "Default", now],
            )
            .map_err(|e| AgentError::Storage(format!("failed to create default space: {e}")))?;
        }

        Ok(Arc::new(Self {
            db: Mutex::new(conn),
            sessions_dir,
            bots_dir,
        }))
    }

    pub fn default_data_dir() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".jarvis")
    }

    // ---- Spaces ----

    pub fn list_spaces(&self) -> Result<Vec<SpaceMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, name, created_at, default_provider_id, default_model_id, default_thinking_level, default_project_id
                 FROM spaces ORDER BY created_at ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                let created_str: String = row.get(2)?;
                let thinking_str: Option<String> = row.get(5)?;
                let default_thinking_level = thinking_str.and_then(|s| match s.as_str() {
                    "off" => Some(ThinkingLevel::Off),
                    "low" => Some(ThinkingLevel::Low),
                    "medium" => Some(ThinkingLevel::Medium),
                    "high" => Some(ThinkingLevel::High),
                    _ => None,
                });
                Ok(SpaceMeta {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    created_at: DateTime::parse_from_rfc3339(&created_str)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now()),
                    default_provider_id: row.get(3)?,
                    default_model_id: row.get(4)?,
                    default_thinking_level,
                    default_project_id: row.get(6)?,
                })
            })
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn create_space(&self, name: impl Into<String>) -> Result<SpaceMeta> {
        let name = name.into().trim().to_string();
        if name.is_empty() {
            return Err(AgentError::Storage("Space name cannot be empty".to_string()));
        }
        let id = new_id();
        let now = Utc::now();
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "INSERT INTO spaces (id, name, created_at) VALUES (?1, ?2, ?3)",
            params![id, name, now.to_rfc3339()],
        )
        .map_err(|e| AgentError::Storage(format!("failed to create space: {e}")))?;
        Ok(SpaceMeta {
            id,
            name,
            created_at: now,
            default_provider_id: None,
            default_model_id: None,
            default_thinking_level: None,
            default_project_id: None,
        })
    }

    pub fn update_space_defaults(
        &self,
        space_id: &str,
        default_provider_id: Option<String>,
        default_model_id: Option<String>,
        default_thinking_level: Option<ThinkingLevel>,
        default_project_id: Option<String>,
    ) -> Result<()> {
        let thinking_str = default_thinking_level.map(|t| match t {
            ThinkingLevel::Off => "off",
            ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
        });
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "UPDATE spaces
             SET default_provider_id = ?1, default_model_id = ?2, default_thinking_level = ?3, default_project_id = ?4
             WHERE id = ?5",
            params![
                default_provider_id,
                default_model_id,
                thinking_str,
                default_project_id,
                space_id
            ],
        )
        .map_err(|e| AgentError::Storage(format!("failed to update space defaults: {e}")))?;
        Ok(())
    }

    pub fn delete_space(&self, space_id: &str) -> Result<()> {
        let spaces = self.list_spaces()?;
        if spaces.len() <= 1 {
            return Err(AgentError::Storage(
                "Cannot delete the last remaining space".to_string(),
            ));
        }

        // Collect all sessions (active and archived) in this space so we can clean up JSONL + pending messages
        let sessions = {
            let conn = self.db.lock().expect("sqlite mutex poisoned");
            let mut stmt = conn
                .prepare(
                    "SELECT id, space_id, project_id, title, created_at, updated_at, provider_id, model_id, working_dir, jsonl_path, message_count, archived_at
                     FROM sessions
                     WHERE space_id = ?1",
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![space_id], Self::row_to_session_meta)
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
            }
            out
        };
        let bots = self.list_bots_in_space(space_id).unwrap_or_default();
        {
            let conn = self.db.lock().expect("sqlite mutex poisoned");
            conn.execute(
                "DELETE FROM pending_messages WHERE session_id IN (SELECT id FROM sessions WHERE space_id = ?1)",
                params![space_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
            conn.execute("DELETE FROM bots WHERE space_id = ?1", params![space_id])
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            conn.execute("DELETE FROM issues WHERE space_id = ?1", params![space_id])
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            conn.execute("DELETE FROM sessions WHERE space_id = ?1", params![space_id])
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            conn.execute("DELETE FROM spaces WHERE id = ?1", params![space_id])
                .map_err(|e| AgentError::Storage(e.to_string()))?;
        }
        for s in sessions {
            if s.jsonl_path.exists() {
                let _ = std::fs::remove_file(&s.jsonl_path);
            }
        }
        for b in bots {
            if b.bot_dir.exists() {
                let _ = std::fs::remove_dir_all(&b.bot_dir);
            }
        }
        Ok(())
    }

    // ---- Projects (decoupled from sessions) ----

    pub fn list_projects(&self) -> Result<Vec<ProjectMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare("SELECT id, name, path, created_at FROM projects ORDER BY created_at DESC")
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                let path_str: String = row.get(2)?;
                let created_str: String = row.get(3)?;
                Ok(ProjectMeta {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    path: PathBuf::from(path_str),
                    created_at: DateTime::parse_from_rfc3339(&created_str)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now()),
                })
            })
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn create_project(&self, name: Option<String>, path: PathBuf) -> Result<ProjectMeta> {
        let path_str = path.to_string_lossy().into_owned();
        // Return existing project if this folder is already registered
        {
            let existing = self.list_projects()?;
            if let Some(found) = existing
                .into_iter()
                .find(|p| p.path.to_string_lossy() == path_str)
            {
                return Ok(found);
            }
        }

        let name = name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| {
                path.file_name()
                    .map(|f| f.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path_str.clone())
            });
        let id = new_id();
        let now = Utc::now();
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "INSERT INTO projects (id, name, path, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![id, name, path_str, now.to_rfc3339()],
        )
        .map_err(|e| AgentError::Storage(format!("failed to create project: {e}")))?;

        Ok(ProjectMeta {
            id,
            name,
            path,
            created_at: now,
        })
    }

    /// Deleting a project does NOT delete sessions (they remain decoupled and keep their working_dir).
    pub fn delete_project(&self, project_id: &str) -> Result<()> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "UPDATE sessions SET project_id = NULL WHERE project_id = ?1",
            params![project_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        conn.execute(
            "UPDATE spaces SET default_project_id = NULL WHERE default_project_id = ?1",
            params![project_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        conn.execute("DELETE FROM projects WHERE id = ?1", params![project_id])
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    // ---- Sessions ----

    pub fn create_session(
        &self,
        title: Option<String>,
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
        working_dir: PathBuf,
    ) -> Result<SessionMeta> {
        self.create_session_in_space(
            DEFAULT_SPACE_ID,
            None,
            title,
            provider_id,
            model_id,
            working_dir,
        )
    }

    pub fn create_session_in_space(
        &self,
        space_id: impl Into<String>,
        project_id: Option<String>,
        title: Option<String>,
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
        working_dir: PathBuf,
    ) -> Result<SessionMeta> {
        let id = new_id();
        let space_id = space_id.into();
        let now = Utc::now();
        let title = title.unwrap_or_else(|| "New Session".to_string());
        let provider_id = provider_id.into();
        let model_id = model_id.into();
        let jsonl_path = self.sessions_dir.join(format!("{id}.jsonl"));

        let meta = SessionMeta {
            id: id.clone(),
            space_id: space_id.clone(),
            project_id: project_id.clone(),
            title: title.clone(),
            created_at: now,
            updated_at: now,
            provider_id: provider_id.clone(),
            model_id: model_id.clone(),
            working_dir: working_dir.clone(),
            jsonl_path: jsonl_path.clone(),
            message_count: 0,
            archived_at: None,
        };

        self.append_entry(
            &jsonl_path,
            &SessionEntry::SessionCreated {
                id: id.clone(),
                title: title.clone(),
                provider_id: provider_id.clone(),
                model_id: model_id.clone(),
                working_dir: working_dir.clone(),
                created_at: now,
            },
        )?;

        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "INSERT INTO sessions (id, space_id, project_id, title, created_at, updated_at, provider_id, model_id, working_dir, jsonl_path, message_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0)",
            params![
                meta.id,
                meta.space_id,
                meta.project_id,
                meta.title,
                meta.created_at.to_rfc3339(),
                meta.updated_at.to_rfc3339(),
                meta.provider_id,
                meta.model_id,
                meta.working_dir.to_string_lossy().as_ref(),
                meta.jsonl_path.to_string_lossy().as_ref(),
            ],
        )
        .map_err(|e| AgentError::Storage(format!("failed to insert session: {e}")))?;

        Ok(meta)
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, space_id, project_id, title, created_at, updated_at, provider_id, model_id, working_dir, jsonl_path, message_count, archived_at
                 FROM sessions
                 WHERE archived_at IS NULL
                 ORDER BY updated_at DESC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        let rows = stmt
            .query_map([], Self::row_to_session_meta)
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn list_sessions_in_space(&self, space_id: &str) -> Result<Vec<SessionMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, space_id, project_id, title, created_at, updated_at, provider_id, model_id, working_dir, jsonl_path, message_count, archived_at
                 FROM sessions
                 WHERE space_id = ?1 AND archived_at IS NULL
                 ORDER BY updated_at DESC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        let rows = stmt
            .query_map(params![space_id], Self::row_to_session_meta)
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn list_archived_sessions(&self) -> Result<Vec<SessionMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, space_id, project_id, title, created_at, updated_at, provider_id, model_id, working_dir, jsonl_path, message_count, archived_at
                 FROM sessions
                 WHERE archived_at IS NOT NULL
                 ORDER BY archived_at DESC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        let rows = stmt
            .query_map([], Self::row_to_session_meta)
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn get_session(&self, session_id: &str) -> Result<Option<SessionMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, space_id, project_id, title, created_at, updated_at, provider_id, model_id, working_dir, jsonl_path, message_count, archived_at
                 FROM sessions WHERE id = ?1",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        let mut rows = stmt
            .query_map(params![session_id], Self::row_to_session_meta)
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        if let Some(row) = rows.next() {
            Ok(Some(row.map_err(|e| AgentError::Storage(e.to_string()))?))
        } else {
            Ok(None)
        }
    }

    fn row_to_session_meta(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionMeta> {
        let created_str: String = row.get(4)?;
        let updated_str: String = row.get(5)?;
        let wd: String = row.get(8)?;
        let jp: String = row.get(9)?;
        let count: i64 = row.get(10)?;
        let archived_str: Option<String> = row.get(11)?;
        let archived_at = archived_str.and_then(|s| {
            DateTime::parse_from_rfc3339(&s)
                .ok()
                .map(|d| d.with_timezone(&Utc))
        });
        Ok(SessionMeta {
            id: row.get(0)?,
            space_id: row.get(1)?,
            project_id: row.get(2)?,
            title: row.get(3)?,
            created_at: DateTime::parse_from_rfc3339(&created_str)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now()),
            updated_at: DateTime::parse_from_rfc3339(&updated_str)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now()),
            provider_id: row.get(6)?,
            model_id: row.get(7)?,
            working_dir: PathBuf::from(wd),
            jsonl_path: PathBuf::from(jp),
            message_count: count.max(0) as usize,
            archived_at,
        })
    }

    pub fn load_messages(&self, session_id: &str) -> Result<Vec<Message>> {
        let Some(meta) = self.get_session(session_id)? else {
            return Ok(Vec::new());
        };
        if !meta.jsonl_path.exists() {
            return Ok(Vec::new());
        }
        let file = File::open(&meta.jsonl_path)?;
        let reader = BufReader::new(file);
        let mut messages = Vec::new();
        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<SessionEntry>(trimmed) {
                if let SessionEntry::Message { message } = entry {
                    messages.push(message);
                }
            }
        }
        Ok(messages)
    }

    pub fn append_message(&self, session_id: &str, message: &Message) -> Result<()> {
        let Some(meta) = self.get_session(session_id)? else {
            return Ok(());
        };

        self.append_entry(
            &meta.jsonl_path,
            &SessionEntry::Message {
                message: message.clone(),
            },
        )?;

        let now = Utc::now();
        let new_count = meta.message_count + 1;

        let new_title = if meta.title == "New Session" && message.role == Role::User {
            let text = message.plain_text();
            let first_line = text.lines().next().unwrap_or("").trim();
            if first_line.is_empty() {
                meta.title.clone()
            } else {
                let mut t: String = first_line.chars().take(42).collect();
                if first_line.chars().count() > 42 {
                    t.push('…');
                }
                t
            }
        } else {
            meta.title.clone()
        };

        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "UPDATE sessions SET title = ?1, updated_at = ?2, message_count = ?3 WHERE id = ?4",
            params![new_title, now.to_rfc3339(), new_count as i64, session_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;

        Ok(())
    }

    pub fn record_interrupted(&self, session_id: &str) -> Result<()> {
        let Some(meta) = self.get_session(session_id)? else {
            return Ok(());
        };
        self.append_entry(&meta.jsonl_path, &SessionEntry::Interrupted { at: Utc::now() })
    }

    pub fn update_session_model(
        &self,
        session_id: &str,
        provider_id: &str,
        model_id: &str,
    ) -> Result<()> {
        let Some(meta) = self.get_session(session_id)? else {
            return Ok(());
        };
        let now = Utc::now();
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "UPDATE sessions SET provider_id = ?1, model_id = ?2, updated_at = ?3 WHERE id = ?4",
            params![provider_id, model_id, now.to_rfc3339(), session_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;

        drop(conn);
        self.append_entry(
            &meta.jsonl_path,
            &SessionEntry::MetaUpdated {
                title: None,
                provider_id: Some(provider_id.to_string()),
                model_id: Some(model_id.to_string()),
                updated_at: now,
            },
        )
    }

    /// Soft-delete a session by marking it as archived. The SQLite row and JSONL file remain
    /// intact until purged after the configured retention period.
    pub fn archive_session(&self, session_id: &SessionId) -> Result<()> {
        self.archive_session_at(session_id, Utc::now())
    }

    /// Soft-delete a session with an explicit timestamp (useful for deterministic testing).
    pub fn archive_session_at(&self, session_id: &SessionId, at: DateTime<Utc>) -> Result<()> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "UPDATE sessions SET archived_at = ?1 WHERE id = ?2",
            params![at.to_rfc3339(), session_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    /// Physically deletes archived sessions whose `archived_at` is older than `retention_days`.
    pub fn purge_expired_archived_sessions(&self, retention_days: u32) -> Result<usize> {
        self.purge_expired_archived_sessions_at(retention_days, Utc::now())
    }

    /// Physically deletes archived sessions whose `archived_at` is at or before `now - retention_days`.
    pub fn purge_expired_archived_sessions_at(
        &self,
        retention_days: u32,
        now: DateTime<Utc>,
    ) -> Result<usize> {
        let cutoff = now - Duration::days(retention_days as i64);
        let archived = self.list_archived_sessions()?;
        let expired: Vec<SessionMeta> = archived
            .into_iter()
            .filter(|s| s.archived_at.map(|at| at <= cutoff).unwrap_or(false))
            .collect();

        let mut purged = 0usize;
        for session in expired {
            self.delete_session(&session.id)?;
            purged += 1;
        }
        Ok(purged)
    }

    pub fn delete_session(&self, session_id: &SessionId) -> Result<()> {
        let meta = self.get_session(session_id)?;
        {
            let conn = self.db.lock().expect("sqlite mutex poisoned");
            conn.execute(
                "DELETE FROM pending_messages WHERE session_id = ?1",
                params![session_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
            conn.execute("DELETE FROM sessions WHERE id = ?1", params![session_id])
                .map_err(|e| AgentError::Storage(e.to_string()))?;
        }
        if let Some(m) = meta {
            if m.jsonl_path.exists() {
                let _ = std::fs::remove_file(&m.jsonl_path);
            }
        }
        Ok(())
    }

    // ---- Pending Messages (persisted across app restarts) ----

    pub fn enqueue_pending_message(&self, session_id: &str, message: &Message) -> Result<()> {
        let json = serde_json::to_string(message)?;
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "INSERT INTO pending_messages (id, session_id, message_json, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                message.id,
                session_id,
                json,
                message.created_at.to_rfc3339()
            ],
        )
        .map_err(|e| AgentError::Storage(format!("failed to enqueue pending message: {e}")))?;
        Ok(())
    }

    pub fn list_pending_messages(&self, session_id: &str) -> Result<Vec<Message>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT message_json FROM pending_messages
                 WHERE session_id = ?1
                 ORDER BY seq ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![session_id], |row| row.get::<_, String>(0))
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            let raw = row.map_err(|e| AgentError::Storage(e.to_string()))?;
            if let Ok(msg) = serde_json::from_str::<Message>(&raw) {
                out.push(msg);
            }
        }
        Ok(out)
    }

    pub fn pop_next_pending_message(&self, session_id: &str) -> Result<Option<Message>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let next: Option<(i64, String)> = conn
            .query_row(
                "SELECT seq, message_json FROM pending_messages
                 WHERE session_id = ?1
                 ORDER BY seq ASC
                 LIMIT 1",
                params![session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok();

        let Some((seq, raw)) = next else {
            return Ok(None);
        };
        conn.execute("DELETE FROM pending_messages WHERE seq = ?1", params![seq])
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let msg = serde_json::from_str::<Message>(&raw)?;
        Ok(Some(msg))
    }

    pub fn drain_pending_messages(&self, session_id: &str) -> Result<Vec<Message>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT message_json FROM pending_messages
                 WHERE session_id = ?1
                 ORDER BY seq ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![session_id], |row| row.get::<_, String>(0))
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            let raw = row.map_err(|e| AgentError::Storage(e.to_string()))?;
            if let Ok(msg) = serde_json::from_str::<Message>(&raw) {
                out.push(msg);
            }
        }
        drop(stmt);
        conn.execute(
            "DELETE FROM pending_messages WHERE session_id = ?1",
            params![session_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(out)
    }

    pub fn remove_pending_message(&self, message_id: &str) -> Result<()> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "DELETE FROM pending_messages WHERE id = ?1",
            params![message_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    pub fn list_bots_in_space(&self, space_id: &str) -> Result<Vec<BotMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, space_id, session_id, name, icon, provider_id, model_id, thinking_level, working_dir, bot_dir, auto_compact_threshold, paused, created_at, updated_at
                 FROM bots
                 WHERE space_id = ?1
                 ORDER BY created_at ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![space_id], |row| {
                let thinking_str: String = row.get(7)?;
                let thinking_level = match thinking_str.as_str() {
                    "off" => ThinkingLevel::Off,
                    "low" => ThinkingLevel::Low,
                    "high" => ThinkingLevel::High,
                    _ => ThinkingLevel::Medium,
                };
                let wd: String = row.get(8)?;
                let bd: String = row.get(9)?;
                let threshold: i64 = row.get(10)?;
                let paused: i64 = row.get(11)?;
                let created_str: String = row.get(12)?;
                let updated_str: String = row.get(13)?;
                Ok(BotMeta {
                    id: row.get(0)?,
                    space_id: row.get(1)?,
                    session_id: row.get(2)?,
                    name: row.get(3)?,
                    icon: row.get(4)?,
                    provider_id: row.get(5)?,
                    model_id: row.get(6)?,
                    thinking_level,
                    working_dir: PathBuf::from(wd),
                    bot_dir: PathBuf::from(bd),
                    auto_compact_threshold: threshold.max(0) as usize,
                    paused: paused != 0,
                    created_at: DateTime::parse_from_rfc3339(&created_str)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now()),
                    updated_at: DateTime::parse_from_rfc3339(&updated_str)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now()),
                })
            })
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn clear_pending_messages(&self, session_id: &str) -> Result<()> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "DELETE FROM pending_messages WHERE session_id = ?1",
            params![session_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    fn append_entry(&self, jsonl_path: &Path, entry: &SessionEntry) -> Result<()> {
        if let Some(parent) = jsonl_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(jsonl_path)?;
        let line = serde_json::to_string(entry)?;
        writeln!(file, "{line}")?;
        Ok(())
    }
}

struct SessionPersistenceHook {
    store: Arc<SessionStore>,
}

#[async_trait]
impl Hook for SessionPersistenceHook {
    fn id(&self) -> &str {
        "jarvis.session_persistence"
    }

    async fn on_message_appended(&self, session_id: &str, message: &Message) -> Result<()> {
        self.store.append_message(session_id, message)
    }

    async fn on_interrupted(&self, session_id: &str) -> Result<()> {
        self.store.record_interrupted(session_id)
    }
}

/// First-class extension that wires `SessionStore` into `jarvis-core`'s hook pipeline.
pub struct SessionStoreExtension {
    store: Arc<SessionStore>,
}

impl SessionStoreExtension {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }
}

impl Extension for SessionStoreExtension {
    fn id(&self) -> &str {
        "jarvis.extension.session_store"
    }

    fn name(&self) -> &str {
        "Session Store (SQLite index + JSONL logs)"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_hook(Arc::new(SessionPersistenceHook {
            store: self.store.clone(),
        }));
        Ok(())
    }
}
