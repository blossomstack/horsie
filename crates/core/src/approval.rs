use crate::error::{AgentError, Result};
use crate::event::AgentEvent;
use crate::types::{ApprovalDecision, ApprovalRequest, SessionId, ToolCall};
use std::collections::{HashMap, HashSet};
use crate::prompt::{PendingPrompts, PromptLease, PromptOutcome, await_answer};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Coordinates interactive tool-approval prompts between the agent loop and the UI,
/// and tracks per-session `AllowForSession` rules.
#[derive(Debug, Default)]
pub struct ApprovalBroker {
    pending: PendingPrompts<ApprovalRequest, ApprovalDecision>,
    session_allowances: Mutex<HashMap<SessionId, HashSet<String>>>,
    /// Per-session interactive prompt lock so concurrent confirmation-gated calls on the same
    /// session queue cleanly one at a time for the single-slot UI without blocking read-only
    /// calls or other sessions, and without blocking cancellation while queued.
    session_gates: Mutex<HashMap<SessionId, Arc<tokio::sync::Mutex<()>>>>,
}

impl ApprovalBroker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Computes a deterministic allowance key for a tool call so "Allow for Session"
    /// scopes cleanly (exact command for `bash`, tool name for file tools).
    pub fn allowance_key(call: &ToolCall) -> String {
        if call.name == "bash" {
            let cmd = call
                .arguments
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            format!("bash:{cmd}")
        } else if call.name.starts_with("horsie_") || call.name.starts_with("ti_") {
            // Server-wide Horsie tools are approved per action, so allowing `horsie_spaces`
            // `list` for the session never covers a later `delete`.
            let action = call
                .arguments
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            format!("tool:{}:{action}", call.name)
        } else {
            format!("tool:{}", call.name)
        }
    }

    /// Allowance key for a request an external runtime makes for its own tools (Claude Code's
    /// `Bash`/`Write`, its `PreToolUse` gate, Pi's `confirm`): the exact tool **and** input, so
    /// "Allow for this session" re-allows that same request only, never the whole tool.
    pub fn exact_allowance_key(tool_name: &str, input: &serde_json::Value) -> String {
        format!("exact:{tool_name}:{}", serde_json::to_string(input).unwrap_or_default())
    }

    pub fn is_allowed_for_session(&self, session_id: &str, call: &ToolCall) -> bool {
        self.has_allowance(session_id, &Self::allowance_key(call))
    }

    pub fn record_session_allowance(&self, session_id: &str, call: &ToolCall) {
        self.insert_allowance(session_id, Self::allowance_key(call));
    }

    /// True when the user already chose "Allow for this session" for this exact request.
    pub fn is_exactly_allowed_for_session(
        &self,
        session_id: &str,
        tool_name: &str,
        input: &serde_json::Value,
    ) -> bool {
        self.has_allowance(session_id, &Self::exact_allowance_key(tool_name, input))
    }

    /// Remembers "Allow for this session" for this exact request (see
    /// [`Self::exact_allowance_key`]).
    pub fn record_exact_session_allowance(
        &self,
        session_id: &str,
        tool_name: &str,
        input: &serde_json::Value,
    ) {
        self.insert_allowance(session_id, Self::exact_allowance_key(tool_name, input));
    }

    fn has_allowance(&self, session_id: &str, key: &str) -> bool {
        let guard = self
            .session_allowances
            .lock()
            .expect("approval broker allowances mutex poisoned");
        guard.get(session_id).is_some_and(|set| set.contains(key))
    }

    fn insert_allowance(&self, session_id: &str, key: String) {
        let mut guard = self
            .session_allowances
            .lock()
            .expect("approval broker allowances mutex poisoned");
        guard.entry(session_id.to_string()).or_default().insert(key);
    }

    /// Number of sessions holding "Allow for this session" rules (tests/diagnostics).
    pub fn sessions_with_allowances(&self) -> usize {
        self.session_allowances
            .lock()
            .expect("approval broker allowances mutex poisoned")
            .len()
    }

    fn session_gate(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = self
            .session_gates
            .lock()
            .expect("approval broker session gates mutex poisoned");
        gates.retain(|id, gate| id == session_id || Arc::strong_count(gate) > 1);
        gates
            .entry(session_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn clear_session_allowances(&self, session_id: &str) {
        let mut guard = self
            .session_allowances
            .lock()
            .expect("approval broker allowances mutex poisoned");
        guard.remove(session_id);
        let mut gates = self
            .session_gates
            .lock()
            .expect("approval broker session gates mutex poisoned");
        gates.retain(|_, gate| Arc::strong_count(gate) > 1);
    }

    pub async fn request(
        &self,
        request: ApprovalRequest,
        events: &broadcast::Sender<AgentEvent>,
        cancel: CancellationToken,
    ) -> Result<ApprovalDecision> {
        self.request_inner(request, events, cancel, None)
            .await
            .expect("unbounded approval request cannot time out")
    }

    /// Like [`Self::request`], but enforces `timeout` and emits `ApprovalResolved` with
    /// `ApprovalDecision::Deny("Timed out")` when the deadline elapses before a decision arrives.
    /// Returns `None` on timeout.
    pub async fn request_with_timeout(
        &self,
        request: ApprovalRequest,
        events: &broadcast::Sender<AgentEvent>,
        cancel: CancellationToken,
        timeout: std::time::Duration,
    ) -> Option<Result<ApprovalDecision>> {
        let deadline = tokio::time::Instant::now() + timeout;
        self.request_inner(request, events, cancel, Some(deadline))
            .await
    }

    async fn request_inner(
        &self,
        request: ApprovalRequest,
        events: &broadcast::Sender<AgentEvent>,
        cancel: CancellationToken,
        deadline: Option<tokio::time::Instant>,
    ) -> Option<Result<ApprovalDecision>> {
        if cancel.is_cancelled() {
            return Some(Err(AgentError::Interrupted));
        }

        let approval_id = request.id.clone();
        let session_id = request.session_id.clone();
        let gate = self.session_gate(&session_id);
        let _gate_guard = match deadline {
            Some(dl) => tokio::select! {
                biased;
                _ = cancel.cancelled() => return Some(Err(AgentError::Interrupted)),
                _ = tokio::time::sleep_until(dl) => return None,
                guard = gate.lock_owned() => guard,
            },
            None => tokio::select! {
                biased;
                _ = cancel.cancelled() => return Some(Err(AgentError::Interrupted)),
                guard = gate.lock_owned() => guard,
            },
        };

        if cancel.is_cancelled() {
            return Some(Err(AgentError::Interrupted));
        }

        let (lease, rx) = PromptLease::open(
            &self.pending,
            events,
            approval_id.clone(),
            request.clone(),
            AgentEvent::ApprovalResolved {
                session_id: session_id.clone(),
                approval_id: approval_id.clone(),
                decision: ApprovalDecision::Deny("Cancelled".to_string()),
            },
        );

        let _ = events.send(AgentEvent::ApprovalRequested { request });

        match await_answer(rx, &cancel, deadline).await {
            PromptOutcome::Answered(decision) => {
                lease.settle(Some(AgentEvent::ApprovalResolved {
                    session_id,
                    approval_id,
                    decision: decision.clone(),
                }));
                Some(Ok(decision))
            }
            PromptOutcome::TimedOut => {
                lease.settle(Some(AgentEvent::ApprovalResolved {
                    session_id,
                    approval_id,
                    decision: ApprovalDecision::Deny("Timed out".to_string()),
                }));
                None
            }
            // Dropping the lease emits `ApprovalResolved(Deny("Cancelled"))`.
            PromptOutcome::Withdrawn | PromptOutcome::Cancelled => {
                Some(Err(AgentError::Interrupted))
            }
        }
    }

    pub fn submit(&self, approval_id: &str, decision: ApprovalDecision) -> bool {
        let tx = {
            let mut guard = self
                .pending
                .lock()
                .expect("approval broker pending mutex poisoned");
            guard.remove(approval_id).map(|(_, tx)| tx)
        };
        if let Some(tx) = tx {
            tx.send(decision).is_ok()
        } else {
            false
        }
    }

    pub fn get_pending_by_id(&self, approval_id: &str) -> Option<ApprovalRequest> {
        let guard = self
            .pending
            .lock()
            .expect("approval broker pending mutex poisoned");
        guard.get(approval_id).map(|(req, _)| req.clone())
    }

    pub fn pending_for_session(&self, session_id: &str) -> Option<ApprovalRequest> {
        let guard = self
            .pending
            .lock()
            .expect("approval broker pending mutex poisoned");
        guard
            .values()
            .find(|(req, _)| req.session_id == session_id)
            .map(|(req, _)| req.clone())
    }

    pub fn cancel_by_id(&self, approval_id: &str) -> bool {
        let removed = {
            let mut guard = self
                .pending
                .lock()
                .expect("approval broker pending mutex poisoned");
            guard.remove(approval_id).is_some()
        };
        if removed {
            let mut gates = self
                .session_gates
                .lock()
                .expect("approval broker session gates mutex poisoned");
            gates.retain(|_, gate| Arc::strong_count(gate) > 1);
        }
        removed
    }

    pub fn cancel_session(&self, session_id: &str) {
        let mut guard = self
            .pending
            .lock()
            .expect("approval broker pending mutex poisoned");
        guard.retain(|_, (req, _)| req.session_id != session_id);
        let mut gates = self
            .session_gates
            .lock()
            .expect("approval broker session gates mutex poisoned");
        gates.retain(|_, gate| Arc::strong_count(gate) > 1);
    }

    pub fn cancel_all(&self) {
        let mut guard = self
            .pending
            .lock()
            .expect("approval broker pending mutex poisoned");
        guard.clear();
        let mut gates = self
            .session_gates
            .lock()
            .expect("approval broker session gates mutex poisoned");
        gates.retain(|_, gate| Arc::strong_count(gate) > 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PolicyDecisionSource;

    #[tokio::test]
    async fn cancel_session_only_cancels_matching_session() {
        let broker = ApprovalBroker::new();
        let (events, _rx) = broadcast::channel(16);

        let req_a = ApprovalRequest {
            id: "appr-a".into(),
            session_id: "sess-a".into(),
            tool_call_id: "call-a".into(),
            tool_name: "bash".into(),
            arguments: serde_json::json!({"command": "echo a"}),
            reason: "needs approval".into(),
            source: PolicyDecisionSource::Rule,
        };
        let req_b = ApprovalRequest {
            id: "appr-b".into(),
            session_id: "sess-b".into(),
            tool_call_id: "call-b".into(),
            tool_name: "bash".into(),
            arguments: serde_json::json!({"command": "echo b"}),
            reason: "needs approval".into(),
            source: PolicyDecisionSource::Rule,
        };

        let broker_a = broker.clone();
        let events_a = events.clone();
        let task_a = tokio::spawn(async move {
            broker_a
                .request(req_a, &events_a, CancellationToken::new())
                .await
        });

        let broker_b = broker.clone();
        let events_b = events.clone();
        let task_b = tokio::spawn(async move {
            broker_b
                .request(req_b, &events_b, CancellationToken::new())
                .await
        });

        // Give both tasks a moment to register their pending approvals.
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        broker.cancel_session("sess-a");

        let res_a = task_a.await.unwrap();
        assert!(matches!(res_a, Err(AgentError::Interrupted)));

        assert!(broker.submit("appr-b", ApprovalDecision::AllowOnce));
        let res_b = task_b.await.unwrap();
        assert!(matches!(res_b, Ok(ApprovalDecision::AllowOnce)));
    }

    #[tokio::test]
    async fn concurrent_same_session_approvals_queue_and_clean_up_on_cancel_or_drop() {
        let broker = ApprovalBroker::new();
        let (events, mut rx) = broadcast::channel(32);

        let make_req = |id: &str| ApprovalRequest {
            id: id.into(),
            session_id: "sess-q".into(),
            tool_call_id: format!("call-{id}"),
            tool_name: "horsie_secrets".into(),
            arguments: serde_json::json!({"action": "upsert_policy", "alias": id}),
            reason: "needs confirmation".into(),
            source: PolicyDecisionSource::Rule,
        };

        // Start #1 and wait for it to become active.
        let b1 = broker.clone();
        let e1 = events.clone();
        let task_1 = tokio::spawn(async move {
            b1.request(make_req("appr-1"), &e1, CancellationToken::new())
                .await
        });
        let ev1 = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        match ev1 {
            AgentEvent::ApprovalRequested { request } => assert_eq!(request.id, "appr-1"),
            other => panic!("expected ApprovalRequested for appr-1, got {other:?}"),
        }

        // Queue #2 (with its own cancel token) and #3 behind #1.
        let cancel_2 = CancellationToken::new();
        let b2 = broker.clone();
        let e2 = events.clone();
        let c2 = cancel_2.clone();
        let task_2 = tokio::spawn(async move { b2.request(make_req("appr-2"), &e2, c2).await });

        let b3 = broker.clone();
        let e3 = events.clone();
        let task_3 = tokio::spawn(async move {
            b3.request(make_req("appr-3"), &e3, CancellationToken::new())
                .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert_eq!(
            broker.pending_for_session("sess-q").map(|r| r.id),
            Some("appr-1".to_string())
        );

        // Cancel #2 while it is queued: it must exit immediately without ever prompting.
        cancel_2.cancel();
        let res_2 = tokio::time::timeout(std::time::Duration::from_secs(2), task_2)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(res_2, Err(AgentError::Interrupted)));

        // Abort (drop) #1 directly without signalling its cancel token:
        // its drop guard must clean up pending state, emit ApprovalResolved, and unblock #3.
        task_1.abort();
        let _ = task_1.await;

        let mut saw_resolved_1 = false;
        let mut saw_requested_3 = false;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !(saw_resolved_1 && saw_requested_3) {
                match rx.recv().await.unwrap() {
                    AgentEvent::ApprovalResolved { approval_id, .. } if approval_id == "appr-1" => {
                        saw_resolved_1 = true;
                    }
                    AgentEvent::ApprovalRequested { request } if request.id == "appr-3" => {
                        saw_requested_3 = true;
                    }
                    AgentEvent::ApprovalRequested { request } if request.id == "appr-2" => {
                        panic!("cancelled queued request appr-2 must never be prompted");
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("timed out waiting for appr-1 cleanup and appr-3 promotion");

        assert!(broker.submit("appr-3", ApprovalDecision::AllowOnce));
        let res_3 = task_3.await.unwrap();
        assert!(matches!(res_3, Ok(ApprovalDecision::AllowOnce)));
        assert!(broker.pending_for_session("sess-q").is_none());
    }

    #[tokio::test]
    async fn request_with_timeout_emits_timed_out_and_get_pending_by_id_works() {
        let broker = ApprovalBroker::new();
        let (events, mut rx) = broadcast::channel(16);

        let req = ApprovalRequest {
            id: "appr-timeout-1".into(),
            session_id: "sess-t".into(),
            tool_call_id: "call-t".into(),
            tool_name: "bash".into(),
            arguments: serde_json::json!({"command": "echo hi"}),
            reason: "needs approval".into(),
            source: PolicyDecisionSource::Rule,
        };

        let broker_task = broker.clone();
        let events_task = events.clone();
        let handle = tokio::spawn(async move {
            broker_task
                .request_with_timeout(
                    req,
                    &events_task,
                    CancellationToken::new(),
                    std::time::Duration::from_millis(80),
                )
                .await
        });

        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            ev,
            AgentEvent::ApprovalRequested { ref request } if request.id == "appr-timeout-1"
        ));
        assert_eq!(
            broker.get_pending_by_id("appr-timeout-1").map(|r| r.tool_name),
            Some("bash".to_string())
        );

        let res = handle.await.unwrap();
        assert!(res.is_none(), "expected None on timeout");
        assert!(broker.get_pending_by_id("appr-timeout-1").is_none());

        let resolved = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            resolved,
            AgentEvent::ApprovalResolved {
                ref approval_id,
                decision: ApprovalDecision::Deny(ref reason),
                ..
            } if approval_id == "appr-timeout-1" && reason == "Timed out"
        ));
    }

    fn simple_req(id: &str, session: &str) -> ApprovalRequest {
        ApprovalRequest {
            id: id.into(),
            session_id: session.into(),
            tool_call_id: format!("call-{id}"),
            tool_name: "bash".into(),
            arguments: serde_json::json!({"command": "ls"}),
            reason: "needs approval".into(),
            source: PolicyDecisionSource::Rule,
        }
    }

    /// P-2: a decision delivered at the same time as a cancel is honoured, never discarded.
    #[tokio::test]
    async fn delivered_decision_wins_over_a_racing_cancel() {
        for _ in 0..50 {
            let broker = ApprovalBroker::new();
            let (events, _rx) = broadcast::channel(16);
            let cancel = CancellationToken::new();
            let b = broker.clone();
            let c = cancel.clone();
            let task =
                tokio::spawn(async move { b.request(simple_req("a-1", "s"), &events, c).await });
            while broker.get_pending_by_id("a-1").is_none() {
                tokio::task::yield_now().await;
            }
            let delivered = broker.submit("a-1", ApprovalDecision::AllowOnce);
            cancel.cancel();
            assert!(delivered);
            assert!(matches!(task.await.unwrap(), Ok(ApprovalDecision::AllowOnce)));
        }
    }

    /// P-1: `cancel_session` emits `ApprovalResolved(Deny("Cancelled"))` for the withdrawn
    /// prompt, so its inbox item and the UI clear instead of waiting forever.
    #[tokio::test]
    async fn cancel_session_emits_cancelled_resolution() {
        let broker = ApprovalBroker::new();
        let (events, mut rx) = broadcast::channel(16);
        let b = broker.clone();
        let e = events.clone();
        let task = tokio::spawn(async move {
            b.request(simple_req("a-2", "s"), &e, CancellationToken::new())
                .await
        });
        let _ = rx.recv().await.unwrap();
        broker.cancel_session("s");
        assert!(matches!(task.await.unwrap(), Err(AgentError::Interrupted)));
        assert!(matches!(
            rx.recv().await.unwrap(),
            AgentEvent::ApprovalResolved { ref approval_id, decision: ApprovalDecision::Deny(ref r), .. }
                if approval_id == "a-2" && r == "Cancelled"
        ));
    }

    /// P-4: exact allowances cover only the identical request and are per session.
    #[test]
    fn exact_session_allowance_is_scoped_to_identical_input_and_clearable() {
        let broker = ApprovalBroker::new();
        let input = serde_json::json!({"command": "rm -rf build"});
        assert!(!broker.is_exactly_allowed_for_session("s", "Bash", &input));
        broker.record_exact_session_allowance("s", "Bash", &input);
        assert!(broker.is_exactly_allowed_for_session("s", "Bash", &input));
        assert!(!broker.is_exactly_allowed_for_session(
            "s",
            "Bash",
            &serde_json::json!({"command": "rm -rf /"})
        ));
        assert!(!broker.is_exactly_allowed_for_session("other", "Bash", &input));
        assert!(!broker.is_exactly_allowed_for_session("s", "Write", &input));
        assert_eq!(broker.sessions_with_allowances(), 1);
        broker.clear_session_allowances("s");
        assert!(!broker.is_exactly_allowed_for_session("s", "Bash", &input));
        assert_eq!(broker.sessions_with_allowances(), 0);
    }
}
