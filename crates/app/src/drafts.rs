use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Maximum number of persisted draft entries retained on disk (LRU by `updated_at_ms`).
pub const MAX_DRAFTS: usize = 200;

/// File name stored inside the desktop app's local `data_dir` (never sent to the server API).
pub const DRAFTS_FILE_NAME: &str = "ui-drafts.json";

/// Dedicated local draft key for the Comms Group Chat composer.
pub const COMMS_DRAFT_KEY: &str = "__comms__";

const DRAFTS_FILE_VERSION: u32 = 1;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn default_version() -> u32 {
    DRAFTS_FILE_VERSION
}

fn now_epoch_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftEntry {
    pub text: String,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedDraftsFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    drafts: HashMap<String, DraftEntry>,
}

impl Default for PersistedDraftsFile {
    fn default() -> Self {
        Self {
            version: DRAFTS_FILE_VERSION,
            drafts: HashMap::new(),
        }
    }
}

/// Device-local, atomic JSON store for composer drafts keyed by `session_id` (or
/// [`COMMS_DRAFT_KEY`] for the Comms Group Chat composer).
///
/// Covers space maintainer chats, coding sessions (including the floating Horsie root bot chat),
/// and the Comms Group Chat composer.
#[derive(Debug)]
pub struct DraftStore {
    path: PathBuf,
    entries: HashMap<String, DraftEntry>,
    max_entries: usize,
    dirty: bool,
    last_ts_ms: i64,
}

impl DraftStore {
    pub fn file_path(data_dir: &Path) -> PathBuf {
        data_dir.join(DRAFTS_FILE_NAME)
    }

    pub fn load(data_dir: &Path) -> Self {
        Self::load_from_path(Self::file_path(data_dir), MAX_DRAFTS)
    }

    pub fn load_from_path(path: PathBuf, max_entries: usize) -> Self {
        let mut store = Self {
            path,
            entries: HashMap::new(),
            max_entries,
            dirty: false,
            last_ts_ms: 0,
        };

        let raw = match fs::read_to_string(&store.path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return store,
            Err(err) => {
                tracing::warn!(
                    path = %store.path.display(),
                    error = %err,
                    "failed to read ui drafts file; starting empty"
                );
                return store;
            }
        };

        let parsed: PersistedDraftsFile = match serde_json::from_str(&raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                tracing::warn!(
                    path = %store.path.display(),
                    error = %err,
                    "corrupt ui drafts file; starting empty"
                );
                return store;
            }
        };

        let mut max_ts = 0i64;
        for (session_id, entry) in parsed.drafts {
            if entry.text.trim().is_empty() {
                store.dirty = true;
                continue;
            }
            if entry.updated_at_ms > max_ts {
                max_ts = entry.updated_at_ms;
            }
            store.entries.insert(session_id, entry);
        }
        store.last_ts_ms = max_ts;

        if store.prune() {
            store.dirty = true;
        }

        store
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self, session_id: &str) -> Option<&str> {
        self.entries.get(session_id).map(|e| e.text.as_str())
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[allow(dead_code)]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Saves or updates a draft for `session_id`.
    ///
    /// Empty or whitespace-only text removes the entry. Returns `true` if the store changed.
    pub fn set(&mut self, session_id: impl Into<String>, text: impl Into<String>) -> bool {
        let now = now_epoch_ms();
        let ts = now.max(self.last_ts_ms.saturating_add(1));
        self.set_at(session_id, text, ts)
    }

    fn set_at(
        &mut self,
        session_id: impl Into<String>,
        text: impl Into<String>,
        updated_at_ms: i64,
    ) -> bool {
        let session_id = session_id.into();
        let text = text.into();

        if text.trim().is_empty() {
            return self.remove(&session_id);
        }

        if self
            .entries
            .get(&session_id)
            .is_some_and(|existing| existing.text == text)
        {
            return false;
        }

        if updated_at_ms > self.last_ts_ms {
            self.last_ts_ms = updated_at_ms;
        }

        self.entries.insert(
            session_id,
            DraftEntry {
                text,
                updated_at_ms,
            },
        );
        self.prune();
        self.dirty = true;
        true
    }

    /// Removes the draft for `session_id`. Returns `true` if an entry was removed.
    pub fn remove(&mut self, session_id: &str) -> bool {
        if self.entries.remove(session_id).is_some() {
            self.dirty = true;
            true
        } else {
            false
        }
    }

    /// Removes the draft for `key` only if the currently saved text equals `sent_text`.
    /// Returns `true` if an entry was removed.
    pub fn clear_if_matches(&mut self, key: &str, sent_text: &str) -> bool {
        if sent_text.is_empty() {
            return false;
        }
        if self.get(key).is_some_and(|saved| saved == sent_text) {
            self.remove(key)
        } else {
            false
        }
    }

    /// Updates the persisted Comms draft after a `POST /api/v1/comms/send` attempt.
    ///
    /// Clears the draft only when the send succeeded cleanly (`succeeded && !ambiguous`).
    /// Preserves the draft on ambiguous routing responses or send errors.
    pub fn apply_comms_send_outcome(
        &mut self,
        sent_text: &str,
        succeeded: bool,
        ambiguous: bool,
    ) -> bool {
        if !succeeded || ambiguous {
            return false;
        }
        self.clear_if_matches(COMMS_DRAFT_KEY, sent_text)
    }

    /// Persists the store to disk only if it has unsaved changes.
    pub fn flush_if_dirty(&mut self) -> std::io::Result<bool> {
        if !self.dirty {
            return Ok(false);
        }
        self.save_atomic()?;
        Ok(true)
    }

    /// Atomically writes the current draft map to disk (temp file in same dir + `rename`).
    pub fn save_atomic(&mut self) -> std::io::Result<()> {
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;

        let payload = PersistedDraftsFile {
            version: DRAFTS_FILE_VERSION,
            drafts: self.entries.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&payload).map_err(std::io::Error::other)?;

        let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let file_name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(DRAFTS_FILE_NAME);
        let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{counter}", std::process::id()));

        let write_result = (|| -> std::io::Result<()> {
            let mut file = File::create(&tmp_path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, &self.path)?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        self.dirty = false;
        Ok(())
    }

    /// Keeps only the `max_entries` most recently updated drafts.
    /// Returns `true` if any entries were pruned.
    fn prune(&mut self) -> bool {
        if self.entries.len() <= self.max_entries {
            return false;
        }
        let excess = self.entries.len() - self.max_entries;
        let mut by_age: Vec<(String, i64)> = self
            .entries
            .iter()
            .map(|(id, entry)| (id.clone(), entry.updated_at_ms))
            .collect();
        by_age.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

        for (id, _) in by_age.into_iter().take(excess) {
            self.entries.remove(&id);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ti-app-drafts-{tag}-{}-{counter}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = temp_dir("round-trip");
        let mut store = DraftStore::load(&dir);
        assert!(store.is_empty());
        assert!(!store.is_dirty());

        assert!(store.set("sess-1", "hello world"));
        assert!(store.set("bot-main-sess", "check PR #42"));
        assert!(store.is_dirty());
        assert_eq!(store.len(), 2);

        // Unchanged write is a no-op.
        store.save_atomic().expect("save");
        assert!(!store.is_dirty());
        assert!(!store.set("sess-1", "hello world"));
        assert!(!store.is_dirty());
        assert!(!store.flush_if_dirty().expect("flush clean"));

        let reloaded = DraftStore::load(&dir);
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded.get("sess-1"), Some("hello world"));
        assert_eq!(reloaded.get("bot-main-sess"), Some("check PR #42"));
        assert_eq!(reloaded.get("missing"), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_leaves_no_temp_files_and_overwrites_cleanly() {
        let dir = temp_dir("atomic");
        let mut store = DraftStore::load(&dir);
        store.set("sess-1", "first draft");
        store.save_atomic().expect("first save");

        store.set("sess-1", "second draft");
        store.set("sess-2", "another draft");
        assert!(store.flush_if_dirty().expect("second save"));

        let entries: Vec<_> = fs::read_dir(&dir)
            .expect("read dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec![DRAFTS_FILE_NAME.to_string()]);

        let reloaded = DraftStore::load(&dir);
        assert_eq!(reloaded.get("sess-1"), Some("second draft"));
        assert_eq!(reloaded.get("sess-2"), Some("another draft"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_on_send_removes_only_target_session() {
        let dir = temp_dir("clear");
        let mut store = DraftStore::load(&dir);
        store.set("sess-a", "draft A");
        store.set("sess-b", "draft B");
        store.save_atomic().expect("save");

        assert!(store.remove("sess-a"));
        assert!(!store.remove("sess-a"));
        assert!(store.is_dirty());
        store.flush_if_dirty().expect("flush");

        let reloaded = DraftStore::load(&dir);
        assert_eq!(reloaded.get("sess-a"), None);
        assert_eq!(reloaded.get("sess-b"), Some("draft B"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_or_whitespace_only_removes_entry() {
        let dir = temp_dir("whitespace");
        let mut store = DraftStore::load(&dir);
        store.set("sess-1", "keep me");
        assert_eq!(store.get("sess-1"), Some("keep me"));

        // Setting whitespace on a non-existent entry is a no-op.
        assert!(!store.set("sess-2", "   \n\t  "));
        assert_eq!(store.len(), 1);

        // Setting whitespace or empty on an existing entry removes it.
        assert!(store.set("sess-1", "   \n\t  "));
        assert_eq!(store.get("sess-1"), None);
        assert!(store.is_empty());

        store.set("sess-3", "temp");
        assert!(store.set("sess-3", ""));
        assert!(store.is_empty());

        store.save_atomic().expect("save");
        let reloaded = DraftStore::load(&dir);
        assert!(reloaded.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lru_pruning_caps_at_200_entries() {
        let dir = temp_dir("lru");
        let mut store = DraftStore::load(&dir);

        for i in 0..215 {
            store.set_at(format!("sess-{i:03}"), format!("draft {i}"), i as i64);
        }

        // Oldest entries (000..=014) should have been pruned.
        assert_eq!(store.len(), MAX_DRAFTS);
        assert_eq!(store.get("sess-000"), None);
        assert_eq!(store.get("sess-014"), None);
        assert_eq!(store.get("sess-015"), Some("draft 15"));
        assert_eq!(store.get("sess-214"), Some("draft 214"));

        // Now refresh an old surviving entry (sess-015) and add one new entry.
        // sess-016 (oldest) should be evicted instead of sess-015.
        store.set_at("sess-015", "draft 15 refreshed", 500);
        store.set_at("sess-215", "draft 215", 501);
        assert_eq!(store.len(), MAX_DRAFTS);
        assert_eq!(store.get("sess-015"), Some("draft 15 refreshed"));
        assert_eq!(store.get("sess-016"), None);
        assert_eq!(store.get("sess-215"), Some("draft 215"));

        store.save_atomic().expect("save");
        let reloaded = DraftStore::load(&dir);
        assert_eq!(reloaded.len(), MAX_DRAFTS);
        assert_eq!(reloaded.get("sess-015"), Some("draft 15 refreshed"));
        assert_eq!(reloaded.get("sess-016"), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_file_falls_back_gracefully() {
        let dir = temp_dir("corrupt");
        let path = DraftStore::file_path(&dir);
        fs::write(&path, "{not valid json!!!").expect("write corrupt");

        let mut store = DraftStore::load(&dir);
        assert!(store.is_empty());
        assert!(!store.is_dirty());

        // Subsequent saves cleanly overwrite the corrupt file.
        store.set("sess-ok", "recovered");
        store.save_atomic().expect("save recovered");

        let reloaded = DraftStore::load(&dir);
        assert_eq!(reloaded.get("sess-ok"), Some("recovered"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_prunes_oversized_and_whitespace_entries() {
        let dir = temp_dir("load-prune");
        let path = DraftStore::file_path(&dir);
        let mut drafts = HashMap::new();
        drafts.insert(
            "ws".to_string(),
            DraftEntry {
                text: "   ".to_string(),
                updated_at_ms: 9999,
            },
        );
        for i in 0..205 {
            drafts.insert(
                format!("s-{i:03}"),
                DraftEntry {
                    text: format!("t-{i}"),
                    updated_at_ms: i as i64,
                },
            );
        }
        let payload = PersistedDraftsFile {
            version: DRAFTS_FILE_VERSION,
            drafts,
        };
        fs::write(&path, serde_json::to_vec(&payload).expect("serialize")).expect("write");

        let store = DraftStore::load(&dir);
        assert_eq!(store.len(), MAX_DRAFTS);
        assert!(store.is_dirty());
        assert_eq!(store.get("ws"), None);
        assert_eq!(store.get("s-004"), None);
        assert_eq!(store.get("s-005"), Some("t-5"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn comms_draft_save_and_restore_round_trip() {
        let dir = temp_dir("comms-round-trip");
        let mut store = DraftStore::load(&dir);
        assert_eq!(store.get(COMMS_DRAFT_KEY), None);

        assert!(store.set(COMMS_DRAFT_KEY, "@ti please check status"));
        assert!(store.set("sess-1", "unrelated session draft"));
        assert!(store.flush_if_dirty().expect("flush comms draft"));

        let reloaded = DraftStore::load(&dir);
        assert_eq!(reloaded.get(COMMS_DRAFT_KEY), Some("@ti please check status"));
        assert_eq!(reloaded.get("sess-1"), Some("unrelated session draft"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn comms_draft_preserved_on_ambiguous_or_error() {
        let dir = temp_dir("comms-ambiguous");
        let mut store = DraftStore::load(&dir);
        let draft = "can someone check the release notes?";
        store.set(COMMS_DRAFT_KEY, draft);
        store.save_atomic().expect("save");

        // Ambiguous response must keep the draft intact.
        assert!(!store.apply_comms_send_outcome(draft, true, true));
        assert_eq!(store.get(COMMS_DRAFT_KEY), Some(draft));
        assert!(!store.is_dirty());

        // Send error must keep the draft intact.
        assert!(!store.apply_comms_send_outcome(draft, false, false));
        assert_eq!(store.get(COMMS_DRAFT_KEY), Some(draft));
        assert!(!store.is_dirty());

        let reloaded = DraftStore::load(&dir);
        assert_eq!(reloaded.get(COMMS_DRAFT_KEY), Some(draft));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn comms_draft_cleared_on_clean_send_and_when_emptied() {
        let dir = temp_dir("comms-clear");
        let mut store = DraftStore::load(&dir);
        let draft = "@ti ship it";
        store.set(COMMS_DRAFT_KEY, draft);
        store.set("sess-keep", "keep me");
        store.save_atomic().expect("save");

        // If user edited the draft while sending, a stale clear does not remove the newer draft.
        assert!(!store.apply_comms_send_outcome("@ti old draft", true, false));
        assert_eq!(store.get(COMMS_DRAFT_KEY), Some(draft));

        // Clean non-ambiguous send clears only the matching Comms draft.
        assert!(store.apply_comms_send_outcome(draft, true, false));
        assert_eq!(store.get(COMMS_DRAFT_KEY), None);
        assert_eq!(store.get("sess-keep"), Some("keep me"));
        store.flush_if_dirty().expect("flush");

        let mut reloaded = DraftStore::load(&dir);
        assert_eq!(reloaded.get(COMMS_DRAFT_KEY), None);
        assert_eq!(reloaded.get("sess-keep"), Some("keep me"));

        // Emptying the composer (or whitespace-only) also clears the saved draft.
        reloaded.set(COMMS_DRAFT_KEY, "draft to empty");
        reloaded.save_atomic().expect("save");
        assert!(reloaded.set(COMMS_DRAFT_KEY, "   "));
        reloaded.flush_if_dirty().expect("flush");

        let final_store = DraftStore::load(&dir);
        assert_eq!(final_store.get(COMMS_DRAFT_KEY), None);

        let _ = fs::remove_dir_all(&dir);
    }
}
