use crate::scheduler::{ScheduleKind, ScheduledTask, format_utc_sortable};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use horsie_core::{
    ActivityEvent, ActivityKind, AgentError, AgentEvent, AgentTarget, BotInboxSettings, BotMeta,
    BotWorkingHours, CallerScope, ContentBlock, Extension, ExtensionContext, Hook, InboxMessage,
    InboxSeverity, IssueComment, IssueLabel, IssueMeta, IssueRef, IssueSessionLink, IssueStatus,
    Message, MetricsStore, ParentSessionRole, PluginProfileOwner, Result, Role, SessionEntry,
    SessionId, SessionIdentity, SessionMeta, SessionRole, SpaceMeta, SpacePolicyContext,
    StopReason, ThinkingLevel, TiLink, canonical_session_id, canonical_space_id,
    is_builtin_root_bot_id, is_builtin_root_session_id, is_root_space_id, new_id,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

pub use horsie_core::{
    BUILTIN_HORSIE_BOT_ID, BUILTIN_HORSIE_SESSION_ID, BUILTIN_TI_BOT_ID, BUILTIN_TI_SESSION_ID,
    LEGACY_ROOT_SPACE_ID, LEGACY_ROOT_SPACE_NAME, LEGACY_TI_BOT_ID, LEGACY_TI_SESSION_ID,
    ROOT_SPACE_ID, ROOT_SPACE_NAME,
};
pub const SPACE_MEMORY_INDEX_FILENAME: &str = "index.md";
pub const BOT_MEMORY_INDEX_FILENAME: &str = "index.md";

pub fn space_bot_id(space_id: &str) -> String {
    format!("space-bot-{space_id}")
}

pub fn space_bot_session_id(space_id: &str) -> String {
    format!("bot-space-bot-{space_id}")
}

pub const FIRST_SPACE_NAME: &str = "Main";
/// User Inbox `dedup_key` prefix of the "bot keeps failing to run" alert (+ the bot id).
pub const BOT_WAKE_FAILING_DEDUP_PREFIX: &str = "bot_wake_failing:";
/// Rewrites the exact default-template lines that the pre-#TiAgent/18 code wrote into a space
/// bot's `agent.md` for the space label `label`: a first line `# {label} Manager` and the line
/// `You are the dedicated Space Manager Bot for "{label}".`. Every other line, including user
/// edits and custom headers, is kept byte for byte (CRLF line endings included).
/// Returns `None` when nothing needs to change.
fn migrate_agent_md_to_maintainer(content: &str, label: &str) -> Option<String> {
    let old_header = format!("# {label} Manager");
    let new_header = format!("# {label} Maintainer");
    let old_intro = format!("You are the dedicated Space Manager Bot for \"{label}\".");
    let new_intro = format!("You are the dedicated Space Maintainer Bot for \"{label}\".");
    let mut changed = false;
    let lines: Vec<String> = content
        .split('\n')
        .enumerate()
        .map(|(i, line)| {
            let (text, cr) = match line.strip_suffix('\r') {
                Some(text) => (text, "\r"),
                None => (line, ""),
            };
            let replacement = if i == 0 && text == old_header {
                Some(&new_header)
            } else if text == old_intro {
                Some(&new_intro)
            } else {
                None
            };
            match replacement {
                Some(new) => {
                    changed = true;
                    format!("{new}{cr}")
                }
                None => line.to_string(),
            }
        })
        .collect();
    changed.then(|| lines.join("\n"))
}

const ISSUE_LABELS_MIGRATION: &str = "issue_labels_schema";
const ISSUE_LABELS_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS issue_labels (
        id TEXT PRIMARY KEY,
        space_id TEXT NOT NULL,
        name TEXT NOT NULL,
        color TEXT NOT NULL,
        description TEXT NOT NULL DEFAULT '',
        created_at TEXT NOT NULL
    );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_issue_labels_space_name
        ON issue_labels(space_id, name COLLATE NOCASE);
    CREATE TABLE IF NOT EXISTS issue_label_assignments (
        issue_id TEXT NOT NULL REFERENCES issues(id) ON DELETE CASCADE,
        label_id TEXT NOT NULL REFERENCES issue_labels(id) ON DELETE CASCADE,
        created_at TEXT NOT NULL,
        PRIMARY KEY (issue_id, label_id)
    );
    CREATE INDEX IF NOT EXISTS idx_issue_label_assignments_label
        ON issue_label_assignments(label_id);
";

const NOTIFICATION_DEVICES_MIGRATION: &str = "notification_devices_schema";
const NOTIFICATION_DEVICES_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS notification_devices (
        id TEXT PRIMARY KEY,
        token TEXT NOT NULL UNIQUE,
        platform TEXT NOT NULL,
        app_id TEXT NOT NULL,
        label TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_notification_devices_platform
        ON notification_devices(platform);
";

const PAGES_MIGRATION: &str = "pages_schema";
const PAGES_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS pages (
        id TEXT PRIMARY KEY,
        space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
        session_id TEXT NOT NULL,
        title TEXT NOT NULL,
        summary TEXT NOT NULL DEFAULT '',
        status TEXT NOT NULL DEFAULT 'open',
        version INTEGER NOT NULL DEFAULT 1,
        sections_json TEXT NOT NULL,
        responses_json TEXT NOT NULL DEFAULT '{}',
        submitted_at TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_pages_space_updated
        ON pages(space_id, updated_at DESC);
    CREATE INDEX IF NOT EXISTS idx_pages_session_updated
        ON pages(session_id, updated_at DESC);
";

const PAGE_ASSETS_MIGRATION: &str = "page_assets_schema";
const PAGE_ASSETS_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS page_assets (
        id TEXT PRIMARY KEY,
        page_id TEXT NOT NULL REFERENCES pages(id) ON DELETE CASCADE,
        space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
        mime_type TEXT NOT NULL,
        bytes BLOB NOT NULL,
        sha256 TEXT NOT NULL,
        created_at TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_page_assets_page
        ON page_assets(page_id);
";

const USER_INBOX_MIGRATION: &str = "user_inbox_schema";
const USER_INBOX_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS user_inbox_items (
        id TEXT PRIMARY KEY,
        space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
        bot_id TEXT,
        session_id TEXT,
        title TEXT NOT NULL,
        summary TEXT NOT NULL DEFAULT '',
        kind TEXT NOT NULL DEFAULT 'action',
        urgency TEXT NOT NULL DEFAULT 'normal',
        status TEXT NOT NULL DEFAULT 'open',
        link TEXT,
        resolution_note TEXT,
        dedup_key TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        resolved_at TEXT
    );
    CREATE INDEX IF NOT EXISTS idx_user_inbox_status_updated
        ON user_inbox_items(status, updated_at DESC);
    CREATE INDEX IF NOT EXISTS idx_user_inbox_space_status
        ON user_inbox_items(space_id, status);
";

const INTER_SPACE_MESSAGES_MIGRATION: &str = "inter_space_messages_schema";
const INTER_SPACE_MESSAGES_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS inter_space_messages (
        id TEXT PRIMARY KEY,
        thread_id TEXT NOT NULL,
        from_space_id TEXT NOT NULL,
        from_bot_id TEXT,
        to_space_id TEXT NOT NULL,
        to_bot_id TEXT,
        kind TEXT NOT NULL,
        subject TEXT NOT NULL DEFAULT '',
        body TEXT NOT NULL,
        hop_count INTEGER NOT NULL DEFAULT 1,
        created_at TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_inter_space_messages_created_at
        ON inter_space_messages(created_at DESC);
    CREATE INDEX IF NOT EXISTS idx_inter_space_messages_thread_created
        ON inter_space_messages(thread_id, created_at ASC);
    CREATE INDEX IF NOT EXISTS idx_inter_space_messages_from_space
        ON inter_space_messages(from_space_id, created_at DESC);
    CREATE INDEX IF NOT EXISTS idx_inter_space_messages_to_space
        ON inter_space_messages(to_space_id, created_at DESC);
";

const COMMS_FEED_ITEMS_SCHEMA_MIGRATION: &str = "comms_feed_items_schema";
const COMMS_FEED_ITEMS_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS comms_feed_items (
        id TEXT PRIMARY KEY,
        source_kind TEXT NOT NULL,
        created_at TEXT NOT NULL,
        sender_type TEXT NOT NULL,
        sender_name TEXT NOT NULL,
        sender_icon TEXT,
        sender_space_id TEXT,
        sender_space_name TEXT,
        recipient_alias TEXT NOT NULL,
        recipient_space_id TEXT,
        recipient_space_ids TEXT,
        recipient_space_name TEXT,
        recipient_session_id TEXT,
        recipient_session_title TEXT,
        subject TEXT,
        body TEXT NOT NULL,
        kind TEXT,
        thread_id TEXT,
        hop_count INTEGER,
        attachments_json TEXT NOT NULL DEFAULT '[]',
        routed_by TEXT
    );
    CREATE INDEX IF NOT EXISTS idx_comms_feed_items_created_id
        ON comms_feed_items(created_at DESC, id DESC);
    CREATE INDEX IF NOT EXISTS idx_comms_feed_items_sender_space
        ON comms_feed_items(sender_space_id, created_at DESC, id DESC);
    CREATE INDEX IF NOT EXISTS idx_comms_feed_items_recipient_space
        ON comms_feed_items(recipient_space_id, created_at DESC, id DESC);
    CREATE INDEX IF NOT EXISTS idx_comms_feed_items_thread
        ON comms_feed_items(thread_id, created_at DESC, id DESC);
";

/// Key in `server_settings` holding the serialized `ServerSettings` JSON object.
pub const SERVER_SETTINGS_KEY: &str = "app_settings";

/// Key in `server_settings` holding the shared fleet maintainer base instructions Markdown.
pub const FLEET_MAINTAINER_INSTRUCTIONS_KEY: &str = "fleet_maintainer_instructions_md";

/// Key in `server_settings` holding the revocable root bot autonomy mode (`"confirm"` | `"full"`).
pub const ROOT_BOT_AUTONOMY_KEY: &str = "root_bot_autonomy";

/// Revocable autonomy level for the built-in Horsie root bot.
///
/// - `Confirm` (default): all confirmation-gated mutations require explicit user confirmation
///   in an attended turn.
/// - `Full`: non-hard-stop confirmation-gated mutations by the built-in Horsie root bot bypass
///   both the confirmation prompt and the unattended-turn block, emitting a structured audit log
///   and a low-noise Comms audit note. Hard-stop actions and all non-root sessions remain gated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootBotAutonomy {
    #[default]
    Confirm,
    Full,
}

impl RootBotAutonomy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Confirm => "confirm",
            Self::Full => "full",
        }
    }

    /// Parses strictly `"confirm"` or `"full"`; returns `None` for any other string.
    pub fn parse_strict(s: &str) -> Option<Self> {
        match s {
            "confirm" => Some(Self::Confirm),
            "full" => Some(Self::Full),
            _ => None,
        }
    }
}

/// Maximum size in bytes for the shared fleet maintainer base instructions Markdown (64 KiB).
pub const MAX_FLEET_MAINTAINER_INSTRUCTIONS_BYTES: usize = 64 * 1024;

const SERVER_SETTINGS_SCHEMA_MIGRATION: &str = "server_settings_schema";
const SERVER_SETTINGS_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS server_settings (
        key TEXT PRIMARY KEY,
        value_json TEXT NOT NULL,
        updated_at TEXT NOT NULL
    );
";
const SERVER_SETTINGS_IMPORT_MIGRATION: &str = "server_settings_v1";

const AGENT_PROFILES_MIGRATION: &str = "agent_profiles_v1";
const AGENT_PROFILES_AVATAR_MIGRATION: &str = "agent_profiles_avatar_v1";

const AGENT_MEMORY_FILES_SCHEMA_MIGRATION: &str = "agent_memory_files_schema";
const AGENT_MEMORY_FILES_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS agent_memory_files (
        profile_id TEXT NOT NULL REFERENCES agent_profiles(id) ON DELETE CASCADE,
        path TEXT NOT NULL,
        content TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        PRIMARY KEY (profile_id, path)
    );
";
const AGENT_MEMORY_FILES_MIGRATION: &str = "agent_memory_files_v1";
const AGENT_MEMORY_FILES_BACKFILL_MIGRATION: &str = "agent_memory_files_v2_backfill";

const AGENT_PLUGIN_FILES_SCHEMA_MIGRATION: &str = "agent_plugin_files_schema";
const AGENT_PLUGIN_FILES_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS agent_plugin_files (
        profile_id TEXT NOT NULL REFERENCES agent_profiles(id) ON DELETE CASCADE,
        kind TEXT NOT NULL,
        path TEXT NOT NULL,
        content TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        PRIMARY KEY (profile_id, kind, path)
    );
    CREATE TABLE IF NOT EXISTS agent_plugin_state (
        profile_id TEXT NOT NULL REFERENCES agent_profiles(id) ON DELETE CASCADE,
        state_json TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        PRIMARY KEY (profile_id)
    );
";
const AGENT_PLUGINS_MIGRATION: &str = "agent_plugins_v1";

pub const PLUGIN_KIND_CUSTOM: &str = "custom";
pub const PLUGIN_KIND_INSTALLED: &str = "installed";
pub const PLUGIN_KIND_DIRECT: &str = "direct";

const MAX_MEMORY_PATH_LEN: usize = 256;
const MAX_PLUGIN_PATH_LEN: usize = 512;
const MAX_MIGRATED_PLUGIN_FILE_BYTES: u64 = 1024 * 1024; // 1 MiB

/// Metadata for a single plugin file stored in SQLite (`agent_plugin_files`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginFileMeta {
    pub kind: String,
    pub path: String,
    pub updated_at: DateTime<Utc>,
    pub byte_len: usize,
}

/// Full record for a single plugin file stored in SQLite (`agent_plugin_files`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginFileRecord {
    pub kind: String,
    pub path: String,
    pub content: String,
    pub updated_at: DateTime<Utc>,
}

/// Validates and normalizes `agent_plugin_files.kind` (`custom`, `installed`, or `direct`).
pub fn normalize_plugin_kind(raw: &str) -> Result<&'static str> {
    match raw.trim() {
        PLUGIN_KIND_CUSTOM => Ok(PLUGIN_KIND_CUSTOM),
        PLUGIN_KIND_INSTALLED => Ok(PLUGIN_KIND_INSTALLED),
        PLUGIN_KIND_DIRECT => Ok(PLUGIN_KIND_DIRECT),
        other => Err(AgentError::Storage(format!(
            "invalid plugin kind '{other}': must be 'custom', 'installed', or 'direct'"
        ))),
    }
}

/// Validates and normalizes a relative plugin file path for `agent_plugin_files`.
///
/// Rules:
/// - Non-empty and at most 512 bytes.
/// - Forward slashes only (`\` rejected), no leading or trailing `/`, no empty segments (`//`).
/// - No `.` or `..` segments.
/// - No null bytes or ASCII/Unicode control characters.
pub fn normalize_plugin_path(raw: &str) -> Result<String> {
    if raw.is_empty() {
        return Err(AgentError::Storage(
            "invalid plugin path: path must not be empty".to_string(),
        ));
    }
    if raw.len() > MAX_PLUGIN_PATH_LEN {
        return Err(AgentError::Storage(format!(
            "invalid plugin path: exceeds maximum length of {MAX_PLUGIN_PATH_LEN} bytes"
        )));
    }
    if raw.chars().any(|c| c.is_control()) {
        return Err(AgentError::Storage(
            "invalid plugin path: must not contain control characters or null bytes".to_string(),
        ));
    }
    if raw.contains('\\') {
        return Err(AgentError::Storage(
            "invalid plugin path: use forward slashes '/' only".to_string(),
        ));
    }
    if raw.starts_with('/') || raw.ends_with('/') {
        return Err(AgentError::Storage(
            "invalid plugin path: must be a relative path without leading or trailing '/'"
                .to_string(),
        ));
    }
    let mut parts = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg.trim().is_empty() {
            return Err(AgentError::Storage(
                "invalid plugin path: must not contain empty path segments".to_string(),
            ));
        }
        if seg == "." || seg == ".." {
            return Err(AgentError::Storage(
                "invalid plugin path: must not contain '.' or '..' segments".to_string(),
            ));
        }
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

/// Metadata for a single memory file stored in SQLite (`agent_memory_files`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MemoryFileMeta {
    pub path: String,
    pub updated_at: DateTime<Utc>,
    pub byte_len: usize,
}

/// Validates and normalizes a relative memory file path for `agent_memory_files`.
///
/// Rules:
/// - Non-empty and at most 256 bytes.
/// - Forward slashes only (`\` rejected), no leading or trailing `/`, no empty segments (`//`).
/// - No `.` or `..` segments.
/// - No null bytes or ASCII/Unicode control characters.
pub fn normalize_memory_path(raw: &str) -> Result<String> {
    if raw.is_empty() {
        return Err(AgentError::Storage(
            "invalid memory path: path must not be empty".to_string(),
        ));
    }
    if raw.len() > MAX_MEMORY_PATH_LEN {
        return Err(AgentError::Storage(format!(
            "invalid memory path: exceeds maximum length of {MAX_MEMORY_PATH_LEN} bytes"
        )));
    }
    if raw.chars().any(|c| c.is_control()) {
        return Err(AgentError::Storage(
            "invalid memory path: must not contain control characters or null bytes".to_string(),
        ));
    }
    if raw.contains('\\') {
        return Err(AgentError::Storage(
            "invalid memory path: use forward slashes '/' only".to_string(),
        ));
    }
    if raw.starts_with('/') || raw.ends_with('/') {
        return Err(AgentError::Storage(
            "invalid memory path: must be a relative path without leading or trailing '/'".to_string(),
        ));
    }
    let mut parts = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg.trim().is_empty() {
            return Err(AgentError::Storage(
                "invalid memory path: must not contain empty path segments".to_string(),
            ));
        }
        if seg == "." || seg == ".." {
            return Err(AgentError::Storage(
                "invalid memory path: must not contain '.' or '..' segments".to_string(),
            ));
        }
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

/// Unified agent profile stored in SQLite (`agent_profiles`), shared by both Spaces
/// (`space:<space_id>`) and Bots (`bot:<bot_id>`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentProfile {
    pub id: String,
    pub instructions_md: String,
    pub default_target: Option<AgentTarget>,
    pub default_thinking_level: Option<ThinkingLevel>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A registered push-notification device (iOS / macOS) stored in SQLite.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NotificationDeviceRecord {
    pub id: String,
    pub token: String,
    pub platform: String,
    pub app_id: String,
    pub label: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl std::fmt::Debug for NotificationDeviceRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let chars: Vec<char> = self.token.chars().collect();
        let masked = if chars.len() <= 8 {
            "****".to_string()
        } else {
            let prefix: String = chars[..4].iter().collect();
            let suffix: String = chars[chars.len() - 4..].iter().collect();
            format!("{prefix}...{suffix}")
        };
        f.debug_struct("NotificationDeviceRecord")
            .field("id", &self.id)
            .field("token", &masked)
            .field("platform", &self.platform)
            .field("app_id", &self.app_id)
            .field("label", &self.label)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

/// Starts an `IMMEDIATE` SQLite write transaction so concurrent writers wait on `busy_timeout`
/// instead of failing immediately with `SQLITE_BUSY` when upgrading a `DEFERRED` read lock in WAL mode.
pub(crate) fn write_tx(conn: &mut Connection) -> rusqlite::Result<Transaction<'_>> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
}

/// Runs `sql` once per database: in one transaction with its row in the `migrations` table,
/// so it is either fully applied and recorded, or not at all.
fn run_schema_migration(conn: &mut Connection, name: &str, sql: &str) -> Result<()> {
    let applied = conn
        .query_row("SELECT 1 FROM migrations WHERE name = ?1", params![name], |_| Ok(()))
        .is_ok();
    if applied {
        return Ok(());
    }
    let tx = write_tx(conn)
        .map_err(|e| AgentError::Storage(format!("migration {name}: {e}")))?;
    tx.execute_batch(sql)
        .map_err(|e| AgentError::Storage(format!("migration {name}: {e}")))?;
    tx.execute(
        "INSERT INTO migrations (name, applied_at) VALUES (?1, ?2)",
        params![name, Utc::now().to_rfc3339()],
    )
    .map_err(|e| AgentError::Storage(format!("migration {name}: {e}")))?;
    tx.commit()
        .map_err(|e| AgentError::Storage(format!("migration {name}: {e}")))
}

/// Idempotently adds `avatar_mime`, `avatar_bytes`, and `avatar_version` columns to
/// `agent_profiles` inside an immediate write transaction.
fn migrate_agent_profiles_avatar_v1(conn: &mut Connection) -> Result<()> {
    let applied = conn
        .query_row(
            "SELECT 1 FROM migrations WHERE name = ?1",
            params![AGENT_PROFILES_AVATAR_MIGRATION],
            |_| Ok(()),
        )
        .is_ok();
    if applied {
        return Ok(());
    }
    let tx = write_tx(conn)
        .map_err(|e| AgentError::Storage(format!("migration {AGENT_PROFILES_AVATAR_MIGRATION}: {e}")))?;

    let existing_cols: std::collections::HashSet<String> = {
        let mut stmt = tx
            .prepare("PRAGMA table_info(agent_profiles)")
            .map_err(|e| {
                AgentError::Storage(format!(
                    "migration {AGENT_PROFILES_AVATAR_MIGRATION}: table_info: {e}"
                ))
            })?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| {
                AgentError::Storage(format!(
                    "migration {AGENT_PROFILES_AVATAR_MIGRATION}: read table_info: {e}"
                ))
            })?;
        let mut out = std::collections::HashSet::new();
        for row in rows {
            out.insert(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        out
    };

    for (col, ty) in [
        ("avatar_mime", "TEXT"),
        ("avatar_bytes", "BLOB"),
        ("avatar_version", "TEXT"),
    ] {
        if !existing_cols.contains(col) {
            tx.execute(
                &format!("ALTER TABLE agent_profiles ADD COLUMN {col} {ty}"),
                [],
            )
            .map_err(|e| {
                AgentError::Storage(format!(
                    "migration {AGENT_PROFILES_AVATAR_MIGRATION}: add {col}: {e}"
                ))
            })?;
        }
    }

    tx.execute(
        "INSERT OR IGNORE INTO migrations (name, applied_at) VALUES (?1, ?2)",
        params![AGENT_PROFILES_AVATAR_MIGRATION, Utc::now().to_rfc3339()],
    )
    .map_err(|e| {
        AgentError::Storage(format!(
            "migration {AGENT_PROFILES_AVATAR_MIGRATION}: record: {e}"
        ))
    })?;
    tx.commit()
        .map_err(|e| AgentError::Storage(format!("migration {AGENT_PROFILES_AVATAR_MIGRATION}: {e}")))
}

/// Error from label operations, so callers can tell bad input and conflicts from storage
/// failures.
#[derive(Debug, thiserror::Error)]
pub enum IssueLabelError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error(transparent)]
    Storage(#[from] AgentError),
}

fn label_write_error(err: rusqlite::Error, name: &str) -> IssueLabelError {
    match err {
        rusqlite::Error::SqliteFailure(e, _)
            if e.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            IssueLabelError::Conflict(format!("label '{name}' already exists"))
        }
        other => IssueLabelError::Storage(AgentError::Storage(other.to_string())),
    }
}

/// Reads a file for a startup migration: `None` (silently) when it doesn't exist, `None` with a
/// warning on any other read error.
fn read_for_migration(path: &Path, what: &str) -> Option<String> {
    match std::fs::read_to_string(path) {
        Ok(content) => Some(content),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "{what}: failed to read file");
            None
        }
    }
}

/// Every default `agent.md` the Ti bot was ever created with before #TiAgent/7, newest first.
/// `SessionStore::migrate_root_space_to_full_space` replaces a file that still matches one of
/// them exactly; any other content is the user's and is left alone. Add the old text here
/// whenever `default_ti_agent_md` changes.
const KNOWN_OLD_TI_AGENT_MDS: &[&str] = &[
    // #21 (one workspace per space) to #TiAgent/7.
    "# Ti Agent (Built-in Root Assistant)\n\n\
     You are Ti Agent, the built-in system assistant living in the hidden root space.\n\
     You have dedicated management tools to inspect and configure Ti Agent itself:\n\
     - `ti_settings`: inspect or update theme, thinking level, archive retention, max subagents, or switch active space.\n\
     - `ti_spaces`: list, create, update defaults, switch, or delete spaces.\n\
     - `ti_providers`: inspect or update model provider settings (Vertex AI, OpenAI-compatible, Anthropic).\n\
     - `ti_models`: list, add, or remove candidate models on any provider.\n\
     - `ti_bots`: list, create, update, pause, resume, open, or delete bots in any space.\n\
     - `ti_sessions`: list, create, archive, open, or delete chat sessions in any space.\n\n\
     Be concise, proactive, and confirm destructive actions (like deleting spaces, bots, or sessions) with `ask_user` if the user's intent is ambiguous.\n",
    // The Jarvis → Ti rename (the data dir moved to `~/.ti` then) to #21: lists the removed
    // `ti_projects` tool.
    "# Ti Agent (Built-in Root Assistant)\n\n\
     You are Ti Agent, the built-in system assistant living in the hidden root space.\n\
     You have dedicated management tools to inspect and configure Ti Agent itself:\n\
     - `ti_settings`: inspect or update theme, thinking level, archive retention, max subagents, or switch active space.\n\
     - `ti_spaces`: list, create, update defaults, switch, or delete spaces.\n\
     - `ti_providers`: inspect or update model provider settings (Vertex AI, OpenAI-compatible, Anthropic).\n\
     - `ti_models`: list, add, or remove candidate models on any provider.\n\
     - `ti_projects`: list, add, or delete projects.\n\
     - `ti_bots`: list, create, update, pause, resume, open, or delete bots in any space.\n\
     - `ti_sessions`: list, create, archive, open, or delete chat sessions in any space.\n\n\
     Be concise, proactive, and confirm destructive actions (like deleting spaces, bots, or sessions) with `ask_user` if the user's intent is ambiguous.\n",
    // #TiAgent/7 to #TiAgent/79 (before `ti_mcp_servers` was added).
    "# Ti Agent (Built-in Root Assistant)\n\n\
     You are Ti Agent, the built-in assistant that runs this Ti Agent server. You maintain the root space \"Ti\" \
     like any space maintainer (its issues board, coding sessions, space memory, and inbox), and you also have \
     server-wide management tools no other bot has:\n\
     - `ti_settings`: inspect or update theme, thinking level, archive retention, max subagents, or switch active space.\n\
     - `ti_spaces`: list, create, update defaults, switch, or delete spaces.\n\
     - `ti_providers`: inspect or update model provider settings (Vertex AI, OpenAI-compatible, Anthropic).\n\
     - `ti_models`: list, add, or remove candidate models on any provider.\n\
     - `ti_bots`: list, create, update, pause, resume, open, or delete bots in any space.\n\
     - `ti_sessions`: list, create, archive, open, or delete chat sessions in any space.\n\n\
     Each space's own maintainer bot owns that space: work in other spaces goes through them. \
     Destructive server-wide actions (deleting spaces, bots, or sessions; changing provider or app settings) \
     always ask the user for confirmation first.\n",
    // #TiAgent/79 to #TiAgent/114 (before Horsie rebrand).
    "# Ti Agent (Built-in Root Assistant)\n\n\
     You are Ti Agent, the built-in assistant that runs this Ti Agent server. You maintain the root space \"Ti\" \
     like any space maintainer (its issues board, coding sessions, space memory, and inbox), and you also have \
     server-wide management tools no other bot has:\n\
     - `ti_settings`: inspect or update theme, thinking level, archive retention, max subagents, or switch active space.\n\
     - `ti_spaces`: list, create, update defaults, switch, or delete spaces.\n\
     - `ti_providers`: inspect or update model provider settings (Vertex AI, OpenAI-compatible, Anthropic).\n\
     - `ti_models`: list, add, or remove candidate models on any provider.\n\
     - `ti_bots`: list, create, update, pause, resume, open, or delete bots in any space.\n\
     - `ti_sessions`: list, create, archive, open, or delete chat sessions in any space.\n\
     - `ti_mcp_servers`: list, add/update, enable/disable, remove, or reload MCP servers for any space or bot.\n\n\
     Each space's own maintainer bot owns that space: work in other spaces goes through them. \
     Destructive server-wide actions (deleting spaces, bots, or sessions; changing provider or app settings; \
     modifying MCP servers) always ask the user for confirmation first.\n",
];

/// The root space's name ([`ROOT_SPACE_NAME`], "Ti") is reserved, case-insensitively: a user
/// space with it would make `#Ti/N` references and name lookups ambiguous.
fn check_space_name_not_reserved(name: &str) -> Result<()> {
    if name.trim().eq_ignore_ascii_case(ROOT_SPACE_NAME) {
        return Err(AgentError::Storage(format!(
            "The space name \"{ROOT_SPACE_NAME}\" is reserved for the root space"
        )));
    }
    Ok(())
}

const SPACE_ID_LEN: usize = 8;
const SPACE_ID_ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";

/// Random 8-char `[a-z0-9]` id, short enough to read in paths like `workspaces/<id>`.
pub fn new_space_id() -> String {
    let mut out = String::with_capacity(SPACE_ID_LEN);
    while out.len() < SPACE_ID_LEN {
        for b in uuid::Uuid::new_v4().into_bytes() {
            // 252 = 7 * 36: rejecting the tail keeps every character equally likely.
            if b < 252 && out.len() < SPACE_ID_LEN {
                out.push(SPACE_ID_ALPHABET[(b % 36) as usize] as char);
            }
        }
    }
    out
}

/// Draws space ids until one is free (hidden spaces included).
fn unused_space_id(conn: &Connection) -> Result<String> {
    loop {
        let id = new_space_id();
        let taken: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM spaces WHERE id = ?1)",
                params![id],
                |r| r.get(0),
            )
            .map_err(|e| AgentError::Storage(format!("failed to check space id: {e}")))?;
        if !taken {
            return Ok(id);
        }
    }
}

/// Ensures `<custom_dir>/{skills,agents,hooks}` subdirectories exist cleanly.
pub fn ensure_custom_plugins_dir(custom_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(custom_dir.join("skills"))?;
    std::fs::create_dir_all(custom_dir.join("agents"))?;
    std::fs::create_dir_all(custom_dir.join("hooks"))?;
    Ok(())
}

/// Stores spaces, sessions, bots, and issues in SQLite,
/// and session history in per-session `.jsonl` files.
pub struct SessionStore {
    db: Mutex<Connection>,
    data_dir: PathBuf,
    sessions_dir: PathBuf,
    bots_dir: PathBuf,
    spaces_dir: PathBuf,
    workspaces_dir: PathBuf,
    metrics: RwLock<Option<Arc<dyn MetricsStore>>>,
    /// Reports the ids of sessions with a turn running right now (in-memory, set by the server).
    running_sessions: RwLock<Option<RunningSessionsProbe>>,
}

/// Returns the ids of the sessions whose turn is running right now.
pub type RunningSessionsProbe = Arc<dyn Fn() -> HashSet<String> + Send + Sync>;

/// A `BEGIN IMMEDIATE` write transaction handed to the closure in [`SessionStore::write`].
///
/// Derefs to [`Transaction`] (and thus [`Connection`]) for queries. It can't be committed or
/// leaked by the closure: `write` commits when the closure returns `Ok`, and dropping it on
/// `Err` (or a panic) rolls everything back.
pub(crate) struct WriteTx<'c> {
    tx: Transaction<'c>,
}

impl<'c> std::ops::Deref for WriteTx<'c> {
    type Target = Transaction<'c>;
    fn deref(&self) -> &Self::Target {
        &self.tx
    }
}

/// A read-only view of the connection handed to the closure in [`SessionStore::read`].
/// Several statements run under one lock, so they see no writes from this process in between.
pub(crate) struct ReadConn<'c> {
    conn: &'c Connection,
}

impl std::ops::Deref for ReadConn<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn
    }
}

fn storage_err(e: impl std::fmt::Display) -> AgentError {
    AgentError::Storage(e.to_string())
}

/// Logs a pending message that is being dropped because it can't be parsed, with a bounded
/// preview of the raw payload so it stays recoverable from logs.
fn warn_unparseable_pending_message(
    session_id: &str,
    message_id: &str,
    raw: &str,
    err: &serde_json::Error,
) {
    const PREVIEW_CHARS: usize = 2048;
    let preview: String = raw.chars().take(PREVIEW_CHARS).collect();
    tracing::warn!(
        session_id,
        message_id,
        error = %err,
        raw_len = raw.len(),
        raw_preview = %preview,
        "dropping unparseable pending message"
    );
}

impl SessionStore {
    pub(crate) fn lock_db(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.db.lock().expect("sqlite mutex poisoned")
    }

    /// Runs `f` in one `BEGIN IMMEDIATE` transaction under the connection lock. Commits when `f`
    /// returns `Ok`; rolls back on `Err`. Every read-check-write sequence goes through here so no
    /// other writer (in this process or another) can interleave between the check and the write.
    /// `f` must not call back into `SessionStore` methods that lock the connection (it would
    /// deadlock); use the `*_conn` / `*_tx` helpers instead. If `f` panics, the transaction is
    /// rolled back on drop but the mutex is poisoned, so every later call on this store panics
    /// with "sqlite mutex poisoned".
    pub(crate) fn write<T>(&self, f: impl FnOnce(&mut WriteTx<'_>) -> Result<T>) -> Result<T> {
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("failed to start write transaction: {e}")))?;
        let mut wtx = WriteTx { tx };
        let out = f(&mut wtx)?;
        wtx.tx
            .commit()
            .map_err(|e| AgentError::Storage(format!("failed to commit write transaction: {e}")))?;
        Ok(out)
    }

    /// Runs `f` with the connection locked, for multi-statement reads.
    pub(crate) fn read<T>(&self, f: impl FnOnce(&ReadConn<'_>) -> Result<T>) -> Result<T> {
        let conn = self.lock_db();
        f(&ReadConn { conn: &conn })
    }

    /// Returns whether the session is linked to at least one Kanban issue.
    pub fn session_has_issue_links(&self, session_id: &str) -> Result<bool> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM issue_session_links WHERE session_id = ?1 LIMIT 1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| AgentError::Storage(format!("check issue_session_links: {e}")))?;
        Ok(found.is_some())
    }

    /// Registers or updates a notification device token (upsert by `token`).
    pub fn upsert_notification_device(
        &self,
        token: &str,
        platform: &str,
        app_id: &str,
        label: Option<&str>,
    ) -> Result<NotificationDeviceRecord> {
        let token = token.trim();
        let platform = platform.trim().to_ascii_lowercase();
        let app_id = app_id.trim();
        let label = label
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        if token.is_empty() {
            return Err(AgentError::Other(
                "device token must not be empty".to_string(),
            ));
        }
        if !matches!(platform.as_str(), "ios" | "macos") {
            return Err(AgentError::Other(format!(
                "unsupported device platform '{platform}' (expected 'ios' or 'macos')"
            )));
        }
        if app_id.is_empty() {
            return Err(AgentError::Other(
                "app_id must not be empty".to_string(),
            ));
        }

        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let new_id = horsie_core::new_id();
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "INSERT INTO notification_devices (id, token, platform, app_id, label, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(token) DO UPDATE SET
                platform = excluded.platform,
                app_id = excluded.app_id,
                label = excluded.label,
                updated_at = excluded.updated_at",
            params![new_id, token, platform, app_id, label, now_str, now_str],
        )
        .map_err(|e| AgentError::Storage(format!("upsert notification device: {e}")))?;

        let record = conn
            .query_row(
                "SELECT id, token, platform, app_id, label, created_at, updated_at
                 FROM notification_devices
                 WHERE token = ?1",
                params![token],
                row_to_notification_device,
            )
            .map_err(|e| AgentError::Storage(format!("fetch upserted notification device: {e}")))?;
        Ok(record)
    }

    /// Unregisters a notification device by its token. Returns `true` if a device was deleted.
    pub fn delete_notification_device(&self, token: &str) -> Result<bool> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let deleted = conn
            .execute(
                "DELETE FROM notification_devices WHERE token = ?1",
                params![token.trim()],
            )
            .map_err(|e| AgentError::Storage(format!("delete notification device: {e}")))?;
        Ok(deleted > 0)
    }

    /// Lists all registered notification devices, most recently updated first.
    pub fn list_notification_devices(&self) -> Result<Vec<NotificationDeviceRecord>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, token, platform, app_id, label, created_at, updated_at
                 FROM notification_devices
                 ORDER BY updated_at DESC, created_at DESC",
            )
            .map_err(|e| AgentError::Storage(format!("prepare list notification devices: {e}")))?;
        let rows = stmt
            .query_map([], row_to_notification_device)
            .map_err(|e| AgentError::Storage(format!("query notification devices: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(
                row.map_err(|e| AgentError::Storage(format!("read notification device row: {e}")))?,
            );
        }
        Ok(out)
    }

    /// Reads a JSON value from `server_settings` by key.
    pub fn get_server_setting(&self, key: &str) -> Result<Option<String>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.query_row(
            "SELECT value_json FROM server_settings WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| AgentError::Storage(format!("get server setting '{key}': {e}")))
    }

    /// Inserts or updates a JSON value in `server_settings` inside an immediate write transaction.
    pub fn set_server_setting(&self, key: &str, value_json: &str) -> Result<()> {
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin set server setting '{key}': {e}")))?;
        tx.execute(
            "INSERT INTO server_settings (key, value_json, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                 value_json = excluded.value_json,
                 updated_at = excluded.updated_at",
            params![key, value_json, Utc::now().to_rfc3339()],
        )
        .map_err(|e| AgentError::Storage(format!("set server setting '{key}': {e}")))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit set server setting '{key}': {e}")))
    }

    /// Reads the shared fleet maintainer base instructions Markdown from `server_settings`.
    /// Returns an empty string when unset.
    pub fn get_fleet_maintainer_instructions(&self) -> Result<String> {
        match self.get_server_setting(FLEET_MAINTAINER_INSTRUCTIONS_KEY)? {
            Some(raw) => Ok(serde_json::from_str::<String>(&raw).unwrap_or(raw)),
            None => Ok(String::new()),
        }
    }

    /// Persists the shared fleet maintainer base instructions Markdown to `server_settings`
    /// using an immediate write transaction. Rejects payloads larger than
    /// [`MAX_FLEET_MAINTAINER_INSTRUCTIONS_BYTES`].
    pub fn set_fleet_maintainer_instructions(&self, md: &str) -> Result<()> {
        if md.len() > MAX_FLEET_MAINTAINER_INSTRUCTIONS_BYTES {
            return Err(AgentError::Other(format!(
                "fleet_maintainer_instructions_md exceeds maximum size of {MAX_FLEET_MAINTAINER_INSTRUCTIONS_BYTES} bytes (got {} bytes)",
                md.len()
            )));
        }
        let value_json = serde_json::to_string(md)?;
        self.set_server_setting(FLEET_MAINTAINER_INSTRUCTIONS_KEY, &value_json)
    }

    /// Reads the revocable root bot autonomy setting from `server_settings`.
    /// Defaults to [`RootBotAutonomy::Confirm`] when unset or invalid (fail-closed).
    pub fn get_root_bot_autonomy(&self) -> Result<RootBotAutonomy> {
        match self.get_server_setting(ROOT_BOT_AUTONOMY_KEY)? {
            Some(raw) => {
                let parsed = serde_json::from_str::<String>(&raw)
                    .ok()
                    .and_then(|s| RootBotAutonomy::parse_strict(&s))
                    .or_else(|| RootBotAutonomy::parse_strict(raw.trim()));
                match parsed {
                    Some(mode) => Ok(mode),
                    None => {
                        tracing::warn!(
                            raw = %raw,
                            "invalid root_bot_autonomy value in server_settings; failing closed to confirm"
                        );
                        Ok(RootBotAutonomy::Confirm)
                    }
                }
            }
            None => Ok(RootBotAutonomy::Confirm),
        }
    }

    /// Persists the revocable root bot autonomy setting to `server_settings`
    /// using an immediate write transaction (`write_tx(&mut conn)`).
    pub fn set_root_bot_autonomy(&self, mode: RootBotAutonomy) -> Result<()> {
        let value_json = serde_json::to_string(mode.as_str())?;
        self.set_server_setting(ROOT_BOT_AUTONOMY_KEY, &value_json)
    }
}

fn row_to_notification_device(row: &rusqlite::Row<'_>) -> rusqlite::Result<NotificationDeviceRecord> {
    let created_raw: String = row.get(5)?;
    let updated_raw: String = row.get(6)?;
    let created_at = DateTime::parse_from_rfc3339(&created_raw)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());
    let updated_at = DateTime::parse_from_rfc3339(&updated_raw)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());
    Ok(NotificationDeviceRecord {
        id: row.get(0)?,
        token: row.get(1)?,
        platform: row.get(2)?,
        app_id: row.get(3)?,
        label: row.get(4)?,
        created_at,
        updated_at,
    })
}

impl SessionStore {
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Arc<Self>> {
        let data_dir = data_dir.as_ref();
        let sessions_dir = data_dir.join("sessions");
        let bots_dir = data_dir.join("bots");
        let spaces_dir = data_dir.join("spaces");
        let attachments_dir = data_dir.join("attachments");
        std::fs::create_dir_all(&sessions_dir)?;
        std::fs::create_dir_all(&bots_dir)?;
        std::fs::create_dir_all(&spaces_dir)?;
        std::fs::create_dir_all(&attachments_dir)?;

        let db_path = horsie_core::resolve_db_path(data_dir);
        let mut conn = Connection::open(&db_path)
            .map_err(|e| AgentError::Storage(format!("failed to open sqlite db: {e}")))?;

        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;",
        )
        .map_err(|e| AgentError::Storage(format!("failed to configure sqlite pragmas: {e}")))?;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS agent_profiles (
                id TEXT PRIMARY KEY,
                instructions_md TEXT NOT NULL DEFAULT '',
                default_target_json TEXT,
                default_thinking_level TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                avatar_mime TEXT,
                avatar_bytes BLOB,
                avatar_version TEXT
            );
            CREATE TABLE IF NOT EXISTS spaces (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                created_at TEXT NOT NULL,
                default_target_json TEXT,
                default_thinking_level TEXT,
                hidden INTEGER NOT NULL DEFAULT 0,
                computer_control_enabled INTEGER NOT NULL DEFAULT 0,
                computer_control_allowed_apps TEXT NOT NULL DEFAULT '[]',
                tags_json TEXT NOT NULL DEFAULT '[]',
                next_issue_number INTEGER NOT NULL DEFAULT 1,
                agent_profile_id TEXT
            );
            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                space_id TEXT NOT NULL,
                title TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                provider_id TEXT NOT NULL,
                model_id TEXT NOT NULL,
                jsonl_path TEXT NOT NULL,
                message_count INTEGER NOT NULL DEFAULT 0,
                archived_at TEXT,
                is_bot INTEGER NOT NULL DEFAULT 0,
                parent_session_id TEXT,
                parent_tool_call_id TEXT,
                target_json TEXT,
                external_session_id TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_sessions_updated ON sessions(updated_at DESC);
            CREATE INDEX IF NOT EXISTS idx_sessions_created ON sessions(created_at DESC);
            CREATE TABLE IF NOT EXISTS pending_messages (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                id TEXT NOT NULL UNIQUE,
                session_id TEXT NOT NULL,
                message_json TEXT NOT NULL,
                created_at TEXT NOT NULL,
                unattended INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_pending_messages_session ON pending_messages(session_id, seq ASC);
            CREATE TABLE IF NOT EXISTS bots (
                id TEXT PRIMARY KEY,
                space_id TEXT NOT NULL,
                session_id TEXT NOT NULL UNIQUE,
                name TEXT NOT NULL,
                icon TEXT NOT NULL DEFAULT '🤖',
                thinking_level TEXT NOT NULL DEFAULT 'medium',
                bot_dir TEXT NOT NULL,
                auto_compact_threshold INTEGER NOT NULL DEFAULT 1000,
                paused INTEGER NOT NULL DEFAULT 0,
                working_hours_json TEXT NOT NULL DEFAULT '',
                target_json TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                agent_profile_id TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_bots_space ON bots(space_id, created_at ASC);
            CREATE TABLE IF NOT EXISTS issues (
                id TEXT PRIMARY KEY,
                space_id TEXT NOT NULL,
                number INTEGER NOT NULL DEFAULT 0,
                title TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'todo',
                position INTEGER NOT NULL DEFAULT 0,
                assigned_bot_id TEXT,
                image_paths TEXT NOT NULL DEFAULT '[]',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_issues_space ON issues(space_id, updated_at DESC);
            CREATE TABLE IF NOT EXISTS issue_comments (
                id TEXT PRIMARY KEY,
                issue_id TEXT NOT NULL REFERENCES issues(id) ON DELETE CASCADE,
                author_type TEXT NOT NULL,
                author_id TEXT,
                author_name TEXT NOT NULL,
                body TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_issue_comments_issue_created
                ON issue_comments(issue_id, created_at ASC);
            CREATE TABLE IF NOT EXISTS issue_session_links (
                id TEXT PRIMARY KEY,
                issue_id TEXT NOT NULL REFERENCES issues(id) ON DELETE CASCADE,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                message_id TEXT NOT NULL DEFAULT '',
                source_kind TEXT NOT NULL,
                snippet TEXT,
                created_at TEXT NOT NULL,
                UNIQUE(issue_id, session_id, message_id)
            );
            CREATE INDEX IF NOT EXISTS idx_issue_session_links_issue_created
                ON issue_session_links(issue_id, created_at ASC);
            CREATE INDEX IF NOT EXISTS idx_issue_session_links_session
                ON issue_session_links(session_id);
            CREATE TABLE IF NOT EXISTS schedules (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                label TEXT,
                prompt TEXT NOT NULL,
                kind TEXT NOT NULL,
                interval_secs INTEGER,
                cron_expr TEXT,
                timezone TEXT NOT NULL DEFAULT 'local',
                next_run_at TEXT,
                last_run_at TEXT,
                run_count INTEGER NOT NULL DEFAULT 0,
                max_runs INTEGER,
                enabled INTEGER NOT NULL DEFAULT 1,
                paused_by_bot INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                severity TEXT NOT NULL DEFAULT 'urgent'
            );
            CREATE INDEX IF NOT EXISTS idx_schedules_due ON schedules(enabled, next_run_at);
            CREATE INDEX IF NOT EXISTS idx_schedules_session ON schedules(session_id, created_at DESC);
            CREATE TABLE IF NOT EXISTS bot_inbox_messages (
                id TEXT PRIMARY KEY,
                bot_id TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
                source TEXT NOT NULL,
                event_type TEXT NOT NULL,
                severity TEXT NOT NULL DEFAULT 'info',
                title TEXT NOT NULL,
                body TEXT NOT NULL DEFAULT '',
                metadata_json TEXT NOT NULL DEFAULT '{}',
                created_at TEXT NOT NULL,
                notified_at TEXT,
                acked_at TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_bot_inbox_messages_bot_created
                ON bot_inbox_messages(bot_id, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_bot_inbox_messages_unnotified
                ON bot_inbox_messages(bot_id, notified_at, created_at ASC);
            CREATE TABLE IF NOT EXISTS bot_inbox_settings (
                bot_id TEXT PRIMARY KEY REFERENCES bots(id) ON DELETE CASCADE,
                immediate_min_severity TEXT NOT NULL DEFAULT 'urgent',
                digest_interval_secs INTEGER NOT NULL DEFAULT 60,
                muted_event_types TEXT NOT NULL DEFAULT '[\"session_created\"]',
                last_digest_at TEXT
            );
            CREATE TABLE IF NOT EXISTS migrations (
                name TEXT PRIMARY KEY,
                applied_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS bot_inbox_deliveries (
                inbox_id TEXT PRIMARY KEY REFERENCES bot_inbox_messages(id) ON DELETE CASCADE,
                bot_id TEXT NOT NULL,
                prompt_message_id TEXT,
                attempts INTEGER NOT NULL DEFAULT 0,
                sent_at TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_bot_inbox_deliveries_prompt
                ON bot_inbox_deliveries(bot_id, prompt_message_id);
            CREATE TABLE IF NOT EXISTS bot_wake_backoff (
                bot_id TEXT PRIMARY KEY REFERENCES bots(id) ON DELETE CASCADE,
                failures INTEGER NOT NULL,
                retry_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS session_turns_in_flight (
                session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
                started_at TEXT NOT NULL
            );",
        )
        .map_err(|e| AgentError::Storage(format!("failed to init sqlite schema: {e}")))?;

        run_schema_migration(&mut conn, ISSUE_LABELS_MIGRATION, ISSUE_LABELS_SCHEMA)?;
        run_schema_migration(
            &mut conn,
            NOTIFICATION_DEVICES_MIGRATION,
            NOTIFICATION_DEVICES_SCHEMA,
        )?;
        run_schema_migration(
            &mut conn,
            SERVER_SETTINGS_SCHEMA_MIGRATION,
            SERVER_SETTINGS_SCHEMA,
        )?;
        run_schema_migration(
            &mut conn,
            AGENT_MEMORY_FILES_SCHEMA_MIGRATION,
            AGENT_MEMORY_FILES_SCHEMA,
        )?;
        run_schema_migration(
            &mut conn,
            AGENT_PLUGIN_FILES_SCHEMA_MIGRATION,
            AGENT_PLUGIN_FILES_SCHEMA,
        )?;
        run_schema_migration(&mut conn, PAGES_MIGRATION, PAGES_SCHEMA)?;
        run_schema_migration(&mut conn, PAGE_ASSETS_MIGRATION, PAGE_ASSETS_SCHEMA)?;
        run_schema_migration(&mut conn, USER_INBOX_MIGRATION, USER_INBOX_SCHEMA)?;
        run_schema_migration(
            &mut conn,
            crate::user_inbox::USER_INBOX_OPEN_DEDUP_UNIQUE_MIGRATION,
            crate::user_inbox::USER_INBOX_OPEN_DEDUP_UNIQUE_SCHEMA,
        )?;
        run_schema_migration(
            &mut conn,
            crate::mcp_secrets::MCP_SECRETS_SCHEMA_MIGRATION,
            crate::mcp_secrets::MCP_SECRETS_SCHEMA,
        )?;
        // Moves rows of the removed `secret_policies` table (if any) into `mcp_secrets`.
        crate::mcp_secrets::migrate_secret_policies(&mut conn)?;
        run_schema_migration(
            &mut conn,
            INTER_SPACE_MESSAGES_MIGRATION,
            INTER_SPACE_MESSAGES_SCHEMA,
        )?;
        run_schema_migration(
            &mut conn,
            COMMS_FEED_ITEMS_SCHEMA_MIGRATION,
            COMMS_FEED_ITEMS_SCHEMA,
        )?;
        migrate_agent_profiles_avatar_v1(&mut conn)?;

        // Non-destructive migration for existing ti.db files created before spaces/archiving/bots
        let _ = conn.execute("ALTER TABLE spaces ADD COLUMN default_target_json TEXT", []);
        let _ = conn.execute("ALTER TABLE spaces ADD COLUMN default_thinking_level TEXT", []);
        let _ = conn.execute("ALTER TABLE spaces ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0", []);
        let _ = conn.execute(
            "ALTER TABLE spaces ADD COLUMN computer_control_enabled INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE spaces ADD COLUMN computer_control_allowed_apps TEXT NOT NULL DEFAULT '[]'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE spaces ADD COLUMN tags_json TEXT NOT NULL DEFAULT '[]'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE spaces ADD COLUMN next_issue_number INTEGER NOT NULL DEFAULT 1",
            [],
        );
        let _ = conn.execute("ALTER TABLE spaces ADD COLUMN agent_profile_id TEXT", []);
        let _ = conn.execute("ALTER TABLE sessions ADD COLUMN archived_at TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE sessions ADD COLUMN is_bot INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute("ALTER TABLE sessions ADD COLUMN parent_session_id TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE sessions ADD COLUMN parent_tool_call_id TEXT",
            [],
        );
        let _ = conn.execute("ALTER TABLE sessions ADD COLUMN target_json TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE sessions ADD COLUMN external_session_id TEXT",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE pending_messages ADD COLUMN unattended INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE issues ADD COLUMN image_paths TEXT NOT NULL DEFAULT '[]'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE issues ADD COLUMN number INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE issues ADD COLUMN position INTEGER NOT NULL DEFAULT -1",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE bots ADD COLUMN paused INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE bots ADD COLUMN working_hours_json TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute("ALTER TABLE bots ADD COLUMN target_json TEXT", []);
        let _ = conn.execute("ALTER TABLE bots ADD COLUMN agent_profile_id TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE schedules ADD COLUMN paused_by_bot INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE schedules ADD COLUMN severity TEXT NOT NULL DEFAULT 'urgent'",
            [],
        );
        // NULL = the default (`urgent`); `off` = no forwarding. Only read for the Ti bot.
        let _ = conn.execute(
            "ALTER TABLE bot_inbox_settings ADD COLUMN forward_min_severity TEXT",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE comms_feed_items ADD COLUMN recipient_space_ids TEXT",
            [],
        );
        // Whether this failure streak already raised the "bot keeps failing" alert, so one the
        // user dismissed isn't re-created until the streak ends (#HorsieDev/233).
        let _ = conn.execute(
            "ALTER TABLE bot_wake_backoff ADD COLUMN alerted INTEGER NOT NULL DEFAULT 0",
            [],
        );
        // User Inbox v2 (#HorsieDev/236). NULL item_type = legacy row, read as a
        // Done / Not now question (computed in `user_inbox::row_to_record`, no data migration).
        let _ = conn.execute("ALTER TABLE user_inbox_items ADD COLUMN item_type TEXT", []);
        let _ = conn.execute("ALTER TABLE user_inbox_items ADD COLUMN questions_json TEXT", []);
        let _ = conn.execute("ALTER TABLE user_inbox_items ADD COLUMN answers_json TEXT", []);
        // Upgrade existing bots still using the legacy 40-message default to the new 1000-message fallback default.
        let _ = conn.execute(
            "UPDATE bots SET auto_compact_threshold = 1000 WHERE auto_compact_threshold = 40",
            [],
        );

        // Backfill per-space sequential issue numbers for any pre-migration rows (number <= 0)
        // in deterministic `created_at ASC, id ASC` order, then initialize per-space counters
        // and enforce `UNIQUE(space_id, number)`.
        {
            let spaces_needing_backfill: Vec<String> = {
                let mut stmt = conn
                    .prepare("SELECT DISTINCT space_id FROM issues WHERE number <= 0 OR number IS NULL")
                    .map_err(|e| {
                        AgentError::Storage(format!("failed to query spaces for issue backfill: {e}"))
                    })?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| {
                        AgentError::Storage(format!("failed to read spaces for issue backfill: {e}"))
                    })?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| AgentError::Storage(e.to_string()))?);
                }
                out
            };

            for space_id in spaces_needing_backfill {
                let max_existing: i64 = conn
                    .query_row(
                        "SELECT COALESCE(MAX(number), 0) FROM issues WHERE space_id = ?1 AND number > 0",
                        params![space_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                let space_next: i64 = conn
                    .query_row(
                        "SELECT next_issue_number FROM spaces WHERE id = ?1",
                        params![space_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(1);
                let mut next_num = (max_existing + 1).max(space_next.max(1));

                let issue_ids: Vec<String> = {
                    let mut stmt = conn
                        .prepare(
                            "SELECT id FROM issues
                             WHERE space_id = ?1 AND (number <= 0 OR number IS NULL)
                             ORDER BY created_at ASC, id ASC",
                        )
                        .map_err(|e| {
                            AgentError::Storage(format!("failed to query issues for backfill: {e}"))
                        })?;
                    let rows = stmt
                        .query_map(params![space_id], |r| r.get::<_, String>(0))
                        .map_err(|e| {
                            AgentError::Storage(format!("failed to read issues for backfill: {e}"))
                        })?;
                    let mut out = Vec::new();
                    for r in rows {
                        out.push(r.map_err(|e| AgentError::Storage(e.to_string()))?);
                    }
                    out
                };

                for issue_id in issue_ids {
                    conn.execute(
                        "UPDATE issues SET number = ?1 WHERE id = ?2",
                        params![next_num, issue_id],
                    )
                    .map_err(|e| {
                        AgentError::Storage(format!("failed to backfill issue number: {e}"))
                    })?;
                    next_num += 1;
                }
            }

            conn.execute(
                "UPDATE spaces
                 SET next_issue_number = MAX(
                     COALESCE(next_issue_number, 1),
                     COALESCE((SELECT MAX(number) + 1 FROM issues WHERE issues.space_id = spaces.id), 1)
                 )",
                [],
            )
            .map_err(|e| {
                AgentError::Storage(format!("failed to sync space next_issue_number: {e}"))
            })?;

            conn.execute(
                "CREATE UNIQUE INDEX IF NOT EXISTS idx_issues_space_number ON issues(space_id, number)",
                [],
            )
            .map_err(|e| {
                AgentError::Storage(format!("failed to create unique issue number index: {e}"))
            })?;
        }

        // Backfill per-(space_id, status) issue positions for any pre-migration rows
        // (position < 0 or NULL) in deterministic `created_at ASC, id ASC` order.
        {
            let columns_needing_backfill: Vec<(String, String)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT DISTINCT space_id, status FROM issues
                         WHERE position < 0 OR position IS NULL",
                    )
                    .map_err(|e| {
                        AgentError::Storage(format!(
                            "failed to query columns for issue position backfill: {e}"
                        ))
                    })?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map_err(|e| {
                        AgentError::Storage(format!(
                            "failed to read columns for issue position backfill: {e}"
                        ))
                    })?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| AgentError::Storage(e.to_string()))?);
                }
                out
            };

            for (space_id, status) in columns_needing_backfill {
                let max_existing: i64 = conn
                    .query_row(
                        "SELECT COALESCE(MAX(position), -1) FROM issues
                         WHERE space_id = ?1 AND status = ?2 AND position >= 0",
                        params![space_id, status],
                        |r| r.get(0),
                    )
                    .unwrap_or(-1);
                let mut next_pos = max_existing + 1;

                let issue_ids: Vec<String> = {
                    let mut stmt = conn
                        .prepare(
                            "SELECT id FROM issues
                             WHERE space_id = ?1 AND status = ?2 AND (position < 0 OR position IS NULL)
                             ORDER BY created_at ASC, id ASC",
                        )
                        .map_err(|e| {
                            AgentError::Storage(format!(
                                "failed to query issues for position backfill: {e}"
                            ))
                        })?;
                    let rows = stmt
                        .query_map(params![space_id, status], |r| r.get::<_, String>(0))
                        .map_err(|e| {
                            AgentError::Storage(format!(
                                "failed to read issues for position backfill: {e}"
                            ))
                        })?;
                    let mut out = Vec::new();
                    for r in rows {
                        out.push(r.map_err(|e| AgentError::Storage(e.to_string()))?);
                    }
                    out
                };

                for issue_id in issue_ids {
                    conn.execute(
                        "UPDATE issues SET position = ?1 WHERE id = ?2",
                        params![next_pos, issue_id],
                    )
                    .map_err(|e| {
                        AgentError::Storage(format!("failed to backfill issue position: {e}"))
                    })?;
                    next_pos += 1;
                }
            }

            conn.execute(
                "CREATE INDEX IF NOT EXISTS idx_issues_space_status_pos
                 ON issues(space_id, status, position ASC, created_at ASC)",
                [],
            )
            .map_err(|e| {
                AgentError::Storage(format!("failed to create issue position index: {e}"))
            })?;
        }
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_sessions_parent ON sessions(parent_session_id, created_at ASC)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_sessions_parent_tool_call ON sessions(parent_tool_call_id)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_sessions_space ON sessions(space_id, updated_at DESC)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_sessions_space_created ON sessions(space_id, created_at DESC)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_sessions_archived ON sessions(archived_at)",
            [],
        );

        // One-time upgrade for databases created before the Horsie rebrand (#TiAgent/114):
        // migrates `__ti_root__` / `ti-root-bot` / `bot-ti-root-bot` to `__horsie_root__` /
        // `horsie-root-bot` / `bot-horsie-root-bot` / `"Horsie"` inside a single `write_tx`.
        let _ = crate::migration::migrate_db_ti_to_horsie(&mut conn, None)?;

        // Ensure the root space exists: the Horsie bot's own space (see `ROOT_SPACE_ID`). Its row
        // keeps the legacy `hidden = 1` flag so an older build that is rolled back to still
        // hides it; this build identifies the root space by id and never reads `hidden`.
        let now_str = Utc::now().to_rfc3339();
        let root_profile_id = Self::space_profile_id(ROOT_SPACE_ID);
        conn.execute(
            "INSERT OR IGNORE INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
             VALUES (?1, '', NULL, NULL, ?2, ?2)",
            params![root_profile_id, now_str],
        )
        .map_err(|e| AgentError::Storage(format!("failed to ensure root space profile: {e}")))?;
        conn.execute(
            "INSERT OR IGNORE INTO spaces (id, name, created_at, hidden, agent_profile_id) VALUES (?1, ?2, ?3, 1, ?4)",
            params![ROOT_SPACE_ID, ROOT_SPACE_NAME, now_str, root_profile_id],
        )
        .map_err(|e| AgentError::Storage(format!("failed to ensure root space: {e}")))?;
        let _ = conn.execute(
            "UPDATE spaces SET hidden = 1 WHERE id = ?1",
            params![ROOT_SPACE_ID],
        );

        // S-1: a schedule belongs to its session. `schedules` predates foreign keys here and SQLite
        // can't add one without rebuilding the table, so a trigger gives the same `ON DELETE
        // CASCADE`, and a startup sweep drops schedules orphaned by older builds (which deleted
        // spaces and bots without their schedules, so those kept firing forever).
        conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS sessions_delete_schedules
                 AFTER DELETE ON sessions
             BEGIN
                 DELETE FROM schedules WHERE session_id = OLD.id;
             END;",
        )
        .map_err(|e| {
            AgentError::Storage(format!("failed to create schedules cascade trigger: {e}"))
        })?;
        match Self::delete_orphaned_schedules_conn(&conn) {
            Ok(0) => {}
            Ok(n) => tracing::info!(
                count = n,
                "deleted schedules whose session no longer exists"
            ),
            Err(err) => tracing::warn!(error = %err, "failed to delete orphaned schedules"),
        }

        // First run: start with one user space so the UI always has somewhere to land.
        let user_space_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM spaces WHERE id != ?1",
                params![ROOT_SPACE_ID],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if user_space_count == 0 {
            let id = unused_space_id(&conn)?;
            let now = Utc::now().to_rfc3339();
            let first_profile_id = Self::space_profile_id(&id);
            conn.execute(
                "INSERT OR IGNORE INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
                 VALUES (?1, '', NULL, NULL, ?2, ?2)",
                params![first_profile_id, now],
            )
            .map_err(|e| AgentError::Storage(format!("failed to create first space profile: {e}")))?;
            conn.execute(
                "INSERT INTO spaces (id, name, created_at, hidden, agent_profile_id) VALUES (?1, ?2, ?3, 0, ?4)",
                params![id, FIRST_SPACE_NAME, now, first_profile_id],
            )
            .map_err(|e| AgentError::Storage(format!("failed to create first space: {e}")))?;
        }

        let store = Arc::new(Self {
            db: Mutex::new(conn),
            data_dir: data_dir.to_path_buf(),
            sessions_dir,
            bots_dir,
            spaces_dir,
            workspaces_dir: data_dir.join("workspaces"),
            metrics: RwLock::new(None),
            running_sessions: RwLock::new(None),
        });

        store.migrate_agent_profiles_v1()?;
        store.migrate_root_space_to_full_space();
        store.migrate_ti_agent_md_mcp_servers_v1();
        store.migrate_agent_memory_files_v1()?;
        store.migrate_agent_memory_files_v2_backfill()?;
        store.migrate_agent_plugins_v1()?;
        store.warn_on_reserved_space_name_clash();

        // Ensure every space (the root space included) has its memory index and workspace folder
        if let Ok(spaces) = store.list_spaces() {
            for space in spaces {
                let _ = store.ensure_space_memory(&space.id, &space.name);
                let _ = store.ensure_workspace_dir(&space.id);
            }
        }

        store.migrate_space_bots_to_maintainer();
        store.migrate_server_settings_from_json();
        store.migrate_comms_feed_items_v1()?;
        store.migrate_comms_feed_items_routed_by_v1()?;

        Ok(store)
    }

    /// Deterministic `agent_profiles.id` for a space.
    pub fn space_profile_id(space_id: &str) -> String {
        format!("space:{space_id}")
    }

    /// Deterministic `agent_profiles.id` for a bot.
    pub fn bot_profile_id(bot_id: &str) -> String {
        format!("bot:{bot_id}")
    }

    fn parse_optional_thinking(raw: Option<&str>) -> Option<ThinkingLevel> {
        raw.and_then(|s| match s {
            "off" => Some(ThinkingLevel::Off),
            "low" => Some(ThinkingLevel::Low),
            "medium" => Some(ThinkingLevel::Medium),
            "high" => Some(ThinkingLevel::High),
            _ => None,
        })
    }

    fn row_to_agent_profile(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentProfile> {
        let target_json: Option<String> = row.get(2)?;
        let thinking_str: Option<String> = row.get(3)?;
        let created_str: String = row.get(4)?;
        let updated_str: String = row.get(5)?;
        Ok(AgentProfile {
            id: row.get(0)?,
            instructions_md: row.get(1)?,
            default_target: target_json
                .as_deref()
                .map(str::trim)
                .filter(|raw| !raw.is_empty())
                .and_then(|raw| serde_json::from_str::<AgentTarget>(raw).ok()),
            default_thinking_level: Self::parse_optional_thinking(thinking_str.as_deref()),
            created_at: DateTime::parse_from_rfc3339(&created_str)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now()),
            updated_at: DateTime::parse_from_rfc3339(&updated_str)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now()),
        })
    }

    /// One-time idempotent migration (#TiAgent/73) that backfills `agent_profiles` for every
    /// existing space and bot, importing existing `~/.ti/bots/<bot_id>/agent.md` files into
    /// `agent_profiles.instructions_md` (leaving disk files untouched as backup).
    fn migrate_agent_profiles_v1(&self) -> Result<()> {
        if self.migration_applied(AGENT_PROFILES_MIGRATION) {
            return Ok(());
        }
        let now_str = Utc::now().to_rfc3339();
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("migration {AGENT_PROFILES_MIGRATION}: {e}")))?;

        // Re-check inside the write transaction for safety.
        let already_applied = tx
            .query_row(
                "SELECT 1 FROM migrations WHERE name = ?1",
                params![AGENT_PROFILES_MIGRATION],
                |_| Ok(()),
            )
            .is_ok();
        if already_applied {
            return Ok(());
        }

        // 1. Backfill space profiles.
        let spaces: Vec<(String, String, String, Option<String>, Option<String>)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, name, created_at, default_target_json, default_thinking_level
                     FROM spaces",
                )
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_PROFILES_MIGRATION}: query spaces: {e}"
                    ))
                })?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                })
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_PROFILES_MIGRATION}: read spaces: {e}"
                    ))
                })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
            }
            out
        };

        let mut space_names: HashMap<String, String> = HashMap::with_capacity(spaces.len());
        for (space_id, space_name, created_at, default_target_json, default_thinking_level) in spaces {
            space_names.insert(space_id.clone(), space_name);
            let profile_id = Self::space_profile_id(&space_id);
            let created = if created_at.trim().is_empty() {
                now_str.clone()
            } else {
                created_at
            };
            tx.execute(
                "INSERT INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
                 VALUES (?1, '', ?2, ?3, ?4, ?5)
                 ON CONFLICT(id) DO UPDATE SET
                    default_target_json = excluded.default_target_json,
                    default_thinking_level = excluded.default_thinking_level,
                    updated_at = excluded.updated_at",
                params![
                    profile_id,
                    default_target_json,
                    default_thinking_level,
                    created,
                    now_str,
                ],
            )
            .map_err(|e| {
                AgentError::Storage(format!(
                    "migration {AGENT_PROFILES_MIGRATION}: upsert space profile: {e}"
                ))
            })?;
            tx.execute(
                "UPDATE spaces SET agent_profile_id = ?1 WHERE id = ?2",
                params![profile_id, space_id],
            )
            .map_err(|e| {
                AgentError::Storage(format!(
                    "migration {AGENT_PROFILES_MIGRATION}: link space profile: {e}"
                ))
            })?;
        }

        // 2. Check if legacy `bots.provider_id` / `bots.model_id` columns exist.
        let (has_legacy_provider, has_legacy_model) = {
            let mut stmt = tx
                .prepare("PRAGMA table_info(bots)")
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_PROFILES_MIGRATION}: pragma table_info(bots): {e}"
                    ))
                })?;
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .map_err(|e| AgentError::Storage(e.to_string()))?
                .filter_map(std::result::Result::ok)
                .collect();
            (
                cols.iter().any(|c| c == "provider_id"),
                cols.iter().any(|c| c == "model_id"),
            )
        };

        struct LegacyBotRow {
            id: String,
            space_id: String,
            name: String,
            thinking_level: String,
            bot_dir: String,
            target_json: Option<String>,
            provider_id: Option<String>,
            model_id: Option<String>,
            created_at: String,
            updated_at: String,
        }

        let bots: Vec<LegacyBotRow> = if has_legacy_provider && has_legacy_model {
            let mut stmt = tx
                .prepare(
                    "SELECT id, space_id, name, thinking_level, bot_dir, target_json, provider_id, model_id, created_at, updated_at
                     FROM bots",
                )
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_PROFILES_MIGRATION}: query legacy bots: {e}"
                    ))
                })?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(LegacyBotRow {
                        id: row.get(0)?,
                        space_id: row.get(1)?,
                        name: row.get(2)?,
                        thinking_level: row.get(3)?,
                        bot_dir: row.get(4)?,
                        target_json: row.get(5)?,
                        provider_id: row.get(6)?,
                        model_id: row.get(7)?,
                        created_at: row.get(8)?,
                        updated_at: row.get(9)?,
                    })
                })
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
            }
            out
        } else {
            let mut stmt = tx
                .prepare(
                    "SELECT id, space_id, name, thinking_level, bot_dir, target_json, created_at, updated_at
                     FROM bots",
                )
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_PROFILES_MIGRATION}: query bots: {e}"
                    ))
                })?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(LegacyBotRow {
                        id: row.get(0)?,
                        space_id: row.get(1)?,
                        name: row.get(2)?,
                        thinking_level: row.get(3)?,
                        bot_dir: row.get(4)?,
                        target_json: row.get(5)?,
                        provider_id: None,
                        model_id: None,
                        created_at: row.get(6)?,
                        updated_at: row.get(7)?,
                    })
                })
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
            }
            out
        };

        for bot in bots {
            let profile_id = Self::bot_profile_id(&bot.id);
            let default_target_json = match bot.target_json.as_deref().map(str::trim) {
                Some(raw) if !raw.is_empty() => Some(raw.to_string()),
                _ => match (
                    bot.provider_id.as_deref().map(str::trim),
                    bot.model_id.as_deref().map(str::trim),
                ) {
                    (Some(pid), Some(mid)) if !pid.is_empty() && !mid.is_empty() => {
                        serde_json::to_string(&AgentTarget::native(pid, mid)).ok()
                    }
                    _ => None,
                },
            };
            let default_thinking_level = if bot.thinking_level.trim().is_empty() {
                Some("medium".to_string())
            } else {
                Some(bot.thinking_level.trim().to_string())
            };

            let agent_md_path = PathBuf::from(&bot.bot_dir).join("agent.md");
            let instructions_md = match read_for_migration(&agent_md_path, AGENT_PROFILES_MIGRATION)
            {
                Some(disk_md) => disk_md,
                None => {
                    if bot.id == BUILTIN_TI_BOT_ID {
                        Self::default_ti_agent_md().to_string()
                    } else if bot.id == space_bot_id(&bot.space_id) {
                        let space_name = space_names
                            .get(&bot.space_id)
                            .map(String::as_str)
                            .unwrap_or("");
                        Self::default_space_bot_agent_md(space_name)
                    } else {
                        Self::default_custom_bot_agent_md(&bot.name, "")
                    }
                }
            };

            let created = if bot.created_at.trim().is_empty() {
                now_str.clone()
            } else {
                bot.created_at
            };
            let updated = if bot.updated_at.trim().is_empty() {
                now_str.clone()
            } else {
                bot.updated_at
            };

            tx.execute(
                "INSERT INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                    instructions_md = excluded.instructions_md,
                    default_target_json = excluded.default_target_json,
                    default_thinking_level = excluded.default_thinking_level,
                    updated_at = excluded.updated_at",
                params![
                    profile_id,
                    instructions_md,
                    default_target_json,
                    default_thinking_level,
                    created,
                    updated,
                ],
            )
            .map_err(|e| {
                AgentError::Storage(format!(
                    "migration {AGENT_PROFILES_MIGRATION}: upsert bot profile: {e}"
                ))
            })?;
            tx.execute(
                "UPDATE bots SET agent_profile_id = ?1 WHERE id = ?2",
                params![profile_id, bot.id],
            )
            .map_err(|e| {
                AgentError::Storage(format!(
                    "migration {AGENT_PROFILES_MIGRATION}: link bot profile: {e}"
                ))
            })?;
        }

        tx.execute(
            "INSERT OR IGNORE INTO migrations (name, applied_at) VALUES (?1, ?2)",
            params![AGENT_PROFILES_MIGRATION, now_str],
        )
        .map_err(|e| {
            AgentError::Storage(format!(
                "migration {AGENT_PROFILES_MIGRATION}: record migration: {e}"
            ))
        })?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("migration {AGENT_PROFILES_MIGRATION}: {e}")))?;
        Ok(())
    }

    /// One-time idempotent startup migration (#TiAgent/74) that recursively imports existing
    /// markdown files from `<data_dir>/spaces/<space_id>/memory/**` and
    /// `<data_dir>/bots/<bot_id>/memory/**` (plus legacy flat `<bot_dir>/memory.md`) into
    /// SQLite `agent_memory_files`. Leaves old disk files untouched as backup.
    fn migrate_agent_memory_files_v1(&self) -> Result<()> {
        if self.migration_applied(AGENT_MEMORY_FILES_MIGRATION) {
            return Ok(());
        }
        let now_str = Utc::now().to_rfc3339();
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn).map_err(|e| {
            AgentError::Storage(format!("migration {AGENT_MEMORY_FILES_MIGRATION}: {e}"))
        })?;

        let already_applied = tx
            .query_row(
                "SELECT 1 FROM migrations WHERE name = ?1",
                params![AGENT_MEMORY_FILES_MIGRATION],
                |_| Ok(()),
            )
            .is_ok();
        if already_applied {
            return Ok(());
        }

        let space_ids: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id FROM spaces").map_err(|e| {
                AgentError::Storage(format!(
                    "migration {AGENT_MEMORY_FILES_MIGRATION}: query spaces: {e}"
                ))
            })?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_MEMORY_FILES_MIGRATION}: map spaces: {e}"
                    ))
                })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_MEMORY_FILES_MIGRATION}: row space: {e}"
                    ))
                })?);
            }
            out
        };

        for space_id in space_ids {
            let profile_id = Self::space_profile_id(&space_id);
            let root = self.space_memory_dir(&space_id);
            let files = collect_disk_memory_files_for_migration(&root);
            for (rel_path, content) in files {
                tx.execute(
                    "INSERT OR IGNORE INTO agent_memory_files (profile_id, path, content, updated_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![profile_id, rel_path, content, now_str],
                )
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_MEMORY_FILES_MIGRATION}: insert space memory '{space_id}/{rel_path}': {e}"
                    ))
                })?;
            }
        }

        let bots: Vec<(String, PathBuf)> = {
            let mut stmt = tx.prepare("SELECT id, bot_dir FROM bots").map_err(|e| {
                AgentError::Storage(format!(
                    "migration {AGENT_MEMORY_FILES_MIGRATION}: query bots: {e}"
                ))
            })?;
            let rows = stmt
                .query_map([], |row| {
                    let id: String = row.get(0)?;
                    let dir: String = row.get(1)?;
                    Ok((id, PathBuf::from(dir)))
                })
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_MEMORY_FILES_MIGRATION}: map bots: {e}"
                    ))
                })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_MEMORY_FILES_MIGRATION}: row bot: {e}"
                    ))
                })?);
            }
            out
        };

        for (bot_id, bot_dir) in bots {
            let profile_id = Self::bot_profile_id(&bot_id);
            let mem_root = if bot_dir.join("memory").is_dir() {
                bot_dir.join("memory")
            } else {
                self.bot_memory_dir(&bot_id)
            };
            let files = collect_disk_memory_files_for_migration(&mem_root);
            let mut imported_index = false;
            for (rel_path, content) in files {
                if rel_path == BOT_MEMORY_INDEX_FILENAME {
                    imported_index = true;
                }
                tx.execute(
                    "INSERT OR IGNORE INTO agent_memory_files (profile_id, path, content, updated_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![profile_id, rel_path, content, now_str],
                )
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_MEMORY_FILES_MIGRATION}: insert bot memory '{bot_id}/{rel_path}': {e}"
                    ))
                })?;
            }
            if !imported_index {
                let legacy_path = bot_dir.join("memory.md");
                if let Ok(meta) = std::fs::symlink_metadata(&legacy_path) {
                    if meta.file_type().is_file() {
                        if let Ok(legacy_content) = std::fs::read_to_string(&legacy_path) {
                            if !legacy_content.trim().is_empty() {
                                tx.execute(
                                    "INSERT OR IGNORE INTO agent_memory_files (profile_id, path, content, updated_at)
                                     VALUES (?1, ?2, ?3, ?4)",
                                    params![profile_id, BOT_MEMORY_INDEX_FILENAME, legacy_content, now_str],
                                )
                                .map_err(|e| {
                                    AgentError::Storage(format!(
                                        "migration {AGENT_MEMORY_FILES_MIGRATION}: insert legacy bot memory '{bot_id}': {e}"
                                    ))
                                })?;
                            }
                        }
                    }
                }
            }
        }

        tx.execute(
            "INSERT OR IGNORE INTO migrations (name, applied_at) VALUES (?1, ?2)",
            params![AGENT_MEMORY_FILES_MIGRATION, now_str],
        )
        .map_err(|e| {
            AgentError::Storage(format!(
                "migration {AGENT_MEMORY_FILES_MIGRATION}: record migration: {e}"
            ))
        })?;
        tx.commit().map_err(|e| {
            AgentError::Storage(format!("migration {AGENT_MEMORY_FILES_MIGRATION}: {e}"))
        })?;
        Ok(())
    }

    /// One-time idempotent backfill migration that imports any disk-only `.md` files under
    /// `<data_dir>/spaces/<space_id>/memory/**` and `<data_dir>/bots/<bot_id>/memory/**` into
    /// SQLite `agent_memory_files` using `INSERT OR IGNORE` so existing DB rows are strictly
    /// preserved.
    fn migrate_agent_memory_files_v2_backfill(&self) -> Result<()> {
        if self.migration_applied(AGENT_MEMORY_FILES_BACKFILL_MIGRATION) {
            return Ok(());
        }
        let now_str = Utc::now().to_rfc3339();
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn).map_err(|e| {
            AgentError::Storage(format!(
                "migration {AGENT_MEMORY_FILES_BACKFILL_MIGRATION}: {e}"
            ))
        })?;

        let already_applied = tx
            .query_row(
                "SELECT 1 FROM migrations WHERE name = ?1",
                params![AGENT_MEMORY_FILES_BACKFILL_MIGRATION],
                |_| Ok(()),
            )
            .is_ok();
        if already_applied {
            return Ok(());
        }

        let space_ids: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id FROM spaces").map_err(|e| {
                AgentError::Storage(format!(
                    "migration {AGENT_MEMORY_FILES_BACKFILL_MIGRATION}: query spaces: {e}"
                ))
            })?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_MEMORY_FILES_BACKFILL_MIGRATION}: map spaces: {e}"
                    ))
                })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_MEMORY_FILES_BACKFILL_MIGRATION}: row space: {e}"
                    ))
                })?);
            }
            out
        };

        let mut imported_by_profile: Vec<(String, usize)> = Vec::new();
        let mut total_imported: usize = 0;

        for space_id in space_ids {
            let profile_id = Self::space_profile_id(&space_id);
            let root = self.space_memory_dir(&space_id);
            let files = collect_disk_memory_files_for_migration(&root);
            let mut imported_count: usize = 0;
            for (rel_path, content) in files {
                let inserted = tx
                    .execute(
                        "INSERT OR IGNORE INTO agent_memory_files (profile_id, path, content, updated_at)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![profile_id, rel_path, content, now_str],
                    )
                    .map_err(|e| {
                        AgentError::Storage(format!(
                            "migration {AGENT_MEMORY_FILES_BACKFILL_MIGRATION}: insert space memory '{space_id}/{rel_path}': {e}"
                        ))
                    })?;
                imported_count += inserted;
            }
            if imported_count > 0 {
                total_imported += imported_count;
                imported_by_profile.push((profile_id, imported_count));
            }
        }

        let bots: Vec<(String, PathBuf)> = {
            let mut stmt = tx.prepare("SELECT id, bot_dir FROM bots").map_err(|e| {
                AgentError::Storage(format!(
                    "migration {AGENT_MEMORY_FILES_BACKFILL_MIGRATION}: query bots: {e}"
                ))
            })?;
            let rows = stmt
                .query_map([], |row| {
                    let id: String = row.get(0)?;
                    let dir: String = row.get(1)?;
                    Ok((id, PathBuf::from(dir)))
                })
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_MEMORY_FILES_BACKFILL_MIGRATION}: map bots: {e}"
                    ))
                })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_MEMORY_FILES_BACKFILL_MIGRATION}: row bot: {e}"
                    ))
                })?);
            }
            out
        };

        for (bot_id, bot_dir) in bots {
            let profile_id = Self::bot_profile_id(&bot_id);
            let mem_root = if bot_dir.join("memory").is_dir() {
                bot_dir.join("memory")
            } else {
                self.bot_memory_dir(&bot_id)
            };
            let files = collect_disk_memory_files_for_migration(&mem_root);
            let mut imported_count: usize = 0;
            for (rel_path, content) in files {
                let inserted = tx
                    .execute(
                        "INSERT OR IGNORE INTO agent_memory_files (profile_id, path, content, updated_at)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![profile_id, rel_path, content, now_str],
                    )
                    .map_err(|e| {
                        AgentError::Storage(format!(
                            "migration {AGENT_MEMORY_FILES_BACKFILL_MIGRATION}: insert bot memory '{bot_id}/{rel_path}': {e}"
                        ))
                    })?;
                imported_count += inserted;
            }
            if imported_count > 0 {
                total_imported += imported_count;
                imported_by_profile.push((profile_id, imported_count));
            }
        }

        tx.execute(
            "INSERT OR IGNORE INTO migrations (name, applied_at) VALUES (?1, ?2)",
            params![AGENT_MEMORY_FILES_BACKFILL_MIGRATION, now_str],
        )
        .map_err(|e| {
            AgentError::Storage(format!(
                "migration {AGENT_MEMORY_FILES_BACKFILL_MIGRATION}: record migration: {e}"
            ))
        })?;
        tx.commit().map_err(|e| {
            AgentError::Storage(format!(
                "migration {AGENT_MEMORY_FILES_BACKFILL_MIGRATION}: {e}"
            ))
        })?;

        if total_imported > 0 {
            let per_profile = imported_by_profile
                .iter()
                .map(|(profile_id, count)| format!("{profile_id}={count}"))
                .collect::<Vec<_>>()
                .join(", ");
            tracing::info!(
                migration = AGENT_MEMORY_FILES_BACKFILL_MIGRATION,
                total_imported,
                profiles = %per_profile,
                "backfilled disk-only memory files into agent_memory_files"
            );
        } else {
            tracing::info!(
                migration = AGENT_MEMORY_FILES_BACKFILL_MIGRATION,
                total_imported = 0usize,
                "no disk-only memory files to backfill into agent_memory_files"
            );
        }
        Ok(())
    }

    /// One-time idempotent startup migration (#TiAgent/76) that imports existing disk plugins
    /// (`spaces/*/plugins/{plugins_state.json, plugin_state.json, custom/**, <bundle>/**, skills/**, agents/**, hooks/**, .mcp.json}`
    /// and `bots/*/plugins/...`) into SQLite `agent_plugin_files` + `agent_plugin_state`.
    /// Leaves old disk plugin files untouched as backup.
    fn migrate_agent_plugins_v1(&self) -> Result<()> {
        if self.migration_applied(AGENT_PLUGINS_MIGRATION) {
            return Ok(());
        }
        let now_str = Utc::now().to_rfc3339();
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn).map_err(|e| {
            AgentError::Storage(format!("migration {AGENT_PLUGINS_MIGRATION}: {e}"))
        })?;

        let already_applied = tx
            .query_row(
                "SELECT 1 FROM migrations WHERE name = ?1",
                params![AGENT_PLUGINS_MIGRATION],
                |_| Ok(()),
            )
            .is_ok();
        if already_applied {
            return Ok(());
        }

        let space_ids: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id FROM spaces").map_err(|e| {
                AgentError::Storage(format!(
                    "migration {AGENT_PLUGINS_MIGRATION}: query spaces: {e}"
                ))
            })?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_PLUGINS_MIGRATION}: map spaces: {e}"
                    ))
                })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_PLUGINS_MIGRATION}: row space: {e}"
                    ))
                })?);
            }
            out
        };

        for space_id in space_ids {
            let profile_id = Self::space_profile_id(&space_id);
            let plugins_root = self.space_plugins_dir(&space_id);
            import_disk_plugins_dir_into_tx(&tx, &profile_id, &plugins_root, &now_str)?;
        }

        let bots: Vec<(String, PathBuf)> = {
            let mut stmt = tx.prepare("SELECT id, bot_dir FROM bots").map_err(|e| {
                AgentError::Storage(format!(
                    "migration {AGENT_PLUGINS_MIGRATION}: query bots: {e}"
                ))
            })?;
            let rows = stmt
                .query_map([], |row| {
                    let id: String = row.get(0)?;
                    let dir: String = row.get(1)?;
                    Ok((id, PathBuf::from(dir)))
                })
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_PLUGINS_MIGRATION}: map bots: {e}"
                    ))
                })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_PLUGINS_MIGRATION}: row bot: {e}"
                    ))
                })?);
            }
            out
        };

        for (bot_id, bot_dir) in bots {
            let profile_id = Self::bot_profile_id(&bot_id);
            let plugins_root = if is_real_dir(&bot_dir.join("plugins")) {
                bot_dir.join("plugins")
            } else {
                self.bot_plugins_dir(&bot_id)
            };
            import_disk_plugins_dir_into_tx(&tx, &profile_id, &plugins_root, &now_str)?;
        }

        tx.execute(
            "INSERT OR IGNORE INTO migrations (name, applied_at) VALUES (?1, ?2)",
            params![AGENT_PLUGINS_MIGRATION, now_str],
        )
        .map_err(|e| {
            AgentError::Storage(format!(
                "migration {AGENT_PLUGINS_MIGRATION}: record migration: {e}"
            ))
        })?;
        tx.commit().map_err(|e| {
            AgentError::Storage(format!("migration {AGENT_PLUGINS_MIGRATION}: {e}"))
        })?;
        Ok(())
    }

    /// The root space's name is reserved, but data from before #TiAgent/7 may have a user space
    /// with it. That is the user's choice, so it is kept; this warns on every start until the
    /// space is renamed, since `#Ti/N` references are ambiguous meanwhile.
    fn warn_on_reserved_space_name_clash(&self) {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let clash: Option<String> = conn
            .query_row(
                "SELECT id FROM spaces WHERE id != ?1 AND trim(name) = ?2 COLLATE NOCASE LIMIT 1",
                params![ROOT_SPACE_ID, ROOT_SPACE_NAME],
                |r| r.get(0),
            )
            .ok();
        if let Some(space_id) = clash {
            tracing::warn!(
                space_id,
                "a user space is named \"{ROOT_SPACE_NAME}\", the root space's reserved name; rename it so `#{ROOT_SPACE_NAME}/N` references are unambiguous"
            );
        }
    }

    /// One-time upgrade of the root space to a full space (#TiAgent/7). Only defaults the old
    /// code generated are changed:
    /// - the root space's name `"Root"` becomes [`ROOT_SPACE_NAME`] (it is used in issue
    ///   references, `#Ti/N`; the root space could not be renamed before, so this is never a
    ///   user's choice);
    /// - the Ti bot's `agent.md`, when it is exactly one of the old default templates
    ///   ([`KNOWN_OLD_TI_AGENT_MDS`]), becomes the current one (which describes its maintainer
    ///   role).
    ///
    /// The workspace folder and space memory are created by the startup loop that runs for every
    /// space. Recorded in the `migrations` table once it completes without errors.
    fn migrate_root_space_to_full_space(&self) {
        const MIGRATION: &str = "root_space_full_space";
        const LOG: &str = "root space upgrade";
        if self.migration_applied(MIGRATION) {
            return;
        }
        let mut failed = false;
        {
            let conn = self.db.lock().expect("sqlite mutex poisoned");
            match conn.execute(
                "UPDATE spaces SET name = ?1 WHERE id = ?2 AND name = 'Root'",
                params![ROOT_SPACE_NAME, ROOT_SPACE_ID],
            ) {
                Ok(n) if n > 0 => {
                    tracing::info!("{LOG}: renamed the root space to \"{ROOT_SPACE_NAME}\"")
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "{LOG}: failed to rename the root space");
                    failed = true;
                }
            }
        }
        match self.get_bot(BUILTIN_TI_BOT_ID) {
            Ok(Some(bot)) => {
                let content = self.read_bot_agent_md(&bot);
                if KNOWN_OLD_TI_AGENT_MDS.contains(&content.as_str()) {
                    match self.write_bot_agent_md(&bot, Self::default_ti_agent_md()) {
                        Ok(()) => tracing::info!(
                            bot_id = %bot.id,
                            "{LOG}: updated the Ti bot's default agent.md in agent_profiles"
                        ),
                        Err(err) => {
                            tracing::warn!(
                                bot_id = %bot.id,
                                error = %err,
                                "{LOG}: failed to update the Ti bot's agent.md"
                            );
                            failed = true;
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(error = %err, "{LOG}: failed to load the Ti bot");
                failed = true;
            }
        }
        if !failed {
            self.record_migration(MIGRATION);
        }
    }

    /// One-time upgrade of the built-in Ti bot's default `instructions_md` in `agent_profiles`
    /// to document `ti_mcp_servers` (#TiAgent/79). Only updates when the current stored content
    /// is empty or matches one of [`KNOWN_OLD_TI_AGENT_MDS`]; user-customized instructions are
    /// never modified. Recorded in `migrations` inside the same `write_tx`.
    fn migrate_ti_agent_md_mcp_servers_v1(&self) {
        const MIGRATION: &str = "ti_agent_md_mcp_servers_v1";
        const LOG: &str = "ti agent.md mcp_servers upgrade";
        if self.migration_applied(MIGRATION) {
            return;
        }
        let profile_id = Self::bot_profile_id(BUILTIN_TI_BOT_ID);
        let now_str = Utc::now().to_rfc3339();
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = match write_tx(&mut conn) {
            Ok(tx) => tx,
            Err(err) => {
                tracing::warn!(error = %err, "{LOG}: failed to start transaction");
                return;
            }
        };
        let existing: Option<String> = match tx
            .query_row(
                "SELECT instructions_md FROM agent_profiles WHERE id = ?1",
                params![profile_id],
                |row| row.get(0),
            )
            .optional()
        {
            Ok(val) => val,
            Err(err) => {
                tracing::warn!(error = %err, "{LOG}: failed to read Ti bot profile");
                return;
            }
        };
        let mut updated = false;
        if let Some(current) = existing {
            if current.trim().is_empty() || KNOWN_OLD_TI_AGENT_MDS.contains(&current.as_str()) {
                if let Err(err) = tx.execute(
                    "UPDATE agent_profiles SET instructions_md = ?1, updated_at = ?2 WHERE id = ?3",
                    params![Self::default_ti_agent_md(), now_str, profile_id],
                ) {
                    tracing::warn!(error = %err, "{LOG}: failed to update Ti bot instructions_md");
                    return;
                }
                updated = true;
            }
        }
        if let Err(err) = tx.execute(
            "INSERT OR IGNORE INTO migrations (name, applied_at) VALUES (?1, ?2)",
            params![MIGRATION, now_str],
        ) {
            tracing::warn!(error = %err, "{LOG}: failed to record migration");
            return;
        }
        match tx.commit() {
            Ok(()) => {
                if updated {
                    tracing::info!("{LOG}: updated built-in Ti bot default agent.md in agent_profiles");
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "{LOG}: failed to commit migration");
            }
        }
    }

    /// One-time rename of the space bot role from "Manager" to "Maintainer" (#TiAgent/18). Only
    /// what the old code generated by default is changed, never anything the user chose:
    /// - a bot named exactly `"<space> Manager"` (`"Space Manager"` for a blank space name), plus
    ///   its session title and memory index header;
    /// - the exact default-template header and intro lines of its `agent.md`.
    ///
    /// Recorded in the `migrations` table once it completes without errors, and skipped after
    /// that; a run with errors is retried on the next start (it only touches exact defaults).
    fn migrate_space_bots_to_maintainer(&self) {
        const MIGRATION: &str = "space_bot_maintainer_rename";
        const LOG: &str = "maintainer rename";
        if self.migration_applied(MIGRATION) {
            return;
        }
        let bots = match self.list_all_bots() {
            Ok(bots) => bots,
            Err(err) => {
                tracing::warn!(error = %err, "{LOG}: failed to list bots");
                return;
            }
        };
        let mut failed = false;
        for mut bot in bots {
            if bot.space_id == ROOT_SPACE_ID || bot.id != space_bot_id(&bot.space_id) {
                continue;
            }
            let space = match self.get_space(&bot.space_id) {
                Ok(Some(space)) => space,
                Ok(None) => continue,
                Err(err) => {
                    tracing::warn!(bot_id = %bot.id, error = %err, "{LOG}: failed to load space");
                    failed = true;
                    continue;
                }
            };

            // Same labels as the pre-rename `default_space_bot_agent_md` / `ensure_space_bot`.
            let space_name = space.name.trim();
            let label = if space_name.is_empty() {
                "this space"
            } else {
                space_name
            };
            let content = self.read_bot_agent_md(&bot);
            if let Some(migrated) = migrate_agent_md_to_maintainer(&content, label) {
                let is_default = migrated == Self::default_space_bot_agent_md(&space.name);
                match self.write_bot_agent_md(&bot, &migrated) {
                    Ok(()) => tracing::info!(
                        bot_id = %bot.id,
                        default_template = is_default,
                        "{LOG}: migrated agent.md default template lines in agent_profiles"
                    ),
                    Err(err) => {
                        tracing::warn!(bot_id = %bot.id, error = %err, "{LOG}: failed to write agent.md");
                        failed = true;
                    }
                }
            }

            let (old_name, new_name) = if space_name.is_empty() {
                ("Space Manager".to_string(), "Space Maintainer".to_string())
            } else {
                (
                    format!("{space_name} Manager"),
                    format!("{space_name} Maintainer"),
                )
            };
            if bot.name != old_name {
                continue;
            }
            bot.name = new_name;
            if let Err(err) = self.update_bot(&bot) {
                tracing::warn!(bot_id = %bot.id, error = %err, "{LOG}: failed to rename bot");
                failed = true;
                continue;
            }
            tracing::info!(bot_id = %bot.id, from = %old_name, to = %bot.name, "{LOG}: renamed bot");

            let bot_profile_id = Self::bot_profile_id(&bot.id);
            if let Ok(Some(content)) =
                self.read_memory_file(&bot_profile_id, BOT_MEMORY_INDEX_FILENAME)
            {
                let old_lines = [
                    format!("# Bot Memory Index — {old_name}"),
                    format!("Root memory index for bot `{old_name}`."),
                ];
                let new_lines = [
                    format!("# Bot Memory Index — {}", bot.name),
                    format!("Root memory index for bot `{}`.", bot.name),
                ];
                let mut changed = false;
                let migrated: Vec<&str> = content
                    .split('\n')
                    .map(|line| match old_lines.iter().position(|old| old == line) {
                        Some(i) => {
                            changed = true;
                            new_lines[i].as_str()
                        }
                        None => line,
                    })
                    .collect();
                if changed {
                    match self.write_memory_file(
                        &bot_profile_id,
                        BOT_MEMORY_INDEX_FILENAME,
                        &migrated.join("\n"),
                    ) {
                        Ok(()) => tracing::info!(
                            bot_id = %bot.id,
                            profile_id = %bot_profile_id,
                            "{LOG}: migrated memory index header in agent_memory_files"
                        ),
                        Err(err) => {
                            tracing::warn!(bot_id = %bot.id, error = %err, "{LOG}: failed to write memory index");
                            failed = true;
                        }
                    }
                }
            }
        }
        if !failed {
            self.record_migration(MIGRATION);
        }
    }

    /// One-time idempotent import of legacy `<data_dir>/settings.json` into the SQLite
    /// `server_settings` table (#TiAgent/75). Leaves `settings.json` untouched on disk as backup
    /// and records [`SERVER_SETTINGS_IMPORT_MIGRATION`] in `migrations` atomically via `write_tx`.
    fn migrate_server_settings_from_json(&self) {
        const LOG: &str = "server settings migration";
        if self.migration_applied(SERVER_SETTINGS_IMPORT_MIGRATION) {
            return;
        }
        let path = self.data_dir.join("settings.json");
        let json_to_import: Option<String> = match std::fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(val) if val.is_object() => Some(raw),
                Ok(_) => {
                    tracing::warn!(
                        path = %path.display(),
                        "{LOG}: legacy settings.json is not a JSON object; skipping import and using defaults"
                    );
                    None
                }
                Err(err) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "{LOG}: failed to parse legacy settings.json; skipping import and using defaults"
                    );
                    None
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "{LOG}: failed to read legacy settings.json; will retry on next startup"
                );
                return;
            }
        };

        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let now = Utc::now().to_rfc3339();
        let res: rusqlite::Result<usize> = (|| {
            let tx = write_tx(&mut conn)?;
            let inserted = if let Some(ref raw) = json_to_import {
                tx.execute(
                    "INSERT OR IGNORE INTO server_settings (key, value_json, updated_at)
                     VALUES (?1, ?2, ?3)",
                    params![SERVER_SETTINGS_KEY, raw, &now],
                )?
            } else {
                0
            };
            tx.execute(
                "INSERT OR IGNORE INTO migrations (name, applied_at) VALUES (?1, ?2)",
                params![SERVER_SETTINGS_IMPORT_MIGRATION, &now],
            )?;
            tx.commit()?;
            Ok(inserted)
        })();
        match res {
            Ok(inserted) if inserted > 0 => {
                tracing::info!(
                    path = %path.display(),
                    "{LOG}: imported legacy settings.json into SQLite (original file left untouched as backup)"
                );
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(error = %err, "{LOG}: failed to commit migration");
            }
        }
    }

    pub(crate) fn migration_applied(&self, name: &str) -> bool {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.query_row(
            "SELECT 1 FROM migrations WHERE name = ?1",
            params![name],
            |_| Ok(()),
        )
        .is_ok()
    }

    fn record_migration(&self, name: &str) {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        if let Err(err) = conn.execute(
            "INSERT OR IGNORE INTO migrations (name, applied_at) VALUES (?1, ?2)",
            params![name, Utc::now().to_rfc3339()],
        ) {
            tracing::warn!(migration = name, error = %err, "failed to record migration");
        }
    }

    pub fn default_data_dir() -> PathBuf {
        horsie_core::data_dir()
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Attach a pluggable `MetricsStore` to record session and issue lifecycle activity events.
    pub fn set_metrics_store(&self, metrics: Arc<dyn MetricsStore>) {
        if let Ok(mut guard) = self.metrics.write() {
            *guard = Some(metrics);
        }
    }

    /// Lets the server report which sessions are running (see [`Self::running_session_ids`]).
    pub fn set_running_sessions_probe(&self, probe: RunningSessionsProbe) {
        if let Ok(mut guard) = self.running_sessions.write() {
            *guard = Some(probe);
        }
    }

    /// The ids of the sessions with a turn running now; `None` when no server reports them.
    pub fn running_session_ids(&self) -> Option<HashSet<String>> {
        let probe = self.running_sessions.read().ok().and_then(|g| g.clone())?;
        Some(probe())
    }

    fn emit_activity(&self, event: ActivityEvent) {
        let store = self.metrics.read().ok().and_then(|g| g.clone());
        if let Some(metrics) = store {
            if let Err(err) = metrics.record_activity(event) {
                tracing::warn!(error = %err, "failed to record activity metric");
            }
        }
    }

    pub fn bots_dir(&self) -> &Path {
        &self.bots_dir
    }

    pub fn spaces_dir(&self) -> &Path {
        &self.spaces_dir
    }

    pub fn workspaces_dir(&self) -> &Path {
        &self.workspaces_dir
    }

    /// `<data_dir>/workspaces/<space_id>`: the cwd of every session and bot in the space.
    pub fn workspace_dir(&self, space_id: &str) -> PathBuf {
        self.workspaces_dir.join(space_id)
    }

    /// Like [`Self::workspace_dir`], creating the folder if it is missing.
    pub fn ensure_workspace_dir(&self, space_id: &str) -> Result<PathBuf> {
        let dir = self.workspace_dir(space_id);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    // ---- Agent Profiles ----

    /// Fetches an `agent_profiles` row by its profile ID (`space:<id>` or `bot:<id>`).
    pub fn get_agent_profile(&self, profile_id: &str) -> Result<Option<AgentProfile>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.query_row(
            "SELECT id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at
             FROM agent_profiles
             WHERE id = ?1",
            params![profile_id],
            Self::row_to_agent_profile,
        )
        .optional()
        .map_err(|e| AgentError::Storage(format!("failed to load agent profile '{profile_id}': {e}")))
    }

    /// Updates fields on an `agent_profiles` row atomically (creating it if absent) and keeps
    /// mirrored legacy columns on `spaces` / `bots` in sync.
    pub fn update_agent_profile(
        &self,
        profile_id: &str,
        instructions_md: Option<&str>,
        default_target: Option<Option<&AgentTarget>>,
        default_thinking_level: Option<Option<ThinkingLevel>>,
    ) -> Result<AgentProfile> {
        let now_str = Utc::now().to_rfc3339();
        let target_update: Option<Option<String>> = match default_target {
            None => None,
            Some(None) => Some(None),
            Some(Some(t)) => Some(Some(serde_json::to_string(t).map_err(|e| {
                AgentError::Storage(format!("failed to serialize profile target: {e}"))
            })?)),
        };
        let thinking_update: Option<Option<&'static str>> =
            default_thinking_level.map(|opt| opt.map(Self::thinking_to_str));

        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("failed to start profile update tx: {e}")))?;

        let existing = tx
            .query_row(
                "SELECT id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at
                 FROM agent_profiles
                 WHERE id = ?1",
                params![profile_id],
                |row| {
                    Ok((
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| AgentError::Storage(format!("failed to load agent profile '{profile_id}': {e}")))?;

        let (prev_md, prev_target, prev_thinking, created_at) =
            existing.unwrap_or_else(|| (String::new(), None, None, now_str.clone()));
        let new_md = instructions_md.map(str::to_string).unwrap_or(prev_md);
        let new_target = match target_update {
            Some(val) => val,
            None => prev_target,
        };
        let new_thinking = match thinking_update {
            Some(val) => val.map(str::to_string),
            None => prev_thinking,
        };

        tx.execute(
            "INSERT INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                instructions_md = excluded.instructions_md,
                default_target_json = excluded.default_target_json,
                default_thinking_level = excluded.default_thinking_level,
                updated_at = excluded.updated_at",
            params![
                profile_id,
                new_md,
                new_target,
                new_thinking,
                created_at,
                now_str,
            ],
        )
        .map_err(|e| AgentError::Storage(format!("failed to upsert agent profile '{profile_id}': {e}")))?;

        if let Some(space_id) = profile_id.strip_prefix("space:") {
            tx.execute(
                "UPDATE spaces
                 SET default_target_json = ?1, default_thinking_level = ?2, agent_profile_id = ?3
                 WHERE id = ?4",
                params![new_target, new_thinking, profile_id, space_id],
            )
            .map_err(|e| AgentError::Storage(format!("failed to sync space defaults: {e}")))?;
        } else if let Some(bot_id) = profile_id.strip_prefix("bot:") {
            let bot_thinking = new_thinking.as_deref().unwrap_or("medium");
            tx.execute(
                "UPDATE bots
                 SET target_json = ?1, thinking_level = ?2, agent_profile_id = ?3, updated_at = ?4
                 WHERE id = ?5",
                params![new_target, bot_thinking, profile_id, now_str, bot_id],
            )
            .map_err(|e| AgentError::Storage(format!("failed to sync bot defaults: {e}")))?;
        }

        let profile = tx
            .query_row(
                "SELECT id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at
                 FROM agent_profiles
                 WHERE id = ?1",
                params![profile_id],
                Self::row_to_agent_profile,
            )
            .map_err(|e| AgentError::Storage(format!("failed to reload agent profile '{profile_id}': {e}")))?;

        tx.commit()
            .map_err(|e| AgentError::Storage(format!("failed to commit agent profile update: {e}")))?;
        Ok(profile)
    }

    /// Reads the space's optional `agent.md` instructions from `agent_profiles`.
    pub fn read_space_agent_md(&self, space_id: &str) -> String {
        let profile_id = Self::space_profile_id(space_id);
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.query_row(
            "SELECT instructions_md FROM agent_profiles WHERE id = ?1",
            params![profile_id],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_default()
    }

    /// Writes the space's `agent.md` instructions into `agent_profiles` (zero disk writes).
    pub fn write_space_agent_md(&self, space_id: &str, content: &str) -> Result<()> {
        let profile_id = Self::space_profile_id(space_id);
        let now_str = Utc::now().to_rfc3339();
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("failed to start space agent_md tx: {e}")))?;
        let space_row: Option<(Option<String>, Option<String>, String)> = tx
            .query_row(
                "SELECT default_target_json, default_thinking_level, created_at FROM spaces WHERE id = ?1",
                params![space_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|e| AgentError::Storage(format!("failed to look up space '{space_id}': {e}")))?;
        let Some((target_json, thinking_level, created_at)) = space_row else {
            return Err(AgentError::Storage(format!("Space '{space_id}' not found")));
        };
        tx.execute(
            "INSERT INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                instructions_md = excluded.instructions_md,
                updated_at = excluded.updated_at",
            params![profile_id, content, target_json, thinking_level, created_at, now_str],
        )
        .map_err(|e| AgentError::Storage(format!("failed to write space agent.md: {e}")))?;
        tx.execute(
            "UPDATE spaces SET agent_profile_id = ?1 WHERE id = ?2",
            params![profile_id, space_id],
        )
        .map_err(|e| AgentError::Storage(format!("failed to link space profile: {e}")))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("failed to commit space agent.md: {e}")))?;
        Ok(())
    }

    // ---- Spaces ----

    /// Every space: the root space first, then user spaces oldest first.
    pub fn list_spaces(&self) -> Result<Vec<SpaceMeta>> {
        let workspaces_dir = &self.workspaces_dir;
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT s.id, s.name, s.created_at,
                        CASE WHEN ap.id IS NOT NULL THEN ap.default_target_json ELSE s.default_target_json END,
                        CASE WHEN ap.id IS NOT NULL THEN ap.default_thinking_level ELSE s.default_thinking_level END,
                        s.computer_control_enabled, s.computer_control_allowed_apps, s.tags_json
                 FROM spaces s
                 LEFT JOIN agent_profiles ap ON ap.id = COALESCE(s.agent_profile_id, 'space:' || s.id)
                 ORDER BY (s.id = ?1) DESC, s.created_at ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![ROOT_SPACE_ID], |row| {
                let created_str: String = row.get(2)?;
                let target_json: Option<String> = row.get(3)?;
                let thinking_str: Option<String> = row.get(4)?;
                let default_thinking_level = thinking_str.and_then(|s| match s.as_str() {
                    "off" => Some(ThinkingLevel::Off),
                    "low" => Some(ThinkingLevel::Low),
                    "medium" => Some(ThinkingLevel::Medium),
                    "high" => Some(ThinkingLevel::High),
                    _ => None,
                });
                let cc_enabled: i64 = row.get(5)?;
                let allowed_apps_json: String = row.get(6)?;
                let computer_control_allowed_apps: Vec<String> =
                    serde_json::from_str(&allowed_apps_json).unwrap_or_default();
                let tags_json: String = row.get(7)?;
                let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
                let id: String = row.get(0)?;
                Ok(SpaceMeta {
                    workspace_dir: workspaces_dir.join(&id),
                    id,
                    name: row.get(1)?,
                    created_at: DateTime::parse_from_rfc3339(&created_str)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now()),
                    default_target: target_json
                        .as_deref()
                        .and_then(|j| serde_json::from_str(j).ok()),
                    default_thinking_level,
                    computer_control_enabled: cc_enabled != 0,
                    computer_control_allowed_apps,
                    tags,
                })
            })
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    /// The spaces users create (every space except the root space), oldest first.
    pub fn list_user_spaces(&self) -> Result<Vec<SpaceMeta>> {
        let mut spaces = self.list_spaces()?;
        spaces.retain(|s| !s.is_root());
        Ok(spaces)
    }

    pub fn create_space(&self, name: impl Into<String>) -> Result<SpaceMeta> {
        let name = name.into().trim().to_string();
        if name.is_empty() {
            return Err(AgentError::Storage("Space name cannot be empty".to_string()));
        }
        check_space_name_not_reserved(&name)?;
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let id = {
            let mut conn = self.db.lock().expect("sqlite mutex poisoned");
            let tx = write_tx(&mut conn)
                .map_err(|e| AgentError::Storage(format!("failed to start create space tx: {e}")))?;
            let id = unused_space_id(&tx)?;
            let profile_id = Self::space_profile_id(&id);
            tx.execute(
                "INSERT INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
                 VALUES (?1, '', NULL, NULL, ?2, ?2)",
                params![profile_id, now_str],
            )
            .map_err(|e| AgentError::Storage(format!("failed to create space profile: {e}")))?;
            tx.execute(
                "INSERT INTO spaces (id, name, created_at, agent_profile_id) VALUES (?1, ?2, ?3, ?4)",
                params![id, name, now_str, profile_id],
            )
            .map_err(|e| AgentError::Storage(format!("failed to create space: {e}")))?;
            tx.commit()
                .map_err(|e| AgentError::Storage(format!("failed to commit create space: {e}")))?;
            id
        };
        self.ensure_space_memory(&id, &name)?;
        let workspace_dir = self.ensure_workspace_dir(&id)?;
        Ok(SpaceMeta {
            id,
            name,
            created_at: now,
            default_target: None,
            default_thinking_level: None,
            computer_control_enabled: false,
            computer_control_allowed_apps: Vec::new(),
            tags: Vec::new(),
            workspace_dir,
        })
    }

    pub fn rename_space(&self, space_id: &str, new_name: impl Into<String>) -> Result<SpaceMeta> {
        if space_id == ROOT_SPACE_ID {
            return Err(AgentError::Storage(
                "Cannot rename the root space".to_string(),
            ));
        }
        let name = new_name.into().trim().to_string();
        if name.is_empty() {
            return Err(AgentError::Storage("Space name cannot be empty".to_string()));
        }
        check_space_name_not_reserved(&name)?;
        let updated = {
            let conn = self.db.lock().expect("sqlite mutex poisoned");
            conn.execute(
                "UPDATE spaces SET name = ?1 WHERE id = ?2",
                params![name, space_id],
            )
            .map_err(|e| AgentError::Storage(format!("failed to rename space: {e}")))?
        };
        if updated == 0 {
            return Err(AgentError::Storage(format!("Space '{space_id}' not found")));
        }
        self.get_space(space_id)?
            .ok_or_else(|| AgentError::Storage(format!("Space '{space_id}' not found")))
    }

    pub fn update_space_defaults(
        &self,
        space_id: &str,
        default_target: Option<&AgentTarget>,
        default_thinking_level: Option<ThinkingLevel>,
    ) -> Result<()> {
        let target_json = default_target
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| AgentError::Storage(format!("failed to serialize space target: {e}")))?;
        let thinking_str = default_thinking_level.map(Self::thinking_to_str);
        let profile_id = Self::space_profile_id(space_id);
        let now_str = Utc::now().to_rfc3339();
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("failed to start update space defaults tx: {e}")))?;
        let space_created_at: Option<String> = tx
            .query_row(
                "SELECT created_at FROM spaces WHERE id = ?1",
                params![space_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| AgentError::Storage(format!("failed to load space '{space_id}': {e}")))?;
        if let Some(created_at) = space_created_at {
            tx.execute(
                "INSERT INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
                 VALUES (?1, '', ?2, ?3, ?4, ?5)
                 ON CONFLICT(id) DO UPDATE SET
                    default_target_json = excluded.default_target_json,
                    default_thinking_level = excluded.default_thinking_level,
                    updated_at = excluded.updated_at",
                params![profile_id, target_json, thinking_str, created_at, now_str],
            )
            .map_err(|e| AgentError::Storage(format!("failed to update space profile defaults: {e}")))?;
            tx.execute(
                "UPDATE spaces
                 SET default_target_json = ?1, default_thinking_level = ?2, agent_profile_id = ?3
                 WHERE id = ?4",
                params![target_json, thinking_str, profile_id, space_id],
            )
            .map_err(|e| AgentError::Storage(format!("failed to update space defaults: {e}")))?;
        }
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("failed to commit space defaults: {e}")))?;
        Ok(())
    }

    pub fn set_space_computer_control(&self, space_id: &str, enabled: bool) -> Result<SpaceMeta> {
        let updated = {
            let conn = self.db.lock().expect("sqlite mutex poisoned");
            conn.execute(
                "UPDATE spaces SET computer_control_enabled = ?1 WHERE id = ?2",
                params![if enabled { 1i64 } else { 0i64 }, space_id],
            )
            .map_err(|e| {
                AgentError::Storage(format!("failed to update space computer_control: {e}"))
            })?
        };
        if updated == 0 {
            return Err(AgentError::Storage(format!("Space '{space_id}' not found")));
        }
        self.get_space(space_id)?
            .ok_or_else(|| AgentError::Storage(format!("Space '{space_id}' not found")))
    }

    /// Returns live space-level policy permissions for a session ID, resolved via
    /// [`Self::resolve_session_identity`].
    ///
    /// Unresolvable sessions return `in_space: false` with no own custom plugins dir. Subagents
    /// of a legacy/extra bot are `CallerScope::LegacyBotOnly`: they never inherit their row's
    /// (root) space and get `in_space: false` with no writable custom plugins dir (fail-closed).
    pub fn space_policy_for_session(&self, session_id: &str) -> SpacePolicyContext {
        let data_dir = Some(self.data_dir.clone());
        let not_in_space = || SpacePolicyContext {
            in_space: false,
            own_custom_plugins_dir: None,
            own_space_memory_dir: None,
            own_bot_dir: None,
            data_dir: data_dir.clone(),
        };
        let Some(identity) = self.resolve_session_identity(session_id).ok().flatten() else {
            return not_in_space();
        };
        let (space_id, own_custom_plugins_dir, own_bot_dir, is_coding) = match identity
            .caller_scope()
        {
            CallerScope::LegacyBotOnly { .. } if identity.is_subagent() => {
                return not_in_space();
            }
            // Bot backing sessions: only a real `bots` row grants a writable custom plugins dir
            // and an own bot dir.
            CallerScope::RootAdmin { .. }
            | CallerScope::SpaceMaintainer { .. }
            | CallerScope::LegacyBotOnly { .. } => {
                let bot = self.get_bot_by_session_id(session_id).ok().flatten();
                (
                    identity.space_id.clone(),
                    bot.as_ref().map(|b| self.bot_custom_plugins_dir(&b.id)),
                    bot.map(|b| b.bot_dir),
                    false,
                )
            }
            CallerScope::SpaceCoding { space_id } => {
                let dir = self.space_custom_plugins_dir(&space_id);
                (space_id, Some(dir), None, true)
            }
        };
        let in_space = matches!(self.get_session(session_id), Ok(Some(_)))
            && matches!(self.get_space(&space_id), Ok(Some(_)));
        SpacePolicyContext {
            in_space,
            own_custom_plugins_dir,
            own_space_memory_dir: (in_space && is_coding).then(|| self.space_memory_dir(&space_id)),
            own_bot_dir,
            data_dir,
        }
    }

    pub fn set_space_computer_control_allowed_apps(
        &self,
        space_id: &str,
        allowed_apps: Vec<String>,
    ) -> Result<SpaceMeta> {
        let cleaned: Vec<String> = allowed_apps
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let json_str = serde_json::to_string(&cleaned)
            .map_err(|e| AgentError::Storage(format!("failed to serialize allowed apps: {e}")))?;
        let updated = {
            let conn = self.db.lock().expect("sqlite mutex poisoned");
            conn.execute(
                "UPDATE spaces SET computer_control_allowed_apps = ?1 WHERE id = ?2",
                params![json_str, space_id],
            )
            .map_err(|e| {
                AgentError::Storage(format!(
                    "failed to update space computer_control_allowed_apps: {e}"
                ))
            })?
        };
        if updated == 0 {
            return Err(AgentError::Storage(format!("Space '{space_id}' not found")));
        }
        self.get_space(space_id)?
            .ok_or_else(|| AgentError::Storage(format!("Space '{space_id}' not found")))
    }

    pub fn set_space_tags(&self, space_id: &str, tags: &[String]) -> Result<SpaceMeta> {
        let normalized = horsie_core::normalize_space_tags(tags).map_err(AgentError::Other)?;
        let json_str = serde_json::to_string(&normalized)
            .map_err(|e| AgentError::Storage(format!("failed to serialize space tags: {e}")))?;
        let updated = {
            let conn = self.db.lock().expect("sqlite mutex poisoned");
            conn.execute(
                "UPDATE spaces SET tags_json = ?1 WHERE id = ?2",
                params![json_str, space_id],
            )
            .map_err(|e| AgentError::Storage(format!("failed to update space tags: {e}")))?
        };
        if updated == 0 {
            return Err(AgentError::Storage(format!("Space '{space_id}' not found")));
        }
        self.get_space(space_id)?
            .ok_or_else(|| AgentError::Storage(format!("Space '{space_id}' not found")))
    }

    pub fn get_space(&self, space_id: &str) -> Result<Option<SpaceMeta>> {
        let workspaces_dir = &self.workspaces_dir;
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT s.id, s.name, s.created_at,
                        CASE WHEN ap.id IS NOT NULL THEN ap.default_target_json ELSE s.default_target_json END,
                        CASE WHEN ap.id IS NOT NULL THEN ap.default_thinking_level ELSE s.default_thinking_level END,
                        s.computer_control_enabled, s.computer_control_allowed_apps, s.tags_json
                 FROM spaces s
                 LEFT JOIN agent_profiles ap ON ap.id = COALESCE(s.agent_profile_id, 'space:' || s.id)
                 WHERE s.id = ?1",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut rows = stmt
            .query_map(params![space_id], |row| {
                let created_str: String = row.get(2)?;
                let target_json: Option<String> = row.get(3)?;
                let thinking_str: Option<String> = row.get(4)?;
                let default_thinking_level = thinking_str.and_then(|s| match s.as_str() {
                    "off" => Some(ThinkingLevel::Off),
                    "low" => Some(ThinkingLevel::Low),
                    "medium" => Some(ThinkingLevel::Medium),
                    "high" => Some(ThinkingLevel::High),
                    _ => None,
                });
                let cc_enabled: i64 = row.get(5)?;
                let allowed_apps_json: String = row.get(6)?;
                let computer_control_allowed_apps: Vec<String> =
                    serde_json::from_str(&allowed_apps_json).unwrap_or_default();
                let tags_json: String = row.get(7)?;
                let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
                let id: String = row.get(0)?;
                Ok(SpaceMeta {
                    workspace_dir: workspaces_dir.join(&id),
                    id,
                    name: row.get(1)?,
                    created_at: DateTime::parse_from_rfc3339(&created_str)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now()),
                    default_target: target_json
                        .as_deref()
                        .and_then(|j| serde_json::from_str(j).ok()),
                    default_thinking_level,
                    computer_control_enabled: cc_enabled != 0,
                    computer_control_allowed_apps,
                    tags,
                })
            })
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        if let Some(r) = rows.next() {
            Ok(Some(r.map_err(|e| AgentError::Storage(e.to_string()))?))
        } else {
            Ok(None)
        }
    }

    /// Returns the IDs of every session belonging to `space_id`, including active, archived,
    /// bot, and subagent sessions.
    pub fn list_all_session_ids_in_space(&self, space_id: &str) -> Result<Vec<String>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare("SELECT id FROM sessions WHERE space_id = ?1")
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![space_id], |r| r.get::<_, String>(0))
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    /// Deletes schedules whose session no longer exists. Returns how many were removed.
    ///
    /// A schedule still owned by a live bot is kept even if its `sessions` row is gone: builds
    /// before #162 could delete a bot's session row without the bot, and wiping that bot's
    /// schedules on upgrade would silently stop it.
    fn delete_orphaned_schedules_conn(conn: &Connection) -> rusqlite::Result<usize> {
        conn.execute(
            "DELETE FROM schedules
             WHERE NOT EXISTS (SELECT 1 FROM sessions WHERE sessions.id = schedules.session_id)
               AND NOT EXISTS (SELECT 1 FROM bots WHERE bots.session_id = schedules.session_id)",
            [],
        )
    }

    pub fn delete_space(&self, space_id: &str) -> Result<()> {
        if space_id == ROOT_SPACE_ID {
            return Err(AgentError::Storage(
                "Cannot delete the root space".to_string(),
            ));
        }
        let space_profile_id = Self::space_profile_id(space_id);
        // S-6: the "last remaining space" check and the delete share one write transaction, so two
        // concurrent deletes can't both see two spaces and leave none.
        let (sessions, bot_dirs) = self.write(|tx| {
            let user_spaces: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM spaces WHERE id != ?1",
                    params![ROOT_SPACE_ID],
                    |r| r.get(0),
                )
                .map_err(storage_err)?;
            if user_spaces <= 1 {
                return Err(AgentError::Storage(
                    "Cannot delete the last remaining space".to_string(),
                ));
            }

            // Collect all sessions (active and archived) in this space so we can clean up JSONL
            // and attachments after the commit.
            let sessions = {
                let mut stmt = tx
                    .prepare(
                        "SELECT id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, archived_at, parent_session_id, parent_tool_call_id
                         FROM sessions
                         WHERE space_id = ?1",
                    )
                    .map_err(storage_err)?;
                let rows = stmt
                    .query_map(params![space_id], Self::row_to_session_meta)
                    .map_err(storage_err)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(storage_err)?
            };
            let bot_dirs = {
                let mut stmt = tx
                    .prepare("SELECT bot_dir FROM bots WHERE space_id = ?1")
                    .map_err(storage_err)?;
                let rows = stmt
                    .query_map(params![space_id], |r| r.get::<_, String>(0))
                    .map_err(storage_err)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(storage_err)?
            };

            tx.execute(
                "DELETE FROM pending_messages WHERE session_id IN (SELECT id FROM sessions WHERE space_id = ?1)",
                params![space_id],
            )
            .map_err(storage_err)?;
            // S-1: drop every schedule of the space's sessions (bot sessions included) in the same
            // transaction; the `sessions_delete_schedules` trigger is only the backstop.
            tx.execute(
                "DELETE FROM schedules WHERE session_id IN (SELECT id FROM sessions WHERE space_id = ?1)",
                params![space_id],
            )
            .map_err(storage_err)?;
            tx.execute(
                "DELETE FROM agent_profiles
                 WHERE id = ?1
                    OR id IN (SELECT agent_profile_id FROM bots WHERE space_id = ?2 AND agent_profile_id IS NOT NULL)
                    OR id IN (SELECT 'bot:' || id FROM bots WHERE space_id = ?2)",
                params![space_profile_id, space_id],
            )
            .map_err(storage_err)?;
            tx.execute("DELETE FROM bots WHERE space_id = ?1", params![space_id])
                .map_err(storage_err)?;
            tx.execute(
                "DELETE FROM issue_label_assignments WHERE issue_id IN (SELECT id FROM issues WHERE space_id = ?1)",
                params![space_id],
            )
            .map_err(storage_err)?;
            tx.execute("DELETE FROM issues WHERE space_id = ?1", params![space_id])
                .map_err(storage_err)?;
            tx.execute("DELETE FROM issue_labels WHERE space_id = ?1", params![space_id])
                .map_err(storage_err)?;
            tx.execute("DELETE FROM sessions WHERE space_id = ?1", params![space_id])
                .map_err(storage_err)?;
            // MCP secrets (keyring items are removed earlier by `SecretManager::purge_space`).
            tx.execute("DELETE FROM mcp_secret_values WHERE space_id = ?1", params![space_id])
                .map_err(storage_err)?;
            tx.execute("DELETE FROM mcp_secrets WHERE space_id = ?1", params![space_id])
                .map_err(storage_err)?;
            tx.execute("DELETE FROM spaces WHERE id = ?1", params![space_id])
                .map_err(storage_err)?;
            Ok((sessions, bot_dirs))
        })?;
        for s in sessions {
            if s.jsonl_path.exists() {
                let _ = std::fs::remove_file(&s.jsonl_path);
            }
            let att_dir = self.session_attachments_dir(&s.id);
            if att_dir.exists() {
                let _ = std::fs::remove_dir_all(&att_dir);
            }
        }
        for dir in bot_dirs {
            let dir = PathBuf::from(dir);
            if dir.exists() {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
        let space_dir = self.space_dir(space_id);
        if space_dir.exists() {
            let _ = std::fs::remove_dir_all(&space_dir);
        }
        Ok(())
    }

    // ---- Space Memory ----

    /// Returns `<ti_dir>/spaces/<space_id>`.
    pub fn space_dir(&self, space_id: &str) -> PathBuf {
        self.spaces_dir.join(space_id)
    }

    /// Returns `<ti_dir>/spaces/<space_id>/memory`.
    pub fn space_memory_dir(&self, space_id: &str) -> PathBuf {
        self.space_dir(space_id).join("memory")
    }

    /// Returns `<ti_dir>/spaces/<space_id>/plugins`.
    pub fn space_plugins_dir(&self, space_id: &str) -> PathBuf {
        self.space_dir(space_id).join("plugins")
    }

    /// Returns `<ti_dir>/spaces/<space_id>/plugins/custom`.
    pub fn space_custom_plugins_dir(&self, space_id: &str) -> PathBuf {
        self.space_plugins_dir(space_id)
            .join(crate::plugins::CUSTOM_PLUGIN_ID)
    }

    /// Returns `<ti_dir>/spaces/<space_id>/memory/index.md`.
    pub fn space_memory_index_path(&self, space_id: &str) -> PathBuf {
        self.space_memory_dir(space_id)
            .join(SPACE_MEMORY_INDEX_FILENAME)
    }

    // ---- Agent Memory Files (SQLite-backed, keyed by agent_profiles.id) ----

    /// Lists all memory files for `profile_id` (`space:<id>` or `bot:<id>`), sorted by path.
    pub fn list_memory_files(&self, profile_id: &str) -> Result<Vec<MemoryFileMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT path, updated_at, LENGTH(CAST(content AS BLOB))
                 FROM agent_memory_files
                 WHERE profile_id = ?1
                 ORDER BY path ASC",
            )
            .map_err(|e| {
                AgentError::Storage(format!("failed to list memory files for '{profile_id}': {e}"))
            })?;
        let rows = stmt
            .query_map(params![profile_id], |row| {
                let path: String = row.get(0)?;
                let updated_str: String = row.get(1)?;
                let byte_len: i64 = row.get(2)?;
                Ok(MemoryFileMeta {
                    path,
                    updated_at: DateTime::parse_from_rfc3339(&updated_str)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now()),
                    byte_len: byte_len.max(0) as usize,
                })
            })
            .map_err(|e| {
                AgentError::Storage(format!("failed to query memory files for '{profile_id}': {e}"))
            })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| {
                AgentError::Storage(format!("failed to read memory file row for '{profile_id}': {e}"))
            })?);
        }
        Ok(out)
    }

    /// Reads a single memory file from SQLite (`agent_memory_files`) for `profile_id`.
    pub fn read_memory_file(&self, profile_id: &str, path: &str) -> Result<Option<String>> {
        let normalized = normalize_memory_path(path)?;
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.query_row(
            "SELECT content FROM agent_memory_files WHERE profile_id = ?1 AND path = ?2",
            params![profile_id, normalized],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| {
            AgentError::Storage(format!(
                "failed to read memory file '{profile_id}/{normalized}': {e}"
            ))
        })
    }

    /// Reads a single memory file along with its `updated_at` timestamp from SQLite.
    pub fn read_memory_file_with_meta(
        &self,
        profile_id: &str,
        path: &str,
    ) -> Result<Option<(String, DateTime<Utc>)>> {
        let normalized = normalize_memory_path(path)?;
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.query_row(
            "SELECT content, updated_at FROM agent_memory_files WHERE profile_id = ?1 AND path = ?2",
            params![profile_id, normalized],
            |row| {
                let content: String = row.get(0)?;
                let updated_str: String = row.get(1)?;
                let updated_at = DateTime::parse_from_rfc3339(&updated_str)
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now());
                Ok((content, updated_at))
            },
        )
        .optional()
        .map_err(|e| {
            AgentError::Storage(format!(
                "failed to read memory file '{profile_id}/{normalized}': {e}"
            ))
        })
    }

    /// Upserts a memory file into SQLite (`agent_memory_files`) for `profile_id`.
    pub fn write_memory_file(&self, profile_id: &str, path: &str, content: &str) -> Result<()> {
        let normalized = normalize_memory_path(path)?;
        let now_str = Utc::now().to_rfc3339();
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn).map_err(|e| {
            AgentError::Storage(format!("failed to start write_memory_file tx: {e}"))
        })?;
        tx.execute(
            "INSERT INTO agent_memory_files (profile_id, path, content, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(profile_id, path) DO UPDATE SET
                 content = excluded.content,
                 updated_at = excluded.updated_at",
            params![profile_id, normalized, content, now_str],
        )
        .map_err(|e| {
            AgentError::Storage(format!(
                "failed to write memory file '{profile_id}/{normalized}': {e}"
            ))
        })?;
        tx.commit().map_err(|e| {
            AgentError::Storage(format!("failed to commit write_memory_file: {e}"))
        })?;
        Ok(())
    }

    /// Deletes a memory file from SQLite (`agent_memory_files`), returning `true` if a row existed.
    pub fn delete_memory_file(&self, profile_id: &str, path: &str) -> Result<bool> {
        let normalized = normalize_memory_path(path)?;
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn).map_err(|e| {
            AgentError::Storage(format!("failed to start delete_memory_file tx: {e}"))
        })?;
        let changed = tx
            .execute(
                "DELETE FROM agent_memory_files WHERE profile_id = ?1 AND path = ?2",
                params![profile_id, normalized],
            )
            .map_err(|e| {
                AgentError::Storage(format!(
                    "failed to delete memory file '{profile_id}/{normalized}': {e}"
                ))
            })?;
        tx.commit().map_err(|e| {
            AgentError::Storage(format!("failed to commit delete_memory_file: {e}"))
        })?;
        Ok(changed > 0)
    }

    // ------------------------------------------------------------------------
    // Agent Plugin Files & State (`agent_plugin_files` / `agent_plugin_state`)
    // ------------------------------------------------------------------------

    /// Lists plugin file metadata for `profile_id` (optionally filtered by `kind`), sorted by
    /// `(kind, path)`.
    pub fn list_plugin_files(
        &self,
        profile_id: &str,
        kind: Option<&str>,
    ) -> Result<Vec<PluginFileMeta>> {
        let normalized_kind = match kind {
            Some(k) => Some(normalize_plugin_kind(k)?),
            None => None,
        };
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut out = Vec::new();
        if let Some(k) = normalized_kind {
            let mut stmt = conn
                .prepare(
                    "SELECT kind, path, updated_at, LENGTH(CAST(content AS BLOB))
                     FROM agent_plugin_files
                     WHERE profile_id = ?1 AND kind = ?2
                     ORDER BY kind ASC, path ASC",
                )
                .map_err(|e| AgentError::Storage(format!("failed to prepare list_plugin_files: {e}")))?;
            let rows = stmt
                .query_map(params![profile_id, k], |row| {
                    let kind: String = row.get(0)?;
                    let path: String = row.get(1)?;
                    let updated_str: String = row.get(2)?;
                    let byte_len: i64 = row.get(3)?;
                    Ok((kind, path, updated_str, byte_len))
                })
                .map_err(|e| AgentError::Storage(format!("failed to list plugin files: {e}")))?;
            for row in rows {
                let (kind, path, updated_str, byte_len) = row
                    .map_err(|e| AgentError::Storage(format!("failed to read plugin file row: {e}")))?;
                let updated_at = DateTime::parse_from_rfc3339(&updated_str)
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now());
                out.push(PluginFileMeta {
                    kind,
                    path,
                    updated_at,
                    byte_len: byte_len.max(0) as usize,
                });
            }
        } else {
            let mut stmt = conn
                .prepare(
                    "SELECT kind, path, updated_at, LENGTH(CAST(content AS BLOB))
                     FROM agent_plugin_files
                     WHERE profile_id = ?1
                     ORDER BY kind ASC, path ASC",
                )
                .map_err(|e| AgentError::Storage(format!("failed to prepare list_plugin_files: {e}")))?;
            let rows = stmt
                .query_map(params![profile_id], |row| {
                    let kind: String = row.get(0)?;
                    let path: String = row.get(1)?;
                    let updated_str: String = row.get(2)?;
                    let byte_len: i64 = row.get(3)?;
                    Ok((kind, path, updated_str, byte_len))
                })
                .map_err(|e| AgentError::Storage(format!("failed to list plugin files: {e}")))?;
            for row in rows {
                let (kind, path, updated_str, byte_len) = row
                    .map_err(|e| AgentError::Storage(format!("failed to read plugin file row: {e}")))?;
                let updated_at = DateTime::parse_from_rfc3339(&updated_str)
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now());
                out.push(PluginFileMeta {
                    kind,
                    path,
                    updated_at,
                    byte_len: byte_len.max(0) as usize,
                });
            }
        }
        Ok(out)
    }

    /// Lists full plugin file records (including content) for `profile_id` (optionally filtered by
    /// `kind`), sorted by `(kind, path)`.
    pub fn list_plugin_files_with_content(
        &self,
        profile_id: &str,
        kind: Option<&str>,
    ) -> Result<Vec<PluginFileRecord>> {
        let normalized_kind = match kind {
            Some(k) => Some(normalize_plugin_kind(k)?),
            None => None,
        };
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut out = Vec::new();
        if let Some(k) = normalized_kind {
            let mut stmt = conn
                .prepare(
                    "SELECT kind, path, content, updated_at
                     FROM agent_plugin_files
                     WHERE profile_id = ?1 AND kind = ?2
                     ORDER BY kind ASC, path ASC",
                )
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "failed to prepare list_plugin_files_with_content: {e}"
                    ))
                })?;
            let rows = stmt
                .query_map(params![profile_id, k], |row| {
                    let kind: String = row.get(0)?;
                    let path: String = row.get(1)?;
                    let content: String = row.get(2)?;
                    let updated_str: String = row.get(3)?;
                    Ok((kind, path, content, updated_str))
                })
                .map_err(|e| AgentError::Storage(format!("failed to list plugin files: {e}")))?;
            for row in rows {
                let (kind, path, content, updated_str) = row
                    .map_err(|e| AgentError::Storage(format!("failed to read plugin file row: {e}")))?;
                let updated_at = DateTime::parse_from_rfc3339(&updated_str)
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now());
                out.push(PluginFileRecord {
                    kind,
                    path,
                    content,
                    updated_at,
                });
            }
        } else {
            let mut stmt = conn
                .prepare(
                    "SELECT kind, path, content, updated_at
                     FROM agent_plugin_files
                     WHERE profile_id = ?1
                     ORDER BY kind ASC, path ASC",
                )
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "failed to prepare list_plugin_files_with_content: {e}"
                    ))
                })?;
            let rows = stmt
                .query_map(params![profile_id], |row| {
                    let kind: String = row.get(0)?;
                    let path: String = row.get(1)?;
                    let content: String = row.get(2)?;
                    let updated_str: String = row.get(3)?;
                    Ok((kind, path, content, updated_str))
                })
                .map_err(|e| AgentError::Storage(format!("failed to list plugin files: {e}")))?;
            for row in rows {
                let (kind, path, content, updated_str) = row
                    .map_err(|e| AgentError::Storage(format!("failed to read plugin file row: {e}")))?;
                let updated_at = DateTime::parse_from_rfc3339(&updated_str)
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now());
                out.push(PluginFileRecord {
                    kind,
                    path,
                    content,
                    updated_at,
                });
            }
        }
        Ok(out)
    }

    /// Reads a single plugin file from SQLite (`agent_plugin_files`).
    pub fn read_plugin_file(
        &self,
        profile_id: &str,
        kind: &str,
        path: &str,
    ) -> Result<Option<String>> {
        let normalized_kind = normalize_plugin_kind(kind)?;
        let normalized_path = normalize_plugin_path(path)?;
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.query_row(
            "SELECT content FROM agent_plugin_files WHERE profile_id = ?1 AND kind = ?2 AND path = ?3",
            params![profile_id, normalized_kind, normalized_path],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| {
            AgentError::Storage(format!(
                "failed to read plugin file '{profile_id}/{normalized_kind}/{normalized_path}': {e}"
            ))
        })
    }

    /// Reads a single plugin file and its `updated_at` timestamp from SQLite.
    pub fn read_plugin_file_with_meta(
        &self,
        profile_id: &str,
        kind: &str,
        path: &str,
    ) -> Result<Option<(String, DateTime<Utc>)>> {
        let normalized_kind = normalize_plugin_kind(kind)?;
        let normalized_path = normalize_plugin_path(path)?;
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let row = conn
            .query_row(
                "SELECT content, updated_at FROM agent_plugin_files WHERE profile_id = ?1 AND kind = ?2 AND path = ?3",
                params![profile_id, normalized_kind, normalized_path],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|e| {
                AgentError::Storage(format!(
                    "failed to read plugin file '{profile_id}/{normalized_kind}/{normalized_path}': {e}"
                ))
            })?;
        Ok(row.map(|(content, updated_str)| {
            let updated_at = DateTime::parse_from_rfc3339(&updated_str)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            (content, updated_at)
        }))
    }

    /// Upserts a plugin file into SQLite (`agent_plugin_files`) using `write_tx`.
    pub fn write_plugin_file(
        &self,
        profile_id: &str,
        kind: &str,
        path: &str,
        content: &str,
    ) -> Result<()> {
        let normalized_kind = normalize_plugin_kind(kind)?;
        let normalized_path = normalize_plugin_path(path)?;
        let now_str = Utc::now().to_rfc3339();
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn).map_err(|e| {
            AgentError::Storage(format!("failed to start write_plugin_file tx: {e}"))
        })?;
        tx.execute(
            "INSERT INTO agent_plugin_files (profile_id, kind, path, content, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(profile_id, kind, path) DO UPDATE SET
                 content = excluded.content,
                 updated_at = excluded.updated_at",
            params![profile_id, normalized_kind, normalized_path, content, now_str],
        )
        .map_err(|e| {
            AgentError::Storage(format!(
                "failed to write plugin file '{profile_id}/{normalized_kind}/{normalized_path}': {e}"
            ))
        })?;
        tx.commit().map_err(|e| {
            AgentError::Storage(format!("failed to commit write_plugin_file: {e}"))
        })?;
        Ok(())
    }

    /// Atomically reads, transforms, and writes a single plugin file in SQLite
    /// (`agent_plugin_files`) inside a single `BEGIN IMMEDIATE` (`write_tx`) transaction.
    pub fn update_plugin_file<F, T>(
        &self,
        profile_id: &str,
        kind: &str,
        path: &str,
        f: F,
    ) -> Result<T>
    where
        F: FnOnce(Option<&str>) -> std::result::Result<(String, T), String>,
    {
        let normalized_kind = normalize_plugin_kind(kind)?;
        let normalized_path = normalize_plugin_path(path)?;
        let now_str = Utc::now().to_rfc3339();
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn).map_err(|e| {
            AgentError::Storage(format!("failed to start update_plugin_file tx: {e}"))
        })?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT content FROM agent_plugin_files WHERE profile_id = ?1 AND kind = ?2 AND path = ?3",
                params![profile_id, normalized_kind, normalized_path],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| {
                AgentError::Storage(format!(
                    "failed to read plugin file '{profile_id}/{normalized_kind}/{normalized_path}': {e}"
                ))
            })?;
        let (new_content, out) = f(existing.as_deref()).map_err(AgentError::Storage)?;
        tx.execute(
            "INSERT INTO agent_plugin_files (profile_id, kind, path, content, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(profile_id, kind, path) DO UPDATE SET
                 content = excluded.content,
                 updated_at = excluded.updated_at",
            params![profile_id, normalized_kind, normalized_path, new_content, now_str],
        )
        .map_err(|e| {
            AgentError::Storage(format!(
                "failed to write plugin file '{profile_id}/{normalized_kind}/{normalized_path}': {e}"
            ))
        })?;
        tx.commit().map_err(|e| {
            AgentError::Storage(format!("failed to commit update_plugin_file: {e}"))
        })?;
        Ok(out)
    }

    /// Atomically upserts a batch of `(path, content)` plugin files for `(profile_id, kind)`.
    pub fn write_plugin_files_batch(
        &self,
        profile_id: &str,
        kind: &str,
        files: &[(String, String)],
    ) -> Result<()> {
        let normalized_kind = normalize_plugin_kind(kind)?;
        let mut normalized_files = Vec::with_capacity(files.len());
        for (path, content) in files {
            normalized_files.push((normalize_plugin_path(path)?, content.as_str()));
        }
        let now_str = Utc::now().to_rfc3339();
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn).map_err(|e| {
            AgentError::Storage(format!("failed to start write_plugin_files_batch tx: {e}"))
        })?;
        for (path, content) in normalized_files {
            tx.execute(
                "INSERT INTO agent_plugin_files (profile_id, kind, path, content, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(profile_id, kind, path) DO UPDATE SET
                     content = excluded.content,
                     updated_at = excluded.updated_at",
                params![profile_id, normalized_kind, path, content, now_str],
            )
            .map_err(|e| {
                AgentError::Storage(format!(
                    "failed to write plugin file '{profile_id}/{normalized_kind}/{path}': {e}"
                ))
            })?;
        }
        tx.commit().map_err(|e| {
            AgentError::Storage(format!("failed to commit write_plugin_files_batch: {e}"))
        })?;
        Ok(())
    }

    /// Deletes a single plugin file from SQLite (`agent_plugin_files`), returning `true` if a row
    /// existed.
    pub fn delete_plugin_file(
        &self,
        profile_id: &str,
        kind: &str,
        path: &str,
    ) -> Result<bool> {
        let normalized_kind = normalize_plugin_kind(kind)?;
        let normalized_path = normalize_plugin_path(path)?;
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn).map_err(|e| {
            AgentError::Storage(format!("failed to start delete_plugin_file tx: {e}"))
        })?;
        let changed = tx
            .execute(
                "DELETE FROM agent_plugin_files WHERE profile_id = ?1 AND kind = ?2 AND path = ?3",
                params![profile_id, normalized_kind, normalized_path],
            )
            .map_err(|e| {
                AgentError::Storage(format!(
                    "failed to delete plugin file '{profile_id}/{normalized_kind}/{normalized_path}': {e}"
                ))
            })?;
        tx.commit().map_err(|e| {
            AgentError::Storage(format!("failed to commit delete_plugin_file: {e}"))
        })?;
        Ok(changed > 0)
    }

    /// Reads raw `state_json` for `profile_id` from `agent_plugin_state`.
    pub fn get_plugin_state(&self, profile_id: &str) -> Result<Option<String>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.query_row(
            "SELECT state_json FROM agent_plugin_state WHERE profile_id = ?1",
            params![profile_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| {
            AgentError::Storage(format!(
                "failed to read plugin state for '{profile_id}': {e}"
            ))
        })
    }

    /// Upserts `state_json` for `profile_id` in `agent_plugin_state` using `write_tx`.
    pub fn set_plugin_state(&self, profile_id: &str, state_json: &str) -> Result<()> {
        let now_str = Utc::now().to_rfc3339();
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn).map_err(|e| {
            AgentError::Storage(format!("failed to start set_plugin_state tx: {e}"))
        })?;
        tx.execute(
            "INSERT INTO agent_plugin_state (profile_id, state_json, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(profile_id) DO UPDATE SET
                 state_json = excluded.state_json,
                 updated_at = excluded.updated_at",
            params![profile_id, state_json, now_str],
        )
        .map_err(|e| {
            AgentError::Storage(format!(
                "failed to write plugin state for '{profile_id}': {e}"
            ))
        })?;
        tx.commit().map_err(|e| {
            AgentError::Storage(format!("failed to commit set_plugin_state: {e}"))
        })?;
        Ok(())
    }

    /// Inserts the default `index.md` for `profile_id` only if absent. Returns `true` if inserted.
    pub fn ensure_default_memory_index(
        &self,
        profile_id: &str,
        default_content: &str,
    ) -> Result<bool> {
        let now_str = Utc::now().to_rfc3339();
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn).map_err(|e| {
            AgentError::Storage(format!("failed to start ensure_default_memory_index tx: {e}"))
        })?;
        let changed = tx
            .execute(
                "INSERT OR IGNORE INTO agent_memory_files (profile_id, path, content, updated_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![profile_id, SPACE_MEMORY_INDEX_FILENAME, default_content, now_str],
            )
            .map_err(|e| {
                AgentError::Storage(format!(
                    "failed to ensure default memory index for '{profile_id}': {e}"
                ))
            })?;
        tx.commit().map_err(|e| {
            AgentError::Storage(format!("failed to commit ensure_default_memory_index: {e}"))
        })?;
        Ok(changed > 0)
    }

    fn default_space_memory_index(space_name: &str) -> String {
        format!(
            "# Space Memory Index — {space_name}\n\n\
             Root memory index for space `{space_name}`.\n\
             List each memory markdown file (or sub-folder `index.md` for hierarchical topics) with its relative path and a concise summary.\n\n\
             ## Entries\n\n\
             <!--\n\
             Example entries:\n\
             - [preferences.md](preferences.md) — User preferences, conventions, and recurring workflow rules.\n\
             - [projects/index.md](projects/index.md) — Sub-index for project-specific notes and architecture decisions.\n\
             -->\n"
        )
    }

    /// Ensures the space's root `index.md` exists in SQLite (`agent_memory_files`) without
    /// touching disk, returning the legacy path for backward-compatible API payloads.
    pub fn ensure_space_memory(&self, space_id: &str, space_name: &str) -> Result<PathBuf> {
        let profile_id = Self::space_profile_id(space_id);
        let initial = Self::default_space_memory_index(space_name);
        self.ensure_default_memory_index(&profile_id, &initial)?;
        Ok(self.space_memory_index_path(space_id))
    }

    /// Reads the root memory index (`index.md`) for `space_id` from SQLite, returning an empty
    /// string if missing.
    pub fn read_space_memory_index(&self, space_id: &str) -> String {
        let profile_id = Self::space_profile_id(space_id);
        self.read_memory_file(&profile_id, SPACE_MEMORY_INDEX_FILENAME)
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Writes the root memory index (`index.md`) for `space_id` into SQLite.
    pub fn write_space_memory_index(&self, space_id: &str, content: &str) -> Result<()> {
        let profile_id = Self::space_profile_id(space_id);
        self.write_memory_file(&profile_id, SPACE_MEMORY_INDEX_FILENAME, content)
    }

    /// Lists all memory files for `space_id` from SQLite as relative paths, sorted lexicographically.
    pub fn list_space_memory_files(&self, space_id: &str) -> Result<Vec<PathBuf>> {
        let profile_id = Self::space_profile_id(space_id);
        Ok(self
            .list_memory_files(&profile_id)?
            .into_iter()
            .map(|m| PathBuf::from(m.path))
            .collect())
    }

    // ---- Sessions ----

    pub fn create_session_in_space(
        &self,
        space_id: impl Into<String>,
        title: Option<String>,
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Result<SessionMeta> {
        let target = AgentTarget::native(provider_id, model_id);
        self.create_session_with_target(space_id, title, target)
    }

    pub fn create_session_with_target(
        &self,
        space_id: impl Into<String>,
        title: Option<String>,
        target: AgentTarget,
    ) -> Result<SessionMeta> {
        let id = new_id();
        let space_id = space_id.into();
        let now = Utc::now();
        let title = title.unwrap_or_else(|| "New Session".to_string());
        let (provider_id, model_id) = target.legacy_provider_model();
        let target_json = serde_json::to_string(&target)
            .map_err(|e| AgentError::Storage(format!("failed to serialize session target: {e}")))?;
        let jsonl_path = self.sessions_dir.join(format!("{id}.jsonl"));

        let meta = SessionMeta {
            id: id.clone(),
            space_id: space_id.clone(),
            parent_session_id: None,
            parent_tool_call_id: None,
            title: title.clone(),
            created_at: now,
            updated_at: now,
            provider_id: provider_id.clone(),
            model_id: model_id.clone(),
            target,
            external_session_id: None,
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
                created_at: now,
            },
        )?;

        {
            let conn = self.db.lock().expect("sqlite mutex poisoned");
            conn.execute(
                "INSERT INTO sessions (id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, target_json, external_session_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, NULL)",
                params![
                    meta.id,
                    meta.space_id,
                    meta.title,
                    meta.created_at.to_rfc3339(),
                    meta.updated_at.to_rfc3339(),
                    meta.provider_id,
                    meta.model_id,
                    meta.jsonl_path.to_string_lossy().as_ref(),
                    target_json,
                ],
            )
            .map_err(|e| AgentError::Storage(format!("failed to insert session: {e}")))?;
        }

        self.emit_activity(ActivityEvent {
            id: format!("session_created:{}", meta.id),
            timestamp: meta.created_at,
            space_id: meta.space_id.clone(),
            kind: ActivityKind::SessionCreated,
            entity_id: Some(meta.id.clone()),
            cycle_time_secs: None,
        });

        let _ = self.link_extracted_issues_for_text(
            &meta.id,
            &meta.space_id,
            &meta.title,
            None,
            "title",
            None,
            meta.created_at,
        );

        Ok(meta)
    }

    pub fn create_subagent_session(&self, meta: &SessionMeta) -> Result<SessionMeta> {
        let parent = meta
            .parent_session_id
            .as_deref()
            .and_then(|pid| self.get_session(pid).ok().flatten());
        let space_id = parent
            .as_ref()
            .map(|p| p.space_id.clone())
            .unwrap_or_else(|| meta.space_id.clone());
        let jsonl_path = if meta.jsonl_path.as_os_str().is_empty() {
            self.sessions_dir.join(format!("{}.jsonl", meta.id))
        } else {
            meta.jsonl_path.clone()
        };

        let target = if matches!(
            &meta.target,
            AgentTarget::Native { provider_id, model_id }
                if provider_id.is_empty() && model_id.is_empty()
        ) {
            AgentTarget::native(meta.provider_id.clone(), meta.model_id.clone())
        } else {
            meta.target.clone()
        };
        let target_json = serde_json::to_string(&target)
            .map_err(|e| AgentError::Storage(format!("failed to serialize subagent target: {e}")))?;

        let persisted = SessionMeta {
            id: meta.id.clone(),
            space_id,
            parent_session_id: meta.parent_session_id.clone(),
            parent_tool_call_id: meta.parent_tool_call_id.clone(),
            title: meta.title.clone(),
            created_at: meta.created_at,
            updated_at: meta.updated_at,
            provider_id: meta.provider_id.clone(),
            model_id: meta.model_id.clone(),
            target,
            external_session_id: meta.external_session_id.clone(),
            jsonl_path: jsonl_path.clone(),
            message_count: 0,
            archived_at: None,
        };

        self.append_entry(
            &jsonl_path,
            &SessionEntry::SessionCreated {
                id: persisted.id.clone(),
                title: persisted.title.clone(),
                provider_id: persisted.provider_id.clone(),
                model_id: persisted.model_id.clone(),
                created_at: persisted.created_at,
            },
        )?;

        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "INSERT OR IGNORE INTO sessions (id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, parent_session_id, parent_tool_call_id, target_json, external_session_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10, ?11, ?12)",
            params![
                persisted.id,
                persisted.space_id,
                persisted.title,
                persisted.created_at.to_rfc3339(),
                persisted.updated_at.to_rfc3339(),
                persisted.provider_id,
                persisted.model_id,
                persisted.jsonl_path.to_string_lossy().as_ref(),
                persisted.parent_session_id,
                persisted.parent_tool_call_id,
                target_json,
                persisted.external_session_id,
            ],
        )
        .map_err(|e| AgentError::Storage(format!("failed to insert subagent session: {e}")))?;

        Ok(persisted)
    }

    pub fn list_subagent_sessions(&self, parent_session_id: &str) -> Result<Vec<SessionMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, archived_at, parent_session_id, parent_tool_call_id, target_json, external_session_id
                 FROM sessions
                 WHERE parent_session_id = ?1
                 ORDER BY created_at ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        let rows = stmt
            .query_map(params![parent_session_id], Self::row_to_session_meta)
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn get_subagent_session_by_tool_call(
        &self,
        parent_tool_call_id: &str,
    ) -> Result<Option<SessionMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, archived_at, parent_session_id, parent_tool_call_id, target_json, external_session_id
                 FROM sessions
                 WHERE parent_tool_call_id = ?1
                 LIMIT 1",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        let mut rows = stmt
            .query_map(params![parent_tool_call_id], Self::row_to_session_meta)
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        if let Some(row) = rows.next() {
            Ok(Some(row.map_err(|e| AgentError::Storage(e.to_string()))?))
        } else {
            Ok(None)
        }
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, archived_at, parent_session_id, parent_tool_call_id, target_json, external_session_id
                 FROM sessions
                 WHERE archived_at IS NULL AND is_bot = 0 AND parent_session_id IS NULL
                 ORDER BY created_at DESC",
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

    /// Look up a session along with its `is_bot` flag (for metrics attribution).
    pub fn get_session_with_is_bot(&self, session_id: &str) -> Result<Option<(SessionMeta, bool)>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, archived_at, parent_session_id, parent_tool_call_id, target_json, external_session_id, is_bot
                 FROM sessions
                 WHERE id = ?1",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut rows = stmt
            .query_map(params![session_id], |row| {
                let meta = Self::row_to_session_meta(row)?;
                let is_bot: bool = row.get::<_, i64>(14)? != 0;
                Ok((meta, is_bot))
            })
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        match rows.next() {
            Some(Ok(pair)) => Ok(Some(pair)),
            Some(Err(e)) => Err(AgentError::Storage(e.to_string())),
            None => Ok(None),
        }
    }

    /// List all sessions (active, archived, bots, and subagents) along with `is_bot` for metrics backfill.
    pub fn list_all_sessions_with_is_bot(&self) -> Result<Vec<(SessionMeta, bool)>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, archived_at, parent_session_id, parent_tool_call_id, target_json, external_session_id, is_bot
                 FROM sessions
                 ORDER BY created_at ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                let meta = Self::row_to_session_meta(row)?;
                let is_bot: bool = row.get::<_, i64>(14)? != 0;
                Ok((meta, is_bot))
            })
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
                "SELECT id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, archived_at, parent_session_id, parent_tool_call_id, target_json, external_session_id
                 FROM sessions
                 WHERE space_id = ?1 AND archived_at IS NULL AND is_bot = 0 AND parent_session_id IS NULL
                 ORDER BY created_at DESC",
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
                "SELECT id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, archived_at, parent_session_id, parent_tool_call_id, target_json, external_session_id
                 FROM sessions
                 WHERE archived_at IS NOT NULL AND is_bot = 0 AND parent_session_id IS NULL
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
                "SELECT id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, archived_at, parent_session_id, parent_tool_call_id, target_json, external_session_id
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
        let created_str: String = row.get(3)?;
        let updated_str: String = row.get(4)?;
        let jp: String = row.get(7)?;
        let count: i64 = row.get(8)?;
        let archived_str: Option<String> = row.get(9)?;
        let archived_at = archived_str.and_then(|s| {
            DateTime::parse_from_rfc3339(&s)
                .ok()
                .map(|d| d.with_timezone(&Utc))
        });
        let parent_session_id: Option<String> = row.get(10)?;
        let parent_tool_call_id: Option<String> = row.get(11)?;
        let provider_id: String = row.get(5)?;
        let model_id: String = row.get(6)?;
        let target_json: Option<String> = row.get(12).unwrap_or(None);
        let external_session_id: Option<String> = row.get(13).unwrap_or(None);
        let target = AgentTarget::from_json_or_legacy(
            target_json.as_deref(),
            &provider_id,
            &model_id,
        );
        Ok(SessionMeta {
            id: row.get(0)?,
            space_id: row.get(1)?,
            parent_session_id,
            parent_tool_call_id,
            title: row.get(2)?,
            created_at: DateTime::parse_from_rfc3339(&created_str)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now()),
            updated_at: DateTime::parse_from_rfc3339(&updated_str)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now()),
            provider_id,
            model_id,
            target,
            external_session_id,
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

    /// Loads the active LLM context window for a session.
    ///
    /// When the session's JSONL log contains one or more append-only [`SessionEntry::Compaction`]
    /// boundaries, returns:
    /// `[synthetic compaction summary message (origin = "compaction")]`
    /// + the kept pre-compaction messages (starting immediately after `cutoff_message_id`, or the
    ///   last `keep_recent` messages prior to that compaction entry if `cutoff_message_id` is absent
    ///   or not found)
    /// + all messages appended after the latest compaction entry.
    ///
    /// When no `SessionEntry::Compaction` entry exists (including uncompacted sessions and legacy
    /// rewritten JSONL files that contain a `<compacted_history>` `SessionEntry::Message`), falls
    /// back seamlessly to returning all `SessionEntry::Message` entries.
    pub fn load_active_context(&self, session_id: &str) -> Result<Vec<Message>> {
        let Some(meta) = self.get_session(session_id)? else {
            return Ok(Vec::new());
        };
        if !meta.jsonl_path.exists() {
            return Ok(Vec::new());
        }
        let file = File::open(&meta.jsonl_path)?;
        let reader = BufReader::new(file);

        struct CompactionBoundary {
            id: String,
            created_at: DateTime<Utc>,
            summary: String,
            compacted_count: usize,
            keep_recent: usize,
            cutoff_message_id: Option<String>,
            messages_before: usize,
        }

        let mut all_messages = Vec::new();
        let mut latest_compaction: Option<CompactionBoundary> = None;

        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<SessionEntry>(trimmed) {
                match entry {
                    SessionEntry::Message { message } => {
                        all_messages.push(message);
                    }
                    SessionEntry::Compaction {
                        id,
                        created_at,
                        summary,
                        compacted_count,
                        keep_recent,
                        cutoff_message_id,
                    } => {
                        latest_compaction = Some(CompactionBoundary {
                            id,
                            created_at,
                            summary,
                            compacted_count,
                            keep_recent,
                            cutoff_message_id,
                            messages_before: all_messages.len(),
                        });
                    }
                    _ => {}
                }
            }
        }

        let Some(boundary) = latest_compaction else {
            return Ok(all_messages);
        };

        let pre_compaction = &all_messages[..boundary.messages_before];
        let post_compaction = &all_messages[boundary.messages_before..];

        let kept_before: &[Message] = if let Some(cutoff_id) = boundary.cutoff_message_id.as_deref()
        {
            if let Some(idx) = pre_compaction.iter().rposition(|m| m.id == cutoff_id) {
                &pre_compaction[idx + 1..]
            } else {
                let start = pre_compaction.len().saturating_sub(boundary.keep_recent);
                &pre_compaction[start..]
            }
        } else {
            let start = pre_compaction.len().saturating_sub(boundary.keep_recent);
            &pre_compaction[start..]
        };

        let mut summary_msg = Message::new(
            Role::User,
            vec![ContentBlock::Text {
                text: format!(
                    "<compacted_history count=\"{}\">\n{}\n</compacted_history>",
                    boundary.compacted_count, boundary.summary
                ),
            }],
        );
        if !boundary.id.is_empty() {
            summary_msg.id = boundary.id;
        }
        summary_msg.created_at = boundary.created_at;
        summary_msg.origin = Some(horsie_core::MESSAGE_ORIGIN_COMPACTION.to_string());

        let mut active = Vec::with_capacity(1 + kept_before.len() + post_compaction.len());
        active.push(summary_msg);
        active.extend_from_slice(kept_before);
        active.extend_from_slice(post_compaction);
        Ok(active)
    }

    /// Alias for [`Self::load_active_context`]: returns the compacted LLM context window for a
    /// session while leaving the full UI transcript in [`Self::load_messages`] intact.
    pub fn load_messages_for_model(&self, session_id: &str) -> Result<Vec<Message>> {
        self.load_active_context(session_id)
    }

    /// Appends a message to a session's JSONL log with an explicit origin tag
    /// (e.g. `MESSAGE_ORIGIN_HUMAN` or `MESSAGE_ORIGIN_BOT_DELEGATED`).
    pub fn append_message_with_origin(
        &self,
        session_id: &str,
        message: &Message,
        origin: Option<&str>,
    ) -> Result<()> {
        let mut tagged = message.clone();
        tagged.origin = origin.map(str::to_string);
        self.append_message(session_id, &tagged)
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
        let candidate_title = if message.role == Role::User {
            Self::default_title_from_text(&message.plain_text())
        } else {
            None
        };

        // S-4: read the current title and bump `message_count` in one write transaction. Writing
        // back a title and count read earlier (outside the lock) would undo a rename made in
        // between and lose increments from concurrent appends.
        let (old_title, new_title) = self.write(|tx| {
            let Some(old_title) = tx
                .query_row(
                    "SELECT title FROM sessions WHERE id = ?1",
                    params![session_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(storage_err)?
            else {
                // Deleted after the JSONL append; nothing left to update.
                return Ok((String::new(), String::new()));
            };
            let new_title = match &candidate_title {
                Some(t) if old_title == "New Session" => t.clone(),
                _ => old_title.clone(),
            };
            tx.execute(
                "UPDATE sessions
                 SET title = ?1, updated_at = ?2, message_count = message_count + 1
                 WHERE id = ?3",
                params![new_title, now.to_rfc3339(), session_id],
            )
            .map_err(storage_err)?;
            Ok((old_title, new_title))
        })?;

        if new_title != old_title {
            let _ = self.link_extracted_issues_for_text(
                session_id,
                &meta.space_id,
                &new_title,
                None,
                "title",
                None,
                now,
            );
        }

        if matches!(message.role, Role::User | Role::Assistant) {
            let text = message.plain_text();
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                let _ = self.link_extracted_issues_for_text(
                    session_id,
                    &meta.space_id,
                    &text,
                    Some(&message.id),
                    "message",
                    Some(trimmed),
                    message.created_at,
                );
            }
        }

        Ok(())
    }

    /// Creates a new session in the same space containing all messages
    /// up to and including `message_id`. When `message_id` is an assistant message
    /// that invoked tools, any immediately following `Role::Tool` result messages
    /// are also included so the forked history remains valid for all LLM providers.
    pub fn fork_session_from_message(
        &self,
        source_session_id: &str,
        message_id: &str,
    ) -> Result<SessionMeta> {
        let Some((source_meta, is_bot)) = self.get_session_with_is_bot(source_session_id)? else {
            return Err(AgentError::Storage(format!(
                "session not found: {source_session_id}"
            )));
        };

        if is_bot || self.get_bot_by_session_id(source_session_id)?.is_some() {
            return Err(AgentError::Storage(
                "Bot sessions cannot be forked".to_string(),
            ));
        }

        let all_messages = self.load_messages(source_session_id)?;
        let Some(target_idx) = all_messages.iter().position(|m| m.id == message_id) else {
            return Err(AgentError::Storage(format!(
                "message not found in session: {message_id}"
            )));
        };

        let mut end_idx = target_idx;
        if all_messages[target_idx].role == Role::Assistant {
            while end_idx + 1 < all_messages.len() && all_messages[end_idx + 1].role == Role::Tool {
                end_idx += 1;
            }
        }

        let base_title = source_meta
            .title
            .strip_suffix(" (Fork)")
            .unwrap_or(&source_meta.title);
        let fork_title = format!("{base_title} (Fork)");

        let mut forked_meta = self.create_session_with_target(
            source_meta.space_id,
            Some(fork_title),
            source_meta.target,
        )?;

        let forked_slice = &all_messages[..=end_idx];
        for orig in forked_slice {
            let mut cloned = orig.clone();
            cloned.id = new_id();
            // The fork's runtime only mounts its own attachments dir, and the source session's
            // dir is deleted with it, so the fork gets its own copies of every attachment.
            self.localize_attachments(&forked_meta.id, &mut cloned.content);
            self.append_entry(
                &forked_meta.jsonl_path,
                &SessionEntry::Message { message: cloned },
            )?;
        }

        let now = Utc::now();
        let count = forked_slice.len();
        {
            let conn = self.db.lock().expect("sqlite mutex poisoned");
            conn.execute(
                "UPDATE sessions SET message_count = ?1, updated_at = ?2 WHERE id = ?3",
                params![count as i64, now.to_rfc3339(), forked_meta.id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        }

        forked_meta.message_count = count;
        forked_meta.updated_at = now;
        Ok(forked_meta)
    }

    pub fn record_interrupted(&self, session_id: &str) -> Result<()> {
        let Some(meta) = self.get_session(session_id)? else {
            return Ok(());
        };
        self.append_entry(&meta.jsonl_path, &SessionEntry::Interrupted { at: Utc::now() })
    }

    pub fn record_error(&self, session_id: &str, message: &str) -> Result<()> {
        let Some(meta) = self.get_session(session_id)? else {
            return Ok(());
        };
        self.append_entry(
            &meta.jsonl_path,
            &SessionEntry::Error {
                message: message.to_string(),
                at: Utc::now(),
            },
        )
    }

    pub fn record_turn_stopped(
        &self,
        session_id: &str,
        stop_reason: &StopReason,
    ) -> Result<()> {
        let Some(meta) = self.get_session(session_id)? else {
            return Ok(());
        };
        self.append_entry(
            &meta.jsonl_path,
            &SessionEntry::TurnStopped {
                stop_reason: stop_reason.clone(),
                at: Utc::now(),
            },
        )
    }

    /// Loads any error / abnormal-stop / interruption notices recorded after the last message.
    pub fn load_trailing_notices(&self, session_id: &str) -> Result<Vec<(String, bool)>> {
        let Some(meta) = self.get_session(session_id)? else {
            return Ok(Vec::new());
        };
        if !meta.jsonl_path.exists() {
            return Ok(Vec::new());
        }
        let file = File::open(&meta.jsonl_path)?;
        let reader = BufReader::new(file);
        let mut notices = Vec::new();
        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<SessionEntry>(trimmed) {
                match entry {
                    SessionEntry::Message { .. }
                    | SessionEntry::Compacted { .. }
                    | SessionEntry::Compaction { .. } => {
                        notices.clear();
                    }
                    SessionEntry::Interrupted { .. } => {
                        notices.push(("Session interrupted by user.".to_string(), false));
                    }
                    SessionEntry::Error { message, .. } => {
                        notices.push((message, true));
                    }
                    SessionEntry::TurnStopped { stop_reason, .. } => match stop_reason {
                        StopReason::MaxTokens => {
                            notices.push((
                                "Stopped: model reached maximum output token limit (MAX_TOKENS)."
                                    .to_string(),
                                true,
                            ));
                        }
                        StopReason::Other(reason) => {
                            notices.push((
                                format!("Stopped unexpectedly: {reason}"),
                                true,
                            ));
                        }
                        _ => {}
                    },
                    SessionEntry::SessionCreated { .. } | SessionEntry::MetaUpdated { .. } => {}
                }
            }
        }
        Ok(notices)
    }

    pub fn default_title_from_text(text: &str) -> Option<String> {
        let first_line = text.lines().next().unwrap_or("").trim();
        if first_line.is_empty() {
            return None;
        }
        let mut t: String = first_line.chars().take(42).collect();
        if first_line.chars().count() > 42 {
            t.push('…');
        }
        Some(t)
    }

    pub fn update_session_title(&self, session_id: &str, title: &str) -> Result<()> {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let Some(meta) = self.get_session(session_id)? else {
            return Ok(());
        };
        let now = Utc::now();
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "UPDATE sessions SET title = ?1, updated_at = ?2 WHERE id = ?3",
            params![trimmed, now.to_rfc3339(), session_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;

        drop(conn);
        let _ = self.link_extracted_issues_for_text(
            session_id,
            &meta.space_id,
            trimmed,
            None,
            "title",
            None,
            now,
        );
        self.append_entry(
            &meta.jsonl_path,
            &SessionEntry::MetaUpdated {
                title: Some(trimmed.to_string()),
                provider_id: None,
                model_id: None,
                updated_at: now,
            },
        )
    }

    pub fn update_session_model(
        &self,
        session_id: &str,
        provider_id: &str,
        model_id: &str,
    ) -> Result<()> {
        self.set_session_target(session_id, &AgentTarget::native(provider_id, model_id))
    }

    /// Updates a session's typed [`AgentTarget`] and synchronizes legacy `provider_id`/`model_id` columns.
    /// When the runtime itself changes (e.g. Claude Code -> Antigravity), clears `external_session_id`
    /// so the new runtime never tries to resume another runtime's conversation ID.
    pub fn set_session_target(&self, session_id: &str, target: &AgentTarget) -> Result<()> {
        let Some(meta) = self.get_session(session_id)? else {
            return Ok(());
        };
        let runtime_changed = meta.target.runtime_id() != target.runtime_id();
        let (provider_id, model_id) = target.legacy_provider_model();
        let target_json = serde_json::to_string(target)
            .map_err(|e| AgentError::Storage(format!("failed to serialize session target: {e}")))?;
        let now = Utc::now();
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        if runtime_changed {
            conn.execute(
                "UPDATE sessions SET provider_id = ?1, model_id = ?2, target_json = ?3, external_session_id = NULL, updated_at = ?4 WHERE id = ?5",
                params![provider_id, model_id, target_json, now.to_rfc3339(), session_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        } else {
            conn.execute(
                "UPDATE sessions SET provider_id = ?1, model_id = ?2, target_json = ?3, updated_at = ?4 WHERE id = ?5",
                params![provider_id, model_id, target_json, now.to_rfc3339(), session_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        }

        drop(conn);
        self.append_entry(
            &meta.jsonl_path,
            &SessionEntry::MetaUpdated {
                title: None,
                provider_id: Some(provider_id),
                model_id: Some(model_id),
                updated_at: now,
            },
        )
    }

    /// Persists or clears the external runtime session identifier (e.g. Claude Code / Pi session ID).
    pub fn set_session_external_id(
        &self,
        session_id: &str,
        external_session_id: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "UPDATE sessions SET external_session_id = ?1, updated_at = ?2 WHERE id = ?3",
            params![external_session_id, now, session_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    /// Soft-delete a session by marking it as archived. The SQLite row and JSONL file remain
    /// intact until purged after the configured retention period.
    pub fn archive_session(&self, session_id: &SessionId) -> Result<()> {
        self.archive_session_at(session_id, Utc::now())
    }

    /// Soft-delete a session with an explicit timestamp (useful for deterministic testing).
    pub fn archive_session_at(&self, session_id: &SessionId, at: DateTime<Utc>) -> Result<()> {
        if self
            .resolve_session_identity(session_id)?
            .is_some_and(|id| id.is_any_bot())
        {
            return Err(AgentError::Storage(format!(
                "Cannot archive bot backing session '{session_id}'; pause or delete the bot instead."
            )));
        }
        let completed_space: Option<String> = {
            let mut conn = self.db.lock().expect("sqlite mutex poisoned");
            let tx = write_tx(&mut conn)
                .map_err(|e| AgentError::Storage(format!("failed to start archive session tx: {e}")))?;
            let info: Option<(String, bool, Option<String>)> = tx
                .query_row(
                    "SELECT space_id, is_bot, parent_session_id FROM sessions WHERE id = ?1",
                    params![session_id],
                    |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?)),
                )
                .ok();
            if info.as_ref().is_some_and(|(_, is_bot, _)| *is_bot) {
                return Err(AgentError::Storage(format!(
                    "Cannot archive bot backing session '{session_id}'; pause or delete the bot instead."
                )));
            }
            tx.execute(
                "UPDATE sessions SET archived_at = ?1 WHERE id = ?2",
                params![at.to_rfc3339(), session_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
            tx.commit()
                .map_err(|e| AgentError::Storage(format!("failed to commit archive session: {e}")))?;
            info.and_then(|(space_id, is_bot, parent)| {
                if !is_bot && parent.is_none() {
                    Some(space_id)
                } else {
                    None
                }
            })
        };

        if let Some(space_id) = completed_space {
            self.emit_activity(ActivityEvent {
                id: format!("session_completed:{session_id}"),
                timestamp: at,
                space_id,
                kind: ActivityKind::SessionCompleted,
                entity_id: Some(session_id.clone()),
                cycle_time_secs: None,
            });
        }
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
            tracing::info!(
                session_id = %session.id,
                space_id = %session.space_id,
                actor = "system",
                message_count = session.message_count,
                "expired archived session purged"
            );
            purged += 1;
        }
        Ok(purged)
    }

    pub fn attachments_dir(&self) -> PathBuf {
        self.data_dir.join("attachments")
    }

    pub fn session_attachments_dir(&self, session_id: &str) -> PathBuf {
        self.attachments_dir().join(session_id)
    }

    pub fn comms_attachments_dir(&self) -> PathBuf {
        self.attachments_dir().join("comms")
    }

    pub fn delete_session(&self, session_id: &SessionId) -> Result<()> {
        if self
            .resolve_session_identity(session_id)?
            .is_some_and(|id| id.is_any_bot())
        {
            return Err(AgentError::Storage(format!(
                "Cannot delete bot backing session '{session_id}'; delete the bot instead."
            )));
        }
        if self
            .get_session_with_is_bot(session_id)?
            .is_some_and(|(_, is_bot)| is_bot)
        {
            return Err(AgentError::Storage(format!(
                "Cannot delete bot backing session '{session_id}'; delete the bot instead."
            )));
        }

        let children = self.list_subagent_sessions(session_id).unwrap_or_default();
        for child in children {
            let _ = self.delete_session(&child.id);
        }

        let meta = self.get_session(session_id)?;
        {
            let mut conn = self.db.lock().expect("sqlite mutex poisoned");
            let tx = write_tx(&mut conn)
                .map_err(|e| AgentError::Storage(format!("failed to start delete session tx: {e}")))?;
            // Re-check inside the write transaction (TOCTOU): never delete a bot backing session.
            let is_bot_session: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1 AND is_bot != 0)
                         OR EXISTS(SELECT 1 FROM bots WHERE session_id = ?1)",
                    params![session_id],
                    |r| r.get(0),
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            if is_bot_session {
                return Err(AgentError::Storage(format!(
                    "Cannot delete bot backing session '{session_id}'; delete the bot instead."
                )));
            }
            tx.execute(
                "DELETE FROM pending_messages WHERE session_id = ?1",
                params![session_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
            tx.execute(
                "DELETE FROM schedules WHERE session_id = ?1",
                params![session_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
            tx.execute(
                "DELETE FROM issue_session_links WHERE session_id = ?1",
                params![session_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
            tx.execute("DELETE FROM sessions WHERE id = ?1", params![session_id])
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            tx.commit()
                .map_err(|e| AgentError::Storage(format!("failed to commit delete session: {e}")))?;
        }
        if let Some(m) = meta {
            if m.jsonl_path.exists() {
                let _ = std::fs::remove_file(&m.jsonl_path);
            }
            let att_dir = self.session_attachments_dir(&m.id);
            if att_dir.exists() {
                let _ = std::fs::remove_dir_all(&att_dir);
            }
        }
        Ok(())
    }

    // ---- In-flight turns (a turn cut off by a restart is reported on the next start) ----

    /// Records that `session_id` has a turn running since `started_at`. The marker outlives the
    /// process, so a turn cut off by a crash or restart can be reported on the next start
    /// ([`Self::take_in_flight_turns`]). Deleting the session removes it. Returns `false` (and
    /// records nothing) for a session without a row, e.g. the built-in root session.
    pub fn mark_turn_in_flight(&self, session_id: &str, started_at: DateTime<Utc>) -> Result<bool> {
        let conn = self.lock_db();
        let n = conn
            .execute(
                "INSERT OR REPLACE INTO session_turns_in_flight (session_id, started_at)
                 SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM sessions WHERE id = ?1)",
                params![session_id, started_at.to_rfc3339()],
            )
            .map_err(storage_err)?;
        Ok(n > 0)
    }

    /// Clears the in-flight marker of `session_id`; returns whether one was set.
    pub fn clear_turn_in_flight(&self, session_id: &str) -> Result<bool> {
        let conn = self.lock_db();
        let n = conn
            .execute(
                "DELETE FROM session_turns_in_flight WHERE session_id = ?1",
                params![session_id],
            )
            .map_err(storage_err)?;
        Ok(n > 0)
    }

    /// Sessions marked in flight, oldest turn first, as `(session_id, started_at)`.
    pub fn in_flight_turns(&self) -> Result<Vec<(String, DateTime<Utc>)>> {
        self.read(|conn| Self::in_flight_turns_conn(conn))
    }

    /// Atomically reads and clears every in-flight marker, for startup (nothing runs yet), so
    /// each interrupted turn is reported once even across repeated restarts.
    pub fn take_in_flight_turns(&self) -> Result<Vec<(String, DateTime<Utc>)>> {
        self.write(|tx| {
            let turns = Self::in_flight_turns_conn(tx)?;
            tx.execute("DELETE FROM session_turns_in_flight", [])
                .map_err(storage_err)?;
            Ok(turns)
        })
    }

    fn in_flight_turns_conn(conn: &Connection) -> Result<Vec<(String, DateTime<Utc>)>> {
        let mut stmt = conn
            .prepare(
                "SELECT session_id, started_at FROM session_turns_in_flight
                 ORDER BY started_at ASC, session_id ASC",
            )
            .map_err(storage_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(storage_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (session_id, raw) = row.map_err(storage_err)?;
            let started_at = DateTime::parse_from_rfc3339(&raw)
                .map(|t| t.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            out.push((session_id, started_at));
        }
        Ok(out)
    }

    // ---- Pending Messages (persisted across app restarts) ----

    pub fn enqueue_pending_message(&self, session_id: &str, message: &Message) -> Result<()> {
        self.enqueue_pending_message_with_mode(session_id, message, false)
    }

    pub fn enqueue_pending_message_with_mode(
        &self,
        session_id: &str,
        message: &Message,
        unattended: bool,
    ) -> Result<()> {
        let json = serde_json::to_string(message)?;
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "INSERT INTO pending_messages (id, session_id, message_json, created_at, unattended)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                message.id,
                session_id,
                json,
                message.created_at.to_rfc3339(),
                if unattended { 1i64 } else { 0i64 }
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
        Ok(self
            .pop_next_pending_message_with_mode(session_id)?
            .map(|(msg, _)| msg))
    }

    /// Pops the next queued message along with its `unattended` flag.
    /// Interactive user messages (`unattended = 0`) are always prioritized ahead of queued
    /// unattended wake-up/notification prompts (`unattended = 1`), preserving FIFO order within
    /// each class.
    pub fn pop_next_pending_message_with_mode(
        &self,
        session_id: &str,
    ) -> Result<Option<(Message, bool)>> {
        // S-5: parse before deleting, in one write transaction. A row that can never parse is
        // dropped with a warning (otherwise it would block the queue forever) and the next one is
        // tried; a parsed message is only removed in the same commit that hands it to the caller.
        self.write(|tx| {
            loop {
                let next: Option<(i64, String, String, i64)> = tx
                    .query_row(
                        "SELECT seq, id, message_json, unattended FROM pending_messages
                         WHERE session_id = ?1
                         ORDER BY unattended ASC, seq ASC
                         LIMIT 1",
                        params![session_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()
                    .map_err(storage_err)?;
                let Some((seq, id, raw, unattended)) = next else {
                    return Ok(None);
                };
                let parsed = serde_json::from_str::<Message>(&raw);
                tx.execute("DELETE FROM pending_messages WHERE seq = ?1", params![seq])
                    .map_err(storage_err)?;
                match parsed {
                    Ok(msg) => return Ok(Some((msg, unattended != 0))),
                    Err(err) => warn_unparseable_pending_message(session_id, &id, &raw, &err),
                }
            }
        })
    }

    /// Drains queued messages eligible for mid-turn steering into a turn running with `unattended`.
    ///
    /// - Never mixes interactive (`unattended = false`) and unattended (`unattended = true`)
    ///   messages in the same turn.
    /// - When a wake-up turn (`unattended = true`) is running and any interactive user message is
    ///   already queued, returns empty so the wake-up finishes promptly and the user message runs
    ///   as its own interactive turn.
    pub fn drain_pending_messages_for_mode(
        &self,
        session_id: &str,
        unattended: bool,
    ) -> Result<Vec<Message>> {
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        if unattended {
            let has_interactive: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pending_messages WHERE session_id = ?1 AND unattended = 0)",
                    params![session_id],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?
                != 0;
            if has_interactive {
                tx.commit()
                    .map_err(|e| AgentError::Storage(e.to_string()))?;
                return Ok(Vec::new());
            }
        }

        let mode_val = if unattended { 1i64 } else { 0i64 };
        let mut seqs = Vec::new();
        let mut out = Vec::new();
        {
            let mut stmt = tx
                .prepare(
                    "SELECT seq, message_json FROM pending_messages
                     WHERE session_id = ?1 AND unattended = ?2
                     ORDER BY seq ASC",
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![session_id, mode_val], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            for row in rows {
                let (seq, raw) = row.map_err(|e| AgentError::Storage(e.to_string()))?;
                seqs.push(seq);
                if let Ok(msg) = serde_json::from_str::<Message>(&raw) {
                    out.push(msg);
                }
            }
        }
        for seq in seqs {
            tx.execute("DELETE FROM pending_messages WHERE seq = ?1", params![seq])
                .map_err(|e| AgentError::Storage(e.to_string()))?;
        }
        tx.commit()
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(out)
    }

    pub fn drain_pending_messages(&self, session_id: &str) -> Result<Vec<Message>> {
        // S-5: delete exactly the rows that were read, in the same transaction. A blanket
        // `DELETE ... WHERE session_id = ?` would also remove messages another writer queued after
        // the SELECT, which then never get delivered.
        self.write(|tx| {
            let rows = {
                let mut stmt = tx
                    .prepare(
                        "SELECT seq, id, message_json FROM pending_messages
                         WHERE session_id = ?1
                         ORDER BY seq ASC",
                    )
                    .map_err(storage_err)?;
                let rows = stmt
                    .query_map(params![session_id], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    })
                    .map_err(storage_err)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(storage_err)?
            };
            let mut out = Vec::with_capacity(rows.len());
            for (seq, id, raw) in rows {
                tx.execute("DELETE FROM pending_messages WHERE seq = ?1", params![seq])
                    .map_err(storage_err)?;
                match serde_json::from_str::<Message>(&raw) {
                    Ok(msg) => out.push(msg),
                    Err(err) => warn_unparseable_pending_message(session_id, &id, &raw, &err),
                }
            }
            Ok(out)
        })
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

    /// Cancels a queued message of `session_id` (A-8). In the same transaction it deletes the
    /// Comms feed item mirrored for it at enqueue time (keyed by the message id), so the feed
    /// never shows a message that was never delivered. Returns whether a pending row existed.
    /// Feed items of other sessions, or of already-delivered messages, are never touched.
    pub fn cancel_pending_message(&self, session_id: &str, message_id: &str) -> Result<bool> {
        self.write(|tx| {
            let removed = tx
                .execute(
                    "DELETE FROM pending_messages WHERE id = ?1 AND session_id = ?2",
                    params![message_id, session_id],
                )
                .map_err(storage_err)?;
            if removed == 0 {
                return Ok(false);
            }
            tx.execute(
                "DELETE FROM comms_feed_items WHERE id = ?1 AND recipient_session_id = ?2",
                params![message_id, session_id],
            )
            .map_err(storage_err)?;
            Ok(true)
        })
    }

    /// Removes the queued messages of `session_id` that a user's Stop drops, with the Comms feed
    /// items mirrored for them, in one transaction, and returns them in queue order. With
    /// `keep_unattended` (bot sessions, whose wake-ups go back to the inbox), unattended rows stay
    /// queued; otherwise they are dropped too (e.g. a queued scheduled task).
    pub fn discard_pending_messages_for_stop(
        &self,
        session_id: &str,
        keep_unattended: bool,
    ) -> Result<Vec<Message>> {
        self.write(|tx| {
            let rows = {
                let mut stmt = tx
                    .prepare(
                        "SELECT seq, id, message_json FROM pending_messages
                         WHERE session_id = ?1 AND (?2 = 0 OR unattended = 0)
                         ORDER BY unattended ASC, seq ASC",
                    )
                    .map_err(storage_err)?;
                let rows = stmt
                    .query_map(params![session_id, keep_unattended], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    })
                    .map_err(storage_err)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(storage_err)?
            };
            let mut out = Vec::with_capacity(rows.len());
            for (seq, id, raw) in rows {
                tx.execute("DELETE FROM pending_messages WHERE seq = ?1", params![seq])
                    .map_err(storage_err)?;
                tx.execute(
                    "DELETE FROM comms_feed_items WHERE id = ?1 AND recipient_session_id = ?2",
                    params![id, session_id],
                )
                .map_err(storage_err)?;
                match serde_json::from_str::<Message>(&raw) {
                    Ok(msg) => out.push(msg),
                    Err(err) => warn_unparseable_pending_message(session_id, &id, &raw, &err),
                }
            }
            Ok(out)
        })
    }

    /// Puts messages that were popped but never ran back at the FRONT of `session_id`'s queue,
    /// keeping their order and mode, so they run before anything queued after them.
    pub fn requeue_pending_messages_front(
        &self,
        session_id: &str,
        messages: &[Message],
        unattended: bool,
    ) -> Result<()> {
        self.write(|tx| {
            for msg in messages.iter().rev() {
                let json =
                    serde_json::to_string(msg).map_err(|e| AgentError::Storage(e.to_string()))?;
                tx.execute(
                    "INSERT OR IGNORE INTO pending_messages
                         (seq, id, session_id, message_json, created_at, unattended)
                     VALUES ((SELECT COALESCE(MIN(seq), 1) - 1 FROM pending_messages),
                             ?1, ?2, ?3, ?4, ?5)",
                    params![
                        msg.id,
                        session_id,
                        json,
                        msg.created_at.to_rfc3339(),
                        unattended
                    ],
                )
                .map_err(storage_err)?;
            }
            Ok(())
        })
    }

    /// Number of queued messages of `session_id`; interactive ones only with `interactive_only`.
    pub fn count_pending_messages(
        &self,
        session_id: &str,
        interactive_only: bool,
    ) -> Result<usize> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.query_row(
            "SELECT COUNT(*) FROM pending_messages WHERE session_id = ?1 AND (?2 = 0 OR unattended = 0)",
            params![session_id, interactive_only],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n as usize)
        .map_err(|e| AgentError::Storage(e.to_string()))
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

    // ---- Schedules (persisted timers, intervals, and cron wake-ups) ----

    fn row_to_schedule(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduledTask> {
        let id: String = row.get(0)?;
        let session_id: String = row.get(1)?;
        let label: Option<String> = row.get(2)?;
        let prompt: String = row.get(3)?;
        let kind_str: String = row.get(4)?;
        let interval_secs: Option<i64> = row.get(5)?;
        let cron_expr: Option<String> = row.get(6)?;
        let timezone: String = row.get(7)?;
        let next_run_raw: Option<String> = row.get(8)?;
        let last_run_raw: Option<String> = row.get(9)?;
        let run_count: i64 = row.get(10)?;
        let max_runs: Option<i64> = row.get(11)?;
        let enabled: i64 = row.get(12)?;
        let paused_by_bot: i64 = row.get(13)?;
        let created_raw: String = row.get(14)?;
        let severity_raw: String = row.get(15)?;

        let kind = match kind_str.as_str() {
            "interval" => ScheduleKind::Interval {
                interval_secs: interval_secs.unwrap_or(60).max(1) as u64,
            },
            "cron" => ScheduleKind::Cron {
                expr: cron_expr.unwrap_or_default(),
                timezone,
            },
            _ => ScheduleKind::Once,
        };

        let parse_dt = |s: String| -> Option<DateTime<Utc>> {
            DateTime::parse_from_rfc3339(&s)
                .ok()
                .map(|dt| dt.with_timezone(&Utc))
        };

        Ok(ScheduledTask {
            id,
            session_id,
            label,
            prompt,
            kind,
            next_run_at: next_run_raw.and_then(parse_dt),
            last_run_at: last_run_raw.and_then(parse_dt),
            run_count: run_count.max(0) as u64,
            max_runs: max_runs.map(|v| v.max(0) as u64),
            enabled: enabled != 0,
            paused_by_bot: paused_by_bot != 0,
            severity: InboxSeverity::parse(&severity_raw).unwrap_or(InboxSeverity::Urgent),
            created_at: parse_dt(created_raw).unwrap_or_else(Utc::now),
        })
    }

    pub fn create_schedule(&self, task: &ScheduledTask) -> Result<()> {
        let (interval_secs, cron_expr, timezone) = match &task.kind {
            ScheduleKind::Once => (None, None, "local".to_string()),
            ScheduleKind::Interval { interval_secs } => {
                (Some(*interval_secs as i64), None, "local".to_string())
            }
            ScheduleKind::Cron { expr, timezone } => {
                (None, Some(expr.clone()), timezone.clone())
            }
        };

        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "INSERT INTO schedules (
                id, session_id, label, prompt, kind, interval_secs, cron_expr, timezone,
                next_run_at, last_run_at, run_count, max_runs, enabled, paused_by_bot, created_at, severity
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                task.id,
                task.session_id,
                task.label,
                task.prompt,
                task.kind.kind_str(),
                interval_secs,
                cron_expr,
                timezone,
                task.next_run_at.map(format_utc_sortable),
                task.last_run_at.map(format_utc_sortable),
                task.run_count as i64,
                task.max_runs.map(|m| m as i64),
                if task.enabled { 1i64 } else { 0i64 },
                if task.paused_by_bot { 1i64 } else { 0i64 },
                format_utc_sortable(task.created_at),
                task.severity.as_str(),
            ],
        )
        .map_err(|e| AgentError::Storage(format!("failed to create schedule: {e}")))?;
        Ok(())
    }

    pub fn list_schedules(
        &self,
        session_id: &str,
        include_disabled: bool,
    ) -> Result<Vec<ScheduledTask>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let sql = if include_disabled {
            "SELECT id, session_id, label, prompt, kind, interval_secs, cron_expr, timezone,
                    next_run_at, last_run_at, run_count, max_runs, enabled, paused_by_bot, created_at, severity
             FROM schedules
             WHERE session_id = ?1
             ORDER BY created_at DESC"
        } else {
            "SELECT id, session_id, label, prompt, kind, interval_secs, cron_expr, timezone,
                    next_run_at, last_run_at, run_count, max_runs, enabled, paused_by_bot, created_at, severity
             FROM schedules
             WHERE session_id = ?1 AND enabled = 1
             ORDER BY next_run_at ASC"
        };
        let mut stmt = conn
            .prepare(sql)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![session_id], Self::row_to_schedule)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn get_schedule(
        &self,
        session_id: &str,
        schedule_id: &str,
    ) -> Result<Option<ScheduledTask>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let res = conn.query_row(
            "SELECT id, session_id, label, prompt, kind, interval_secs, cron_expr, timezone,
                    next_run_at, last_run_at, run_count, max_runs, enabled, paused_by_bot, created_at, severity
             FROM schedules
             WHERE session_id = ?1 AND id = ?2",
            params![session_id, schedule_id],
            Self::row_to_schedule,
        );
        match res {
            Ok(task) => Ok(Some(task)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(AgentError::Storage(e.to_string())),
        }
    }

    pub fn delete_schedule(&self, session_id: &str, schedule_id: &str) -> Result<bool> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let affected = conn
            .execute(
                "DELETE FROM schedules WHERE session_id = ?1 AND id = ?2",
                params![session_id, schedule_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(affected > 0)
    }

    pub fn set_schedule_enabled(
        &self,
        session_id: &str,
        schedule_id: &str,
        enabled: bool,
        next_run_at: Option<DateTime<Utc>>,
    ) -> Result<bool> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let affected = conn
            .execute(
                "UPDATE schedules
                 SET enabled = ?3, paused_by_bot = 0, next_run_at = ?4
                 WHERE session_id = ?1 AND id = ?2",
                params![
                    session_id,
                    schedule_id,
                    if enabled { 1i64 } else { 0i64 },
                    next_run_at.map(format_utc_sortable),
                ],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(affected > 0)
    }

    /// Atomically claims all enabled schedules whose `next_run_at <= now`, advancing `run_count`,
    /// `last_run_at`, and `next_run_at` (or disabling one-shot / exhausted schedules) before returning.
    ///
    /// Never claims schedules belonging to a paused bot's session.
    pub fn claim_due_schedules(&self, now: DateTime<Utc>) -> Result<Vec<ScheduledTask>> {
        let now_str = format_utc_sortable(now);
        // S-2: the SELECT and every claim UPDATE commit as one unit, so a crash mid-loop can't
        // leave some due schedules advanced and others not (and another connection can't claim
        // the same rows in between).
        self.write(|tx| {
            let mut due = {
                let mut stmt = tx
                    .prepare(
                        "SELECT s.id, s.session_id, s.label, s.prompt, s.kind, s.interval_secs, s.cron_expr, s.timezone,
                                s.next_run_at, s.last_run_at, s.run_count, s.max_runs, s.enabled, s.paused_by_bot, s.created_at, s.severity
                         FROM schedules s
                         WHERE s.enabled = 1
                           AND s.next_run_at IS NOT NULL
                           AND s.next_run_at <= ?1
                           AND NOT EXISTS (
                               SELECT 1 FROM bots b
                               WHERE b.session_id = s.session_id AND b.paused = 1
                           )
                         ORDER BY s.next_run_at ASC",
                    )
                    .map_err(storage_err)?;
                let rows = stmt
                    .query_map(params![now_str], Self::row_to_schedule)
                    .map_err(storage_err)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(storage_err)?
            };

            for task in &mut due {
                let new_count = task.run_count + 1;
                let next_run = task.compute_next_run_after(now, new_count);
                let still_enabled = next_run.is_some();

                tx.execute(
                    "UPDATE schedules
                     SET run_count = ?2, last_run_at = ?3, next_run_at = ?4, enabled = ?5
                     WHERE id = ?1",
                    params![
                        task.id,
                        new_count as i64,
                        now_str,
                        next_run.map(format_utc_sortable),
                        if still_enabled { 1i64 } else { 0i64 },
                    ],
                )
                .map_err(storage_err)?;

                task.run_count = new_count;
                task.last_run_at = Some(now);
                task.next_run_at = next_run;
                task.enabled = still_enabled;
            }

            Ok(due)
        })
    }

    // ---- Bots ----

    fn thinking_to_str(level: ThinkingLevel) -> &'static str {
        match level {
            ThinkingLevel::Off => "off",
            ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
        }
    }

    fn str_to_thinking(s: &str) -> ThinkingLevel {
        match s {
            "off" => ThinkingLevel::Off,
            "low" => ThinkingLevel::Low,
            "high" => ThinkingLevel::High,
            _ => ThinkingLevel::Medium,
        }
    }

    fn parse_working_hours_json(raw: &str) -> BotWorkingHours {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            BotWorkingHours::default()
        } else {
            serde_json::from_str::<BotWorkingHours>(trimmed)
                .map(|s| s.normalized())
                .unwrap_or_default()
        }
    }

    fn serialize_working_hours(schedule: &BotWorkingHours) -> String {
        serde_json::to_string(&schedule.normalized()).unwrap_or_default()
    }

    fn row_to_bot_meta(row: &rusqlite::Row<'_>) -> rusqlite::Result<BotMeta> {
        let thinking_str: String = row.get(5)?;
        let bd: String = row.get(6)?;
        let threshold: i64 = row.get(7)?;
        let paused: i64 = row.get(8)?;
        let created_str: String = row.get(9)?;
        let updated_str: String = row.get(10)?;
        let working_hours_raw: String = row.get(11).unwrap_or_default();
        let target_json: Option<String> = row.get(12)?;
        let avatar_version: Option<String> = row
            .get::<_, Option<String>>(13)?
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let target = target_json
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
            .and_then(|raw| serde_json::from_str::<AgentTarget>(raw).ok());
        Ok(BotMeta {
            id: row.get(0)?,
            space_id: row.get(1)?,
            session_id: row.get(2)?,
            name: row.get(3)?,
            icon: row.get(4)?,
            target,
            thinking_level: Self::str_to_thinking(&thinking_str),
            bot_dir: PathBuf::from(bd),
            auto_compact_threshold: threshold.max(10) as usize,
            paused: paused != 0,
            working_hours: Self::parse_working_hours_json(&working_hours_raw),
            created_at: DateTime::parse_from_rfc3339(&created_str)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now()),
            updated_at: DateTime::parse_from_rfc3339(&updated_str)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now()),
            avatar_version,
        })
    }

    fn default_custom_bot_agent_md(name: &str, initial_prompt: &str) -> String {
        let prompt_trimmed = initial_prompt.trim();
        if prompt_trimmed.is_empty() {
            format!(
                "# {name}\n\nYou are {name}, a persistent background agent.\n\
                 Maintain important long-term context in your hierarchical `memory/` directory (indexed by `memory/index.md`).\n"
            )
        } else {
            format!("# {name}\n\n{prompt_trimmed}\n")
        }
    }

    /// Creates a bot; `target: None` makes it follow the space/global default at each run.
    pub fn create_bot(
        &self,
        space_id: impl Into<String>,
        name: impl Into<String>,
        icon: impl Into<String>,
        initial_prompt: impl AsRef<str>,
        target: Option<AgentTarget>,
        thinking_level: ThinkingLevel,
    ) -> Result<BotMeta> {
        let id = new_id();
        let session_id = format!("bot-{id}");
        let space_id = space_id.into();
        if space_id == ROOT_SPACE_ID {
            return Err(AgentError::Storage(
                "The root space's only bot is the built-in Horsie root bot.".to_string(),
            ));
        }
        if !self.list_bots_in_space(&space_id)?.is_empty() {
            return Err(AgentError::Storage(
                "Each space can only have one bot (the space maintainer bot).".to_string(),
            ));
        }
        let name = {
            let trimmed = name.into().trim().to_string();
            if trimmed.is_empty() {
                "New Bot".to_string()
            } else {
                trimmed
            }
        };
        let icon = {
            let trimmed = icon.into().trim().to_string();
            if trimmed.is_empty() {
                "🤖".to_string()
            } else {
                trimmed
            }
        };
        let (provider_id, model_id, target_json) = Self::bot_target_columns(target.as_ref())?;
        let now = Utc::now();
        let now_str = now.to_rfc3339();

        let bot_dir = self.bots_dir.join(&id);
        std::fs::create_dir_all(&bot_dir)?;
        let jsonl_path = bot_dir.join("history.jsonl");

        let agent_md = Self::default_custom_bot_agent_md(&name, initial_prompt.as_ref());

        self.append_entry(
            &jsonl_path,
            &SessionEntry::SessionCreated {
                id: session_id.clone(),
                title: name.clone(),
                provider_id: provider_id.clone(),
                model_id: model_id.clone(),
                created_at: now,
            },
        )?;

        let auto_compact_threshold = 1000usize;
        let meta = BotMeta {
            id: id.clone(),
            space_id: space_id.clone(),
            session_id: session_id.clone(),
            name: name.clone(),
            icon: icon.clone(),
            target,
            thinking_level,
            bot_dir: bot_dir.clone(),
            auto_compact_threshold,
            paused: false,
            working_hours: BotWorkingHours::default(),
            created_at: now,
            updated_at: now,
            avatar_version: None,
        };

        let profile_id = Self::bot_profile_id(&meta.id);
        let thinking_str = Self::thinking_to_str(meta.thinking_level);

        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("failed to start create bot tx: {e}")))?;

        tx.execute(
            "INSERT INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![profile_id, agent_md, target_json, thinking_str, now_str],
        )
        .map_err(|e| AgentError::Storage(format!("failed to insert bot agent profile: {e}")))?;

        tx.execute(
            "INSERT INTO sessions (id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, is_bot, target_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, 1, ?9)",
            params![
                meta.session_id,
                meta.space_id,
                meta.name,
                now_str,
                now_str,
                provider_id,
                model_id,
                jsonl_path.to_string_lossy().as_ref(),
                target_json,
            ],
        )
        .map_err(|e| AgentError::Storage(format!("failed to insert bot backing session: {e}")))?;

        tx.execute(
            "INSERT INTO bots (id, space_id, session_id, name, icon, thinking_level, bot_dir, auto_compact_threshold, paused, created_at, updated_at, target_json, agent_profile_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10, ?11, ?12)",
            params![
                meta.id,
                meta.space_id,
                meta.session_id,
                meta.name,
                meta.icon,
                thinking_str,
                meta.bot_dir.to_string_lossy().as_ref(),
                meta.auto_compact_threshold as i64,
                now_str,
                now_str,
                target_json,
                profile_id,
            ],
        )
        .map_err(|e| AgentError::Storage(format!("failed to insert bot: {e}")))?;

        tx.commit()
            .map_err(|e| AgentError::Storage(format!("failed to commit create bot: {e}")))?;
        drop(conn);

        self.ensure_bot_memory(&meta.id, &meta.name)?;

        Ok(meta)
    }

    pub fn list_all_bots(&self) -> Result<Vec<BotMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT b.id, b.space_id, b.session_id, b.name, b.icon,
                        CASE WHEN ap.id IS NOT NULL AND ap.default_thinking_level IS NOT NULL THEN ap.default_thinking_level ELSE b.thinking_level END,
                        b.bot_dir, b.auto_compact_threshold, b.paused, b.created_at, b.updated_at, b.working_hours_json,
                        CASE WHEN ap.id IS NOT NULL THEN ap.default_target_json ELSE b.target_json END,
                        ap.avatar_version
                 FROM bots b
                 LEFT JOIN agent_profiles ap ON ap.id = COALESCE(b.agent_profile_id, 'bot:' || b.id)
                 ORDER BY b.created_at ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], Self::row_to_bot_meta)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn list_bots_in_space(&self, space_id: &str) -> Result<Vec<BotMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT b.id, b.space_id, b.session_id, b.name, b.icon,
                        CASE WHEN ap.id IS NOT NULL AND ap.default_thinking_level IS NOT NULL THEN ap.default_thinking_level ELSE b.thinking_level END,
                        b.bot_dir, b.auto_compact_threshold, b.paused, b.created_at, b.updated_at, b.working_hours_json,
                        CASE WHEN ap.id IS NOT NULL THEN ap.default_target_json ELSE b.target_json END,
                        ap.avatar_version
                 FROM bots b
                 LEFT JOIN agent_profiles ap ON ap.id = COALESCE(b.agent_profile_id, 'bot:' || b.id)
                 WHERE b.space_id = ?1
                 ORDER BY b.created_at ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![space_id], Self::row_to_bot_meta)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn get_bot(&self, bot_id: &str) -> Result<Option<BotMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        Self::get_bot_conn(&conn, bot_id)
    }

    fn get_bot_conn(conn: &Connection, bot_id: &str) -> Result<Option<BotMeta>> {
        let mut stmt = conn
            .prepare(
                "SELECT b.id, b.space_id, b.session_id, b.name, b.icon,
                        CASE WHEN ap.id IS NOT NULL AND ap.default_thinking_level IS NOT NULL THEN ap.default_thinking_level ELSE b.thinking_level END,
                        b.bot_dir, b.auto_compact_threshold, b.paused, b.created_at, b.updated_at, b.working_hours_json,
                        CASE WHEN ap.id IS NOT NULL THEN ap.default_target_json ELSE b.target_json END,
                        ap.avatar_version
                 FROM bots b
                 LEFT JOIN agent_profiles ap ON ap.id = COALESCE(b.agent_profile_id, 'bot:' || b.id)
                 WHERE b.id = ?1",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut rows = stmt
            .query_map(params![bot_id], Self::row_to_bot_meta)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        if let Some(row) = rows.next() {
            Ok(Some(row.map_err(|e| AgentError::Storage(e.to_string()))?))
        } else {
            Ok(None)
        }
    }

    pub fn get_bot_by_session_id(&self, session_id: &str) -> Result<Option<BotMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT b.id, b.space_id, b.session_id, b.name, b.icon,
                        CASE WHEN ap.id IS NOT NULL AND ap.default_thinking_level IS NOT NULL THEN ap.default_thinking_level ELSE b.thinking_level END,
                        b.bot_dir, b.auto_compact_threshold, b.paused, b.created_at, b.updated_at, b.working_hours_json,
                        CASE WHEN ap.id IS NOT NULL THEN ap.default_target_json ELSE b.target_json END,
                        ap.avatar_version
                 FROM bots b
                 LEFT JOIN agent_profiles ap ON ap.id = COALESCE(b.agent_profile_id, 'bot:' || b.id)
                 WHERE b.session_id = ?1",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut rows = stmt
            .query_map(params![session_id], Self::row_to_bot_meta)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        if let Some(row) = rows.next() {
            return Ok(Some(row.map_err(|e| AgentError::Storage(e.to_string()))?));
        }
        drop(rows);
        if is_builtin_root_session_id(session_id) {
            let alt = if session_id == BUILTIN_HORSIE_SESSION_ID {
                LEGACY_TI_SESSION_ID
            } else {
                BUILTIN_HORSIE_SESSION_ID
            };
            let mut alt_rows = stmt
                .query_map(params![alt], Self::row_to_bot_meta)
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            if let Some(row) = alt_rows.next() {
                return Ok(Some(row.map_err(|e| AgentError::Storage(e.to_string()))?));
            }
        }
        Ok(None)
    }

    /// Resolves the single DB-backed [`SessionIdentity`] for `session_id`, canonicalizing
    /// `ROOT_SPACE_ID`/`LEGACY_ROOT_SPACE_ID` and `BUILTIN_HORSIE_SESSION_ID`/`LEGACY_TI_SESSION_ID`.
    ///
    /// Returns `Ok(None)` for unknown/orphan sessions, dangling `is_bot = 1` sessions without a
    /// `bots` row, or subagents whose parent session cannot be resolved (fail-closed).
    pub fn resolve_session_identity(&self, session_id: &str) -> Result<Option<SessionIdentity>> {
        self.resolve_session_identity_depth(session_id, 0)
    }

    /// Resolves the plugin profile owner (`bot:<id>` vs `space:<id>`) for `session_id` via
    /// [`Self::resolve_session_identity`]. Unresolvable sessions return `None` (fail-closed).
    pub fn session_plugin_profile_owner(&self, session_id: &str) -> Option<PluginProfileOwner> {
        self.resolve_session_identity(session_id)
            .ok()
            .flatten()
            .map(|identity| identity.plugin_profile_owner())
    }

    fn resolve_session_identity_depth(
        &self,
        session_id: &str,
        depth: usize,
    ) -> Result<Option<SessionIdentity>> {
        const MAX_SUBAGENT_DEPTH: usize = 16;
        if depth > MAX_SUBAGENT_DEPTH {
            return Ok(None);
        }

        // 1. Built-in Horsie root bot (canonical + legacy session IDs).
        // Defense-in-depth: if a DB row exists with parent_session_id set, fall through to the
        // subagent path so a corrupted row can never escalate to RootAdmin.
        if is_builtin_root_session_id(session_id) {
            let canonical_sid = BUILTIN_HORSIE_SESSION_ID;
            let is_recorded_subagent = self
                .get_session(session_id)?
                .or_else(|| {
                    if session_id != canonical_sid {
                        self.get_session(canonical_sid).ok().flatten()
                    } else {
                        None
                    }
                })
                .is_some_and(|s| s.parent_session_id.is_some());
            if !is_recorded_subagent {
                let bot_id = self
                    .get_space_bot(ROOT_SPACE_ID)?
                    .map(|b| b.id)
                    .unwrap_or_else(|| BUILTIN_HORSIE_BOT_ID.to_string());
                return Ok(Some(SessionIdentity {
                    session_id: canonical_sid.to_string(),
                    space_id: ROOT_SPACE_ID.to_string(),
                    role: SessionRole::BuiltinRootBot { bot_id },
                }));
            }
        }

        // 2. Any bot backing session registered in `bots`.
        if let Some(bot) = self.get_bot_by_session_id(session_id)? {
            let space_id = canonical_space_id(&bot.space_id).to_string();
            let role = if is_builtin_root_bot_id(&bot.id)
                || is_builtin_root_session_id(&bot.session_id)
            {
                SessionRole::BuiltinRootBot { bot_id: bot.id }
            } else if space_id == ROOT_SPACE_ID {
                // Extra non-builtin bots in ROOT_SPACE_ID are strictly LegacyBot (I-4).
                SessionRole::LegacyBot {
                    space_id: space_id.clone(),
                    bot_id: bot.id,
                }
            } else {
                let is_maintainer = self
                    .get_space_bot(&space_id)?
                    .is_some_and(|m| m.id == bot.id);
                if is_maintainer {
                    SessionRole::SpaceMaintainer {
                        space_id: space_id.clone(),
                        bot_id: bot.id,
                    }
                } else {
                    SessionRole::LegacyBot {
                        space_id: space_id.clone(),
                        bot_id: bot.id,
                    }
                }
            };
            let canonical_sid = canonical_session_id(&bot.session_id).to_string();
            return Ok(Some(SessionIdentity {
                session_id: canonical_sid,
                space_id,
                role,
            }));
        }

        // 3. Session row in `sessions` (coding session or subagent).
        let Some((sess, is_bot_flag)) = self.get_session_with_is_bot(session_id)? else {
            return Ok(None);
        };
        let space_id = canonical_space_id(&sess.space_id).to_string();

        if let Some(parent_session_id) = sess.parent_session_id {
            // Resolve nearest non-subagent ancestor (fail-closed if parent is missing/cyclic).
            let Some(parent_identity) =
                self.resolve_session_identity_depth(&parent_session_id, depth + 1)?
            else {
                return Ok(None);
            };
            let parent_role = match parent_identity.role {
                SessionRole::BuiltinRootBot { bot_id } => {
                    ParentSessionRole::BuiltinRootBot { bot_id }
                }
                SessionRole::SpaceMaintainer { space_id, bot_id } => {
                    ParentSessionRole::SpaceMaintainer { space_id, bot_id }
                }
                SessionRole::LegacyBot { space_id, bot_id } => {
                    ParentSessionRole::LegacyBot { space_id, bot_id }
                }
                SessionRole::CodingSession { space_id } => {
                    ParentSessionRole::CodingSession { space_id }
                }
                SessionRole::Subagent { parent_role, .. } => parent_role,
            };
            return Ok(Some(SessionIdentity {
                session_id: sess.id,
                space_id,
                role: SessionRole::Subagent {
                    parent_session_id,
                    parent_role,
                },
            }));
        }

        // Fail closed if a dangling `is_bot = 1` row has no corresponding `bots` row.
        if is_bot_flag {
            return Ok(None);
        }

        Ok(Some(SessionIdentity {
            session_id: sess.id,
            space_id: space_id.clone(),
            role: SessionRole::CodingSession { space_id },
        }))
    }

    /// Persists a validated custom avatar image on the bot's `agent_profiles` row.
    /// Returns `Ok(true)` if the bot exists and was updated, or `Ok(false)` if no such bot exists.
    pub fn set_bot_avatar(
        &self,
        bot_id: &str,
        mime: &str,
        bytes: &[u8],
        version: &str,
    ) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("failed to start set_bot_avatar tx: {e}")))?;

        let bot_row: Option<(String, String)> = tx
            .query_row(
                "SELECT COALESCE(agent_profile_id, 'bot:' || id), created_at FROM bots WHERE id = ?1",
                params![bot_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| AgentError::Storage(format!("lookup bot for avatar: {e}")))?;

        let Some((profile_id, created_at)) = bot_row else {
            return Ok(false);
        };

        tx.execute(
            "INSERT INTO agent_profiles (id, instructions_md, created_at, updated_at, avatar_mime, avatar_bytes, avatar_version)
             VALUES (?1, '', ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                avatar_mime = excluded.avatar_mime,
                avatar_bytes = excluded.avatar_bytes,
                avatar_version = excluded.avatar_version,
                updated_at = excluded.updated_at",
            params![profile_id, created_at, now, mime, bytes, version],
        )
        .map_err(|e| AgentError::Storage(format!("persist bot avatar: {e}")))?;

        tx.execute(
            "UPDATE bots SET updated_at = ?1, agent_profile_id = ?2 WHERE id = ?3",
            params![now, profile_id, bot_id],
        )
        .map_err(|e| AgentError::Storage(format!("bump bot updated_at for avatar: {e}")))?;

        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit set_bot_avatar: {e}")))?;
        Ok(true)
    }

    /// Loads a bot's custom avatar `(mime, bytes, version)` from `agent_profiles`, if set.
    pub fn get_bot_avatar(&self, bot_id: &str) -> Result<Option<(String, Vec<u8>, String)>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let row: Option<(Option<String>, Option<Vec<u8>>, Option<String>)> = conn
            .query_row(
                "SELECT ap.avatar_mime, ap.avatar_bytes, ap.avatar_version
                 FROM bots b
                 JOIN agent_profiles ap ON ap.id = COALESCE(b.agent_profile_id, 'bot:' || b.id)
                 WHERE b.id = ?1",
                params![bot_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|e| AgentError::Storage(format!("get bot avatar: {e}")))?;

        match row {
            Some((Some(mime), Some(bytes), Some(version)))
                if !mime.is_empty() && !bytes.is_empty() && !version.is_empty() =>
            {
                Ok(Some((mime, bytes, version)))
            }
            _ => Ok(None),
        }
    }

    /// Clears a bot's custom avatar (reverting to its emoji `icon`).
    /// Returns `Ok(true)` if the bot exists, or `Ok(false)` if no such bot exists.
    pub fn clear_bot_avatar(&self, bot_id: &str) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("failed to start clear_bot_avatar tx: {e}")))?;

        let profile_id: Option<String> = tx
            .query_row(
                "SELECT COALESCE(agent_profile_id, 'bot:' || id) FROM bots WHERE id = ?1",
                params![bot_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| AgentError::Storage(format!("lookup bot for clear_bot_avatar: {e}")))?;

        let Some(profile_id) = profile_id else {
            return Ok(false);
        };

        tx.execute(
            "UPDATE agent_profiles
             SET avatar_mime = NULL, avatar_bytes = NULL, avatar_version = NULL, updated_at = ?1
             WHERE id = ?2",
            params![now, profile_id],
        )
        .map_err(|e| AgentError::Storage(format!("clear bot avatar: {e}")))?;

        tx.execute(
            "UPDATE bots SET updated_at = ?1 WHERE id = ?2",
            params![now, bot_id],
        )
        .map_err(|e| AgentError::Storage(format!("bump bot updated_at on clear avatar: {e}")))?;

        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit clear_bot_avatar: {e}")))?;
        Ok(true)
    }

    pub fn update_bot(&self, bot: &BotMeta) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let working_hours_json = Self::serialize_working_hours(&bot.working_hours);
        let (provider_id, model_id, target_json) = Self::bot_target_columns(bot.target.as_ref())?;
        let thinking_str = Self::thinking_to_str(bot.thinking_level);
        let profile_id = Self::bot_profile_id(&bot.id);
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("failed to start update bot tx: {e}")))?;
        tx.execute(
            "INSERT INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
             VALUES (?1, '', ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
                default_target_json = excluded.default_target_json,
                default_thinking_level = excluded.default_thinking_level,
                updated_at = excluded.updated_at",
            params![
                profile_id,
                target_json,
                thinking_str,
                bot.created_at.to_rfc3339(),
                now,
            ],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        tx.execute(
            "UPDATE bots
             SET name = ?1, icon = ?2, thinking_level = ?3,
                 auto_compact_threshold = ?4, paused = ?5, working_hours_json = ?6, updated_at = ?7, target_json = ?8, agent_profile_id = ?9
             WHERE id = ?10",
            params![
                bot.name,
                bot.icon,
                thinking_str,
                bot.auto_compact_threshold as i64,
                if bot.paused { 1 } else { 0 },
                working_hours_json,
                now,
                target_json,
                profile_id,
                bot.id,
            ],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        tx.execute(
            "UPDATE sessions SET title = ?1, updated_at = ?2 WHERE id = ?3",
            params![bot.name, now, bot.session_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        // A bot following the defaults keeps its last resolved target until its next run.
        if let Some(ref new_target) = bot.target {
            let prev_runtime: Option<String> = tx
                .query_row(
                    "SELECT target_json, provider_id, model_id FROM sessions WHERE id = ?1",
                    params![bot.session_id],
                    |row| {
                        let tj: Option<String> = row.get(0)?;
                        let pid: String = row.get(1)?;
                        let mid: String = row.get(2)?;
                        Ok(AgentTarget::from_json_or_legacy(tj.as_deref(), &pid, &mid)
                            .runtime_id()
                            .to_string())
                    },
                )
                .ok();
            let runtime_changed = prev_runtime.as_deref() != Some(new_target.runtime_id());
            if runtime_changed {
                tx.execute(
                    "UPDATE sessions SET provider_id = ?1, model_id = ?2, target_json = ?3, external_session_id = NULL WHERE id = ?4",
                    params![provider_id, model_id, target_json, bot.session_id],
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            } else {
                tx.execute(
                    "UPDATE sessions SET provider_id = ?1, model_id = ?2, target_json = ?3 WHERE id = ?4",
                    params![provider_id, model_id, target_json, bot.session_id],
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            }
        }
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("failed to commit update bot: {e}")))?;
        Ok(())
    }

    /// `(provider_id, model_id, target_json)` for a bot and its backing session; `None` stores a
    /// NULL target and blank legacy columns until a run resolves one.
    fn bot_target_columns(target: Option<&AgentTarget>) -> Result<(String, String, Option<String>)> {
        let Some(target) = target else {
            return Ok((String::new(), String::new(), None));
        };
        let (provider_id, model_id) = target.legacy_provider_model();
        let json = serde_json::to_string(target)
            .map_err(|e| AgentError::Storage(format!("failed to serialize bot target: {e}")))?;
        Ok((provider_id, model_id, Some(json)))
    }

    /// Persists a bot's opt-in local working-hours schedule and returns the updated `BotMeta`.
    pub fn set_bot_working_hours(
        &self,
        bot_id: &str,
        schedule: &BotWorkingHours,
    ) -> Result<BotMeta> {
        let normalized = schedule.normalized();
        if normalized.enabled {
            normalized.validate().map_err(AgentError::Other)?;
        }
        let Some(mut bot) = self.get_bot(bot_id)? else {
            return Err(AgentError::Storage(format!("bot not found: {bot_id}")));
        };
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let json = Self::serialize_working_hours(&normalized);
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "UPDATE bots SET working_hours_json = ?1, updated_at = ?2 WHERE id = ?3",
            params![json, now_str, bot.id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        bot.working_hours = normalized;
        bot.updated_at = now;
        Ok(bot)
    }

    /// Atomically sets a bot's paused state and pauses/resumes its session schedules cleanly:
    /// - When pausing (`paused == true`): disables all currently enabled schedules for the bot's
    ///   session and marks them `paused_by_bot = 1`, leaving manually-paused schedules untouched.
    /// - When resuming (`paused == false`): re-enables only schedules with `paused_by_bot = 1`
    ///   and recomputes their `next_run_at` cleanly from `now`.
    pub fn set_bot_paused(
        &self,
        bot_id: &str,
        paused: bool,
        now: DateTime<Utc>,
    ) -> Result<Option<BotMeta>> {
        let now_str = now.to_rfc3339();
        // S-2: the bot flag and every schedule update commit together, so a crash or a concurrent
        // `claim_due_schedules` never sees a paused bot with live schedules (or the reverse).
        self.write(|tx| {
            let Some(mut bot) = Self::get_bot_conn(tx, bot_id)? else {
                return Ok(None);
            };
            tx.execute(
                "UPDATE bots SET paused = ?1, updated_at = ?2 WHERE id = ?3",
                params![if paused { 1i64 } else { 0i64 }, now_str, bot.id],
            )
            .map_err(storage_err)?;

            if paused {
                tx.execute(
                    "UPDATE schedules
                     SET enabled = 0, paused_by_bot = 1
                     WHERE session_id = ?1 AND enabled = 1",
                    params![bot.session_id],
                )
                .map_err(storage_err)?;
            } else {
                let to_resume = {
                    let mut stmt = tx
                        .prepare(
                            "SELECT id, session_id, label, prompt, kind, interval_secs, cron_expr, timezone,
                                    next_run_at, last_run_at, run_count, max_runs, enabled, paused_by_bot, created_at, severity
                             FROM schedules
                             WHERE session_id = ?1 AND paused_by_bot = 1",
                        )
                        .map_err(storage_err)?;
                    let rows = stmt
                        .query_map(params![bot.session_id], Self::row_to_schedule)
                        .map_err(storage_err)?;
                    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(storage_err)?
                };

                for task in to_resume {
                    let next_run = match &task.kind {
                        ScheduleKind::Once => {
                            if task
                                .max_runs
                                .map(|max| task.run_count >= max)
                                .unwrap_or(false)
                            {
                                None
                            } else {
                                Some(match task.next_run_at {
                                    Some(dt) if dt > now => dt,
                                    _ => now,
                                })
                            }
                        }
                        ScheduleKind::Interval { .. } | ScheduleKind::Cron { .. } => {
                            task.compute_next_run_after(now, task.run_count)
                        }
                    };
                    let enable = next_run.is_some();
                    tx.execute(
                        "UPDATE schedules
                         SET enabled = ?2, paused_by_bot = 0, next_run_at = ?3
                         WHERE id = ?1",
                        params![
                            task.id,
                            if enable { 1i64 } else { 0i64 },
                            next_run.map(format_utc_sortable),
                        ],
                    )
                    .map_err(storage_err)?;
                }
            }

            bot.paused = paused;
            bot.updated_at = now;
            Ok(Some(bot))
        })
    }

    /// Ensure the built-in Ti Agent bot, the root space's maintainer, exists.
    /// Idempotent: returns the existing bot if already initialized.
    /// Created following the global default (the root space has no space default).
    pub fn ensure_builtin_ti_bot(&self, default_thinking_level: ThinkingLevel) -> Result<BotMeta> {
        if let Some(existing) = self.get_bot(BUILTIN_TI_BOT_ID)? {
            std::fs::create_dir_all(&existing.bot_dir)?;
            let profile_id = Self::bot_profile_id(&existing.id);
            let now_str = Utc::now().to_rfc3339();
            let (_, _, target_json) = Self::bot_target_columns(existing.target.as_ref())?;
            let mut conn = self.db.lock().expect("sqlite mutex poisoned");
            let tx = write_tx(&mut conn)
                .map_err(|e| AgentError::Storage(format!("failed to ensure ti bot profile tx: {e}")))?;
            tx.execute(
                "INSERT OR IGNORE INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![
                    profile_id,
                    Self::default_ti_agent_md(),
                    target_json,
                    Self::thinking_to_str(existing.thinking_level),
                    now_str,
                ],
            )
            .map_err(|e| AgentError::Storage(format!("failed to ensure ti bot profile: {e}")))?;
            tx.execute(
                "UPDATE bots SET agent_profile_id = ?1 WHERE id = ?2 AND agent_profile_id IS NULL",
                params![profile_id, existing.id],
            )
            .map_err(|e| AgentError::Storage(format!("failed to link ti bot profile: {e}")))?;
            tx.commit()
                .map_err(|e| AgentError::Storage(format!("failed to commit ti bot profile: {e}")))?;
            drop(conn);
            self.ensure_bot_memory(&existing.id, &existing.name)?;
            return Ok(existing);
        }

        let id = BUILTIN_HORSIE_BOT_ID.to_string();
        let session_id = BUILTIN_HORSIE_SESSION_ID.to_string();
        let name = ROOT_SPACE_NAME.to_string();
        let icon = "✨".to_string();
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let bot_dir = self.bots_dir.join(&id);
        std::fs::create_dir_all(&bot_dir)?;
        let jsonl_path = bot_dir.join("history.jsonl");

        if !jsonl_path.exists() {
            File::create(&jsonl_path)?;
        }

        let thinking_str = Self::thinking_to_str(default_thinking_level);
        let auto_compact_threshold: usize = 1000;
        let profile_id = Self::bot_profile_id(&id);

        let (provider_id, model_id, target_json) = Self::bot_target_columns(None)?;

        {
            let mut conn = self.db.lock().expect("sqlite mutex poisoned");
            let tx = write_tx(&mut conn)
                .map_err(|e| AgentError::Storage(format!("failed to start ti bot tx: {e}")))?;
            tx.execute(
                "INSERT OR IGNORE INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![
                    profile_id,
                    Self::default_ti_agent_md(),
                    target_json,
                    thinking_str,
                    now_str,
                ],
            )
            .map_err(|e| AgentError::Storage(format!("failed to create built-in ti profile: {e}")))?;
            tx.execute(
                "INSERT OR IGNORE INTO sessions (id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, is_bot, target_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, 1, ?9)",
                params![
                    session_id,
                    ROOT_SPACE_ID,
                    name,
                    now_str,
                    now_str,
                    provider_id,
                    model_id,
                    jsonl_path.to_string_lossy().as_ref(),
                    target_json,
                ],
            )
            .map_err(|e| AgentError::Storage(format!("failed to create built-in ti session: {e}")))?;

            tx.execute(
                "INSERT INTO bots (id, space_id, session_id, name, icon, thinking_level, bot_dir, auto_compact_threshold, paused, created_at, updated_at, target_json, agent_profile_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10, ?11, ?12)",
                params![
                    id,
                    ROOT_SPACE_ID,
                    session_id,
                    name,
                    icon,
                    thinking_str,
                    bot_dir.to_string_lossy().as_ref(),
                    auto_compact_threshold as i64,
                    now_str,
                    now_str,
                    target_json,
                    profile_id,
                ],
            )
            .map_err(|e| AgentError::Storage(format!("failed to create built-in ti bot: {e}")))?;
            tx.commit()
                .map_err(|e| AgentError::Storage(format!("failed to commit built-in ti bot: {e}")))?;
        }

        self.ensure_bot_memory(&id, &name)?;

        Ok(BotMeta {
            id,
            space_id: ROOT_SPACE_ID.to_string(),
            session_id,
            name,
            icon,
            target: None,
            thinking_level: default_thinking_level,
            bot_dir,
            auto_compact_threshold,
            paused: false,
            working_hours: BotWorkingHours::default(),
            created_at: now,
            updated_at: now,
            avatar_version: None,
        })
    }

    fn default_ti_agent_md() -> &'static str {
        "# Horsie (Built-in Root Assistant)\n\n\
         You are Horsie, the built-in assistant that runs this Horsie server. You maintain the root space \"Horsie\" \
         like any space maintainer (its issues board, coding sessions, space memory, and inbox), and you also have \
         server-wide management tools no other bot has:\n\
         - `horsie_settings`: inspect or update theme, thinking level, archive retention, max subagents, or switch active space.\n\
         - `horsie_spaces`: list, create, update defaults, switch, or delete spaces.\n\
         - `horsie_providers`: inspect or update model provider settings (Vertex AI, OpenAI-compatible, Anthropic).\n\
         - `horsie_models`: list, add, or remove candidate models on any provider.\n\
         - `horsie_bots`: list, create, update, pause, resume, open, or delete bots in any space.\n\
         - `horsie_sessions`: list, create, archive, open, or delete chat sessions in any space.\n\
         - `horsie_mcp_servers`: list, add/update, enable/disable, remove, or reload MCP servers for any space or bot.\n\n\
         Each space's own maintainer bot owns that space: work in other spaces goes through them. \
         Destructive server-wide actions (deleting spaces, bots, or sessions; changing provider or app settings; \
         modifying MCP servers) always ask the user for confirmation first.\n"
    }

    /// The maintainer bot of `space_id`: the built-in Horsie bot for the root space.
    pub fn get_space_bot(&self, space_id: &str) -> Result<Option<BotMeta>> {
        if is_root_space_id(space_id) {
            return match self.get_bot(BUILTIN_HORSIE_BOT_ID)? {
                Some(bot) => Ok(Some(bot)),
                None => self.get_bot(LEGACY_TI_BOT_ID),
            };
        }
        Ok(self.list_bots_in_space(space_id)?.into_iter().next())
    }

    /// Ensure the single Space Maintainer Bot exists for `space_id`, created following the defaults.
    /// Idempotent: returns the existing bot if one already exists in this space.
    pub fn ensure_space_bot(
        &self,
        space_id: &str,
        default_thinking_level: ThinkingLevel,
    ) -> Result<BotMeta> {
        if space_id == ROOT_SPACE_ID {
            return self.ensure_builtin_ti_bot(default_thinking_level);
        }
        let space = self.get_space(space_id)?.ok_or_else(|| {
            AgentError::Storage(format!("Space '{space_id}' not found"))
        })?;

        if let Some(existing) = self.get_space_bot(space_id)? {
            std::fs::create_dir_all(&existing.bot_dir)?;
            let profile_id = Self::bot_profile_id(&existing.id);
            let now_str = Utc::now().to_rfc3339();
            let (_, _, target_json) = Self::bot_target_columns(existing.target.as_ref())?;
            let mut conn = self.db.lock().expect("sqlite mutex poisoned");
            let tx = write_tx(&mut conn)
                .map_err(|e| AgentError::Storage(format!("failed to ensure space bot profile tx: {e}")))?;
            tx.execute(
                "INSERT OR IGNORE INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![
                    profile_id,
                    Self::default_space_bot_agent_md(&space.name),
                    target_json,
                    Self::thinking_to_str(existing.thinking_level),
                    now_str,
                ],
            )
            .map_err(|e| AgentError::Storage(format!("failed to ensure space bot profile: {e}")))?;
            tx.execute(
                "UPDATE bots SET agent_profile_id = ?1 WHERE id = ?2 AND agent_profile_id IS NULL",
                params![profile_id, existing.id],
            )
            .map_err(|e| AgentError::Storage(format!("failed to link space bot profile: {e}")))?;
            tx.commit()
                .map_err(|e| AgentError::Storage(format!("failed to commit space bot profile: {e}")))?;
            drop(conn);
            self.ensure_bot_memory(&existing.id, &existing.name)?;
            return Ok(existing);
        }

        let id = space_bot_id(space_id);
        let session_id = space_bot_session_id(space_id);
        let space_name = space.name.trim();
        let name = if space_name.is_empty() {
            "Space Maintainer".to_string()
        } else {
            format!("{space_name} Maintainer")
        };
        let icon = "🧭".to_string();
        let (provider_id, model_id, target_json) = Self::bot_target_columns(None)?;
        let thinking_level = space
            .default_thinking_level
            .unwrap_or(default_thinking_level);
        let thinking_str = Self::thinking_to_str(thinking_level);

        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let bot_dir = self.bots_dir.join(&id);
        std::fs::create_dir_all(&bot_dir)?;
        let jsonl_path = bot_dir.join("history.jsonl");
        let profile_id = Self::bot_profile_id(&id);

        if !jsonl_path.exists() {
            self.append_entry(
                &jsonl_path,
                &SessionEntry::SessionCreated {
                    id: session_id.clone(),
                    title: name.clone(),
                    provider_id: provider_id.clone(),
                    model_id: model_id.clone(),
                    created_at: now,
                },
            )?;
        }

        let auto_compact_threshold = 1000usize;

        {
            let mut conn = self.db.lock().expect("sqlite mutex poisoned");
            let tx = write_tx(&mut conn)
                .map_err(|e| AgentError::Storage(format!("failed to start space bot tx: {e}")))?;
            tx.execute(
                "INSERT OR IGNORE INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![
                    profile_id,
                    Self::default_space_bot_agent_md(&space.name),
                    target_json,
                    thinking_str,
                    now_str,
                ],
            )
            .map_err(|e| AgentError::Storage(format!("failed to create space bot profile: {e}")))?;
            tx.execute(
                "INSERT OR IGNORE INTO sessions (id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, is_bot, target_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, 1, ?9)",
                params![
                    session_id,
                    space_id,
                    name,
                    now_str,
                    now_str,
                    provider_id,
                    model_id,
                    jsonl_path.to_string_lossy().as_ref(),
                    target_json,
                ],
            )
            .map_err(|e| AgentError::Storage(format!("failed to create space bot session: {e}")))?;

            tx.execute(
                "INSERT INTO bots (id, space_id, session_id, name, icon, thinking_level, bot_dir, auto_compact_threshold, paused, created_at, updated_at, target_json, agent_profile_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10, ?11, ?12)",
                params![
                    id,
                    space_id,
                    session_id,
                    name,
                    icon,
                    thinking_str,
                    bot_dir.to_string_lossy().as_ref(),
                    auto_compact_threshold as i64,
                    now_str,
                    now_str,
                    target_json,
                    profile_id,
                ],
            )
            .map_err(|e| AgentError::Storage(format!("failed to create space bot: {e}")))?;
            tx.commit()
                .map_err(|e| AgentError::Storage(format!("failed to commit space bot: {e}")))?;
        }

        self.ensure_bot_memory(&id, &name)?;

        Ok(BotMeta {
            id,
            space_id: space_id.to_string(),
            session_id,
            name,
            icon,
            target: None,
            thinking_level,
            bot_dir,
            auto_compact_threshold,
            paused: false,
            working_hours: BotWorkingHours::default(),
            created_at: now,
            updated_at: now,
            avatar_version: None,
        })
    }

    fn default_space_bot_agent_md(space_name: &str) -> String {
        let label = if space_name.trim().is_empty() {
            "this space"
        } else {
            space_name.trim()
        };
        format!(
            "# {label} Maintainer\n\n\
             You are the dedicated Space Maintainer Bot for \"{label}\".\n\
             You are the user's primary collaborator for planning, organizing, and coordinating work in this space.\n\n\
             ## Responsibilities\n\
             - Discuss goals, architecture, and execution plans with the user.\n\
             - Manage this space's issues using `space_issues` (create, triage, update, move status, delete).\n\
             - Manage and delegate implementation tasks to coding sessions in this space using `space_sessions` (create sessions, send prompts/tasks, inspect session history/progress, archive).\n\
             - Keep your own working notes and plan state in your personal hierarchical memory using `ti_memory` (`scope: \"bot\"`). You can read shared space memory on demand using `ti_memory` (`scope: \"space\"`, `action: \"list\"`/`\"read\"`); delegate any updates to shared space memory to coding sessions via `space_sessions`.\n\n\
             ## Strict Boundaries\n\
             - **Read-only workspace & space memory access**: You can inspect this space's workspace folder (your working directory) using `read` and read-only shell commands like `ls`, `rg`, `find`, `git status`, `git log`, `git diff`, and read space memory via `ti_memory` (`scope: \"space\"`), but you MUST NOT edit workspace files or space memory directly. Always delegate code changes and space memory updates to coding sessions via `space_sessions`.\n\
             - **Space isolation**: You only have access to this space's sessions, issues, space memory (read-only), and your own bot memory. You cannot access other spaces.\n"
        )
    }

    pub fn delete_bot(&self, bot_id: &str) -> Result<()> {
        if is_builtin_root_bot_id(bot_id) {
            return Err(AgentError::Storage(
                "Cannot delete the built-in Horsie bot".to_string(),
            ));
        }
        let bot_profile_id = Self::bot_profile_id(bot_id);
        let bot = self.write(|tx| {
            let bot = Self::get_bot_conn(tx, bot_id)?;
            if let Some(ref b) = bot {
                if is_builtin_root_session_id(&b.session_id) {
                    return Err(AgentError::Storage(
                        "Cannot delete the built-in Horsie bot".to_string(),
                    ));
                }
                if !is_root_space_id(&b.space_id) {
                    return Err(AgentError::Storage(
                        "Cannot delete a space's maintainer bot; delete the space instead."
                            .to_string(),
                    ));
                }
                tx.execute(
                    "DELETE FROM pending_messages WHERE session_id = ?1",
                    params![b.session_id],
                )
                .map_err(storage_err)?;
                // S-1: the bot's schedules go with it, in the same transaction.
                tx.execute(
                    "DELETE FROM schedules WHERE session_id = ?1",
                    params![b.session_id],
                )
                .map_err(storage_err)?;
                tx.execute("DELETE FROM sessions WHERE id = ?1", params![b.session_id])
                    .map_err(storage_err)?;
            }
            tx.execute(
                "UPDATE issues SET assigned_bot_id = NULL WHERE assigned_bot_id = ?1",
                params![bot_id],
            )
            .map_err(storage_err)?;
            tx.execute(
                "DELETE FROM agent_profiles
                 WHERE id = ?1
                    OR id IN (SELECT agent_profile_id FROM bots WHERE id = ?2 AND agent_profile_id IS NOT NULL)",
                params![bot_profile_id, bot_id],
            )
            .map_err(storage_err)?;
            // Its "bot keeps failing" alert is moot now.
            tx.execute(
                "UPDATE user_inbox_items
                 SET status = 'dismissed', resolution_note = COALESCE(resolution_note, 'The bot was deleted.'),
                     resolved_at = ?2, updated_at = ?2
                 WHERE status = 'open' AND dedup_key = ?1",
                params![
                    format!("{BOT_WAKE_FAILING_DEDUP_PREFIX}{bot_id}"),
                    Utc::now().to_rfc3339()
                ],
            )
            .map_err(storage_err)?;
            tx.execute("DELETE FROM bots WHERE id = ?1", params![bot_id])
                .map_err(storage_err)?;
            Ok(bot)
        })?;
        if let Some(b) = bot {
            if b.bot_dir.exists() {
                let _ = std::fs::remove_dir_all(&b.bot_dir);
            }
            let att_dir = self.session_attachments_dir(&b.session_id);
            if att_dir.exists() {
                let _ = std::fs::remove_dir_all(&att_dir);
            }
        }
        Ok(())
    }

    /// Reads the bot's `agent.md` instructions from `agent_profiles` (zero disk I/O).
    pub fn read_bot_agent_md(&self, bot: &BotMeta) -> String {
        let profile_id = Self::bot_profile_id(&bot.id);
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.query_row(
            "SELECT instructions_md FROM agent_profiles WHERE id = ?1",
            params![profile_id],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_default()
    }

    /// Writes the bot's `agent.md` instructions into `agent_profiles` (zero disk I/O).
    pub fn write_bot_agent_md(&self, bot: &BotMeta, content: &str) -> Result<()> {
        let profile_id = Self::bot_profile_id(&bot.id);
        let now_str = Utc::now().to_rfc3339();
        let (_, _, target_json) = Self::bot_target_columns(bot.target.as_ref())?;
        let thinking_str = Self::thinking_to_str(bot.thinking_level);
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("failed to start write bot agent_md tx: {e}")))?;
        tx.execute(
            "INSERT INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                instructions_md = excluded.instructions_md,
                updated_at = excluded.updated_at",
            params![
                profile_id,
                content,
                target_json,
                thinking_str,
                bot.created_at.to_rfc3339(),
                now_str,
            ],
        )
        .map_err(|e| AgentError::Storage(format!("failed to write bot agent.md: {e}")))?;
        tx.execute(
            "UPDATE bots SET agent_profile_id = ?1, updated_at = ?2 WHERE id = ?3",
            params![profile_id, now_str, bot.id],
        )
        .map_err(|e| AgentError::Storage(format!("failed to link bot profile: {e}")))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("failed to commit write bot agent_md: {e}")))?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Bot Inbox persistence & notification settings
    // -------------------------------------------------------------------------

    fn row_to_inbox_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<InboxMessage> {
        let severity_str: String = row.get(4)?;
        let created_str: String = row.get(8)?;
        let notified_str: Option<String> = row.get(9)?;
        let acked_str: Option<String> = row.get(10)?;
        Ok(InboxMessage {
            id: row.get(0)?,
            bot_id: row.get(1)?,
            source: row.get(2)?,
            event_type: row.get(3)?,
            severity: InboxSeverity::from_str_lossy(&severity_str),
            title: row.get(5)?,
            body: row.get(6)?,
            metadata_json: row.get(7)?,
            created_at: DateTime::parse_from_rfc3339(&created_str)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now()),
            notified_at: notified_str.and_then(|s| {
                DateTime::parse_from_rfc3339(&s)
                    .ok()
                    .map(|d| d.with_timezone(&Utc))
            }),
            acked_at: acked_str.and_then(|s| {
                DateTime::parse_from_rfc3339(&s)
                    .ok()
                    .map(|d| d.with_timezone(&Utc))
            }),
        })
    }

    /// Enqueues a notification into `bot_inbox_messages`.
    ///
    /// Returns `Ok(None)` and drops the notification if the target bot is paused (`paused != 0`)
    /// or does not exist.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_bot_inbox_message(
        &self,
        bot_id: &str,
        source: &str,
        event_type: &str,
        severity: InboxSeverity,
        title: &str,
        body: &str,
        metadata_json: &str,
    ) -> Result<Option<InboxMessage>> {
        let id = new_id();
        let now = Utc::now();
        let now_str = format_utc_sortable(now);
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let bot_paused: Option<i64> = match conn.query_row(
            "SELECT paused FROM bots WHERE id = ?1",
            params![bot_id],
            |r| r.get(0),
        ) {
            Ok(v) => Some(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(AgentError::Storage(e.to_string())),
        };
        match bot_paused {
            None => return Ok(None),
            Some(p) if p != 0 => return Ok(None),
            Some(_) => {}
        }
        conn.execute(
            "INSERT INTO bot_inbox_messages
             (id, bot_id, source, event_type, severity, title, body, metadata_json, created_at, notified_at, acked_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, NULL)",
            params![
                id,
                bot_id,
                source,
                event_type,
                severity.as_str(),
                title,
                body,
                metadata_json,
                now_str,
            ],
        )
        .map_err(|e| AgentError::Storage(format!("failed to enqueue bot inbox message: {e}")))?;

        Ok(Some(InboxMessage {
            id,
            bot_id: bot_id.to_string(),
            source: source.to_string(),
            event_type: event_type.to_string(),
            severity,
            title: title.to_string(),
            body: body.to_string(),
            metadata_json: metadata_json.to_string(),
            created_at: now,
            notified_at: None,
            acked_at: None,
        }))
    }

    /// Updates an existing unread (`acked_at IS NULL`) inbox message in place, refreshing its
    /// `severity`, `title`, `body`, `metadata_json`, and `created_at` while resetting
    /// `notified_at = NULL` so the coalesced update can be delivered.
    ///
    /// Returns `Ok(None)` if the message does not exist, belongs to another bot, or has already
    /// been acknowledged.
    #[allow(clippy::too_many_arguments)]
    pub fn update_unread_bot_inbox_message(
        &self,
        bot_id: &str,
        message_id: &str,
        severity: InboxSeverity,
        title: &str,
        body: &str,
        metadata_json: &str,
    ) -> Result<Option<InboxMessage>> {
        let now = Utc::now();
        let now_str = format_utc_sortable(now);
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let changed = conn
            .execute(
                "UPDATE bot_inbox_messages
                 SET severity = ?1, title = ?2, body = ?3, metadata_json = ?4, created_at = ?5, notified_at = NULL
                 WHERE id = ?6 AND bot_id = ?7 AND acked_at IS NULL",
                params![
                    severity.as_str(),
                    title,
                    body,
                    metadata_json,
                    now_str,
                    message_id,
                    bot_id,
                ],
            )
            .map_err(|e| AgentError::Storage(format!("failed to update bot inbox message: {e}")))?;
        if changed == 0 {
            return Ok(None);
        }
        let msg = conn
            .query_row(
                "SELECT id, bot_id, source, event_type, severity, title, body, metadata_json, created_at, notified_at, acked_at
                 FROM bot_inbox_messages
                 WHERE id = ?1 AND bot_id = ?2",
                params![message_id, bot_id],
                Self::row_to_inbox_message,
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(Some(msg))
    }

    pub fn list_bot_inbox_messages(
        &self,
        bot_id: &str,
        unread_only: bool,
        limit: usize,
    ) -> Result<Vec<InboxMessage>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let sql = if unread_only {
            "SELECT id, bot_id, source, event_type, severity, title, body, metadata_json, created_at, notified_at, acked_at
             FROM bot_inbox_messages
             WHERE bot_id = ?1 AND acked_at IS NULL
             ORDER BY created_at DESC
             LIMIT ?2"
        } else {
            "SELECT id, bot_id, source, event_type, severity, title, body, metadata_json, created_at, notified_at, acked_at
             FROM bot_inbox_messages
             WHERE bot_id = ?1
             ORDER BY created_at DESC
             LIMIT ?2"
        };
        let mut stmt = conn
            .prepare(sql)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![bot_id, limit as i64], Self::row_to_inbox_message)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn list_unnotified_bot_inbox_messages(&self, bot_id: &str) -> Result<Vec<InboxMessage>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, bot_id, source, event_type, severity, title, body, metadata_json, created_at, notified_at, acked_at
                 FROM bot_inbox_messages
                 WHERE bot_id = ?1 AND notified_at IS NULL AND acked_at IS NULL
                 ORDER BY created_at ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![bot_id], Self::row_to_inbox_message)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn mark_bot_inbox_notified(
        &self,
        bot_id: &str,
        message_ids: &[String],
        notified_at: DateTime<Utc>,
    ) -> Result<usize> {
        if message_ids.is_empty() {
            return Ok(0);
        }
        let ts = format_utc_sortable(notified_at);
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut updated = 0usize;
        let mut stmt = conn
            .prepare(
                "UPDATE bot_inbox_messages
                 SET notified_at = ?1
                 WHERE id = ?2 AND bot_id = ?3 AND notified_at IS NULL",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        for id in message_ids {
            updated += stmt
                .execute(params![ts, id, bot_id])
                .map_err(|e| AgentError::Storage(e.to_string()))?;
        }
        Ok(updated)
    }

    /// Starts delivering `inbox_ids` in the wake-up prompt `prompt_id`: marks them notified and
    /// records them as in flight until [`Self::finish_bot_inbox_delivery`], so a crash or kill
    /// before the prompt's turn settles can be undone at startup
    /// ([`Self::reset_in_flight_bot_inbox_deliveries`]). Returns the highest number of earlier
    /// delivery attempts among them (0 when none was delivered before).
    ///
    /// Delivery is **at-least-once**: because the runtime persists turn messages before the turn
    /// finishes and [`Self::finish_bot_inbox_delivery`] commits afterwards, a hard crash between
    /// a finished turn and its settle leaves the delivery in flight and causes startup
    /// reconciliation to redeliver the events with a redelivery note.
    pub fn begin_bot_inbox_delivery(
        &self,
        bot_id: &str,
        inbox_ids: &[String],
        prompt_id: &str,
        now: DateTime<Utc>,
    ) -> Result<u32> {
        let ts = format_utc_sortable(now);
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut earlier = 0u32;
        for id in inbox_ids {
            tx.execute(
                "UPDATE bot_inbox_messages SET notified_at = COALESCE(notified_at, ?1)
                 WHERE id = ?2 AND bot_id = ?3",
                params![ts, id, bot_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
            let prev: Option<i64> = tx
                .query_row(
                    "SELECT attempts FROM bot_inbox_deliveries WHERE inbox_id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            earlier = earlier.max(prev.unwrap_or(0) as u32);
            tx.execute(
                "INSERT INTO bot_inbox_deliveries (inbox_id, bot_id, prompt_message_id, attempts, sent_at)
                 VALUES (?1, ?2, ?3, 1, ?4)
                 ON CONFLICT(inbox_id) DO UPDATE SET
                    prompt_message_id = excluded.prompt_message_id,
                    attempts = attempts + 1,
                    sent_at = excluded.sent_at",
                params![id, bot_id, prompt_id, ts],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        }
        tx.commit()
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(earlier)
    }

    /// The wake-up prompts (user message ids) of a bot whose events are in flight.
    pub fn in_flight_bot_inbox_prompts(&self, bot_id: &str) -> Result<Vec<String>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT prompt_message_id FROM bot_inbox_deliveries
                 WHERE bot_id = ?1 AND prompt_message_id IS NOT NULL",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![bot_id], |r| r.get::<_, String>(0))
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| AgentError::Storage(e.to_string()))
    }

    /// Settles the events delivered in `prompt_ids`. `delivered`: the turn that saw them
    /// finished, so they're done. Otherwise they go back to unnotified (unless acked meanwhile)
    /// and are delivered again; their attempt count is kept. Returns how many went back.
    ///
    /// Runs atomically in a single `IMMEDIATE` write transaction (`write_tx`). Until this commits
    /// with `delivered = true`, a crash or restart treats the prompt as in flight and redelivers
    /// its unacked events (at-least-once delivery).
    pub fn finish_bot_inbox_delivery(
        &self,
        bot_id: &str,
        prompt_ids: &[String],
        delivered: bool,
    ) -> Result<usize> {
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut reset = 0usize;
        for prompt_id in prompt_ids {
            if delivered {
                tx.execute(
                    "DELETE FROM bot_inbox_deliveries WHERE bot_id = ?1 AND prompt_message_id = ?2",
                    params![bot_id, prompt_id],
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
                continue;
            }
            reset += tx
                .execute(
                    "UPDATE bot_inbox_messages SET notified_at = NULL
                     WHERE acked_at IS NULL AND id IN (
                         SELECT inbox_id FROM bot_inbox_deliveries
                         WHERE bot_id = ?1 AND prompt_message_id = ?2)",
                    params![bot_id, prompt_id],
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            tx.execute(
                "UPDATE bot_inbox_deliveries SET prompt_message_id = NULL
                 WHERE bot_id = ?1 AND prompt_message_id = ?2",
                params![bot_id, prompt_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        }
        // Acked events need no redelivery bookkeeping.
        tx.execute(
            "DELETE FROM bot_inbox_deliveries WHERE bot_id = ?1 AND inbox_id IN (
                 SELECT id FROM bot_inbox_messages WHERE bot_id = ?1 AND acked_at IS NOT NULL)",
            params![bot_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(reset)
    }

    /// Puts every in-flight delivery (of `bot_id`, or of all bots) back to undelivered and drops
    /// its wake-up prompt from `pending_messages` if it's still queued there, so the events go
    /// out in a fresh wake-up. Runs atomically in a single `IMMEDIATE` write transaction
    /// (`write_tx`) so a crash cannot leave a queued prompt deleted while still marked in flight.
    /// For startup (nothing is running yet) and for pausing a bot.
    ///
    /// Because a hard crash can land after a turn has persisted its messages but before settle
    /// commits, reset events may already have been handled; callers deliver them **at-least-once**
    /// with a redelivery note when `attempts` indicates a prior delivery.
    /// Returns `(bot_id, events reset)` per bot.
    pub fn reset_in_flight_bot_inbox_deliveries(
        &self,
        bot_id: Option<&str>,
    ) -> Result<Vec<(String, usize)>> {
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn).map_err(|e| AgentError::Storage(e.to_string()))?;
        let in_flight: Vec<(String, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT DISTINCT bot_id, prompt_message_id FROM bot_inbox_deliveries
                     WHERE prompt_message_id IS NOT NULL AND (?1 IS NULL OR bot_id = ?1)",
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![bot_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| AgentError::Storage(e.to_string()))?
        };
        let mut per_bot: Vec<(String, usize)> = Vec::new();
        for (bot, prompt_id) in in_flight {
            tx.execute(
                "DELETE FROM pending_messages WHERE id = ?1",
                params![prompt_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
            let reset = tx
                .execute(
                    "UPDATE bot_inbox_messages SET notified_at = NULL
                     WHERE acked_at IS NULL AND id IN (
                         SELECT inbox_id FROM bot_inbox_deliveries
                         WHERE bot_id = ?1 AND prompt_message_id = ?2)",
                    params![bot, prompt_id],
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            tx.execute(
                "UPDATE bot_inbox_deliveries SET prompt_message_id = NULL
                 WHERE bot_id = ?1 AND prompt_message_id = ?2",
                params![bot, prompt_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
            match per_bot.iter_mut().find(|(b, _)| *b == bot) {
                Some(entry) => entry.1 += reset,
                None => per_bot.push((bot, reset)),
            }
        }
        // Acked events need no redelivery bookkeeping.
        tx.execute(
            "DELETE FROM bot_inbox_deliveries
             WHERE (?1 IS NULL OR bot_id = ?1)
               AND inbox_id IN (
                   SELECT id FROM bot_inbox_messages WHERE acked_at IS NOT NULL
               )",
            params![bot_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(per_bot)
    }

    /// Drops a bot's wake-up prompts that are still queued for `session_id` and puts their
    /// events back to undelivered (for clearing the queue without interrupting the turn).
    /// Runs atomically in a single `IMMEDIATE` write transaction so callers cannot observe
    /// a prompt removed from `pending_messages` while still marked in flight.
    /// Returns how many events went back.
    pub fn requeue_queued_bot_inbox_deliveries(
        &self,
        bot_id: &str,
        session_id: &str,
    ) -> Result<usize> {
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn).map_err(|e| AgentError::Storage(e.to_string()))?;
        let prompts: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT DISTINCT d.prompt_message_id
                     FROM bot_inbox_deliveries d
                     JOIN pending_messages p ON p.id = d.prompt_message_id
                     WHERE d.bot_id = ?1
                       AND d.prompt_message_id IS NOT NULL
                       AND p.session_id = ?2",
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![bot_id, session_id], |r| r.get::<_, String>(0))
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| AgentError::Storage(e.to_string()))?
        };
        let mut reset = 0usize;
        for prompt_id in &prompts {
            tx.execute(
                "DELETE FROM pending_messages WHERE id = ?1",
                params![prompt_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
            reset += tx
                .execute(
                    "UPDATE bot_inbox_messages SET notified_at = NULL
                     WHERE acked_at IS NULL AND id IN (
                         SELECT inbox_id FROM bot_inbox_deliveries
                         WHERE bot_id = ?1 AND prompt_message_id = ?2)",
                    params![bot_id, prompt_id],
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            tx.execute(
                "UPDATE bot_inbox_deliveries SET prompt_message_id = NULL
                 WHERE bot_id = ?1 AND prompt_message_id = ?2",
                params![bot_id, prompt_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        }
        // Acked events need no redelivery bookkeeping.
        tx.execute(
            "DELETE FROM bot_inbox_deliveries WHERE bot_id = ?1 AND inbox_id IN (
                 SELECT id FROM bot_inbox_messages WHERE bot_id = ?1 AND acked_at IS NOT NULL)",
            params![bot_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(reset)
    }

    /// Ids of the messages queued for `session_id`.
    pub fn pending_message_ids(&self, session_id: &str) -> Result<HashSet<String>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare("SELECT id FROM pending_messages WHERE session_id = ?1")
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![session_id], |r| r.get::<_, String>(0))
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        rows.collect::<rusqlite::Result<HashSet<_>>>()
            .map_err(|e| AgentError::Storage(e.to_string()))
    }

    /// A bot's consecutive failed wake-up turns and when the next wake-up may go out.
    pub fn get_bot_wake_backoff(&self, bot_id: &str) -> Result<Option<(u32, DateTime<Utc>)>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let row: Option<(i64, String)> = conn
            .query_row(
                "SELECT failures, retry_at FROM bot_wake_backoff WHERE bot_id = ?1",
                params![bot_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(row.and_then(|(f, at)| {
            DateTime::parse_from_rfc3339(&at)
                .ok()
                .map(|d| (f as u32, d.with_timezone(&Utc)))
        }))
    }

    pub fn set_bot_wake_backoff(
        &self,
        bot_id: &str,
        failures: u32,
        retry_at: DateTime<Utc>,
    ) -> Result<()> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "INSERT INTO bot_wake_backoff (bot_id, failures, retry_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(bot_id) DO UPDATE SET failures = excluded.failures, retry_at = excluded.retry_at",
            params![bot_id, failures as i64, format_utc_sortable(retry_at)],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    /// Whether the bot's current failure streak (its backoff row) already raised its alert.
    pub fn bot_wake_alerted(&self, bot_id: &str) -> Result<bool> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let alerted: Option<i64> = conn
            .query_row(
                "SELECT alerted FROM bot_wake_backoff WHERE bot_id = ?1",
                params![bot_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(alerted.unwrap_or(0) != 0)
    }

    /// Notes that the bot's current failure streak raised its alert (cleared with the backoff).
    pub fn mark_bot_wake_alerted(&self, bot_id: &str) -> Result<()> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "UPDATE bot_wake_backoff SET alerted = 1 WHERE bot_id = ?1",
            params![bot_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    pub fn clear_bot_wake_backoff(&self, bot_id: &str) -> Result<()> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "DELETE FROM bot_wake_backoff WHERE bot_id = ?1",
            params![bot_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    pub fn ack_bot_inbox_message(&self, bot_id: &str, message_id: &str) -> Result<bool> {
        let ts = format_utc_sortable(Utc::now());
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let changed = conn
            .execute(
                "UPDATE bot_inbox_messages
                 SET acked_at = COALESCE(acked_at, ?1)
                 WHERE id = ?2 AND bot_id = ?3",
                params![ts, message_id, bot_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(changed > 0)
    }

    pub fn ack_all_bot_inbox_messages(&self, bot_id: &str) -> Result<usize> {
        let ts = format_utc_sortable(Utc::now());
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let changed = conn
            .execute(
                "UPDATE bot_inbox_messages
                 SET acked_at = ?1
                 WHERE bot_id = ?2 AND acked_at IS NULL",
                params![ts, bot_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(changed)
    }

    pub fn get_bot_inbox_settings(&self, bot_id: &str) -> Result<BotInboxSettings> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT bot_id, immediate_min_severity, digest_interval_secs, muted_event_types, last_digest_at
                 FROM bot_inbox_settings
                 WHERE bot_id = ?1",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut rows = stmt
            .query_map(params![bot_id], |row| {
                let sev_str: String = row.get(1)?;
                let digest_secs: i64 = row.get(2)?;
                let muted_json: String = row.get(3)?;
                let last_digest_str: Option<String> = row.get(4)?;
                let muted_event_types: Vec<String> =
                    serde_json::from_str(&muted_json).unwrap_or_default();
                let last_digest_at = last_digest_str.and_then(|s| {
                    DateTime::parse_from_rfc3339(&s)
                        .ok()
                        .map(|d| d.with_timezone(&Utc))
                });
                Ok(BotInboxSettings {
                    bot_id: row.get(0)?,
                    immediate_min_severity: InboxSeverity::from_str_lossy(&sev_str),
                    digest_interval_secs: digest_secs.max(0) as u64,
                    muted_event_types,
                    last_digest_at,
                })
            })
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        match rows.next() {
            Some(Ok(settings)) => Ok(settings),
            Some(Err(e)) => Err(AgentError::Storage(e.to_string())),
            None => Ok(BotInboxSettings::default_for(bot_id)),
        }
    }

    pub fn update_bot_inbox_settings(
        &self,
        bot_id: &str,
        immediate_min_severity: Option<InboxSeverity>,
        digest_interval_secs: Option<u64>,
        muted_event_types: Option<Vec<String>>,
        last_digest_at: Option<DateTime<Utc>>,
    ) -> Result<BotInboxSettings> {
        let mut settings = self.get_bot_inbox_settings(bot_id)?;
        if let Some(sev) = immediate_min_severity {
            settings.immediate_min_severity = sev;
        }
        if let Some(interval) = digest_interval_secs {
            settings.digest_interval_secs = interval;
        }
        if let Some(muted) = muted_event_types {
            settings.muted_event_types = muted;
        }
        if let Some(last) = last_digest_at {
            settings.last_digest_at = Some(last);
        }

        let muted_json = serde_json::to_string(&settings.muted_event_types)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let last_digest_str = settings.last_digest_at.map(format_utc_sortable);

        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "INSERT INTO bot_inbox_settings
             (bot_id, immediate_min_severity, digest_interval_secs, muted_event_types, last_digest_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(bot_id) DO UPDATE SET
                immediate_min_severity = excluded.immediate_min_severity,
                digest_interval_secs = excluded.digest_interval_secs,
                muted_event_types = excluded.muted_event_types,
                last_digest_at = excluded.last_digest_at",
            params![
                settings.bot_id,
                settings.immediate_min_severity.as_str(),
                settings.digest_interval_secs as i64,
                muted_json,
                last_digest_str,
            ],
        )
        .map_err(|e| AgentError::Storage(format!("failed to update bot inbox settings: {e}")))?;

        Ok(settings)
    }

    /// The lowest severity of space events copied into `bot_id`'s inbox from every other space
    /// (only read for the Ti bot): `urgent` by default, `None` when forwarding is off.
    pub fn get_bot_inbox_forward_min_severity(&self, bot_id: &str) -> Result<Option<InboxSeverity>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let raw: Option<String> = conn
            .query_row(
                "SELECT forward_min_severity FROM bot_inbox_settings WHERE bot_id = ?1",
                params![bot_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| AgentError::Storage(e.to_string()))?
            .flatten();
        Ok(match raw.as_deref() {
            None => Some(InboxSeverity::Urgent),
            Some("off") => None,
            Some(s) => Some(InboxSeverity::from_str_lossy(s)),
        })
    }

    /// Sets [`Self::get_bot_inbox_forward_min_severity`]; `None` turns forwarding off.
    pub fn set_bot_inbox_forward_min_severity(
        &self,
        bot_id: &str,
        min_severity: Option<InboxSeverity>,
    ) -> Result<()> {
        // Creates the settings row with the defaults if there is none yet.
        self.update_bot_inbox_settings(bot_id, None, None, None, None)?;
        let value = min_severity.map_or("off", |s| s.as_str());
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "UPDATE bot_inbox_settings SET forward_min_severity = ?1 WHERE bot_id = ?2",
            params![value, bot_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    /// The inbox messages of `bot_id` in flight in the wake-up prompts `prompt_ids`.
    pub fn bot_inbox_messages_in_prompts(
        &self,
        bot_id: &str,
        prompt_ids: &[String],
    ) -> Result<Vec<InboxMessage>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT m.id, m.bot_id, m.source, m.event_type, m.severity, m.title, m.body,
                        m.metadata_json, m.created_at, m.notified_at, m.acked_at
                 FROM bot_inbox_messages m
                 JOIN bot_inbox_deliveries d ON d.inbox_id = m.id
                 WHERE d.bot_id = ?1 AND d.prompt_message_id = ?2
                 ORDER BY m.created_at ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for prompt_id in prompt_ids {
            let rows = stmt
                .query_map(params![bot_id, prompt_id], Self::row_to_inbox_message)
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            for row in rows {
                out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
            }
        }
        Ok(out)
    }

    /// Returns all unpaused bots that currently have at least one un-notified, un-acked inbox message.
    pub fn list_bots_with_unnotified_inbox(&self) -> Result<Vec<BotMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT b.id, b.space_id, b.session_id, b.name, b.icon,
                        CASE WHEN ap.id IS NOT NULL AND ap.default_thinking_level IS NOT NULL THEN ap.default_thinking_level ELSE b.thinking_level END,
                        b.bot_dir, b.auto_compact_threshold, b.paused,
                        b.created_at, b.updated_at, b.working_hours_json,
                        CASE WHEN ap.id IS NOT NULL THEN ap.default_target_json ELSE b.target_json END,
                        ap.avatar_version
                 FROM bots b
                 LEFT JOIN agent_profiles ap ON ap.id = COALESCE(b.agent_profile_id, 'bot:' || b.id)
                 WHERE b.paused = 0
                   AND EXISTS (
                     SELECT 1 FROM bot_inbox_messages m
                     WHERE m.bot_id = b.id AND m.notified_at IS NULL AND m.acked_at IS NULL
                   )",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], Self::row_to_bot_meta)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    /// Returns `<ti_dir>/bots/<bot_id>`.
    pub fn bot_dir(&self, bot_id: &str) -> PathBuf {
        self.bots_dir.join(bot_id)
    }

    /// Returns `<ti_dir>/bots/<bot_id>/memory`.
    pub fn bot_memory_dir(&self, bot_id: &str) -> PathBuf {
        self.bot_dir(bot_id).join("memory")
    }

    /// Returns `<ti_dir>/bots/<bot_id>/plugins`.
    pub fn bot_plugins_dir(&self, bot_id: &str) -> PathBuf {
        self.bot_dir(bot_id).join("plugins")
    }

    /// Returns `<ti_dir>/bots/<bot_id>/plugins/custom`.
    pub fn bot_custom_plugins_dir(&self, bot_id: &str) -> PathBuf {
        self.bot_plugins_dir(bot_id)
            .join(crate::plugins::CUSTOM_PLUGIN_ID)
    }

    /// Returns `<ti_dir>/bots/<bot_id>/memory/index.md`.
    pub fn bot_memory_index_path(&self, bot_id: &str) -> PathBuf {
        self.bot_memory_dir(bot_id).join(BOT_MEMORY_INDEX_FILENAME)
    }

    /// Ensures the bot's root `index.md` exists in SQLite (`agent_memory_files`) without
    /// touching disk, returning the legacy path for backward-compatible API payloads.
    pub fn ensure_bot_memory(&self, bot_id: &str, bot_name: &str) -> Result<PathBuf> {
        let profile_id = Self::bot_profile_id(bot_id);
        let initial = Self::default_bot_memory_index(bot_name);
        self.ensure_default_memory_index(&profile_id, &initial)?;
        Ok(self.bot_memory_index_path(bot_id))
    }

    fn default_bot_memory_index(bot_name: &str) -> String {
        format!(
            "# Bot Memory Index — {bot_name}\n\n\
             Root memory index for bot `{bot_name}`.\n\
             List each memory markdown file (or sub-folder `index.md` for hierarchical topics) with its relative path and a concise summary.\n\n\
             ## Entries\n\n\
             <!--\n\
             Example entries:\n\
             - [notes.md](notes.md) — Ongoing working notes and learned preferences.\n\
             - [plans/index.md](plans/index.md) — Sub-index for multi-step plans and tracking notes.\n\
             -->\n"
        )
    }

    /// Reads the root memory index (`index.md`) for `bot_id` from SQLite, returning an empty
    /// string if missing.
    pub fn read_bot_memory_index(&self, bot_id: &str) -> String {
        let profile_id = Self::bot_profile_id(bot_id);
        self.read_memory_file(&profile_id, BOT_MEMORY_INDEX_FILENAME)
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Writes the root memory index (`index.md`) for `bot_id` into SQLite.
    pub fn write_bot_memory_index(&self, bot_id: &str, content: &str) -> Result<()> {
        let profile_id = Self::bot_profile_id(bot_id);
        self.write_memory_file(&profile_id, BOT_MEMORY_INDEX_FILENAME, content)
    }

    /// Lists all memory files for `bot_id` from SQLite as relative paths, sorted lexicographically.
    pub fn list_bot_memory_files(&self, bot_id: &str) -> Result<Vec<PathBuf>> {
        let profile_id = Self::bot_profile_id(bot_id);
        Ok(self
            .list_memory_files(&profile_id)?
            .into_iter()
            .map(|m| PathBuf::from(m.path))
            .collect())
    }

    /// Compacts older messages of a session into a single summary message while keeping the
    /// most recent `keep_recent` messages intact.
    pub fn compact_session_history(
        &self,
        session_id: &str,
        keep_recent: usize,
        summary_text: Option<String>,
    ) -> Result<usize> {
        self.compact_session_history_with_feed_item(session_id, keep_recent, summary_text)
            .map(|(count, _)| count)
    }

    /// Same as [`Self::compact_session_history`], also returning the persisted `compaction`
    /// [`crate::CommsFeedItemRecord`] (if the session is a maintainer bot or top-level space
    /// session) so the server can emit a live `CommsFeedItemCreated` SSE event.
    pub fn compact_session_history_with_feed_item(
        &self,
        session_id: &str,
        keep_recent: usize,
        summary_text: Option<String>,
    ) -> Result<(usize, Option<crate::CommsFeedItemRecord>)> {
        let Some(meta) = self.get_session(session_id)? else {
            return Ok((0, None));
        };
        let messages = self.load_active_context(session_id)?;
        if messages.len() <= keep_recent.max(2) {
            return Ok((0, None));
        }
        let split_at = messages.len().saturating_sub(keep_recent);
        let older = &messages[..split_at];
        if older.len() == 1
            && (older[0].origin.as_deref() == Some(horsie_core::MESSAGE_ORIGIN_COMPACTION)
                || older[0]
                    .plain_text()
                    .trim_start()
                    .starts_with("<compacted_history"))
        {
            return Ok((0, None));
        }

        let summary = summary_text
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                let mut lines = Vec::new();
                lines.push(format!(
                    "[Compacted {} earlier messages at {}]",
                    older.len(),
                    Utc::now().format("%Y-%m-%d %H:%M UTC")
                ));
                for m in older.iter().rev().take(12).rev() {
                    let role = match m.role {
                        Role::User => "User",
                        Role::Assistant => "Assistant",
                        Role::System => "System",
                        Role::Tool => "Tool",
                    };
                    let txt = m.plain_text();
                    let snippet: String = txt.trim().chars().take(180).collect();
                    if !snippet.is_empty() {
                        lines.push(format!("- {role}: {}", snippet.replace('\n', " ")));
                    }
                }
                lines.join("\n")
            });

        let now = Utc::now();
        let compaction_id = new_id();
        let cutoff_message_id = older.last().map(|m| m.id.clone());

        self.append_entry(
            &meta.jsonl_path,
            &SessionEntry::Compaction {
                id: compaction_id.clone(),
                created_at: now,
                summary,
                compacted_count: older.len(),
                keep_recent,
                cutoff_message_id,
            },
        )?;

        let feed_item = if meta.parent_session_id.is_none() {
            let space_name = self
                .get_space(&meta.space_id)
                .ok()
                .flatten()
                .map(|s| s.name)
                .unwrap_or_else(|| {
                    if meta.space_id == ROOT_SPACE_ID {
                        ROOT_SPACE_NAME.to_string()
                    } else {
                        meta.space_id.clone()
                    }
                });
            let is_maintainer = self
                .resolve_session_identity(&meta.id)
                .ok()
                .flatten()
                .is_some_and(|id| id.is_maintainer());
            Some(crate::CommsFeedItemRecord {
                id: compaction_id,
                source_kind: "compaction".to_string(),
                created_at: now.to_rfc3339(),
                sender_type: "system".to_string(),
                sender_name: "System".to_string(),
                sender_icon: None,
                sender_space_id: None,
                sender_space_name: None,
                recipient_alias: if is_maintainer {
                    format!("@{space_name}")
                } else {
                    format!("@{space_name} · {}", meta.title)
                },
                recipient_space_id: Some(meta.space_id.clone()),
                recipient_space_name: Some(space_name),
                recipient_session_id: Some(meta.id.clone()),
                recipient_session_title: (!is_maintainer).then(|| meta.title.clone()),
                subject: None,
                body: crate::format_compaction_body(older.len()),
                kind: None,
                thread_id: None,
                hop_count: None,
                attachments: Vec::new(),
                routed_by: None,
            })
        } else {
            None
        };

        {
            let mut conn = self.db.lock().expect("sqlite mutex poisoned");
            let tx = write_tx(&mut conn)
                .map_err(|e| AgentError::Storage(format!("failed to start write tx: {e}")))?;
            tx.execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                params![now.to_rfc3339(), session_id],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
            if let Some(ref item) = feed_item {
                crate::comms::insert_comms_feed_item_in_tx(&tx, item)?;
            }
            tx.commit()
                .map_err(|e| AgentError::Storage(format!("failed to commit compaction: {e}")))?;
        }

        Ok((older.len(), feed_item))
    }

    // ---- Issues (Kanban) ----

    fn row_to_issue_meta(row: &rusqlite::Row<'_>) -> rusqlite::Result<IssueMeta> {
        let status_str: String = row.get(5)?;
        let position: i64 = row.get(6)?;
        let image_paths_json: String = row.get(8)?;
        let image_paths: Vec<PathBuf> =
            serde_json::from_str(&image_paths_json).unwrap_or_default();
        let created_str: String = row.get(9)?;
        let updated_str: String = row.get(10)?;
        Ok(IssueMeta {
            id: row.get(0)?,
            space_id: row.get(1)?,
            number: row.get(2)?,
            title: row.get(3)?,
            description: row.get(4)?,
            status: IssueStatus::from_str_lossy(&status_str),
            position,
            assigned_bot_id: row.get(7)?,
            image_paths,
            labels: Vec::new(),
            created_at: DateTime::parse_from_rfc3339(&created_str)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now()),
            updated_at: DateTime::parse_from_rfc3339(&updated_str)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now()),
        })
    }

    fn column_issue_ids_tx(
        tx: &rusqlite::Transaction<'_>,
        space_id: &str,
        status: IssueStatus,
    ) -> Result<Vec<String>> {
        let mut stmt = tx
            .prepare(
                "SELECT id FROM issues
                 WHERE space_id = ?1 AND status = ?2
                 ORDER BY position ASC, created_at ASC, id ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![space_id, status.as_str()], |r| r.get::<_, String>(0))
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    fn get_issue_without_labels_conn(
        conn: &Connection,
        issue_id: &str,
    ) -> Result<Option<IssueMeta>> {
        let mut stmt = conn
            .prepare(
                "SELECT id, space_id, number, title, description, status, position, assigned_bot_id, image_paths, created_at, updated_at
                 FROM issues
                 WHERE id = ?1",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut rows = stmt
            .query_map(params![issue_id], Self::row_to_issue_meta)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        if let Some(row) = rows.next() {
            Ok(Some(row.map_err(|e| AgentError::Storage(e.to_string()))?))
        } else {
            Ok(None)
        }
    }

    fn get_issue_by_number_without_labels(&self, space_id: &str, number: i64) -> Result<Option<IssueMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, space_id, number, title, description, status, position, assigned_bot_id, image_paths, created_at, updated_at
                 FROM issues
                 WHERE space_id = ?1 AND number = ?2",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut rows = stmt
            .query_map(params![space_id, number], Self::row_to_issue_meta)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        if let Some(row) = rows.next() {
            Ok(Some(row.map_err(|e| AgentError::Storage(e.to_string()))?))
        } else {
            Ok(None)
        }
    }

    fn list_all_issues_without_labels(&self) -> Result<Vec<IssueMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, space_id, number, title, description, status, position, assigned_bot_id, image_paths, created_at, updated_at
                 FROM issues
                 ORDER BY created_at ASC, id ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], Self::row_to_issue_meta)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    fn list_issues_in_space_without_labels(&self, space_id: &str) -> Result<Vec<IssueMeta>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, space_id, number, title, description, status, position, assigned_bot_id, image_paths, created_at, updated_at
                 FROM issues
                 WHERE space_id = ?1
                 ORDER BY position ASC, created_at ASC, id ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![space_id], Self::row_to_issue_meta)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn get_issue(&self, issue_id: &str) -> Result<Option<IssueMeta>> {
        // One lock for the row and its labels, so they always match each other.
        self.read(|conn| {
            let mut issue = Self::get_issue_without_labels_conn(conn, issue_id)?;
            Self::attach_issue_labels_conn(conn, issue.as_mut_slice())?;
            Ok(issue)
        })
    }

    pub fn get_issue_by_number(&self, space_id: &str, number: i64) -> Result<Option<IssueMeta>> {
        let mut issue = self.get_issue_by_number_without_labels(space_id, number)?;
        self.attach_issue_labels(issue.as_mut_slice())?;
        Ok(issue)
    }

    pub fn list_all_issues(&self) -> Result<Vec<IssueMeta>> {
        let mut issues = self.list_all_issues_without_labels()?;
        self.attach_issue_labels(&mut issues)?;
        Ok(issues)
    }

    pub fn list_issues_in_space(&self, space_id: &str) -> Result<Vec<IssueMeta>> {
        let mut issues = self.list_issues_in_space_without_labels(space_id)?;
        self.attach_issue_labels(&mut issues)?;
        Ok(issues)
    }

    /// Issues in `space_id` that match `filter`, in board order.
    pub fn list_issues_filtered(
        &self,
        space_id: &str,
        filter: &horsie_core::IssueFilter,
    ) -> Result<Vec<IssueMeta>> {
        let mut issues = self.list_issues_in_space(space_id)?;
        issues.retain(|i| filter.matches(i));
        Ok(issues)
    }

    // ---- Issue labels ----

    fn row_to_issue_label(row: &rusqlite::Row<'_>, offset: usize) -> rusqlite::Result<IssueLabel> {
        let created_str: String = row.get(offset + 5)?;
        Ok(IssueLabel {
            id: row.get(offset)?,
            space_id: row.get(offset + 1)?,
            name: row.get(offset + 2)?,
            color: row.get(offset + 3)?,
            description: row.get(offset + 4)?,
            created_at: DateTime::parse_from_rfc3339(&created_str)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now()),
        })
    }

    /// Fills `labels` on each issue with one query: by issue for a single issue, by space when
    /// they share one, otherwise across all spaces.
    fn attach_issue_labels(&self, issues: &mut [IssueMeta]) -> Result<()> {
        if issues.is_empty() {
            return Ok(());
        }
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        Self::attach_issue_labels_conn(&conn, issues)
    }

    fn attach_issue_labels_conn(conn: &Connection, issues: &mut [IssueMeta]) -> Result<()> {
        if issues.is_empty() {
            return Ok(());
        }
        const SELECT: &str = "SELECT a.issue_id, l.id, l.space_id, l.name, l.color, l.description, l.created_at
             FROM issue_label_assignments a JOIN issue_labels l ON l.id = a.label_id";
        const ORDER: &str = "ORDER BY l.name COLLATE NOCASE ASC, l.id ASC";
        let (sql, param): (String, Option<String>) = if issues.len() == 1 {
            (format!("{SELECT} WHERE a.issue_id = ?1 {ORDER}"), Some(issues[0].id.clone()))
        } else if issues.iter().all(|i| i.space_id == issues[0].space_id) {
            (
                format!("{SELECT} WHERE l.space_id = ?1 {ORDER}"),
                Some(issues[0].space_id.clone()),
            )
        } else {
            (format!("{SELECT} {ORDER}"), None)
        };
        let mut by_issue: HashMap<String, Vec<IssueLabel>> = HashMap::new();
        {
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let map = |r: &rusqlite::Row<'_>| {
                Ok((r.get::<_, String>(0)?, Self::row_to_issue_label(r, 1)?))
            };
            let rows = match &param {
                Some(p) => stmt.query_map(params![p], map),
                None => stmt.query_map([], map),
            }
            .map_err(|e| AgentError::Storage(e.to_string()))?;
            for row in rows {
                let (issue_id, label) = row.map_err(|e| AgentError::Storage(e.to_string()))?;
                by_issue.entry(issue_id).or_default().push(label);
            }
        }
        for issue in issues.iter_mut() {
            issue.labels = by_issue.remove(&issue.id).unwrap_or_default();
        }
        Ok(())
    }

    /// Labels defined in a space, sorted by name (case-insensitive).
    pub fn list_issue_labels(&self, space_id: &str) -> Result<Vec<IssueLabel>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, space_id, name, color, description, created_at FROM issue_labels
                 WHERE space_id = ?1 ORDER BY name COLLATE NOCASE ASC, id ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![space_id], |r| Self::row_to_issue_label(r, 0))
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| AgentError::Storage(e.to_string()))
    }

    pub fn get_issue_label(&self, label_id: &str) -> Result<Option<IssueLabel>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        Self::get_issue_label_tx(&conn, label_id)
    }

    fn get_issue_label_tx(conn: &Connection, label_id: &str) -> Result<Option<IssueLabel>> {
        match conn.query_row(
            "SELECT id, space_id, name, color, description, created_at FROM issue_labels WHERE id = ?1",
            params![label_id],
            |r| Self::row_to_issue_label(r, 0),
        ) {
            Ok(label) => Ok(Some(label)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(AgentError::Storage(e.to_string())),
        }
    }

    fn find_issue_label_by_name_tx(
        conn: &Connection,
        space_id: &str,
        name: &str,
    ) -> Result<Option<IssueLabel>> {
        match conn.query_row(
            "SELECT id, space_id, name, color, description, created_at FROM issue_labels
             WHERE space_id = ?1 AND name = ?2 COLLATE NOCASE",
            params![space_id, name],
            |r| Self::row_to_issue_label(r, 0),
        ) {
            Ok(label) => Ok(Some(label)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(AgentError::Storage(e.to_string())),
        }
    }

    fn insert_issue_label_tx(
        conn: &Connection,
        space_id: &str,
        name: &str,
        color: Option<&str>,
        description: &str,
    ) -> std::result::Result<IssueLabel, IssueLabelError> {
        let color = match color.map(str::trim).filter(|c| !c.is_empty()) {
            Some(raw) => horsie_core::normalize_issue_label_color(raw).ok_or_else(|| {
                IssueLabelError::Invalid(format!("invalid label color '{raw}' (use #rrggbb)"))
            })?,
            None => horsie_core::default_issue_label_color(name),
        };
        let label = IssueLabel {
            id: new_id(),
            space_id: space_id.to_string(),
            name: name.to_string(),
            color,
            description: description.trim().to_string(),
            created_at: Utc::now(),
        };
        conn.execute(
            "INSERT INTO issue_labels (id, space_id, name, color, description, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                label.id,
                label.space_id,
                label.name,
                label.color,
                label.description,
                label.created_at.to_rfc3339(),
            ],
        )
        .map_err(|e| label_write_error(e, name))?;
        Ok(label)
    }

    /// Creates a label in `space_id`. Fails with `Conflict` if the space already has a label
    /// with that name (case-insensitive). Without a color, one is derived from the name.
    pub fn create_issue_label(
        &self,
        space_id: &str,
        name: &str,
        color: Option<&str>,
        description: Option<&str>,
    ) -> std::result::Result<IssueLabel, IssueLabelError> {
        let name = horsie_core::normalize_issue_label_name(name).map_err(IssueLabelError::Invalid)?;
        if self.get_space(space_id)?.is_none() {
            return Err(IssueLabelError::NotFound(format!("space not found: {space_id}")));
        }
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        if Self::find_issue_label_by_name_tx(&conn, space_id, &name)?.is_some() {
            return Err(IssueLabelError::Conflict(format!("label '{name}' already exists")));
        }
        Self::insert_issue_label_tx(&conn, space_id, &name, color, description.unwrap_or(""))
    }

    /// Updates a label's name, color, and/or description. Renaming onto another label's name
    /// fails with `Conflict`.
    pub fn update_issue_label(
        &self,
        label_id: &str,
        name: Option<&str>,
        color: Option<&str>,
        description: Option<&str>,
    ) -> std::result::Result<IssueLabel, IssueLabelError> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut label = Self::get_issue_label_tx(&conn, label_id)?
            .ok_or_else(|| IssueLabelError::NotFound(format!("label not found: {label_id}")))?;
        if let Some(raw) = name {
            let name = horsie_core::normalize_issue_label_name(raw).map_err(IssueLabelError::Invalid)?;
            if let Some(other) = Self::find_issue_label_by_name_tx(&conn, &label.space_id, &name)? {
                if other.id != label.id {
                    return Err(IssueLabelError::Conflict(format!(
                        "label '{name}' already exists"
                    )));
                }
            }
            label.name = name;
        }
        if let Some(raw) = color {
            label.color = horsie_core::normalize_issue_label_color(raw).ok_or_else(|| {
                IssueLabelError::Invalid(format!("invalid label color '{raw}' (use #rrggbb)"))
            })?;
        }
        if let Some(d) = description {
            label.description = d.trim().to_string();
        }
        conn.execute(
            "UPDATE issue_labels SET name = ?1, color = ?2, description = ?3 WHERE id = ?4",
            params![label.name, label.color, label.description, label.id],
        )
        .map_err(|e| label_write_error(e, &label.name))?;
        Ok(label)
    }

    /// Deletes a label and removes it from every issue. Returns the ids of the issues that had it.
    pub fn delete_issue_label(
        &self,
        label_id: &str,
    ) -> std::result::Result<Vec<String>, IssueLabelError> {
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn).map_err(|e| AgentError::Storage(e.to_string()))?;
        if Self::get_issue_label_tx(&tx, label_id)?.is_none() {
            return Err(IssueLabelError::NotFound(format!("label not found: {label_id}")));
        }
        let issue_ids = Self::issue_ids_with_label_tx(&tx, label_id)?;
        tx.execute(
            "DELETE FROM issue_label_assignments WHERE label_id = ?1",
            params![label_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        tx.execute("DELETE FROM issue_labels WHERE id = ?1", params![label_id])
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        tx.commit().map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(issue_ids)
    }

    /// Ids of the issues that carry `label_id`.
    pub fn issue_ids_with_label(&self, label_id: &str) -> Result<Vec<String>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        Self::issue_ids_with_label_tx(&conn, label_id)
    }

    fn issue_ids_with_label_tx(conn: &Connection, label_id: &str) -> Result<Vec<String>> {
        let mut stmt = conn
            .prepare("SELECT issue_id FROM issue_label_assignments WHERE label_id = ?1")
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![label_id], |r| r.get::<_, String>(0))
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| AgentError::Storage(e.to_string()))
    }

    /// Replaces an issue's labels with `names`, creating labels that don't exist yet in the
    /// issue's space (with a color derived from the name). Names match existing labels
    /// case-insensitively; duplicates are ignored. Bumps `updated_at` only when the set changes.
    /// Returns the refreshed issue.
    pub fn set_issue_labels(
        &self,
        issue_id: &str,
        names: &[String],
    ) -> std::result::Result<IssueMeta, IssueLabelError> {
        let mut normalized: Vec<String> = Vec::new();
        for raw in names {
            let name = horsie_core::normalize_issue_label_name(raw).map_err(IssueLabelError::Invalid)?;
            if !normalized.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
                normalized.push(name);
            }
        }
        {
            let mut conn = self.db.lock().expect("sqlite mutex poisoned");
            let tx = write_tx(&mut conn).map_err(|e| AgentError::Storage(e.to_string()))?;
            let space_id: String = match tx.query_row(
                "SELECT space_id FROM issues WHERE id = ?1",
                params![issue_id],
                |r| r.get(0),
            ) {
                Ok(id) => id,
                Err(rusqlite::Error::QueryReturnedNoRows) => {
                    return Err(IssueLabelError::NotFound(format!("issue not found: {issue_id}")));
                }
                Err(e) => return Err(AgentError::Storage(e.to_string()).into()),
            };
            let mut label_ids: Vec<String> = Vec::new();
            for name in &normalized {
                let label = match Self::find_issue_label_by_name_tx(&tx, &space_id, name)? {
                    Some(l) => l,
                    None => Self::insert_issue_label_tx(&tx, &space_id, name, None, "")?,
                };
                label_ids.push(label.id);
            }
            let current: HashSet<String> = {
                let mut stmt = tx
                    .prepare("SELECT label_id FROM issue_label_assignments WHERE issue_id = ?1")
                    .map_err(|e| AgentError::Storage(e.to_string()))?;
                let rows = stmt
                    .query_map(params![issue_id], |r| r.get::<_, String>(0))
                    .map_err(|e| AgentError::Storage(e.to_string()))?;
                rows.collect::<rusqlite::Result<HashSet<_>>>()
                    .map_err(|e| AgentError::Storage(e.to_string()))?
            };
            let wanted: HashSet<String> = label_ids.iter().cloned().collect();
            if current != wanted {
                let now = Utc::now().to_rfc3339();
                tx.execute(
                    "DELETE FROM issue_label_assignments WHERE issue_id = ?1",
                    params![issue_id],
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
                for label_id in &label_ids {
                    tx.execute(
                        "INSERT INTO issue_label_assignments (issue_id, label_id, created_at)
                         VALUES (?1, ?2, ?3)",
                        params![issue_id, label_id, now],
                    )
                    .map_err(|e| AgentError::Storage(e.to_string()))?;
                }
                tx.execute(
                    "UPDATE issues SET updated_at = ?1 WHERE id = ?2",
                    params![now, issue_id],
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            }
            tx.commit().map_err(|e| AgentError::Storage(e.to_string()))?;
        }
        self.get_issue(issue_id)?
            .ok_or_else(|| IssueLabelError::NotFound(format!("issue not found: {issue_id}")))
    }

    /// Adds and removes labels by name on top of the issue's current set (see
    /// [`Self::set_issue_labels`]).
    pub fn edit_issue_labels(
        &self,
        issue_id: &str,
        add: &[String],
        remove: &[String],
    ) -> std::result::Result<IssueMeta, IssueLabelError> {
        let issue = self
            .get_issue(issue_id)?
            .ok_or_else(|| IssueLabelError::NotFound(format!("issue not found: {issue_id}")))?;
        let remove: Vec<String> = remove.iter().map(|r| r.split_whitespace().collect::<Vec<_>>().join(" ")).collect();
        let mut names: Vec<String> = issue
            .label_names()
            .into_iter()
            .filter(|n| !remove.iter().any(|r| r.eq_ignore_ascii_case(n)))
            .collect();
        names.extend(add.iter().cloned());
        self.set_issue_labels(issue_id, &names)
    }

    pub fn create_issue(
        &self,
        space_id: impl Into<String>,
        title: impl Into<String>,
        description: impl Into<String>,
        status: IssueStatus,
        assigned_bot_id: Option<String>,
    ) -> Result<IssueMeta> {
        self.create_issue_with_images(space_id, title, description, status, assigned_bot_id, vec![])
    }

    pub fn create_issue_with_images(
        &self,
        space_id: impl Into<String>,
        title: impl Into<String>,
        description: impl Into<String>,
        status: IssueStatus,
        assigned_bot_id: Option<String>,
        image_paths: Vec<PathBuf>,
    ) -> Result<IssueMeta> {
        let id = new_id();
        let space_id = space_id.into();
        let title = {
            let t = title.into().trim().to_string();
            if t.is_empty() {
                "Untitled Issue".to_string()
            } else {
                t
            }
        };
        let description = description.into();
        let now = Utc::now();
        let image_paths_json =
            serde_json::to_string(&image_paths).unwrap_or_else(|_| "[]".to_string());
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("failed to start issue transaction: {e}")))?;
        let next_from_space: Option<i64> = tx
            .query_row(
                "SELECT next_issue_number FROM spaces WHERE id = ?1",
                params![space_id],
                |r| r.get(0),
            )
            .ok();
        let max_existing: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(number), 0) FROM issues WHERE space_id = ?1",
                params![space_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let number = next_from_space
            .unwrap_or(1)
            .max(max_existing + 1)
            .max(1);
        tx.execute(
            "UPDATE spaces SET next_issue_number = ?1 WHERE id = ?2",
            params![number + 1, space_id],
        )
        .map_err(|e| AgentError::Storage(format!("failed to advance space issue counter: {e}")))?;

        let position: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(position), -1) + 1 FROM issues WHERE space_id = ?1 AND status = ?2",
                params![space_id, status.as_str()],
                |r| r.get(0),
            )
            .unwrap_or(0);

        let meta = IssueMeta {
            id: id.clone(),
            space_id: space_id.clone(),
            number,
            title: title.clone(),
            description: description.clone(),
            status,
            position,
            assigned_bot_id: assigned_bot_id.clone(),
            image_paths,
            labels: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        tx.execute(
            "INSERT INTO issues (id, space_id, number, title, description, status, position, assigned_bot_id, image_paths, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                meta.id,
                meta.space_id,
                meta.number,
                meta.title,
                meta.description,
                meta.status.as_str(),
                meta.position,
                meta.assigned_bot_id,
                image_paths_json,
                meta.created_at.to_rfc3339(),
                meta.updated_at.to_rfc3339(),
            ],
        )
        .map_err(|e| AgentError::Storage(format!("failed to insert issue: {e}")))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("failed to commit issue transaction: {e}")))?;
        drop(conn);

        self.emit_activity(ActivityEvent {
            id: format!("issue_created:{}", meta.id),
            timestamp: meta.created_at,
            space_id: meta.space_id.clone(),
            kind: ActivityKind::IssueCreated,
            entity_id: Some(meta.id.clone()),
            cycle_time_secs: None,
        });
        if meta.status == IssueStatus::Done {
            self.emit_activity(ActivityEvent {
                id: format!("issue_completed:{}", meta.id),
                timestamp: meta.created_at,
                space_id: meta.space_id.clone(),
                kind: ActivityKind::IssueCompleted,
                entity_id: Some(meta.id.clone()),
                cycle_time_secs: Some(0),
            });
        }
        Ok(meta)
    }

    pub fn update_issue(&self, issue: &IssueMeta) -> Result<()> {
        let now_dt = Utc::now();
        let now = now_dt.to_rfc3339();
        let image_paths_json =
            serde_json::to_string(&issue.image_paths).unwrap_or_else(|_| "[]".to_string());
        let completed_activity: Option<ActivityEvent>;
        {
            let mut conn = self.db.lock().expect("sqlite mutex poisoned");
            let tx = write_tx(&mut conn)
                .map_err(|e| AgentError::Storage(e.to_string()))?;

            let prev: Option<(String, String, String)> = tx
                .query_row(
                    "SELECT space_id, status, created_at FROM issues WHERE id = ?1",
                    params![issue.id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .ok();

            tx.execute(
                "UPDATE issues
                 SET title = ?1, description = ?2, status = ?3, assigned_bot_id = ?4, image_paths = ?5, updated_at = ?6
                 WHERE id = ?7",
                params![
                    issue.title,
                    issue.description,
                    issue.status.as_str(),
                    issue.assigned_bot_id,
                    image_paths_json,
                    now,
                    issue.id,
                ],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;

            completed_activity = if let Some((space_id, prev_status_str, created_at_str)) = prev {
                let prev_status = IssueStatus::from_str_lossy(&prev_status_str);
                if prev_status != issue.status {
                    let remaining = Self::column_issue_ids_tx(&tx, &space_id, prev_status)?;
                    for (idx, id) in remaining.iter().enumerate() {
                        tx.execute(
                            "UPDATE issues SET position = ?1 WHERE id = ?2",
                            params![idx as i64, id],
                        )
                        .map_err(|e| AgentError::Storage(e.to_string()))?;
                    }
                    let mut target_ids = Self::column_issue_ids_tx(&tx, &space_id, issue.status)?;
                    target_ids.retain(|id| id != &issue.id);
                    target_ids.push(issue.id.clone());
                    for (idx, id) in target_ids.iter().enumerate() {
                        tx.execute(
                            "UPDATE issues SET position = ?1 WHERE id = ?2",
                            params![idx as i64, id],
                        )
                        .map_err(|e| AgentError::Storage(e.to_string()))?;
                    }
                }
                if prev_status != IssueStatus::Done && issue.status == IssueStatus::Done {
                    let created_dt = DateTime::parse_from_rfc3339(&created_at_str)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or(issue.created_at);
                    let cycle_secs = (now_dt - created_dt).num_seconds().max(0);
                    Some(ActivityEvent {
                        id: format!("issue_completed:{}", issue.id),
                        timestamp: now_dt,
                        space_id,
                        kind: ActivityKind::IssueCompleted,
                        entity_id: Some(issue.id.clone()),
                        cycle_time_secs: Some(cycle_secs),
                    })
                } else {
                    None
                }
            } else {
                None
            };

            tx.commit()
                .map_err(|e| AgentError::Storage(e.to_string()))?;
        }
        if let Some(ev) = completed_activity {
            self.emit_activity(ev);
        }
        Ok(())
    }

    /// Atomically move an issue to `target_status` at an optional 0-based `target_position`
    /// (clamped to `0..=column_len`; `None` appends to the bottom of a new column, or keeps
    /// current position if `target_status` equals the issue's current status).
    /// Normalizes contiguous `0, 1, 2, ...` positions in all affected columns inside a SQLite transaction.
    pub fn move_issue_to_position(
        &self,
        issue_id: &str,
        target_status: IssueStatus,
        target_position: Option<usize>,
    ) -> Result<IssueMeta> {
        self.move_issue_inner(issue_id, Some(target_status), target_position)
    }

    /// Moves an issue in one write transaction. `target_status: None` keeps the issue in whatever
    /// column it is in *inside the transaction* (used by [`Self::reorder_issue`]), so a concurrent
    /// column move can't be reverted by a status read earlier. The returned issue has its labels.
    fn move_issue_inner(
        &self,
        issue_id: &str,
        target_status: Option<IssueStatus>,
        target_position: Option<usize>,
    ) -> Result<IssueMeta> {
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let (current, source_status) = self.write(|tx| {
            let mut current: IssueMeta = tx
                .query_row(
                    "SELECT id, space_id, number, title, description, status, position, assigned_bot_id, image_paths, created_at, updated_at
                     FROM issues
                     WHERE id = ?1",
                    params![issue_id],
                    Self::row_to_issue_meta,
                )
                .map_err(|_| AgentError::Storage(format!("issue not found: {issue_id}")))?;

            let source_status = current.status;
            let target_status = target_status.unwrap_or(source_status);
            let final_pos: usize;

            if source_status == target_status {
                let mut ids = Self::column_issue_ids_tx(&tx, &current.space_id, target_status)?;
                let current_idx = ids.iter().position(|id| id == issue_id).unwrap_or(ids.len());
                ids.retain(|id| id != issue_id);
                let insert_idx = match target_position {
                    Some(pos) => pos.min(ids.len()),
                    None => current_idx.min(ids.len()),
                };
                ids.insert(insert_idx, issue_id.to_string());
                final_pos = insert_idx;

                for (idx, id) in ids.iter().enumerate() {
                    if id == issue_id {
                        tx.execute(
                            "UPDATE issues SET position = ?1, updated_at = ?2 WHERE id = ?3",
                            params![idx as i64, now_str, id],
                        )
                        .map_err(|e| AgentError::Storage(e.to_string()))?;
                    } else {
                        tx.execute(
                            "UPDATE issues SET position = ?1 WHERE id = ?2",
                            params![idx as i64, id],
                        )
                        .map_err(|e| AgentError::Storage(e.to_string()))?;
                    }
                }
            } else {
                let mut source_ids = Self::column_issue_ids_tx(&tx, &current.space_id, source_status)?;
                source_ids.retain(|id| id != issue_id);
                for (idx, id) in source_ids.iter().enumerate() {
                    tx.execute(
                        "UPDATE issues SET position = ?1 WHERE id = ?2",
                        params![idx as i64, id],
                    )
                    .map_err(|e| AgentError::Storage(e.to_string()))?;
                }

                let mut target_ids = Self::column_issue_ids_tx(&tx, &current.space_id, target_status)?;
                target_ids.retain(|id| id != issue_id);
                let insert_idx = match target_position {
                    Some(pos) => pos.min(target_ids.len()),
                    None => target_ids.len(),
                };
                target_ids.insert(insert_idx, issue_id.to_string());
                final_pos = insert_idx;

                for (idx, id) in target_ids.iter().enumerate() {
                    if id == issue_id {
                        tx.execute(
                            "UPDATE issues SET status = ?1, position = ?2, updated_at = ?3 WHERE id = ?4",
                            params![target_status.as_str(), idx as i64, now_str, id],
                        )
                        .map_err(|e| AgentError::Storage(e.to_string()))?;
                    } else {
                        tx.execute(
                            "UPDATE issues SET position = ?1 WHERE id = ?2",
                            params![idx as i64, id],
                        )
                        .map_err(|e| AgentError::Storage(e.to_string()))?;
                    }
                }
            }

            current.status = target_status;
            current.position = final_pos as i64;
            current.updated_at = now;
            // S-3: return the issue with its labels, read in the same transaction.
            Self::attach_issue_labels_conn(tx, std::slice::from_mut(&mut current))?;
            Ok((current, source_status))
        })?;
        let target_status = current.status;

        if source_status != IssueStatus::Done && target_status == IssueStatus::Done {
            let cycle_secs = (now - current.created_at).num_seconds().max(0);
            self.emit_activity(ActivityEvent {
                id: format!("issue_completed:{}", current.id),
                timestamp: now,
                space_id: current.space_id.clone(),
                kind: ActivityKind::IssueCompleted,
                entity_id: Some(current.id.clone()),
                cycle_time_secs: Some(cycle_secs),
            });
        }
        Ok(current)
    }

    /// Atomically reorder an issue within its current status column to a 0-based `target_position`.
    pub fn reorder_issue(&self, issue_id: &str, target_position: usize) -> Result<IssueMeta> {
        self.move_issue_inner(issue_id, None, Some(target_position))
    }

    pub fn move_issue(&self, issue_id: &str, status: IssueStatus) -> Result<()> {
        let _ = self.move_issue_to_position(issue_id, status, None)?;
        Ok(())
    }

    pub fn delete_issue(&self, issue_id: &str) -> Result<()> {
        let mut conn = self.db.lock().expect("sqlite mutex poisoned");
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT space_id, status FROM issues WHERE id = ?1",
                params![issue_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        tx.execute(
            "DELETE FROM issue_comments WHERE issue_id = ?1",
            params![issue_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        tx.execute(
            "DELETE FROM issue_session_links WHERE issue_id = ?1",
            params![issue_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        tx.execute(
            "DELETE FROM issue_label_assignments WHERE issue_id = ?1",
            params![issue_id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        tx.execute("DELETE FROM issues WHERE id = ?1", params![issue_id])
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        if let Some((space_id, status_str)) = existing {
            let status = IssueStatus::from_str_lossy(&status_str);
            let remaining = Self::column_issue_ids_tx(&tx, &space_id, status)?;
            for (idx, id) in remaining.iter().enumerate() {
                tx.execute(
                    "UPDATE issues SET position = ?1 WHERE id = ?2",
                    params![idx as i64, id],
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            }
        }
        tx.commit()
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    pub fn add_issue_comment(
        &self,
        issue_id: &str,
        author_type: impl Into<String>,
        author_id: Option<&str>,
        author_name: impl Into<String>,
        body: impl Into<String>,
    ) -> Result<IssueComment> {
        let body = body.into();
        let trimmed_body = body.trim();
        if trimmed_body.is_empty() {
            return Err(AgentError::Storage("Comment body cannot be empty".to_string()));
        }
        let author_type = author_type.into();
        let author_name = author_name.into();
        let author_id = author_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let now = Utc::now();
        let comment = IssueComment {
            id: new_id(),
            issue_id: issue_id.to_string(),
            author_type,
            author_id,
            author_name,
            body: trimmed_body.to_string(),
            created_at: now,
        };

        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM issues WHERE id = ?1)",
                params![issue_id],
                |r| r.get(0),
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        if !exists {
            return Err(AgentError::Storage(format!("issue not found: {issue_id}")));
        }
        conn.execute(
            "INSERT INTO issue_comments (id, issue_id, author_type, author_id, author_name, body, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                comment.id,
                comment.issue_id,
                comment.author_type,
                comment.author_id,
                comment.author_name,
                comment.body,
                comment.created_at.to_rfc3339(),
            ],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(comment)
    }

    pub fn list_issue_comments(&self, issue_id: &str) -> Result<Vec<IssueComment>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, issue_id, author_type, author_id, author_name, body, created_at
                 FROM issue_comments
                 WHERE issue_id = ?1
                 ORDER BY created_at ASC, rowid ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![issue_id], |row| {
                let created_s: String = row.get(6)?;
                let created_at = DateTime::parse_from_rfc3339(&created_s)
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now());
                Ok(IssueComment {
                    id: row.get(0)?,
                    issue_id: row.get(1)?,
                    author_type: row.get(2)?,
                    author_id: row.get(3)?,
                    author_name: row.get(4)?,
                    body: row.get(5)?,
                    created_at,
                })
            })
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    // ---- Issue <-> Session / Message Auto-Links ----

    fn link_extracted_issues_for_text(
        &self,
        session_id: &str,
        _space_id: &str,
        text: &str,
        message_id: Option<&str>,
        source_kind: &str,
        snippet: Option<&str>,
        created_at: DateTime<Utc>,
    ) -> Result<usize> {
        if !might_contain_issue_ref(text) {
            return Ok(0);
        }

        let spaces: Vec<(String, String)> = {
            let conn = self.db.lock().expect("sqlite mutex poisoned");
            let mut stmt = conn
                .prepare("SELECT id, name FROM spaces")
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            rows.flatten().collect()
        };

        let mut matched_targets: Vec<(String, i64)> = Vec::new();
        for (target_space_id, target_space_name) in &spaces {
            let mut numbers = extract_issue_numbers(text, target_space_name);
            if !target_space_id.is_empty()
                && !target_space_id.eq_ignore_ascii_case(target_space_name)
            {
                for num in extract_issue_numbers(text, target_space_id) {
                    if !numbers.contains(&num) {
                        numbers.push(num);
                    }
                }
            }
            for num in numbers {
                matched_targets.push((target_space_id.clone(), num));
            }
        }
        if matched_targets.is_empty() {
            return Ok(0);
        }

        let msg_id_key = message_id.unwrap_or("");
        let created_s = created_at.to_rfc3339();
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut inserted = 0usize;
        for (target_space_id, number) in matched_targets {
            let issue_id: Option<String> = conn
                .query_row(
                    "SELECT id FROM issues WHERE space_id = ?1 AND number = ?2",
                    params![target_space_id, number],
                    |row| row.get(0),
                )
                .ok();
            let Some(issue_id) = issue_id else {
                continue;
            };
            let changed = conn
                .execute(
                    "INSERT INTO issue_session_links
                     (id, issue_id, session_id, message_id, source_kind, snippet, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(issue_id, session_id, message_id) DO UPDATE SET
                         snippet = excluded.snippet
                     WHERE excluded.snippet IS NOT NULL
                       AND (issue_session_links.snippet IS NULL
                            OR issue_session_links.snippet != excluded.snippet)",
                    params![
                        new_id(),
                        issue_id,
                        session_id,
                        msg_id_key,
                        source_kind,
                        snippet,
                        created_s,
                    ],
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            inserted += changed;
        }
        Ok(inserted)
    }

    /// Returns `(space_name, issue_numbers)` for all non-root spaces that have at least one issue.
    pub fn list_all_space_issue_numbers(&self) -> Result<Vec<(String, HashSet<i64>)>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT s.name, i.number
                 FROM issues i
                 INNER JOIN spaces s ON s.id = i.space_id",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut by_space: HashMap<String, HashSet<i64>> = HashMap::new();
        for r in rows.flatten() {
            by_space.entry(r.0).or_default().insert(r.1);
        }
        let mut out: Vec<(String, HashSet<i64>)> = by_space.into_iter().collect();
        // Longest space names first so overlapping prefixes (e.g. "My Space" vs "My") match cleanly.
        out.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        Ok(out)
    }

    pub fn link_issue_to_session(
        &self,
        issue_id: &str,
        session_id: &str,
        message_id: Option<&str>,
        source_kind: &str,
        snippet: Option<&str>,
    ) -> Result<bool> {
        let now = Utc::now();
        let msg_id_key = message_id.unwrap_or("");
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let issue_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM issues WHERE id = ?1)",
                params![issue_id],
                |row| row.get::<_, i64>(0),
            )
            .map(|v| v != 0)
            .unwrap_or(false);
        let session_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
                params![session_id],
                |row| row.get::<_, i64>(0),
            )
            .map(|v| v != 0)
            .unwrap_or(false);
        if !issue_exists || !session_exists {
            return Ok(false);
        }
        let changed = conn
            .execute(
                "INSERT OR IGNORE INTO issue_session_links
                 (id, issue_id, session_id, message_id, source_kind, snippet, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    new_id(),
                    issue_id,
                    session_id,
                    msg_id_key,
                    source_kind,
                    snippet,
                    now.to_rfc3339(),
                ],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(changed > 0)
    }

    pub fn list_issue_session_links(&self, issue_id: &str) -> Result<Vec<IssueSessionLink>> {
        let conn = self.db.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT l.id,
                        l.issue_id,
                        l.session_id,
                        CASE WHEN EXISTS(SELECT 1 FROM bots b WHERE b.session_id = s.id) THEN 1 ELSE 0 END AS is_bot,
                        s.title,
                        CASE WHEN s.archived_at IS NOT NULL THEN 1 ELSE 0 END AS session_archived,
                        l.message_id,
                        l.source_kind,
                        l.snippet,
                        l.created_at
                 FROM issue_session_links l
                 INNER JOIN sessions s ON s.id = l.session_id
                 WHERE l.issue_id = ?1
                 ORDER BY l.created_at ASC, l.rowid ASC",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![issue_id], |row| {
                let is_bot_i: i64 = row.get(3)?;
                let archived_i: i64 = row.get(5)?;
                let raw_msg_id: String = row.get(6)?;
                let created_s: String = row.get(9)?;
                let created_at = DateTime::parse_from_rfc3339(&created_s)
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now());
                Ok(IssueSessionLink {
                    id: row.get(0)?,
                    issue_id: row.get(1)?,
                    session_id: row.get(2)?,
                    is_bot: is_bot_i != 0,
                    session_title: row.get(4)?,
                    session_archived: archived_i != 0,
                    message_id: if raw_msg_id.is_empty() {
                        None
                    } else {
                        Some(raw_msg_id)
                    },
                    source_kind: row.get(7)?,
                    snippet: row.get(8)?,
                    created_at,
                })
            })
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    /// Idempotent backfill that scans existing sessions' titles and JSONL messages,
    /// inserting any missing `issue_session_links` and upgrading previously truncated
    /// message snippets to the full trimmed message text in place.
    /// Uses short, chunked transactions so `ti.db` is never held locked during I/O.
    pub fn backfill_issue_session_links(&self) -> Result<usize> {
        let (space_names, space_issues, sessions) = {
            let conn = self.db.lock().expect("sqlite mutex poisoned");

            let mut space_names: HashMap<String, String> = HashMap::new();
            {
                let mut stmt = conn
                    .prepare("SELECT id, name FROM spaces")
                    .map_err(|e| AgentError::Storage(e.to_string()))?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|e| AgentError::Storage(e.to_string()))?;
                for r in rows.flatten() {
                    space_names.insert(r.0, r.1);
                }
            }

            let mut space_issues: HashMap<String, HashMap<i64, String>> = HashMap::new();
            {
                let mut stmt = conn
                    .prepare("SELECT id, space_id, number FROM issues")
                    .map_err(|e| AgentError::Storage(e.to_string()))?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    })
                    .map_err(|e| AgentError::Storage(e.to_string()))?;
                for r in rows.flatten() {
                    if space_names.contains_key(&r.1) {
                        space_issues.entry(r.1).or_default().insert(r.2, r.0);
                    }
                }
            }

            if space_issues.is_empty() {
                return Ok(0);
            }

            let mut sessions: Vec<(String, String, String, PathBuf, String)> = Vec::new();
            {
                let mut stmt = conn
                    .prepare("SELECT id, space_id, title, jsonl_path, created_at FROM sessions")
                    .map_err(|e| AgentError::Storage(e.to_string()))?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            PathBuf::from(row.get::<_, String>(3)?),
                            row.get::<_, String>(4)?,
                        ))
                    })
                    .map_err(|e| AgentError::Storage(e.to_string()))?;
                for r in rows.flatten() {
                    sessions.push(r);
                }
            }

            (space_names, space_issues, sessions)
        };

        // Precompute `(space_id, space_name)` pairs that have issues for cross-space matching.
        let active_target_spaces: Vec<(String, String)> = space_issues
            .keys()
            .filter_map(|sid| space_names.get(sid).map(|name| (sid.clone(), name.clone())))
            .collect();

        struct PendingLink {
            issue_id: String,
            session_id: String,
            message_id: String,
            source_kind: &'static str,
            snippet: Option<String>,
            created_at: String,
        }

        let mut total_inserted = 0usize;
        let mut batch: Vec<PendingLink> = Vec::new();

        let flush_batch = |batch: &mut Vec<PendingLink>| -> Result<usize> {
            if batch.is_empty() {
                return Ok(0);
            }
            let mut conn = self.db.lock().expect("sqlite mutex poisoned");
            let tx = write_tx(&mut conn)
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let mut inserted = 0usize;
            for item in batch.drain(..) {
                let changed = tx
                    .execute(
                        "INSERT INTO issue_session_links
                         (id, issue_id, session_id, message_id, source_kind, snippet, created_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                         ON CONFLICT(issue_id, session_id, message_id) DO UPDATE SET
                             snippet = excluded.snippet
                         WHERE excluded.snippet IS NOT NULL
                           AND (issue_session_links.snippet IS NULL
                                OR issue_session_links.snippet != excluded.snippet)",
                        params![
                            new_id(),
                            item.issue_id,
                            item.session_id,
                            item.message_id,
                            item.source_kind,
                            item.snippet,
                            item.created_at,
                        ],
                    )
                    .map_err(|e| AgentError::Storage(e.to_string()))?;
                inserted += changed;
            }
            tx.commit()
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            Ok(inserted)
        };

        for (session_id, space_id, title, jsonl_path, session_created_at) in sessions {
            let own_issue_map = space_issues.get(&space_id);

            let collect_for_text = |text: &str,
                                    msg_id: &str,
                                    source_kind: &'static str,
                                    snippet: Option<String>,
                                    created_at: String,
                                    batch: &mut Vec<PendingLink>| {
                if !might_contain_issue_ref(text) {
                    return;
                }
                let mut seen_issue_ids: HashSet<String> = HashSet::new();

                // Match explicit `<SpaceName>#N` and `ti://issue/<SpaceName>/N` across all non-root spaces.
                for (target_space_id, target_space_name) in &active_target_spaces {
                    let Some(target_issue_map) = space_issues.get(target_space_id) else {
                        continue;
                    };
                    let mut numbers = extract_issue_numbers(text, target_space_name);
                    if !target_space_id.is_empty()
                        && !target_space_id.eq_ignore_ascii_case(target_space_name)
                    {
                        for num in extract_issue_numbers(text, target_space_id) {
                            if !numbers.contains(&num) {
                                numbers.push(num);
                            }
                        }
                    }
                    for num in numbers {
                        if let Some(issue_id) = target_issue_map.get(&num) {
                            if seen_issue_ids.insert(issue_id.clone()) {
                                batch.push(PendingLink {
                                    issue_id: issue_id.clone(),
                                    session_id: session_id.clone(),
                                    message_id: msg_id.to_string(),
                                    source_kind,
                                    snippet: snippet.clone(),
                                    created_at: created_at.clone(),
                                });
                            }
                        }
                    }
                }

                // During historical backfill of session titles ONLY, also recognize trailing `(#N)`
                // (e.g. `Fix login bug (#41)`) scoped strictly to the session's OWN space.
                if source_kind == "title" {
                    if let (Some(issue_map), Some(num)) = (
                        own_issue_map,
                        extract_historical_trailing_paren_issue_number(text),
                    ) {
                        if let Some(issue_id) = issue_map.get(&num) {
                            if seen_issue_ids.insert(issue_id.clone()) {
                                batch.push(PendingLink {
                                    issue_id: issue_id.clone(),
                                    session_id: session_id.clone(),
                                    message_id: msg_id.to_string(),
                                    source_kind,
                                    snippet: snippet.clone(),
                                    created_at: created_at.clone(),
                                });
                            }
                        }
                    }
                }
            };

            collect_for_text(&title, "", "title", None, session_created_at, &mut batch);

            if jsonl_path.exists() {
                if let Ok(file) = File::open(&jsonl_path) {
                    let reader = BufReader::new(file);
                    for line in reader.lines().map_while(|l| l.ok()) {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(SessionEntry::Message { message }) =
                            serde_json::from_str::<SessionEntry>(trimmed)
                        {
                            if matches!(message.role, Role::User | Role::Assistant) {
                                let text = message.plain_text();
                                let trimmed = text.trim();
                                if !trimmed.is_empty() && might_contain_issue_ref(&text) {
                                    collect_for_text(
                                        &text,
                                        &message.id,
                                        "message",
                                        Some(trimmed.to_string()),
                                        message.created_at.to_rfc3339(),
                                        &mut batch,
                                    );
                                }
                            }
                        }
                    }
                }
            }

            if batch.len() >= 64 {
                total_inserted += flush_batch(&mut batch)?;
            }
        }

        total_inserted += flush_batch(&mut batch)?;
        Ok(total_inserted)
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

fn might_contain_issue_ref(text: &str) -> bool {
    text.contains('#')
        || (text.len() >= 15
            && text
                .as_bytes()
                .windows(15)
                .any(|w| w.eq_ignore_ascii_case(b"horsie://issue/")))
        || (text.len() >= 11
            && text
                .as_bytes()
                .windows(11)
                .any(|w| w.eq_ignore_ascii_case(b"ti://issue/")))
}

/// Extracts deduplicated Kanban issue numbers (in appearance order) from `text`
/// for a given `space_name`.
///
/// Recognizes ONLY unambiguous Horsie references (bare `#N` is intentionally ignored
/// so GitHub PR/issue references like `PR #42` or `Closes #18` never collide):
/// - `#<space_name>/N` (canonical format; case-insensitive, clean boundary before `#` and after `N`).
/// - `<space_name>#N` (legacy format; case-insensitive, clean word boundaries before `<space_name>` and after `N`).
/// - `horsie://issue/<space_name>/N` or legacy `ti://issue/<space_name>/N` (case-insensitive, URL-decoded space segment).
pub fn extract_issue_numbers(text: &str, space_name: &str) -> Vec<i64> {
    let space_trimmed = space_name.trim();
    if space_trimmed.is_empty() || !might_contain_issue_ref(text) {
        return Vec::new();
    }

    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push_num = |num: i64| {
        if num > 0 && seen.insert(num) {
            out.push(num);
        }
    };

    let mut i = 0usize;
    while i < len {
        // 1. Check `horsie://issue/...` or legacy `ti://issue/...` deep links (case-insensitive).
        let matched_prefix_len = [b"horsie://issue/".as_slice(), b"ti://issue/".as_slice()]
            .into_iter()
            .find(|prefix| {
                i + prefix.len() <= len && bytes[i..i + prefix.len()].eq_ignore_ascii_case(prefix)
            })
            .map(|prefix| prefix.len());
        if let Some(prefix_len) = matched_prefix_len {
            let start = i;
            let mut end = i + prefix_len;
            while end < len {
                let b = bytes[end];
                if b.is_ascii_whitespace()
                    || matches!(
                        b,
                        b')' | b']' | b'}' | b'>' | b'"' | b'\'' | b',' | b';' | b'`'
                    )
                {
                    break;
                }
                end += 1;
            }
            let candidate =
                text[start..end].trim_end_matches(|c: char| matches!(c, '.' | '!' | '?'));
            if let Ok(TiLink::Issue(IssueRef::SpaceNumber { space, number })) =
                TiLink::parse(candidate)
            {
                if space.eq_ignore_ascii_case(space_trimmed) {
                    push_num(number);
                }
            }
            i = end;
            continue;
        }

        // 2. Check canonical `#<space_name>/N` (case-insensitive, clean boundary before `#` and after `N`).
        if bytes[i] == b'#' {
            let prev_ok = i == 0
                || text[..i]
                    .chars()
                    .next_back()
                    .map(|c| !c.is_alphanumeric() && c != '_' && c != '/' && c != '#' && c != '\\')
                    .unwrap_or(true);
            if prev_ok {
                let rem = &text[i + 1..];
                let space_byte_len = space_trimmed.len();
                if rem.len() > space_byte_len
                    && rem.is_char_boundary(space_byte_len)
                    && rem[..space_byte_len].eq_ignore_ascii_case(space_trimmed)
                    && bytes[i + 1 + space_byte_len] == b'/'
                {
                    let digit_start = i + 1 + space_byte_len + 1;
                    if digit_start < len && matches!(bytes[digit_start], b'1'..=b'9') {
                        let mut digit_end = digit_start;
                        while digit_end < len && bytes[digit_end].is_ascii_digit() {
                            digit_end += 1;
                        }
                        let next_ok = digit_end == len
                            || text[digit_end..]
                                .chars()
                                .next()
                                .map(|c| !c.is_alphanumeric() && c != '_')
                                .unwrap_or(true);
                        if next_ok && (digit_end - digit_start) <= 9 {
                            if let Ok(num) = text[digit_start..digit_end].parse::<i64>() {
                                push_num(num);
                                i = digit_end;
                                continue;
                            }
                        }
                    }
                }
            }
        }

        // 3. Check legacy `<space_name>#N` (case-insensitive, clean word boundaries).
        if text.is_char_boundary(i) {
            let prev_ok = i == 0
                || text[..i]
                    .chars()
                    .next_back()
                    .map(|c| !c.is_alphanumeric() && c != '_')
                    .unwrap_or(true);
            if prev_ok {
                let rem = &text[i..];
                let space_byte_len = space_trimmed.len();
                if rem.len() > space_byte_len
                    && rem.is_char_boundary(space_byte_len)
                    && rem[..space_byte_len].eq_ignore_ascii_case(space_trimmed)
                    && bytes[i + space_byte_len] == b'#'
                {
                    let digit_start = i + space_byte_len + 1;
                    if digit_start < len && matches!(bytes[digit_start], b'1'..=b'9') {
                        let mut digit_end = digit_start;
                        while digit_end < len && bytes[digit_end].is_ascii_digit() {
                            digit_end += 1;
                        }
                        let next_ok = digit_end == len
                            || text[digit_end..]
                                .chars()
                                .next()
                                .map(|c| !c.is_alphanumeric() && c != '_')
                                .unwrap_or(true);
                        if next_ok && (digit_end - digit_start) <= 9 {
                            if let Ok(num) = text[digit_start..digit_end].parse::<i64>() {
                                push_num(num);
                                i = digit_end;
                                continue;
                            }
                        }
                    }
                }
            }
        }

        // Advance by one UTF-8 character.
        i += text[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
    }

    out
}

/// Historical-backfill-only helper for pre-#49 session titles ending in `(#N)`
/// (e.g. `"Implement feature (#41)"`). Only matches a clean trailing `(#<digits>)`
/// with 1..=5 digits starting with `1..=9`.
fn extract_historical_trailing_paren_issue_number(title: &str) -> Option<i64> {
    let trimmed = title.trim_end();
    let without_close = trimmed.strip_suffix(')')?;
    let open_idx = without_close.rfind("(#")?;
    // Require start-of-string or whitespace before `(#` so things like `foo(#1)` don't match.
    if open_idx > 0 {
        let prev = without_close[..open_idx].chars().next_back()?;
        if !prev.is_whitespace() {
            return None;
        }
    }
    let digits = &without_close[open_idx + 2..];
    if digits.is_empty()
        || digits.len() > 5
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || digits.starts_with('0')
    {
        return None;
    }
    digits.parse::<i64>().ok().filter(|&n| n > 0)
}

/// Recursively collects `.md` files under `root` for one-time migration into SQLite.
/// Skips symlinks, unreadable entries, and paths that fail [`normalize_memory_path`].
fn collect_disk_memory_files_for_migration(root: &Path) -> Vec<(String, String)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            if file_type.is_dir() {
                walk(root, &path, out);
            } else if file_type.is_file() {
                let is_md = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("md"))
                    .unwrap_or(false);
                if !is_md {
                    continue;
                }
                let Ok(rel) = path.strip_prefix(root) else {
                    continue;
                };
                let rel_str = rel
                    .components()
                    .filter_map(|c| c.as_os_str().to_str())
                    .collect::<Vec<_>>()
                    .join("/");
                let Ok(normalized) = normalize_memory_path(&rel_str) else {
                    continue;
                };
                if let Ok(content) = std::fs::read_to_string(&path) {
                    out.push((normalized, content));
                }
            }
        }
    }
    if !root.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Recursively collects UTF-8 text files under `root` for plugin migration / installation.
/// Skips symlinks, `.git` directories, files larger than `MAX_MIGRATED_PLUGIN_FILE_BYTES`,
/// non-UTF-8 files, and paths that fail [`normalize_plugin_path`].
pub fn collect_plugin_text_files(root: &Path, path_prefix: Option<&str>) -> Vec<(String, String)> {
    fn walk(
        root: &Path,
        dir: &Path,
        path_prefix: Option<&str>,
        out: &mut Vec<(String, String)>,
    ) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let file_name = entry.file_name();
            if file_name == ".git" {
                continue;
            }
            let path = entry.path();
            if file_type.is_dir() {
                walk(root, &path, path_prefix, out);
            } else if file_type.is_file() {
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if meta.len() > MAX_MIGRATED_PLUGIN_FILE_BYTES {
                    continue;
                }
                let Ok(rel) = path.strip_prefix(root) else {
                    continue;
                };
                let rel_str = rel
                    .components()
                    .filter_map(|c| c.as_os_str().to_str())
                    .collect::<Vec<_>>()
                    .join("/");
                let full_rel = match path_prefix {
                    Some(prefix) => format!("{prefix}/{rel_str}"),
                    None => rel_str,
                };
                let Ok(normalized) = normalize_plugin_path(&full_rel) else {
                    continue;
                };
                if let Ok(content) = std::fs::read_to_string(&path) {
                    out.push((normalized, content));
                }
            }
        }
    }
    if !is_real_dir(root) {
        return Vec::new();
    }
    let mut out = Vec::new();
    walk(root, root, path_prefix, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Returns `true` iff `path` is a real directory (not a symlink).
fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false)
}

/// Imports a single `<plugins_dir>` (state JSON + custom + direct + installed bundles) into
/// `agent_plugin_state` and `agent_plugin_files` inside an existing `write_tx`.
fn import_disk_plugins_dir_into_tx(
    tx: &Transaction<'_>,
    profile_id: &str,
    plugins_root: &Path,
    now_str: &str,
) -> Result<()> {
    if !is_real_dir(plugins_root) {
        return Ok(());
    }

    // 1. State file (`plugins_state.json`, falling back to `plugin_state.json`)
    for state_name in ["plugins_state.json", "plugin_state.json"] {
        let state_path = plugins_root.join(state_name);
        if let Ok(meta) = std::fs::symlink_metadata(&state_path) {
            if meta.file_type().is_file() && meta.len() <= MAX_MIGRATED_PLUGIN_FILE_BYTES {
                if let Ok(raw) = std::fs::read_to_string(&state_path) {
                    if serde_json::from_str::<serde_json::Value>(&raw).is_ok() {
                        tx.execute(
                            "INSERT OR IGNORE INTO agent_plugin_state (profile_id, state_json, updated_at)
                             VALUES (?1, ?2, ?3)",
                            params![profile_id, raw, now_str],
                        )
                        .map_err(|e| {
                            AgentError::Storage(format!(
                                "migration {AGENT_PLUGINS_MIGRATION}: insert plugin state '{profile_id}': {e}"
                            ))
                        })?;
                        break;
                    }
                }
            }
        }
    }

    // 2. Custom plugin files (`<plugins_dir>/custom/**` -> kind='custom')
    let custom_dir = plugins_root.join("custom");
    if let Ok(meta) = std::fs::symlink_metadata(&custom_dir) {
        if meta.file_type().is_dir() {
            for (rel_path, content) in collect_plugin_text_files(&custom_dir, None) {
                tx.execute(
                    "INSERT OR IGNORE INTO agent_plugin_files (profile_id, kind, path, content, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![profile_id, PLUGIN_KIND_CUSTOM, rel_path, content, now_str],
                )
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_PLUGINS_MIGRATION}: insert custom plugin '{profile_id}/{rel_path}': {e}"
                    ))
                })?;
            }
        }
    }

    // 3. Direct plugin items (`skills/`, `agents/`, `hooks/`, `.mcp.json` -> kind='direct')
    for direct_subdir in ["skills", "agents", "hooks"] {
        let dir = plugins_root.join(direct_subdir);
        if let Ok(meta) = std::fs::symlink_metadata(&dir) {
            if meta.file_type().is_dir() {
                for (rel_path, content) in collect_plugin_text_files(&dir, Some(direct_subdir)) {
                    tx.execute(
                        "INSERT OR IGNORE INTO agent_plugin_files (profile_id, kind, path, content, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![profile_id, PLUGIN_KIND_DIRECT, rel_path, content, now_str],
                    )
                    .map_err(|e| {
                        AgentError::Storage(format!(
                            "migration {AGENT_PLUGINS_MIGRATION}: insert direct plugin '{profile_id}/{rel_path}': {e}"
                        ))
                    })?;
                }
            }
        }
    }
    let direct_mcp = plugins_root.join(".mcp.json");
    if let Ok(meta) = std::fs::symlink_metadata(&direct_mcp) {
        if meta.file_type().is_file() && meta.len() <= MAX_MIGRATED_PLUGIN_FILE_BYTES {
            if let Ok(content) = std::fs::read_to_string(&direct_mcp) {
                tx.execute(
                    "INSERT OR IGNORE INTO agent_plugin_files (profile_id, kind, path, content, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![profile_id, PLUGIN_KIND_DIRECT, ".mcp.json", content, now_str],
                )
                .map_err(|e| {
                    AgentError::Storage(format!(
                        "migration {AGENT_PLUGINS_MIGRATION}: insert direct .mcp.json '{profile_id}': {e}"
                    ))
                })?;
            }
        }
    }

    // 4. Installed plugin bundles (`<plugins_dir>/<bundle>/**` -> kind='installed', path='<bundle>/...')
    //    Also supports `<plugins_dir>/installed/<bundle>/**` if present on disk.
    let Ok(entries) = std::fs::read_dir(plugins_root) else {
        return Ok(());
    };
    let mut bundle_dirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name == "custom" || name == "skills" || name == "agents" || name == "hooks" || name.starts_with('.') {
            continue;
        }
        if name == "installed" {
            // Unwrap `<plugins_dir>/installed/<bundle>/**` into `<bundle>/**` if subdirs exist.
            if let Ok(sub_entries) = std::fs::read_dir(entry.path()) {
                for sub in sub_entries.flatten() {
                    if let Ok(sft) = sub.file_type() {
                        if sft.is_dir() && !sft.is_symlink() {
                            if let Some(sub_name) = sub.file_name().to_str().map(str::to_string) {
                                if !sub_name.starts_with('.') {
                                    bundle_dirs.push((sub_name, sub.path()));
                                }
                            }
                        }
                    }
                }
            }
            continue;
        }
        bundle_dirs.push((name, entry.path()));
    }
    bundle_dirs.sort_by(|a, b| a.0.cmp(&b.0));

    for (bundle_name, bundle_path) in bundle_dirs {
        for (rel_path, content) in collect_plugin_text_files(&bundle_path, Some(&bundle_name)) {
            tx.execute(
                "INSERT OR IGNORE INTO agent_plugin_files (profile_id, kind, path, content, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![profile_id, PLUGIN_KIND_INSTALLED, rel_path, content, now_str],
            )
            .map_err(|e| {
                AgentError::Storage(format!(
                    "migration {AGENT_PLUGINS_MIGRATION}: insert installed plugin '{profile_id}/{rel_path}': {e}"
                ))
            })?;
        }
    }

    Ok(())
}

struct SessionPersistenceHook {
    store: Arc<SessionStore>,
}

#[async_trait]
impl Hook for SessionPersistenceHook {
    fn id(&self) -> &str {
        "ti.session_persistence"
    }

    async fn on_session_created(&self, meta: &SessionMeta) -> Result<()> {
        if meta.parent_session_id.is_some() {
            let _ = self.store.create_subagent_session(meta)?;
        }
        Ok(())
    }

    async fn on_message_appended(&self, session_id: &str, message: &Message) -> Result<()> {
        self.store.append_message(session_id, message)
    }

    async fn on_interrupted(&self, session_id: &str) -> Result<()> {
        self.store.record_interrupted(session_id)
    }

    async fn on_event(&self, event: &AgentEvent) -> Result<()> {
        match event {
            AgentEvent::Error {
                session_id,
                message,
            } => self.store.record_error(session_id, message),
            AgentEvent::TurnEnd {
                session_id,
                stop_reason,
            } if matches!(stop_reason, StopReason::MaxTokens | StopReason::Other(_)) => {
                self.store.record_turn_stopped(session_id, stop_reason)
            }
            _ => Ok(()),
        }
    }
}

/// First-class extension that wires `SessionStore` into `ti-core`'s hook pipeline.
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
        "ti.extension.session_store"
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    // ---- #HorsieDev/182: WriteTx + S-1..S-6 regressions ----

    fn writetx_test_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("horsie-writetx-{tag}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_schedule(
        id: &str,
        session_id: &str,
        kind: ScheduleKind,
        next: DateTime<Utc>,
    ) -> ScheduledTask {
        ScheduledTask {
            id: id.to_string(),
            session_id: session_id.to_string(),
            label: None,
            prompt: format!("prompt {id}"),
            kind,
            next_run_at: Some(next),
            last_run_at: None,
            run_count: 0,
            max_runs: None,
            enabled: true,
            paused_by_bot: false,
            severity: InboxSeverity::Urgent,
            created_at: next,
        }
    }

    fn schedule_count(store: &SessionStore) -> i64 {
        store
            .lock_db()
            .query_row("SELECT COUNT(*) FROM schedules", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn in_flight_turn_markers_survive_reopen_and_are_taken_once() {
        let dir = writetx_test_dir("in_flight_turns");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("in-flight").unwrap();
        let a = store
            .create_session_in_space(&space.id, Some("A".to_string()), "p", "m")
            .unwrap();
        let b = store
            .create_session_in_space(&space.id, Some("B".to_string()), "p", "m")
            .unwrap();
        let t0 = Utc::now() - chrono::Duration::seconds(30);
        assert!(store.mark_turn_in_flight(&a.id, t0).unwrap());
        assert!(store.mark_turn_in_flight(&b.id, Utc::now()).unwrap());
        // Re-marking replaces rather than duplicates.
        assert!(store.mark_turn_in_flight(&a.id, t0).unwrap());
        assert!(store.clear_turn_in_flight(&b.id).unwrap());
        assert!(!store.clear_turn_in_flight(&b.id).unwrap());
        // A turn for a session without a row (e.g. the built-in root session) is not tracked.
        assert!(
            !store
                .mark_turn_in_flight("no-such-session", Utc::now())
                .unwrap()
        );
        drop(store);

        // A new process sees the marker left behind, takes it once, then nothing.
        let store = SessionStore::open(&dir).unwrap();
        let turns = store.in_flight_turns().unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].0, a.id);
        assert_eq!(turns[0].1.timestamp(), t0.timestamp());
        assert_eq!(store.take_in_flight_turns().unwrap(), turns);
        assert!(store.take_in_flight_turns().unwrap().is_empty());
        assert!(store.in_flight_turns().unwrap().is_empty());

        // Deleting a session drops its marker.
        store.mark_turn_in_flight(&b.id, Utc::now()).unwrap();
        store.delete_session(&b.id).unwrap();
        assert!(store.in_flight_turns().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_rolls_back_on_err_and_commits_on_ok() {
        let dir = writetx_test_dir("rollback");
        let store = SessionStore::open(&dir).unwrap();
        let err = store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO server_settings (key, value_json, updated_at) VALUES ('k', '1', 'now')",
                    [],
                )
                .map_err(storage_err)?;
                Err::<(), _>(AgentError::Storage("boom".into()))
            })
            .unwrap_err();
        assert!(err.to_string().contains("boom"));
        assert_eq!(store.get_server_setting("k").unwrap(), None);
        store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO server_settings (key, value_json, updated_at) VALUES ('k', '2', 'now')",
                    [],
                )
                .map_err(storage_err)
            })
            .unwrap();
        assert_eq!(store.get_server_setting("k").unwrap().as_deref(), Some("2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s1_delete_space_removes_its_session_and_bot_schedules() {
        let dir = writetx_test_dir("s1-space");
        let store = SessionStore::open(&dir).unwrap();
        let keep = store.create_space("keep").unwrap();
        let doomed = store.create_space("doomed").unwrap();
        let bot = store
            .ensure_space_bot(&doomed.id, ThinkingLevel::Medium)
            .unwrap();
        let session = store
            .create_session_in_space(&doomed.id, None, "openai", "gpt-4o")
            .unwrap();
        let keep_session = store
            .create_session_in_space(&keep.id, None, "openai", "gpt-4o")
            .unwrap();
        let past = Utc::now() - Duration::seconds(5);
        let every = ScheduleKind::Interval { interval_secs: 60 };
        store
            .create_schedule(&test_schedule("bot", &bot.session_id, every.clone(), past))
            .unwrap();
        store
            .create_schedule(&test_schedule("sess", &session.id, every.clone(), past))
            .unwrap();
        store
            .create_schedule(&test_schedule("keep", &keep_session.id, every, past))
            .unwrap();

        store.delete_space(&doomed.id).unwrap();

        let due: Vec<String> = store
            .claim_due_schedules(Utc::now())
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(due, vec!["keep".to_string()]);
        assert_eq!(schedule_count(&store), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s1_delete_bot_removes_its_schedules() {
        let dir = writetx_test_dir("s1-bot");
        let store = SessionStore::open(&dir).unwrap();
        // Custom bots only live in the root space; build one there by moving a fresh bot over.
        let space = store.create_space("s").unwrap();
        let bot = store
            .create_bot(&space.id, "Helper", "🤖", "", None, ThinkingLevel::Medium)
            .unwrap();
        store
            .lock_db()
            .execute_batch(&format!(
                "UPDATE bots SET space_id = '{ROOT_SPACE_ID}' WHERE id = '{}';
                 UPDATE sessions SET space_id = '{ROOT_SPACE_ID}' WHERE id = '{}';",
                bot.id, bot.session_id
            ))
            .unwrap();
        let past = Utc::now() - Duration::seconds(5);
        store
            .create_schedule(&test_schedule(
                "b1",
                &bot.session_id,
                ScheduleKind::Interval { interval_secs: 60 },
                past,
            ))
            .unwrap();
        store.delete_bot(&bot.id).unwrap();
        assert_eq!(schedule_count(&store), 0);
        assert!(store.claim_due_schedules(Utc::now()).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s1_session_delete_trigger_and_startup_sweep_drop_orphaned_schedules() {
        let dir = writetx_test_dir("s1-orphans");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("s").unwrap();
        let session = store
            .create_session_in_space(&space.id, None, "openai", "gpt-4o")
            .unwrap();
        let past = Utc::now() - Duration::seconds(5);
        let every = ScheduleKind::Interval { interval_secs: 60 };
        store
            .create_schedule(&test_schedule("live", &session.id, every.clone(), past))
            .unwrap();

        // Any raw session delete cascades through the trigger.
        store
            .lock_db()
            .execute("DELETE FROM sessions WHERE id = ?1", params![session.id])
            .unwrap();
        assert_eq!(schedule_count(&store), 0);

        // Orphans left behind by older builds are swept on open.
        store
            .create_schedule(&test_schedule("orphan", "no-such-session", every, past))
            .unwrap();
        assert_eq!(schedule_count(&store), 1);
        drop(store);
        let reopened = SessionStore::open(&dir).unwrap();
        assert_eq!(schedule_count(&reopened), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s1_startup_sweep_keeps_schedules_of_live_bot_without_session_row() {
        let dir = writetx_test_dir("s1-bot-no-session");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("s").unwrap();
        let bot = store
            .create_bot(&space.id, "Helper", "🤖", "", None, ThinkingLevel::Medium)
            .unwrap();
        // Simulate a pre-#162 build that deleted the bot's session row but kept the bot.
        store
            .lock_db()
            .execute("DELETE FROM sessions WHERE id = ?1", params![bot.session_id])
            .unwrap();
        let past = Utc::now() - Duration::seconds(5);
        let every = ScheduleKind::Interval { interval_secs: 60 };
        store
            .create_schedule(&test_schedule("bot", &bot.session_id, every.clone(), past))
            .unwrap();
        store
            .create_schedule(&test_schedule("orphan", "no-such-session", every, past))
            .unwrap();
        assert_eq!(schedule_count(&store), 2);
        drop(store);

        let reopened = SessionStore::open(&dir).unwrap();
        let remaining: Vec<String> = reopened
            .lock_db()
            .prepare("SELECT id FROM schedules ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(remaining, vec!["bot".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Makes every UPDATE of schedule `id` fail, to force an error mid-transaction.
    fn poison_schedule_updates(store: &SessionStore, id: &str) {
        store
            .lock_db()
            .execute_batch(&format!(
                "CREATE TRIGGER poison_{id} BEFORE UPDATE ON schedules WHEN OLD.id = '{id}'
                 BEGIN SELECT RAISE(ABORT, 'poisoned'); END;"
            ))
            .unwrap();
    }

    #[test]
    fn s2_claim_due_schedules_is_all_or_nothing() {
        let dir = writetx_test_dir("s2-claim");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("s").unwrap();
        let session = store
            .create_session_in_space(&space.id, None, "openai", "gpt-4o")
            .unwrap();
        let now = Utc::now();
        let every = ScheduleKind::Interval { interval_secs: 60 };
        store
            .create_schedule(&test_schedule(
                "a_first",
                &session.id,
                every.clone(),
                now - Duration::seconds(10),
            ))
            .unwrap();
        store
            .create_schedule(&test_schedule(
                "b_second",
                &session.id,
                every,
                now - Duration::seconds(5),
            ))
            .unwrap();
        poison_schedule_updates(&store, "b_second");

        assert!(store.claim_due_schedules(now).is_err());
        // The first claim UPDATE rolled back with the failed second one.
        let first = store.get_schedule(&session.id, "a_first").unwrap().unwrap();
        assert_eq!(first.run_count, 0);
        assert!(first.last_run_at.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s2_set_bot_paused_rolls_back_bot_flag_when_a_schedule_update_fails() {
        let dir = writetx_test_dir("s2-pause");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("s").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        let now = Utc::now();
        store
            .create_schedule(&test_schedule(
                "p1",
                &bot.session_id,
                ScheduleKind::Interval { interval_secs: 60 },
                now + Duration::seconds(30),
            ))
            .unwrap();
        poison_schedule_updates(&store, "p1");

        assert!(store.set_bot_paused(&bot.id, true, now).is_err());
        assert!(!store.get_bot(&bot.id).unwrap().unwrap().paused);
        assert!(
            store
                .get_schedule(&bot.session_id, "p1")
                .unwrap()
                .unwrap()
                .enabled
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s2_concurrent_claims_from_separate_connections_claim_each_once() {
        let dir = writetx_test_dir("s2-concurrent");
        let stores: Vec<_> = (0..4).map(|_| SessionStore::open(&dir).unwrap()).collect();
        let space = stores[0].create_space("s").unwrap();
        let session = stores[0]
            .create_session_in_space(&space.id, None, "openai", "gpt-4o")
            .unwrap();
        let now = Utc::now();
        for i in 0..40 {
            stores[0]
                .create_schedule(&test_schedule(
                    &format!("once_{i:02}"),
                    &session.id,
                    ScheduleKind::Once,
                    now - Duration::seconds(1),
                ))
                .unwrap();
        }
        let barrier = Arc::new(std::sync::Barrier::new(stores.len()));
        let handles: Vec<_> = stores
            .into_iter()
            .map(|store| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    let mut claimed = Vec::new();
                    for _ in 0..10 {
                        claimed.extend(
                            store
                                .claim_due_schedules(now)
                                .unwrap()
                                .into_iter()
                                .map(|t| t.id),
                        );
                    }
                    claimed
                })
            })
            .collect();
        let mut all: Vec<String> = handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect();
        all.sort();
        let expected: Vec<String> = (0..40).map(|i| format!("once_{i:02}")).collect();
        assert_eq!(
            all, expected,
            "every due one-shot schedule must be claimed exactly once"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s3_move_issue_to_position_returns_labels() {
        let dir = writetx_test_dir("s3-labels");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("s").unwrap();
        let issue = store
            .create_issue(space.id.clone(), "Labelled", "", IssueStatus::Todo, None)
            .unwrap();
        store
            .set_issue_labels(&issue.id, &["bug".to_string(), "ui".to_string()])
            .unwrap();

        let moved = store
            .move_issue_to_position(&issue.id, IssueStatus::InProgress, Some(0))
            .unwrap();
        let names: Vec<_> = moved.labels.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["bug", "ui"]);
        let reordered = store.reorder_issue(&issue.id, 0).unwrap();
        assert_eq!(reordered.status, IssueStatus::InProgress);
        assert_eq!(reordered.labels.len(), 2);
        assert_eq!(store.get_issue(&issue.id).unwrap().unwrap().labels.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s3_reorder_never_reverts_a_concurrent_column_move() {
        let dir = writetx_test_dir("s3-reorder");
        let mover = SessionStore::open(&dir).unwrap();
        let reorderer = SessionStore::open(&dir).unwrap();
        let space = mover.create_space("s").unwrap();
        let issue = mover
            .create_issue(space.id.clone(), "Contended", "", IssueStatus::Todo, None)
            .unwrap();
        for i in 0..3 {
            mover
                .create_issue(
                    space.id.clone(),
                    format!("other {i}"),
                    "",
                    IssueStatus::Todo,
                    None,
                )
                .unwrap();
            mover
                .create_issue(
                    space.id.clone(),
                    format!("done {i}"),
                    "",
                    IssueStatus::Done,
                    None,
                )
                .unwrap();
        }
        for round in 0..20 {
            mover.move_issue(&issue.id, IssueStatus::Todo).unwrap();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let handle = {
                let reorderer = reorderer.clone();
                let stop = stop.clone();
                let id = issue.id.clone();
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                        reorderer.reorder_issue(&id, round % 3).unwrap();
                        // Leave the other connection room to take the write lock.
                        std::thread::sleep(std::time::Duration::from_micros(200));
                    }
                })
            };
            std::thread::sleep(std::time::Duration::from_millis(3));
            mover.move_issue(&issue.id, IssueStatus::Done).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(3));
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            handle.join().unwrap();
            assert_eq!(
                mover.get_issue(&issue.id).unwrap().unwrap().status,
                IssueStatus::Done,
                "round {round}: a reorder reverted the column move"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s4_concurrent_appends_keep_every_message_count_increment() {
        let dir = writetx_test_dir("s4-count");
        let stores: Vec<_> = (0..4).map(|_| SessionStore::open(&dir).unwrap()).collect();
        let space = stores[0].create_space("s").unwrap();
        let session = stores[0]
            .create_session_in_space(&space.id, None, "openai", "gpt-4o")
            .unwrap();
        // One extra handle on the first connection, so in-process callers race too.
        let mut writers = stores.clone();
        writers.push(stores[0].clone());
        let handles: Vec<_> = writers
            .into_iter()
            .map(|store| {
                let sid = session.id.clone();
                std::thread::spawn(move || {
                    for _ in 0..25 {
                        store
                            .append_message(&sid, &Message::assistant(vec![]))
                            .unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let meta = stores[0].get_session(&session.id).unwrap().unwrap();
        assert_eq!(meta.message_count, 125);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s4_append_never_overwrites_a_concurrent_rename() {
        let dir = writetx_test_dir("s4-rename");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("s").unwrap();
        let session = store
            .create_session_in_space(&space.id, Some("Original".into()), "openai", "gpt-4o")
            .unwrap();
        let appender = {
            let store = store.clone();
            let sid = session.id.clone();
            std::thread::spawn(move || {
                for _ in 0..200 {
                    store
                        .append_message(&sid, &Message::assistant(vec![]))
                        .unwrap();
                }
            })
        };
        for i in 0..50 {
            store
                .update_session_title(&session.id, &format!("Renamed {i}"))
                .unwrap();
        }
        appender.join().unwrap();
        let meta = store.get_session(&session.id).unwrap().unwrap();
        assert_eq!(meta.title, "Renamed 49");
        assert_eq!(meta.message_count, 200);

        // A first user message still names a "New Session".
        let fresh = store
            .create_session_in_space(&space.id, None, "openai", "gpt-4o")
            .unwrap();
        assert_eq!(fresh.title, "New Session");
        store
            .append_message(&fresh.id, &Message::user_text("Fix the login page"))
            .unwrap();
        let fresh = store.get_session(&fresh.id).unwrap().unwrap();
        assert_eq!(fresh.title, "Fix the login page");
        assert_eq!(fresh.message_count, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s5_drain_never_deletes_messages_queued_by_another_connection() {
        let dir = writetx_test_dir("s5-drain");
        let consumer = SessionStore::open(&dir).unwrap();
        let producer = SessionStore::open(&dir).unwrap();
        let space = consumer.create_space("s").unwrap();
        let session = consumer
            .create_session_in_space(&space.id, None, "openai", "gpt-4o")
            .unwrap();
        const N: usize = 300;
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handle = {
            let done = done.clone();
            let sid = session.id.clone();
            std::thread::spawn(move || {
                for i in 0..N {
                    producer
                        .enqueue_pending_message(&sid, &Message::user_text(format!("m{i}")))
                        .unwrap();
                }
                done.store(true, std::sync::atomic::Ordering::SeqCst);
            })
        };
        let mut drained = Vec::new();
        loop {
            let finished = done.load(std::sync::atomic::Ordering::SeqCst);
            drained.extend(consumer.drain_pending_messages(&session.id).unwrap());
            if finished {
                drained.extend(consumer.drain_pending_messages(&session.id).unwrap());
                break;
            }
        }
        handle.join().unwrap();
        let texts: Vec<String> = drained.iter().map(|m| m.plain_text()).collect();
        let expected: Vec<String> = (0..N).map(|i| format!("m{i}")).collect();
        assert_eq!(
            texts, expected,
            "every queued message is drained exactly once, in order"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s5_pop_skips_unparseable_rows_without_losing_valid_messages() {
        let dir = writetx_test_dir("s5-pop");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("s").unwrap();
        let session = store
            .create_session_in_space(&space.id, None, "openai", "gpt-4o")
            .unwrap();
        store
            .lock_db()
            .execute(
                "INSERT INTO pending_messages (id, session_id, message_json, created_at, unattended)
                 VALUES ('corrupt', ?1, '{not json', 'now', 0)",
                params![session.id],
            )
            .unwrap();
        store
            .enqueue_pending_message(&session.id, &Message::user_text("first"))
            .unwrap();
        store
            .enqueue_pending_message_with_mode(&session.id, &Message::user_text("wake"), true)
            .unwrap();

        let (msg, unattended) = store
            .pop_next_pending_message_with_mode(&session.id)
            .unwrap()
            .expect("the valid message behind the corrupt row");
        assert_eq!(msg.plain_text(), "first");
        assert!(!unattended);
        let (msg, unattended) = store
            .pop_next_pending_message_with_mode(&session.id)
            .unwrap()
            .unwrap();
        assert_eq!(msg.plain_text(), "wake");
        assert!(unattended);
        assert!(
            store
                .pop_next_pending_message_with_mode(&session.id)
                .unwrap()
                .is_none()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s6_concurrent_deletes_never_remove_the_last_user_space() {
        for round in 0..10 {
            let dir = writetx_test_dir(&format!("s6-{round}"));
            let a = SessionStore::open(&dir).unwrap();
            let b = SessionStore::open(&dir).unwrap();
            let first = a.list_user_spaces().unwrap();
            assert_eq!(first.len(), 1, "open creates exactly one first-run space");
            let second = a.create_space("second").unwrap();
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let spawn = |store: Arc<SessionStore>, id: String| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    store.delete_space(&id).is_ok()
                })
            };
            let ha = spawn(a.clone(), first[0].id.clone());
            let hb = spawn(b, second.id.clone());
            let oks = [ha.join().unwrap(), hb.join().unwrap()];
            assert_eq!(
                oks.iter().filter(|ok| **ok).count(),
                1,
                "round {round}: {oks:?}"
            );
            assert_eq!(a.list_user_spaces().unwrap().len(), 1, "round {round}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn concurrent_writers_on_separate_connections_do_not_fail_with_locked() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ti-store-concurrent-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        // Separate connections (as the live app has: session store + metrics store, and
        // other processes) writing the same db file. Open sequentially so schema setup
        // doesn't race.
        let stores: Vec<_> = (0..4).map(|_| SessionStore::open(&dir).unwrap()).collect();
        let space = stores[0].create_space("busy").unwrap();
        {
            let conn = stores[0].db.lock().unwrap();
            let mode: String = conn
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            assert_eq!(mode.to_lowercase(), "wal");
            let timeout: i64 = conn
                .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
                .unwrap();
            assert!(timeout > 0, "busy_timeout must be set");
        }

        let handles: Vec<_> = stores
            .into_iter()
            .enumerate()
            .map(|(t, store)| {
                let space_id = space.id.clone();
                std::thread::spawn(move || {
                    for i in 0..40 {
                        store
                            .create_issue(
                                space_id.clone(),
                                format!("t{t}-{i}"),
                                "",
                                IssueStatus::Todo,
                                None,
                            )
                            .unwrap_or_else(|e| panic!("writer {t} op {i} failed: {e}"));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reopening_migrates_default_manager_bots_once_and_keeps_user_choices() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ti-store-maintainer-mig-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        // Default header and intro lines, plus the user's own lines (one mentions a manager).
        let customized_legacy = "# Beta Manager\n\n\
             You are the dedicated Space Manager Bot for \"Beta\".\n\
             Always answer in French.\n\
             Escalate budget questions to the Engineering Manager.\n";
        // A name and header the user chose: never touched.
        let user_named_agent_md = "# Ops Manager\n\nMy own prompt.\n";
        let legacy_default = |label: &str| {
            SessionStore::default_space_bot_agent_md(label)
                .replace(
                    &format!("# {label} Maintainer"),
                    &format!("# {label} Manager"),
                )
                .replace("Space Maintainer Bot", "Space Manager Bot")
        };
        assert_ne!(
            legacy_default("Alpha"),
            SessionStore::default_space_bot_agent_md("Alpha")
        );
        let read = |path: PathBuf| std::fs::read_to_string(path).unwrap();

        let (alpha_bot, beta_bot, gamma_bot, delta_bot) = {
            let store = SessionStore::open(&dir).unwrap();
            let mut bots = Vec::new();
            for (space_name, legacy_name) in [
                ("Alpha", "Alpha Manager"),
                ("Beta", "Beta Manager"),
                ("Gamma", "Project Manager"),
                ("Delta", "Delta Manager"),
            ] {
                let space = store.create_space(space_name).unwrap();
                let mut bot = store
                    .ensure_space_bot(&space.id, ThinkingLevel::Medium)
                    .unwrap();
                // Put the bot back in its pre-rename state.
                bot.name = legacy_name.to_string();
                store.update_bot(&bot).unwrap();
                bots.push(bot);
            }
            let [alpha_bot, beta_bot, gamma_bot, delta_bot]: [BotMeta; 4] =
                bots.try_into().unwrap();
            std::fs::write(alpha_bot.bot_dir.join("agent.md"), legacy_default("Alpha")).unwrap();
            std::fs::write(beta_bot.bot_dir.join("agent.md"), customized_legacy).unwrap();
            std::fs::write(gamma_bot.bot_dir.join("agent.md"), user_named_agent_md).unwrap();
            std::fs::write(
                delta_bot.bot_dir.join("agent.md"),
                legacy_default("Delta").replace('\n', "\r\n"),
            )
            .unwrap();
            store
                .write_bot_memory_index(
                    &alpha_bot.id,
                    &SessionStore::default_bot_memory_index("Alpha Manager"),
                )
                .unwrap();
            // Pretend this data predates the migration.
            store
                .db
                .lock()
                .unwrap()
                .execute("DELETE FROM migrations", [])
                .unwrap();
            (alpha_bot, beta_bot, gamma_bot, delta_bot)
        };

        {
            let store = SessionStore::open(&dir).unwrap();
            let name = |id: &str| store.get_bot(id).unwrap().unwrap().name;
            assert_eq!(name(&alpha_bot.id), "Alpha Maintainer");
            assert_eq!(name(&beta_bot.id), "Beta Maintainer");
            assert_eq!(name(&gamma_bot.id), "Project Manager");
            assert_eq!(name(&delta_bot.id), "Delta Maintainer");
            assert_eq!(
                store
                    .get_session(&alpha_bot.session_id)
                    .unwrap()
                    .unwrap()
                    .title,
                "Alpha Maintainer"
            );
            assert_eq!(
                store.read_bot_agent_md(&alpha_bot),
                SessionStore::default_space_bot_agent_md("Alpha")
            );
            // Old disk agent.md files are left untouched as backup.
            assert_eq!(read(alpha_bot.bot_dir.join("agent.md")), legacy_default("Alpha"));
            assert_eq!(
                store.read_bot_agent_md(&beta_bot),
                "# Beta Maintainer\n\n\
                 You are the dedicated Space Maintainer Bot for \"Beta\".\n\
                 Always answer in French.\n\
                 Escalate budget questions to the Engineering Manager.\n"
            );
            assert_eq!(
                store.read_bot_agent_md(&gamma_bot),
                user_named_agent_md
            );
            assert_eq!(
                store.read_bot_agent_md(&delta_bot),
                SessionStore::default_space_bot_agent_md("Delta").replace('\n', "\r\n")
            );
            assert_eq!(
                store.read_bot_memory_index(&alpha_bot.id),
                SessionStore::default_bot_memory_index("Alpha Maintainer")
            );
            assert!(store.migration_applied("space_bot_maintainer_rename"));

            // After the migration the user names the bot "<space> Manager" again.
            let mut alpha = store.get_bot(&alpha_bot.id).unwrap().unwrap();
            alpha.name = "Alpha Manager".to_string();
            store.update_bot(&alpha).unwrap();
            store
                .write_bot_agent_md(&alpha, &legacy_default("Alpha"))
                .unwrap();
        }

        // A second start is a no-op: the migration is recorded and doesn't run again.
        let store = SessionStore::open(&dir).unwrap();
        assert_eq!(
            store.get_bot(&alpha_bot.id).unwrap().unwrap().name,
            "Alpha Manager"
        );
        assert_eq!(
            store.read_bot_agent_md(&alpha_bot),
            legacy_default("Alpha")
        );
        assert_eq!(
            store.get_bot(&beta_bot.id).unwrap().unwrap().name,
            "Beta Maintainer"
        );
        drop(store);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn root_space_migration_upgrades_old_data_once() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ti-root-space-migration-{nanos}"));
        let read = |p: PathBuf| std::fs::read_to_string(p).unwrap();

        // Data as the pre-#TiAgent/7 build left it: root space named "Root", no root workspace
        // or space memory, and the Ti bot's old default agent.md.
        let ti_bot = {
            let store = SessionStore::open(&dir).unwrap();
            let ti_bot = store.ensure_builtin_ti_bot(ThinkingLevel::Medium).unwrap();
            // The oldest known default (it lists the removed `ti_projects` tool).
            std::fs::write(ti_bot.bot_dir.join("agent.md"), KNOWN_OLD_TI_AGENT_MDS[1]).unwrap();
            let conn = store.db.lock().unwrap();
            conn.execute(
                "UPDATE spaces SET name = 'Root' WHERE id = ?1",
                params![ROOT_SPACE_ID],
            )
            .unwrap();
            conn.execute("DELETE FROM migrations", []).unwrap();
            conn.execute(
                "DELETE FROM agent_memory_files WHERE profile_id = ?1",
                params![SessionStore::space_profile_id(ROOT_SPACE_ID)],
            )
            .unwrap();
            drop(conn);
            std::fs::remove_dir_all(store.workspace_dir(ROOT_SPACE_ID)).unwrap();
            if store.space_dir(ROOT_SPACE_ID).exists() {
                std::fs::remove_dir_all(store.space_dir(ROOT_SPACE_ID)).unwrap();
            }
            ti_bot
        };

        {
            let store = SessionStore::open(&dir).unwrap();
            let root = store.get_space(ROOT_SPACE_ID).unwrap().unwrap();
            assert_eq!(root.name, ROOT_SPACE_NAME);
            assert!(root.workspace_dir.is_dir());
            assert!(!store.read_space_memory_index(ROOT_SPACE_ID).trim().is_empty());
            assert!(!store.space_memory_index_path(ROOT_SPACE_ID).exists());
            assert_eq!(
                store.read_bot_agent_md(&ti_bot),
                SessionStore::default_ti_agent_md()
            );
            // Old disk file stays untouched as backup.
            assert_eq!(read(ti_bot.bot_dir.join("agent.md")), KNOWN_OLD_TI_AGENT_MDS[1]);
            assert!(store.migration_applied("root_space_full_space"));

            // The user edits the Ti bot's agent.md back to the old text afterwards.
            store
                .write_bot_agent_md(&ti_bot, KNOWN_OLD_TI_AGENT_MDS[0])
                .unwrap();
        }

        // A second start leaves user choices alone.
        let store = SessionStore::open(&dir).unwrap();
        assert_eq!(store.read_bot_agent_md(&ti_bot), KNOWN_OLD_TI_AGENT_MDS[0]);
        drop(store);

        // A customized agent.md is never replaced.
        {
            let store = SessionStore::open(&dir).unwrap();
            let custom = format!("{}Always answer in French.\n", KNOWN_OLD_TI_AGENT_MDS[0]);
            std::fs::write(ti_bot.bot_dir.join("agent.md"), &custom).unwrap();
            store
                .db
                .lock()
                .unwrap()
                .execute("DELETE FROM migrations", [])
                .unwrap();
            drop(store);
            let store = SessionStore::open(&dir).unwrap();
            assert_eq!(store.read_bot_agent_md(&ti_bot), custom);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ti_agent_md_mcp_servers_migration_upgrades_existing_default_and_preserves_custom() {
        let dir = std::env::temp_dir().join(format!("ti-mcp-md-mig-{}", horsie_core::new_id()));
        let _ = std::fs::remove_dir_all(&dir);

        // Simulate an existing DB where `root_space_full_space` is already applied and
        // `bot:ti-agent` still has the previous (#TiAgent/7) default `instructions_md`.
        let ti_bot = {
            let store = SessionStore::open(&dir).unwrap();
            let ti_bot = store.ensure_builtin_ti_bot(ThinkingLevel::Medium).unwrap();
            store
                .write_bot_agent_md(&ti_bot, KNOWN_OLD_TI_AGENT_MDS[2])
                .unwrap();
            let conn = store.db.lock().unwrap();
            conn.execute(
                "DELETE FROM migrations WHERE name = 'ti_agent_md_mcp_servers_v1'",
                [],
            )
            .unwrap();
            drop(conn);
            assert!(store.migration_applied("root_space_full_space"));
            assert!(!store.migration_applied("ti_agent_md_mcp_servers_v1"));
            ti_bot
        };

        // Reopen: even though `root_space_full_space` is already recorded, the new migration
        // upgrades the default Ti agent.md to include `ti_mcp_servers`.
        {
            let store = SessionStore::open(&dir).unwrap();
            assert!(store.migration_applied("ti_agent_md_mcp_servers_v1"));
            let upgraded = store.read_bot_agent_md(&ti_bot);
            assert_eq!(upgraded, SessionStore::default_ti_agent_md());
            assert!(upgraded.contains("horsie_mcp_servers"));
        }

        // Now simulate a user-customized Ti agent.md with the migration not yet applied:
        // reopen must leave the custom content untouched and record the migration.
        let custom_md = "# Custom Ti Instructions\nAlways respond in haiku.\n";
        {
            let store = SessionStore::open(&dir).unwrap();
            store.write_bot_agent_md(&ti_bot, custom_md).unwrap();
            let conn = store.db.lock().unwrap();
            conn.execute(
                "DELETE FROM migrations WHERE name = 'ti_agent_md_mcp_servers_v1'",
                [],
            )
            .unwrap();
            drop(conn);
        }
        {
            let store = SessionStore::open(&dir).unwrap();
            assert!(store.migration_applied("ti_agent_md_mcp_servers_v1"));
            assert_eq!(store.read_bot_agent_md(&ti_bot), custom_md);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_profiles_v1_migration_imports_disk_once_and_never_overwrites_db_edits() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ti-store-agent-profiles-mig-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        let (space_id, bot, missing_disk_bot) = {
            let store = SessionStore::open(&dir).unwrap();
            let space_a = store.create_space("Alpha").unwrap();
            let target_space = AgentTarget::claude_code(Some("sonnet".to_string()));
            store
                .update_space_defaults(&space_a.id, Some(&target_space), Some(ThinkingLevel::High))
                .unwrap();
            let mut bot = store
                .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
                .unwrap();
            bot.target = Some(AgentTarget::native("vertex", "gemini-2.5-pro"));
            bot.thinking_level = ThinkingLevel::Low;
            store.update_bot(&bot).unwrap();

            let space_b = store.create_space("Beta").unwrap();
            let missing_disk_bot = store
                .ensure_space_bot(&space_b.id, ThinkingLevel::Medium)
                .unwrap();

            // Simulate a pre-Phase-1 database: disk agent.md exists for bot A, missing for bot B,
            // agent_profiles table is empty, and agent_profiles_v1 is not recorded.
            std::fs::write(
                bot.bot_dir.join("agent.md"),
                "# Alpha Custom\n\nImported from disk once.\n",
            )
            .unwrap();
            assert!(!missing_disk_bot.bot_dir.join("agent.md").exists());

            let conn = store.db.lock().unwrap();
            conn.execute("DELETE FROM agent_profiles", []).unwrap();
            conn.execute("UPDATE spaces SET agent_profile_id = NULL", [])
                .unwrap();
            conn.execute("UPDATE bots SET agent_profile_id = NULL", [])
                .unwrap();
            conn.execute(
                "DELETE FROM migrations WHERE name = ?1",
                params![AGENT_PROFILES_MIGRATION],
            )
            .unwrap();
            (space_a.id, bot, missing_disk_bot)
        };

        // First reopen runs `agent_profiles_v1`.
        {
            let store = SessionStore::open(&dir).unwrap();
            assert!(store.migration_applied(AGENT_PROFILES_MIGRATION));

            // Space profile backfilled from spaces.default_target_json / default_thinking_level.
            let space_profile = store
                .get_agent_profile(&SessionStore::space_profile_id(&space_id))
                .unwrap()
                .expect("space profile created");
            assert_eq!(
                space_profile.default_target,
                Some(AgentTarget::claude_code(Some("sonnet".to_string())))
            );
            assert_eq!(space_profile.default_thinking_level, Some(ThinkingLevel::High));
            assert_eq!(space_profile.instructions_md, "");

            // Bot A imported from disk; disk file left untouched as backup.
            let bot_profile = store
                .get_agent_profile(&SessionStore::bot_profile_id(&bot.id))
                .unwrap()
                .expect("bot profile created");
            assert_eq!(
                bot_profile.instructions_md,
                "# Alpha Custom\n\nImported from disk once.\n"
            );
            assert_eq!(
                bot_profile.default_target,
                Some(AgentTarget::native("vertex", "gemini-2.5-pro"))
            );
            assert_eq!(bot_profile.default_thinking_level, Some(ThinkingLevel::Low));
            assert_eq!(
                std::fs::read_to_string(bot.bot_dir.join("agent.md")).unwrap(),
                "# Alpha Custom\n\nImported from disk once.\n"
            );

            // Bot B had no disk file -> fell back to default template without creating disk file.
            assert!(!missing_disk_bot.bot_dir.join("agent.md").exists());
            assert_eq!(
                store.read_bot_agent_md(&missing_disk_bot),
                SessionStore::default_space_bot_agent_md("Beta")
            );

            // Edit Bot A in DB (and mutate the stale disk file to a different value).
            store
                .write_bot_agent_md(&bot, "# Alpha DB Edit\n\nCanonical DB content.\n")
                .unwrap();
            std::fs::write(
                bot.bot_dir.join("agent.md"),
                "# Stale Disk File\n\nMust never overwrite DB.\n",
            )
            .unwrap();
        }

        // Second reopen must NOT re-import from disk.
        {
            let store = SessionStore::open(&dir).unwrap();
            assert_eq!(
                store.read_bot_agent_md(&bot),
                "# Alpha DB Edit\n\nCanonical DB content.\n"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_profiles_sync_with_space_and_bot_crud_and_cleanup_on_delete() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ti-store-agent-profiles-crud-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        let store = SessionStore::open(&dir).unwrap();

        // 1. Space create -> profile created, space agent_md & defaults round-trip with zero disk files.
        let space = store.create_space("WorkspaceOne").unwrap();
        let space_pid = SessionStore::space_profile_id(&space.id);
        let profile = store
            .get_agent_profile(&space_pid)
            .unwrap()
            .expect("space profile exists");
        assert_eq!(profile.instructions_md, "");
        assert_eq!(profile.default_target, None);
        assert_eq!(profile.default_thinking_level, None);

        let target = AgentTarget::pi(Some("pi-fast".to_string()));
        store
            .update_space_defaults(&space.id, Some(&target), Some(ThinkingLevel::High))
            .unwrap();
        store
            .write_space_agent_md(&space.id, "# Space Instructions\n\nUse strict typing.\n")
            .unwrap();
        assert_eq!(
            store.read_space_agent_md(&space.id),
            "# Space Instructions\n\nUse strict typing.\n"
        );
        let reloaded_space = store.get_space(&space.id).unwrap().unwrap();
        assert_eq!(reloaded_space.default_target, Some(target.clone()));
        assert_eq!(reloaded_space.default_thinking_level, Some(ThinkingLevel::High));

        // Clearing defaults via update_space_defaults updates agent_profiles to NULL.
        store.update_space_defaults(&space.id, None, None).unwrap();
        let cleared_space = store.get_space(&space.id).unwrap().unwrap();
        assert_eq!(cleared_space.default_target, None);
        assert_eq!(cleared_space.default_thinking_level, None);

        // 2. Bot create -> profile created with zero disk agent.md writes.
        let mut bot = store
            .create_bot(
                &space.id,
                "Helper",
                "🛠️",
                "Be helpful.",
                Some(target.clone()),
                ThinkingLevel::Low,
            )
            .unwrap();
        assert!(!bot.bot_dir.join("agent.md").exists());
        let bot_pid = SessionStore::bot_profile_id(&bot.id);
        let bot_profile = store
            .get_agent_profile(&bot_pid)
            .unwrap()
            .expect("bot profile exists");
        assert!(bot_profile.instructions_md.contains("Be helpful."));
        assert_eq!(bot_profile.default_target, Some(target.clone()));
        assert_eq!(bot_profile.default_thinking_level, Some(ThinkingLevel::Low));

        // Update bot -> updates agent_profiles; write_bot_agent_md writes zero disk files.
        let new_target = AgentTarget::claude_code(Some("opus".to_string()));
        bot.target = Some(new_target.clone());
        bot.thinking_level = ThinkingLevel::High;
        store.update_bot(&bot).unwrap();
        store
            .write_bot_agent_md(&bot, "# Updated Helper\n\nDB only.\n")
            .unwrap();
        assert!(!bot.bot_dir.join("agent.md").exists());
        assert_eq!(store.read_bot_agent_md(&bot), "# Updated Helper\n\nDB only.\n");
        let reloaded_bot = store.get_bot(&bot.id).unwrap().unwrap();
        assert_eq!(reloaded_bot.target, Some(new_target.clone()));
        assert_eq!(reloaded_bot.thinking_level, ThinkingLevel::High);

        // update_agent_profile helper updates instructions + model settings atomically.
        let updated_profile = store
            .update_agent_profile(
                &bot_pid,
                Some("# Via Profile API\n"),
                Some(None),
                Some(Some(ThinkingLevel::Off)),
            )
            .unwrap();
        assert_eq!(updated_profile.instructions_md, "# Via Profile API\n");
        assert_eq!(updated_profile.default_target, None);
        assert_eq!(updated_profile.default_thinking_level, Some(ThinkingLevel::Off));
        let reloaded_bot = store.get_bot(&bot.id).unwrap().unwrap();
        assert_eq!(reloaded_bot.target, None);
        assert_eq!(reloaded_bot.thinking_level, ThinkingLevel::Off);

        // 3. delete_space cleans up both space and bot agent_profiles atomically (zero orphans).
        store.delete_space(&space.id).unwrap();
        assert!(store.get_agent_profile(&space_pid).unwrap().is_none());
        assert!(store.get_agent_profile(&bot_pid).unwrap().is_none());

        // 4. delete_bot cleans up the bot's agent_profiles row atomically.
        // Insert a legacy extra bot in ROOT_SPACE_ID (which delete_bot permits deleting).
        let legacy_bot_id = "legacy-root-extra-bot";
        let legacy_session_id = "bot-legacy-root-extra-bot";
        let legacy_pid = SessionStore::bot_profile_id(legacy_bot_id);
        let now = Utc::now().to_rfc3339();
        {
            let mut conn = store.db.lock().unwrap();
            let tx = write_tx(&mut conn).unwrap();
            tx.execute(
                "INSERT INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
                 VALUES (?1, '# Legacy', NULL, 'medium', ?2, ?2)",
                params![legacy_pid, now],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO sessions (id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, is_bot)
                 VALUES (?1, ?2, 'Legacy', ?3, ?3, '', '', '', 0, 1)",
                params![legacy_session_id, ROOT_SPACE_ID, now],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO bots (id, space_id, session_id, name, icon, thinking_level, bot_dir, auto_compact_threshold, paused, created_at, updated_at, agent_profile_id)
                 VALUES (?1, ?2, ?3, 'Legacy', '🤖', 'medium', ?4, 1000, 0, ?5, ?5, ?6)",
                params![
                    legacy_bot_id,
                    ROOT_SPACE_ID,
                    legacy_session_id,
                    store.bot_dir(legacy_bot_id).to_string_lossy().as_ref(),
                    now,
                    legacy_pid,
                ],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        assert!(store.get_agent_profile(&legacy_pid).unwrap().is_some());
        store.delete_bot(legacy_bot_id).unwrap();
        assert!(store.get_agent_profile(&legacy_pid).unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_session_title_persists_new_title() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ti-store-title-test-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        let store = SessionStore::open(&dir).unwrap();
        let session = store
            .create_session_in_space(
                &store.list_user_spaces().unwrap()[0].id,
                None,
                "vertex",
                "gemini-2.5-pro",
            )
            .unwrap();
        assert_eq!(session.title, "New Session");

        store
            .update_session_title(&session.id, "Fix classifier title timeout")
            .unwrap();

        let updated = store.get_session(&session.id).unwrap().unwrap();
        assert_eq!(updated.title, "Fix classifier title timeout");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn space_computer_control_persists_migrates_and_resolves_session_policy() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ti-store-cc-test-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        // Simulate a legacy ti.db whose `spaces` table predates `computer_control_enabled`.
        let db_path = dir.join("ti.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE spaces (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    default_target_json TEXT,
                    default_thinking_level TEXT,
                    hidden INTEGER NOT NULL DEFAULT 0
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO spaces (id, name, created_at, hidden) VALUES ('legacy-space', 'Legacy', ?1, 0)",
                params![Utc::now().to_rfc3339()],
            )
            .unwrap();
        }

        // Opening SessionStore runs the safe ALTER TABLE migration defaulting to false (0).
        let store = SessionStore::open(&dir).unwrap();
        let legacy = store.get_space("legacy-space").unwrap().unwrap();
        assert!(!legacy.computer_control_enabled);

        // Newly created spaces also default to false.
        let new_space = store.create_space("QA Space").unwrap();
        assert!(!new_space.computer_control_enabled);

        // The root space is a full space: Computer Control can be granted there too.
        assert!(
            store
                .set_space_computer_control(ROOT_SPACE_ID, true)
                .unwrap()
                .computer_control_enabled
        );
        store.set_space_computer_control(ROOT_SPACE_ID, false).unwrap();

        // Toggle true -> persists across reopen.
        let updated = store
            .set_space_computer_control(&new_space.id, true)
            .unwrap();
        assert!(updated.computer_control_enabled);
        let updated_apps = store
            .set_space_computer_control_allowed_apps(
                &new_space.id,
                vec![" Ti ".to_string(), "".to_string(), "Safari".to_string()],
            )
            .unwrap();
        assert_eq!(
            updated_apps.computer_control_allowed_apps,
            vec!["Ti".to_string(), "Safari".to_string()]
        );
        drop(store);

        let reopened = SessionStore::open(&dir).unwrap();
        let fetched = reopened.get_space(&new_space.id).unwrap().unwrap();
        assert!(fetched.computer_control_enabled);
        assert_eq!(
            fetched.computer_control_allowed_apps,
            vec!["Ti".to_string(), "Safari".to_string()]
        );
        assert!(
            reopened
                .list_spaces()
                .unwrap()
                .into_iter()
                .find(|s| s.id == new_space.id)
                .unwrap()
                .computer_control_enabled
        );

        // Verify session policy resolution for regular session, space bot, root bot, and unknown session.
        let session = reopened
            .create_session_in_space(
                &new_space.id,
                Some("CC Session".to_string()),
                "demo",
                "demo-model",
            )
            .unwrap();
        let bot = reopened
            .ensure_space_bot(&new_space.id, ThinkingLevel::Medium)
            .unwrap();

        assert_eq!(
            reopened.space_policy_for_session(&session.id),
            SpacePolicyContext {
                in_space: true,
                own_custom_plugins_dir: Some(reopened.space_custom_plugins_dir(&new_space.id)),
                own_space_memory_dir: Some(reopened.space_memory_dir(&new_space.id)),
                own_bot_dir: None,
                data_dir: Some(dir.clone()),
            }
        );
        assert_eq!(
            reopened.space_policy_for_session(&bot.session_id),
            SpacePolicyContext {
                in_space: true,
                own_custom_plugins_dir: Some(reopened.bot_custom_plugins_dir(&bot.id)),
                own_space_memory_dir: None,
                own_bot_dir: Some(bot.bot_dir.clone()),
                data_dir: Some(dir.clone()),
            }
        );
        let root_bot = reopened
            .get_bot_by_session_id(BUILTIN_TI_SESSION_ID)
            .ok()
            .flatten();
        let expected_root_custom = root_bot
            .as_ref()
            .map(|b| reopened.bot_custom_plugins_dir(&b.id));
        let expected_root_bot_dir = root_bot.map(|b| b.bot_dir);
        assert_eq!(
            reopened.space_policy_for_session(BUILTIN_TI_SESSION_ID),
            SpacePolicyContext {
                in_space: false,
                own_custom_plugins_dir: expected_root_custom,
                own_space_memory_dir: None,
                own_bot_dir: expected_root_bot_dir,
                data_dir: Some(dir.clone()),
            }
        );
        assert_eq!(
            reopened.space_policy_for_session("nonexistent-session"),
            SpacePolicyContext {
                in_space: false,
                own_custom_plugins_dir: None,
                own_space_memory_dir: None,
                own_bot_dir: None,
                data_dir: Some(dir.clone()),
            }
        );

        let off = reopened
            .set_space_computer_control(&new_space.id, false)
            .unwrap();
        assert!(!off.computer_control_enabled);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issues_migration_backfills_sequential_numbers_per_space_in_created_at_order() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ti-store-issue-mig-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        let db_path = dir.join("ti.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE spaces (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    hidden INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE issues (
                    id TEXT PRIMARY KEY,
                    space_id TEXT NOT NULL,
                    title TEXT NOT NULL,
                    description TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL DEFAULT 'todo',
                    assigned_bot_id TEXT,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );",
            )
            .unwrap();

            conn.execute(
                "INSERT INTO spaces (id, name, created_at, hidden) VALUES ('space-a', 'Alpha', '2025-01-01T00:00:00Z', 0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO spaces (id, name, created_at, hidden) VALUES ('space-b', 'Beta', '2025-01-01T00:00:00Z', 0)",
                [],
            )
            .unwrap();

            // Insert out of chronological order to ensure backfill orders by created_at ASC, id ASC.
            conn.execute(
                "INSERT INTO issues (id, space_id, title, created_at, updated_at)
                 VALUES ('a-late', 'space-a', 'Third A', '2025-01-03T00:00:00Z', '2025-01-03T00:00:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO issues (id, space_id, title, created_at, updated_at)
                 VALUES ('a-tie-2', 'space-a', 'Second A', '2025-01-02T00:00:00Z', '2025-01-02T00:00:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO issues (id, space_id, title, created_at, updated_at)
                 VALUES ('a-tie-1', 'space-a', 'First A', '2025-01-02T00:00:00Z', '2025-01-02T00:00:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO issues (id, space_id, title, created_at, updated_at)
                 VALUES ('b-only', 'space-b', 'First B', '2025-01-05T00:00:00Z', '2025-01-05T00:00:00Z')",
                [],
            )
            .unwrap();
        }

        let store = SessionStore::open(&dir).unwrap();
        assert_eq!(store.get_issue("a-tie-1").unwrap().unwrap().number, 1);
        assert_eq!(store.get_issue("a-tie-2").unwrap().unwrap().number, 2);
        assert_eq!(store.get_issue("a-late").unwrap().unwrap().number, 3);
        assert_eq!(store.get_issue("b-only").unwrap().unwrap().number, 1);

        // Next created issues continue from MAX(number) + 1 per space.
        let a4 = store
            .create_issue("space-a", "Fourth A", "", IssueStatus::Todo, None)
            .unwrap();
        assert_eq!(a4.number, 4);

        let b2 = store
            .create_issue("space-b", "Second B", "", IssueStatus::Todo, None)
            .unwrap();
        assert_eq!(b2.number, 2);

        // Reopening is idempotent and preserves existing numbers & counters.
        drop(store);
        let reopened = SessionStore::open(&dir).unwrap();
        assert_eq!(
            reopened
                .get_issue_by_number("space-a", 3)
                .unwrap()
                .unwrap()
                .id,
            "a-late"
        );
        let a5 = reopened
            .create_issue("space-a", "Fifth A", "", IssueStatus::Todo, None)
            .unwrap();
        assert_eq!(a5.number, 5);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issues_per_space_independence_and_monotonic_non_reuse_after_delete() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ti-store-issue-mono-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        let store = SessionStore::open(&dir).unwrap();
        let space_a = store.create_space("Space A").unwrap();
        let space_b = store.create_space("Space B").unwrap();

        let a1 = store
            .create_issue(&space_a.id, "A1", "", IssueStatus::Todo, None)
            .unwrap();
        let a2 = store
            .create_issue(&space_a.id, "A2", "", IssueStatus::Todo, None)
            .unwrap();
        let b1 = store
            .create_issue(&space_b.id, "B1", "", IssueStatus::Todo, None)
            .unwrap();

        // Independent numbering per space.
        assert_eq!(a1.number, 1);
        assert_eq!(a2.number, 2);
        assert_eq!(b1.number, 1);

        // JSON serialization exposes `number`.
        let serialized = serde_json::to_value(&a2).unwrap();
        assert_eq!(serialized["number"], 2);

        // Deleting the highest-numbered issue must NOT reuse its number.
        store.delete_issue(&a2.id).unwrap();
        assert!(store.get_issue_by_number(&space_a.id, 2).unwrap().is_none());

        let a3 = store
            .create_issue(&space_a.id, "A3", "", IssueStatus::Todo, None)
            .unwrap();
        assert_eq!(a3.number, 3);

        // Deleting the highest-numbered issue and reopening the store must ALSO not reuse its number.
        store.delete_issue(&a3.id).unwrap();
        drop(store);

        let reopened = SessionStore::open(&dir).unwrap();
        let a4 = reopened
            .create_issue(&space_a.id, "A4", "", IssueStatus::Todo, None)
            .unwrap();
        assert_eq!(a4.number, 4);

        // Space B is unaffected by Space A's deletions/creations.
        let b2 = reopened
            .create_issue(&space_b.id, "B2", "", IssueStatus::Todo, None)
            .unwrap();
        assert_eq!(b2.number, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issues_position_migration_backfills_per_space_and_status_in_created_at_order() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ti-store-issue-pos-mig-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        let db_path = dir.join("ti.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            // Legacy schema without `position` column.
            conn.execute_batch(
                "CREATE TABLE spaces (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    hidden INTEGER NOT NULL DEFAULT 0,
                    next_issue_number INTEGER NOT NULL DEFAULT 1
                );
                CREATE TABLE issues (
                    id TEXT PRIMARY KEY,
                    space_id TEXT NOT NULL,
                    number INTEGER NOT NULL DEFAULT 0,
                    title TEXT NOT NULL,
                    description TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL DEFAULT 'todo',
                    assigned_bot_id TEXT,
                    image_paths TEXT NOT NULL DEFAULT '[]',
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO spaces (id, name, created_at, hidden, next_issue_number)
                 VALUES ('space-a', 'Space A', '2025-01-01T00:00:00Z', 0, 5),
                        ('space-b', 'Space B', '2025-01-01T00:00:00Z', 0, 3)",
                [],
            )
            .unwrap();
            // Insert out of created_at order across columns and spaces.
            conn.execute(
                "INSERT INTO issues (id, space_id, number, title, status, created_at, updated_at)
                 VALUES ('a-todo-2', 'space-a', 2, 'Todo 2', 'todo', '2025-01-02T00:00:00Z', '2025-01-02T00:00:00Z'),
                        ('a-todo-1', 'space-a', 1, 'Todo 1', 'todo', '2025-01-01T00:00:00Z', '2025-01-05T00:00:00Z'),
                        ('a-todo-3', 'space-a', 3, 'Todo 3', 'todo', '2025-01-03T00:00:00Z', '2025-01-03T00:00:00Z'),
                        ('a-prog-1', 'space-a', 4, 'Prog 1', 'in_progress', '2025-01-04T00:00:00Z', '2025-01-04T00:00:00Z'),
                        ('b-todo-2', 'space-b', 2, 'B Todo 2', 'todo', '2025-01-02T00:00:00Z', '2025-01-02T00:00:00Z'),
                        ('b-todo-1', 'space-b', 1, 'B Todo 1', 'todo', '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        }

        let store = SessionStore::open(&dir).unwrap();
        let a_todo: Vec<_> = store
            .list_issues_in_space("space-a")
            .unwrap()
            .into_iter()
            .filter(|i| i.status == IssueStatus::Todo)
            .collect();
        assert_eq!(
            a_todo.iter().map(|i| (i.id.as_str(), i.position)).collect::<Vec<_>>(),
            vec![("a-todo-1", 0), ("a-todo-2", 1), ("a-todo-3", 2)]
        );

        let a_prog: Vec<_> = store
            .list_issues_in_space("space-a")
            .unwrap()
            .into_iter()
            .filter(|i| i.status == IssueStatus::InProgress)
            .collect();
        assert_eq!(
            a_prog.iter().map(|i| (i.id.as_str(), i.position)).collect::<Vec<_>>(),
            vec![("a-prog-1", 0)]
        );

        let b_todo = store.list_issues_in_space("space-b").unwrap();
        assert_eq!(
            b_todo.iter().map(|i| (i.id.as_str(), i.position)).collect::<Vec<_>>(),
            vec![("b-todo-1", 0), ("b-todo-2", 1)]
        );

        // Creating a new issue appends at max(position) + 1 in its column.
        let a_todo_4 = store
            .create_issue("space-a", "Todo 4", "", IssueStatus::Todo, None)
            .unwrap();
        assert_eq!(a_todo_4.position, 3);

        // Reorder and reopen to confirm migration is strictly idempotent.
        store.reorder_issue("a-todo-3", 0).unwrap();
        drop(store);

        let reopened = SessionStore::open(&dir).unwrap();
        let a_todo_after: Vec<_> = reopened
            .list_issues_in_space("space-a")
            .unwrap()
            .into_iter()
            .filter(|i| i.status == IssueStatus::Todo)
            .collect();
        assert_eq!(
            a_todo_after
                .iter()
                .map(|i| (i.id.as_str(), i.position))
                .collect::<Vec<_>>(),
            vec![
                ("a-todo-3", 0),
                ("a-todo-1", 1),
                ("a-todo-2", 2),
                (a_todo_4.id.as_str(), 3),
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issues_list_ordering_and_within_column_reorder() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ti-store-issue-reorder-{nanos}"));
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Reorder Space").unwrap();

        let a = store
            .create_issue(&space.id, "A", "", IssueStatus::Todo, None)
            .unwrap();
        let b = store
            .create_issue(&space.id, "B", "", IssueStatus::Todo, None)
            .unwrap();
        let c = store
            .create_issue(&space.id, "C", "", IssueStatus::Todo, None)
            .unwrap();
        let d = store
            .create_issue(&space.id, "D", "", IssueStatus::Todo, None)
            .unwrap();

        let listed = store.list_issues_in_space(&space.id).unwrap();
        assert_eq!(
            listed.iter().map(|i| (i.title.as_str(), i.position)).collect::<Vec<_>>(),
            vec![("A", 0), ("B", 1), ("C", 2), ("D", 3)]
        );

        // Move bottom item up to top (position 0).
        let moved_d = store.reorder_issue(&d.id, 0).unwrap();
        assert_eq!(moved_d.position, 0);
        let listed = store.list_issues_in_space(&space.id).unwrap();
        assert_eq!(
            listed.iter().map(|i| (i.title.as_str(), i.position)).collect::<Vec<_>>(),
            vec![("D", 0), ("A", 1), ("B", 2), ("C", 3)]
        );

        // Move top item down to index 2.
        let moved_d2 = store.reorder_issue(&d.id, 2).unwrap();
        assert_eq!(moved_d2.position, 2);
        let listed = store.list_issues_in_space(&space.id).unwrap();
        assert_eq!(
            listed.iter().map(|i| (i.title.as_str(), i.position)).collect::<Vec<_>>(),
            vec![("A", 0), ("B", 1), ("D", 2), ("C", 3)]
        );

        // Out-of-range index clamps cleanly to the bottom.
        let moved_a = store.reorder_issue(&a.id, 999).unwrap();
        assert_eq!(moved_a.position, 3);
        let listed = store.list_issues_in_space(&space.id).unwrap();
        assert_eq!(
            listed.iter().map(|i| (i.title.as_str(), i.position)).collect::<Vec<_>>(),
            vec![("B", 0), ("D", 1), ("C", 2), ("A", 3)]
        );

        // Deleting an issue renormalizes remaining positions contiguously.
        store.delete_issue(&b.id).unwrap();
        let listed = store.list_issues_in_space(&space.id).unwrap();
        assert_eq!(
            listed.iter().map(|i| (i.title.as_str(), i.position)).collect::<Vec<_>>(),
            vec![("D", 0), ("C", 1), ("A", 2)]
        );
        let _ = c;

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issues_cross_column_move_to_position() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ti-store-issue-xcol-{nanos}"));
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Cross Column Space").unwrap();

        let t1 = store
            .create_issue(&space.id, "T1", "", IssueStatus::Todo, None)
            .unwrap();
        let t2 = store
            .create_issue(&space.id, "T2", "", IssueStatus::Todo, None)
            .unwrap();
        let t3 = store
            .create_issue(&space.id, "T3", "", IssueStatus::Todo, None)
            .unwrap();
        let p1 = store
            .create_issue(&space.id, "P1", "", IssueStatus::InProgress, None)
            .unwrap();
        let p2 = store
            .create_issue(&space.id, "P2", "", IssueStatus::InProgress, None)
            .unwrap();

        let col = |st: IssueStatus| -> Vec<(String, i64)> {
            store
                .list_issues_in_space(&space.id)
                .unwrap()
                .into_iter()
                .filter(|i| i.status == st)
                .map(|i| (i.title, i.position))
                .collect()
        };

        // Move T2 into middle (index 1) of InProgress.
        let m = store
            .move_issue_to_position(&t2.id, IssueStatus::InProgress, Some(1))
            .unwrap();
        assert_eq!(m.status, IssueStatus::InProgress);
        assert_eq!(m.position, 1);
        assert_eq!(
            col(IssueStatus::Todo),
            vec![("T1".into(), 0), ("T3".into(), 1)]
        );
        assert_eq!(
            col(IssueStatus::InProgress),
            vec![("P1".into(), 0), ("T2".into(), 1), ("P2".into(), 2)]
        );

        // Move T3 to top (index 0) of InProgress.
        store
            .move_issue_to_position(&t3.id, IssueStatus::InProgress, Some(0))
            .unwrap();
        assert_eq!(col(IssueStatus::Todo), vec![("T1".into(), 0)]);
        assert_eq!(
            col(IssueStatus::InProgress),
            vec![
                ("T3".into(), 0),
                ("P1".into(), 1),
                ("T2".into(), 2),
                ("P2".into(), 3),
            ]
        );

        // Move T1 to bottom (clamped index 99) of InProgress.
        store
            .move_issue_to_position(&t1.id, IssueStatus::InProgress, Some(99))
            .unwrap();
        assert!(col(IssueStatus::Todo).is_empty());
        assert_eq!(
            col(IssueStatus::InProgress),
            vec![
                ("T3".into(), 0),
                ("P1".into(), 1),
                ("T2".into(), 2),
                ("P2".into(), 3),
                ("T1".into(), 4),
            ]
        );

        // Move P2 into empty Done column at index 0.
        let moved_done = store
            .move_issue_to_position(&p2.id, IssueStatus::Done, Some(0))
            .unwrap();
        assert_eq!(moved_done.status, IssueStatus::Done);
        assert_eq!(moved_done.position, 0);
        assert_eq!(col(IssueStatus::Done), vec![("P2".into(), 0)]);
        assert_eq!(
            col(IssueStatus::InProgress),
            vec![
                ("T3".into(), 0),
                ("P1".into(), 1),
                ("T2".into(), 2),
                ("T1".into(), 3),
            ]
        );

        // Move T1 to Done via `move_issue` (appends to bottom).
        store.move_issue(&t1.id, IssueStatus::Done).unwrap();
        assert_eq!(
            col(IssueStatus::Done),
            vec![("P2".into(), 0), ("T1".into(), 1)]
        );
        let _ = p1;

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue_comments_persist_in_chronological_order_and_cleanup_on_delete() {
        let dir = std::env::temp_dir().join(format!("ti_issue_comments_{}", new_id()));
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Comments Space").unwrap();
        let issue = store
            .create_issue(&space.id, "Implement comments", "", IssueStatus::Todo, None)
            .unwrap();
        let other = store
            .create_issue(&space.id, "Other issue", "", IssueStatus::Todo, None)
            .unwrap();

        assert!(store.list_issue_comments(&issue.id).unwrap().is_empty());

        // Empty body rejected.
        assert!(store
            .add_issue_comment(&issue.id, "user", None, "You", "   ")
            .is_err());

        let c1 = store
            .add_issue_comment(&issue.id, "user", None, "You", "First comment")
            .unwrap();
        let c2 = store
            .add_issue_comment(
                &issue.id,
                "bot",
                Some("bot-1"),
                "Space Maintainer",
                "Bot triage note with **Markdown**",
            )
            .unwrap();
        let c3 = store
            .add_issue_comment(
                &issue.id,
                "session",
                Some("sess-1234"),
                "Fix login bug",
                "Implemented in `src/auth.rs`",
            )
            .unwrap();
        let _other_comment = store
            .add_issue_comment(&other.id, "user", None, "You", "Unrelated comment")
            .unwrap();

        let listed = store.list_issue_comments(&issue.id).unwrap();
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0].id, c1.id);
        assert_eq!(listed[0].author_type, "user");
        assert_eq!(listed[0].author_id, None);
        assert_eq!(listed[0].author_name, "You");
        assert_eq!(listed[0].body, "First comment");

        assert_eq!(listed[1].id, c2.id);
        assert_eq!(listed[1].author_type, "bot");
        assert_eq!(listed[1].author_id.as_deref(), Some("bot-1"));
        assert_eq!(listed[1].author_name, "Space Maintainer");

        assert_eq!(listed[2].id, c3.id);
        assert_eq!(listed[2].author_type, "session");
        assert_eq!(listed[2].author_id.as_deref(), Some("sess-1234"));
        assert_eq!(listed[2].author_name, "Fix login bug");

        // Deleting the issue cleans up its comments without touching other issues' comments.
        store.delete_issue(&issue.id).unwrap();
        assert!(store.list_issue_comments(&issue.id).unwrap().is_empty());
        assert_eq!(store.list_issue_comments(&other.id).unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_issue_numbers_only_matches_unambiguous_ti_refs() {
        // Canonical `#<SpaceName>/N`, legacy `<SpaceName>#N` (case-insensitive), and `ti://issue/<SpaceName>/N`.
        assert_eq!(
            extract_issue_numbers(
                "Working on #Ti/50, #ti/7, legacy Ti#49, and ti://issue/Ti/50 plus ti://issue/Ti/12.",
                "Ti"
            ),
            vec![50, 7, 49, 12]
        );

        // Space names with spaces (canonical, legacy, and URL-encoded in ti://).
        assert_eq!(
            extract_issue_numbers(
                "See #My Space/1, My Space#3, and ti://issue/My%20Space/8",
                "My Space"
            ),
            vec![1, 3, 8]
        );

        // Bare `#N`, GitHub PR/issue refs, hex colors, URL anchors, attached identifiers, non-digits, and other spaces MUST NOT match.
        assert!(extract_issue_numbers(
            "PR #49, Closes #18, bare #1, color #123456, #fff, https://example.com/page#12, https://example.com/#Ti/50, foo#Ti/50, ##Ti/50, #Ti/0, #Ti/50abc, #OtherSpace/50, OtherSpace#49, MyTi#49, Ti#49abc, Ti#0, ti://issue/OtherSpace/49",
            "Ti"
        )
        .is_empty());
    }

    #[test]
    fn issue_session_links_autolink_dedupe_isolate_cascade_and_backfill() {
        let dir = std::env::temp_dir().join(format!("ti-issue-links-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir).unwrap();

        // The root space ("Ti"): `Ti#N` / `#Ti/N` references link to its issues.
        let space_a = store.get_space(ROOT_SPACE_ID).unwrap().unwrap();
        let space_b = store.create_space("Other").unwrap();

        let issue_a1 = store
            .create_issue(&space_a.id, "Auth bug", "", IssueStatus::Todo, None)
            .unwrap();
        let issue_a2 = store
            .create_issue(&space_a.id, "Deep jump", "", IssueStatus::Todo, None)
            .unwrap();
        let issue_b1 = store
            .create_issue(&space_b.id, "Other space #1", "", IssueStatus::Todo, None)
            .unwrap();

        // 1. Session creation with `<SpaceName>#N` in title creates a title-level link.
        let sess1 = store
            .create_session_in_space(
                &space_a.id,
                Some("Fix auth (Horsie#1)".to_string()),
                "demo",
                "demo-v1",
            )
            .unwrap();
        let links_a1 = store.list_issue_session_links(&issue_a1.id).unwrap();
        assert_eq!(links_a1.len(), 1);
        assert_eq!(links_a1[0].session_id, sess1.id);
        assert_eq!(links_a1[0].message_id, None);
        assert_eq!(links_a1[0].source_kind, "title");
        assert!(!links_a1[0].is_bot);
        assert!(!links_a1[0].session_archived);

        // 2. Bare `#2` in title/message MUST NOT create a link; non-existent `Horsie#999` MUST NOT.
        let bare_msg = Message::user_text("PR #2 and Closes #1 and Horsie#999");
        store.append_message(&sess1.id, &bare_msg).unwrap();
        assert!(store.list_issue_session_links(&issue_a2.id).unwrap().is_empty());
        assert_eq!(store.list_issue_session_links(&issue_a1.id).unwrap().len(), 1);

        // 3. `update_session_title` links newly referenced issue and deduplicates existing title link.
        store
            .update_session_title(&sess1.id, "Fix Horsie#1 and Horsie#2")
            .unwrap();
        assert_eq!(store.list_issue_session_links(&issue_a1.id).unwrap().len(), 1);
        let links_a2 = store.list_issue_session_links(&issue_a2.id).unwrap();
        assert_eq!(links_a2.len(), 1);
        assert_eq!(links_a2[0].source_kind, "title");

        // 4. `append_message` with `Horsie#2` and `horsie://issue/Horsie/2` creates 1 deduplicated message link.
        let msg = Message::user_text("Investigating Horsie#2 via horsie://issue/Horsie/2 right now.");
        store.append_message(&sess1.id, &msg).unwrap();
        let links_a2 = store.list_issue_session_links(&issue_a2.id).unwrap();
        assert_eq!(links_a2.len(), 2);
        let msg_link = links_a2.iter().find(|l| l.message_id.is_some()).unwrap();
        assert_eq!(msg_link.message_id.as_deref(), Some(msg.id.as_str()));
        assert_eq!(msg_link.source_kind, "message");
        assert!(msg_link
            .snippet
            .as_deref()
            .unwrap_or("")
            .contains("Horsie#2"));

        // 5. Cross-space linking: explicit `<SpaceName>#N` in Space B cleanly links to Space A's issue,
        //    and explicit `link_issue_to_session` across spaces succeeds!
        let sess_b = store
            .create_session_in_space(
                &space_b.id,
                Some("Mentions Horsie#1".to_string()),
                "demo",
                "demo-v1",
            )
            .unwrap();
        assert!(store.list_issue_session_links(&issue_b1.id).unwrap().is_empty());
        assert_eq!(store.list_issue_session_links(&issue_a1.id).unwrap().len(), 2);
        assert!(
            store
                .list_issue_session_links(&issue_a1.id)
                .unwrap()
                .iter()
                .any(|l| l.session_id == sess_b.id && l.source_kind == "title")
        );

        // Cross-space explicit link via `link_issue_to_session` is allowed.
        assert!(store
            .link_issue_to_session(
                &issue_a2.id,
                &sess_b.id,
                None,
                "send_to_bot",
                Some("Cross-space")
            )
            .unwrap());
        assert!(
            store
                .list_issue_session_links(&issue_a2.id)
                .unwrap()
                .iter()
                .any(|l| l.session_id == sess_b.id)
        );

        // 6. Explicit `link_issue_to_session` (e.g. Send to Space Bot) + `is_bot` flag.
        // The root space's maintainer is the Ti bot.
        let bot = store.ensure_space_bot(&space_a.id, ThinkingLevel::Off).unwrap();
        assert!(store
            .link_issue_to_session(&issue_a2.id, &bot.session_id, None, "send_to_bot", Some("Deep jump"))
            .unwrap());
        // Duplicate returns false.
        assert!(!store
            .link_issue_to_session(&issue_a2.id, &bot.session_id, None, "send_to_bot", Some("Deep jump"))
            .unwrap());
        let links_a2 = store.list_issue_session_links(&issue_a2.id).unwrap();
        let bot_link = links_a2.iter().find(|l| l.session_id == bot.session_id).unwrap();
        assert!(bot_link.is_bot);
        assert_eq!(bot_link.source_kind, "send_to_bot");

        // 7. Archiving session reflects live `session_archived == true`.
        store.archive_session(&sess1.id).unwrap();
        let links_a1 = store.list_issue_session_links(&issue_a1.id).unwrap();
        assert!(
            links_a1
                .iter()
                .find(|l| l.session_id == sess1.id)
                .unwrap()
                .session_archived
        );

        // 8. Backfill is idempotent, restores missing links from titles + JSONL,
        //    and also links pre-#49 historical session titles ending in `(#N)` when `N` exists.
        let legacy_sess = store
            .create_session_in_space(
                &space_a.id,
                Some("Legacy auth fix (#1)".to_string()),
                "demo",
                "demo-v1",
            )
            .unwrap();
        let legacy_nonexistent = store
            .create_session_in_space(
                &space_a.id,
                Some("Legacy nonexistent (#999)".to_string()),
                "demo",
                "demo-v1",
            )
            .unwrap();
        // Live create_session_in_space must NOT link bare `(#1)`.
        assert!(
            !store
                .list_issue_session_links(&issue_a1.id)
                .unwrap()
                .iter()
                .any(|l| l.session_id == legacy_sess.id)
        );
        {
            let conn = store.db.lock().unwrap();
            conn.execute("DELETE FROM issue_session_links", []).unwrap();
        }
        assert!(store.list_issue_session_links(&issue_a2.id).unwrap().is_empty());
        let inserted_first = store.backfill_issue_session_links().unwrap();
        assert_eq!(inserted_first, 5); // sess1 title->a1, sess1 title->a2, sess1 msg->a2, sess_b title->a1, legacy_sess title->a1
        let inserted_second = store.backfill_issue_session_links().unwrap();
        assert_eq!(inserted_second, 0);
        assert!(
            store
                .list_issue_session_links(&issue_a1.id)
                .unwrap()
                .iter()
                .any(|l| l.session_id == sess_b.id && l.source_kind == "title")
        );
        assert!(
            store
                .list_issue_session_links(&issue_a1.id)
                .unwrap()
                .iter()
                .any(|l| l.session_id == legacy_sess.id && l.source_kind == "title")
        );
        assert!(
            !store
                .list_issue_session_links(&issue_a1.id)
                .unwrap()
                .iter()
                .any(|l| l.session_id == legacy_nonexistent.id)
        );
        // Trailing `(#1)` in Space B links ONLY to Space B's `#1`, NOT Space A's `#1`.
        let legacy_b = store
            .create_session_in_space(
                &space_b.id,
                Some("Legacy Space B task (#1)".to_string()),
                "demo",
                "demo-v1",
            )
            .unwrap();
        assert_eq!(store.backfill_issue_session_links().unwrap(), 1);
        assert!(
            store
                .list_issue_session_links(&issue_b1.id)
                .unwrap()
                .iter()
                .any(|l| l.session_id == legacy_b.id)
        );
        assert!(
            !store
                .list_issue_session_links(&issue_a1.id)
                .unwrap()
                .iter()
                .any(|l| l.session_id == legacy_b.id)
        );

        // 9. Cascade cleanup on `delete_session` and `delete_issue`.
        store.delete_issue(&issue_a1.id).unwrap();
        assert!(store.list_issue_session_links(&issue_a1.id).unwrap().is_empty());
        store.delete_session(&sess1.id).unwrap();
        assert!(store.list_issue_session_links(&issue_a2.id).unwrap().is_empty());

        let _ = sess_b;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue_session_links_chronological_order_full_message_and_backfill_upgrade() {
        let dir = std::env::temp_dir().join(format!("ti-issue-links-chrono-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir).unwrap();

        let space = store.get_space(ROOT_SPACE_ID).unwrap().unwrap();
        let issue = store
            .create_issue(&space.id, "Chronological audit", "", IssueStatus::Todo, None)
            .unwrap();

        let sess_a = store
            .create_session_in_space(
                &space.id,
                Some("Session A".to_string()),
                "demo",
                "demo-v1",
            )
            .unwrap();
        let sess_b = store
            .create_session_in_space(
                &space.id,
                Some("Session B".to_string()),
                "demo",
                "demo-v1",
            )
            .unwrap();

        let t1 = DateTime::parse_from_rfc3339("2025-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t2 = DateTime::parse_from_rfc3339("2025-01-01T10:05:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t3 = DateTime::parse_from_rfc3339("2025-01-01T10:10:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let long_body = format!(
            "## Audit entry for Horsie#1\n\n{}\n\n```rust\nfn audit() {{ println!(\"done\"); }}\n```\n\nFinal tail line preserved intact.",
            "Detailed investigation notes for the issue. ".repeat(15)
        );
        assert!(long_body.chars().count() > 500);

        let mut msg_a1 = Message::user_text("First mention of Horsie#1 from Session A");
        msg_a1.created_at = t1;
        let mut msg_b1 = Message::user_text(format!("  {}  \n", long_body));
        msg_b1.created_at = t2;
        let mut msg_a2 = Message::user_text("Follow-up on Horsie#1 from Session A");
        msg_a2.created_at = t3;

        // Append out-of-order to verify SQL chronological sorting (created_at ASC).
        store.append_message(&sess_a.id, &msg_a2).unwrap();
        store.append_message(&sess_b.id, &msg_b1).unwrap();
        store.append_message(&sess_a.id, &msg_a1).unwrap();

        let links = store.list_issue_session_links(&issue.id).unwrap();
        assert_eq!(links.len(), 3);
        assert_eq!(links[0].session_id, sess_a.id);
        assert_eq!(links[0].message_id.as_deref(), Some(msg_a1.id.as_str()));
        assert_eq!(links[1].session_id, sess_b.id);
        assert_eq!(links[1].message_id.as_deref(), Some(msg_b1.id.as_str()));
        assert_eq!(links[2].session_id, sess_a.id);
        assert_eq!(links[2].message_id.as_deref(), Some(msg_a2.id.as_str()));

        // Full trimmed untruncated message is stored verbatim.
        assert_eq!(links[1].snippet.as_deref(), Some(long_body.as_str()));

        // Simulate a legacy truncated snippet from Ti#49 and verify backfill upgrades it in place.
        {
            let conn = store.db.lock().unwrap();
            conn.execute(
                "UPDATE issue_session_links SET snippet = ?1 WHERE message_id = ?2",
                params!["## Audit entry for Ti#1…", &msg_b1.id],
            )
            .unwrap();
        }
        let upgraded = store.backfill_issue_session_links().unwrap();
        assert_eq!(upgraded, 1);

        let links_after = store.list_issue_session_links(&issue.id).unwrap();
        assert_eq!(links_after[1].snippet.as_deref(), Some(long_body.as_str()));

        // Second backfill run must be a no-op (strictly idempotent).
        assert_eq!(store.backfill_issue_session_links().unwrap(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_target_persistence_and_legacy_migration() {
        let dir = std::env::temp_dir().join(format!("ti-target-test-{}", new_id()));
        let store = SessionStore::open(&dir).expect("open store");
        let space = store.create_space("TargetSpace").expect("create space");

        // 1. Session with ClaudeCode target
        let cc_target = AgentTarget::claude_code(Some("sonnet".to_string()));
        let sess = store
            .create_session_with_target(
                &space.id,
                Some("CC Session".to_string()),
                cc_target.clone(),
            )
            .expect("create cc session");
        assert_eq!(sess.target, cc_target);
        assert_eq!(sess.provider_id, "claude_code");
        assert_eq!(sess.model_id, "sonnet");

        // Reload and verify target + external_session_id
        store
            .set_session_external_id(&sess.id, Some("ext-cc-123"))
            .expect("set external id");
        let reloaded = store.get_session(&sess.id).unwrap().unwrap();
        assert_eq!(reloaded.target, cc_target);
        assert_eq!(reloaded.external_session_id.as_deref(), Some("ext-cc-123"));

        // Changing model within the same runtime preserves external_session_id
        store
            .set_session_target(&sess.id, &AgentTarget::claude_code(Some("opus".to_string())))
            .expect("update model on same runtime");
        let reloaded_same_rt = store.get_session(&sess.id).unwrap().unwrap();
        assert_eq!(
            reloaded_same_rt.external_session_id.as_deref(),
            Some("ext-cc-123")
        );

        // Switching to a different runtime clears external_session_id
        let pi_target = AgentTarget::pi(Some("pi-fast".to_string()));
        store
            .set_session_target(&sess.id, &pi_target)
            .expect("set pi target");
        let reloaded_pi = store.get_session(&sess.id).unwrap().unwrap();
        assert_eq!(reloaded_pi.target, pi_target);
        assert_eq!(reloaded_pi.provider_id, "pi");
        assert_eq!(reloaded_pi.model_id, "pi-fast");
        assert_eq!(reloaded_pi.external_session_id, None);

        // 2. Simulate legacy row with NULL target_json -> falls back to Native(provider_id, model_id)
        let legacy_sess = store
            .create_session_in_space(
                &space.id,
                Some("Legacy".to_string()),
                "vertex",
                "gemini-2.5-pro",
            )
            .expect("create legacy session");
        {
            let conn = store.db.lock().unwrap();
            conn.execute(
                "UPDATE sessions SET target_json = NULL WHERE id = ?1",
                params![&legacy_sess.id],
            )
            .unwrap();
        }
        let migrated = store.get_session(&legacy_sess.id).unwrap().unwrap();
        assert_eq!(
            migrated.target,
            AgentTarget::native("vertex", "gemini-2.5-pro")
        );

        // 3. Bot with external target & update
        let mut bot = store
            .create_bot(
                &space.id,
                "External Bot",
                "🤖",
                "Be helpful",
                Some(AgentTarget::claude_code(Some("opus".to_string()))),
                ThinkingLevel::Medium,
            )
            .expect("create bot with target");
        assert_eq!(
            bot.target,
            Some(AgentTarget::claude_code(Some("opus".to_string())))
        );
        let loaded_bot = store.get_bot(&bot.id).unwrap().unwrap();
        assert_eq!(
            loaded_bot.target,
            Some(AgentTarget::claude_code(Some("opus".to_string())))
        );

        store
            .set_session_external_id(&bot.session_id, Some("cc-bot-sess-1"))
            .expect("set bot external id");
        bot.target = Some(AgentTarget::agy(Some("gemini-4-neon-high".to_string())));
        store.update_bot(&bot).expect("update bot to agy");
        let updated_bot = store.get_bot(&bot.id).unwrap().unwrap();
        assert_eq!(
            updated_bot.target,
            Some(AgentTarget::agy(Some("gemini-4-neon-high".to_string())))
        );
        let backing = store.get_session(&bot.session_id).unwrap().unwrap();
        assert_eq!(
            backing.target,
            AgentTarget::agy(Some("gemini-4-neon-high".to_string()))
        );
        assert_eq!(backing.external_session_id, None);

        bot.target = Some(AgentTarget::pi(None));
        store.update_bot(&bot).expect("update bot target");
        let updated_bot = store.get_bot(&bot.id).unwrap().unwrap();
        assert_eq!(updated_bot.target, Some(AgentTarget::pi(None)));
        let backing = store.get_session(&bot.session_id).unwrap().unwrap();
        assert_eq!(backing.target, AgentTarget::pi(None));

        // Following the defaults persists as no target and keeps the last resolved session target.
        bot.target = None;
        store.update_bot(&bot).expect("clear bot target");
        assert_eq!(store.get_bot(&bot.id).unwrap().unwrap().target, None);
        let backing = store.get_session(&bot.session_id).unwrap().unwrap();
        assert_eq!(backing.target, AgentTarget::pi(None));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_messages_mode_isolation_and_user_priority() {
        let dir = std::env::temp_dir().join(format!(
            "ti-pending-mode-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let store = SessionStore::open(&dir).expect("open store");
        let space = store.create_space("Work").expect("create space");
        let sess = store
            .create_session_in_space(&space.id, Some("Session".to_string()), "anthropic", "claude")
            .expect("create session");

        let wake1 = Message::user_text("[Bot Inbox Urgent Wake-Up: 1 notification]\n1. wake1");
        let user1 = Message::user_text("real user message 1");
        let wake2 = Message::user_text("[Bot Inbox Urgent Wake-Up: 1 notification]\n2. wake2");
        let user2 = Message::user_text("real user message 2");

        store
            .enqueue_pending_message_with_mode(&sess.id, &wake1, true)
            .unwrap();
        store
            .enqueue_pending_message_with_mode(&sess.id, &user1, false)
            .unwrap();
        store
            .enqueue_pending_message_with_mode(&sess.id, &wake2, true)
            .unwrap();
        store
            .enqueue_pending_message_with_mode(&sess.id, &user2, false)
            .unwrap();

        // While a wake-up turn (unattended = true) is running and interactive user messages are
        // queued, draining for unattended returns nothing so the wake-up finishes ASAP.
        assert!(
            store
                .drain_pending_messages_for_mode(&sess.id, true)
                .unwrap()
                .is_empty()
        );

        // Draining for interactive (unattended = false) returns only user messages in FIFO order,
        // leaving wake-ups untouched in the queue.
        let drained_user = store
            .drain_pending_messages_for_mode(&sess.id, false)
            .unwrap();
        assert_eq!(drained_user.len(), 2);
        assert_eq!(drained_user[0].id, user1.id);
        assert_eq!(drained_user[1].id, user2.id);

        // Now no interactive messages remain, so draining for unattended returns the two wake-ups.
        let drained_wake = store
            .drain_pending_messages_for_mode(&sess.id, true)
            .unwrap();
        assert_eq!(drained_wake.len(), 2);
        assert_eq!(drained_wake[0].id, wake1.id);
        assert_eq!(drained_wake[1].id, wake2.id);

        // Priority ordering in pop_next_pending_message_with_mode: user messages run before
        // earlier-queued wake-ups, preserving FIFO within each class.
        store
            .enqueue_pending_message_with_mode(&sess.id, &wake1, true)
            .unwrap();
        store
            .enqueue_pending_message_with_mode(&sess.id, &user1, false)
            .unwrap();
        store
            .enqueue_pending_message_with_mode(&sess.id, &user2, false)
            .unwrap();

        let (p1, u1) = store
            .pop_next_pending_message_with_mode(&sess.id)
            .unwrap()
            .unwrap();
        assert_eq!(p1.id, user1.id);
        assert!(!u1);
        let (p2, u2) = store
            .pop_next_pending_message_with_mode(&sess.id)
            .unwrap()
            .unwrap();
        assert_eq!(p2.id, user2.id);
        assert!(!u2);
        let (p3, u3) = store
            .pop_next_pending_message_with_mode(&sess.id)
            .unwrap()
            .unwrap();
        assert_eq!(p3.id, wake1.id);
        assert!(u3);
        assert!(
            store
                .pop_next_pending_message_with_mode(&sess.id)
                .unwrap()
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue_labels_crud_assignment_and_filtering() {
        let dir = std::env::temp_dir().join(format!("ti-issue-labels-{}", new_id()));
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("LabelSpace").unwrap();

        // Migration is recorded and idempotent on re-open.
        assert!(store.migration_applied(ISSUE_LABELS_MIGRATION));
        drop(store);
        let store = SessionStore::open(&dir).unwrap();
        assert!(store.migration_applied(ISSUE_LABELS_MIGRATION));

        // Create labels (explicit color + auto color).
        let bug = store
            .create_issue_label(&space.id, "  bug ", Some("#D73A4A"), Some("Defect"))
            .unwrap();
        assert_eq!(bug.name, "bug");
        assert_eq!(bug.color, "#d73a4a");
        assert_eq!(bug.description, "Defect");

        let ios = store
            .create_issue_label(&space.id, "iOS", None, None)
            .unwrap();
        assert_eq!(ios.color, horsie_core::default_issue_label_color("iOS"));

        // Validation & conflicts.
        assert!(matches!(
            store.create_issue_label(&space.id, "BUG", None, None),
            Err(IssueLabelError::Conflict(_))
        ));
        assert!(matches!(
            store.create_issue_label(&space.id, "a,b", None, None),
            Err(IssueLabelError::Invalid(_))
        ));
        assert!(matches!(
            store.create_issue_label(&space.id, "ok", Some("not-a-color"), None),
            Err(IssueLabelError::Invalid(_))
        ));
        assert!(matches!(
            store.create_issue_label("missing-space", "ok", None, None),
            Err(IssueLabelError::NotFound(_))
        ));

        // Sorted case-insensitively.
        let alpha = store
            .create_issue_label(&space.id, "Alpha", Some("0aF"), None)
            .unwrap();
        assert_eq!(alpha.color, "#00aaff");
        let names: Vec<String> = store
            .list_issue_labels(&space.id)
            .unwrap()
            .into_iter()
            .map(|l| l.name)
            .collect();
        assert_eq!(names, vec!["Alpha", "bug", "iOS"]);

        // Update label (and conflict check).
        let updated_alpha = store
            .update_issue_label(&alpha.id, Some("ux"), Some("#112233"), Some("User experience"))
            .unwrap();
        assert_eq!(updated_alpha.name, "ux");
        assert_eq!(updated_alpha.color, "#112233");
        assert_eq!(updated_alpha.description, "User experience");
        assert!(matches!(
            store.update_issue_label(&alpha.id, Some("BUG"), None, None),
            Err(IssueLabelError::Conflict(_))
        ));

        // Create issues and assign labels (including auto-creating "server").
        let i1 = store
            .create_issue(&space.id, "Crash on login", "iOS app crashes", IssueStatus::Todo, None)
            .unwrap();
        let i2 = store
            .create_issue(&space.id, "API timeout", "Server hangs", IssueStatus::Review, None)
            .unwrap();
        let i3 = store
            .create_issue(&space.id, "Cleanup", "Done work", IssueStatus::Done, None)
            .unwrap();

        let i1 = store
            .set_issue_labels(&i1.id, &["BUG".into(), "ios".into(), "bug".into()])
            .unwrap();
        assert_eq!(i1.label_names(), vec!["bug", "iOS"]);
        let i1_updated_at = i1.updated_at;

        // Setting the same labels again is a no-op (does not bump updated_at).
        let i1_again = store
            .set_issue_labels(&i1.id, &["iOS".into(), "bug".into()])
            .unwrap();
        assert_eq!(i1_again.updated_at, i1_updated_at);

        // Auto-create "server" via set_issue_labels.
        let i2 = store
            .set_issue_labels(&i2.id, &["bug".into(), "server".into()])
            .unwrap();
        assert_eq!(i2.label_names(), vec!["bug", "server"]);
        let server_label = store
            .list_issue_labels(&space.id)
            .unwrap()
            .into_iter()
            .find(|l| l.name == "server")
            .expect("auto-created server label");
        assert_eq!(server_label.color, horsie_core::default_issue_label_color("server"));

        // edit_issue_labels adds and removes case-insensitively.
        let i2 = store
            .edit_issue_labels(&i2.id, &["UX".into()], &["SERVER".into()])
            .unwrap();
        assert_eq!(i2.label_names(), vec!["bug", "ux"]);

        // Read paths hydrate labels.
        assert_eq!(
            store.get_issue(&i1.id).unwrap().unwrap().label_names(),
            vec!["bug", "iOS"]
        );
        assert_eq!(
            store
                .get_issue_by_number(&space.id, i1.number)
                .unwrap()
                .unwrap()
                .label_names(),
            vec!["bug", "iOS"]
        );
        let listed = store.list_issues_in_space(&space.id).unwrap();
        assert_eq!(listed.len(), 3);
        assert_eq!(
            listed.iter().find(|i| i.id == i1.id).unwrap().label_names(),
            vec!["bug", "iOS"]
        );
        assert_eq!(
            listed.iter().find(|i| i.id == i3.id).unwrap().label_names(),
            Vec::<String>::new()
        );

        // Filtering by labels (any / all), multi-status, and query.
        let f_any = horsie_core::IssueFilter {
            labels: vec!["ios".into(), "ux".into()],
            label_match: horsie_core::LabelMatch::Any,
            ..Default::default()
        };
        let ids: Vec<String> = store
            .list_issues_filtered(&space.id, &f_any)
            .unwrap()
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, vec![i1.id.clone(), i2.id.clone()]);

        let f_all = horsie_core::IssueFilter {
            labels: vec!["bug".into(), "ux".into()],
            label_match: horsie_core::LabelMatch::All,
            ..Default::default()
        };
        let ids: Vec<String> = store
            .list_issues_filtered(&space.id, &f_all)
            .unwrap()
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, vec![i2.id.clone()]);

        let f_status_query = horsie_core::IssueFilter {
            statuses: vec![IssueStatus::Todo, IssueStatus::Review],
            query: Some("timeout".into()),
            ..Default::default()
        };
        let ids: Vec<String> = store
            .list_issues_filtered(&space.id, &f_status_query)
            .unwrap()
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, vec![i2.id.clone()]);

        // Deleting a label returns affected issues and detaches it from them.
        let affected = store.delete_issue_label(&bug.id).unwrap();
        assert_eq!(affected.len(), 2);
        assert!(affected.contains(&i1.id));
        assert!(affected.contains(&i2.id));
        assert_eq!(
            store.get_issue(&i1.id).unwrap().unwrap().label_names(),
            vec!["iOS"]
        );
        assert_eq!(
            store.get_issue(&i2.id).unwrap().unwrap().label_names(),
            vec!["ux"]
        );

        // Deleting an issue cleans up its assignments; deleting space cleans up labels.
        store.delete_issue(&i1.id).unwrap();
        assert!(store.issue_ids_with_label(&ios.id).unwrap().is_empty());
        store.delete_space(&space.id).unwrap();
        assert!(store.list_issue_labels(&space.id).unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn space_tags_migration_and_crud() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ti-store-space-tags-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("ti.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE spaces (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    default_target_json TEXT,
                    default_thinking_level TEXT,
                    hidden INTEGER NOT NULL DEFAULT 0,
                    computer_control_enabled INTEGER NOT NULL DEFAULT 0,
                    computer_control_allowed_apps TEXT NOT NULL DEFAULT '[]'
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO spaces (id, name, created_at, hidden) VALUES ('legacy-tags', 'Legacy', ?1, 0)",
                params![Utc::now().to_rfc3339()],
            )
            .unwrap();
        }

        // Idempotent migration defaults tags_json to '[]'.
        let store = SessionStore::open(&dir).unwrap();
        let legacy = store.get_space("legacy-tags").unwrap().unwrap();
        assert!(legacy.tags.is_empty());

        let space = store.create_space("Tagged Space").unwrap();
        assert!(space.tags.is_empty());

        // Root space tags are editable too and never block listing.
        let root = store
            .set_space_tags(ROOT_SPACE_ID, &[" System ".into(), "SYSTEM".into()])
            .unwrap();
        assert_eq!(root.tags, vec!["system"]);

        // Normalization & dedup on write.
        let updated = store
            .set_space_tags(
                &space.id,
                &["  Work ".into(), "iOS  App".into(), "WORK".into()],
            )
            .unwrap();
        assert_eq!(updated.tags, vec!["work", "ios app"]);

        // Invalid tags fail cleanly without overwriting existing tags.
        assert!(store.set_space_tags(&space.id, &["   ".into()]).is_err());
        assert_eq!(
            store.get_space(&space.id).unwrap().unwrap().tags,
            vec!["work", "ios app"]
        );

        drop(store);

        // Persists across reopen in both get_space and list_spaces.
        let reopened = SessionStore::open(&dir).unwrap();
        let fetched = reopened.get_space(&space.id).unwrap().unwrap();
        assert_eq!(fetched.tags, vec!["work", "ios app"]);
        assert_eq!(
            reopened
                .list_spaces()
                .unwrap()
                .into_iter()
                .find(|s| s.id == space.id)
                .unwrap()
                .tags,
            vec!["work", "ios app"]
        );

        // Empty slice clears tags.
        let cleared = reopened.set_space_tags(&space.id, &[]).unwrap();
        assert!(cleared.tags.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notification_devices_migration_and_crud() {
        let dir = std::env::temp_dir().join(format!("ti-notif-dev-{}", horsie_core::new_id()));
        let store = SessionStore::open(&dir).unwrap();
        assert!(store.migration_applied(NOTIFICATION_DEVICES_MIGRATION));

        // Re-opening is idempotent.
        drop(store);
        let store = SessionStore::open(&dir).unwrap();
        assert!(store.migration_applied(NOTIFICATION_DEVICES_MIGRATION));
        assert!(store.list_notification_devices().unwrap().is_empty());

        // Register a device.
        let dev = store
            .upsert_notification_device(
                "apns-token-1234567890abcdef",
                "ios",
                "com.blossomstack.ti",
                Some("My iPhone"),
            )
            .unwrap();
        assert_eq!(dev.token, "apns-token-1234567890abcdef");
        assert_eq!(dev.platform, "ios");
        assert_eq!(dev.app_id, "com.blossomstack.ti");
        assert_eq!(dev.label.as_deref(), Some("My iPhone"));

        // Debug output must mask the raw token.
        let debug_str = format!("{dev:?}");
        assert!(
            !debug_str.contains("apns-token-1234567890abcdef"),
            "Debug output must not leak raw device token: {debug_str}"
        );
        assert!(debug_str.contains("apns...cdef"));

        // Upsert same token updates metadata while preserving id.
        let updated = store
            .upsert_notification_device(
                "apns-token-1234567890abcdef",
                "macos",
                "com.blossomstack.ti.mac",
                Some("Work Mac"),
            )
            .unwrap();
        assert_eq!(updated.id, dev.id);
        assert_eq!(updated.platform, "macos");
        assert_eq!(updated.app_id, "com.blossomstack.ti.mac");
        assert_eq!(updated.label.as_deref(), Some("Work Mac"));
        assert_eq!(store.list_notification_devices().unwrap().len(), 1);

        // Validation errors.
        assert!(
            store
                .upsert_notification_device("", "ios", "com.example", None)
                .is_err()
        );
        assert!(
            store
                .upsert_notification_device("tok-2", "android", "com.example", None)
                .is_err()
        );
        assert!(
            store
                .upsert_notification_device("tok-2", "ios", "  ", None)
                .is_err()
        );

        // Delete existing and non-existing tokens.
        assert!(
            store
                .delete_notification_device("apns-token-1234567890abcdef")
                .unwrap()
        );
        assert!(
            !store
                .delete_notification_device("apns-token-1234567890abcdef")
                .unwrap()
        );
        assert!(store.list_notification_devices().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_settings_fresh_db_and_crud() {
        let dir = std::env::temp_dir().join(format!("ti-srv-settings-fresh-{}", horsie_core::new_id()));
        let store = SessionStore::open(&dir).unwrap();
        assert!(store.migration_applied(SERVER_SETTINGS_SCHEMA_MIGRATION));
        assert!(store.migration_applied(SERVER_SETTINGS_IMPORT_MIGRATION));
        assert_eq!(store.get_server_setting(SERVER_SETTINGS_KEY).unwrap(), None);
        assert!(!dir.join("settings.json").exists());

        store
            .set_server_setting(SERVER_SETTINGS_KEY, r#"{"theme":"light"}"#)
            .unwrap();
        assert_eq!(
            store.get_server_setting(SERVER_SETTINGS_KEY).unwrap().as_deref(),
            Some(r#"{"theme":"light"}"#)
        );

        // Overwrite updates in place; persists across reopen without creating settings.json.
        store
            .set_server_setting(SERVER_SETTINGS_KEY, r#"{"theme":"dark","archive_retention_days":14}"#)
            .unwrap();
        drop(store);

        let reopened = SessionStore::open(&dir).unwrap();
        assert_eq!(
            reopened.get_server_setting(SERVER_SETTINGS_KEY).unwrap().as_deref(),
            Some(r#"{"theme":"dark","archive_retention_days":14}"#)
        );
        assert!(!dir.join("settings.json").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fleet_maintainer_instructions_crud_reopen_and_size_cap() {
        let dir = std::env::temp_dir().join(format!(
            "horsie-fleet-inst-{}",
            horsie_core::new_id()
        ));
        let store = SessionStore::open(&dir).unwrap();
        assert_eq!(store.get_fleet_maintainer_instructions().unwrap(), "");

        let rule_md = "# Fleet Rules\n- Be autonomous.\n- Protect secrets.";
        store.set_fleet_maintainer_instructions(rule_md).unwrap();
        assert_eq!(store.get_fleet_maintainer_instructions().unwrap(), rule_md);

        // Overwrite with empty string clears it.
        store.set_fleet_maintainer_instructions("").unwrap();
        assert_eq!(store.get_fleet_maintainer_instructions().unwrap(), "");

        // Persist across DB reopen.
        let updated = "Always use structured pages for decision briefs.";
        store.set_fleet_maintainer_instructions(updated).unwrap();
        drop(store);

        let reopened = SessionStore::open(&dir).unwrap();
        assert_eq!(reopened.get_fleet_maintainer_instructions().unwrap(), updated);

        // Reject payload exceeding 64 KiB cap without clobbering saved value.
        let too_large = "x".repeat(MAX_FLEET_MAINTAINER_INSTRUCTIONS_BYTES + 1);
        assert!(reopened.set_fleet_maintainer_instructions(&too_large).is_err());
        assert_eq!(reopened.get_fleet_maintainer_instructions().unwrap(), updated);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn root_bot_autonomy_store_crud_reopen_and_fail_closed() {
        let dir = std::env::temp_dir().join(format!(
            "horsie-root-autonomy-store-{}",
            horsie_core::new_id()
        ));
        let store = SessionStore::open(&dir).unwrap();
        assert_eq!(store.get_root_bot_autonomy().unwrap(), RootBotAutonomy::Confirm);

        store.set_root_bot_autonomy(RootBotAutonomy::Full).unwrap();
        assert_eq!(store.get_root_bot_autonomy().unwrap(), RootBotAutonomy::Full);
        assert_eq!(
            store
                .get_server_setting(ROOT_BOT_AUTONOMY_KEY)
                .unwrap()
                .as_deref(),
            Some("\"full\"")
        );
        drop(store);

        let reopened = SessionStore::open(&dir).unwrap();
        assert_eq!(
            reopened.get_root_bot_autonomy().unwrap(),
            RootBotAutonomy::Full
        );

        // Fail-closed to Confirm if the stored row is corrupted/unknown.
        reopened
            .set_server_setting(ROOT_BOT_AUTONOMY_KEY, "\"invalid_value\"")
            .unwrap();
        assert_eq!(
            reopened.get_root_bot_autonomy().unwrap(),
            RootBotAutonomy::Confirm
        );

        reopened
            .set_root_bot_autonomy(RootBotAutonomy::Confirm)
            .unwrap();
        assert_eq!(
            reopened.get_root_bot_autonomy().unwrap(),
            RootBotAutonomy::Confirm
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_settings_one_time_migration_from_json_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("ti-srv-settings-mig-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let legacy_path = dir.join("settings.json");
        let legacy_json = r#"{"theme":"light","archive_retention_days":7}"#;
        std::fs::write(&legacy_path, legacy_json).unwrap();

        let store = SessionStore::open(&dir).unwrap();
        assert!(store.migration_applied(SERVER_SETTINGS_IMPORT_MIGRATION));
        assert_eq!(
            store.get_server_setting(SERVER_SETTINGS_KEY).unwrap().as_deref(),
            Some(legacy_json)
        );
        // Legacy file must remain untouched on disk as backup.
        assert_eq!(std::fs::read_to_string(&legacy_path).unwrap(), legacy_json);

        // Update settings in SQLite; reopening must NOT re-import stale settings.json.
        let updated_json = r#"{"theme":"dark","archive_retention_days":21}"#;
        store
            .set_server_setting(SERVER_SETTINGS_KEY, updated_json)
            .unwrap();
        drop(store);

        let reopened = SessionStore::open(&dir).unwrap();
        assert_eq!(
            reopened.get_server_setting(SERVER_SETTINGS_KEY).unwrap().as_deref(),
            Some(updated_json)
        );
        // Backup file is still untouched.
        assert_eq!(std::fs::read_to_string(&legacy_path).unwrap(), legacy_json);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_settings_migration_skips_invalid_json_and_preserves_file() {
        let dir = std::env::temp_dir().join(format!("ti-srv-settings-bad-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let legacy_path = dir.join("settings.json");
        std::fs::write(&legacy_path, "{not valid json").unwrap();

        let store = SessionStore::open(&dir).unwrap();
        assert!(store.migration_applied(SERVER_SETTINGS_IMPORT_MIGRATION));
        assert_eq!(store.get_server_setting(SERVER_SETTINGS_KEY).unwrap(), None);
        assert_eq!(
            std::fs::read_to_string(&legacy_path).unwrap(),
            "{not valid json"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_memory_path_rejects_traversal_absolute_null_control_and_overlong() {
        assert_eq!(normalize_memory_path("index.md").unwrap(), "index.md");
        assert_eq!(
            normalize_memory_path("retros/2026-12-27.md").unwrap(),
            "retros/2026-12-27.md"
        );
        assert_eq!(
            normalize_memory_path("a/b/c/notes.md").unwrap(),
            "a/b/c/notes.md"
        );

        let overlong = format!("{}.md", "a".repeat(255));
        for bad in [
            "",
            "../foo.md",
            "a/../b.md",
            "./index.md",
            "a/./b.md",
            "/etc/passwd",
            "foo/",
            "a//b.md",
            r"a\b.md",
            "foo\0bar.md",
            "foo\nbar.md",
            "foo\tbar.md",
            "   ",
            "a/ /b.md",
            &overlong,
        ] {
            assert!(
                normalize_memory_path(bad).is_err(),
                "expected invalid memory path to be rejected: {bad:?}"
            );
        }
    }

    #[test]
    fn agent_memory_files_v1_migrates_nested_disk_files_idempotently_and_leaves_backup() {
        let dir = std::env::temp_dir().join(format!("ti-mem-mig-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();

        let (space_id, bot_id, space_mem_dir, bot_mem_dir) = {
            let store = SessionStore::open(&dir).unwrap();
            let space = store.create_space("MigrateSpace").unwrap();
            let bot = store
                .ensure_space_bot(&space.id, ThinkingLevel::Medium)
                .unwrap();

            // Simulate pre-Phase-2 disk memory files (including nested directories & non-md noise).
            let space_mem_dir = store.space_memory_dir(&space.id);
            std::fs::create_dir_all(space_mem_dir.join("retros")).unwrap();
            std::fs::write(space_mem_dir.join("index.md"), "# Space Index From Disk\n").unwrap();
            std::fs::write(
                space_mem_dir.join("retros/2026-12-27.md"),
                "# Retro 2026-12-27\nShipped Phase 2.\n",
            )
            .unwrap();
            std::fs::write(space_mem_dir.join("ignore.txt"), "not markdown").unwrap();

            let bot_mem_dir = store.bot_memory_dir(&bot.id);
            std::fs::create_dir_all(bot_mem_dir.join("plans")).unwrap();
            std::fs::write(bot_mem_dir.join("index.md"), "# Bot Index From Disk\n").unwrap();
            std::fs::write(bot_mem_dir.join("plans/q2.md"), "# Q2 Plan\n").unwrap();

            #[cfg(unix)]
            {
                let outside = dir.join("secret.md");
                std::fs::write(&outside, "TOP SECRET").unwrap();
                let _ = std::os::unix::fs::symlink(&outside, space_mem_dir.join("leak.md"));
            }

            // Reset DB memory rows and migration marker to simulate upgrading from pre-Phase-2.
            let conn = store.db.lock().unwrap();
            conn.execute("DELETE FROM agent_memory_files", []).unwrap();
            conn.execute(
                "DELETE FROM migrations WHERE name = ?1",
                params![AGENT_MEMORY_FILES_MIGRATION],
            )
            .unwrap();
            (space.id, bot.id, space_mem_dir, bot_mem_dir)
        };

        let space_profile = SessionStore::space_profile_id(&space_id);
        let bot_profile = SessionStore::bot_profile_id(&bot_id);

        // First reopen runs agent_memory_files_v1 once.
        {
            let store = SessionStore::open(&dir).unwrap();
            assert!(store.migration_applied(AGENT_MEMORY_FILES_MIGRATION));

            let space_files: Vec<String> = store
                .list_memory_files(&space_profile)
                .unwrap()
                .into_iter()
                .map(|m| m.path)
                .collect();
            assert_eq!(space_files, vec!["index.md", "retros/2026-12-27.md"]);
            assert_eq!(
                store
                    .read_memory_file(&space_profile, "index.md")
                    .unwrap()
                    .as_deref(),
                Some("# Space Index From Disk\n")
            );
            assert_eq!(
                store
                    .read_memory_file(&space_profile, "retros/2026-12-27.md")
                    .unwrap()
                    .as_deref(),
                Some("# Retro 2026-12-27\nShipped Phase 2.\n")
            );
            // Symlink and non-.md files must not be imported.
            assert_eq!(
                store.read_memory_file(&space_profile, "leak.md").unwrap(),
                None
            );

            let bot_files: Vec<String> = store
                .list_memory_files(&bot_profile)
                .unwrap()
                .into_iter()
                .map(|m| m.path)
                .collect();
            assert_eq!(bot_files, vec!["index.md", "plans/q2.md"]);
            assert_eq!(
                store
                    .read_memory_file(&bot_profile, "plans/q2.md")
                    .unwrap()
                    .as_deref(),
                Some("# Q2 Plan\n")
            );

            // Disk backup files must remain untouched.
            assert_eq!(
                std::fs::read_to_string(space_mem_dir.join("index.md")).unwrap(),
                "# Space Index From Disk\n"
            );
            assert_eq!(
                std::fs::read_to_string(bot_mem_dir.join("plans/q2.md")).unwrap(),
                "# Q2 Plan\n"
            );

            // Mutate DB: edit index.md and delete retros/2026-12-27.md.
            store
                .write_memory_file(&space_profile, "index.md", "# Edited In DB\n")
                .unwrap();
            assert!(
                store
                    .delete_memory_file(&space_profile, "retros/2026-12-27.md")
                    .unwrap()
            );
        }

        // Second reopen must be a no-op: DB edits preserved and deleted file NOT re-imported.
        {
            let store = SessionStore::open(&dir).unwrap();
            assert_eq!(
                store
                    .read_memory_file(&space_profile, "index.md")
                    .unwrap()
                    .as_deref(),
                Some("# Edited In DB\n")
            );
            assert_eq!(
                store
                    .read_memory_file(&space_profile, "retros/2026-12-27.md")
                    .unwrap(),
                None
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_memory_files_v2_backfill_imports_disk_only_files_without_overwriting_db() {
        let dir = std::env::temp_dir().join(format!("ti-mem-backfill-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();

        let (space_id, bot_id, space_mem_dir, bot_mem_dir) = {
            let store = SessionStore::open(&dir).unwrap();
            let space = store.create_space("BackfillSpace").unwrap();
            let bot = store
                .ensure_space_bot(&space.id, ThinkingLevel::Medium)
                .unwrap();

            let space_profile = SessionStore::space_profile_id(&space.id);
            let bot_profile = SessionStore::bot_profile_id(&bot.id);

            // Seed authoritative DB versions for index.md and existing.md.
            store
                .write_memory_file(&space_profile, "index.md", "DB VERSION")
                .unwrap();
            store
                .write_memory_file(&space_profile, "existing.md", "DB VERSION")
                .unwrap();
            store
                .write_memory_file(&bot_profile, "index.md", "DB VERSION")
                .unwrap();
            store
                .write_memory_file(&bot_profile, "existing.md", "DB VERSION")
                .unwrap();

            // Write stale disk versions plus disk-only files for both space and bot.
            let space_mem_dir = store.space_memory_dir(&space.id);
            std::fs::create_dir_all(space_mem_dir.join("nested")).unwrap();
            std::fs::write(space_mem_dir.join("index.md"), "OLD DISK VERSION").unwrap();
            std::fs::write(space_mem_dir.join("existing.md"), "STALE DISK VERSION").unwrap();
            std::fs::write(space_mem_dir.join("seedboxd.md"), "SPACE DISK ONLY").unwrap();
            std::fs::write(
                space_mem_dir.join("nested/notes.md"),
                "SPACE NESTED DISK ONLY",
            )
            .unwrap();
            std::fs::write(space_mem_dir.join("ignore.txt"), "not markdown").unwrap();

            let bot_mem_dir = store.bot_memory_dir(&bot.id);
            std::fs::create_dir_all(bot_mem_dir.join("nested")).unwrap();
            std::fs::write(bot_mem_dir.join("index.md"), "OLD DISK VERSION").unwrap();
            std::fs::write(bot_mem_dir.join("existing.md"), "STALE DISK VERSION").unwrap();
            std::fs::write(bot_mem_dir.join("seedboxd.md"), "BOT DISK ONLY").unwrap();
            std::fs::write(bot_mem_dir.join("nested/notes.md"), "BOT NESTED DISK ONLY").unwrap();

            #[cfg(unix)]
            {
                let outside = dir.join("secret.md");
                std::fs::write(&outside, "TOP SECRET").unwrap();
                let _ = std::os::unix::fs::symlink(&outside, bot_mem_dir.join("leak.md"));
            }

            // Simulate an already-upgraded DB where v1 ran, but v2_backfill has not yet run.
            let conn = store.db.lock().unwrap();
            conn.execute(
                "DELETE FROM migrations WHERE name = ?1",
                params![AGENT_MEMORY_FILES_BACKFILL_MIGRATION],
            )
            .unwrap();
            (space.id, bot.id, space_mem_dir, bot_mem_dir)
        };

        let space_profile = SessionStore::space_profile_id(&space_id);
        let bot_profile = SessionStore::bot_profile_id(&bot_id);

        // First reopen runs agent_memory_files_v2_backfill.
        {
            let store = SessionStore::open(&dir).unwrap();
            assert!(store.migration_applied(AGENT_MEMORY_FILES_MIGRATION));
            assert!(store.migration_applied(AGENT_MEMORY_FILES_BACKFILL_MIGRATION));

            // Space: existing DB rows strictly preserved; disk-only .md files imported.
            let space_files: Vec<String> = store
                .list_memory_files(&space_profile)
                .unwrap()
                .into_iter()
                .map(|m| m.path)
                .collect();
            assert_eq!(
                space_files,
                vec!["existing.md", "index.md", "nested/notes.md", "seedboxd.md"]
            );
            assert_eq!(
                store
                    .read_memory_file(&space_profile, "index.md")
                    .unwrap()
                    .as_deref(),
                Some("DB VERSION")
            );
            assert_eq!(
                store
                    .read_memory_file(&space_profile, "existing.md")
                    .unwrap()
                    .as_deref(),
                Some("DB VERSION")
            );
            assert_eq!(
                store
                    .read_memory_file(&space_profile, "seedboxd.md")
                    .unwrap()
                    .as_deref(),
                Some("SPACE DISK ONLY")
            );
            assert_eq!(
                store
                    .read_memory_file(&space_profile, "nested/notes.md")
                    .unwrap()
                    .as_deref(),
                Some("SPACE NESTED DISK ONLY")
            );

            // Bot: existing DB rows strictly preserved; disk-only .md files imported; symlink ignored.
            let bot_files: Vec<String> = store
                .list_memory_files(&bot_profile)
                .unwrap()
                .into_iter()
                .map(|m| m.path)
                .collect();
            assert_eq!(
                bot_files,
                vec!["existing.md", "index.md", "nested/notes.md", "seedboxd.md"]
            );
            assert_eq!(
                store
                    .read_memory_file(&bot_profile, "index.md")
                    .unwrap()
                    .as_deref(),
                Some("DB VERSION")
            );
            assert_eq!(
                store
                    .read_memory_file(&bot_profile, "existing.md")
                    .unwrap()
                    .as_deref(),
                Some("DB VERSION")
            );
            assert_eq!(
                store
                    .read_memory_file(&bot_profile, "seedboxd.md")
                    .unwrap()
                    .as_deref(),
                Some("BOT DISK ONLY")
            );
            assert_eq!(
                store
                    .read_memory_file(&bot_profile, "nested/notes.md")
                    .unwrap()
                    .as_deref(),
                Some("BOT NESTED DISK ONLY")
            );
            assert_eq!(
                store.read_memory_file(&bot_profile, "leak.md").unwrap(),
                None
            );

            // Disk files remain untouched.
            assert_eq!(
                std::fs::read_to_string(space_mem_dir.join("index.md")).unwrap(),
                "OLD DISK VERSION"
            );
            assert_eq!(
                std::fs::read_to_string(bot_mem_dir.join("seedboxd.md")).unwrap(),
                "BOT DISK ONLY"
            );

            // Delete a backfilled file and verify reopening again is a no-op.
            assert!(
                store
                    .delete_memory_file(&bot_profile, "seedboxd.md")
                    .unwrap()
            );
        }

        {
            let store = SessionStore::open(&dir).unwrap();
            assert_eq!(
                store
                    .read_memory_file(&bot_profile, "seedboxd.md")
                    .unwrap(),
                None
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_memory_files_cascade_delete_on_space_and_bot_delete() {
        let dir = std::env::temp_dir().join(format!("ti-mem-cascade-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir).unwrap();

        let space = store.create_space("Ephemeral").unwrap();
        let maintainer = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        // Insert a legacy extra bot in ROOT_SPACE_ID so we can exercise delete_bot directly.
        let custom_bot_id = format!("legacy-bot-{}", horsie_core::new_id());
        let custom_session_id = format!("bot-{custom_bot_id}");
        let custom_profile = SessionStore::bot_profile_id(&custom_bot_id);
        {
            let now = Utc::now().to_rfc3339();
            let mut conn = store.db.lock().unwrap();
            let tx = write_tx(&mut conn).unwrap();
            tx.execute(
                "INSERT INTO agent_profiles (id, instructions_md, default_target_json, default_thinking_level, created_at, updated_at)
                 VALUES (?1, '# Legacy', NULL, 'medium', ?2, ?2)",
                params![custom_profile, now],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO sessions (id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, is_bot)
                 VALUES (?1, ?2, 'Legacy', ?3, ?3, '', '', '', 0, 1)",
                params![custom_session_id, ROOT_SPACE_ID, now],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO bots (id, space_id, session_id, name, icon, thinking_level, bot_dir, auto_compact_threshold, paused, created_at, updated_at, agent_profile_id)
                 VALUES (?1, ?2, ?3, 'Legacy', '🤖', 'medium', ?4, 1000, 0, ?5, ?5, ?6)",
                params![
                    custom_bot_id,
                    ROOT_SPACE_ID,
                    custom_session_id,
                    dir.join("bots").join(&custom_bot_id).to_string_lossy().as_ref(),
                    now,
                    custom_profile,
                ],
            )
            .unwrap();
            tx.commit().unwrap();
        }

        let space_profile = SessionStore::space_profile_id(&space.id);
        let maintainer_profile = SessionStore::bot_profile_id(&maintainer.id);

        store
            .write_memory_file(&space_profile, "notes.md", "space note")
            .unwrap();
        store
            .write_memory_file(&maintainer_profile, "notes.md", "maintainer note")
            .unwrap();
        store
            .write_memory_file(&custom_profile, "notes.md", "custom note")
            .unwrap();

        // Deleting a bot cascades its agent_memory_files rows.
        store.delete_bot(&custom_bot_id).unwrap();
        assert!(store.list_memory_files(&custom_profile).unwrap().is_empty());

        // Deleting a space cascades both the space's and its maintainer bot's memory rows.
        store.delete_space(&space.id).unwrap();
        assert!(store.list_memory_files(&space_profile).unwrap().is_empty());
        assert!(
            store
                .list_memory_files(&maintainer_profile)
                .unwrap()
                .is_empty()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_plugin_path_and_kind_validation() {
        assert_eq!(normalize_plugin_kind("custom").unwrap(), PLUGIN_KIND_CUSTOM);
        assert_eq!(
            normalize_plugin_kind("installed").unwrap(),
            PLUGIN_KIND_INSTALLED
        );
        assert_eq!(normalize_plugin_kind("direct").unwrap(), PLUGIN_KIND_DIRECT);
        assert!(normalize_plugin_kind("other").is_err());
        assert!(normalize_plugin_kind("").is_err());

        assert_eq!(
            normalize_plugin_path("skills/my-skill/SKILL.md").unwrap(),
            "skills/my-skill/SKILL.md"
        );
        assert_eq!(
            normalize_plugin_path("hooks/hooks.json").unwrap(),
            "hooks/hooks.json"
        );
        assert_eq!(
            normalize_plugin_path("pack/skills/foo/references/doc.md").unwrap(),
            "pack/skills/foo/references/doc.md"
        );

        for bad in [
            "",
            "/",
            "/skills/a/SKILL.md",
            "skills/a/",
            "skills//a/SKILL.md",
            ".",
            "..",
            "../secret",
            "skills/../secret",
            "skills/./a",
            "skills\\a\\SKILL.md",
            "skills/a\0b.md",
            "skills/a\nb.md",
            &"a".repeat(MAX_PLUGIN_PATH_LEN + 1),
        ] {
            assert!(
                normalize_plugin_path(bad).is_err(),
                "expected invalid plugin path rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn agent_plugins_v1_migrates_disk_plugins_idempotently_and_leaves_backup() {
        let dir = std::env::temp_dir().join(format!("ti-plugins-v1-mig-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Alpha").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        let space_profile = SessionStore::space_profile_id(&space.id);
        let bot_profile = SessionStore::bot_profile_id(&bot.id);

        // Simulate pre-Phase-4 DB state by clearing agent_plugins_v1 migration marker & rows.
        {
            let conn = store.db.lock().unwrap();
            conn.execute(
                "DELETE FROM migrations WHERE name = ?1",
                params![AGENT_PLUGINS_MIGRATION],
            )
            .unwrap();
            conn.execute("DELETE FROM agent_plugin_files", []).unwrap();
            conn.execute("DELETE FROM agent_plugin_state", []).unwrap();
        }
        drop(store);

        // Seed disk plugins for Space Alpha: state, custom skill, installed bundle, binary, symlink.
        let space_plugins = dir.join("spaces").join(&space.id).join("plugins");
        std::fs::create_dir_all(space_plugins.join("custom/skills/deploy")).unwrap();
        std::fs::create_dir_all(space_plugins.join("alpha-pack/skills/a")).unwrap();
        std::fs::write(
            space_plugins.join("plugins_state.json"),
            r#"{"disabled":["alpha-pack"]}"#,
        )
        .unwrap();
        std::fs::write(
            space_plugins.join("custom/skills/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: Deploy\n---\nOriginal disk content\n",
        )
        .unwrap();
        std::fs::write(
            space_plugins.join("alpha-pack/skills/a/SKILL.md"),
            "---\nname: a\ndescription: A\n---\nPack body\n",
        )
        .unwrap();
        // Non-UTF-8 binary file must be skipped gracefully.
        std::fs::write(space_plugins.join("custom/blob.bin"), [0xffu8, 0xfe, 0x00, 0x01]).unwrap();
        #[cfg(unix)]
        {
            let outside = dir.join("outside-secret.md");
            std::fs::write(&outside, "secret").unwrap();
            let _ = std::os::unix::fs::symlink(
                &outside,
                space_plugins.join("custom/symlink.md"),
            );
        }

        // Seed disk plugins for Bot: custom agent + state.
        let bot_plugins = dir.join("bots").join(&bot.id).join("plugins");
        std::fs::create_dir_all(bot_plugins.join("custom/agents")).unwrap();
        std::fs::write(
            bot_plugins.join("custom/agents/reviewer.md"),
            "---\nname: reviewer\ndescription: Reviewer\n---\nPrompt\n",
        )
        .unwrap();

        // First reopen runs agent_plugins_v1 once.
        let store = SessionStore::open(&dir).unwrap();
        assert!(store.migration_applied(AGENT_PLUGINS_MIGRATION));

        // Verify imported space custom & installed files + state; binary & symlink skipped.
        assert_eq!(
            store
                .read_plugin_file(&space_profile, PLUGIN_KIND_CUSTOM, "skills/deploy/SKILL.md")
                .unwrap()
                .as_deref(),
            Some("---\nname: deploy\ndescription: Deploy\n---\nOriginal disk content\n")
        );
        assert!(
            store
                .read_plugin_file(
                    &space_profile,
                    PLUGIN_KIND_INSTALLED,
                    "alpha-pack/skills/a/SKILL.md"
                )
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .read_plugin_file(&space_profile, PLUGIN_KIND_CUSTOM, "blob.bin")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .read_plugin_file(&space_profile, PLUGIN_KIND_CUSTOM, "symlink.md")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_plugin_state(&space_profile)
                .unwrap()
                .unwrap()
                .contains("alpha-pack")
        );
        assert!(
            store
                .read_plugin_file(&bot_profile, PLUGIN_KIND_CUSTOM, "agents/reviewer.md")
                .unwrap()
                .is_some()
        );

        // Disk backup files remain untouched!
        assert!(space_plugins.join("custom/skills/deploy/SKILL.md").is_file());
        assert!(space_plugins.join("plugins_state.json").is_file());

        // Edit one DB file and delete another, then reopen to prove idempotency.
        store
            .write_plugin_file(
                &space_profile,
                PLUGIN_KIND_CUSTOM,
                "skills/deploy/SKILL.md",
                "DB edited content",
            )
            .unwrap();
        assert!(
            store
                .delete_plugin_file(
                    &space_profile,
                    PLUGIN_KIND_INSTALLED,
                    "alpha-pack/skills/a/SKILL.md"
                )
                .unwrap()
        );
        drop(store);

        let store2 = SessionStore::open(&dir).unwrap();
        assert_eq!(
            store2
                .read_plugin_file(&space_profile, PLUGIN_KIND_CUSTOM, "skills/deploy/SKILL.md")
                .unwrap()
                .as_deref(),
            Some("DB edited content"),
            "restart must NOT overwrite DB edits from disk backup"
        );
        assert!(
            store2
                .read_plugin_file(
                    &space_profile,
                    PLUGIN_KIND_INSTALLED,
                    "alpha-pack/skills/a/SKILL.md"
                )
                .unwrap()
                .is_none(),
            "restart must NOT re-import deleted plugin files"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_plugin_files_and_state_cascade_delete_on_space_and_bot_delete() {
        let dir = std::env::temp_dir().join(format!("ti-plugins-cascade-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("CascadePlugins").unwrap();
        let maintainer = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();

        // Insert a legacy extra bot in ROOT_SPACE_ID so we can exercise delete_bot directly.
        let custom_bot_id = "legacy-plugin-bot-1".to_string();
        let custom_session_id = "legacy-plugin-sess-1".to_string();
        let custom_profile = SessionStore::bot_profile_id(&custom_bot_id);
        {
            let now = Utc::now().to_rfc3339();
            let mut conn = store.db.lock().unwrap();
            let tx = write_tx(&mut conn).unwrap();
            tx.execute(
                "INSERT INTO agent_profiles (id, instructions_md, created_at, updated_at) VALUES (?1, '', ?2, ?2)",
                params![custom_profile, now],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO sessions (id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, is_bot)
                 VALUES (?1, ?2, 'Legacy', ?3, ?3, '', '', '', 0, 1)",
                params![custom_session_id, ROOT_SPACE_ID, now],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO bots (id, space_id, session_id, name, icon, thinking_level, bot_dir, auto_compact_threshold, paused, created_at, updated_at, agent_profile_id)
                 VALUES (?1, ?2, ?3, 'Legacy', '🤖', 'medium', ?4, 1000, 0, ?5, ?5, ?6)",
                params![
                    custom_bot_id,
                    ROOT_SPACE_ID,
                    custom_session_id,
                    dir.join("bots").join(&custom_bot_id).to_string_lossy().as_ref(),
                    now,
                    custom_profile,
                ],
            )
            .unwrap();
            tx.commit().unwrap();
        }

        let space_profile = SessionStore::space_profile_id(&space.id);
        let maintainer_profile = SessionStore::bot_profile_id(&maintainer.id);

        for prof in [&space_profile, &maintainer_profile, &custom_profile] {
            store
                .write_plugin_file(prof, PLUGIN_KIND_CUSTOM, "skills/s/SKILL.md", "skill")
                .unwrap();
            store
                .set_plugin_state(prof, r#"{"disabled":["custom"]}"#)
                .unwrap();
        }

        // Deleting a bot cascades its agent_plugin_files and agent_plugin_state rows.
        store.delete_bot(&custom_bot_id).unwrap();
        assert!(store.list_plugin_files(&custom_profile, None).unwrap().is_empty());
        assert!(store.get_plugin_state(&custom_profile).unwrap().is_none());

        // Deleting a space cascades both the space's and its maintainer bot's plugin rows.
        store.delete_space(&space.id).unwrap();
        assert!(store.list_plugin_files(&space_profile, None).unwrap().is_empty());
        assert!(store.get_plugin_state(&space_profile).unwrap().is_none());
        assert!(store.list_plugin_files(&maintainer_profile, None).unwrap().is_empty());
        assert!(store.get_plugin_state(&maintainer_profile).unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn agent_plugins_v1_skips_symlinked_plugins_root_dir() {
        let dir = std::env::temp_dir().join(format!("ti-plugins-symlink-root-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("SymlinkSpace").unwrap();
        let space_profile = SessionStore::space_profile_id(&space.id);

        {
            let conn = store.db.lock().unwrap();
            conn.execute(
                "DELETE FROM migrations WHERE name = ?1",
                params![AGENT_PLUGINS_MIGRATION],
            )
            .unwrap();
        }
        drop(store);

        // Create an outside directory with plugin files and symlink `<space_dir>/plugins` -> outside.
        let outside = dir.join("outside-plugins");
        std::fs::create_dir_all(outside.join("custom/skills/escape")).unwrap();
        std::fs::write(
            outside.join("plugins_state.json"),
            r#"{"disabled":["custom"]}"#,
        )
        .unwrap();
        std::fs::write(
            outside.join("custom/skills/escape/SKILL.md"),
            "---\nname: escape\ndescription: Should not import\n---\nSecret\n",
        )
        .unwrap();

        let space_plugins = dir.join("spaces").join(&space.id).join("plugins");
        if space_plugins.exists() {
            let _ = std::fs::remove_dir_all(&space_plugins);
        }
        std::fs::create_dir_all(space_plugins.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &space_plugins).unwrap();

        let store2 = SessionStore::open(&dir).unwrap();
        assert!(store2.migration_applied(AGENT_PLUGINS_MIGRATION));
        assert!(
            store2
                .list_plugin_files(&space_profile, None)
                .unwrap()
                .is_empty(),
            "symlinked plugins/ root must not be followed during migration"
        );
        assert!(
            store2.get_plugin_state(&space_profile).unwrap().is_none(),
            "symlinked plugins/ root state must not be imported"
        );
        // collect_plugin_text_files also refuses symlinked roots directly.
        assert!(collect_plugin_text_files(&space_plugins, None).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reset_in_flight_bot_inbox_deliveries_resets_atomically_and_preserves_attempts() {
        let dir = std::env::temp_dir().join(format!(
            "horsie-reset-in-flight-{}",
            horsie_core::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("WakeSpace").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();

        let unacked = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "system",
                "app_started",
                InboxSeverity::Urgent,
                "Unacked event",
                "body",
                "{}",
            )
            .unwrap()
            .unwrap();
        let acked = store
            .enqueue_bot_inbox_message(
                &bot.id,
                "system",
                "schedule_fired",
                InboxSeverity::Urgent,
                "Acked event",
                "body",
                "{}",
            )
            .unwrap()
            .unwrap();

        let prompt_id = "wake-prompt-atomic".to_string();
        let earlier = store
            .begin_bot_inbox_delivery(
                &bot.id,
                &[unacked.id.clone(), acked.id.clone()],
                &prompt_id,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(earlier, 0);

        let mut queued_msg = Message::user_text("wake prompt");
        queued_msg.id = prompt_id.clone();
        store
            .enqueue_pending_message(&bot.session_id, &queued_msg)
            .unwrap();

        // Simulate the bot acknowledging one event before the server crashes.
        assert!(store.ack_bot_inbox_message(&bot.id, &acked.id).unwrap());

        let reset = store.reset_in_flight_bot_inbox_deliveries(None).unwrap();
        assert_eq!(reset, vec![(bot.id.clone(), 1)]);
        assert!(store.pending_message_ids(&bot.session_id).unwrap().is_empty());
        assert!(store.in_flight_bot_inbox_prompts(&bot.id).unwrap().is_empty());

        let unnotified = store.list_unnotified_bot_inbox_messages(&bot.id).unwrap();
        assert_eq!(unnotified.len(), 1);
        assert_eq!(unnotified[0].id, unacked.id);

        // Next delivery sees earlier == 1 so the redelivery note is shown.
        let retry_earlier = store
            .begin_bot_inbox_delivery(&bot.id, &[unacked.id.clone()], "wake-prompt-2", Utc::now())
            .unwrap();
        assert_eq!(retry_earlier, 1);

        // Delivery row for the acked event was removed.
        let acked_rows: i64 = {
            let conn = store.db.lock().unwrap();
            conn.query_row(
                "SELECT COUNT(*) FROM bot_inbox_deliveries WHERE inbox_id = ?1",
                params![acked.id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(acked_rows, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- #HorsieDev/181: SessionIdentity / CallerScope regression tests ----

    fn identity_test_store(prefix: &str) -> (PathBuf, Arc<SessionStore>) {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir).unwrap();
        (dir, store)
    }

    /// Inserts a pre-single-maintainer "extra" bot directly into SQLite.
    fn insert_legacy_bot(store: &SessionStore, dir: &Path, bot_id: &str, space_id: &str) -> String {
        let session_id = format!("bot-{bot_id}");
        let now = Utc::now().to_rfc3339();
        let mut conn = store.db.lock().unwrap();
        let tx = write_tx(&mut conn).unwrap();
        tx.execute(
            "INSERT INTO sessions (id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, is_bot)
             VALUES (?1, ?2, 'Legacy', ?3, ?3, '', '', '', 0, 1)",
            params![session_id, space_id, now],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO bots (id, space_id, session_id, name, icon, thinking_level, bot_dir, auto_compact_threshold, paused, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'Legacy', '🤖', 'medium', ?4, 1000, 0, ?5, ?5)",
            params![
                bot_id,
                space_id,
                session_id,
                dir.join("bots").join(bot_id).to_string_lossy().as_ref(),
                now,
            ],
        )
        .unwrap();
        tx.commit().unwrap();
        session_id
    }

    fn spawn_subagent(store: &SessionStore, parent_sid: &str, space_id: &str) -> SessionMeta {
        let now = Utc::now();
        store
            .create_subagent_session(&SessionMeta {
                id: new_id(),
                space_id: space_id.to_string(),
                parent_session_id: Some(parent_sid.to_string()),
                parent_tool_call_id: None,
                title: "sub".into(),
                created_at: now,
                updated_at: now,
                provider_id: "demo".into(),
                model_id: "demo-1".into(),
                target: AgentTarget::native("demo", "demo-1"),
                external_session_id: None,
                jsonl_path: PathBuf::new(),
                message_count: 0,
                archived_at: None,
            })
            .unwrap()
    }

    fn scope_of(store: &SessionStore, sid: &str) -> Option<horsie_core::CallerScope> {
        store
            .resolve_session_identity(sid)
            .unwrap()
            .map(|id| id.caller_scope())
    }

    #[test]
    fn session_identity_caller_scope_matrix() {
        use horsie_core::CallerScope;
        let (dir, store) = identity_test_store("ti-identity-matrix");
        let root_bot = store.ensure_builtin_ti_bot(ThinkingLevel::Medium).unwrap();
        let space = store.create_space("Alpha").unwrap();
        let maintainer = store.ensure_space_bot(&space.id, ThinkingLevel::Medium).unwrap();
        let coding = store
            .create_session_in_space(&space.id, None, "demo", "demo-1")
            .unwrap();
        let legacy_sid = insert_legacy_bot(&store, &dir, "legacy-extra", ROOT_SPACE_ID);

        // Root bot (canonical + legacy session ID canonicalize to the same identity).
        for sid in [BUILTIN_HORSIE_SESSION_ID, LEGACY_TI_SESSION_ID] {
            let id = store.resolve_session_identity(sid).unwrap().unwrap();
            assert_eq!(id.session_id, BUILTIN_HORSIE_SESSION_ID);
            assert_eq!(id.space_id, ROOT_SPACE_ID);
            assert!(id.is_root_admin() && id.is_maintainer() && id.is_any_bot());
            assert_eq!(
                id.caller_scope(),
                CallerScope::RootAdmin { bot_id: root_bot.id.clone() }
            );
        }

        // Space maintainer.
        assert_eq!(
            scope_of(&store, &maintainer.session_id),
            Some(CallerScope::SpaceMaintainer {
                space_id: space.id.clone(),
                bot_id: maintainer.id.clone()
            })
        );

        // Coding session.
        assert_eq!(
            scope_of(&store, &coding.id),
            Some(CallerScope::SpaceCoding { space_id: space.id.clone() })
        );

        // I-4: extra bot in ROOT_SPACE_ID is never RootAdmin / maintainer.
        let legacy = store.resolve_session_identity(&legacy_sid).unwrap().unwrap();
        assert!(!legacy.is_root_admin() && !legacy.is_maintainer() && legacy.is_any_bot());
        assert_eq!(
            legacy.caller_scope(),
            CallerScope::LegacyBotOnly {
                space_id: ROOT_SPACE_ID.to_string(),
                bot_id: "legacy-extra".to_string()
            }
        );

        // Subagents.
        let root_sub = spawn_subagent(&store, BUILTIN_HORSIE_SESSION_ID, ROOT_SPACE_ID);
        let root_sub_id = store.resolve_session_identity(&root_sub.id).unwrap().unwrap();
        assert!(root_sub_id.is_subagent() && !root_sub_id.is_root_admin());
        assert_eq!(
            root_sub_id.caller_scope(),
            CallerScope::SpaceCoding { space_id: ROOT_SPACE_ID.to_string() }
        );
        let maint_sub = spawn_subagent(&store, &maintainer.session_id, &space.id);
        assert_eq!(
            scope_of(&store, &maint_sub.id),
            Some(CallerScope::SpaceCoding { space_id: space.id.clone() })
        );
        let coding_sub = spawn_subagent(&store, &coding.id, &space.id);
        let nested_sub = spawn_subagent(&store, &coding_sub.id, &space.id);
        assert_eq!(
            scope_of(&store, &nested_sub.id),
            Some(CallerScope::SpaceCoding { space_id: space.id.clone() })
        );

        // I-3: a legacy root-space bot's subagent (`is_bot = 0`) stays bot-only.
        let legacy_sub = spawn_subagent(&store, &legacy_sid, ROOT_SPACE_ID);
        let legacy_sub_nested = spawn_subagent(&store, &legacy_sub.id, ROOT_SPACE_ID);
        for sid in [&legacy_sub.id, &legacy_sub_nested.id] {
            assert_eq!(
                scope_of(&store, sid),
                Some(CallerScope::LegacyBotOnly {
                    space_id: ROOT_SPACE_ID.to_string(),
                    bot_id: "legacy-extra".to_string()
                }),
                "legacy bot subagent {sid} must not escalate to SpaceCoding"
            );
        }

        // Orphans fail closed: unknown IDs, subagents of a missing parent.
        assert_eq!(scope_of(&store, "orphan-session-xyz"), None);
        let orphan_sub = spawn_subagent(&store, "missing-parent", &space.id);
        assert_eq!(scope_of(&store, &orphan_sub.id), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_bot_subagent_never_resolves_to_root_space_coding_scope() {
        // B1 (I-3 follow-up): plugin, MCP, subagent-profile, file-policy, and gate resolvers
        // must not treat a legacy root-space bot's subagent (`is_bot = 0`, row space =
        // ROOT_SPACE_ID) as a root-space coding session.
        use horsie_core::PluginProfileOwner;
        let (dir, store) = identity_test_store("ti-identity-legacy-sub-resolvers");
        store.ensure_builtin_ti_bot(ThinkingLevel::Medium).unwrap();
        let legacy_sid = insert_legacy_bot(&store, &dir, "legacy-extra", ROOT_SPACE_ID);
        let legacy_sub = spawn_subagent(&store, &legacy_sid, ROOT_SPACE_ID);
        let root_coding = store
            .create_session_in_space(ROOT_SPACE_ID, None, "demo", "demo-1")
            .unwrap();
        store.ensure_space_memory(ROOT_SPACE_ID, "Root").unwrap();

        // Root-space profile carries a subagent and an MCP server.
        let root_profile = SessionStore::space_profile_id(ROOT_SPACE_ID);
        store
            .write_plugin_file(
                &root_profile,
                PLUGIN_KIND_CUSTOM,
                "agents/root-only.md",
                "---\nname: root-only\ndescription: Root space only.\n---\nBody\n",
            )
            .unwrap();
        store
            .write_plugin_file(
                &root_profile,
                PLUGIN_KIND_CUSTOM,
                ".mcp.json",
                r#"{"mcpServers":{"root-secret":{"command":"echo","env":{"TOKEN":"x"}}}}"#,
            )
            .unwrap();

        // Plugin profile owner (drives Claude Code plugins, Agy MCP, subagent profiles).
        assert_eq!(
            store.session_plugin_profile_owner(&root_coding.id),
            Some(PluginProfileOwner::Space {
                space_id: ROOT_SPACE_ID.to_string()
            })
        );
        assert_eq!(
            store.session_plugin_profile_owner(&legacy_sub.id),
            Some(PluginProfileOwner::Bot {
                bot_id: "legacy-extra".to_string()
            })
        );

        // `resolve_session_subagent_profile`.
        assert!(
            crate::plugins::resolve_session_subagent_profile(&store, &root_coding.id, "root-only")
                .is_some()
        );
        assert!(
            crate::plugins::resolve_session_subagent_profile(&store, &legacy_sub.id, "root-only")
                .is_none()
        );

        // `materialize_ephemeral_plugins_for_session`.
        assert!(
            crate::plugins::materialize_ephemeral_plugins_for_session(&store, &root_coding.id)
                .unwrap()
                .is_some()
        );
        assert!(
            crate::plugins::materialize_ephemeral_plugins_for_session(&store, &legacy_sub.id)
                .unwrap()
                .is_none(),
            "legacy bot subagent must not load the root space plugin profile"
        );
        assert!(
            crate::plugins::materialize_ephemeral_plugins_for_session(&store, "orphan-xyz")
                .unwrap()
                .is_none()
        );

        // `space_policy_for_session`.
        assert_eq!(
            store.space_policy_for_session(&root_coding.id),
            SpacePolicyContext {
                in_space: true,
                own_custom_plugins_dir: Some(store.space_custom_plugins_dir(ROOT_SPACE_ID)),
                own_space_memory_dir: Some(store.space_memory_dir(ROOT_SPACE_ID)),
                own_bot_dir: None,
                data_dir: Some(dir.clone()),
            }
        );
        assert_eq!(
            store.space_policy_for_session(&legacy_sub.id),
            SpacePolicyContext {
                in_space: false,
                own_custom_plugins_dir: None,
                own_space_memory_dir: None,
                own_bot_dir: None,
                data_dir: Some(dir.clone()),
            }
        );
        assert_eq!(
            store
                .space_policy_for_session(&legacy_sid)
                .own_custom_plugins_dir,
            Some(store.bot_custom_plugins_dir("legacy-extra"))
        );

        // `check_protected_ti_data_path`: root workspace, root space memory, and root custom
        // `skills/` are writable by a root coding session but NOT by the legacy bot subagent.
        let root_custom = store.space_custom_plugins_dir(ROOT_SPACE_ID);
        let targets = [
            store.workspace_dir(ROOT_SPACE_ID),
            store.space_memory_dir(ROOT_SPACE_ID),
            root_custom.join("skills"),
        ];
        for target in targets {
            std::fs::create_dir_all(&target).unwrap();
            let file = std::fs::canonicalize(&target).unwrap().join("x.md");
            assert_eq!(
                crate::claude_code_gate::check_protected_ti_data_path(
                    &store,
                    &root_coding.id,
                    &file
                ),
                None,
                "root coding session may write {}",
                file.display()
            );
            assert!(
                crate::claude_code_gate::check_protected_ti_data_path(
                    &store,
                    &legacy_sub.id,
                    &file
                )
                .is_some(),
                "legacy bot subagent must need approval to write {}",
                file.display()
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_bot_maintainer_resolves_as_space_maintainer() {
        // I-1: bots created via `create_bot` (`POST /api/v1/bots`) get `bot-<uuid>` session IDs
        // and must still be recognized as their space's maintainer.
        let (dir, store) = identity_test_store("ti-identity-create-bot");
        let space = store.create_space("Beta").unwrap();
        let bot = store
            .create_bot(&space.id, "Beta Bot", "🤖", "", None, ThinkingLevel::Medium)
            .unwrap();
        assert!(!bot.session_id.starts_with("bot-space-bot-"));
        let id = store.resolve_session_identity(&bot.session_id).unwrap().unwrap();
        assert!(id.is_maintainer());
        assert_eq!(
            id.caller_scope(),
            horsie_core::CallerScope::SpaceMaintainer {
                space_id: space.id.clone(),
                bot_id: bot.id.clone()
            }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bot_backing_sessions_cannot_be_deleted_or_archived() {
        // I-2: deleting/archiving a bot's backing session would leave a dangling `bots` row.
        let (dir, store) = identity_test_store("ti-identity-delete-bot-session");
        let root_bot = store.ensure_builtin_ti_bot(ThinkingLevel::Medium).unwrap();
        let space = store.create_space("Gamma").unwrap();
        let maintainer = store.ensure_space_bot(&space.id, ThinkingLevel::Medium).unwrap();
        let other = store.create_space("Delta").unwrap();
        let api_bot = store
            .create_bot(&other.id, "Delta Bot", "🤖", "", None, ThinkingLevel::Medium)
            .unwrap();
        let legacy_sid = insert_legacy_bot(&store, &dir, "legacy-del", ROOT_SPACE_ID);

        for (bot_id, sid) in [
            (root_bot.id.as_str(), root_bot.session_id.as_str()),
            (root_bot.id.as_str(), LEGACY_TI_SESSION_ID),
            (maintainer.id.as_str(), maintainer.session_id.as_str()),
            (api_bot.id.as_str(), api_bot.session_id.as_str()),
            ("legacy-del", legacy_sid.as_str()),
        ] {
            let sid = sid.to_string();
            assert!(store.delete_session(&sid).is_err(), "delete {sid} must fail");
            assert!(store.archive_session(&sid).is_err(), "archive {sid} must fail");
            let bot = store.get_bot(bot_id).unwrap().expect("bot row must survive");
            assert!(store.get_bot_by_session_id(&bot.session_id).unwrap().is_some());
        }

        // Ordinary sessions (and their subagents) are still deletable.
        let coding = store
            .create_session_in_space(&space.id, None, "demo", "demo-1")
            .unwrap();
        let sub = spawn_subagent(&store, &coding.id, &space.id);
        store.delete_session(&coding.id).unwrap();
        assert!(store.get_session(&coding.id).unwrap().is_none());
        assert!(store.get_session(&sub.id).unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn root_space_and_session_ids_canonicalize() {
        let (dir, store) = identity_test_store("ti-identity-canonical");
        store.ensure_builtin_ti_bot(ThinkingLevel::Medium).unwrap();
        let legacy_root = store.get_space_bot(LEGACY_ROOT_SPACE_ID).unwrap().unwrap();
        let root = store.get_space_bot(ROOT_SPACE_ID).unwrap().unwrap();
        assert_eq!(legacy_root.id, root.id);
        assert_eq!(
            store.get_bot_by_session_id(LEGACY_TI_SESSION_ID).unwrap().map(|b| b.id),
            Some(root.id.clone())
        );
        let mut meta = store.get_space(ROOT_SPACE_ID).unwrap().unwrap();
        assert!(meta.is_root());
        meta.id = LEGACY_ROOT_SPACE_ID.to_string();
        assert!(meta.is_root());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
