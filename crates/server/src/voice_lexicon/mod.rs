//! Decoupled, opt-in `voice_lexicon` background history analyzer & service (#HorsieDev/265).
//!
//! Off by default. When disabled, no background worker runs, queries return empty
//! responses, and confusion writes are rejected cleanly without mutating SQLite.

pub mod analyzer;
pub mod extractor;
pub mod storage;

pub use analyzer::{
    DEFAULT_MAX_HOTWORDS, DEFAULT_MAX_TERMS, LexiconQuery, MAX_ALLOWED_HOTWORDS, MAX_ALLOWED_TERMS,
    build_lexicon_response, run_incremental_pass,
};
pub use extractor::{
    ExtractedTerm, ExtractionDocument, LexiconExtractor, SourceKind, V1LexiconExtractor,
    latin_shape_boost, strip_code_blocks_and_urls,
};
pub use storage::{
    GLOBAL_SCOPE, LexiconCursor, LexiconStateSnapshot, MAX_CONFUSION_TEXT_BYTES,
    MAX_CONFUSION_TEXT_CHARS, MAX_STORED_CONFUSIONS, MAX_STORED_TERMS_PER_SCOPE,
    RECENCY_HALF_LIFE_DAYS, SessionCursor, StoredConfusion, StoredTerm, TermDelta,
    VoiceLexiconError, VoiceLexiconStore, compute_term_score, space_scope,
};

use horsie_api::voice_lexicon::{
    VoiceConfusion, VoiceLexiconResponse, VoiceLexiconSettingsResponse,
};
use horsie_core::Result;
use horsie_extensions::SessionStore;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Default interval between periodic incremental history passes when enabled.
pub const DEFAULT_ANALYZE_INTERVAL: Duration = Duration::from_secs(60);

struct WorkerHandle {
    cancel: CancellationToken,
    join: JoinHandle<()>,
}

/// Manages the isolated `voice_lexicon` store, pluggable extractor, and opt-in
/// background analyzer worker.
pub struct VoiceLexiconService {
    session_store: Arc<SessionStore>,
    lexicon_store: Arc<VoiceLexiconStore>,
    extractor: Arc<dyn LexiconExtractor>,
    server_shutdown: CancellationToken,
    poll_interval: Duration,
    analyze_lock: Arc<AsyncMutex<()>>,
    worker: AsyncMutex<Option<WorkerHandle>>,
}

impl VoiceLexiconService {
    /// Opens the isolated `voice_lexicon` tables in `data_dir` using the default
    /// [`V1LexiconExtractor`] and starts the background worker **only** if already enabled.
    pub fn open(
        data_dir: impl AsRef<Path>,
        session_store: Arc<SessionStore>,
        server_shutdown: CancellationToken,
    ) -> Result<Arc<Self>> {
        let lexicon_store = VoiceLexiconStore::open_in_data_dir(data_dir)?;
        let service = Arc::new(Self {
            session_store,
            lexicon_store,
            extractor: Arc::new(V1LexiconExtractor),
            server_shutdown,
            poll_interval: DEFAULT_ANALYZE_INTERVAL,
            analyze_lock: Arc::new(AsyncMutex::new(())),
            worker: AsyncMutex::new(None),
        });
        service.maybe_spawn_worker_sync();
        Ok(service)
    }

    /// Constructs a service with a custom [`LexiconExtractor`] and poll interval (useful for tests).
    pub fn with_components(
        session_store: Arc<SessionStore>,
        lexicon_store: Arc<VoiceLexiconStore>,
        extractor: Arc<dyn LexiconExtractor>,
        server_shutdown: CancellationToken,
        poll_interval: Duration,
    ) -> Arc<Self> {
        let service = Arc::new(Self {
            session_store,
            lexicon_store,
            extractor,
            server_shutdown,
            poll_interval,
            analyze_lock: Arc::new(AsyncMutex::new(())),
            worker: AsyncMutex::new(None),
        });
        service.maybe_spawn_worker_sync();
        Ok::<_, horsie_core::AgentError>(service).unwrap()
    }

    pub fn store(&self) -> &Arc<VoiceLexiconStore> {
        &self.lexicon_store
    }

    /// Returns true if the background worker task is currently spawned and running.
    pub async fn is_worker_running(&self) -> bool {
        let guard = self.worker.lock().await;
        guard.as_ref().is_some_and(|w| !w.join.is_finished())
    }

    /// Spawns the worker if enabled and a Tokio runtime is active (called during sync router init).
    fn maybe_spawn_worker_sync(self: &Arc<Self>) {
        if !self.lexicon_store.is_enabled().unwrap_or(false) {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let svc = Arc::clone(self);
            handle.spawn(async move {
                svc.ensure_worker_running().await;
            });
        }
    }

    /// Ensures the background worker is running if and only if `enabled == true`.
    pub async fn ensure_worker_running(self: &Arc<Self>) {
        if !self.lexicon_store.is_enabled().unwrap_or(false) {
            return;
        }
        let mut guard = self.worker.lock().await;
        if guard.as_ref().is_some_and(|w| !w.join.is_finished()) {
            return;
        }
        let cancel = self.server_shutdown.child_token();
        let worker_cancel = cancel.clone();
        let session_store = Arc::clone(&self.session_store);
        let lexicon_store = Arc::clone(&self.lexicon_store);
        let extractor = Arc::clone(&self.extractor);
        let analyze_lock = Arc::clone(&self.analyze_lock);
        let poll_interval = self.poll_interval;

        let join = tokio::spawn(async move {
            let mut interval = tokio::time::interval(poll_interval);
            // Skip immediate first tick since enabling triggers an explicit immediate pass;
            // on server restart with enabled=true, wait one tick or run right away after 1s.
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = worker_cancel.cancelled() => {
                        tracing::debug!("voice_lexicon background worker stopped");
                        break;
                    }
                    _ = interval.tick() => {
                        let _pass_guard = analyze_lock.lock().await;
                        let ss = Arc::clone(&session_store);
                        let ls = Arc::clone(&lexicon_store);
                        let ex = Arc::clone(&extractor);
                        let res = tokio::task::spawn_blocking(move || {
                            run_incremental_pass(&ss, &ls, ex.as_ref())
                        })
                        .await;
                        match res {
                            Ok(Ok(snapshot)) => {
                                if !snapshot.enabled {
                                    break;
                                }
                            }
                            Ok(Err(err)) => {
                                tracing::warn!(error = %err, "voice_lexicon background pass failed");
                            }
                            Err(join_err) => {
                                tracing::warn!(error = %join_err, "voice_lexicon background pass panicked");
                            }
                        }
                    }
                }
            }
        });

        *guard = Some(WorkerHandle { cancel, join });
    }

    /// Stops the background worker if currently running.
    pub async fn stop_worker(&self) {
        let prev = {
            let mut guard = self.worker.lock().await;
            guard.take()
        };
        if let Some(handle) = prev {
            handle.cancel.cancel();
            let _ = handle.join.await;
        }
    }

    /// Runs a single incremental analysis pass immediately (serialized via `analyze_lock`).
    pub async fn run_pass_now(&self) -> Result<LexiconStateSnapshot> {
        let _pass_guard = self.analyze_lock.lock().await;
        let ss = Arc::clone(&self.session_store);
        let ls = Arc::clone(&self.lexicon_store);
        let ex = Arc::clone(&self.extractor);
        tokio::task::spawn_blocking(move || run_incremental_pass(&ss, &ls, ex.as_ref()))
            .await
            .map_err(|e| horsie_core::AgentError::Storage(format!("voice_lexicon join error: {e}")))?
    }

    /// Toggles `voice_lexicon` enabled state.
    ///
    /// Enabling starts the background worker and immediately runs an incremental pass;
    /// disabling stops the background worker cleanly without wiping stored data.
    pub async fn set_enabled(self: &Arc<Self>, enabled: bool) -> Result<VoiceLexiconSettingsResponse> {
        let mut state = self.lexicon_store.set_enabled(enabled)?;
        if enabled {
            self.ensure_worker_running().await;
            state = self.run_pass_now().await?;
        } else {
            self.stop_worker().await;
        }
        let (term_count, confusion_count) = self.lexicon_store.counts()?;
        Ok(VoiceLexiconSettingsResponse::new(
            state.enabled,
            state.updated_at,
            term_count,
            confusion_count,
        ))
    }

    /// Builds the `GET /api/v1/voice/lexicon` response.
    pub async fn get_lexicon(self: &Arc<Self>, query: LexiconQuery) -> Result<VoiceLexiconResponse> {
        // If enabled (e.g. after server restart in a sync constructor), ensure worker is live.
        if self.lexicon_store.is_enabled()? {
            self.ensure_worker_running().await;
        }
        let ss = Arc::clone(&self.session_store);
        let ls = Arc::clone(&self.lexicon_store);
        let ex = Arc::clone(&self.extractor);
        tokio::task::spawn_blocking(move || build_lexicon_response(&ss, &ls, ex.as_ref(), &query))
            .await
            .map_err(|e| horsie_core::AgentError::Storage(format!("voice_lexicon join error: {e}")))?
    }

    /// Records or increments a user confusion pair (`POST /api/v1/voice/confusions`).
    pub fn record_confusion(
        &self,
        heard: &str,
        intended: &str,
        space_id: Option<&str>,
    ) -> std::result::Result<VoiceConfusion, VoiceLexiconError> {
        let rec = self
            .lexicon_store
            .record_confusion(heard, intended, space_id)?;
        Ok(VoiceConfusion::new(rec.heard, rec.intended, rec.count))
    }

    /// Wipes all derived terms and confusions and resets the incremental cursor.
    pub async fn reset(&self) -> Result<()> {
        let _pass_guard = self.analyze_lock.lock().await;
        self.lexicon_store.reset_all()?;
        Ok(())
    }
}
