//! Session-scoped attachment localization.
//!
//! Every attachment a session receives, whether a client upload, a Comms upload, an inline
//! base64 paste, or a message copied by a fork, ends up as a regular file in that session's
//! own `<data_dir>/attachments/<session_id>/` directory. That is the only attachments
//! directory the CLI runtimes (Claude Code, Agy) mount and the Claude Code gate allows.
//!
//! `source_path` values from clients are untrusted. They are kept only if they resolve to an
//! [`AttachmentRef`]; any other path is dropped before anything stats or reads it.

use crate::session_store::SessionStore;
use horsie_core::ContentBlock;
use horsie_core::attachment::{
    AttachmentRef, MAX_ATTACHMENT_BYTES, decode_inline_base64, is_safe_path_component,
    is_valid_attachment_id, stored_attachment_name,
};
use std::path::{Path, PathBuf};

/// Inline payload carried by an attachment block, if any.
enum InlinePayload<'a> {
    Base64(&'a str),
    Text(&'a str),
}

impl SessionStore {
    /// Rewrites every `source_path` in `blocks` (including nested tool results) so that it
    /// either points into `session_id`'s own attachments directory or is `None`:
    ///
    /// 1. A path that resolves to an [`AttachmentRef`] owned by this session is kept as
    ///    its canonical form.
    /// 2. A path that resolves to another session's or the Comms attachment is copied into
    ///    this session's directory (Comms deliveries, forks).
    /// 3. Any other path is untrusted and dropped without touching the filesystem.
    /// 4. A block left without a path that carries inline data is written to
    ///    `<session_dir>/<id>-<filename>`, so runtimes and Comms can read it from disk.
    ///
    /// Best-effort: I/O failures leave the block without a `source_path` (the inline payload,
    /// if any, is still delivered).
    pub fn localize_attachments(&self, session_id: &str, blocks: &mut [ContentBlock]) {
        let mut ctx = LocalizeCtx {
            store: self,
            session_id,
            session_dir: None,
            session_dir_failed: !is_safe_path_component(session_id),
        };
        ctx.localize_blocks(blocks);
    }
}

struct LocalizeCtx<'a> {
    store: &'a SessionStore,
    session_id: &'a str,
    /// Canonical `<attachments>/<session_id>`, created on first use.
    session_dir: Option<PathBuf>,
    session_dir_failed: bool,
}

impl LocalizeCtx<'_> {
    fn localize_blocks(&mut self, blocks: &mut [ContentBlock]) {
        for block in blocks {
            match block {
                ContentBlock::Image(img) => {
                    let filename = img.filename.clone().unwrap_or_else(|| "image".to_string());
                    let inline = (!img.data_base64.trim().is_empty())
                        .then_some(InlinePayload::Base64(img.data_base64.as_str()));
                    let localized =
                        self.localize_one(&img.id, &filename, img.source_path.take(), inline);
                    img.source_path = localized.map(|(path, _)| path);
                }
                ContentBlock::File(file) => {
                    let inline = file
                        .data_base64
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .map(InlinePayload::Base64)
                        .or_else(|| file.text_content.as_deref().map(InlinePayload::Text));
                    let localized = self.localize_one(
                        &file.id,
                        &file.filename,
                        file.source_path.take(),
                        inline,
                    );
                    if let Some((path, len)) = localized {
                        file.source_path = Some(path);
                        file.size_bytes = len;
                    }
                }
                ContentBlock::ToolResult(tr) => self.localize_blocks(&mut tr.content),
                _ => {}
            }
        }
    }

    fn session_dir(&mut self) -> Option<PathBuf> {
        if self.session_dir_failed {
            return None;
        }
        if self.session_dir.is_none() {
            self.session_dir = self.create_session_dir();
            self.session_dir_failed = self.session_dir.is_none();
        }
        self.session_dir.clone()
    }

    fn create_session_dir(&self) -> Option<PathBuf> {
        let root = self.store.attachments_dir();
        let dir = self.store.session_attachments_dir(self.session_id);
        std::fs::create_dir_all(&dir).ok()?;
        let canonical_root = std::fs::canonicalize(&root).ok()?;
        let canonical_dir = std::fs::canonicalize(&dir).ok()?;
        (canonical_dir.parent() == Some(canonical_root.as_path())).then_some(canonical_dir)
    }

    /// Returns the localized path and file length, or `None` when the block ends up without
    /// a usable on-disk copy.
    fn localize_one(
        &mut self,
        id: &str,
        filename: &str,
        source_path: Option<PathBuf>,
        inline: Option<InlinePayload<'_>>,
    ) -> Option<(PathBuf, u64)> {
        let root = self.store.attachments_dir();
        if let Some(candidate) = source_path {
            match AttachmentRef::resolve(&root, &candidate) {
                Some(r) if r.is_owned_by_session(self.session_id) => {
                    let len = std::fs::metadata(r.path()).ok()?.len();
                    return Some((r.path().to_path_buf(), len));
                }
                Some(r) => {
                    if let Some(copied) = self.copy_in(id, filename, r.path()) {
                        return Some(copied);
                    }
                }
                None => {
                    tracing::debug!(
                        session_id = %self.session_id,
                        attachment_id = %id,
                        "dropping untrusted attachment source_path"
                    );
                }
            }
        }

        let bytes = match inline? {
            InlinePayload::Base64(b64) => match decode_inline_base64(b64, MAX_ATTACHMENT_BYTES) {
                Ok(b) => b,
                Err(err) => {
                    tracing::warn!(
                        session_id = %self.session_id,
                        attachment_id = %id,
                        error = %err,
                        "skipping inline attachment materialization"
                    );
                    return None;
                }
            },
            InlinePayload::Text(text) => text.as_bytes().to_vec(),
        };
        self.write_in(id, filename, |tmp| std::fs::write(tmp, &bytes))
    }

    fn copy_in(&mut self, id: &str, filename: &str, src: &Path) -> Option<(PathBuf, u64)> {
        self.write_in(id, filename, |tmp| std::fs::copy(src, tmp).map(|_| ()))
    }

    /// Writes `<session_dir>/<id>-<filename>` atomically (temp file + rename) unless a regular
    /// file with that name already exists, which is then reused.
    fn write_in(
        &mut self,
        id: &str,
        filename: &str,
        write: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> Option<(PathBuf, u64)> {
        if !is_valid_attachment_id(id) {
            return None;
        }
        let dir = self.session_dir()?;
        let target = dir.join(stored_attachment_name(id, filename));
        if target.parent() != Some(dir.as_path()) {
            return None;
        }
        if let Ok(meta) = std::fs::symlink_metadata(&target) {
            return meta
                .file_type()
                .is_file()
                .then(|| (target.clone(), meta.len()));
        }
        let tmp = dir.join(format!(".tmp-{id}-{}", horsie_core::new_id()));
        let result = write(&tmp).and_then(|()| std::fs::rename(&tmp, &target));
        if let Err(err) = result {
            let _ = std::fs::remove_file(&tmp);
            tracing::warn!(
                session_id = %self.session_id,
                attachment_id = %id,
                error = %err,
                "failed to store session attachment"
            );
            return None;
        }
        let len = std::fs::metadata(&target).ok()?.len();
        Some((target, len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use horsie_core::{FileAttachment, ImageAttachment, ToolResult};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("horsie-loc-{tag}-{}", horsie_core::new_id()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn file_block(id: &str, name: &str, path: Option<PathBuf>, text: Option<&str>) -> ContentBlock {
        ContentBlock::File(FileAttachment {
            id: id.into(),
            filename: name.into(),
            media_type: "text/plain".into(),
            size_bytes: 999,
            source_path: path,
            text_content: text.map(str::to_string),
            data_base64: None,
        })
    }

    fn source_path(block: &ContentBlock) -> Option<PathBuf> {
        match block {
            ContentBlock::Image(i) => i.source_path.clone(),
            ContentBlock::File(f) => f.source_path.clone(),
            _ => None,
        }
    }

    // A-6: a client-supplied path outside the attachments tree is never stat'ed or read; it
    // is dropped, and the inline payload is written into the session's own directory instead.
    #[test]
    fn untrusted_source_path_is_dropped_and_inline_data_materialized() {
        let dir = TempDir::new("untrusted");
        let store = SessionStore::open(&dir.0).unwrap();
        let secret = dir.0.join("secret.txt");
        std::fs::write(&secret, b"top secret").unwrap();

        let mut blocks = vec![
            file_block("f1", "notes.txt", Some(secret.clone()), Some("hello")),
            file_block("f2", "gone.txt", Some(secret.clone()), None),
            ContentBlock::Image(ImageAttachment {
                id: "i1".into(),
                media_type: "image/png".into(),
                data_base64: "aGk=".into(),
                filename: Some("pasted-1234.png".into()),
                source_path: Some(PathBuf::from("/Users/someone/Desktop/pasted.png")),
            }),
        ];
        store.localize_attachments("sess-a", &mut blocks);

        let session_dir = std::fs::canonicalize(store.session_attachments_dir("sess-a")).unwrap();
        let f1 = source_path(&blocks[0]).expect("materialized from text_content");
        assert_eq!(f1, session_dir.join("f1-notes.txt"));
        assert_eq!(std::fs::read(&f1).unwrap(), b"hello");
        let ContentBlock::File(f) = &blocks[0] else { unreachable!() };
        assert_eq!(f.size_bytes, 5);

        assert_eq!(source_path(&blocks[1]), None, "no inline data -> path dropped");
        assert!(!session_dir.join("f2-gone.txt").exists());

        let i1 = source_path(&blocks[2]).expect("materialized from base64");
        assert_eq!(i1, session_dir.join("i1-pasted-1234.png"));
        assert_eq!(std::fs::read(&i1).unwrap(), b"hi");
        // The secret itself was never copied anywhere.
        assert_eq!(std::fs::read(&secret).unwrap(), b"top secret");
    }

    // A-2: Comms uploads delivered to a bot session are copied into that session's directory.
    #[test]
    fn comms_and_foreign_session_attachments_are_copied_into_session_dir() {
        let dir = TempDir::new("copy");
        let store = SessionStore::open(&dir.0).unwrap();
        let comms_dir = store.comms_attachments_dir();
        std::fs::create_dir_all(&comms_dir).unwrap();
        let comms_file = comms_dir.join("c1-report.txt");
        std::fs::write(&comms_file, b"comms bytes").unwrap();
        let other_dir = store.session_attachments_dir("sess-other");
        std::fs::create_dir_all(&other_dir).unwrap();
        let other_file = other_dir.join("o1-a.txt");
        std::fs::write(&other_file, b"other bytes").unwrap();
        let own_dir = store.session_attachments_dir("sess-bot");
        std::fs::create_dir_all(&own_dir).unwrap();
        let own_file = own_dir.join("own1-b.txt");
        std::fs::write(&own_file, b"own").unwrap();

        let mut blocks = vec![
            file_block("c1", "report.txt", Some(comms_file.clone()), None),
            ContentBlock::ToolResult(ToolResult {
                tool_call_id: "t".into(),
                tool_name: "x".into(),
                content: vec![file_block("o1", "a.txt", Some(other_file.clone()), None)],
                is_error: false,
            }),
            file_block("own1", "b.txt", Some(own_file.clone()), None),
        ];
        store.localize_attachments("sess-bot", &mut blocks);

        let canonical_own = std::fs::canonicalize(&own_dir).unwrap();
        let c1 = source_path(&blocks[0]).unwrap();
        assert_eq!(c1, canonical_own.join("c1-report.txt"));
        assert_eq!(std::fs::read(&c1).unwrap(), b"comms bytes");
        let ContentBlock::ToolResult(tr) = &blocks[1] else { unreachable!() };
        let o1 = source_path(&tr.content[0]).unwrap();
        assert_eq!(o1, canonical_own.join("o1-a.txt"));
        assert_eq!(source_path(&blocks[2]).unwrap(), canonical_own.join("own1-b.txt"));
        // Originals untouched; copies are independent files.
        std::fs::write(&c1, b"edited by bot").unwrap();
        assert_eq!(std::fs::read(&comms_file).unwrap(), b"comms bytes");
    }

    #[test]
    fn unsafe_session_id_strips_paths() {
        let dir = TempDir::new("unsafe");
        let store = SessionStore::open(&dir.0).unwrap();
        let mut blocks = vec![file_block("f1", "n.txt", None, Some("x"))];
        store.localize_attachments("../escape", &mut blocks);
        assert_eq!(source_path(&blocks[0]), None);
        assert!(!dir.0.join("escape").exists());
    }
}
