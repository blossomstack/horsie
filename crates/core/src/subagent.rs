use crate::error::Result;
use crate::types::{ContentBlock, Message, SessionId, StopReason};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

pub const SUBAGENT_TOOL_NAME: &str = "subagent";
pub const DEFAULT_MAX_SUBAGENTS_PER_SESSION: usize = 4;
pub const DEFAULT_SUBAGENT_MAX_STEPS: usize = 30;
pub const SUBAGENT_LIMIT_ERROR_PREFIX: &str = "Subagent limit reached";

pub const DEFAULT_SUBAGENT_SYSTEM_PROMPT: &str = "\
You are a focused Ti Agent subagent. \
Complete the delegated task accurately using the available tools, \
and return a concise, actionable summary of your findings or changes for the parent agent.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentProfile {
    pub name: String,
    pub description: String,
    pub system_prompt: String,
    pub allowed_tools: Option<Vec<String>>,
    pub model_id: Option<String>,
}

/// Resolves a named custom subagent profile (`agent_name`) for a parent `session_id`.
pub type SubagentProfileResolver =
    Arc<dyn Fn(&str, &str) -> Option<SubagentProfile> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct SubagentRequest {
    pub task: String,
    pub agent: Option<String>,
    pub system_prompt: Option<String>,
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    pub working_dir: Option<PathBuf>,
    pub max_steps: Option<usize>,
    pub allowed_tools: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentSpawned {
    pub subagent_id: String,
    pub status: SubagentStatus,
    pub title: String,
    pub session_subagents_used: usize,
    pub session_subagents_limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentRecord {
    pub subagent_id: String,
    pub parent_session_id: SessionId,
    pub tool_call_id: String,
    pub title: String,
    pub status: SubagentStatus,
    pub is_async: bool,
    pub steps: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SubagentOutcome {
    pub subagent_id: String,
    pub summary: String,
    pub stop_reason: StopReason,
    pub steps: usize,
    pub session_subagents_used: usize,
    pub session_subagents_limit: usize,
}

#[async_trait]
pub trait SubagentExecutor: Send + Sync {
    async fn run_subagent(
        &self,
        tool_call_id: &str,
        req: SubagentRequest,
    ) -> Result<SubagentOutcome>;

    async fn spawn_subagent(
        &self,
        tool_call_id: &str,
        req: SubagentRequest,
    ) -> Result<SubagentSpawned>;

    fn subagent_status(&self, subagent_id: &str) -> Option<SubagentRecord>;

    fn list_subagents(&self) -> Vec<SubagentRecord>;

    /// Cancels a subagent belonging to the current parent session.
    /// Returns `Some((record, was_running))` if found, or `None` if not found / wrong parent.
    fn cancel_subagent(&self, subagent_id: &str) -> Option<(SubagentRecord, bool)>;

    fn session_usage(&self) -> (usize, usize);
}

struct TrackedSubagent {
    record: SubagentRecord,
    cancel: CancellationToken,
    explicitly_cancelled: bool,
}

#[derive(Default)]
struct TrackerState {
    counts: HashMap<SessionId, usize>,
    runs: HashMap<String, TrackedSubagent>,
    parent_order: HashMap<SessionId, Vec<String>>,
}

/// Tracks subagent budgets, live status, summaries, and cancellation tokens per parent session.
#[derive(Default)]
pub struct SubagentTracker {
    state: Mutex<TrackerState>,
}

impl SubagentTracker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Synchronizes the in-memory counter with previously executed `subagent` spawn tool calls
    /// stored in the session's message history (ignoring `status`/`cancel` calls and calls
    /// rejected by the limit itself).
    pub fn sync_from_history(&self, session_id: &str, history: &[Message]) {
        let historical_count = count_subagents_in_history(history);
        let mut guard = self.state.lock().expect("subagent tracker lock poisoned");
        let entry = guard.counts.entry(session_id.to_string()).or_insert(0);
        if historical_count > *entry {
            *entry = historical_count;
        }
    }

    /// Atomically checks whether another subagent can be spawned for `session_id` under
    /// `max_subagents`. On success, increments the counter and returns the new 1-based count.
    /// On failure, returns `Err((current_count, max_subagents))`.
    pub fn try_acquire(
        &self,
        session_id: &str,
        max_subagents: usize,
    ) -> std::result::Result<usize, (usize, usize)> {
        let mut guard = self.state.lock().expect("subagent tracker lock poisoned");
        let entry = guard.counts.entry(session_id.to_string()).or_insert(0);
        if *entry >= max_subagents {
            return Err((*entry, max_subagents));
        }
        *entry += 1;
        Ok(*entry)
    }

    pub fn count(&self, session_id: &str) -> usize {
        let guard = self.state.lock().expect("subagent tracker lock poisoned");
        guard.counts.get(session_id).copied().unwrap_or(0)
    }

    pub fn reset_session(&self, session_id: &str) {
        let tokens_to_cancel: Vec<CancellationToken> = {
            let mut guard = self.state.lock().expect("subagent tracker lock poisoned");
            guard.counts.remove(session_id);
            let ids = guard.parent_order.remove(session_id).unwrap_or_default();
            let mut tokens = Vec::new();
            for id in ids {
                if let Some(tracked) = guard.runs.remove(&id) {
                    if tracked.record.status == SubagentStatus::Running {
                        tokens.push(tracked.cancel);
                    }
                }
            }
            tokens
        };
        for token in tokens_to_cancel {
            token.cancel();
        }
    }

    /// Registers a newly started subagent run along with its `CancellationToken`.
    pub fn register_run(&self, record: SubagentRecord, cancel: CancellationToken) {
        let mut guard = self.state.lock().expect("subagent tracker lock poisoned");
        let subagent_id = record.subagent_id.clone();
        let parent_session_id = record.parent_session_id.clone();
        guard.runs.insert(
            subagent_id.clone(),
            TrackedSubagent {
                record,
                cancel,
                explicitly_cancelled: false,
            },
        );
        guard
            .parent_order
            .entry(parent_session_id)
            .or_default()
            .push(subagent_id);
    }

    /// Updates a tracked subagent's terminal status, step count, stop reason, and summary/error.
    pub fn mark_finished(
        &self,
        subagent_id: &str,
        status: SubagentStatus,
        steps: usize,
        stop_reason: StopReason,
        summary: Option<String>,
        error: Option<String>,
    ) {
        let mut guard = self.state.lock().expect("subagent tracker lock poisoned");
        if let Some(tracked) = guard.runs.get_mut(subagent_id) {
            tracked.record.status = if tracked.explicitly_cancelled {
                SubagentStatus::Cancelled
            } else {
                status
            };
            tracked.record.steps = steps;
            tracked.record.stop_reason = Some(stop_reason);
            tracked.record.summary = summary.filter(|s| !s.trim().is_empty());
            tracked.record.error = error.filter(|e| !e.trim().is_empty());
        }
    }

    /// Returns the status record for `subagent_id` if it belongs to `parent_session_id`.
    pub fn get_status(&self, parent_session_id: &str, subagent_id: &str) -> Option<SubagentRecord> {
        let guard = self.state.lock().expect("subagent tracker lock poisoned");
        guard
            .runs
            .get(subagent_id)
            .filter(|t| t.record.parent_session_id == parent_session_id)
            .map(|t| t.record.clone())
    }

    /// Lists all subagents spawned in `parent_session_id` in spawn order.
    pub fn list_for_parent(&self, parent_session_id: &str) -> Vec<SubagentRecord> {
        let guard = self.state.lock().expect("subagent tracker lock poisoned");
        let Some(ids) = guard.parent_order.get(parent_session_id) else {
            return Vec::new();
        };
        ids.iter()
            .filter_map(|id| guard.runs.get(id).map(|t| t.record.clone()))
            .collect()
    }

    /// Cancels a specific subagent belonging to `parent_session_id`.
    /// Returns `Some((record, was_running))` if found, or `None` if not found / wrong parent.
    pub fn cancel_subagent(
        &self,
        parent_session_id: &str,
        subagent_id: &str,
    ) -> Option<(SubagentRecord, bool)> {
        let (record, cancel_token, was_running) = {
            let mut guard = self.state.lock().expect("subagent tracker lock poisoned");
            let tracked = guard.runs.get_mut(subagent_id)?;
            if tracked.record.parent_session_id != parent_session_id {
                return None;
            }
            let was_running = tracked.record.status == SubagentStatus::Running;
            let token = if was_running {
                tracked.explicitly_cancelled = true;
                tracked.record.status = SubagentStatus::Cancelled;
                tracked.record.stop_reason = Some(StopReason::Interrupted);
                Some(tracked.cancel.clone())
            } else {
                None
            };
            (tracked.record.clone(), token, was_running)
        };
        if let Some(token) = cancel_token {
            token.cancel();
        }
        Some((record, was_running))
    }

    /// Cancels all running subagents belonging to `parent_session_id`.
    /// Returns the number of running subagents that were cancelled.
    pub fn cancel_parent_subagents(&self, parent_session_id: &str) -> usize {
        let tokens: Vec<CancellationToken> = {
            let mut guard = self.state.lock().expect("subagent tracker lock poisoned");
            let Some(ids) = guard.parent_order.get(parent_session_id).cloned() else {
                return 0;
            };
            let mut to_cancel = Vec::new();
            for id in ids {
                if let Some(tracked) = guard.runs.get_mut(&id) {
                    if tracked.record.status == SubagentStatus::Running {
                        tracked.explicitly_cancelled = true;
                        tracked.record.status = SubagentStatus::Cancelled;
                        tracked.record.stop_reason = Some(StopReason::Interrupted);
                        to_cancel.push(tracked.cancel.clone());
                    }
                }
            }
            to_cancel
        };
        let count = tokens.len();
        for token in tokens {
            token.cancel();
        }
        count
    }

    /// Returns `true` if `parent_session_id` currently has any running subagents.
    pub fn has_running_subagents(&self, parent_session_id: &str) -> bool {
        let guard = self.state.lock().expect("subagent tracker lock poisoned");
        let Some(ids) = guard.parent_order.get(parent_session_id) else {
            return false;
        };
        ids.iter().any(|id| {
            guard
                .runs
                .get(id)
                .map(|t| t.record.status == SubagentStatus::Running)
                .unwrap_or(false)
        })
    }
}

fn count_subagents_in_history(history: &[Message]) -> usize {
    let mut non_spawn_call_ids: HashSet<&str> = HashSet::new();
    for msg in history {
        for block in &msg.content {
            if let ContentBlock::ToolCall(tc) = block {
                if tc.name == SUBAGENT_TOOL_NAME {
                    let is_non_spawn = tc
                        .arguments
                        .get("action")
                        .and_then(|v| v.as_str())
                        .is_some_and(|a| !a.eq_ignore_ascii_case("spawn"));
                    if is_non_spawn {
                        non_spawn_call_ids.insert(tc.id.as_str());
                    }
                }
            }
        }
    }

    let mut count = 0usize;
    for msg in history {
        for block in &msg.content {
            if let ContentBlock::ToolResult(result) = block {
                if result.tool_name == SUBAGENT_TOOL_NAME {
                    if non_spawn_call_ids.contains(result.tool_call_id.as_str()) {
                        continue;
                    }
                    let was_limit_rejection = result.is_error
                        && result
                            .text_summary()
                            .trim_start()
                            .starts_with(SUBAGENT_LIMIT_ERROR_PREFIX);
                    if !was_limit_rejection {
                        count += 1;
                    }
                }
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Role, ToolCall, ToolResult};
    use serde_json::json;

    #[test]
    fn tracker_enforces_per_session_limit() {
        let tracker = SubagentTracker::new();

        assert_eq!(tracker.try_acquire("s1", 2), Ok(1));
        assert_eq!(tracker.try_acquire("s1", 2), Ok(2));
        assert_eq!(tracker.try_acquire("s1", 2), Err((2, 2)));
        assert_eq!(tracker.count("s1"), 2);

        // Independent session has its own budget
        assert_eq!(tracker.try_acquire("s2", 2), Ok(1));
        assert_eq!(tracker.count("s2"), 1);

        // Zero limit blocks immediately
        assert_eq!(tracker.try_acquire("s3", 0), Err((0, 0)));

        tracker.reset_session("s1");
        assert_eq!(tracker.count("s1"), 0);
        assert_eq!(tracker.try_acquire("s1", 2), Ok(1));
    }

    #[test]
    fn sync_from_history_counts_executed_subagents_and_skips_limit_errors_and_status_cancel() {
        let tracker = SubagentTracker::new();
        let history = vec![
            Message::new(
                Role::Assistant,
                vec![
                    ContentBlock::ToolCall(ToolCall {
                        id: "c1".into(),
                        name: SUBAGENT_TOOL_NAME.into(),
                        arguments: json!({"task": "task 1"}),
                        provider_meta: Default::default(),
                    }),
                    ContentBlock::ToolCall(ToolCall {
                        id: "c-status".into(),
                        name: SUBAGENT_TOOL_NAME.into(),
                        arguments: json!({"action": "status"}),
                        provider_meta: Default::default(),
                    }),
                    ContentBlock::ToolCall(ToolCall {
                        id: "c-cancel".into(),
                        name: SUBAGENT_TOOL_NAME.into(),
                        arguments: json!({"action": "cancel", "subagent_id": "sub-1"}),
                        provider_meta: Default::default(),
                    }),
                ],
            ),
            Message::tool_result(ToolResult::text("c1", SUBAGENT_TOOL_NAME, "ok 1")),
            Message::tool_result(ToolResult::text("c-status", SUBAGENT_TOOL_NAME, "{}")),
            Message::tool_result(ToolResult::text("c-cancel", SUBAGENT_TOOL_NAME, "{}")),
            Message::tool_result(ToolResult::error(
                "c2",
                SUBAGENT_TOOL_NAME,
                "provider timeout",
            )),
            Message::tool_result(ToolResult::error(
                "c3",
                SUBAGENT_TOOL_NAME,
                "Subagent limit reached: this session has already used 2 of 2 allowed subagents.",
            )),
            Message::tool_result(ToolResult::text("c4", "read", "file contents")),
        ];

        tracker.sync_from_history("s1", &history);
        assert_eq!(tracker.count("s1"), 2);
        assert_eq!(tracker.try_acquire("s1", 2), Err((2, 2)));
    }

    #[test]
    fn tracker_manages_async_runs_status_and_cancellation() {
        let tracker = SubagentTracker::new();
        let tok1 = CancellationToken::new();
        let tok2 = CancellationToken::new();
        let tok_other = CancellationToken::new();

        tracker.register_run(
            SubagentRecord {
                subagent_id: "sub-1".into(),
                parent_session_id: "p1".into(),
                tool_call_id: "tc-1".into(),
                title: "Task 1".into(),
                status: SubagentStatus::Running,
                is_async: true,
                steps: 0,
                stop_reason: None,
                summary: None,
                error: None,
            },
            tok1.clone(),
        );
        tracker.register_run(
            SubagentRecord {
                subagent_id: "sub-2".into(),
                parent_session_id: "p1".into(),
                tool_call_id: "tc-2".into(),
                title: "Task 2".into(),
                status: SubagentStatus::Running,
                is_async: true,
                steps: 0,
                stop_reason: None,
                summary: None,
                error: None,
            },
            tok2.clone(),
        );
        tracker.register_run(
            SubagentRecord {
                subagent_id: "sub-other".into(),
                parent_session_id: "p2".into(),
                tool_call_id: "tc-3".into(),
                title: "Other Task".into(),
                status: SubagentStatus::Running,
                is_async: true,
                steps: 0,
                stop_reason: None,
                summary: None,
                error: None,
            },
            tok_other.clone(),
        );

        assert!(tracker.has_running_subagents("p1"));
        assert_eq!(tracker.list_for_parent("p1").len(), 2);
        // Cross-parent isolation
        assert!(tracker.get_status("p1", "sub-other").is_none());
        assert!(tracker.cancel_subagent("p1", "sub-other").is_none());
        assert!(!tok_other.is_cancelled());

        // Cancel single subagent
        let (rec, was_running) = tracker.cancel_subagent("p1", "sub-1").unwrap();
        assert!(was_running);
        assert_eq!(rec.status, SubagentStatus::Cancelled);
        assert!(tok1.is_cancelled());
        assert!(!tok2.is_cancelled());

        // Cancelling already-cancelled subagent reports was_running = false
        let (rec_again, was_running_again) = tracker.cancel_subagent("p1", "sub-1").unwrap();
        assert!(!was_running_again);
        assert_eq!(rec_again.status, SubagentStatus::Cancelled);

        // Cancel all remaining subagents for parent p1
        let cancelled = tracker.cancel_parent_subagents("p1");
        assert_eq!(cancelled, 1);
        assert!(tok2.is_cancelled());
        assert!(!tracker.has_running_subagents("p1"));
        assert!(!tok_other.is_cancelled());
    }
}
