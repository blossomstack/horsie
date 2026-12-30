use crate::error::{AgentError, Result};
use crate::event::AgentEvent;
use crate::types::{QuestionAnswer, QuestionRequest};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, oneshot};
use tokio_util::sync::CancellationToken;

/// Coordinates interactive questions between tools (e.g. `ask_user`) and the UI.
#[derive(Debug, Default)]
pub struct QuestionBroker {
    pending: Mutex<HashMap<String, (QuestionRequest, oneshot::Sender<QuestionAnswer>)>>,
    /// Per-session interactive question lock so concurrent `ask_user` calls on the same session
    /// queue cleanly one at a time for the single-slot UI without blocking cancellation.
    session_gates: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// Ensures a pending question entry is always removed if the awaiting future is cancelled or
/// dropped before an answer is submitted.
struct PendingQuestionGuard<'a> {
    broker: &'a QuestionBroker,
    question_id: String,
    armed: bool,
}

impl<'a> PendingQuestionGuard<'a> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingQuestionGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.broker.remove(&self.question_id);
        }
    }
}

impl QuestionBroker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn session_gate(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = self
            .session_gates
            .lock()
            .expect("question broker session gates mutex poisoned");
        gates.retain(|id, gate| id == session_id || Arc::strong_count(gate) > 1);
        gates
            .entry(session_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub async fn ask(
        &self,
        request: QuestionRequest,
        events: &broadcast::Sender<AgentEvent>,
        cancel: CancellationToken,
    ) -> Result<QuestionAnswer> {
        if cancel.is_cancelled() {
            return Err(AgentError::Interrupted);
        }

        let question_id = request.id.clone();
        let session_id = request.session_id.clone();
        let gate = self.session_gate(&session_id);
        let _gate_guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AgentError::Interrupted),
            guard = gate.lock_owned() => guard,
        };

        if cancel.is_cancelled() {
            return Err(AgentError::Interrupted);
        }

        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().expect("question broker mutex poisoned");
            guard.insert(question_id.clone(), (request.clone(), tx));
        }

        let mut cleanup = PendingQuestionGuard {
            broker: self,
            question_id: question_id.clone(),
            armed: true,
        };

        let _ = events.send(AgentEvent::QuestionAsked {
            request: request.clone(),
        });

        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(AgentError::Interrupted),
            res = rx => {
                match res {
                    Ok(answer) => {
                        cleanup.disarm();
                        let _ = events.send(AgentEvent::QuestionAnswered {
                            session_id,
                            answer: answer.clone(),
                        });
                        Ok(answer)
                    }
                    Err(_) => {
                        cleanup.disarm();
                        Err(AgentError::Interrupted)
                    }
                }
            }
        };

        result
    }

    pub fn submit_answer(&self, answer: QuestionAnswer) -> bool {
        let tx = {
            let mut guard = self.pending.lock().expect("question broker mutex poisoned");
            guard.remove(&answer.question_id).map(|(_, tx)| tx)
        };
        if let Some(tx) = tx {
            tx.send(answer).is_ok()
        } else {
            false
        }
    }

    pub fn get_pending(&self, question_id: &str) -> Option<QuestionRequest> {
        let guard = self.pending.lock().expect("question broker mutex poisoned");
        guard.get(question_id).map(|(req, _)| req.clone())
    }

    pub fn get_pending_by_id(&self, question_id: &str) -> Option<QuestionRequest> {
        self.get_pending(question_id)
    }

    pub fn pending_for_session(&self, session_id: &str) -> Option<QuestionRequest> {
        let guard = self.pending.lock().expect("question broker mutex poisoned");
        guard
            .values()
            .find(|(req, _)| req.session_id == session_id)
            .map(|(req, _)| req.clone())
    }

    pub fn cancel_by_id(&self, question_id: &str) -> bool {
        let removed = {
            let mut guard = self.pending.lock().expect("question broker mutex poisoned");
            guard.remove(question_id).is_some()
        };
        if removed {
            let mut gates = self
                .session_gates
                .lock()
                .expect("question broker session gates mutex poisoned");
            gates.retain(|_, gate| Arc::strong_count(gate) > 1);
        }
        removed
    }

    pub fn cancel_session(&self, session_id: &str) {
        let mut guard = self.pending.lock().expect("question broker mutex poisoned");
        guard.retain(|_, (req, _)| req.session_id != session_id);
        let mut gates = self
            .session_gates
            .lock()
            .expect("question broker session gates mutex poisoned");
        gates.retain(|_, gate| Arc::strong_count(gate) > 1);
    }

    pub fn cancel_all(&self) {
        let mut guard = self.pending.lock().expect("question broker mutex poisoned");
        guard.clear();
        let mut gates = self
            .session_gates
            .lock()
            .expect("question broker session gates mutex poisoned");
        gates.retain(|_, gate| Arc::strong_count(gate) > 1);
    }

    fn remove(&self, question_id: &str) {
        let mut guard = self.pending.lock().expect("question broker mutex poisoned");
        guard.remove(question_id);
    }
}
