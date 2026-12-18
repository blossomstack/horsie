use crate::error::{AgentError, Result};
use crate::event::AgentEvent;
use crate::types::{ApprovalDecision, ApprovalRequest, SessionId, ToolCall};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, oneshot};
use tokio_util::sync::CancellationToken;

/// Coordinates interactive tool-approval prompts between the agent loop and the UI,
/// and tracks per-session `AllowForSession` rules.
#[derive(Debug, Default)]
pub struct ApprovalBroker {
    pending: Mutex<HashMap<String, (SessionId, oneshot::Sender<ApprovalDecision>)>>,
    session_allowances: Mutex<HashMap<SessionId, HashSet<String>>>,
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
        } else {
            format!("tool:{}", call.name)
        }
    }

    pub fn is_allowed_for_session(&self, session_id: &str, call: &ToolCall) -> bool {
        let key = Self::allowance_key(call);
        let guard = self
            .session_allowances
            .lock()
            .expect("approval broker allowances mutex poisoned");
        guard
            .get(session_id)
            .map(|set| set.contains(&key))
            .unwrap_or(false)
    }

    pub fn record_session_allowance(&self, session_id: &str, call: &ToolCall) {
        let key = Self::allowance_key(call);
        let mut guard = self
            .session_allowances
            .lock()
            .expect("approval broker allowances mutex poisoned");
        guard
            .entry(session_id.to_string())
            .or_default()
            .insert(key);
    }

    pub fn clear_session_allowances(&self, session_id: &str) {
        let mut guard = self
            .session_allowances
            .lock()
            .expect("approval broker allowances mutex poisoned");
        guard.remove(session_id);
    }

    pub async fn request(
        &self,
        request: ApprovalRequest,
        events: &broadcast::Sender<AgentEvent>,
        cancel: CancellationToken,
    ) -> Result<ApprovalDecision> {
        let approval_id = request.id.clone();
        let session_id = request.session_id.clone();
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self
                .pending
                .lock()
                .expect("approval broker pending mutex poisoned");
            guard.insert(approval_id.clone(), (session_id.clone(), tx));
        }

        let _ = events.send(AgentEvent::ApprovalRequested {
            request: request.clone(),
        });

        tokio::select! {
            _ = cancel.cancelled() => {
                self.remove(&approval_id);
                Err(AgentError::Interrupted)
            }
            res = rx => {
                match res {
                    Ok(decision) => {
                        let _ = events.send(AgentEvent::ApprovalResolved {
                            session_id,
                            approval_id,
                            decision: decision.clone(),
                        });
                        Ok(decision)
                    }
                    Err(_) => Err(AgentError::Interrupted),
                }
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

    pub fn cancel_session(&self, session_id: &str) {
        let mut guard = self
            .pending
            .lock()
            .expect("approval broker pending mutex poisoned");
        guard.retain(|_, (sid, _)| sid != session_id);
    }

    pub fn cancel_all(&self) {
        let mut guard = self
            .pending
            .lock()
            .expect("approval broker pending mutex poisoned");
        guard.clear();
    }

    fn remove(&self, approval_id: &str) {
        let mut guard = self
            .pending
            .lock()
            .expect("approval broker pending mutex poisoned");
        guard.remove(approval_id);
    }
}
