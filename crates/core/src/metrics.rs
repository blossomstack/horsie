use crate::error::Result;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

/// A single completed LLM turn's token usage and estimated cost.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UsageEvent {
    /// Unique event identifier (UUID for live events, or deterministic ID for idempotent backfill).
    pub id: String,
    pub timestamp: DateTime<Utc>,
    pub space_id: String,
    pub session_id: String,
    pub is_bot: bool,
    pub provider_id: String,
    pub model_id: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub estimated_cost_usd: Option<f64>,
}

/// Productivity / lifecycle activity categories tracked in the metrics store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    SessionCreated,
    SessionCompleted,
    IssueCreated,
    IssueCompleted,
}

impl ActivityKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::SessionCreated => "session_created",
            Self::SessionCompleted => "session_completed",
            Self::IssueCreated => "issue_created",
            Self::IssueCompleted => "issue_completed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "session_created" => Some(Self::SessionCreated),
            "session_completed" => Some(Self::SessionCompleted),
            "issue_created" => Some(Self::IssueCreated),
            "issue_completed" => Some(Self::IssueCompleted),
            _ => None,
        }
    }
}

/// A single session or issue lifecycle event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActivityEvent {
    /// Unique event identifier (UUID or deterministic ID for idempotent backfill).
    pub id: String,
    pub timestamp: DateTime<Utc>,
    pub space_id: String,
    pub kind: ActivityKind,
    pub entity_id: Option<String>,
    /// Elapsed seconds from creation to completion (populated for `IssueCompleted`).
    pub cycle_time_secs: Option<i64>,
}

/// Time window filter for metrics queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MetricsTimeRange {
    Last24h,
    #[default]
    Last7d,
    Last30d,
    All,
}

impl MetricsTimeRange {
    pub const ALL: [Self; 4] = [Self::Last24h, Self::Last7d, Self::Last30d, Self::All];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Last24h => "24h",
            Self::Last7d => "7d",
            Self::Last30d => "30d",
            Self::All => "All",
        }
    }

    /// Returns the inclusive lower-bound UTC timestamp for this range, or `None` for `All`.
    pub fn cutoff(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self {
            Self::Last24h => Some(now - Duration::hours(24)),
            Self::Last7d => Some(now - Duration::days(7)),
            Self::Last30d => Some(now - Duration::days(30)),
            Self::All => None,
        }
    }
}

/// Filter parameters for querying aggregated metrics.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MetricsQuery {
    pub time_range: MetricsTimeRange,
    /// `None` queries globally across all spaces; `Some(id)` filters to a single space.
    pub space_id: Option<String>,
    /// Optional reference "now" timestamp (defaults to `Utc::now()` when `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now: Option<DateTime<Utc>>,
}

impl MetricsQuery {
    pub fn new(time_range: MetricsTimeRange, space_id: Option<String>) -> Self {
        Self {
            time_range,
            space_id,
            now: None,
        }
    }

    pub fn effective_now(&self) -> DateTime<Utc> {
        self.now.unwrap_or_else(Utc::now)
    }

    pub fn cutoff(&self) -> Option<DateTime<Utc>> {
        self.time_range.cutoff(self.effective_now())
    }
}

/// Token & cost totals broken down by `(provider_id, model_id)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ModelUsageBreakdown {
    pub provider_id: String,
    pub model_id: String,
    pub turns: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub estimated_cost_usd: f64,
}

impl ModelUsageBreakdown {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// Token, cost & productivity totals broken down by `space_id`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SpaceUsageBreakdown {
    pub space_id: String,
    pub turns: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub estimated_cost_usd: f64,
    pub sessions_created: u64,
    pub issues_completed: u64,
}

impl SpaceUsageBreakdown {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// Token & cost totals broken down by source (`is_bot == false` coding sessions vs. `is_bot == true` bots).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SourceUsageBreakdown {
    pub is_bot: bool,
    pub turns: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub estimated_cost_usd: f64,
}

impl SourceUsageBreakdown {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    pub fn label(&self) -> &'static str {
        if self.is_bot {
            "Bots"
        } else {
            "Coding Sessions"
        }
    }
}

/// Aggregated metrics response returned by `MetricsStore::query_summary`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MetricsSummary {
    pub total_turns: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cache_read_tokens: u64,
    pub total_cache_write_tokens: u64,
    pub total_estimated_cost_usd: f64,
    pub sessions_created: u64,
    pub sessions_completed: u64,
    pub issues_created: u64,
    pub issues_completed: u64,
    pub avg_issue_cycle_time_secs: Option<f64>,
    pub by_model: Vec<ModelUsageBreakdown>,
    pub by_space: Vec<SpaceUsageBreakdown>,
    pub by_source: Vec<SourceUsageBreakdown>,
}

impl MetricsSummary {
    pub fn total_tokens(&self) -> u64 {
        self.total_input_tokens
            .saturating_add(self.total_output_tokens)
    }

    pub fn cache_hit_pct(&self) -> Option<u8> {
        if self.total_input_tokens == 0 || self.total_cache_read_tokens == 0 {
            return None;
        }
        let pct = ((self.total_cache_read_tokens as f64 / self.total_input_tokens as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8;
        Some(pct)
    }

    pub fn is_empty(&self) -> bool {
        self.total_turns == 0
            && self.sessions_created == 0
            && self.sessions_completed == 0
            && self.issues_created == 0
            && self.issues_completed == 0
    }
}

/// Backend-agnostic pluggable storage abstraction for token usage, cost,
/// and session/issue productivity metrics.
///
/// Backed by SQLite in v1 (`SqliteMetricsStore`), and designed so future
/// implementations can target an external OTLP collector/DB or an embedded
/// analytical/time-series DB (e.g., DuckDB) without changing call sites.
pub trait MetricsStore: Send + Sync {
    /// Record a single completed LLM turn's usage event.
    fn record_usage(&self, event: UsageEvent) -> Result<()>;

    /// Record a single session or issue lifecycle activity event.
    fn record_activity(&self, event: ActivityEvent) -> Result<()>;

    /// Record a batch of usage events (default implementation delegates to `record_usage`).
    fn record_usage_batch(&self, events: &[UsageEvent]) -> Result<()> {
        for event in events {
            self.record_usage(event.clone())?;
        }
        Ok(())
    }

    /// Record a batch of activity events (default implementation delegates to `record_activity`).
    fn record_activity_batch(&self, events: &[ActivityEvent]) -> Result<()> {
        for event in events {
            self.record_activity(event.clone())?;
        }
        Ok(())
    }

    /// Query aggregated usage, cost, and productivity metrics for the given filter.
    fn query_summary(&self, query: &MetricsQuery) -> Result<MetricsSummary>;
}

/// Format an average duration in seconds into a concise human-readable string
/// (e.g., `"45s"`, `"12m"`, `"3.5h"`, `"2.1d"`).
pub fn format_duration_secs(secs: f64) -> String {
    let secs = secs.max(0.0);
    if secs < 60.0 {
        format!("{}s", secs.round() as u64)
    } else if secs < 3600.0 {
        let mins = secs / 60.0;
        if mins >= 10.0 {
            format!("{}m", mins.round() as u64)
        } else {
            format!("{mins:.1}m")
        }
    } else if secs < 86_400.0 {
        let hours = secs / 3600.0;
        if hours >= 10.0 {
            format!("{}h", hours.round() as u64)
        } else {
            format!("{hours:.1}h")
        }
    } else {
        let days = secs / 86_400.0;
        if days >= 10.0 {
            format!("{}d", days.round() as u64)
        } else {
            format!("{days:.1}d")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Minimal in-memory `MetricsStore` to verify trait isolation and custom backend compatibility.
    #[derive(Default)]
    struct InMemoryMetricsStore {
        usage: Mutex<Vec<UsageEvent>>,
        activity: Mutex<Vec<ActivityEvent>>,
    }

    impl MetricsStore for InMemoryMetricsStore {
        fn record_usage(&self, event: UsageEvent) -> Result<()> {
            self.usage.lock().unwrap().push(event);
            Ok(())
        }

        fn record_activity(&self, event: ActivityEvent) -> Result<()> {
            self.activity.lock().unwrap().push(event);
            Ok(())
        }

        fn query_summary(&self, query: &MetricsQuery) -> Result<MetricsSummary> {
            let cutoff = query.cutoff();
            let usage = self.usage.lock().unwrap();
            let activity = self.activity.lock().unwrap();
            let mut summary = MetricsSummary::default();

            for u in usage.iter() {
                if let Some(c) = cutoff {
                    if u.timestamp < c {
                        continue;
                    }
                }
                if let Some(ref sid) = query.space_id {
                    if &u.space_id != sid {
                        continue;
                    }
                }
                summary.total_turns += 1;
                summary.total_input_tokens += u.input_tokens;
                summary.total_output_tokens += u.output_tokens;
                summary.total_cache_read_tokens += u.cache_read_tokens;
                summary.total_cache_write_tokens += u.cache_write_tokens;
                summary.total_estimated_cost_usd += u.estimated_cost_usd.unwrap_or(0.0);
            }
            for a in activity.iter() {
                if let Some(c) = cutoff {
                    if a.timestamp < c {
                        continue;
                    }
                }
                if let Some(ref sid) = query.space_id {
                    if &a.space_id != sid {
                        continue;
                    }
                }
                match a.kind {
                    ActivityKind::SessionCreated => summary.sessions_created += 1,
                    ActivityKind::SessionCompleted => summary.sessions_completed += 1,
                    ActivityKind::IssueCreated => summary.issues_created += 1,
                    ActivityKind::IssueCompleted => summary.issues_completed += 1,
                }
            }
            Ok(summary)
        }
    }

    #[test]
    fn trait_object_isolation_works_without_sqlite() {
        let store: Box<dyn MetricsStore> = Box::new(InMemoryMetricsStore::default());
        let now = Utc::now();
        store
            .record_usage(UsageEvent {
                id: "u1".into(),
                timestamp: now,
                space_id: "default".into(),
                session_id: "s1".into(),
                is_bot: false,
                provider_id: "anthropic".into(),
                model_id: "claude-sonnet-4".into(),
                input_tokens: 1000,
                output_tokens: 500,
                cache_read_tokens: 400,
                cache_write_tokens: 0,
                estimated_cost_usd: Some(0.012),
            })
            .unwrap();
        store
            .record_activity(ActivityEvent {
                id: "a1".into(),
                timestamp: now,
                space_id: "default".into(),
                kind: ActivityKind::IssueCompleted,
                entity_id: Some("i1".into()),
                cycle_time_secs: Some(3600),
            })
            .unwrap();

        let summary = store
            .query_summary(&MetricsQuery {
                time_range: MetricsTimeRange::Last24h,
                space_id: Some("default".into()),
                now: Some(now),
            })
            .unwrap();

        assert_eq!(summary.total_turns, 1);
        assert_eq!(summary.total_tokens(), 1500);
        assert_eq!(summary.cache_hit_pct(), Some(40));
        assert_eq!(summary.issues_completed, 1);
        assert!(!summary.is_empty());
    }

    #[test]
    fn format_duration_handles_units() {
        assert_eq!(format_duration_secs(42.0), "42s");
        assert_eq!(format_duration_secs(150.0), "2.5m");
        assert_eq!(format_duration_secs(900.0), "15m");
        assert_eq!(format_duration_secs(5400.0), "1.5h");
        assert_eq!(format_duration_secs(43_200.0), "12h");
        assert_eq!(format_duration_secs(172_800.0), "2.0d");
    }
}
