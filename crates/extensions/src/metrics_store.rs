use crate::scheduler::format_utc_sortable;
use crate::session_store::SessionStore;
use async_trait::async_trait;
use ti_core::{
    ActivityEvent, ActivityKind, AgentError, Extension, ExtensionContext, Hook, IssueStatus,
    Message, MetricsQuery, MetricsStore, MetricsSummary, ModelUsageBreakdown, Result, Role,
    SourceUsageBreakdown, SpaceUsageBreakdown, UsageEvent,
};
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Cost estimator callback: `(provider_id, model_id, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens) -> Option<f64>`.
pub type CostEstimator =
    Arc<dyn Fn(&str, &str, u64, u64, u64, u64) -> Option<f64> + Send + Sync>;

/// SQLite v1 implementation of `MetricsStore`.
///
/// Uses indexed, append-only `usage_events` and `activity_events` tables so the schema
/// and event payloads map cleanly to future OTLP/collector or embedded analytical DB backends.
pub struct SqliteMetricsStore {
    db: Mutex<Connection>,
}

impl SqliteMetricsStore {
    /// Open (or initialize) the SQLite metrics tables in `data_dir/ti.db`.
    pub fn open_in_data_dir(data_dir: impl AsRef<Path>) -> Result<Arc<Self>> {
        let data_dir = data_dir.as_ref();
        std::fs::create_dir_all(data_dir)?;
        Self::open(data_dir.join("ti.db"))
    }

    /// Open (or initialize) the SQLite metrics tables in the given database file path.
    pub fn open(db_path: impl AsRef<Path>) -> Result<Arc<Self>> {
        let conn = Connection::open(db_path.as_ref())
            .map_err(|e| AgentError::Storage(format!("failed to open metrics sqlite db: {e}")))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;",
        )
        .map_err(|e| AgentError::Storage(format!("failed to configure metrics sqlite pragmas: {e}")))?;
        Self::init_schema(&conn)?;
        Ok(Arc::new(Self {
            db: Mutex::new(conn),
        }))
    }

    /// Open an isolated in-memory SQLite metrics store (useful for unit tests).
    pub fn open_in_memory() -> Result<Arc<Self>> {
        let conn = Connection::open_in_memory()
            .map_err(|e| AgentError::Storage(format!("failed to open in-memory metrics db: {e}")))?;
        Self::init_schema(&conn)?;
        Ok(Arc::new(Self {
            db: Mutex::new(conn),
        }))
    }

    fn init_schema(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS usage_events (
                id TEXT PRIMARY KEY,
                timestamp TEXT NOT NULL,
                space_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                is_bot INTEGER NOT NULL DEFAULT 0,
                provider_id TEXT NOT NULL,
                model_id TEXT NOT NULL,
                input_tokens INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                cache_write_tokens INTEGER NOT NULL DEFAULT 0,
                estimated_cost_usd REAL
            );
            CREATE INDEX IF NOT EXISTS idx_usage_events_ts
                ON usage_events(timestamp DESC);
            CREATE INDEX IF NOT EXISTS idx_usage_events_space_ts
                ON usage_events(space_id, timestamp DESC);
            CREATE INDEX IF NOT EXISTS idx_usage_events_model_ts
                ON usage_events(provider_id, model_id, timestamp DESC);

            CREATE TABLE IF NOT EXISTS activity_events (
                id TEXT PRIMARY KEY,
                timestamp TEXT NOT NULL,
                space_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                entity_id TEXT,
                cycle_time_secs INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_activity_events_ts
                ON activity_events(timestamp DESC);
            CREATE INDEX IF NOT EXISTS idx_activity_events_space_ts
                ON activity_events(space_id, timestamp DESC);
            CREATE INDEX IF NOT EXISTS idx_activity_events_kind_ts
                ON activity_events(kind, timestamp DESC);",
        )
        .map_err(|e| AgentError::Storage(format!("failed to init metrics sqlite schema: {e}")))?;
        Ok(())
    }

    fn insert_usage_stmt(stmt: &mut rusqlite::Statement<'_>, event: &UsageEvent) -> Result<()> {
        let ts = format_utc_sortable(event.timestamp);
        stmt.execute(params![
            event.id,
            ts,
            event.space_id,
            event.session_id,
            if event.is_bot { 1i64 } else { 0i64 },
            event.provider_id,
            event.model_id,
            event.input_tokens as i64,
            event.output_tokens as i64,
            event.cache_read_tokens as i64,
            event.cache_write_tokens as i64,
            event.estimated_cost_usd,
        ])
        .map_err(|e| AgentError::Storage(format!("failed to insert usage event: {e}")))?;
        Ok(())
    }

    fn insert_activity_stmt(
        stmt: &mut rusqlite::Statement<'_>,
        event: &ActivityEvent,
    ) -> Result<()> {
        let ts = format_utc_sortable(event.timestamp);
        stmt.execute(params![
            event.id,
            ts,
            event.space_id,
            event.kind.as_str(),
            event.entity_id,
            event.cycle_time_secs,
        ])
        .map_err(|e| AgentError::Storage(format!("failed to insert activity event: {e}")))?;
        Ok(())
    }
}

impl MetricsStore for SqliteMetricsStore {
    fn record_usage(&self, event: UsageEvent) -> Result<()> {
        let conn = self.db.lock().expect("metrics sqlite mutex poisoned");
        let mut stmt = conn
            .prepare_cached(
                "INSERT OR IGNORE INTO usage_events (
                    id, timestamp, space_id, session_id, is_bot, provider_id, model_id,
                    input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, estimated_cost_usd
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Self::insert_usage_stmt(&mut stmt, &event)
    }

    fn record_activity(&self, event: ActivityEvent) -> Result<()> {
        let conn = self.db.lock().expect("metrics sqlite mutex poisoned");
        let mut stmt = conn
            .prepare_cached(
                "INSERT OR IGNORE INTO activity_events (
                    id, timestamp, space_id, kind, entity_id, cycle_time_secs
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Self::insert_activity_stmt(&mut stmt, &event)
    }

    fn record_usage_batch(&self, events: &[UsageEvent]) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let mut conn = self.db.lock().expect("metrics sqlite mutex poisoned");
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO usage_events (
                        id, timestamp, space_id, session_id, is_bot, provider_id, model_id,
                        input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, estimated_cost_usd
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            for event in events {
                Self::insert_usage_stmt(&mut stmt, event)?;
            }
        }
        tx.commit()
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    fn record_activity_batch(&self, events: &[ActivityEvent]) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let mut conn = self.db.lock().expect("metrics sqlite mutex poisoned");
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO activity_events (
                        id, timestamp, space_id, kind, entity_id, cycle_time_secs
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            for event in events {
                Self::insert_activity_stmt(&mut stmt, event)?;
            }
        }
        tx.commit()
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    fn query_summary(&self, query: &MetricsQuery) -> Result<MetricsSummary> {
        let cutoff_str: Option<String> = query.cutoff().map(format_utc_sortable);
        let space_filter = query.space_id.as_deref();
        let conn = self.db.lock().expect("metrics sqlite mutex poisoned");
        let mut summary = MetricsSummary::default();

        // 1. Usage totals
        {
            let row = conn
                .query_row(
                    "SELECT
                        COUNT(*),
                        COALESCE(SUM(input_tokens), 0),
                        COALESCE(SUM(output_tokens), 0),
                        COALESCE(SUM(cache_read_tokens), 0),
                        COALESCE(SUM(cache_write_tokens), 0),
                        COALESCE(SUM(COALESCE(estimated_cost_usd, 0.0)), 0.0)
                     FROM usage_events
                     WHERE (?1 IS NULL OR timestamp >= ?1)
                       AND (?2 IS NULL OR space_id = ?2)",
                    params![cutoff_str, space_filter],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, f64>(5)?,
                        ))
                    },
                )
                .map_err(|e| AgentError::Storage(format!("failed to query usage totals: {e}")))?;

            summary.total_turns = row.0.max(0) as u64;
            summary.total_input_tokens = row.1.max(0) as u64;
            summary.total_output_tokens = row.2.max(0) as u64;
            summary.total_cache_read_tokens = row.3.max(0) as u64;
            summary.total_cache_write_tokens = row.4.max(0) as u64;
            summary.total_estimated_cost_usd = row.5.max(0.0);
        }

        // 2. Activity totals & average issue cycle time
        {
            let mut stmt = conn
                .prepare(
                    "SELECT kind, COUNT(*)
                     FROM activity_events
                     WHERE (?1 IS NULL OR timestamp >= ?1)
                       AND (?2 IS NULL OR space_id = ?2)
                     GROUP BY kind",
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![cutoff_str, space_filter], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            for row in rows {
                let (kind_str, count) = row.map_err(|e| AgentError::Storage(e.to_string()))?;
                let count = count.max(0) as u64;
                if let Some(kind) = ActivityKind::parse(&kind_str) {
                    match kind {
                        ActivityKind::SessionCreated => summary.sessions_created = count,
                        ActivityKind::SessionCompleted => summary.sessions_completed = count,
                        ActivityKind::IssueCreated => summary.issues_created = count,
                        ActivityKind::IssueCompleted => summary.issues_completed = count,
                    }
                }
            }

            let avg_cycle: Option<f64> = conn
                .query_row(
                    "SELECT AVG(CAST(cycle_time_secs AS REAL))
                     FROM activity_events
                     WHERE kind = 'issue_completed'
                       AND cycle_time_secs IS NOT NULL
                       AND (?1 IS NULL OR timestamp >= ?1)
                       AND (?2 IS NULL OR space_id = ?2)",
                    params![cutoff_str, space_filter],
                    |r| r.get(0),
                )
                .map_err(|e| AgentError::Storage(format!("failed to query avg cycle time: {e}")))?;
            summary.avg_issue_cycle_time_secs = avg_cycle;
        }

        // 3. Breakdown by model
        {
            let mut stmt = conn
                .prepare(
                    "SELECT
                        provider_id,
                        model_id,
                        COUNT(*),
                        COALESCE(SUM(input_tokens), 0),
                        COALESCE(SUM(output_tokens), 0),
                        COALESCE(SUM(cache_read_tokens), 0),
                        COALESCE(SUM(cache_write_tokens), 0),
                        COALESCE(SUM(COALESCE(estimated_cost_usd, 0.0)), 0.0)
                     FROM usage_events
                     WHERE (?1 IS NULL OR timestamp >= ?1)
                       AND (?2 IS NULL OR space_id = ?2)
                     GROUP BY provider_id, model_id
                     ORDER BY (COALESCE(SUM(input_tokens), 0) + COALESCE(SUM(output_tokens), 0)) DESC,
                              COALESCE(SUM(COALESCE(estimated_cost_usd, 0.0)), 0.0) DESC,
                              model_id ASC",
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![cutoff_str, space_filter], |r| {
                    Ok(ModelUsageBreakdown {
                        provider_id: r.get(0)?,
                        model_id: r.get(1)?,
                        turns: r.get::<_, i64>(2)?.max(0) as u64,
                        input_tokens: r.get::<_, i64>(3)?.max(0) as u64,
                        output_tokens: r.get::<_, i64>(4)?.max(0) as u64,
                        cache_read_tokens: r.get::<_, i64>(5)?.max(0) as u64,
                        cache_write_tokens: r.get::<_, i64>(6)?.max(0) as u64,
                        estimated_cost_usd: r.get::<_, f64>(7)?.max(0.0),
                    })
                })
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            for row in rows {
                summary
                    .by_model
                    .push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
            }
        }

        // 4. Breakdown by space (merge usage + activity so spaces with only sessions/issues appear too)
        {
            let mut by_space_map: HashMap<String, SpaceUsageBreakdown> = HashMap::new();

            let mut usage_stmt = conn
                .prepare(
                    "SELECT
                        space_id,
                        COUNT(*),
                        COALESCE(SUM(input_tokens), 0),
                        COALESCE(SUM(output_tokens), 0),
                        COALESCE(SUM(cache_read_tokens), 0),
                        COALESCE(SUM(cache_write_tokens), 0),
                        COALESCE(SUM(COALESCE(estimated_cost_usd, 0.0)), 0.0)
                     FROM usage_events
                     WHERE (?1 IS NULL OR timestamp >= ?1)
                       AND (?2 IS NULL OR space_id = ?2)
                     GROUP BY space_id",
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let usage_rows = usage_stmt
                .query_map(params![cutoff_str, space_filter], |r| {
                    Ok(SpaceUsageBreakdown {
                        space_id: r.get(0)?,
                        turns: r.get::<_, i64>(1)?.max(0) as u64,
                        input_tokens: r.get::<_, i64>(2)?.max(0) as u64,
                        output_tokens: r.get::<_, i64>(3)?.max(0) as u64,
                        cache_read_tokens: r.get::<_, i64>(4)?.max(0) as u64,
                        cache_write_tokens: r.get::<_, i64>(5)?.max(0) as u64,
                        estimated_cost_usd: r.get::<_, f64>(6)?.max(0.0),
                        sessions_created: 0,
                        issues_completed: 0,
                    })
                })
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            for row in usage_rows {
                let item = row.map_err(|e| AgentError::Storage(e.to_string()))?;
                by_space_map.insert(item.space_id.clone(), item);
            }

            let mut act_stmt = conn
                .prepare(
                    "SELECT space_id, kind, COUNT(*)
                     FROM activity_events
                     WHERE (?1 IS NULL OR timestamp >= ?1)
                       AND (?2 IS NULL OR space_id = ?2)
                     GROUP BY space_id, kind",
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let act_rows = act_stmt
                .query_map(params![cutoff_str, space_filter], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            for row in act_rows {
                let (space_id, kind_str, count) =
                    row.map_err(|e| AgentError::Storage(e.to_string()))?;
                let count = count.max(0) as u64;
                let entry = by_space_map
                    .entry(space_id.clone())
                    .or_insert_with(|| SpaceUsageBreakdown {
                        space_id,
                        ..Default::default()
                    });
                match ActivityKind::parse(&kind_str) {
                    Some(ActivityKind::SessionCreated) => entry.sessions_created = count,
                    Some(ActivityKind::IssueCompleted) => entry.issues_completed = count,
                    _ => {}
                }
            }

            let mut spaces: Vec<SpaceUsageBreakdown> = by_space_map.into_values().collect();
            spaces.sort_by(|a, b| {
                b.total_tokens()
                    .cmp(&a.total_tokens())
                    .then_with(|| {
                        b.estimated_cost_usd
                            .partial_cmp(&a.estimated_cost_usd)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .then_with(|| b.sessions_created.cmp(&a.sessions_created))
                    .then_with(|| a.space_id.cmp(&b.space_id))
            });
            summary.by_space = spaces;
        }

        // 5. Breakdown by source (Coding Sessions vs. Bots)
        {
            let mut stmt = conn
                .prepare(
                    "SELECT
                        is_bot,
                        COUNT(*),
                        COALESCE(SUM(input_tokens), 0),
                        COALESCE(SUM(output_tokens), 0),
                        COALESCE(SUM(cache_read_tokens), 0),
                        COALESCE(SUM(cache_write_tokens), 0),
                        COALESCE(SUM(COALESCE(estimated_cost_usd, 0.0)), 0.0)
                     FROM usage_events
                     WHERE (?1 IS NULL OR timestamp >= ?1)
                       AND (?2 IS NULL OR space_id = ?2)
                     GROUP BY is_bot
                     ORDER BY is_bot ASC",
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![cutoff_str, space_filter], |r| {
                    Ok(SourceUsageBreakdown {
                        is_bot: r.get::<_, i64>(0)? != 0,
                        turns: r.get::<_, i64>(1)?.max(0) as u64,
                        input_tokens: r.get::<_, i64>(2)?.max(0) as u64,
                        output_tokens: r.get::<_, i64>(3)?.max(0) as u64,
                        cache_read_tokens: r.get::<_, i64>(4)?.max(0) as u64,
                        cache_write_tokens: r.get::<_, i64>(5)?.max(0) as u64,
                        estimated_cost_usd: r.get::<_, f64>(6)?.max(0.0),
                    })
                })
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            for row in rows {
                summary
                    .by_source
                    .push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
            }
        }

        Ok(summary)
    }
}

/// Summary of how many historical events were scanned and submitted during backfill.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackfillReport {
    pub usage_events: usize,
    pub activity_events: usize,
}

/// Idempotently derive and backfill baseline session, issue, and historical token usage metrics
/// from an existing `SessionStore` (SQLite metadata + per-session JSONL logs) into `metrics`.
///
/// Safe to run repeatedly: every event uses a deterministic ID (`msg:{id}`, `session_created:{id}`,
/// `session_completed:{id}`, `issue_created:{id}`, `issue_completed:{id}`) so `INSERT OR IGNORE`
/// ensures zero duplicates.
pub fn backfill_metrics_from_session_store<F>(
    session_store: &SessionStore,
    metrics: &dyn MetricsStore,
    estimate_cost: F,
) -> Result<BackfillReport>
where
    F: Fn(&str, &str, u64, u64, u64, u64) -> Option<f64>,
{
    let mut usage_events = Vec::new();
    let mut activity_events = Vec::new();

    // 1. Sessions & per-session JSONL usage messages
    let sessions = session_store.list_all_sessions_with_is_bot()?;
    for (sess, is_bot) in sessions {
        if !is_bot && sess.parent_session_id.is_none() {
            activity_events.push(ActivityEvent {
                id: format!("session_created:{}", sess.id),
                timestamp: sess.created_at,
                space_id: sess.space_id.clone(),
                kind: ActivityKind::SessionCreated,
                entity_id: Some(sess.id.clone()),
                cycle_time_secs: None,
            });
            if let Some(archived_at) = sess.archived_at {
                activity_events.push(ActivityEvent {
                    id: format!("session_completed:{}", sess.id),
                    timestamp: archived_at,
                    space_id: sess.space_id.clone(),
                    kind: ActivityKind::SessionCompleted,
                    entity_id: Some(sess.id.clone()),
                    cycle_time_secs: None,
                });
            }
        }

        if let Ok(messages) = session_store.load_messages(&sess.id) {
            for msg in messages {
                if msg.role != Role::Assistant {
                    continue;
                }
                let Some(u) = msg.usage else {
                    continue;
                };
                let cache_read = u.cache_read_tokens.unwrap_or(0);
                let cache_write = u.cache_write_tokens.unwrap_or(0);
                let estimated_cost_usd = estimate_cost(
                    &sess.provider_id,
                    &sess.model_id,
                    u.input_tokens,
                    u.output_tokens,
                    cache_read,
                    cache_write,
                );
                usage_events.push(UsageEvent {
                    id: format!("msg:{}", msg.id),
                    timestamp: msg.created_at,
                    space_id: sess.space_id.clone(),
                    session_id: sess.id.clone(),
                    is_bot,
                    provider_id: sess.provider_id.clone(),
                    model_id: sess.model_id.clone(),
                    input_tokens: u.input_tokens,
                    output_tokens: u.output_tokens,
                    cache_read_tokens: cache_read,
                    cache_write_tokens: cache_write,
                    estimated_cost_usd,
                });
            }
        }
    }

    // 2. Issues & completed issue cycle times
    let issues = session_store.list_all_issues()?;
    for issue in issues {
        activity_events.push(ActivityEvent {
            id: format!("issue_created:{}", issue.id),
            timestamp: issue.created_at,
            space_id: issue.space_id.clone(),
            kind: ActivityKind::IssueCreated,
            entity_id: Some(issue.id.clone()),
            cycle_time_secs: None,
        });
        if issue.status == IssueStatus::Done {
            let cycle_secs = (issue.updated_at - issue.created_at).num_seconds().max(0);
            activity_events.push(ActivityEvent {
                id: format!("issue_completed:{}", issue.id),
                timestamp: issue.updated_at,
                space_id: issue.space_id.clone(),
                kind: ActivityKind::IssueCompleted,
                entity_id: Some(issue.id.clone()),
                cycle_time_secs: Some(cycle_secs),
            });
        }
    }

    let report = BackfillReport {
        usage_events: usage_events.len(),
        activity_events: activity_events.len(),
    };

    metrics.record_usage_batch(&usage_events)?;
    metrics.record_activity_batch(&activity_events)?;

    Ok(report)
}

struct MetricsHook {
    session_store: Arc<SessionStore>,
    metrics: Arc<dyn MetricsStore>,
    cost_estimator: CostEstimator,
}

#[async_trait]
impl Hook for MetricsHook {
    fn id(&self) -> &str {
        "ti.metrics"
    }

    async fn on_message_appended(&self, session_id: &str, message: &Message) -> Result<()> {
        if message.role != Role::Assistant {
            return Ok(());
        }
        let Some(usage) = message.usage.clone() else {
            return Ok(());
        };

        let session_store = self.session_store.clone();
        let metrics = self.metrics.clone();
        let cost_estimator = self.cost_estimator.clone();
        let session_id = session_id.to_string();
        let msg_id = message.id.clone();
        let msg_ts = message.created_at;

        // Dispatch write off the async turn thread so recording metrics never slows down turns.
        tokio::task::spawn_blocking(move || {
            let Ok(Some((sess, is_bot))) = session_store.get_session_with_is_bot(&session_id) else {
                return;
            };
            let cache_read = usage.cache_read_tokens.unwrap_or(0);
            let cache_write = usage.cache_write_tokens.unwrap_or(0);
            let estimated_cost_usd = (cost_estimator)(
                &sess.provider_id,
                &sess.model_id,
                usage.input_tokens,
                usage.output_tokens,
                cache_read,
                cache_write,
            );
            let event = UsageEvent {
                id: format!("msg:{msg_id}"),
                timestamp: msg_ts,
                space_id: sess.space_id,
                session_id: sess.id,
                is_bot,
                provider_id: sess.provider_id,
                model_id: sess.model_id,
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cache_read_tokens: cache_read,
                cache_write_tokens: cache_write,
                estimated_cost_usd,
            };
            if let Err(err) = metrics.record_usage(event) {
                tracing::warn!(error = %err, "failed to record usage metric");
            }
        });

        Ok(())
    }
}

/// First-class extension that wires `MetricsStore` into `ti-core`'s hook pipeline
/// to capture LLM turn token usage and estimated cost automatically.
pub struct MetricsExtension {
    session_store: Arc<SessionStore>,
    metrics: Arc<dyn MetricsStore>,
    cost_estimator: CostEstimator,
}

impl MetricsExtension {
    pub fn new(
        session_store: Arc<SessionStore>,
        metrics: Arc<dyn MetricsStore>,
        cost_estimator: CostEstimator,
    ) -> Self {
        Self {
            session_store,
            metrics,
            cost_estimator,
        }
    }
}

impl Extension for MetricsExtension {
    fn id(&self) -> &str {
        "ti.extension.metrics"
    }

    fn name(&self) -> &str {
        "Metrics Telemetry (Token Usage, Cost & Productivity)"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_hook(Arc::new(MetricsHook {
            session_store: self.session_store.clone(),
            metrics: self.metrics.clone(),
            cost_estimator: self.cost_estimator.clone(),
        }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};
    use ti_core::{ContentBlock, MetricsTimeRange, Usage};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}_{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sqlite_metrics_records_filters_and_aggregates() {
        let store = SqliteMetricsStore::open_in_memory().unwrap();
        let now = Utc::now();

        // Usage events across 2 spaces, 2 models, coding sessions & bots, and multiple time windows
        store
            .record_usage_batch(&[
                UsageEvent {
                    id: "u-recent-a".into(),
                    timestamp: now - Duration::hours(2),
                    space_id: "space-a".into(),
                    session_id: "s1".into(),
                    is_bot: false,
                    provider_id: "anthropic".into(),
                    model_id: "claude-sonnet-4".into(),
                    input_tokens: 100_000,
                    output_tokens: 10_000,
                    cache_read_tokens: 60_000,
                    cache_write_tokens: 5_000,
                    estimated_cost_usd: Some(0.30),
                },
                UsageEvent {
                    id: "u-recent-bot".into(),
                    timestamp: now - Duration::hours(6),
                    space_id: "space-b".into(),
                    session_id: "b1".into(),
                    is_bot: true,
                    provider_id: "vertex".into(),
                    model_id: "gemini-2.5-pro".into(),
                    input_tokens: 50_000,
                    output_tokens: 5_000,
                    cache_read_tokens: 20_000,
                    cache_write_tokens: 0,
                    estimated_cost_usd: Some(0.12),
                },
                UsageEvent {
                    id: "u-week-a".into(),
                    timestamp: now - Duration::days(3),
                    space_id: "space-a".into(),
                    session_id: "s2".into(),
                    is_bot: false,
                    provider_id: "anthropic".into(),
                    model_id: "claude-sonnet-4".into(),
                    input_tokens: 40_000,
                    output_tokens: 4_000,
                    cache_read_tokens: 10_000,
                    cache_write_tokens: 0,
                    estimated_cost_usd: Some(0.15),
                },
                UsageEvent {
                    id: "u-old".into(),
                    timestamp: now - Duration::days(45),
                    space_id: "space-b".into(),
                    session_id: "s3".into(),
                    is_bot: false,
                    provider_id: "openai".into(),
                    model_id: "gpt-4.1".into(),
                    input_tokens: 200_000,
                    output_tokens: 20_000,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    estimated_cost_usd: Some(0.80),
                },
            ])
            .unwrap();

        store
            .record_activity_batch(&[
                ActivityEvent {
                    id: "a1".into(),
                    timestamp: now - Duration::hours(3),
                    space_id: "space-a".into(),
                    kind: ActivityKind::SessionCreated,
                    entity_id: Some("s1".into()),
                    cycle_time_secs: None,
                },
                ActivityEvent {
                    id: "a2".into(),
                    timestamp: now - Duration::hours(1),
                    space_id: "space-a".into(),
                    kind: ActivityKind::IssueCompleted,
                    entity_id: Some("i1".into()),
                    cycle_time_secs: Some(3600),
                },
                ActivityEvent {
                    id: "a3".into(),
                    timestamp: now - Duration::days(2),
                    space_id: "space-a".into(),
                    kind: ActivityKind::IssueCompleted,
                    entity_id: Some("i2".into()),
                    cycle_time_secs: Some(7200),
                },
                ActivityEvent {
                    id: "a4".into(),
                    timestamp: now - Duration::days(40),
                    space_id: "space-b".into(),
                    kind: ActivityKind::IssueCompleted,
                    entity_id: Some("i3".into()),
                    cycle_time_secs: Some(86_400),
                },
            ])
            .unwrap();

        // 1. Last 24h Global
        let s24 = store
            .query_summary(&MetricsQuery {
                time_range: MetricsTimeRange::Last24h,
                space_id: None,
                now: Some(now),
            })
            .unwrap();
        assert_eq!(s24.total_turns, 2);
        assert_eq!(s24.total_input_tokens, 150_000);
        assert_eq!(s24.total_output_tokens, 15_000);
        assert_eq!(s24.total_cache_read_tokens, 80_000);
        assert!((s24.total_estimated_cost_usd - 0.42).abs() < 1e-6);
        assert_eq!(s24.sessions_created, 1);
        assert_eq!(s24.issues_completed, 1);
        assert_eq!(s24.avg_issue_cycle_time_secs, Some(3600.0));
        assert_eq!(s24.by_model.len(), 2);
        assert_eq!(s24.by_model[0].model_id, "claude-sonnet-4");
        assert_eq!(s24.by_space.len(), 2);
        assert_eq!(s24.by_source.len(), 2);
        assert!(!s24.by_source[0].is_bot);
        assert!(s24.by_source[1].is_bot);

        // 2. Last 7d filtered to space-a
        let s7_a = store
            .query_summary(&MetricsQuery {
                time_range: MetricsTimeRange::Last7d,
                space_id: Some("space-a".into()),
                now: Some(now),
            })
            .unwrap();
        assert_eq!(s7_a.total_turns, 2);
        assert_eq!(s7_a.total_input_tokens, 140_000);
        assert_eq!(s7_a.issues_completed, 2);
        assert_eq!(s7_a.avg_issue_cycle_time_secs, Some(5400.0));
        assert_eq!(s7_a.by_model.len(), 1);
        assert_eq!(s7_a.by_source.len(), 1);
        assert!(!s7_a.by_source[0].is_bot);

        // 3. All time Global includes 45-day-old event
        let s_all = store
            .query_summary(&MetricsQuery {
                time_range: MetricsTimeRange::All,
                space_id: None,
                now: Some(now),
            })
            .unwrap();
        assert_eq!(s_all.total_turns, 4);
        assert_eq!(s_all.issues_completed, 3);
        assert_eq!(s_all.by_model.len(), 3);
        assert_eq!(s_all.by_model[0].model_id, "gpt-4.1");
    }

    #[test]
    fn backfill_is_idempotent_and_tracks_live_session_and_issue_lifecycle() {
        let dir = temp_dir("ti_metrics_backfill");
        let session_store = SessionStore::open(&dir).unwrap();
        let metrics = SqliteMetricsStore::open_in_data_dir(&dir).unwrap();

        // Create historical data BEFORE attaching metrics store (simulating upgrade/first run)
        let space = session_store.create_space("Alpha").unwrap();
        let sess = session_store
            .create_session_in_space(
                &space.id,
                Some("Historical Session".into()),
                "anthropic",
                "claude-sonnet-4",
            )
            .unwrap();
        let mut assistant_msg = Message::new(
            Role::Assistant,
            vec![ContentBlock::Text {
                text: "done".into(),
            }],
        );
        assistant_msg.usage = Some(Usage {
            input_tokens: 20_000,
            output_tokens: 1_500,
            cache_read_tokens: Some(12_000),
            cache_write_tokens: Some(1_000),
        });
        session_store.append_message(&sess.id, &assistant_msg).unwrap();
        session_store.archive_session(&sess.id).unwrap();

        let mut issue = session_store
            .create_issue(&space.id, "Ship metrics", "details", IssueStatus::Todo, None)
            .unwrap();
        issue.status = IssueStatus::Done;
        session_store.update_issue(&issue).unwrap();

        let estimator = |_p: &str, _m: &str, inp: u64, out: u64, _cr: u64, _cw: u64| {
            Some((inp as f64 + out as f64) * 0.000_005)
        };

        // Run backfill twice — totals must remain identical (idempotent)
        let r1 = backfill_metrics_from_session_store(&session_store, metrics.as_ref(), estimator)
            .unwrap();
        let r2 = backfill_metrics_from_session_store(&session_store, metrics.as_ref(), estimator)
            .unwrap();
        assert_eq!(r1, r2);
        assert_eq!(r1.usage_events, 1);
        assert_eq!(r1.activity_events, 4);

        let summary = metrics
            .query_summary(&MetricsQuery::new(
                MetricsTimeRange::All,
                Some(space.id.clone()),
            ))
            .unwrap();
        assert_eq!(summary.total_turns, 1);
        assert_eq!(summary.total_input_tokens, 20_000);
        assert_eq!(summary.total_output_tokens, 1_500);
        assert_eq!(summary.sessions_created, 1);
        assert_eq!(summary.sessions_completed, 1);
        assert_eq!(summary.issues_created, 1);
        assert_eq!(summary.issues_completed, 1);
        assert!(summary.avg_issue_cycle_time_secs.is_some());

        // Now attach live metrics store and create/complete another issue via move_issue_to_position
        session_store.set_metrics_store(metrics.clone());
        let live_issue = session_store
            .create_issue(&space.id, "Live issue", "", IssueStatus::Todo, None)
            .unwrap();
        session_store
            .move_issue_to_position(&live_issue.id, IssueStatus::Done, None)
            .unwrap();

        let summary_after = metrics
            .query_summary(&MetricsQuery::new(
                MetricsTimeRange::All,
                Some(space.id.clone()),
            ))
            .unwrap();
        assert_eq!(summary_after.issues_created, 2);
        assert_eq!(summary_after.issues_completed, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
