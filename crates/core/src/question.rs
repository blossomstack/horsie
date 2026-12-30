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
}

impl QuestionBroker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub async fn ask(
        &self,
        request: QuestionRequest,
        events: &broadcast::Sender<AgentEvent>,
        cancel: CancellationToken,
    ) -> Result<QuestionAnswer> {
        let question_id = request.id.clone();
        let session_id = request.session_id.clone();
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().expect("question broker mutex poisoned");
            guard.insert(question_id.clone(), (request.clone(), tx));
        }

        let _ = events.send(AgentEvent::QuestionAsked {
            request: request.clone(),
        });

        let result = tokio::select! {
            _ = cancel.cancelled() => {
                self.remove(&question_id);
                Err(AgentError::Interrupted)
            }
            res = rx => {
                match res {
                    Ok(answer) => {
                        let _ = events.send(AgentEvent::QuestionAnswered {
                            session_id,
                            answer: answer.clone(),
                        });
                        Ok(answer)
                    }
                    Err(_) => Err(AgentError::Interrupted),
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

    pub fn pending_for_session(&self, session_id: &str) -> Option<QuestionRequest> {
        let guard = self.pending.lock().expect("question broker mutex poisoned");
        guard
            .values()
            .find(|(req, _)| req.session_id == session_id)
            .map(|(req, _)| req.clone())
    }

    pub fn cancel_session(&self, session_id: &str) {
        let mut guard = self.pending.lock().expect("question broker mutex poisoned");
        guard.retain(|_, (req, _)| req.session_id != session_id);
    }

    pub fn cancel_all(&self) {
        let mut guard = self.pending.lock().expect("question broker mutex poisoned");
        guard.clear();
    }

    fn remove(&self, question_id: &str) {
        let mut guard = self.pending.lock().expect("question broker mutex poisoned");
        guard.remove(question_id);
    }
}
