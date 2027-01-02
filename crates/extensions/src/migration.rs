//! Non-destructive copy-migration from a legacy Ti Agent data directory (`~/.ti`)
//! into a fresh Horsie data directory (`~/.horsie`).
//!
//! Safety guarantees:
//! - The source directory (`from_dir`) is **never** mutated or deleted.
//! - The source SQLite database is opened read-only and copied via SQLite's online Backup API.
//! - Refuses to run if `to_dir` already exists and is non-empty, or if `from_dir` and `to_dir`
//!   overlap.
//! - All internal root ID / path rewrites happen strictly inside `to_dir` inside an
//!   `IMMEDIATE` write transaction (`write_tx`).

use crate::session_store::{
    BUILTIN_HORSIE_BOT_ID, BUILTIN_HORSIE_SESSION_ID, LEGACY_TI_BOT_ID, LEGACY_TI_SESSION_ID,
    write_tx,
};
use chrono::Utc;
use horsie_core::{
    AgentError, DB_FILENAME, LEGACY_DB_FILENAME, LEGACY_ROOT_SPACE_ID, LEGACY_ROOT_SPACE_NAME,
    PID_FILENAME, ROOT_SPACE_ID, ROOT_SPACE_NAME, Result, SHUTDOWN_REQUEST_FILENAME,
};
use rusqlite::{Connection, OpenFlags, backup::Backup, params};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// One-time migration marker recorded once legacy `__ti_root__` / `ti-root-bot` rows have been
/// migrated to `__horsie_root__` / `horsie-root-bot` / `"Horsie"`.
pub const HORSIE_REBRAND_ROOT_MIGRATION: &str = "horsie_rebrand_root_v1";

/// Summary returned by [`migrate_from_ti`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TiMigrationReport {
    pub from_dir: PathBuf,
    pub to_dir: PathBuf,
    pub db_path: PathBuf,
    pub files_copied: usize,
    pub root_migrated: bool,
}

/// Copies a legacy Ti Agent data directory (`from_dir`, typically `~/.ti`) into a new Horsie
/// data directory (`to_dir`, typically `~/.horsie`), rewrites internal paths and root space/bot
/// IDs inside `to_dir` ONLY, and leaves `from_dir` byte-for-byte untouched.
pub fn migrate_from_ti(from_dir: &Path, to_dir: &Path) -> Result<TiMigrationReport> {
    if !from_dir.exists() || !from_dir.is_dir() {
        return Err(AgentError::Storage(format!(
            "Source directory '{}' does not exist or is not a directory",
            from_dir.display()
        )));
    }

    let src_db = if from_dir.join(LEGACY_DB_FILENAME).exists() {
        from_dir.join(LEGACY_DB_FILENAME)
    } else if from_dir.join(DB_FILENAME).exists() {
        from_dir.join(DB_FILENAME)
    } else {
        return Err(AgentError::Storage(format!(
            "Source directory '{}' does not contain '{LEGACY_DB_FILENAME}' or '{DB_FILENAME}'",
            from_dir.display()
        )));
    };

    let from_canon = dunce::canonicalize(from_dir)?;
    let to_resolved = canonicalize_or_normalize(to_dir)?;
    if from_canon == to_resolved
        || to_resolved.starts_with(&from_canon)
        || from_canon.starts_with(&to_resolved)
    {
        return Err(AgentError::Storage(format!(
            "Refusing to migrate: source '{}' and destination '{}' overlap",
            from_dir.display(),
            to_dir.display()
        )));
    }

    if to_dir.exists() {
        let mut entries = std::fs::read_dir(to_dir)?;
        if entries.next().transpose()?.is_some() {
            return Err(AgentError::Storage(format!(
                "Destination directory '{}' already exists and is not empty; refusing to overwrite",
                to_dir.display()
            )));
        }
    } else {
        std::fs::create_dir_all(to_dir)?;
    }

    let to_canon = dunce::canonicalize(to_dir)?;

    // 1. Copy the SQLite database using a strictly read-only source connection and SQLite's
    // online Backup API so `from_dir` is never written to.
    let dst_db = to_canon.join(DB_FILENAME);
    backup_sqlite_readonly(&src_db, &dst_db)?;

    // 2. Copy all remaining files & directories (excluding DB/WAL/SHM and PID/shutdown files).
    let files_copied = copy_data_dir_tree(&from_canon, &to_canon, &from_canon)?;

    // 3. Rename legacy root directories inside `to_dir` ONLY.
    rename_if_exists(
        &to_canon.join("bots").join(LEGACY_TI_BOT_ID),
        &to_canon.join("bots").join(BUILTIN_HORSIE_BOT_ID),
    )?;
    rename_if_exists(
        &to_canon.join("workspaces").join(LEGACY_ROOT_SPACE_ID),
        &to_canon.join("workspaces").join(ROOT_SPACE_ID),
    )?;
    rename_if_exists(
        &to_canon.join("spaces").join(LEGACY_ROOT_SPACE_ID),
        &to_canon.join("spaces").join(ROOT_SPACE_ID),
    )?;

    // 4. Migrate internal DB rows & paths inside `to_dir/horsie.db` ONLY.
    let mut dst_conn = Connection::open(&dst_db)
        .map_err(|e| AgentError::Storage(format!("failed to open migrated db: {e}")))?;
    dst_conn
        .busy_timeout(Duration::from_secs(5))
        .map_err(|e| AgentError::Storage(format!("failed to set busy_timeout: {e}")))?;
    let mut from_prefixes = vec![from_canon.clone()];
    if from_dir != from_canon.as_path() {
        from_prefixes.push(from_dir.to_path_buf());
    }
    let root_migrated =
        migrate_db_ti_to_horsie(&mut dst_conn, Some((&from_prefixes, &to_canon)))?;

    Ok(TiMigrationReport {
        from_dir: from_canon,
        to_dir: to_canon,
        db_path: dst_db,
        files_copied,
        root_migrated,
    })
}

fn canonicalize_or_normalize(path: &Path) -> std::io::Result<PathBuf> {
    if path.exists() {
        return dunce::canonicalize(path);
    }
    let mut missing = Vec::new();
    let mut cur = path.to_path_buf();
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            break;
        };
        missing.push(name.to_os_string());
        if !cur.pop() {
            break;
        }
    }
    let mut base = if cur.exists() {
        dunce::canonicalize(&cur)?
    } else {
        std::env::current_dir()?.join(&cur)
    };
    for part in missing.into_iter().rev() {
        base.push(part);
    }
    Ok(base)
}

fn backup_sqlite_readonly(src_db: &Path, dst_db: &Path) -> Result<()> {
    let src_conn = Connection::open_with_flags(
        src_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| {
        AgentError::Storage(format!(
            "failed to open source database '{}' read-only: {e}",
            src_db.display()
        ))
    })?;
    let mut dst_conn = Connection::open(dst_db).map_err(|e| {
        AgentError::Storage(format!(
            "failed to create destination database '{}': {e}",
            dst_db.display()
        ))
    })?;
    {
        let backup = Backup::new(&src_conn, &mut dst_conn).map_err(|e| {
            AgentError::Storage(format!("failed to initialize SQLite backup: {e}"))
        })?;
        backup
            .run_to_completion(200, Duration::from_millis(10), None)
            .map_err(|e| AgentError::Storage(format!("SQLite backup failed: {e}")))?;
    }
    Ok(())
}

fn is_skipped_root_file(rel: &Path) -> bool {
    if rel.components().count() != 1 {
        return false;
    }
    let Some(name) = rel.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(
        name,
        "ti.db"
            | "ti.db-wal"
            | "ti.db-shm"
            | "horsie.db"
            | "horsie.db-wal"
            | "horsie.db-shm"
            | "ti.pid"
            | "ti.shutdown"
    ) || name == PID_FILENAME
        || name == SHUTDOWN_REQUEST_FILENAME
}

fn copy_data_dir_tree(from_root: &Path, to_root: &Path, cur_dir: &Path) -> Result<usize> {
    let mut copied = 0usize;
    for entry in std::fs::read_dir(cur_dir)? {
        let entry = entry?;
        let src_path = entry.path();
        let rel = src_path
            .strip_prefix(from_root)
            .map_err(|e| AgentError::Storage(format!("path strip error: {e}")))?;
        if is_skipped_root_file(rel) {
            continue;
        }
        let dst_path = to_root.join(rel);
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            #[cfg(unix)]
            {
                let target = std::fs::read_link(&src_path)?;
                if let Some(parent) = dst_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::os::unix::fs::symlink(target, &dst_path)?;
                copied += 1;
            }
            #[cfg(not(unix))]
            {
                let _ = &dst_path;
            }
        } else if file_type.is_dir() {
            std::fs::create_dir_all(&dst_path)?;
            copied += copy_data_dir_tree(from_root, to_root, &src_path)?;
        } else if file_type.is_file() {
            if let Some(parent) = dst_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(&src_path, &dst_path)?;
            copied += 1;
        }
    }
    Ok(copied)
}

fn rename_if_exists(src: &Path, dst: &Path) -> Result<()> {
    if src.exists() && !dst.exists() {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(src, dst)?;
    }
    Ok(())
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        params![table],
        |_| Ok(()),
    )
    .is_ok()
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> bool {
    if !table_exists(conn, table) {
        return false;
    }
    let sql = format!("PRAGMA table_info(\"{table}\")");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return false;
    };
    for name in rows.flatten() {
        if name == column {
            return true;
        }
    }
    false
}

/// Rewrites legacy `__ti_root__` / `ti-root-bot` / `bot-ti-root-bot` identifiers and optional
/// `from_dir` → `to_dir` path prefixes inside `conn` using a single `IMMEDIATE` transaction
/// (`write_tx`).
///
/// Returns `Ok(true)` if any legacy root records were present and migrated, or `Ok(false)` if
/// the database was already migrated or had no legacy root rows.
pub(crate) fn migrate_db_ti_to_horsie(
    conn: &mut Connection,
    rewrite_data_dir: Option<(&[PathBuf], &Path)>,
) -> Result<bool> {
    let has_migrations_table = table_exists(conn, "migrations");
    if has_migrations_table && rewrite_data_dir.is_none() {
        let already: bool = conn
            .query_row(
                "SELECT 1 FROM migrations WHERE name = ?1 LIMIT 1",
                params![HORSIE_REBRAND_ROOT_MIGRATION],
                |_| Ok(true),
            )
            .unwrap_or(false);
        if already {
            return Ok(false);
        }
    }

    let has_legacy_root = (table_exists(conn, "spaces")
        && conn
            .query_row(
                "SELECT 1 FROM spaces WHERE id = ?1 LIMIT 1",
                params![LEGACY_ROOT_SPACE_ID],
                |_| Ok(true),
            )
            .unwrap_or(false))
        || (table_exists(conn, "bots")
            && conn
                .query_row(
                    "SELECT 1 FROM bots WHERE id = ?1 LIMIT 1",
                    params![LEGACY_TI_BOT_ID],
                    |_| Ok(true),
                )
                .unwrap_or(false));

    let has_path_rewrite = rewrite_data_dir.is_some();

    // Pre-check schema existence outside the FK-off window.
    let tbl_agent_profiles = table_exists(conn, "agent_profiles");
    let tbl_spaces = table_exists(conn, "spaces");
    let col_spaces_profile = column_exists(conn, "spaces", "agent_profile_id");
    let col_spaces_workspace = column_exists(conn, "spaces", "workspace_dir");
    let tbl_sessions = table_exists(conn, "sessions");
    let tbl_pending = table_exists(conn, "pending_messages");
    let tbl_bots = table_exists(conn, "bots");
    let col_bots_profile = column_exists(conn, "bots", "agent_profile_id");
    let tbl_issues = table_exists(conn, "issues");
    let col_issues_assigned_bot = column_exists(conn, "issues", "assigned_bot_id");
    let col_issues_image_paths = column_exists(conn, "issues", "image_paths");
    let tbl_issue_labels = table_exists(conn, "issue_labels");
    let tbl_issue_links = table_exists(conn, "issue_session_links");
    let tbl_schedules = table_exists(conn, "schedules");
    let tbl_inbox = table_exists(conn, "bot_inbox_messages");
    let tbl_inbox_settings = table_exists(conn, "bot_inbox_settings");
    let tbl_inbox_deliveries = table_exists(conn, "bot_inbox_deliveries");
    let tbl_wake_backoff = table_exists(conn, "bot_wake_backoff");
    let tbl_pages = table_exists(conn, "pages");
    let tbl_inter_space = table_exists(conn, "inter_space_messages");
    let tbl_comms_feed = table_exists(conn, "comms_feed_items");
    let tbl_server_settings = table_exists(conn, "server_settings");
    let tbl_memory_files = table_exists(conn, "agent_memory_files");
    let tbl_plugin_files = table_exists(conn, "agent_plugin_files");
    let tbl_plugin_state = table_exists(conn, "agent_plugin_state");
    let tbl_usage_events = table_exists(conn, "usage_events");
    let tbl_activity_events = table_exists(conn, "activity_events");
    let tbl_user_inbox = table_exists(conn, "user_inbox_items");

    let old_space_profile = format!("space:{LEGACY_ROOT_SPACE_ID}");
    let new_space_profile = format!("space:{ROOT_SPACE_ID}");
    let old_bot_profile = format!("bot:{LEGACY_TI_BOT_ID}");
    let new_bot_profile = format!("bot:{BUILTIN_HORSIE_BOT_ID}");
    let now_str = Utc::now().to_rfc3339();

    // Disable foreign keys outside the transaction so primary-key renames across parent/child
    // tables succeed atomically; re-enable immediately after commit.
    let fk_was_on: bool = conn
        .query_row("PRAGMA foreign_keys", [], |r| r.get::<_, i64>(0))
        .unwrap_or(1)
        != 0;
    if fk_was_on {
        conn.execute_batch("PRAGMA foreign_keys = OFF;")
            .map_err(|e| AgentError::Storage(format!("failed to disable foreign_keys: {e}")))?;
    }

    let result: Result<()> = (|| {
        let tx = write_tx(conn)
            .map_err(|e| AgentError::Storage(format!("failed to start rebrand tx: {e}")))?;

        if has_legacy_root {
            // If a fresh target already had default `__horsie_root__` rows alongside legacy rows,
            // remove the empty defaults only if legacy rows exist so UPDATE never hits UNIQUE.
            if tbl_agent_profiles {
                tx.execute(
                    "UPDATE OR REPLACE agent_profiles SET id = ?1 WHERE id = ?2",
                    params![new_space_profile, old_space_profile],
                )
                .map_err(|e| AgentError::Storage(format!("migrate agent_profiles space: {e}")))?;
                tx.execute(
                    "UPDATE OR REPLACE agent_profiles SET id = ?1 WHERE id = ?2",
                    params![new_bot_profile, old_bot_profile],
                )
                .map_err(|e| AgentError::Storage(format!("migrate agent_profiles bot: {e}")))?;
            }

            if tbl_spaces {
                if col_spaces_profile {
                    tx.execute(
                        "UPDATE spaces
                         SET id = ?1,
                             name = CASE WHEN name IN (?2, 'Root') THEN ?3 ELSE name END,
                             agent_profile_id = CASE WHEN agent_profile_id = ?4 THEN ?5 ELSE agent_profile_id END
                         WHERE id = ?6",
                        params![
                            ROOT_SPACE_ID,
                            LEGACY_ROOT_SPACE_NAME,
                            ROOT_SPACE_NAME,
                            old_space_profile,
                            new_space_profile,
                            LEGACY_ROOT_SPACE_ID,
                        ],
                    )
                    .map_err(|e| AgentError::Storage(format!("migrate spaces: {e}")))?;
                } else {
                    tx.execute(
                        "UPDATE spaces
                         SET id = ?1,
                             name = CASE WHEN name IN (?2, 'Root') THEN ?3 ELSE name END
                         WHERE id = ?4",
                        params![
                            ROOT_SPACE_ID,
                            LEGACY_ROOT_SPACE_NAME,
                            ROOT_SPACE_NAME,
                            LEGACY_ROOT_SPACE_ID,
                        ],
                    )
                    .map_err(|e| AgentError::Storage(format!("migrate spaces: {e}")))?;
                }
            }

            if tbl_sessions {
                tx.execute(
                    "UPDATE sessions SET space_id = ?1 WHERE space_id = ?2",
                    params![ROOT_SPACE_ID, LEGACY_ROOT_SPACE_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate sessions space_id: {e}")))?;
                tx.execute(
                    "UPDATE sessions
                     SET id = ?1,
                         title = CASE WHEN title IN ('Ti Agent', 'Ti') THEN ?2 ELSE title END
                     WHERE id = ?3",
                    params![
                        BUILTIN_HORSIE_SESSION_ID,
                        ROOT_SPACE_NAME,
                        LEGACY_TI_SESSION_ID
                    ],
                )
                .map_err(|e| AgentError::Storage(format!("migrate sessions root bot id: {e}")))?;
            }

            if tbl_bots {
                if col_bots_profile {
                    tx.execute(
                        "UPDATE bots
                         SET id = ?1,
                             space_id = ?2,
                             session_id = ?3,
                             name = CASE WHEN name IN ('Ti Agent', 'Ti') THEN ?4 ELSE name END,
                             agent_profile_id = CASE WHEN agent_profile_id = ?5 THEN ?6 ELSE agent_profile_id END
                         WHERE id = ?7",
                        params![
                            BUILTIN_HORSIE_BOT_ID,
                            ROOT_SPACE_ID,
                            BUILTIN_HORSIE_SESSION_ID,
                            ROOT_SPACE_NAME,
                            old_bot_profile,
                            new_bot_profile,
                            LEGACY_TI_BOT_ID,
                        ],
                    )
                    .map_err(|e| AgentError::Storage(format!("migrate bots root: {e}")))?;
                } else {
                    tx.execute(
                        "UPDATE bots
                         SET id = ?1,
                             space_id = ?2,
                             session_id = ?3,
                             name = CASE WHEN name IN ('Ti Agent', 'Ti') THEN ?4 ELSE name END
                         WHERE id = ?5",
                        params![
                            BUILTIN_HORSIE_BOT_ID,
                            ROOT_SPACE_ID,
                            BUILTIN_HORSIE_SESSION_ID,
                            ROOT_SPACE_NAME,
                            LEGACY_TI_BOT_ID,
                        ],
                    )
                    .map_err(|e| AgentError::Storage(format!("migrate bots root: {e}")))?;
                }
                tx.execute(
                    "UPDATE bots SET space_id = ?1 WHERE space_id = ?2",
                    params![ROOT_SPACE_ID, LEGACY_ROOT_SPACE_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate bots space_id: {e}")))?;
            }

            if tbl_pending {
                tx.execute(
                    "UPDATE pending_messages SET session_id = ?1 WHERE session_id = ?2",
                    params![BUILTIN_HORSIE_SESSION_ID, LEGACY_TI_SESSION_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate pending_messages: {e}")))?;
            }

            if tbl_issues {
                tx.execute(
                    "UPDATE issues SET space_id = ?1 WHERE space_id = ?2",
                    params![ROOT_SPACE_ID, LEGACY_ROOT_SPACE_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate issues: {e}")))?;
                if col_issues_assigned_bot {
                    tx.execute(
                        "UPDATE issues SET assigned_bot_id = ?1 WHERE assigned_bot_id = ?2",
                        params![BUILTIN_HORSIE_BOT_ID, LEGACY_TI_BOT_ID],
                    )
                    .map_err(|e| {
                        AgentError::Storage(format!("migrate issues.assigned_bot_id: {e}"))
                    })?;
                }
            }

            if tbl_issue_labels {
                tx.execute(
                    "UPDATE issue_labels SET space_id = ?1 WHERE space_id = ?2",
                    params![ROOT_SPACE_ID, LEGACY_ROOT_SPACE_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate issue_labels: {e}")))?;
            }

            if tbl_issue_links {
                tx.execute(
                    "UPDATE OR IGNORE issue_session_links SET session_id = ?1 WHERE session_id = ?2",
                    params![BUILTIN_HORSIE_SESSION_ID, LEGACY_TI_SESSION_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate issue_session_links: {e}")))?;
            }

            if tbl_schedules {
                tx.execute(
                    "UPDATE schedules SET session_id = ?1 WHERE session_id = ?2",
                    params![BUILTIN_HORSIE_SESSION_ID, LEGACY_TI_SESSION_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate schedules: {e}")))?;
            }

            if tbl_inbox {
                tx.execute(
                    "UPDATE bot_inbox_messages SET bot_id = ?1 WHERE bot_id = ?2",
                    params![BUILTIN_HORSIE_BOT_ID, LEGACY_TI_BOT_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate bot_inbox_messages: {e}")))?;
            }

            if tbl_inbox_settings {
                tx.execute(
                    "UPDATE OR REPLACE bot_inbox_settings SET bot_id = ?1 WHERE bot_id = ?2",
                    params![BUILTIN_HORSIE_BOT_ID, LEGACY_TI_BOT_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate bot_inbox_settings: {e}")))?;
            }

            if tbl_inbox_deliveries {
                tx.execute(
                    "UPDATE bot_inbox_deliveries SET bot_id = ?1 WHERE bot_id = ?2",
                    params![BUILTIN_HORSIE_BOT_ID, LEGACY_TI_BOT_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate bot_inbox_deliveries: {e}")))?;
            }

            if tbl_wake_backoff {
                tx.execute(
                    "UPDATE OR REPLACE bot_wake_backoff SET bot_id = ?1 WHERE bot_id = ?2",
                    params![BUILTIN_HORSIE_BOT_ID, LEGACY_TI_BOT_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate bot_wake_backoff: {e}")))?;
            }

            if tbl_pages {
                tx.execute(
                    "UPDATE pages SET space_id = ?1 WHERE space_id = ?2",
                    params![ROOT_SPACE_ID, LEGACY_ROOT_SPACE_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate pages space_id: {e}")))?;
                tx.execute(
                    "UPDATE pages SET session_id = ?1 WHERE session_id = ?2",
                    params![BUILTIN_HORSIE_SESSION_ID, LEGACY_TI_SESSION_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate pages session_id: {e}")))?;
            }

            // `secret_policies` was replaced by `mcp_secrets` (#HorsieDev/262); its data
            // migration canonicalizes the legacy root space id itself.
            if table_exists(&tx, "mcp_secrets") {
                tx.execute(
                    "UPDATE OR IGNORE mcp_secrets SET space_id = ?2 WHERE space_id = ?1",
                    params![LEGACY_ROOT_SPACE_ID, ROOT_SPACE_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate mcp_secrets: {e}")))?;
            }
            if table_exists(&tx, "mcp_secret_values") {
                tx.execute(
                    "UPDATE OR IGNORE mcp_secret_values SET space_id = ?2 WHERE space_id = ?1",
                    params![LEGACY_ROOT_SPACE_ID, ROOT_SPACE_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate mcp_secret_values: {e}")))?;
            }

            if tbl_inter_space {
                tx.execute(
                    "UPDATE inter_space_messages SET from_space_id = ?1 WHERE from_space_id = ?2",
                    params![ROOT_SPACE_ID, LEGACY_ROOT_SPACE_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate inter_space from_space: {e}")))?;
                tx.execute(
                    "UPDATE inter_space_messages SET to_space_id = ?1 WHERE to_space_id = ?2",
                    params![ROOT_SPACE_ID, LEGACY_ROOT_SPACE_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate inter_space to_space: {e}")))?;
                tx.execute(
                    "UPDATE inter_space_messages SET from_bot_id = ?1 WHERE from_bot_id = ?2",
                    params![BUILTIN_HORSIE_BOT_ID, LEGACY_TI_BOT_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate inter_space from_bot: {e}")))?;
                tx.execute(
                    "UPDATE inter_space_messages SET to_bot_id = ?1 WHERE to_bot_id = ?2",
                    params![BUILTIN_HORSIE_BOT_ID, LEGACY_TI_BOT_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate inter_space to_bot: {e}")))?;
            }

            if tbl_comms_feed {
                tx.execute(
                    "UPDATE comms_feed_items
                     SET sender_space_id = ?1,
                         sender_space_name = CASE WHEN sender_space_name = ?2 THEN ?3 ELSE sender_space_name END
                     WHERE sender_space_id = ?4",
                    params![
                        ROOT_SPACE_ID,
                        LEGACY_ROOT_SPACE_NAME,
                        ROOT_SPACE_NAME,
                        LEGACY_ROOT_SPACE_ID
                    ],
                )
                .map_err(|e| AgentError::Storage(format!("migrate comms_feed sender: {e}")))?;
                tx.execute(
                    "UPDATE comms_feed_items
                     SET recipient_space_id = ?1,
                         recipient_space_name = CASE WHEN recipient_space_name = ?2 THEN ?3 ELSE recipient_space_name END
                     WHERE recipient_space_id = ?4",
                    params![
                        ROOT_SPACE_ID,
                        LEGACY_ROOT_SPACE_NAME,
                        ROOT_SPACE_NAME,
                        LEGACY_ROOT_SPACE_ID
                    ],
                )
                .map_err(|e| AgentError::Storage(format!("migrate comms_feed recipient: {e}")))?;
                tx.execute(
                    "UPDATE comms_feed_items
                     SET recipient_session_id = ?1
                     WHERE recipient_session_id = ?2",
                    params![BUILTIN_HORSIE_SESSION_ID, LEGACY_TI_SESSION_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate comms_feed session: {e}")))?;
            }

            if tbl_server_settings {
                tx.execute(
                    "UPDATE server_settings
                     SET value_json = replace(value_json, ?1, ?2)
                     WHERE instr(value_json, ?1) > 0",
                    params![LEGACY_ROOT_SPACE_ID, ROOT_SPACE_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate server_settings: {e}")))?;
            }

            if tbl_memory_files {
                tx.execute(
                    "UPDATE OR REPLACE agent_memory_files SET profile_id = ?1 WHERE profile_id = ?2",
                    params![new_space_profile, old_space_profile],
                )
                .map_err(|e| AgentError::Storage(format!("migrate memory space: {e}")))?;
                tx.execute(
                    "UPDATE OR REPLACE agent_memory_files SET profile_id = ?1 WHERE profile_id = ?2",
                    params![new_bot_profile, old_bot_profile],
                )
                .map_err(|e| AgentError::Storage(format!("migrate memory bot: {e}")))?;
            }

            if tbl_plugin_files {
                tx.execute(
                    "UPDATE OR REPLACE agent_plugin_files SET profile_id = ?1 WHERE profile_id = ?2",
                    params![new_space_profile, old_space_profile],
                )
                .map_err(|e| AgentError::Storage(format!("migrate plugin_files space: {e}")))?;
                tx.execute(
                    "UPDATE OR REPLACE agent_plugin_files SET profile_id = ?1 WHERE profile_id = ?2",
                    params![new_bot_profile, old_bot_profile],
                )
                .map_err(|e| AgentError::Storage(format!("migrate plugin_files bot: {e}")))?;
            }

            if tbl_plugin_state {
                tx.execute(
                    "UPDATE OR REPLACE agent_plugin_state SET profile_id = ?1 WHERE profile_id = ?2",
                    params![new_space_profile, old_space_profile],
                )
                .map_err(|e| AgentError::Storage(format!("migrate plugin_state space: {e}")))?;
                tx.execute(
                    "UPDATE OR REPLACE agent_plugin_state SET profile_id = ?1 WHERE profile_id = ?2",
                    params![new_bot_profile, old_bot_profile],
                )
                .map_err(|e| AgentError::Storage(format!("migrate plugin_state bot: {e}")))?;
            }

            if tbl_usage_events {
                tx.execute(
                    "UPDATE usage_events SET space_id = ?1 WHERE space_id = ?2",
                    params![ROOT_SPACE_ID, LEGACY_ROOT_SPACE_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate usage_events space: {e}")))?;
                tx.execute(
                    "UPDATE usage_events SET session_id = ?1 WHERE session_id = ?2",
                    params![BUILTIN_HORSIE_SESSION_ID, LEGACY_TI_SESSION_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate usage_events session: {e}")))?;
            }

            if tbl_activity_events {
                tx.execute(
                    "UPDATE activity_events SET space_id = ?1 WHERE space_id = ?2",
                    params![ROOT_SPACE_ID, LEGACY_ROOT_SPACE_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate activity_events space: {e}")))?;
            }

            if tbl_user_inbox {
                tx.execute(
                    "UPDATE user_inbox_items SET space_id = ?1 WHERE space_id = ?2",
                    params![ROOT_SPACE_ID, LEGACY_ROOT_SPACE_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate user_inbox space_id: {e}")))?;
                tx.execute(
                    "UPDATE user_inbox_items SET bot_id = ?1 WHERE bot_id = ?2",
                    params![BUILTIN_HORSIE_BOT_ID, LEGACY_TI_BOT_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate user_inbox bot_id: {e}")))?;
                tx.execute(
                    "UPDATE user_inbox_items SET session_id = ?1 WHERE session_id = ?2",
                    params![BUILTIN_HORSIE_SESSION_ID, LEGACY_TI_SESSION_ID],
                )
                .map_err(|e| AgentError::Storage(format!("migrate user_inbox session_id: {e}")))?;
            }
        }

        if tbl_user_inbox && (has_legacy_root || has_path_rewrite) {
            tx.execute(
                "UPDATE user_inbox_items
                 SET link = 'horsie://' || substr(link, 6)
                 WHERE link IS NOT NULL AND lower(substr(link, 1, 5)) = 'ti://'",
                [],
            )
            .map_err(|e| AgentError::Storage(format!("migrate user_inbox link: {e}")))?;
        }

        // Rewrite internal data_dir paths (for `migrate_from_ti`) and legacy bot/root dir names.
        if let Some((from_dirs, to_dir)) = rewrite_data_dir {
            let to_str = to_dir.to_string_lossy().to_string();
            for from_dir in from_dirs {
                let from_str = from_dir.to_string_lossy().to_string();

                if tbl_bots {
                    tx.execute(
                        "UPDATE bots SET bot_dir = replace(bot_dir, ?1, ?2) WHERE instr(bot_dir, ?1) > 0",
                        params![from_str, to_str],
                    )
                    .map_err(|e| AgentError::Storage(format!("rewrite bots.bot_dir: {e}")))?;
                }
                if tbl_sessions {
                    tx.execute(
                        "UPDATE sessions SET jsonl_path = replace(jsonl_path, ?1, ?2) WHERE instr(jsonl_path, ?1) > 0",
                        params![from_str, to_str],
                    )
                    .map_err(|e| AgentError::Storage(format!("rewrite sessions.jsonl_path: {e}")))?;
                }
                if col_spaces_workspace {
                    tx.execute(
                        "UPDATE spaces SET workspace_dir = replace(workspace_dir, ?1, ?2) WHERE instr(workspace_dir, ?1) > 0",
                        params![from_str, to_str],
                    )
                    .map_err(|e| AgentError::Storage(format!("rewrite spaces.workspace_dir: {e}")))?;
                }
                if tbl_comms_feed {
                    tx.execute(
                        "UPDATE comms_feed_items SET attachments_json = replace(attachments_json, ?1, ?2) WHERE instr(attachments_json, ?1) > 0",
                        params![from_str, to_str],
                    )
                    .map_err(|e| AgentError::Storage(format!("rewrite comms attachments: {e}")))?;
                }
                if tbl_issues && col_issues_image_paths {
                    tx.execute(
                        "UPDATE issues SET image_paths = replace(image_paths, ?1, ?2) WHERE instr(image_paths, ?1) > 0",
                        params![from_str, to_str],
                    )
                    .map_err(|e| AgentError::Storage(format!("rewrite issues.image_paths: {e}")))?;
                }
            }
        }

        // Only rewrite on-disk root bot/workspace directory segments when `migrate_from_ti`
        // actually renamed those directories inside `to_dir`. Direct-open fallback
        // (`rewrite_data_dir.is_none()`) preserves existing on-disk paths so files aren't orphaned.
        if has_path_rewrite {
            let old_bot_seg = format!("/bots/{LEGACY_TI_BOT_ID}");
            let new_bot_seg = format!("/bots/{BUILTIN_HORSIE_BOT_ID}");
            let old_ws_seg = format!("/workspaces/{LEGACY_ROOT_SPACE_ID}");
            let new_ws_seg = format!("/workspaces/{ROOT_SPACE_ID}");

            if tbl_bots {
                tx.execute(
                    "UPDATE bots SET bot_dir = replace(bot_dir, ?1, ?2) WHERE instr(bot_dir, ?1) > 0",
                    params![old_bot_seg, new_bot_seg],
                )
                .map_err(|e| AgentError::Storage(format!("rewrite root bot_dir segment: {e}")))?;
            }
            if tbl_sessions {
                tx.execute(
                    "UPDATE sessions SET jsonl_path = replace(jsonl_path, ?1, ?2) WHERE instr(jsonl_path, ?1) > 0",
                    params![old_bot_seg, new_bot_seg],
                )
                .map_err(|e| AgentError::Storage(format!("rewrite root jsonl_path segment: {e}")))?;
            }
            if col_spaces_workspace {
                tx.execute(
                    "UPDATE spaces SET workspace_dir = replace(workspace_dir, ?1, ?2) WHERE instr(workspace_dir, ?1) > 0",
                    params![old_ws_seg, new_ws_seg],
                )
                .map_err(|e| AgentError::Storage(format!("rewrite root workspace_dir segment: {e}")))?;
            }
        }

        if has_migrations_table {
            tx.execute(
                "INSERT OR IGNORE INTO migrations (name, applied_at) VALUES (?1, ?2)",
                params![HORSIE_REBRAND_ROOT_MIGRATION, now_str],
            )
            .map_err(|e| AgentError::Storage(format!("record rebrand migration: {e}")))?;
        }

        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit rebrand migration: {e}")))?;
        Ok(())
    })();

    if fk_was_on {
        let _ = conn.execute_batch("PRAGMA foreign_keys = ON;");
    }

    result?;
    Ok(has_legacy_root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comms::{InterSpaceMessageKind, NewInterSpaceMessage};
    use crate::pages::{PageBlock, PageSection};
    use crate::session_store::SessionStore;
    use crate::user_inbox::{UpsertUserInboxItem, UserInboxKind, UserInboxUrgency};
    use horsie_core::{IssueStatus, ThinkingLevel, new_id};
    use std::collections::BTreeMap;

    fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(root: &Path, cur: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in std::fs::read_dir(cur).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let rel = path.strip_prefix(root).unwrap().to_path_buf();
                if entry.file_type().unwrap().is_dir() {
                    walk(root, &path, out);
                } else {
                    out.insert(rel, std::fs::read(&path).unwrap());
                }
            }
        }
        let mut map = BTreeMap::new();
        walk(root, root, &mut map);
        map
    }

    #[cfg(unix)] // Unix-only: legacy ~/.ti migration rewrites '/'-separated paths; there are no ~/.ti installs on Windows (#HorsieDev/211)
    #[test]
    fn migrate_from_ti_copies_populated_dir_migrates_root_and_leaves_source_untouched() {
        let base = std::env::temp_dir().join(format!("horsie-migrate-test-{}", new_id()));
        let from_dir = base.join(".ti");
        let to_dir = base.join(".horsie");
        std::fs::create_dir_all(&from_dir).unwrap();

        // Populate a realistic legacy `~/.ti`-style directory:
        // 1. Open SessionStore to create schema & user data (spaces, issues, sessions, comms, pages, memory).
        let (work_space_id, issue_id, sess_id, page_id, user_inbox_id) = {
            let store = SessionStore::open(&from_dir).unwrap();
            let _root_bot = store.ensure_builtin_ti_bot(ThinkingLevel::Off).unwrap();
            let work = store.create_space("ProjectAlpha").unwrap();
            let issue = store
                .create_issue(&work.id, "Launch Horsie", "Phase 1 migration", IssueStatus::Todo, None)
                .unwrap();
            let sess = store
                .create_session_in_space(&work.id, Some("Alpha chat".into()), "demo", "demo-1")
                .unwrap();
            store
                .write_memory_file(
                    &SessionStore::space_profile_id(&work.id),
                    "notes.md",
                    "# Alpha Notes\nKeep me.\n",
                )
                .unwrap();
            store
                .write_memory_file(
                    &SessionStore::space_profile_id(ROOT_SPACE_ID),
                    "root-note.md",
                    "# Root Note\n",
                )
                .unwrap();
            let _comms = store
                .insert_inter_space_message(NewInterSpaceMessage {
                    id: None,
                    thread_id: None,
                    from_space_id: work.id.clone(),
                    from_bot_id: None,
                    to_space_id: ROOT_SPACE_ID.to_string(),
                    to_bot_id: Some(BUILTIN_HORSIE_BOT_ID.to_string()),
                    kind: InterSpaceMessageKind::Request,
                    subject: "Status check".to_string(),
                    body: "Ready for cutover".to_string(),
                    hop_count: 1,
                })
                .unwrap();
            let sections = vec![PageSection {
                id: "s1".to_string(),
                title: "Overview".to_string(),
                blocks: vec![PageBlock::Markdown {
                    id: "b1".to_string(),
                    content: "Migration check".to_string(),
                }],
            }];
            let page = store
                .create_page(
                    &work.id,
                    &sess.id,
                    "Cutover Plan",
                    "Summary",
                    sections,
                )
                .unwrap();
            let user_inbox_item = store
                .upsert_user_inbox_item(UpsertUserInboxItem {
                    space_id: ROOT_SPACE_ID.to_string(),
                    bot_id: Some(BUILTIN_HORSIE_BOT_ID.to_string()),
                    session_id: Some(BUILTIN_HORSIE_SESSION_ID.to_string()),
                    title: "Approve Horsie cutover".to_string(),
                    summary: "Verify parallel cutover".to_string(),
                    kind: UserInboxKind::Approval,
                    urgency: UserInboxUrgency::High,
                    link: Some("ti://page/p-legacy".to_string()),
                    dedup_key: Some("cutover-approval".to_string()),
                })
                .unwrap();
            let work_bot = store
                .ensure_space_bot(&work.id, ThinkingLevel::Medium)
                .unwrap();
            assert!(
                store
                    .set_bot_avatar(
                        BUILTIN_HORSIE_BOT_ID,
                        "image/png",
                        b"\x89PNG\r\n\x1a\nroot-avatar",
                        "0123456789abcdef",
                    )
                    .unwrap()
            );
            assert!(
                store
                    .set_bot_avatar(
                        &work_bot.id,
                        "image/webp",
                        b"RIFF\x10\x00\x00\x00WEBPVP8 work",
                        "fedcba9876543210",
                    )
                    .unwrap()
            );
            (work.id, issue.id, sess.id, page.id, user_inbox_item.id)
        };

        // 2. Downgrade `from_dir` into an authentic pre-rebrand `~/.ti` layout:
        //    - rename `horsie.db` -> `ti.db` (removing any `-wal`/`-shm` after checkpoint)
        //    - rewrite root IDs back to `__ti_root__` / `ti-root-bot` / `bot-ti-root-bot` / `"Ti"` / `"Ti Agent"`
        //    - rename `bots/horsie-root-bot` -> `bots/ti-root-bot`, `workspaces/__horsie_root__` -> `workspaces/__ti_root__`
        let horsie_db = from_dir.join(DB_FILENAME);
        let legacy_db = from_dir.join(LEGACY_DB_FILENAME);
        {
            let conn = Connection::open(&horsie_db).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;")
                .unwrap();
            conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
            conn.execute("UPDATE agent_profiles SET id = 'space:__ti_root__' WHERE id = 'space:__horsie_root__'", []).unwrap();
            conn.execute("UPDATE agent_profiles SET id = 'bot:ti-root-bot' WHERE id = 'bot:horsie-root-bot'", []).unwrap();
            conn.execute("UPDATE spaces SET id = '__ti_root__', name = 'Ti', agent_profile_id = 'space:__ti_root__' WHERE id = '__horsie_root__'", []).unwrap();
            conn.execute("UPDATE sessions SET id = 'bot-ti-root-bot', title = 'Ti Agent' WHERE id = 'bot-horsie-root-bot'", []).unwrap();
            conn.execute("UPDATE sessions SET space_id = '__ti_root__' WHERE space_id = '__horsie_root__'", []).unwrap();
            conn.execute("UPDATE bots SET id = 'ti-root-bot', space_id = '__ti_root__', session_id = 'bot-ti-root-bot', name = 'Ti Agent', agent_profile_id = 'bot:ti-root-bot', bot_dir = replace(bot_dir, '/bots/horsie-root-bot', '/bots/ti-root-bot') WHERE id = 'horsie-root-bot'", []).unwrap();
            conn.execute("UPDATE sessions SET jsonl_path = replace(jsonl_path, '/bots/horsie-root-bot', '/bots/ti-root-bot')", []).unwrap();
            conn.execute("UPDATE inter_space_messages SET to_space_id = '__ti_root__', to_bot_id = 'ti-root-bot' WHERE to_space_id = '__horsie_root__'", []).unwrap();
            let legacy_img_path = from_dir.join("attachments").join("shot.png");
            std::fs::create_dir_all(legacy_img_path.parent().unwrap()).unwrap();
            std::fs::write(&legacy_img_path, b"png-bytes").unwrap();
            let legacy_imgs_json = serde_json::to_string(&vec![legacy_img_path.to_string_lossy().to_string()]).unwrap();
            conn.execute(
                "UPDATE issues SET assigned_bot_id = 'ti-root-bot', image_paths = ?1 WHERE id = ?2",
                params![legacy_imgs_json, issue_id],
            )
            .unwrap();
            conn.execute(
                "UPDATE user_inbox_items SET space_id = '__ti_root__', bot_id = 'ti-root-bot', session_id = 'bot-ti-root-bot', link = 'ti://page/p-legacy' WHERE id = ?1",
                params![user_inbox_id],
            )
            .unwrap();
            conn.execute("UPDATE agent_memory_files SET profile_id = 'space:__ti_root__' WHERE profile_id = 'space:__horsie_root__'", []).unwrap();
            conn.execute("UPDATE agent_memory_files SET profile_id = 'bot:ti-root-bot' WHERE profile_id = 'bot:horsie-root-bot'", []).unwrap();
            conn.execute("DELETE FROM migrations WHERE name = ?1", params![HORSIE_REBRAND_ROOT_MIGRATION]).unwrap();
        }
        std::fs::rename(&horsie_db, &legacy_db).unwrap();
        let _ = std::fs::remove_file(from_dir.join("horsie.db-wal"));
        let _ = std::fs::remove_file(from_dir.join("horsie.db-shm"));
        rename_if_exists(
            &from_dir.join("bots").join(BUILTIN_HORSIE_BOT_ID),
            &from_dir.join("bots").join(LEGACY_TI_BOT_ID),
        )
        .unwrap();
        rename_if_exists(
            &from_dir.join("workspaces").join(ROOT_SPACE_ID),
            &from_dir.join("workspaces").join(LEGACY_ROOT_SPACE_ID),
        )
        .unwrap();
        std::fs::write(from_dir.join("ti.pid"), "99999\n").unwrap();
        std::fs::write(from_dir.join("app-settings.json"), r#"{"theme":"dark"}"#).unwrap();

        // Take a complete byte-for-byte snapshot of `from_dir` BEFORE migration.
        let before_snapshot = snapshot_tree(&from_dir);

        // Run migration!
        let report = migrate_from_ti(&from_dir, &to_dir).expect("migrate_from_ti should succeed");
        assert!(report.root_migrated);
        assert!(report.db_path.ends_with(DB_FILENAME));
        assert!(to_dir.join(DB_FILENAME).exists());
        assert!(!to_dir.join(LEGACY_DB_FILENAME).exists());
        assert!(!to_dir.join("ti.pid").exists());
        assert!(to_dir.join("app-settings.json").exists());
        assert!(to_dir.join("bots").join(BUILTIN_HORSIE_BOT_ID).is_dir());

        // CRITICAL: Verify `from_dir` is byte-for-byte untouched!
        let after_snapshot = snapshot_tree(&from_dir);
        assert_eq!(
            before_snapshot, after_snapshot,
            "source ~/.ti directory MUST remain byte-for-byte untouched"
        );

        // Re-running into non-empty `to_dir` must be refused safely.
        assert!(migrate_from_ti(&from_dir, &to_dir).is_err());

        // Open the migrated `~/.horsie` dir via SessionStore and verify all data is preserved & migrated!
        let migrated = SessionStore::open(&to_dir).expect("open migrated store");
        let root_space = migrated
            .get_space(ROOT_SPACE_ID)
            .unwrap()
            .expect("root space exists under __horsie_root__");
        assert_eq!(root_space.name, ROOT_SPACE_NAME);
        assert!(migrated.get_space(LEGACY_ROOT_SPACE_ID).unwrap().is_none());

        let root_bot = migrated
            .get_space_bot(ROOT_SPACE_ID)
            .unwrap()
            .expect("root bot migrated");
        assert_eq!(root_bot.id, BUILTIN_HORSIE_BOT_ID);
        assert_eq!(root_bot.session_id, BUILTIN_HORSIE_SESSION_ID);
        assert_eq!(root_bot.name, ROOT_SPACE_NAME);
        assert!(root_bot.bot_dir.starts_with(&report.to_dir));
        assert_eq!(root_bot.avatar_version.as_deref(), Some("0123456789abcdef"));
        let root_avatar = migrated
            .get_bot_avatar(BUILTIN_HORSIE_BOT_ID)
            .unwrap()
            .expect("root bot avatar preserved across migrate_from_ti");
        assert_eq!(root_avatar.0, "image/png");
        assert_eq!(root_avatar.1, b"\x89PNG\r\n\x1a\nroot-avatar");
        assert_eq!(root_avatar.2, "0123456789abcdef");

        let work_bot_migrated = migrated
            .get_space_bot(&work_space_id)
            .unwrap()
            .expect("work space bot preserved");
        assert_eq!(
            work_bot_migrated.avatar_version.as_deref(),
            Some("fedcba9876543210")
        );
        let work_avatar = migrated
            .get_bot_avatar(&work_bot_migrated.id)
            .unwrap()
            .expect("work space bot avatar preserved across migrate_from_ti");
        assert_eq!(work_avatar.0, "image/webp");
        assert_eq!(work_avatar.1, b"RIFF\x10\x00\x00\x00WEBPVP8 work");
        assert_eq!(work_avatar.2, "fedcba9876543210");

        // User space, issue, session, comms, page, and memory are all intact!
        let work_space = migrated.get_space(&work_space_id).unwrap().expect("work space");
        assert_eq!(work_space.name, "ProjectAlpha");
        let issue = migrated.get_issue(&issue_id).unwrap().expect("issue");
        assert_eq!(issue.title, "Launch Horsie");
        assert_eq!(
            issue.assigned_bot_id.as_deref(),
            Some(BUILTIN_HORSIE_BOT_ID)
        );
        assert_eq!(issue.image_paths.len(), 1);
        assert!(
            Path::new(&issue.image_paths[0]).starts_with(&report.to_dir),
            "issue image_paths must point into migrated to_dir, got: {:?}",
            issue.image_paths
        );
        let sess = migrated.get_session(&sess_id).unwrap().expect("session");
        assert_eq!(sess.title, "Alpha chat");
        assert!(sess.jsonl_path.starts_with(&report.to_dir));
        let page = migrated.get_page(&page_id).unwrap().expect("page");
        assert_eq!(page.title, "Cutover Plan");
        let work_mem = migrated
            .read_memory_file(&SessionStore::space_profile_id(&work_space_id), "notes.md")
            .unwrap()
            .expect("work space memory");
        assert!(work_mem.contains("Keep me."));
        let root_mem = migrated
            .read_memory_file(&SessionStore::space_profile_id(ROOT_SPACE_ID), "root-note.md")
            .unwrap()
            .expect("root space memory");
        assert!(root_mem.contains("Root Note"));
        let comms = migrated.list_inter_space_messages(None, None, 20).unwrap();
        assert_eq!(comms.len(), 1);
        assert_eq!(comms[0].to_space_id, ROOT_SPACE_ID);
        assert_eq!(comms[0].to_bot_id.as_deref(), Some(BUILTIN_HORSIE_BOT_ID));

        let inbox_item = migrated
            .get_user_inbox_item(&user_inbox_id)
            .unwrap()
            .expect("user inbox item preserved");
        assert_eq!(inbox_item.space_id, ROOT_SPACE_ID);
        assert_eq!(inbox_item.bot_id.as_deref(), Some(BUILTIN_HORSIE_BOT_ID));
        assert_eq!(
            inbox_item.session_id.as_deref(),
            Some(BUILTIN_HORSIE_SESSION_ID)
        );
        assert_eq!(inbox_item.link.as_deref(), Some("horsie://page/p-legacy"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn migrate_from_ti_rewrites_mcp_secret_values_for_legacy_root() {
        let base = std::env::temp_dir().join(format!(
            "horsie-migrate-secret-values-{}",
            uuid::Uuid::new_v4()
        ));
        let from_dir = base.join("ti");
        let to_dir = base.join("horsie");
        std::fs::create_dir_all(&from_dir).unwrap();

        // Seed a legacy DB with a legacy root space and a secret + DB value under it.
        {
            let store = SessionStore::open(&from_dir).unwrap();
            drop(store);
            let conn = rusqlite::Connection::open(from_dir.join("horsie.db")).unwrap();
            conn.execute(
                "UPDATE spaces SET id = ?1 WHERE id = ?2",
                params![LEGACY_ROOT_SPACE_ID, ROOT_SPACE_ID],
            )
            .unwrap();
            let now = "2026-12-01T00:00:00Z";
            conn.execute(
                "INSERT INTO mcp_secrets (space_id, name, source_kind, value_store, created_at, updated_at) \
                 VALUES (?1, 'root.tok', 'value', 'db', ?2, ?2)",
                params![LEGACY_ROOT_SPACE_ID, now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO mcp_secret_values (space_id, name, value) VALUES (?1, 'root.tok', 'legacy-secret-1234')",
                params![LEGACY_ROOT_SPACE_ID],
            )
            .unwrap();
            // Rename to ti.db as a legacy ~/.ti dir would have.
            drop(conn);
            std::fs::rename(from_dir.join("horsie.db"), from_dir.join("ti.db")).unwrap();
        }

        migrate_from_ti(&from_dir, &to_dir).expect("migrate_from_ti should succeed");

        let migrated = SessionStore::open(&to_dir).expect("open migrated store");
        let sec = migrated
            .get_mcp_secret(ROOT_SPACE_ID, "root.tok")
            .unwrap()
            .expect("root secret metadata rewritten to ROOT_SPACE_ID");
        assert_eq!(sec.space_id, ROOT_SPACE_ID);
        let db_values = crate::mcp_secrets::DbValueStore::new(migrated.clone());
        let val = crate::mcp_secrets::SecretValueStore::get(&db_values, ROOT_SPACE_ID, "root.tok")
            .unwrap()
            .expect("root secret value rewritten to ROOT_SPACE_ID");
        assert_eq!(val.expose(), "legacy-secret-1234");
        assert!(
            crate::mcp_secrets::SecretValueStore::get(&db_values, LEGACY_ROOT_SPACE_ID, "root.tok")
                .unwrap()
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
