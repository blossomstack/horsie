use crate::error::{AgentError, Result};
use crate::event::AgentEvent;
use crate::types::{QuestionAnswer, QuestionRequest};
use crate::prompt::{PendingPrompts, PromptLease, PromptOutcome, await_answer};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Coordinates interactive questions between tools (e.g. `ask_user`) and the UI.
#[derive(Debug, Default)]
pub struct QuestionBroker {
    pending: PendingPrompts<QuestionRequest, QuestionAnswer>,
    /// Per-session interactive question lock so concurrent `ask_user` calls on the same session
    /// queue cleanly one at a time for the single-slot UI without blocking cancellation.
    session_gates: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// Tool result / CLI reply for a question asked in a run nobody attends (scheduled, bot
/// wake-up, parked CLI): no user can answer, so asking would hang the run forever.
pub const UNATTENDED_QUESTION_REFUSAL: &str = "No user is attending this run (unattended), so \
the question cannot be asked and would never be answered. Continue with your best judgment, \
or leave the question for the user (e.g. in your report or the user inbox) instead.";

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

        let (lease, rx) = PromptLease::open(
            &self.pending,
            events,
            question_id.clone(),
            request.clone(),
            AgentEvent::QuestionAnswered {
                session_id: session_id.clone(),
                answer: QuestionAnswer::declined(question_id.clone()),
            },
        );

        let _ = events.send(AgentEvent::QuestionAsked { request });

        match await_answer(rx, &cancel, None).await {
            PromptOutcome::Answered(answer) => {
                lease.settle(Some(AgentEvent::QuestionAnswered {
                    session_id,
                    answer: answer.clone(),
                }));
                Ok(answer)
            }
            // Dropping the lease emits the abandonment event (a declined answer).
            PromptOutcome::Withdrawn | PromptOutcome::Cancelled | PromptOutcome::TimedOut => {
                Err(AgentError::Interrupted)
            }
        }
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn req(id: &str, session: &str) -> QuestionRequest {
        QuestionRequest {
            id: id.into(),
            session_id: session.into(),
            tool_call_id: format!("call-{id}"),
            prompt: "Proceed?".into(),
            options: Vec::new(),
            allow_multiple: false,
            allow_freeform: true,
        }
    }

    fn answer(id: &str) -> QuestionAnswer {
        QuestionAnswer {
            question_id: id.into(),
            selected_options: Vec::new(),
            freeform_text: Some("yes".into()),
            declined: false,
        }
    }

    async fn next_event(rx: &mut broadcast::Receiver<AgentEvent>) -> AgentEvent {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("event in time")
            .expect("event")
    }

    async fn wait_pending(broker: &QuestionBroker, id: &str) {
        for _ in 0..200 {
            if broker.get_pending(id).is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("question {id} never became pending");
    }

    /// P-1: a dropped/aborted `ask` future must not leave a zombie prompt behind: the pending
    /// entry is removed AND a resolution event is emitted so UI, status and inbox clear it.
    #[tokio::test]
    async fn dropped_ask_future_removes_prompt_and_emits_declined_answer() {
        let broker = QuestionBroker::new();
        let (events, mut rx) = broadcast::channel(16);
        let b = broker.clone();
        let e = events.clone();
        let task =
            tokio::spawn(async move { b.ask(req("q-1", "s"), &e, CancellationToken::new()).await });
        assert!(matches!(next_event(&mut rx).await, AgentEvent::QuestionAsked { .. }));
        assert!(broker.pending_for_session("s").is_some());

        task.abort();
        let _ = task.await;

        match next_event(&mut rx).await {
            AgentEvent::QuestionAnswered { session_id, answer } => {
                assert_eq!(session_id, "s");
                assert_eq!(answer.question_id, "q-1");
                assert!(answer.declined);
            }
            other => panic!("expected abandonment QuestionAnswered, got {other:?}"),
        }
        assert!(broker.pending_for_session("s").is_none());
        assert!(!broker.submit_answer(answer("q-1")), "nothing left to deliver to");
    }

    /// P-1: `cancel_session` (server stop/delete) also emits the abandonment event.
    #[tokio::test]
    async fn cancel_session_emits_resolution_for_the_withdrawn_question() {
        let broker = QuestionBroker::new();
        let (events, mut rx) = broadcast::channel(16);
        let b = broker.clone();
        let e = events.clone();
        let task =
            tokio::spawn(async move { b.ask(req("q-2", "s"), &e, CancellationToken::new()).await });
        let _ = next_event(&mut rx).await;
        broker.cancel_session("s");
        assert!(matches!(task.await.unwrap(), Err(AgentError::Interrupted)));
        assert!(matches!(
            next_event(&mut rx).await,
            AgentEvent::QuestionAnswered { ref answer, .. } if answer.declined && answer.question_id == "q-2"
        ));
    }

    /// P-2: an answer delivered before cancellation is observed wins (`biased;` rx-first), so a
    /// submitter told `delivered: true` is never wrong.
    #[tokio::test]
    async fn delivered_answer_wins_over_a_racing_cancel() {
        for _ in 0..50 {
            let broker = QuestionBroker::new();
            let (events, _rx) = broadcast::channel(16);
            let cancel = CancellationToken::new();
            let b = broker.clone();
            let e = events.clone();
            let c = cancel.clone();
            let task = tokio::spawn(async move { b.ask(req("q-3", "s"), &e, c).await });
            wait_pending(&broker, "q-3").await;
            // Both land before the asker is polled again.
            let delivered = broker.submit_answer(answer("q-3"));
            cancel.cancel();
            let res = task.await.unwrap();
            assert!(delivered);
            assert!(
                matches!(res, Ok(ref a) if a.question_id == "q-3"),
                "delivered answer was dropped: {res:?}"
            );
        }
    }

    /// P-2: once the asker gave up, a late submit reports `false`, not a false `true`.
    #[tokio::test]
    async fn submit_after_cancel_reports_not_delivered() {
        let broker = QuestionBroker::new();
        let (events, _rx) = broadcast::channel(16);
        let cancel = CancellationToken::new();
        let b = broker.clone();
        let c = cancel.clone();
        let task = tokio::spawn(async move { b.ask(req("q-4", "s"), &events, c).await });
        wait_pending(&broker, "q-4").await;
        cancel.cancel();
        assert!(matches!(task.await.unwrap(), Err(AgentError::Interrupted)));
        assert!(!broker.submit_answer(answer("q-4")));
    }
}
