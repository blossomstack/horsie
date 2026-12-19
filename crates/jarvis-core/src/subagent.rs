use crate::error::Result;
use crate::types::{ContentBlock, Message, SessionId, StopReason};
use async_trait::async_trait;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const SUBAGENT_TOOL_NAME: &str = "subagent";
pub const DEFAULT_MAX_SUBAGENTS_PER_SESSION: usize = 4;
pub const DEFAULT_SUBAGENT_MAX_STEPS: usize = 30;
pub const SUBAGENT_LIMIT_ERROR_PREFIX: &str = "Subagent limit reached";

pub const DEFAULT_SUBAGENT_SYSTEM_PROMPT: &str = "\
You are a focused Jarvis subagent. \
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
    async fn run_subagent(&self, tool_call_id: &str, req: SubagentRequest) -> Result<SubagentOutcome>;
    fn session_usage(&self) -> (usize, usize);
}

/// Tracks the number of subagents spawned per session to enforce the session-level cap.
#[derive(Default)]
pub struct SubagentTracker {
    counts: Mutex<HashMap<SessionId, usize>>,
}

impl SubagentTracker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Synchronizes the in-memory counter with previously executed `subagent` tool calls
    /// stored in the session's message history (ignoring calls rejected by the limit itself).
    pub fn sync_from_history(&self, session_id: &str, history: &[Message]) {
        let historical_count = count_subagents_in_history(history);
        let mut guard = self.counts.lock().expect("subagent tracker lock poisoned");
        let entry = guard.entry(session_id.to_string()).or_insert(0);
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
        let mut guard = self.counts.lock().expect("subagent tracker lock poisoned");
        let entry = guard.entry(session_id.to_string()).or_insert(0);
        if *entry >= max_subagents {
            return Err((*entry, max_subagents));
        }
        *entry += 1;
        Ok(*entry)
    }

    pub fn count(&self, session_id: &str) -> usize {
        let guard = self.counts.lock().expect("subagent tracker lock poisoned");
        guard.get(session_id).copied().unwrap_or(0)
    }

    pub fn reset_session(&self, session_id: &str) {
        let mut guard = self.counts.lock().expect("subagent tracker lock poisoned");
        guard.remove(session_id);
    }
}

fn count_subagents_in_history(history: &[Message]) -> usize {
    let mut count = 0usize;
    for msg in history {
        for block in &msg.content {
            if let ContentBlock::ToolResult(result) = block {
                if result.tool_name == SUBAGENT_TOOL_NAME {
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
    use crate::types::ToolResult;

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
    fn sync_from_history_counts_executed_subagents_and_skips_limit_errors() {
        let tracker = SubagentTracker::new();
        let history = vec![
            Message::tool_result(ToolResult::text("c1", SUBAGENT_TOOL_NAME, "ok 1")),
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
}
