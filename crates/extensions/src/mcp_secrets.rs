//! Provider-agnostic MCP credential store (#HorsieDev/262).
//!
//! Each secret belongs to one space and is referenced from that space's (and its bots') MCP
//! configs as `{{secret:<name>}}` in HTTP headers or (opt-in) stdio env. A secret is bound to one
//! origin (scheme + host + port). Its source is either a **value** (kept in the OS keyring, or in
//! `horsie.db` when no keyring backend exists) or a **command** (credential-helper style: argv, no
//! shell, cleared env, timeout, output cap, TTL cache).
//!
//! Values and command output never reach logs, tool results, transcripts, or error messages:
//! every failure is reported as a [`SecretErrorCode`].
//!
//! Writers: the user (Settings / REST) and the built-in root bot. Everyone else can only list
//! names and status and declare empty slots; that policy is enforced by the callers
//! (`horsie_secrets` tool, REST routes), which pass a [`SecretActor`] for the audit log.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use crate::secrets::{
    SecretError, SecretErrorCode, SecretValue, is_valid_secret_alias, parse_exact_secret_handle,
    parse_secret_origin, MIN_SCRUB_SECRET_BYTES,
};
use crate::session_store::{SessionStore, write_tx};
use crate::user_inbox::{
    UpsertUserInboxItem, UserInboxContent, UserInboxItemType, UserInboxKind, UserInboxUrgency,
};
use horsie_core::{AgentError, LEGACY_ROOT_SPACE_ID, ROOT_SPACE_ID};

/// Schema migration name for the credential store tables.
pub(crate) const MCP_SECRETS_SCHEMA_MIGRATION: &str = "mcp_secrets_schema_v1";
pub(crate) const MCP_SECRETS_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS mcp_secrets (
        space_id TEXT NOT NULL,
        name TEXT NOT NULL,
        description TEXT NOT NULL DEFAULT '',
        origin TEXT,
        allow_plain_http INTEGER NOT NULL DEFAULT 0,
        allow_stdio_env INTEGER NOT NULL DEFAULT 0,
        source_kind TEXT NOT NULL DEFAULT 'none',
        command_json TEXT,
        value_store TEXT,
        last_status TEXT NOT NULL DEFAULT 'unknown',
        last_error_code TEXT,
        last_resolved_at TEXT,
        inbox_suppressed INTEGER NOT NULL DEFAULT 0,
        source_set_at TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        updated_by TEXT NOT NULL DEFAULT '',
        PRIMARY KEY (space_id, name)
    );
    CREATE TABLE IF NOT EXISTS mcp_secret_values (
        space_id TEXT NOT NULL,
        name TEXT NOT NULL,
        value TEXT NOT NULL,
        PRIMARY KEY (space_id, name)
    );
    CREATE TABLE IF NOT EXISTS mcp_secret_audit (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        ts TEXT NOT NULL,
        space_id TEXT NOT NULL,
        name TEXT NOT NULL,
        action TEXT NOT NULL,
        actor_kind TEXT NOT NULL,
        actor_id TEXT NOT NULL DEFAULT '',
        changed_fields TEXT NOT NULL DEFAULT '[]',
        source_kind TEXT
    );
    CREATE INDEX IF NOT EXISTS idx_mcp_secret_audit_space
        ON mcp_secret_audit(space_id, name, id DESC);
    CREATE TABLE IF NOT EXISTS mcp_secret_meta (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );
";

/// One-time data migration from the removed `secret_policies` table.
pub(crate) const MCP_SECRETS_FROM_POLICIES_MIGRATION: &str = "mcp_secrets_from_policies_v1";

/// Keyring service name for stored values (account = `<install_id>/<space_id>/<name>`).
pub const SECRET_KEYRING_SERVICE: &str = "app.blossomstack.horsie.mcp-secret";
/// `HORSIE_SECRETS_STORE=db|keyring` overrides where values are kept.
pub const SECRETS_STORE_ENV: &str = "HORSIE_SECRETS_STORE";

pub const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 10;
pub const MAX_COMMAND_TIMEOUT_SECS: u64 = 60;
pub const DEFAULT_COMMAND_TTL_SECS: u64 = 300;
pub const MAX_COMMAND_TTL_SECS: u64 = 86_400;
pub const MAX_COMMAND_OUTPUT_BYTES: usize = 64 * 1024;
pub const MAX_VALUE_BYTES: usize = 64 * 1024;
pub const MAX_COMMAND_ARGS: usize = 64;
pub const MAX_COMMAND_ARG_BYTES: usize = 4096;
pub const MAX_COMMAND_ENV: usize = 16;
/// After a command failure, don't re-run it for this long (MCP connects retry often).
const COMMAND_FAILURE_BACKOFF: Duration = Duration::from_secs(30);
const MAX_AUDIT_ROWS: i64 = 2000;

/// Env vars a command source inherits from the server process; everything else is cleared.
const COMMAND_ENV_ALLOWLIST: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "TMPDIR", "SYSTEMROOT", "USERPROFILE",
    "APPDATA", "LOCALAPPDATA",
];

// ---------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretSourceKind {
    None,
    Value,
    Command,
}

impl SecretSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Value => "value",
            Self::Command => "command",
        }
    }
    pub fn parse(raw: &str) -> Self {
        match raw {
            "value" => Self::Value,
            "command" => Self::Command,
            _ => Self::None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueStoreKind {
    Keyring,
    Db,
}

impl ValueStoreKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keyring => "keyring",
            Self::Db => "db",
        }
    }
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "keyring" => Some(Self::Keyring),
            "db" => Some(Self::Db),
            _ => None,
        }
    }
}

/// Credential-helper command. `env` values are `{{secret:<name>}}` references to value-kind
/// secrets in the same space (never literals).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSource {
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub timeout_secs: u64,
    pub ttl_secs: u64,
}

/// Secret metadata and status. Contains no secret material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpSecret {
    pub space_id: String,
    pub name: String,
    pub description: String,
    /// Canonical bound origin (`https://host:443`), or `None` when not yet bound.
    pub origin: Option<String>,
    pub allow_plain_http: bool,
    pub allow_stdio_env: bool,
    pub source_kind: SecretSourceKind,
    pub command: Option<CommandSource>,
    pub value_store: Option<ValueStoreKind>,
    /// `unknown`, `ok`, or `error`.
    pub last_status: String,
    pub last_error_code: Option<String>,
    pub last_resolved_at: Option<String>,
    pub inbox_suppressed: bool,
    pub created_at: String,
    pub updated_at: String,
    pub updated_by: String,
    /// When the current value or command was set (`None` while not set).
    pub source_set_at: Option<String>,
}

impl McpSecret {
    /// UI/tool state: `not_set`, `ok`, `error` (with `last_error_code`), or `unknown`
    /// (has a source but hasn't been used yet).
    pub fn state(&self) -> &'static str {
        if self.source_kind == SecretSourceKind::None {
            return "not_set";
        }
        match self.last_status.as_str() {
            "ok" => "ok",
            "error" => "error",
            _ => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretActorKind {
    User,
    RootBot,
    Maintainer,
    Session,
    System,
}

impl SecretActorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::RootBot => "root_bot",
            Self::Maintainer => "maintainer",
            Self::Session => "session",
            Self::System => "system",
        }
    }
}

/// Who performed a change, for the audit log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretActor {
    pub kind: SecretActorKind,
    /// Session id, `ui`, or `system`.
    pub id: String,
}

impl SecretActor {
    pub fn user() -> Self {
        Self {
            kind: SecretActorKind::User,
            id: "ui".to_string(),
        }
    }
    pub fn system() -> Self {
        Self {
            kind: SecretActorKind::System,
            id: "system".to_string(),
        }
    }
    pub fn label(&self) -> String {
        format!("{}:{}", self.kind.as_str(), self.id)
    }
}

/// One audit row. Never contains values, hashes, argv, or env values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SecretAuditEntry {
    pub id: i64,
    pub ts: String,
    pub space_id: String,
    pub name: String,
    pub action: String,
    pub actor_kind: String,
    pub actor_id: String,
    pub changed_fields: Vec<String>,
    pub source_kind: Option<String>,
}

/// Metadata patch for [`SecretManager::upsert`]. `None` leaves a field unchanged.
#[derive(Debug, Clone, Default)]
pub struct SecretMetaPatch {
    pub description: Option<String>,
    /// `Some(None)` unbinds; `Some(Some(url))` binds to the URL's origin.
    pub origin: Option<Option<String>>,
    pub allow_plain_http: Option<bool>,
    pub allow_stdio_env: Option<bool>,
}

/// Input for [`SecretManager::set_command`].
#[derive(Debug, Clone, Default)]
pub struct CommandInput {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub timeout_secs: Option<u64>,
    pub ttl_secs: Option<u64>,
}

/// Where a resolved value is about to be used.
#[derive(Debug, Clone, Copy)]
pub enum SecretDestination<'a> {
    /// An HTTP header of a request to this URL.
    Http { url: &'a str },
    /// A stdio MCP server's environment.
    StdioEnv,
}

/// Notifications for the embedding server (User Inbox changes).
#[derive(Debug, Clone)]
pub enum SecretNotice {
    InboxUpdated {
        item_id: Option<String>,
        space_id: String,
    },
}

pub type SecretNotifier = Arc<dyn Fn(SecretNotice) + Send + Sync>;

/// `mcp-secret:<space>:<name>` dedup key for the "secret not set" FYI inbox item.
pub fn secret_inbox_dedup_key(space_id: &str, name: &str) -> String {
    format!("mcp-secret:{space_id}:{name}")
}

/// Deep link for the Settings → Secrets page (navigation only; never performs actions).
pub fn secret_settings_link(space_id: &str, name: &str) -> String {
    format!("horsie://settings/secrets?space={space_id}&name={name}")
}

// ---------------------------------------------------------------------------
// Migration
// ---------------------------------------------------------------------------

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![table],
        |_| Ok(()),
    )
    .is_ok()
}

/// Moves rows of the removed `secret_policies` table into `mcp_secrets` (values unset) and drops
/// it. Idempotent: guarded by a `migrations` row and `table_exists`.
///
/// - one row per `(allowed space, alias)`; an empty `allowed_spaces` (admin-only) maps to the root
///   space, and the legacy root space id is canonicalized;
/// - spaces that no longer exist are skipped;
/// - the origin is kept only for a single exact host (bound as `https://<host>:443`).
pub(crate) fn migrate_secret_policies(conn: &mut Connection) -> horsie_core::Result<()> {
    let applied = conn
        .query_row(
            "SELECT 1 FROM migrations WHERE name = ?1",
            params![MCP_SECRETS_FROM_POLICIES_MIGRATION],
            |_| Ok(()),
        )
        .is_ok();
    if applied {
        return Ok(());
    }
    let err = |e: rusqlite::Error| {
        AgentError::Storage(format!("migration {MCP_SECRETS_FROM_POLICIES_MIGRATION}: {e}"))
    };
    let tx = write_tx(conn).map_err(err)?;
    if table_exists(&tx, "secret_policies") {
        let rows: Vec<(String, String, String, String, i64)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT alias, description, allowed_spaces_json, allowed_hosts_json, allow_stdio_env
                     FROM secret_policies",
                )
                .map_err(err)?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
                .map_err(err)?
                .filter_map(|r| r.ok())
                .collect()
        };
        let now = Utc::now().to_rfc3339();
        for (alias, description, spaces_json, hosts_json, stdio) in rows {
            if !is_valid_secret_alias(&alias) {
                continue;
            }
            let mut spaces: Vec<String> = serde_json::from_str(&spaces_json).unwrap_or_default();
            if spaces.is_empty() {
                spaces.push(ROOT_SPACE_ID.to_string());
            }
            let hosts: Vec<String> = serde_json::from_str(&hosts_json).unwrap_or_default();
            let origin = match hosts.as_slice() {
                [only] if !only.contains('*') => parse_secret_origin(&format!("https://{only}"))
                    .ok()
                    .map(|o| o.canonical()),
                _ => None,
            };
            let mut seen = HashSet::new();
            for raw_space in spaces {
                let space = if raw_space == LEGACY_ROOT_SPACE_ID {
                    ROOT_SPACE_ID.to_string()
                } else {
                    raw_space
                };
                if !seen.insert(space.clone()) {
                    continue;
                }
                let exists = space == ROOT_SPACE_ID
                    || tx
                        .query_row("SELECT 1 FROM spaces WHERE id = ?1", params![space], |_| Ok(()))
                        .is_ok();
                if !exists {
                    continue;
                }
                let inserted = tx
                    .execute(
                        "INSERT OR IGNORE INTO mcp_secrets
                         (space_id, name, description, origin, allow_stdio_env, source_kind,
                          created_at, updated_at, updated_by)
                         VALUES (?1, ?2, ?3, ?4, ?5, 'none', ?6, ?6, 'system:migration')",
                        params![space, alias, description, origin, stdio != 0, now],
                    )
                    .map_err(err)?;
                if inserted > 0 {
                    tx.execute(
                        "INSERT INTO mcp_secret_audit
                         (ts, space_id, name, action, actor_kind, actor_id, changed_fields, source_kind)
                         VALUES (?1, ?2, ?3, 'migrate', 'system', 'migration', '[]', 'none')",
                        params![now, space, alias],
                    )
                    .map_err(err)?;
                }
            }
        }
        tx.execute_batch("DROP TABLE secret_policies;").map_err(err)?;
    }
    tx.execute(
        "INSERT INTO migrations (name, applied_at) VALUES (?1, ?2)",
        params![MCP_SECRETS_FROM_POLICIES_MIGRATION, Utc::now().to_rfc3339()],
    )
    .map_err(err)?;
    tx.commit().map_err(err)
}

// ---------------------------------------------------------------------------
// SQLite CRUD
// ---------------------------------------------------------------------------

const SECRET_COLS: &str = "space_id, name, description, origin, allow_plain_http, allow_stdio_env,
    source_kind, command_json, value_store, last_status, last_error_code, last_resolved_at,
    inbox_suppressed, created_at, updated_at, updated_by, source_set_at";

fn secret_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<McpSecret> {
    let command_json: Option<String> = row.get(7)?;
    let value_store: Option<String> = row.get(8)?;
    Ok(McpSecret {
        space_id: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        origin: row.get(3)?,
        allow_plain_http: row.get::<_, i64>(4)? != 0,
        allow_stdio_env: row.get::<_, i64>(5)? != 0,
        source_kind: SecretSourceKind::parse(&row.get::<_, String>(6)?),
        command: command_json.and_then(|j| serde_json::from_str(&j).ok()),
        value_store: value_store.as_deref().and_then(ValueStoreKind::parse),
        last_status: row.get(9)?,
        last_error_code: row.get(10)?,
        last_resolved_at: row.get(11)?,
        inbox_suppressed: row.get::<_, i64>(12)? != 0,
        created_at: row.get(13)?,
        updated_at: row.get(14)?,
        updated_by: row.get(15)?,
        source_set_at: row.get(16)?,
    })
}

fn storage(e: rusqlite::Error) -> SecretError {
    SecretError::Storage(AgentError::Storage(format!("mcp secrets: {e}")))
}

impl SessionStore {
    pub fn get_mcp_secret(&self, space_id: &str, name: &str) -> Result<Option<McpSecret>, SecretError> {
        let conn = self.lock_db();
        conn.query_row(
            &format!("SELECT {SECRET_COLS} FROM mcp_secrets WHERE space_id = ?1 AND name = ?2"),
            params![space_id, name],
            secret_from_row,
        )
        .optional()
        .map_err(storage)
    }

    /// Lists secrets for one space, or all spaces when `space_id` is `None`.
    pub fn list_mcp_secrets(&self, space_id: Option<&str>) -> Result<Vec<McpSecret>, SecretError> {
        let conn = self.lock_db();
        let (sql, args): (String, Vec<String>) = match space_id {
            Some(s) => (
                format!("SELECT {SECRET_COLS} FROM mcp_secrets WHERE space_id = ?1 ORDER BY name"),
                vec![s.to_string()],
            ),
            None => (
                format!("SELECT {SECRET_COLS} FROM mcp_secrets ORDER BY space_id, name"),
                vec![],
            ),
        };
        let mut stmt = conn.prepare(&sql).map_err(storage)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), secret_from_row)
            .map_err(storage)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(storage)
    }

    /// Inserts an empty slot if absent. Returns `true` if a row was created.
    fn insert_mcp_secret_slot(
        &self,
        space_id: &str,
        name: &str,
        description: &str,
        actor: &SecretActor,
    ) -> Result<bool, SecretError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.lock_db();
        let n = conn
            .execute(
                "INSERT OR IGNORE INTO mcp_secrets
                 (space_id, name, description, source_kind, created_at, updated_at, updated_by)
                 VALUES (?1, ?2, ?3, 'none', ?4, ?4, ?5)",
                params![space_id, name, description, now, actor.label()],
            )
            .map_err(storage)?;
        Ok(n > 0)
    }

    fn save_mcp_secret(&self, s: &McpSecret) -> Result<(), SecretError> {
        let command_json = s
            .command
            .as_ref()
            .map(|c| serde_json::to_string(c).unwrap_or_default());
        let conn = self.lock_db();
        conn.execute(
            "INSERT INTO mcp_secrets
             (space_id, name, description, origin, allow_plain_http, allow_stdio_env, source_kind,
              command_json, value_store, last_status, last_error_code, last_resolved_at,
              inbox_suppressed, created_at, updated_at, updated_by, source_set_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
             ON CONFLICT(space_id, name) DO UPDATE SET
               source_set_at = excluded.source_set_at,
               description = excluded.description, origin = excluded.origin,
               allow_plain_http = excluded.allow_plain_http,
               allow_stdio_env = excluded.allow_stdio_env, source_kind = excluded.source_kind,
               command_json = excluded.command_json, value_store = excluded.value_store,
               last_status = excluded.last_status, last_error_code = excluded.last_error_code,
               last_resolved_at = excluded.last_resolved_at,
               inbox_suppressed = excluded.inbox_suppressed, updated_at = excluded.updated_at,
               updated_by = excluded.updated_by",
            params![
                s.space_id,
                s.name,
                s.description,
                s.origin,
                s.allow_plain_http,
                s.allow_stdio_env,
                s.source_kind.as_str(),
                command_json,
                s.value_store.map(|k| k.as_str()),
                s.last_status,
                s.last_error_code,
                s.last_resolved_at,
                s.inbox_suppressed,
                s.created_at,
                s.updated_at,
                s.updated_by,
                s.source_set_at,
            ],
        )
        .map_err(storage)?;
        Ok(())
    }

    fn delete_mcp_secret_row(&self, space_id: &str, name: &str) -> Result<bool, SecretError> {
        let conn = self.lock_db();
        let n = conn
            .execute(
                "DELETE FROM mcp_secrets WHERE space_id = ?1 AND name = ?2",
                params![space_id, name],
            )
            .map_err(storage)?;
        conn.execute(
            "DELETE FROM mcp_secret_values WHERE space_id = ?1 AND name = ?2",
            params![space_id, name],
        )
        .map_err(storage)?;
        Ok(n > 0)
    }

    /// Updates only the status columns, and only when they change. Returns `true` if changed.
    fn record_mcp_secret_status(
        &self,
        space_id: &str,
        name: &str,
        status: &str,
        code: Option<&str>,
    ) -> Result<bool, SecretError> {
        let conn = self.lock_db();
        let now = Utc::now().to_rfc3339();
        let n = conn
            .execute(
                "UPDATE mcp_secrets SET last_status = ?3, last_error_code = ?4,
                   last_resolved_at = CASE WHEN ?3 = 'ok' THEN ?5 ELSE last_resolved_at END
                 WHERE space_id = ?1 AND name = ?2
                   AND (last_status IS NOT ?3 OR last_error_code IS NOT ?4)",
                params![space_id, name, status, code, now],
            )
            .map_err(storage)?;
        if n == 0 && status == "ok" {
            // Keep `last_resolved_at` fresh, at most once a minute.
            let _ = conn.execute(
                "UPDATE mcp_secrets SET last_resolved_at = ?3
                 WHERE space_id = ?1 AND name = ?2
                   AND (last_resolved_at IS NULL OR last_resolved_at < ?4)",
                params![
                    space_id,
                    name,
                    now,
                    (Utc::now() - chrono::Duration::seconds(60)).to_rfc3339()
                ],
            );
        }
        Ok(n > 0)
    }

    fn insert_mcp_secret_audit(
        &self,
        space_id: &str,
        name: &str,
        action: &str,
        actor: &SecretActor,
        changed_fields: &[&str],
        source_kind: Option<SecretSourceKind>,
    ) -> Result<(), SecretError> {
        let conn = self.lock_db();
        conn.execute(
            "INSERT INTO mcp_secret_audit
             (ts, space_id, name, action, actor_kind, actor_id, changed_fields, source_kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                Utc::now().to_rfc3339(),
                space_id,
                name,
                action,
                actor.kind.as_str(),
                actor.id,
                serde_json::to_string(changed_fields).unwrap_or_else(|_| "[]".into()),
                source_kind.map(|k| k.as_str()),
            ],
        )
        .map_err(storage)?;
        conn.execute(
            "DELETE FROM mcp_secret_audit WHERE id <= (SELECT MAX(id) FROM mcp_secret_audit) - ?1",
            params![MAX_AUDIT_ROWS],
        )
        .map_err(storage)?;
        Ok(())
    }

    /// Newest-first audit rows, optionally filtered by space and name.
    pub fn list_mcp_secret_audit(
        &self,
        space_id: Option<&str>,
        name: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SecretAuditEntry>, SecretError> {
        let conn = self.lock_db();
        let mut stmt = conn
            .prepare(
                "SELECT id, ts, space_id, name, action, actor_kind, actor_id, changed_fields, source_kind
                 FROM mcp_secret_audit
                 WHERE (?1 IS NULL OR space_id = ?1) AND (?2 IS NULL OR name = ?2)
                 ORDER BY id DESC LIMIT ?3",
            )
            .map_err(storage)?;
        let rows = stmt
            .query_map(params![space_id, name, limit.clamp(1, 500) as i64], |r| {
                let fields: String = r.get(7)?;
                Ok(SecretAuditEntry {
                    id: r.get(0)?,
                    ts: r.get(1)?,
                    space_id: r.get(2)?,
                    name: r.get(3)?,
                    action: r.get(4)?,
                    actor_kind: r.get(5)?,
                    actor_id: r.get(6)?,
                    changed_fields: serde_json::from_str(&fields).unwrap_or_default(),
                    source_kind: r.get(8)?,
                })
            })
            .map_err(storage)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(storage)
    }

    /// Random per-data-dir id used in keyring account names, so isolated instances (verify
    /// builds, tests) never touch the live app's keyring items.
    pub fn mcp_secret_install_id(&self) -> Result<String, SecretError> {
        let conn = self.lock_db();
        if let Some(id) = conn
            .query_row(
                "SELECT value FROM mcp_secret_meta WHERE key = 'install_id'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(storage)?
        {
            return Ok(id);
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        conn.execute(
            "INSERT OR IGNORE INTO mcp_secret_meta (key, value) VALUES ('install_id', ?1)",
            params![id],
        )
        .map_err(storage)?;
        conn.query_row(
            "SELECT value FROM mcp_secret_meta WHERE key = 'install_id'",
            [],
            |r| r.get::<_, String>(0),
        )
        .map_err(storage)
    }

    fn db_secret_value_get(&self, space_id: &str, name: &str) -> Result<Option<SecretValue>, SecretError> {
        let conn = self.lock_db();
        conn.query_row(
            "SELECT value FROM mcp_secret_values WHERE space_id = ?1 AND name = ?2",
            params![space_id, name],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map(|v| v.map(SecretValue::new))
        .map_err(storage)
    }

    fn db_secret_value_set(&self, space_id: &str, name: &str, value: &SecretValue) -> Result<(), SecretError> {
        let conn = self.lock_db();
        conn.execute(
            "INSERT INTO mcp_secret_values (space_id, name, value) VALUES (?1, ?2, ?3)
             ON CONFLICT(space_id, name) DO UPDATE SET value = excluded.value",
            params![space_id, name, value.expose()],
        )
        .map_err(storage)?;
        Ok(())
    }

    fn db_secret_value_delete(&self, space_id: &str, name: &str) -> Result<(), SecretError> {
        let conn = self.lock_db();
        conn.execute(
            "DELETE FROM mcp_secret_values WHERE space_id = ?1 AND name = ?2",
            params![space_id, name],
        )
        .map_err(storage)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Value stores
// ---------------------------------------------------------------------------

/// Backend for value-kind secrets. Errors are codes only.
pub trait SecretValueStore: Send + Sync {
    fn kind(&self) -> ValueStoreKind;
    fn get(&self, space_id: &str, name: &str) -> Result<Option<SecretValue>, SecretErrorCode>;
    fn set(&self, space_id: &str, name: &str, value: &SecretValue) -> Result<(), SecretErrorCode>;
    fn delete(&self, space_id: &str, name: &str) -> Result<(), SecretErrorCode>;
}

/// Stores values in `horsie.db` (`mcp_secret_values`): used when no keyring backend exists
/// (Linux / headless) or with `HORSIE_SECRETS_STORE=db`. Same trust level as provider API keys.
pub struct DbValueStore {
    store: Arc<SessionStore>,
}

impl DbValueStore {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }
}

impl SecretValueStore for DbValueStore {
    fn kind(&self) -> ValueStoreKind {
        ValueStoreKind::Db
    }
    fn get(&self, space_id: &str, name: &str) -> Result<Option<SecretValue>, SecretErrorCode> {
        self.store
            .db_secret_value_get(space_id, name)
            .map_err(|_| SecretErrorCode::StoreError)
    }
    fn set(&self, space_id: &str, name: &str, value: &SecretValue) -> Result<(), SecretErrorCode> {
        self.store
            .db_secret_value_set(space_id, name, value)
            .map_err(|_| SecretErrorCode::StoreError)
    }
    fn delete(&self, space_id: &str, name: &str) -> Result<(), SecretErrorCode> {
        self.store
            .db_secret_value_delete(space_id, name)
            .map_err(|_| SecretErrorCode::StoreError)
    }
}

/// OS keyring (macOS Keychain, Windows Credential Manager).
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub struct KeyringValueStore {
    install_id: String,
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
impl KeyringValueStore {
    pub fn new(install_id: String) -> Self {
        Self { install_id }
    }
    fn entry(&self, space_id: &str, name: &str) -> Result<keyring::Entry, SecretErrorCode> {
        keyring::Entry::new(
            SECRET_KEYRING_SERVICE,
            &format!("{}/{space_id}/{name}", self.install_id),
        )
        .map_err(|_| SecretErrorCode::KeyringUnavailable)
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
impl SecretValueStore for KeyringValueStore {
    fn kind(&self) -> ValueStoreKind {
        ValueStoreKind::Keyring
    }
    fn get(&self, space_id: &str, name: &str) -> Result<Option<SecretValue>, SecretErrorCode> {
        match self.entry(space_id, name)?.get_password() {
            Ok(v) => Ok(Some(SecretValue::new(v))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(SecretErrorCode::KeyringUnavailable),
        }
    }
    fn set(&self, space_id: &str, name: &str, value: &SecretValue) -> Result<(), SecretErrorCode> {
        self.entry(space_id, name)?
            .set_password(value.expose())
            .map_err(|_| SecretErrorCode::KeyringUnavailable)
    }
    fn delete(&self, space_id: &str, name: &str) -> Result<(), SecretErrorCode> {
        match self.entry(space_id, name)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(SecretErrorCode::KeyringUnavailable),
        }
    }
}

/// Returned when the OS keyring was selected, but startup could not initialize its namespace
/// (e.g. reading `mcp_secret_install_id()` failed). Fails closed with `keyring_unavailable`
/// instead of silently falling back to `DbValueStore` (Design v3).
#[cfg(any(target_os = "macos", target_os = "windows", test))]
struct UnavailableKeyringStore;

#[cfg(any(target_os = "macos", target_os = "windows", test))]
impl SecretValueStore for UnavailableKeyringStore {
    fn kind(&self) -> ValueStoreKind {
        ValueStoreKind::Keyring
    }
    fn get(&self, _space_id: &str, _name: &str) -> Result<Option<SecretValue>, SecretErrorCode> {
        Err(SecretErrorCode::KeyringUnavailable)
    }
    fn set(&self, _space_id: &str, _name: &str, _value: &SecretValue) -> Result<(), SecretErrorCode> {
        Err(SecretErrorCode::KeyringUnavailable)
    }
    fn delete(&self, _space_id: &str, _name: &str) -> Result<(), SecretErrorCode> {
        Err(SecretErrorCode::KeyringUnavailable)
    }
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
fn keyring_or_unavailable(
    install_id: Result<String, SecretError>,
) -> Arc<dyn SecretValueStore> {
    match install_id {
        Ok(id) => {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            {
                Arc::new(KeyringValueStore::new(id))
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            {
                let _ = id;
                Arc::new(UnavailableKeyringStore)
            }
        }
        Err(err) => {
            tracing::error!(
                error = %err,
                "mcp secrets: could not read install id; refusing to fall back to DB store (keyring_unavailable)"
            );
            Arc::new(UnavailableKeyringStore)
        }
    }
}

/// Picks the value store. `HORSIE_SECRETS_STORE=db|keyring` wins; otherwise the OS keyring when
/// `prefer_keyring` (the desktop app) and one is compiled in (macOS, Windows), else the DB
/// (headless servers, Linux, test servers). A keyring *error* (including failing to read the
/// install id on startup) surfaces as `keyring_unavailable`: there is no silent fallback.
pub fn default_value_store(
    store: &Arc<SessionStore>,
    prefer_keyring: bool,
) -> Arc<dyn SecretValueStore> {
    let forced = std::env::var(SECRETS_STORE_ENV).ok();
    let use_keyring = match forced.as_deref().map(str::trim) {
        Some("db") => false,
        Some("keyring") => true,
        _ => prefer_keyring,
    };
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    if use_keyring {
        return keyring_or_unavailable(store.mcp_secret_install_id());
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    if use_keyring {
        tracing::info!("mcp secrets: no OS keyring backend on this platform; using the DB store");
    }
    Arc::new(DbValueStore::new(store.clone()))
}

// ---------------------------------------------------------------------------
// Command runner
// ---------------------------------------------------------------------------

fn extra_command_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
        "/usr/sbin",
        "/sbin",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join("bin"));
    }
    dirs
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Resolves `argv[0]` to an absolute executable path at save time: absolute paths are checked
/// as-is; bare names are searched on the server's `PATH` plus common install dirs (the launchd
/// app `PATH` is minimal, so Homebrew tools would otherwise be missing).
pub fn resolve_command_path(program: &str) -> Option<PathBuf> {
    let p = Path::new(program);
    if p.is_absolute() {
        return is_executable_file(p).then(|| p.to_path_buf());
    }
    if program.contains('/') || program.contains('\\') {
        return None;
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.extend(extra_command_dirs());
    #[cfg(windows)]
    let names: Vec<String> = ["", ".exe", ".cmd", ".bat"]
        .iter()
        .map(|ext| format!("{program}{ext}"))
        .collect();
    #[cfg(not(windows))]
    let names: Vec<String> = vec![program.to_string()];
    for dir in dirs {
        if !dir.is_absolute() {
            continue;
        }
        for name in &names {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Runs a credential-helper command: argv (no shell), cleared env plus [`COMMAND_ENV_ALLOWLIST`]
/// and the resolved `env` references, `$HOME` as cwd, stdin `/dev/null`, stderr discarded, its own
/// process group (killed on timeout), stdout capped at [`MAX_COMMAND_OUTPUT_BYTES`]. One trailing
/// newline is stripped. Errors are codes only: output and stderr never leave this function.
pub async fn run_command_source(
    cmd: &CommandSource,
    env: Vec<(String, SecretValue)>,
) -> Result<SecretValue, SecretErrorCode> {
    let Some(program) = cmd.argv.first() else {
        return Err(SecretErrorCode::CommandNotFound);
    };
    let mut command = tokio::process::Command::new(program);
    command
        .args(&cmd.argv[1..])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for key in COMMAND_ENV_ALLOWLIST {
        if let Some(v) = std::env::var_os(key) {
            command.env(key, v);
        }
    }
    for (k, v) in &env {
        command.env(k, v.expose());
    }
    let cwd = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    command.current_dir(cwd);
    #[cfg(unix)]
    command.process_group(0);

    let mut child = command.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => SecretErrorCode::CommandNotFound,
        _ => SecretErrorCode::CommandSpawnFailed,
    })?;
    let pid = child.id();
    let mut stdout = child.stdout.take().ok_or(SecretErrorCode::CommandSpawnFailed)?;
    let timeout = Duration::from_secs(cmd.timeout_secs.clamp(1, MAX_COMMAND_TIMEOUT_SECS));

    let run = async {
        let mut buf = Vec::with_capacity(256);
        let mut limited = (&mut stdout).take(MAX_COMMAND_OUTPUT_BYTES as u64 + 1);
        limited
            .read_to_end(&mut buf)
            .await
            .map_err(|_| SecretErrorCode::CommandSpawnFailed)?;
        if buf.len() > MAX_COMMAND_OUTPUT_BYTES {
            return Err(SecretErrorCode::CommandOutputTooLarge);
        }
        let status = child.wait().await.map_err(|_| SecretErrorCode::CommandSpawnFailed)?;
        Ok((buf, status))
    };

    let (mut buf, status) = match tokio::time::timeout(timeout, run).await {
        Ok(Ok(v)) => v,
        Ok(Err(code)) => {
            crate::background_jobs::terminate_process_group(pid, &mut child).await;
            return Err(code);
        }
        Err(_) => {
            crate::background_jobs::terminate_process_group(pid, &mut child).await;
            return Err(SecretErrorCode::CommandTimeout);
        }
    };
    if !status.success() {
        buf.iter_mut().for_each(|b| *b = 0);
        return Err(match status.code() {
            Some(code) => SecretErrorCode::CommandExit(code),
            None => SecretErrorCode::CommandKilled,
        });
    }
    if buf.ends_with(b"\r\n") {
        buf.truncate(buf.len() - 2);
    } else if buf.ends_with(b"\n") {
        buf.truncate(buf.len() - 1);
    }
    if buf.is_empty() {
        return Err(SecretErrorCode::CommandOutputEmpty);
    }
    if buf.len() < MIN_SCRUB_SECRET_BYTES {
        buf.iter_mut().for_each(|b| *b = 0);
        return Err(SecretErrorCode::CommandOutputTooShort);
    }
    match String::from_utf8(buf) {
        Ok(s) => Ok(SecretValue::new(s)),
        Err(err) => {
            // Zero the bytes without formatting the error (its Debug form contains them).
            let mut bytes = err.into_bytes();
            bytes.iter_mut().for_each(|b| *b = 0);
            Err(SecretErrorCode::CommandOutputInvalidUtf8)
        }
    }
}

// ---------------------------------------------------------------------------
// SecretManager
// ---------------------------------------------------------------------------

type Key = (String, String);

enum CacheEntry {
    Value {
        value: SecretValue,
        expires: Option<Instant>,
    },
    Failure {
        code: SecretErrorCode,
        until: Instant,
    },
}

/// Resolves `{{secret:<name>}}` handles for MCP connections and performs all store writes
/// (each write is audited). Callers enforce who may write.
pub struct SecretManager {
    store: Arc<SessionStore>,
    values: Arc<dyn SecretValueStore>,
    cache: StdMutex<HashMap<Key, CacheEntry>>,
    flights: StdMutex<HashMap<Key, Arc<tokio::sync::Mutex<()>>>>,
    /// `(space, name)` pairs whose inbox item was raised by this process.
    inbox_raised: StdMutex<HashSet<Key>>,
    notifier: StdRwLock<Option<SecretNotifier>>,
}

impl std::fmt::Debug for SecretManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretManager")
            .field("value_store", &self.values.kind().as_str())
            .finish()
    }
}

fn key(space_id: &str, name: &str) -> Key {
    (space_id.to_string(), name.to_string())
}

fn invalid(msg: &str) -> SecretError {
    SecretError::Invalid(msg.to_string())
}

impl SecretManager {
    pub fn new(store: Arc<SessionStore>, values: Arc<dyn SecretValueStore>) -> Arc<Self> {
        Arc::new(Self {
            store,
            values,
            cache: StdMutex::new(HashMap::new()),
            flights: StdMutex::new(HashMap::new()),
            inbox_raised: StdMutex::new(HashSet::new()),
            notifier: StdRwLock::new(None),
        })
    }

    /// Manager with [`default_value_store`] (`prefer_keyring`: the desktop app).
    pub fn with_default_store(store: Arc<SessionStore>, prefer_keyring: bool) -> Arc<Self> {
        let values = default_value_store(&store, prefer_keyring);
        Self::new(store, values)
    }

    pub fn value_store_kind(&self) -> ValueStoreKind {
        self.values.kind()
    }

    pub fn store(&self) -> &Arc<SessionStore> {
        &self.store
    }

    pub fn set_notifier(&self, notifier: SecretNotifier) {
        *self.notifier.write().unwrap_or_else(|e| e.into_inner()) = Some(notifier);
    }

    fn notify(&self, notice: SecretNotice) {
        let n = self.notifier.read().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(n) = n {
            n(notice);
        }
    }

    /// Drops cached values/failures for one secret and for every command secret whose `env`
    /// references it (after any write, or an upstream 401/403).
    pub fn invalidate(&self, space_id: &str, name: &str) {
        let dependents = self.dependents(space_id, name);
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.remove(&key(space_id, name));
        for dep in dependents {
            cache.remove(&key(space_id, &dep));
        }
    }

    /// Command secrets in `space_id` whose `env` references `name`.
    pub fn dependents(&self, space_id: &str, name: &str) -> Vec<String> {
        self.store
            .list_mcp_secrets(Some(space_id))
            .unwrap_or_default()
            .into_iter()
            .filter(|s| {
                s.command.as_ref().is_some_and(|c| {
                    c.env
                        .values()
                        .any(|v| parse_exact_secret_handle(v).as_deref() == Some(name))
                })
            })
            .map(|s| s.name)
            .collect()
    }

    fn validate_name(name: &str) -> Result<(), SecretError> {
        if is_valid_secret_alias(name) {
            Ok(())
        } else {
            Err(SecretError::InvalidAlias(
                "names must match ^[a-z][a-z0-9._-]{1,63}$".to_string(),
            ))
        }
    }

    fn ensure_space(&self, space_id: &str) -> Result<(), SecretError> {
        if space_id == ROOT_SPACE_ID {
            return Ok(());
        }
        match self.store.get_space(space_id) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(SecretError::NotFound("space".to_string())),
            Err(e) => Err(SecretError::Storage(e)),
        }
    }

    fn get_existing(&self, space_id: &str, name: &str) -> Result<McpSecret, SecretError> {
        self.store
            .get_mcp_secret(space_id, name)?
            .ok_or_else(|| SecretError::NotFound("secret".to_string()))
    }

    // -- Reads --------------------------------------------------------------

    pub fn list(&self, space_id: Option<&str>) -> Result<Vec<McpSecret>, SecretError> {
        self.store.list_mcp_secrets(space_id)
    }

    pub fn get(&self, space_id: &str, name: &str) -> Result<Option<McpSecret>, SecretError> {
        self.store.get_mcp_secret(space_id, name)
    }

    pub fn audit(
        &self,
        space_id: Option<&str>,
        name: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SecretAuditEntry>, SecretError> {
        self.store.list_mcp_secret_audit(space_id, name, limit)
    }

    // -- Writes (callers enforce authorization) ------------------------------

    /// Creates an empty slot if absent. Never changes an existing secret. Returns
    /// `(secret, created)`.
    pub fn declare(
        &self,
        space_id: &str,
        name: &str,
        description: &str,
        actor: &SecretActor,
    ) -> Result<(McpSecret, bool), SecretError> {
        Self::validate_name(name)?;
        self.ensure_space(space_id)?;
        let description: String = description.trim().chars().take(500).collect();
        let created = self
            .store
            .insert_mcp_secret_slot(space_id, name, &description, actor)?;
        if created {
            self.store.insert_mcp_secret_audit(
                space_id,
                name,
                "declare",
                actor,
                &["description"],
                Some(SecretSourceKind::None),
            )?;
        }
        Ok((self.get_existing(space_id, name)?, created))
    }

    /// Creates or updates metadata (description, origin, plain-HTTP and stdio opt-ins).
    pub fn upsert(
        &self,
        space_id: &str,
        name: &str,
        patch: SecretMetaPatch,
        actor: &SecretActor,
    ) -> Result<McpSecret, SecretError> {
        Self::validate_name(name)?;
        self.ensure_space(space_id)?;
        // Validate on an in-memory copy first; nothing is written if validation fails.
        let existing = self.store.get_mcp_secret(space_id, name)?;
        let created = existing.is_none();
        let now = Utc::now().to_rfc3339();
        let mut s = existing.unwrap_or_else(|| McpSecret {
            space_id: space_id.to_string(),
            name: name.to_string(),
            description: String::new(),
            origin: None,
            allow_plain_http: false,
            allow_stdio_env: false,
            source_kind: SecretSourceKind::None,
            command: None,
            value_store: None,
            last_status: "unknown".into(),
            last_error_code: None,
            last_resolved_at: None,
            inbox_suppressed: false,
            created_at: now.clone(),
            updated_at: now,
            updated_by: actor.label(),
            source_set_at: None,
        });
        let mut changed: Vec<&str> = Vec::new();
        if let Some(d) = patch.description {
            let d: String = d.trim().chars().take(500).collect();
            if d != s.description {
                s.description = d;
                changed.push("description");
            }
        }
        if let Some(p) = patch.allow_plain_http
            && p != s.allow_plain_http
        {
            s.allow_plain_http = p;
            changed.push("allow_plain_http");
        }
        if let Some(p) = patch.allow_stdio_env
            && p != s.allow_stdio_env
        {
            s.allow_stdio_env = p;
            changed.push("allow_stdio_env");
        }
        if let Some(origin) = patch.origin {
            let canonical = match origin.as_deref().map(str::trim).filter(|o| !o.is_empty()) {
                None => None,
                Some(raw) => Some(parse_secret_origin(raw)?.canonical()),
            };
            if canonical != s.origin {
                s.origin = canonical;
                changed.push("origin");
            }
        }
        if let Some(origin) = s.origin.as_deref() {
            let o = parse_secret_origin(origin)?;
            if o.is_plain_http() && !o.is_loopback() && !s.allow_plain_http {
                return Err(invalid(
                    "plain http:// origins are only allowed for loopback hosts unless allow_plain_http is set",
                ));
            }
        }
        if changed.is_empty() && !created {
            return Ok(s);
        }
        s.updated_at = Utc::now().to_rfc3339();
        s.updated_by = actor.label();
        self.store.save_mcp_secret(&s)?;
        self.invalidate(space_id, name);
        self.store.insert_mcp_secret_audit(
            space_id,
            name,
            if created { "create" } else { "update" },
            actor,
            &changed,
            Some(s.source_kind),
        )?;
        Ok(s)
    }

    /// Sets a literal value (user only: Settings / REST). Replaces any command source.
    pub fn set_value(
        &self,
        space_id: &str,
        name: &str,
        value: SecretValue,
        actor: &SecretActor,
    ) -> Result<McpSecret, SecretError> {
        Self::validate_name(name)?;
        self.ensure_space(space_id)?;
        if value.len() < MIN_SCRUB_SECRET_BYTES {
            return Err(invalid(
                "values must be at least 8 bytes (shorter values can't be redacted from output)",
            ));
        }
        if value.len() > MAX_VALUE_BYTES {
            return Err(invalid("values must be at most 64 KiB"));
        }
        if value.expose().contains('\0') {
            return Err(invalid("values must not contain NUL bytes"));
        }
        // Snapshot any prior value in `self.values` so we can roll back if the subsequent
        // SQLite metadata write fails.
        let prior_value = self.values.get(space_id, name).ok().flatten();
        self.values
            .set(space_id, name, &value)
            .map_err(|code| SecretError::resolve(name, code))?;
        let persist = (|| -> Result<(McpSecret, bool, Option<ValueStoreKind>), SecretError> {
            let created = self.store.insert_mcp_secret_slot(space_id, name, "", actor)?;
            let mut s = self.get_existing(space_id, name)?;
            let previous_store = s.value_store;
            s.source_kind = SecretSourceKind::Value;
            s.source_set_at = Some(Utc::now().to_rfc3339());
            s.command = None;
            s.value_store = Some(self.values.kind());
            s.inbox_suppressed = false;
            s.last_status = "unknown".into();
            s.last_error_code = None;
            s.updated_at = Utc::now().to_rfc3339();
            s.updated_by = actor.label();
            self.store.save_mcp_secret(&s)?;
            Ok((s, created, previous_store))
        })();
        let (s, created, previous_store) = match persist {
            Ok(v) => v,
            Err(err) => {
                let rollback_res = match &prior_value {
                    Some(prev) => self.values.set(space_id, name, prev),
                    None => self.values.delete(space_id, name),
                };
                if let Err(code) = rollback_res {
                    tracing::warn!(
                        space_id,
                        name,
                        code = %code.as_code(),
                        "mcp secrets: failed to roll back value store after SQLite write error"
                    );
                }
                return Err(err);
            }
        };
        // A value kept earlier in a different store (e.g. the DB before the keyring) is removed
        // only after SQLite commits, so no orphaned plaintext copy stays behind.
        if let Some(previous) = previous_store
            && previous != self.values.kind()
        {
            self.delete_stored_value(space_id, name, previous);
        }
        self.invalidate(space_id, name);
        self.store.insert_mcp_secret_audit(
            space_id,
            name,
            "set_value",
            actor,
            if created { &["value", "created"] } else { &["value"] },
            Some(SecretSourceKind::Value),
        )?;
        Ok(s)
    }

    /// Validates and stores a command source. Replaces (and deletes) any stored value.
    pub fn set_command(
        &self,
        space_id: &str,
        name: &str,
        input: CommandInput,
        actor: &SecretActor,
    ) -> Result<McpSecret, SecretError> {
        Self::validate_name(name)?;
        self.ensure_space(space_id)?;
        let cmd = self.validate_command(space_id, name, input)?;
        let created = self.store.insert_mcp_secret_slot(space_id, name, "", actor)?;
        let mut s = self.get_existing(space_id, name)?;
        if s.source_kind == SecretSourceKind::Value
            && let Some(kind) = s.value_store
        {
            self.delete_stored_value(space_id, name, kind);
        }
        s.source_kind = SecretSourceKind::Command;
        s.source_set_at = Some(Utc::now().to_rfc3339());
        s.command = Some(cmd);
        s.value_store = None;
        s.inbox_suppressed = false;
        s.last_status = "unknown".into();
        s.last_error_code = None;
        s.updated_at = Utc::now().to_rfc3339();
        s.updated_by = actor.label();
        self.store.save_mcp_secret(&s)?;
        self.invalidate(space_id, name);
        self.store.insert_mcp_secret_audit(
            space_id,
            name,
            "set_command",
            actor,
            if created { &["command", "created"] } else { &["command"] },
            Some(SecretSourceKind::Command),
        )?;
        Ok(s)
    }

    fn validate_command(
        &self,
        space_id: &str,
        name: &str,
        input: CommandInput,
    ) -> Result<CommandSource, SecretError> {
        if input.argv.is_empty() {
            return Err(invalid("argv must not be empty"));
        }
        if input.argv.len() > MAX_COMMAND_ARGS {
            return Err(invalid("argv has too many entries"));
        }
        if input
            .argv
            .iter()
            .any(|a| a.len() > MAX_COMMAND_ARG_BYTES || a.contains('\0'))
        {
            return Err(invalid("argv entries must be at most 4 KiB and contain no NUL bytes"));
        }
        if input.argv.iter().any(|a| a.contains(crate::secrets::SECRET_HANDLE_PREFIX)) {
            return Err(invalid(
                "secret handles are not supported in argv; pass them through env instead",
            ));
        }
        let program = resolve_command_path(input.argv[0].trim())
            .ok_or_else(|| invalid("argv[0] was not found as an executable (give an absolute path)"))?;
        let mut argv = input.argv;
        argv[0] = program.to_string_lossy().into_owned();

        if input.env.len() > MAX_COMMAND_ENV {
            return Err(invalid("env has too many entries"));
        }
        for (k, v) in &input.env {
            let valid_key = !k.is_empty()
                && k.len() <= 128
                && k.bytes().next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
            if !valid_key {
                return Err(invalid("env keys must match ^[A-Za-z_][A-Za-z0-9_]*$"));
            }
            let Some(ref_name) = parse_exact_secret_handle(v.trim()) else {
                return Err(invalid(
                    "env values must be a single {{secret:<name>}} reference to a value secret in the same space; literal values are not accepted",
                ));
            };
            if ref_name == name {
                return Err(invalid("a command can't reference its own secret"));
            }
            // Injecting a value into a child process env *is* stdio-env use, so the referenced
            // secret must have opted in (its origin binding doesn't apply to a command).
            match self.store.get_mcp_secret(space_id, &ref_name)? {
                Some(r) if r.source_kind == SecretSourceKind::Value && r.allow_stdio_env => {}
                _ => {
                    return Err(invalid(
                        "env references must point at an existing value secret in the same space that has allow_stdio_env enabled",
                    ));
                }
            }
        }
        let timeout_secs = input.timeout_secs.unwrap_or(DEFAULT_COMMAND_TIMEOUT_SECS);
        if !(1..=MAX_COMMAND_TIMEOUT_SECS).contains(&timeout_secs) {
            return Err(invalid("timeout_secs must be between 1 and 60"));
        }
        let ttl_secs = input.ttl_secs.unwrap_or(DEFAULT_COMMAND_TTL_SECS);
        if ttl_secs > MAX_COMMAND_TTL_SECS {
            return Err(invalid("ttl_secs must be at most 86400"));
        }
        Ok(CommandSource {
            argv,
            env: input
                .env
                .into_iter()
                .map(|(k, v)| (k, v.trim().to_string()))
                .collect(),
            timeout_secs,
            ttl_secs,
        })
    }

    fn delete_stored_value(&self, space_id: &str, name: &str, kind: ValueStoreKind) {
        let result = if kind == self.values.kind() {
            self.values.delete(space_id, name)
        } else if kind == ValueStoreKind::Db {
            self.store
                .db_secret_value_delete(space_id, name)
                .map_err(|_| SecretErrorCode::StoreError)
        } else {
            Err(SecretErrorCode::KeyringUnavailable)
        };
        if let Err(code) = result {
            tracing::warn!(space_id, name, code = %code, "mcp secrets: could not delete stored value");
        }
    }

    /// Removes the value or command but keeps the slot. A user's clear suppresses the
    /// "not set" inbox item until a source is set again.
    pub fn clear(&self, space_id: &str, name: &str, actor: &SecretActor) -> Result<McpSecret, SecretError> {
        let mut s = self.get_existing(space_id, name)?;
        if s.source_kind == SecretSourceKind::Value
            && let Some(kind) = s.value_store
        {
            self.delete_stored_value(space_id, name, kind);
        }
        let previous = s.source_kind;
        s.source_kind = SecretSourceKind::None;
        s.source_set_at = None;
        s.command = None;
        s.value_store = None;
        s.last_status = "unknown".into();
        s.last_error_code = None;
        s.inbox_suppressed = actor.kind == SecretActorKind::User;
        s.updated_at = Utc::now().to_rfc3339();
        s.updated_by = actor.label();
        self.store.save_mcp_secret(&s)?;
        self.invalidate(space_id, name);
        self.dismiss_inbox(space_id, name, "Secret cleared");
        self.store.insert_mcp_secret_audit(
            space_id,
            name,
            "clear",
            actor,
            &[previous.as_str()],
            Some(SecretSourceKind::None),
        )?;
        Ok(s)
    }

    /// Deletes the secret and its stored value. Returns `false` if it didn't exist.
    pub fn delete(&self, space_id: &str, name: &str, actor: &SecretActor) -> Result<bool, SecretError> {
        let Some(s) = self.store.get_mcp_secret(space_id, name)? else {
            return Ok(false);
        };
        if let Some(kind) = s.value_store {
            self.delete_stored_value(space_id, name, kind);
        }
        let deleted = self.store.delete_mcp_secret_row(space_id, name)?;
        self.invalidate(space_id, name);
        self.dismiss_inbox(space_id, name, "Secret deleted");
        self.store
            .insert_mcp_secret_audit(space_id, name, "delete", actor, &[], None)?;
        Ok(deleted)
    }

    /// Deletes every secret of a space (call before deleting the space) so keyring items don't
    /// outlive it.
    pub fn purge_space(&self, space_id: &str) -> Result<(), SecretError> {
        for s in self.store.list_mcp_secrets(Some(space_id))? {
            self.delete(space_id, &s.name, &SecretActor::system())?;
        }
        Ok(())
    }

    // -- Resolution ---------------------------------------------------------

    /// Resolves one secret for `destination`. Missing secrets are auto-declared (empty slot, no
    /// origin). Records status changes and raises/resolves the "not set" inbox item.
    pub async fn resolve(
        &self,
        space_id: &str,
        name: &str,
        destination: SecretDestination<'_>,
    ) -> Result<SecretValue, SecretError> {
        Self::validate_name(name)?;
        let result = self.resolve_inner(space_id, name, destination).await;
        match &result {
            Ok(_) => self.record_ok(space_id, name),
            Err(code) => self.record_failure(space_id, name, code),
        }
        result.map_err(|code| SecretError::resolve(name, code))
    }

    async fn resolve_inner(
        &self,
        space_id: &str,
        name: &str,
        destination: SecretDestination<'_>,
    ) -> Result<SecretValue, SecretErrorCode> {
        let s = match self.store.get_mcp_secret(space_id, name) {
            Ok(Some(s)) => s,
            Ok(None) => {
                // Auto-declare on first reference (no origin, no stdio opt-in).
                if self.ensure_space(space_id).is_ok() {
                    let _ = self.declare(space_id, name, "", &SecretActor::system());
                }
                return Err(SecretErrorCode::NotSet);
            }
            Err(_) => return Err(SecretErrorCode::StoreError),
        };
        // "Not set" comes first: it's the first thing the user has to fix.
        if s.source_kind == SecretSourceKind::None {
            return Err(SecretErrorCode::NotSet);
        }
        match destination {
            SecretDestination::Http { url } => {
                let Some(bound) = s.origin.as_deref() else {
                    return Err(SecretErrorCode::HostUnset);
                };
                let target = parse_secret_origin(url).map_err(|_| SecretErrorCode::HostMismatch)?;
                if target.canonical() != bound {
                    return Err(SecretErrorCode::HostMismatch);
                }
                if target.is_plain_http() && !target.is_loopback() && !s.allow_plain_http {
                    return Err(SecretErrorCode::PlainHttpNotAllowed);
                }
            }
            SecretDestination::StdioEnv => {
                if !s.allow_stdio_env {
                    return Err(SecretErrorCode::StdioNotAllowed);
                }
            }
        }
        let value = self.load_value(&s).await?;
        if matches!(destination, SecretDestination::Http { .. })
            && value.expose().bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            return Err(SecretErrorCode::ValueInvalidHeader);
        }
        Ok(value)
    }

    /// Loads the value for `s` from the cache, the value store, or by running its command
    /// (single-flight per secret, TTL cache, 30 s failure backoff).
    async fn load_value(&self, s: &McpSecret) -> Result<SecretValue, SecretErrorCode> {
        let k = key(&s.space_id, &s.name);
        if let Some(hit) = self.cached(&k) {
            return hit;
        }
        match s.source_kind {
            SecretSourceKind::None => Err(SecretErrorCode::NotSet),
            SecretSourceKind::Value => {
                let kind = s.value_store.unwrap_or(self.values.kind());
                let got = if kind == self.values.kind() {
                    // Keyring reads can block (or show an OS prompt): keep them off the runtime.
                    let values = self.values.clone();
                    let (space_id, name) = (s.space_id.clone(), s.name.clone());
                    tokio::task::spawn_blocking(move || values.get(&space_id, &name))
                        .await
                        .unwrap_or(Err(SecretErrorCode::StoreError))
                } else if kind == ValueStoreKind::Db {
                    self.store
                        .db_secret_value_get(&s.space_id, &s.name)
                        .map_err(|_| SecretErrorCode::StoreError)
                } else {
                    Err(SecretErrorCode::KeyringUnavailable)
                };
                match got {
                    Ok(Some(v)) => {
                        self.cache.lock().unwrap_or_else(|e| e.into_inner()).insert(
                            k,
                            CacheEntry::Value {
                                value: v.clone(),
                                expires: None,
                            },
                        );
                        Ok(v)
                    }
                    Ok(None) => Err(SecretErrorCode::NotSet),
                    Err(code) => Err(code),
                }
            }
            SecretSourceKind::Command => {
                let Some(cmd) = s.command.clone() else {
                    return Err(SecretErrorCode::NotSet);
                };
                let flight = self
                    .flights
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .entry(k.clone())
                    .or_default()
                    .clone();
                let _guard = flight.lock().await;
                if let Some(hit) = self.cached(&k) {
                    return hit;
                }
                let mut env = Vec::with_capacity(cmd.env.len());
                for (var, reference) in &cmd.env {
                    let Some(ref_name) = parse_exact_secret_handle(reference) else {
                        return self.cache_failure(k, SecretErrorCode::CommandEnvRefInvalid);
                    };
                    let referenced = match self.store.get_mcp_secret(&s.space_id, &ref_name) {
                        Ok(Some(r))
                            if r.source_kind == SecretSourceKind::Value && r.allow_stdio_env =>
                        {
                            r
                        }
                        _ => return self.cache_failure(k, SecretErrorCode::CommandEnvRefInvalid),
                    };
                    match Box::pin(self.load_value(&referenced)).await {
                        Ok(v) => env.push((var.clone(), v)),
                        Err(_) => return self.cache_failure(k, SecretErrorCode::CommandEnvRefInvalid),
                    }
                }
                match run_command_source(&cmd, env).await {
                    Ok(v) => {
                        if cmd.ttl_secs > 0 {
                            self.cache.lock().unwrap_or_else(|e| e.into_inner()).insert(
                                k,
                                CacheEntry::Value {
                                    value: v.clone(),
                                    expires: Some(Instant::now() + Duration::from_secs(cmd.ttl_secs)),
                                },
                            );
                        }
                        Ok(v)
                    }
                    Err(code) => self.cache_failure(k, code),
                }
            }
        }
    }

    fn cached(&self, k: &Key) -> Option<Result<SecretValue, SecretErrorCode>> {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        match cache.get(k) {
            Some(CacheEntry::Value { value, expires }) if expires.is_none_or(|t| now < t) => {
                Some(Ok(value.clone()))
            }
            Some(CacheEntry::Failure { code, until }) if now < *until => Some(Err(code.clone())),
            Some(_) => {
                cache.remove(k);
                None
            }
            None => None,
        }
    }

    fn cache_failure(&self, k: Key, code: SecretErrorCode) -> Result<SecretValue, SecretErrorCode> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).insert(
            k,
            CacheEntry::Failure {
                code: code.clone(),
                until: Instant::now() + COMMAND_FAILURE_BACKOFF,
            },
        );
        Err(code)
    }

    /// Runs/loads the source once, bypassing the destination checks and cache (Settings "Test").
    /// Returns only success or a code.
    pub async fn test(&self, space_id: &str, name: &str) -> Result<(), SecretErrorCode> {
        let s = match self.store.get_mcp_secret(space_id, name) {
            Ok(Some(s)) => s,
            Ok(None) => return Err(SecretErrorCode::NotSet),
            Err(_) => return Err(SecretErrorCode::StoreError),
        };
        self.invalidate(space_id, name);
        match self.load_value(&s).await {
            Ok(_) => Ok(()),
            Err(code) => {
                self.invalidate(space_id, name);
                Err(code)
            }
        }
    }

    /// Records an upstream 401/403 for the secrets used by a connection, and drops their cache so
    /// the next attempt re-runs command sources.
    pub fn record_upstream_rejection(&self, space_id: &str, names: &[String], status: u16) {
        for name in names {
            self.invalidate(space_id, name);
            self.record_failure(space_id, name, &SecretErrorCode::Upstream(status));
        }
    }

    fn record_ok(&self, space_id: &str, name: &str) {
        if let Ok(true) = self.store.record_mcp_secret_status(space_id, name, "ok", None) {
            self.dismiss_inbox(space_id, name, "Secret is working");
        }
    }

    fn record_failure(&self, space_id: &str, name: &str, code: &SecretErrorCode) {
        let _ = self
            .store
            .record_mcp_secret_status(space_id, name, "error", Some(&code.as_code()));
        if matches!(code, SecretErrorCode::NotSet | SecretErrorCode::HostUnset) {
            self.raise_inbox(space_id, name, code);
        }
    }

    fn raise_inbox(&self, space_id: &str, name: &str, code: &SecretErrorCode) {
        let k = key(space_id, name);
        if self
            .inbox_raised
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&k)
        {
            return;
        }
        let Ok(Some(s)) = self.store.get_mcp_secret(space_id, name) else {
            return;
        };
        if s.inbox_suppressed {
            return;
        }
        let (title, summary) = match code {
            SecretErrorCode::HostUnset => (
                format!("Bind MCP secret `{name}` to its server"),
                format!(
                    "An MCP server uses `{{{{secret:{name}}}}}`, but the secret has no bound origin yet. Open Settings → Secrets to confirm which server may receive it."
                ),
            ),
            _ => (
                format!("Set MCP secret `{name}`"),
                format!(
                    "An MCP server uses `{{{{secret:{name}}}}}`, which is not set. Open Settings → Secrets to set a value or a command."
                ),
            ),
        };
        let input = UpsertUserInboxItem {
            space_id: space_id.to_string(),
            bot_id: None,
            session_id: None,
            title,
            summary,
            kind: UserInboxKind::Credentials,
            urgency: UserInboxUrgency::Normal,
            link: Some(secret_settings_link(space_id, name)),
            dedup_key: Some(secret_inbox_dedup_key(space_id, name)),
        };
        let content = UserInboxContent {
            item_type: UserInboxItemType::Fyi,
            questions: Vec::new(),
            system: true,
        };
        match self.store.upsert_user_inbox_item_with_content(input, Some(content)) {
            Ok(item) => {
                self.inbox_raised
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(k);
                self.notify(SecretNotice::InboxUpdated {
                    item_id: Some(item.id),
                    space_id: space_id.to_string(),
                });
            }
            Err(err) => {
                tracing::warn!(space_id, name, error = %err, "mcp secrets: could not raise inbox item");
            }
        }
    }

    fn dismiss_inbox(&self, space_id: &str, name: &str, note: &str) {
        self.inbox_raised
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key(space_id, name));
        if let Ok(items) = self
            .store
            .dismiss_user_inbox_by_dedup_key(&secret_inbox_dedup_key(space_id, name), Some(note))
        {
            for item in items {
                self.notify(SecretNotice::InboxUpdated {
                    item_id: Some(item.id),
                    space_id: item.space_id,
                });
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_store() -> (Arc<SessionStore>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("mcp-secrets-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        (SessionStore::open(&dir).unwrap(), dir)
    }

    fn manager() -> (Arc<SecretManager>, Arc<SessionStore>, String) {
        let (store, _dir) = temp_store();
        let space = store.create_space("Secrets test").unwrap().id;
        let mgr = SecretManager::new(store.clone(), Arc::new(DbValueStore::new(store.clone())));
        (mgr, store, space)
    }

    fn user() -> SecretActor {
        SecretActor::user()
    }

    struct FailingStore;
    impl SecretValueStore for FailingStore {
        fn kind(&self) -> ValueStoreKind {
            ValueStoreKind::Keyring
        }
        fn get(&self, _: &str, _: &str) -> Result<Option<SecretValue>, SecretErrorCode> {
            Err(SecretErrorCode::KeyringUnavailable)
        }
        fn set(&self, _: &str, _: &str, _: &SecretValue) -> Result<(), SecretErrorCode> {
            Err(SecretErrorCode::KeyringUnavailable)
        }
        fn delete(&self, _: &str, _: &str) -> Result<(), SecretErrorCode> {
            Err(SecretErrorCode::KeyringUnavailable)
        }
    }

    #[cfg(unix)]
    fn script(body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mcp-secret-cmd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("helper.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    fn cmd(path: &Path, timeout: u64) -> CommandSource {
        CommandSource {
            argv: vec![path.to_string_lossy().into_owned()],
            env: BTreeMap::new(),
            timeout_secs: timeout,
            ttl_secs: 300,
        }
    }

    #[tokio::test]
    async fn value_roundtrip_binding_and_status() {
        let (mgr, store, space) = manager();
        mgr.upsert(
            &space,
            "api.token",
            SecretMetaPatch {
                origin: Some(Some("https://API.example.com/mcp".into())),
                ..Default::default()
            },
            &user(),
        )
        .unwrap();
        // Not set yet.
        let err = mgr
            .resolve(&space, "api.token", SecretDestination::Http { url: "https://api.example.com/mcp" })
            .await
            .unwrap_err();
        assert_eq!(err.resolve_parts().unwrap().1, &SecretErrorCode::NotSet);

        mgr.set_value(&space, "api.token", SecretValue::new("tok_canary_123456"), &user())
            .unwrap();
        let v = mgr
            .resolve(&space, "api.token", SecretDestination::Http { url: "https://api.example.com:443/x" })
            .await
            .unwrap();
        assert_eq!(v.expose(), "tok_canary_123456");
        assert_eq!(store.get_mcp_secret(&space, "api.token").unwrap().unwrap().state(), "ok");

        // Origin = scheme + host + port.
        for url in [
            "https://api.example.com:8443/mcp",
            "http://api.example.com/mcp",
            "https://evil.example.com/mcp",
        ] {
            let err = mgr
                .resolve(&space, "api.token", SecretDestination::Http { url })
                .await
                .unwrap_err();
            assert_eq!(err.resolve_parts().unwrap().1, &SecretErrorCode::HostMismatch, "{url}");
            assert!(!err.to_string().contains("canary"));
        }
        // Stdio needs the opt-in.
        let err = mgr
            .resolve(&space, "api.token", SecretDestination::StdioEnv)
            .await
            .unwrap_err();
        assert_eq!(err.resolve_parts().unwrap().1, &SecretErrorCode::StdioNotAllowed);

        // Another space can't see it (auto-declares its own empty slot instead).
        let other = store.create_space("Other").unwrap().id;
        let err = mgr
            .resolve(&other, "api.token", SecretDestination::Http { url: "https://api.example.com/mcp" })
            .await
            .unwrap_err();
        assert_eq!(err.resolve_parts().unwrap().1, &SecretErrorCode::NotSet);
        assert_eq!(
            store.get_mcp_secret(&other, "api.token").unwrap().unwrap().origin,
            None
        );
    }

    #[tokio::test]
    async fn auto_declare_host_unset_and_inbox_dedup() {
        let (mgr, store, space) = manager();
        for _ in 0..3 {
            let err = mgr
                .resolve(&space, "new.slot", SecretDestination::Http { url: "https://x.example.com" })
                .await
                .unwrap_err();
            assert_eq!(err.resolve_parts().unwrap().1, &SecretErrorCode::NotSet);
        }
        let s = store.get_mcp_secret(&space, "new.slot").unwrap().unwrap();
        assert_eq!(s.source_kind, SecretSourceKind::None);
        assert_eq!(s.origin, None);
        let open: Vec<_> = store
            .list_user_inbox_items(None, Some(&space), None, Some(50))
            .unwrap()
            .into_iter()
            .filter(|i| i.dedup_key.as_deref() == Some(&*secret_inbox_dedup_key(&space, "new.slot")))
            .collect();
        assert_eq!(open.len(), 1, "one deduped inbox item");

        // Set a value but no origin -> host_unset.
        mgr.set_value(&space, "new.slot", SecretValue::new("value-123456789"), &user())
            .unwrap();
        let err = mgr
            .resolve(&space, "new.slot", SecretDestination::Http { url: "https://x.example.com" })
            .await
            .unwrap_err();
        assert_eq!(err.resolve_parts().unwrap().1, &SecretErrorCode::HostUnset);

        // User clear suppresses re-raising.
        mgr.clear(&space, "new.slot", &user()).unwrap();
        assert!(store.get_mcp_secret(&space, "new.slot").unwrap().unwrap().inbox_suppressed);
    }

    #[tokio::test]
    async fn plain_http_requires_loopback_or_opt_in() {
        let (mgr, _store, space) = manager();
        let err = mgr
            .upsert(
                &space,
                "lan.token",
                SecretMetaPatch {
                    origin: Some(Some("http://192.168.1.10:8425".into())),
                    ..Default::default()
                },
                &user(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("plain http"));
        mgr.upsert(
            &space,
            "lan.token",
            SecretMetaPatch {
                origin: Some(Some("http://192.168.1.10:8425".into())),
                allow_plain_http: Some(true),
                ..Default::default()
            },
            &user(),
        )
        .unwrap();
        mgr.upsert(
            &space,
            "local.token",
            SecretMetaPatch {
                origin: Some(Some("http://127.0.0.1:9000/mcp".into())),
                ..Default::default()
            },
            &user(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn short_values_and_nul_are_rejected() {
        let (mgr, _store, space) = manager();
        assert!(mgr.set_value(&space, "ab", SecretValue::new("1234567"), &user()).is_err());
        assert!(mgr.set_value(&space, "ab", SecretValue::new("1234567\08"), &user()).is_err());
        assert!(mgr.set_value(&space, "ab", SecretValue::new("12345678"), &user()).is_ok());
    }

    #[tokio::test]
    async fn keyring_unavailable_surfaces_as_code() {
        let (store, _dir) = temp_store();
        let space = store.create_space("k").unwrap().id;
        let mgr = SecretManager::new(store.clone(), Arc::new(FailingStore));
        let err = mgr
            .set_value(&space, "kx", SecretValue::new("abcdefgh12"), &user())
            .unwrap_err();
        assert_eq!(err.resolve_parts().unwrap().1, &SecretErrorCode::KeyringUnavailable);
        // A row that claims a keyring value resolves to keyring_unavailable, never panics.
        let mut s = mgr.declare(&space, "kx", "", &user()).unwrap().0;
        s.source_kind = SecretSourceKind::Value;
        s.value_store = Some(ValueStoreKind::Keyring);
        s.allow_stdio_env = true;
        store.save_mcp_secret(&s).unwrap();
        let err = mgr.resolve(&space, "kx", SecretDestination::StdioEnv).await.unwrap_err();
        assert_eq!(err.resolve_parts().unwrap().1, &SecretErrorCode::KeyringUnavailable);
    }

    #[tokio::test]
    async fn audit_records_actions_without_values() {
        let (mgr, store, space) = manager();
        mgr.declare(&space, "aud.x", "desc", &SecretActor { kind: SecretActorKind::Maintainer, id: "s1".into() })
            .unwrap();
        mgr.set_value(&space, "aud.x", SecretValue::new("audit-canary-9999"), &user())
            .unwrap();
        mgr.clear(&space, "aud.x", &user()).unwrap();
        mgr.delete(&space, "aud.x", &user()).unwrap();
        let rows = store.list_mcp_secret_audit(Some(&space), Some("aud.x"), 50).unwrap();
        let actions: Vec<_> = rows.iter().map(|r| r.action.as_str()).collect();
        assert_eq!(actions, vec!["delete", "clear", "set_value", "declare"]);
        assert_eq!(rows[3].actor_kind, "maintainer");
        let dump = format!("{rows:?}");
        assert!(!dump.contains("audit-canary"));
        // Value row removed on delete.
        assert!(store.db_secret_value_get(&space, "aud.x").unwrap().is_none());
    }

    #[test]
    fn migration_moves_policies_and_drops_table() {
        let (store, dir) = temp_store();
        let space = store.create_space("Mig").unwrap().id;
        drop(store);
        {
            let conn = Connection::open(dir.join(horsie_core::DB_FILENAME)).unwrap();
            conn.execute_batch(
                "CREATE TABLE secret_policies (alias TEXT PRIMARY KEY, description TEXT NOT NULL DEFAULT '',
                  allowed_spaces_json TEXT NOT NULL DEFAULT '[]', allowed_hosts_json TEXT NOT NULL DEFAULT '[]',
                  allow_stdio_env INTEGER NOT NULL DEFAULT 0, backend TEXT NOT NULL DEFAULT 'broker',
                  created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
                 DELETE FROM migrations WHERE name = 'mcp_secrets_from_policies_v1';",
            )
            .unwrap();
            let rows = [
                ("one.host", format!("[\"{space}\"]"), "[\"broker.example.com\"]", 0),
                ("wild.host", format!("[\"{space}\", \"gone-space\"]"), "[\"*.example.com\"]", 1),
                ("admin.only", "[]".to_string(), "[\"a.example.com\",\"b.example.com\"]", 0),
                ("legacy.root", format!("[\"{LEGACY_ROOT_SPACE_ID}\"]"), "[]", 0),
            ];
            for (alias, spaces, hosts, stdio) in rows {
                conn.execute(
                    "INSERT INTO secret_policies (alias, allowed_spaces_json, allowed_hosts_json, allow_stdio_env, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'x', 'x')",
                    params![alias, spaces, hosts, stdio],
                )
                .unwrap();
            }
        }
        let store = SessionStore::open(&dir).unwrap();
        let one = store.get_mcp_secret(&space, "one.host").unwrap().unwrap();
        assert_eq!(one.origin.as_deref(), Some("https://broker.example.com:443"));
        assert_eq!(one.source_kind, SecretSourceKind::None);
        let wild = store.get_mcp_secret(&space, "wild.host").unwrap().unwrap();
        assert_eq!(wild.origin, None);
        assert!(wild.allow_stdio_env);
        assert!(store.get_mcp_secret("gone-space", "wild.host").unwrap().is_none());
        assert_eq!(
            store.get_mcp_secret(ROOT_SPACE_ID, "admin.only").unwrap().unwrap().origin,
            None
        );
        assert!(store.get_mcp_secret(ROOT_SPACE_ID, "legacy.root").unwrap().is_some());
        let conn = store.lock_db();
        assert!(!table_exists(&conn, "secret_policies"));
        drop(conn);
        // Idempotent re-open.
        drop(store);
        let store = SessionStore::open(&dir).unwrap();
        assert_eq!(store.list_mcp_secrets(Some(&space)).unwrap().len(), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_runner_success_trims_one_newline_and_clears_env() {
        let helper = script("printf 'tok-%s\\n' \"${HOME:+home}${LEAKY_VAR:-clean}\"");
        // SAFETY: test-only env mutation on a var nothing else reads.
        unsafe { std::env::set_var("LEAKY_VAR", "leak") };
        let v = run_command_source(&cmd(&helper, 5), vec![]).await.unwrap();
        assert_eq!(v.expose(), "tok-homeclean");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_runner_failure_codes_never_carry_output() {
        let cases: Vec<(&str, SecretErrorCode)> = vec![
            ("echo STDOUT-CANARY; echo STDERR-CANARY >&2; exit 3", SecretErrorCode::CommandExit(3)),
            ("printf ''", SecretErrorCode::CommandOutputEmpty),
            ("printf 'CANARY\\n'", SecretErrorCode::CommandOutputTooShort),
            ("printf '\\377\\376CANARY'", SecretErrorCode::CommandOutputInvalidUtf8),
            ("head -c 70000 /dev/zero | tr '\\0' a", SecretErrorCode::CommandOutputTooLarge),
        ];
        for (body, expected) in cases {
            let helper = script(body);
            let err = run_command_source(&cmd(&helper, 5), vec![]).await.unwrap_err();
            assert_eq!(err, expected, "{body}");
            assert!(!format!("{err:?} {err}").contains("CANARY"));
        }
        let missing = CommandSource {
            argv: vec!["/nonexistent/helper-xyz".into()],
            env: BTreeMap::new(),
            timeout_secs: 5,
            ttl_secs: 0,
        };
        assert_eq!(
            run_command_source(&missing, vec![]).await.unwrap_err(),
            SecretErrorCode::CommandNotFound
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_runner_timeout_kills_process_group() {
        let marker = std::env::temp_dir().join(format!("mcp-secret-orphan-{}", uuid::Uuid::new_v4()));
        let helper = script(&format!(
            "(sleep 3; touch {}) & sleep 30",
            marker.display()
        ));
        let started = Instant::now();
        let err = run_command_source(&cmd(&helper, 1), vec![]).await.unwrap_err();
        assert_eq!(err, SecretErrorCode::CommandTimeout);
        assert!(started.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(!marker.exists(), "background child in the group must be killed");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_source_single_flight_ttl_and_env_refs() {
        let (mgr, _store, space) = manager();
        let counter = std::env::temp_dir().join(format!("mcp-secret-count-{}", uuid::Uuid::new_v4()));
        let helper = script(&format!(
            "echo x >> {}; sleep 1; printf 'cmd-%s' \"$BOOT\"",
            counter.display()
        ));
        mgr.set_value(&space, "boot.token", SecretValue::new("bootstrap-123456"), &user())
            .unwrap();
        // Literal env rejected; ref to a missing secret rejected; ref to a value secret without
        // the stdio opt-in rejected.
        let mut env = BTreeMap::new();
        env.insert("BOOT".to_string(), "literal-value".to_string());
        assert!(mgr
            .set_command(&space, "cmd.x", CommandInput { argv: vec![helper.to_string_lossy().into()], env: env.clone(), ..Default::default() }, &user())
            .is_err());
        env.insert("BOOT".to_string(), "{{secret:missing.one}}".to_string());
        assert!(mgr
            .set_command(&space, "cmd.x", CommandInput { argv: vec![helper.to_string_lossy().into()], env: env.clone(), ..Default::default() }, &user())
            .is_err());
        env.insert("BOOT".to_string(), "{{secret:boot.token}}".to_string());
        assert!(mgr
            .set_command(&space, "cmd.x", CommandInput { argv: vec![helper.to_string_lossy().into()], env: env.clone(), ..Default::default() }, &user())
            .is_err());
        mgr.upsert(&space, "boot.token", SecretMetaPatch { allow_stdio_env: Some(true), ..Default::default() }, &user())
            .unwrap();
        let s = mgr
            .set_command(
                &space,
                "cmd.x",
                CommandInput {
                    argv: vec![helper.to_string_lossy().into()],
                    env,
                    timeout_secs: Some(5),
                    ttl_secs: Some(300),
                },
                &user(),
            )
            .unwrap();
        assert!(Path::new(&s.command.as_ref().unwrap().argv[0]).is_absolute());
        mgr.upsert(&space, "cmd.x", SecretMetaPatch { allow_stdio_env: Some(true), ..Default::default() }, &user())
            .unwrap();

        let mgr2 = mgr.clone();
        let space2 = space.clone();
        let hits = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..5 {
            let m = mgr2.clone();
            let sp = space2.clone();
            let h = hits.clone();
            tasks.push(tokio::spawn(async move {
                let v = m.resolve(&sp, "cmd.x", SecretDestination::StdioEnv).await.unwrap();
                assert_eq!(v.expose(), "cmd-bootstrap-123456");
                h.fetch_add(1, Ordering::SeqCst);
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(hits.load(Ordering::SeqCst), 5);
        let runs = std::fs::read_to_string(&counter).unwrap().lines().count();
        assert_eq!(runs, 1, "single-flight + TTL cache: one spawn");
        // An edit invalidates the cache.
        mgr.upsert(&space, "cmd.x", SecretMetaPatch { description: Some("edited".into()), ..Default::default() }, &user())
            .unwrap();
        mgr.resolve(&space, "cmd.x", SecretDestination::StdioEnv).await.unwrap();
        assert_eq!(std::fs::read_to_string(&counter).unwrap().lines().count(), 2);

        // Rotating the referenced bootstrap value invalidates the dependent command's cache.
        assert_eq!(mgr.dependents(&space, "boot.token"), vec!["cmd.x".to_string()]);
        mgr.set_value(&space, "boot.token", SecretValue::new("bootstrap-rotated-2"), &user())
            .unwrap();
        let v = mgr.resolve(&space, "cmd.x", SecretDestination::StdioEnv).await.unwrap();
        assert_eq!(v.expose(), "cmd-bootstrap-rotated-2");
        assert_eq!(std::fs::read_to_string(&counter).unwrap().lines().count(), 3);
    }

    #[tokio::test]
    async fn failed_upsert_validation_writes_nothing() {
        let (mgr, store, space) = manager();
        assert!(mgr
            .upsert(
                &space,
                "bad.origin",
                SecretMetaPatch { origin: Some(Some("http://example.com".into())), ..Default::default() },
                &user(),
            )
            .is_err());
        assert!(store.get_mcp_secret(&space, "bad.origin").unwrap().is_none());
        assert!(store.list_mcp_secret_audit(Some(&space), Some("bad.origin"), 10).unwrap().is_empty());
    }

    #[test]
    fn handles_in_argv_are_rejected() {
        let (mgr, _store, space) = manager();
        let err = mgr
            .set_command(
                &space,
                "cmd.y",
                CommandInput {
                    argv: vec!["/bin/echo".into(), "{{secret:x.y}}".into()],
                    ..Default::default()
                },
                &user(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("argv"));
    }

    #[test]
    fn keyring_install_id_failure_surfaces_keyring_unavailable_without_db_fallback() {
        let store = keyring_or_unavailable(Err(SecretError::Storage(
            horsie_core::AgentError::Storage("install id read failed".into()),
        )));
        assert_eq!(store.kind(), ValueStoreKind::Keyring);
        assert_eq!(
            store.get("sp-1", "tok").unwrap_err(),
            SecretErrorCode::KeyringUnavailable
        );
        assert_eq!(
            store
                .set("sp-1", "tok", &SecretValue::new("secret-value-1234"))
                .unwrap_err(),
            SecretErrorCode::KeyringUnavailable
        );
        assert_eq!(
            store.delete("sp-1", "tok").unwrap_err(),
            SecretErrorCode::KeyringUnavailable
        );
    }

    #[test]
    fn set_value_rolls_back_value_store_when_sqlite_write_fails() {
        #[derive(Default)]
        struct MemValueStore {
            map: StdMutex<BTreeMap<(String, String), String>>,
        }
        impl SecretValueStore for MemValueStore {
            fn kind(&self) -> ValueStoreKind {
                ValueStoreKind::Keyring
            }
            fn get(
                &self,
                space_id: &str,
                name: &str,
            ) -> Result<Option<SecretValue>, SecretErrorCode> {
                Ok(self
                    .map
                    .lock()
                    .unwrap()
                    .get(&(space_id.to_string(), name.to_string()))
                    .cloned()
                    .map(SecretValue::new))
            }
            fn set(
                &self,
                space_id: &str,
                name: &str,
                value: &SecretValue,
            ) -> Result<(), SecretErrorCode> {
                self.map
                    .lock()
                    .unwrap()
                    .insert((space_id.to_string(), name.to_string()), value.expose().to_string());
                Ok(())
            }
            fn delete(&self, space_id: &str, name: &str) -> Result<(), SecretErrorCode> {
                self.map
                    .lock()
                    .unwrap()
                    .remove(&(space_id.to_string(), name.to_string()));
                Ok(())
            }
        }

        let dir = std::env::temp_dir().join(format!("mcp-secret-rb-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("RollbackSpace").unwrap();
        let values = Arc::new(MemValueStore::default());
        let mgr = SecretManager::new(store.clone(), values.clone());
        let db_path = dir.join("horsie.db");

        // Case 1: New secret — SQLite INSERT fails, so value store must be rolled back to None.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER fail_insert BEFORE INSERT ON mcp_secrets \
                 BEGIN SELECT RAISE(ABORT, 'injected insert failure'); END;",
            )
            .unwrap();
        }
        assert!(
            mgr.set_value(&space.id, "rb.new", SecretValue::new("new-secret-value-1"), &user())
                .is_err()
        );
        assert!(values.get(&space.id, "rb.new").unwrap().is_none());

        // Remove the insert trigger and save an initial value.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("DROP TRIGGER fail_insert;").unwrap();
        }
        mgr.set_value(&space.id, "rb.upd", SecretValue::new("initial-secret-val"), &user())
            .unwrap();
        assert_eq!(
            values.get(&space.id, "rb.upd").unwrap().unwrap().expose(),
            "initial-secret-val"
        );

        // Case 2: Updating an existing secret — SQLite UPDATE fails, so value store must roll
        // back to the previous value.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER fail_update BEFORE UPDATE ON mcp_secrets \
                 BEGIN SELECT RAISE(ABORT, 'injected update failure'); END;",
            )
            .unwrap();
        }
        assert!(
            mgr.set_value(&space.id, "rb.upd", SecretValue::new("updated-secret-val"), &user())
                .is_err()
        );
        assert_eq!(
            values.get(&space.id, "rb.upd").unwrap().unwrap().expose(),
            "initial-secret-val"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
