//! Local staging for clipboard image pastes.
//!
//! Pasted images used to be written as `<data_dir>/attachments/pasted-<id[..8]>.<ext>`. That
//! is the server's attachments root, but no attachment lookup resolves root-level files
//! (Comms looks up `<attachments>/<session_id>/<id>-<name>`). So they 404'd in Comms, and
//! nothing ever deleted them.
//!
//! Now pastes are staged in `<data_dir>/paste-staging/<id>-pasted-<id[..8]>.<ext>`, outside
//! the attachments tree, and only for the composer preview. The bytes always travel inline
//! (or via Comms upload), and the server stores its own copy in the session's attachments dir.
//! Staged files are removed when the attachment is sent or removed, and stale leftovers
//! (including legacy root-level pastes) are swept at startup.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const STAGING_DIR_NAME: &str = "paste-staging";
/// Staged pastes older than this at startup belong to a previous run (composer state is not
/// persisted across restarts).
pub const STALE_STAGED_PASTE_AGE: Duration = Duration::from_secs(60 * 60);
/// Legacy root-level `attachments/pasted-*` files: old chat history may still reference them,
/// so they are kept for a grace period before being reclaimed.
pub const STALE_LEGACY_PASTE_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Debug, Clone)]
pub struct PasteStaging {
    dir: PathBuf,
}

impl PasteStaging {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join(STAGING_DIR_NAME),
        }
    }

    /// `pasted-<id[..8]>.<ext>`, the user-visible name of a pasted image.
    pub fn pasted_filename(id: &str, ext: &str) -> String {
        let short: String = id.chars().take(8).collect();
        format!("pasted-{short}.{ext}")
    }

    /// Writes a paste to the staging dir for preview. Returns `None` on I/O failure; callers
    /// then keep the bytes in memory only.
    pub fn stage(&self, id: &str, filename: &str, bytes: &[u8]) -> Option<PathBuf> {
        if !horsie_core::attachment::is_valid_attachment_id(id) {
            return None;
        }
        std::fs::create_dir_all(&self.dir).ok()?;
        let path = self
            .dir
            .join(horsie_core::attachment::stored_attachment_name(id, filename));
        if path.parent() != Some(self.dir.as_path()) {
            return None;
        }
        std::fs::write(&path, bytes).ok()?;
        Some(path)
    }

    /// Deletes a staged paste. Paths outside the staging dir (user files that were attached
    /// by path) are never touched.
    pub fn discard(&self, path: &Path) {
        if self.owns(path) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Moves a staged paste into `dest_dir` so it outlives the staging sweep (e.g. when
    /// attached to an issue). Non-staged paths are returned unchanged.
    pub fn promote(&self, path: &Path, dest_dir: &Path) -> Option<PathBuf> {
        if !self.owns(path) {
            return Some(path.to_path_buf());
        }
        let file_name = path.file_name()?;
        std::fs::create_dir_all(dest_dir).ok()?;
        let dest = dest_dir.join(file_name);
        if dest.parent() != Some(dest_dir) {
            return None;
        }
        if std::fs::rename(path, &dest).is_err() {
            std::fs::copy(path, &dest).ok()?;
            let _ = std::fs::remove_file(path);
        }
        Some(dest)
    }

    pub fn owns(&self, path: &Path) -> bool {
        path.parent() == Some(self.dir.as_path())
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| !n.is_empty() && !n.starts_with('.'))
    }

    /// Startup sweep: removes staged pastes older than `staged_max_age` and legacy root-level
    /// `<attachments>/pasted-*` files older than `legacy_max_age`. Returns how many were removed.
    pub fn sweep(
        &self,
        attachments_dir: &Path,
        staged_max_age: Duration,
        legacy_max_age: Duration,
        now: SystemTime,
    ) -> usize {
        let mut removed = sweep_dir(&self.dir, staged_max_age, now, |_| true);
        removed += sweep_dir(attachments_dir, legacy_max_age, now, |name| {
            name.starts_with("pasted-")
        });
        removed
    }
}

fn sweep_dir(
    dir: &Path,
    max_age: Duration,
    now: SystemTime,
    matches: impl Fn(&str) -> bool,
) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !matches(&name) {
            continue;
        }
        // Only regular files directly in `dir`; never follow symlinks or descend.
        let Ok(meta) = entry.path().symlink_metadata() else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let age = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .unwrap_or_default();
        if age >= max_age && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("horsie-paste-{tag}-{}", horsie_core::new_id()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // A-1: pastes never land at the attachments root, and staged files are cleaned up.
    #[test]
    fn stage_writes_outside_attachments_root_and_discard_removes() {
        let tmp = TempDir::new("stage");
        let staging = PasteStaging::new(&tmp.0);
        let id = horsie_core::new_id();
        let name = PasteStaging::pasted_filename(&id, "png");
        assert_eq!(name, format!("pasted-{}.png", &id[..8]));

        let path = staging.stage(&id, &name, b"png-bytes").expect("staged");
        assert!(path.starts_with(tmp.0.join("paste-staging")));
        assert!(!path.starts_with(tmp.0.join("attachments")));
        assert_eq!(path.file_name().unwrap().to_str().unwrap(), format!("{id}-{name}"));
        assert_eq!(std::fs::read(&path).unwrap(), b"png-bytes");
        assert!(!tmp.0.join("attachments").exists());

        staging.discard(&path);
        assert!(!path.exists());

        // Never deletes files outside the staging dir.
        let user_file = tmp.0.join("photo.png");
        std::fs::write(&user_file, b"mine").unwrap();
        staging.discard(&user_file);
        assert!(user_file.exists());
        assert!(staging.stage("../evil", "x.png", b"x").is_none());
    }

    #[test]
    fn sweep_removes_stale_staged_and_legacy_root_pastes_only() {
        let tmp = TempDir::new("sweep");
        let staging = PasteStaging::new(&tmp.0);
        let attachments = tmp.0.join("attachments");
        std::fs::create_dir_all(attachments.join("sess-1")).unwrap();
        let staged = staging.stage("abc", "pasted-abc.png", b"x").unwrap();
        let legacy = attachments.join("pasted-1234abcd.png");
        std::fs::write(&legacy, b"old").unwrap();
        let other_root_file = attachments.join("keep.txt");
        std::fs::write(&other_root_file, b"keep").unwrap();
        let session_file = attachments.join("sess-1").join("pasted-in-session.png");
        std::fs::write(&session_file, b"keep").unwrap();

        // Fresh files survive.
        let now = SystemTime::now();
        assert_eq!(
            staging.sweep(&attachments, STALE_STAGED_PASTE_AGE, STALE_LEGACY_PASTE_AGE, now),
            0
        );
        assert!(staged.exists() && legacy.exists());

        // Far in the future, only staged + legacy root pastes are reclaimed.
        let later = now + STALE_LEGACY_PASTE_AGE + Duration::from_secs(60);
        assert_eq!(
            staging.sweep(&attachments, STALE_STAGED_PASTE_AGE, STALE_LEGACY_PASTE_AGE, later),
            2
        );
        assert!(!staged.exists());
        assert!(!legacy.exists());
        assert!(other_root_file.exists());
        assert!(session_file.exists());
    }

    #[test]
    fn promote_moves_staged_paste_out_of_staging_and_survives_sweep() {
        let tmp = TempDir::new("promote");
        let staging = PasteStaging::new(&tmp.0);
        let staged = staging.stage("id99", "pasted-id99.png", b"png").unwrap();
        let issue_images = tmp.0.join("issue-images");

        let promoted = staging.promote(&staged, &issue_images).expect("promoted");
        assert_eq!(promoted.parent(), Some(issue_images.as_path()));
        assert!(!staged.exists());
        assert_eq!(std::fs::read(&promoted).unwrap(), b"png");

        // Sweeping staging far in the future leaves promoted issue images intact.
        let later = SystemTime::now() + STALE_LEGACY_PASTE_AGE + Duration::from_secs(60);
        assert_eq!(
            staging.sweep(
                &tmp.0.join("attachments"),
                STALE_STAGED_PASTE_AGE,
                STALE_LEGACY_PASTE_AGE,
                later,
            ),
            0
        );
        assert!(promoted.exists());

        // Non-staged paths are returned as-is without moving.
        let external = tmp.0.join("user-photo.png");
        std::fs::write(&external, b"keep").unwrap();
        assert_eq!(staging.promote(&external, &issue_images), Some(external.clone()));
        assert!(external.exists());
    }
}
