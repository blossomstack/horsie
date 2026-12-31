//! Generation-checked pool of per-session workers kept alive between turns (e.g. a Claude Code
//! CLI parked while its background tasks run).
//!
//! Two counters make every removal and insertion race-free:
//!
//! * **Generation** — each parked entry gets a fresh, never-reused number. A watcher task that
//!   evicts "its" entry passes its generation, so it can never remove a newer entry that took
//!   the same session key in the meantime (the ABA problem: a stale eviction orphaning the new
//!   worker, which then keeps running with nothing tracking it).
//! * **Epoch** — bumped by [`WarmPool::invalidate`] (session cancelled, stopped, deleted, or
//!   its worker discarded). A turn captures the epoch when it starts and may only park if the
//!   epoch is unchanged, checked under the same lock as the insert. So a cancel that lands
//!   between the end of the turn's loop and its park can't be missed (cancel-vs-park race):
//!   either the cancel sees and removes the parked entry, or the park sees the cancel.
//!
//! The lock is a plain `std::sync::Mutex`, held only for map updates and never across `.await`.

use std::collections::HashMap;
use std::sync::Mutex;

/// One parked entry and the generation it was parked under.
#[derive(Debug)]
pub struct Slot<P> {
    pub generation: u64,
    pub value: P,
}

#[derive(Debug)]
struct Inner<P> {
    slots: HashMap<String, Slot<P>>,
    epochs: HashMap<String, u64>,
    next_generation: u64,
}

#[derive(Debug)]
pub struct WarmPool<P> {
    inner: Mutex<Inner<P>>,
}

impl<P> Default for WarmPool<P> {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner {
                slots: HashMap::new(),
                epochs: HashMap::new(),
                next_generation: 1,
            }),
        }
    }
}

impl<P> WarmPool<P> {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner<P>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The session's current epoch. Capture it when a turn starts and pass it to
    /// [`Self::park`].
    pub fn epoch(&self, key: &str) -> u64 {
        self.lock().epochs.get(key).copied().unwrap_or(0)
    }

    /// Bumps the session's epoch (no turn that started earlier may park any more) and removes
    /// its parked entry, if any, for the caller to shut down.
    pub fn invalidate(&self, key: &str) -> Option<Slot<P>> {
        let mut inner = self.lock();
        let epoch = inner.epochs.entry(key.to_string()).or_insert(0);
        *epoch = epoch.wrapping_add(1);
        inner.slots.remove(key)
    }

    /// Parks `value` for `key` unless the session was invalidated since `turn_epoch` or
    /// `still_valid` says otherwise (e.g. the turn's cancel token fired); both are checked under
    /// the pool lock. `make` builds the entry from `value` and its new generation, under the
    /// lock, so the entry is in the pool before anything it spawns can look for it.
    ///
    /// Returns the new generation and any entry it replaced, or gives `value` back when the
    /// park was refused (the caller must shut it down).
    pub fn park<V>(
        &self,
        key: &str,
        turn_epoch: u64,
        still_valid: impl FnOnce() -> bool,
        value: V,
        make: impl FnOnce(V, u64) -> P,
    ) -> Result<(u64, Option<Slot<P>>), V> {
        let mut inner = self.lock();
        let current_epoch = inner.epochs.get(key).copied().unwrap_or(0);
        if current_epoch != turn_epoch || !still_valid() {
            return Err(value);
        }
        let generation = inner.next_generation;
        inner.next_generation += 1;
        let entry = make(value, generation);
        let replaced = inner.slots.insert(
            key.to_string(),
            Slot {
                generation,
                value: entry,
            },
        );
        Ok((generation, replaced))
    }

    /// Removes and returns the session's entry, if any.
    pub fn take(&self, key: &str) -> Option<Slot<P>> {
        self.lock().slots.remove(key)
    }

    /// Removes and returns the session's entry only if `pred` accepts it.
    pub fn take_if(&self, key: &str, pred: impl FnOnce(&P) -> bool) -> Option<Slot<P>> {
        let mut inner = self.lock();
        if !inner.slots.get(key).is_some_and(|slot| pred(&slot.value)) {
            return None;
        }
        inner.slots.remove(key)
    }

    /// Removes the session's entry only if it is still the one parked under `generation`.
    pub fn remove_if_generation(&self, key: &str, generation: u64) -> Option<Slot<P>> {
        let mut inner = self.lock();
        if inner.slots.get(key).map(|slot| slot.generation) != Some(generation) {
            return None;
        }
        inner.slots.remove(key)
    }

    pub fn contains(&self, key: &str) -> bool {
        self.lock().slots.contains_key(key)
    }

    pub fn keys(&self) -> Vec<String> {
        self.lock().slots.keys().cloned().collect()
    }
}

/// Cancel tokens of the turns currently running, per session, generation-checked like
/// [`WarmPool`]: a finishing turn's guard removes only its own registration, never that of a
/// newer turn of the same session (which would leave the newer turn uncancellable).
#[derive(Debug, Default)]
pub struct ActiveTurns {
    inner: Mutex<HashMap<String, (u64, tokio_util::sync::CancellationToken)>>,
    next_generation: std::sync::atomic::AtomicU64,
}

impl ActiveTurns {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `token` as the running turn of `key` until the returned guard drops.
    pub fn register(
        &self,
        key: &str,
        token: tokio_util::sync::CancellationToken,
    ) -> ActiveTurnGuard<'_> {
        let generation = self
            .next_generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_string(), (generation, token));
        ActiveTurnGuard {
            turns: self,
            key: key.to_string(),
            generation,
        }
    }

    /// Cancels the running turn of `key`, if any. Returns whether one was running.
    pub fn cancel(&self, key: &str) -> bool {
        let token = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .map(|(_, t)| t.clone());
        match token {
            Some(t) => {
                t.cancel();
                true
            }
            None => false,
        }
    }

    pub fn contains(&self, key: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(key)
    }
}

/// Unregisters one turn from [`ActiveTurns`] on drop.
#[derive(Debug)]
pub struct ActiveTurnGuard<'a> {
    turns: &'a ActiveTurns,
    key: String,
    generation: u64,
}

impl Drop for ActiveTurnGuard<'_> {
    fn drop(&mut self) {
        let mut inner = self.turns.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.get(&self.key).map(|(g, _)| *g) == Some(self.generation) {
            inner.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn park(pool: &WarmPool<&'static str>, key: &str, epoch: u64, v: &'static str) -> u64 {
        pool.park(key, epoch, || true, v, |v, _| v).expect("park").0
    }

    #[test]
    fn stale_generation_never_evicts_a_newer_entry() {
        let pool = WarmPool::new();
        let gen_a = park(&pool, "s", 0, "a");
        // A turn takes `a`, and a later turn parks `b` under the same key.
        assert_eq!(pool.take("s").map(|s| s.value), Some("a"));
        let gen_b = park(&pool, "s", 0, "b");
        assert_ne!(gen_a, gen_b);
        // `a`'s watcher finishes late and tries to forget "its" entry: `b` must survive.
        assert!(pool.remove_if_generation("s", gen_a).is_none());
        assert!(pool.contains("s"));
        assert_eq!(
            pool.remove_if_generation("s", gen_b).map(|s| s.value),
            Some("b")
        );
        assert!(!pool.contains("s"));
    }

    #[test]
    fn invalidate_refuses_a_park_from_a_turn_that_started_before_it() {
        let pool: WarmPool<&'static str> = WarmPool::new();
        let turn_epoch = pool.epoch("s");
        // The session is cancelled while the turn is between its loop and `park`.
        assert!(pool.invalidate("s").is_none());
        let refused = pool.park("s", turn_epoch, || true, "cli", |v, _| v);
        assert_eq!(refused.unwrap_err(), "cli");
        assert!(!pool.contains("s"));
        // A turn that starts after the cancel parks normally.
        let fresh = pool.epoch("s");
        assert!(pool.park("s", fresh, || true, "cli2", |v, _| v).is_ok());
        // And invalidating removes what it parked.
        assert_eq!(pool.invalidate("s").map(|s| s.value), Some("cli2"));
    }

    #[test]
    fn park_respects_still_valid_and_take_if() {
        let pool: WarmPool<(bool, &'static str)> = WarmPool::new();
        assert!(pool.park("s", 0, || false, (false, "x"), |v, _| v).is_err());
        pool.park("s", 0, || true, (false, "x"), |v, _| v).unwrap();
        assert!(pool.take_if("s", |(woken, _)| *woken).is_none());
        assert!(pool.contains("s"));
        assert_eq!(pool.keys(), vec!["s".to_string()]);
        assert!(pool.take_if("s", |(_, name)| *name == "x").is_some());
    }

    #[test]
    fn concurrent_park_and_invalidate_never_leave_an_untracked_entry() {
        // Hammer the cancel-vs-park race. Under the lock, either the park runs first (and the
        // invalidate then removes what it parked) or the invalidate runs first (and the park is
        // refused). Never: an entry parked after the cancel, invisible to it.
        for _ in 0..500 {
            let pool = std::sync::Arc::new(WarmPool::<u32>::new());
            let epoch = pool.epoch("s");
            let p = pool.clone();
            let parker =
                std::thread::spawn(move || p.park("s", epoch, || true, 7, |v, _| v).is_ok());
            let removed = pool.invalidate("s").is_some();
            let parked = parker.join().unwrap();
            assert_eq!(
                parked, removed,
                "a successful park must be seen by the cancel"
            );
            assert!(!pool.contains("s"), "no entry may survive the cancel");
        }
    }

    #[test]
    fn active_turn_guard_only_unregisters_its_own_turn() {
        use tokio_util::sync::CancellationToken;
        let turns = ActiveTurns::new();
        let old = CancellationToken::new();
        let new = CancellationToken::new();
        let old_guard = turns.register("s", old.clone());
        // A newer turn of the same session registers before the old one's guard drops.
        let new_guard = turns.register("s", new.clone());
        drop(old_guard);
        assert!(
            turns.contains("s"),
            "old guard must not remove the newer turn"
        );
        assert!(turns.cancel("s"));
        assert!(new.is_cancelled() && !old.is_cancelled());
        drop(new_guard);
        assert!(!turns.contains("s"));
        assert!(!turns.cancel("s"));
    }
}
