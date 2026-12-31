//! RAII lease for one pending interactive prompt (`ask_user` question or tool approval).
//!
//! Registering the prompt and creating its lease happen in one step, so there is no window in
//! which the prompt is pending but nothing owns its cleanup. Until the lease is settled, dropping
//! it (the awaiting future was cancelled, aborted, timed out or simply dropped) removes the
//! pending entry **and** emits the prompt's "abandoned" event (`QuestionAnswered` with a declined
//! answer, or `ApprovalResolved` with `Deny("Cancelled")`). Without that event, the UI, the
//! session status, and the transient User Inbox item keep showing the prompt as waiting for
//! input forever.

use crate::event::AgentEvent;
use std::collections::HashMap;
use std::sync::Mutex;
use tokio::sync::{broadcast, oneshot};
use tokio_util::sync::CancellationToken;

/// Pending prompts by id: the request plus the sender that answers it.
pub(crate) type PendingPrompts<R, T> = Mutex<HashMap<String, (R, oneshot::Sender<T>)>>;

pub(crate) struct PromptLease<'a, R, T> {
    pending: &'a PendingPrompts<R, T>,
    events: &'a broadcast::Sender<AgentEvent>,
    id: String,
    /// Emitted on drop unless the lease was settled.
    on_abandon: Option<AgentEvent>,
}

impl<'a, R, T> PromptLease<'a, R, T> {
    /// Registers `request` under `id` and returns its lease and the answer receiver.
    pub(crate) fn open(
        pending: &'a PendingPrompts<R, T>,
        events: &'a broadcast::Sender<AgentEvent>,
        id: String,
        request: R,
        on_abandon: AgentEvent,
    ) -> (Self, oneshot::Receiver<T>) {
        let (tx, rx) = oneshot::channel();
        lock(pending).insert(id.clone(), (request, tx));
        (
            Self {
                pending,
                events,
                id,
                on_abandon: Some(on_abandon),
            },
            rx,
        )
    }

    /// Settles the prompt: it's no longer pending, and `resolution` (if any) is emitted instead
    /// of the abandonment event.
    pub(crate) fn settle(mut self, resolution: Option<AgentEvent>) {
        self.on_abandon = None;
        lock(self.pending).remove(&self.id);
        if let Some(ev) = resolution {
            let _ = self.events.send(ev);
        }
    }
}

impl<R, T> Drop for PromptLease<'_, R, T> {
    fn drop(&mut self) {
        // Ids are unique per prompt, so removing by id can never hit a later prompt.
        lock(self.pending).remove(&self.id);
        if let Some(ev) = self.on_abandon.take() {
            let _ = self.events.send(ev);
        }
    }
}

/// How waiting for a prompt's answer ended.
#[derive(Debug)]
pub(crate) enum PromptOutcome<T> {
    Answered(T),
    /// The sender was dropped (the prompt was removed by `cancel_*`).
    Withdrawn,
    Cancelled,
    TimedOut,
}

/// Waits for the answer on `rx`, `cancel`, or `deadline`.
///
/// The answer is polled first (`biased;`), and when cancellation or the deadline wins, `rx` is
/// closed and drained: an answer that was sent before the close is still returned, and any
/// later submit fails. So a submitter that was told its answer was delivered (`send` returned
/// `Ok`) is never wrong.
pub(crate) async fn await_answer<T>(
    mut rx: oneshot::Receiver<T>,
    cancel: &CancellationToken,
    deadline: Option<tokio::time::Instant>,
) -> PromptOutcome<T> {
    let deadline_reached = async {
        match deadline {
            Some(d) => tokio::time::sleep_until(d).await,
            None => std::future::pending().await,
        }
    };
    let early = tokio::select! {
        biased;
        res = &mut rx => {
            return match res {
                Ok(answer) => PromptOutcome::Answered(answer),
                Err(_) => PromptOutcome::Withdrawn,
            };
        }
        _ = cancel.cancelled() => PromptOutcome::Cancelled,
        _ = deadline_reached => PromptOutcome::TimedOut,
    };
    rx.close();
    match rx.try_recv() {
        Ok(answer) => PromptOutcome::Answered(answer),
        Err(_) => early,
    }
}

/// Locks `m`, recovering from poisoning: cleanup in `Drop` must never panic.
fn lock<V>(m: &Mutex<V>) -> std::sync::MutexGuard<'_, V> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
