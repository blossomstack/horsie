//! Shared attachment primitives used by every surface that stores, serves, or forwards
//! attachments (session uploads, Comms uploads, Comms feed records, runtimes).
//!
//! - [`RasterImageMime`] is the single answer to "may this be rendered inline as an image?".
//!   SVG and other active/vector formats are never raster images.
//! - [`AttachmentRef`] is a `source_path` that has been proven to point at a regular file
//!   stored by Horsie under `<data_dir>/attachments/<owner>/`. Client-supplied paths must go
//!   through [`AttachmentRef::resolve`] before anything touches the filesystem with them.

use base64::Engine as _;
use std::path::{Component, Path, PathBuf};

/// Maximum raw attachment size accepted from clients (50 MiB).
pub const MAX_ATTACHMENT_BYTES: usize = 50 * 1024 * 1024;
/// Cap sanitized filenames in UTF-8 bytes so `{uuid}-{filename}` stays well under POSIX `NAME_MAX` (255).
const MAX_ATTACHMENT_FILENAME_BYTES: usize = 120;
const DEFAULT_ATTACHMENT_FILENAME: &str = "attachment";
/// Name of the attachments sub-directory that holds Comms uploads.
pub const COMMS_ATTACHMENTS_DIR_NAME: &str = "comms";

/// Raster image MIME types that are safe to render inline (`<img>`, `Content-Disposition: inline`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RasterImageMime {
    Png,
    Jpeg,
    Gif,
    Webp,
    Avif,
    Bmp,
    Heic,
    Heif,
}

impl RasterImageMime {
    pub const ALL: [RasterImageMime; 8] = [
        Self::Png,
        Self::Jpeg,
        Self::Gif,
        Self::Webp,
        Self::Avif,
        Self::Bmp,
        Self::Heic,
        Self::Heif,
    ];

    /// Parses a MIME type, ignoring case, surrounding whitespace, and parameters
    /// (`image/PNG; charset=x` → `Png`). `image/jpg` is accepted as an alias of JPEG.
    pub fn parse(mime: &str) -> Option<Self> {
        let essence = mime.split(';').next().unwrap_or("").trim();
        let lower = essence.to_ascii_lowercase();
        Some(match lower.as_str() {
            "image/png" => Self::Png,
            "image/jpeg" | "image/jpg" => Self::Jpeg,
            "image/gif" => Self::Gif,
            "image/webp" => Self::Webp,
            "image/avif" => Self::Avif,
            "image/bmp" => Self::Bmp,
            "image/heic" => Self::Heic,
            "image/heif" => Self::Heif,
            _ => return None,
        })
    }

    /// Detects a raster image from its magic bytes.
    pub fn sniff(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Some(Self::Jpeg)
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some(Self::Gif)
        } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
            Some(Self::Webp)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
            Self::Avif => "image/avif",
            Self::Bmp => "image/bmp",
            Self::Heic => "image/heic",
            Self::Heif => "image/heif",
        }
    }
}

/// `true` when `mime` is a raster image that may be rendered inline. SVG is never one.
pub fn is_raster_image_mime(mime: &str) -> bool {
    RasterImageMime::parse(mime).is_some()
}

/// `true` for ids safe to embed in a stored file name (`[A-Za-z0-9_-]{1,64}`).
pub fn is_valid_attachment_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `true` for a session id that is safe to use as a single path component.
pub fn is_safe_path_component(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', '\0'])
        && !name.contains("..")
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &s[..end]
}

/// Sanitizes an untrusted client-supplied filename for safe storage inside an attachments
/// directory.
pub fn sanitize_attachment_filename(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return DEFAULT_ATTACHMENT_FILENAME.to_string();
    };

    // Strip null bytes and any Unicode/ASCII control characters first.
    let cleaned: String = raw
        .chars()
        .filter(|&c| c != '\0' && !c.is_control())
        .collect();

    // Strip directory components on both POSIX and Windows separators.
    let segment = cleaned
        .split(['/', '\\'])
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .next_back();

    let Some(segment) = segment else {
        return DEFAULT_ATTACHMENT_FILENAME.to_string();
    };

    // Collapse any remaining `..` sequences and trim leading/trailing dots and whitespace.
    let mut name = segment.to_string();
    while name.contains("..") {
        name = name.replace("..", ".");
    }
    let name = name
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .to_string();

    if name.is_empty() {
        return DEFAULT_ATTACHMENT_FILENAME.to_string();
    }

    // Cap length at MAX_ATTACHMENT_FILENAME_BYTES UTF-8 bytes, preserving a short extension when possible.
    let capped = if name.len() > MAX_ATTACHMENT_FILENAME_BYTES {
        let ext = name
            .rsplit_once('.')
            .map(|(_, e)| e)
            .filter(|e| !e.is_empty() && e.len() <= 16);
        if let Some(ext) = ext {
            let max_stem_bytes = MAX_ATTACHMENT_FILENAME_BYTES.saturating_sub(ext.len() + 1);
            let stem = truncate_utf8_bytes(&name, max_stem_bytes)
                .trim_end_matches(|c: char| c == '.' || c.is_whitespace());
            if stem.is_empty() {
                format!("{DEFAULT_ATTACHMENT_FILENAME}.{ext}")
            } else {
                format!("{stem}.{ext}")
            }
        } else {
            truncate_utf8_bytes(&name, MAX_ATTACHMENT_FILENAME_BYTES).to_string()
        }
    } else {
        name
    };

    let final_name = capped.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if final_name.is_empty() || final_name == "." || final_name == ".." {
        DEFAULT_ATTACHMENT_FILENAME.to_string()
    } else {
        final_name.to_string()
    }
}

/// On-disk name for attachment `id`: `<id>-<sanitized filename>`. The `<id>-` prefix is what
/// `GET /api/v1/comms/attachments/{id}` looks up inside session directories.
pub fn stored_attachment_name(id: &str, filename: &str) -> String {
    format!("{id}-{}", sanitize_attachment_filename(Some(filename)))
}

/// Why an inline base64 payload could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineDecodeError {
    TooLarge { max_bytes: usize },
    Corrupt(String),
}

impl std::fmt::Display for InlineDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge { max_bytes } => {
                write!(f, "inline attachment exceeds maximum size of {max_bytes} bytes")
            }
            Self::Corrupt(e) => write!(f, "corrupt inline attachment payload: {e}"),
        }
    }
}

impl std::error::Error for InlineDecodeError {}

fn strip_data_uri_base64_prefix(input: &str) -> &str {
    let trimmed = input.trim();
    if trimmed
        .as_bytes()
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"data:"))
        && let Some(comma_idx) = trimmed.find(',')
    {
        let header_bytes = &trimmed.as_bytes()[..comma_idx];
        if header_bytes
            .len()
            .checked_sub(7)
            .and_then(|start| header_bytes.get(start..))
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b";base64"))
        {
            return trimmed[comma_idx + 1..].trim();
        }
    }
    trimmed
}

/// Decodes an inline base64 attachment payload (optionally a `data:…;base64,` URI, with or
/// without padding, whitespace tolerated). Oversized payloads fail before allocating.
pub fn decode_inline_base64(
    encoded: &str,
    max_decoded_bytes: usize,
) -> Result<Vec<u8>, InlineDecodeError> {
    let raw = strip_data_uri_base64_prefix(encoded);
    let non_ws_len = raw.bytes().filter(|b| !b.is_ascii_whitespace()).count();
    let max_b64_len = (max_decoded_bytes / 3 + 2) * 4;
    if non_ws_len > max_b64_len {
        return Err(InlineDecodeError::TooLarge {
            max_bytes: max_decoded_bytes,
        });
    }

    let cleaned: std::borrow::Cow<'_, [u8]> = if non_ws_len != raw.len() {
        let mut buf = Vec::with_capacity(non_ws_len);
        buf.extend(raw.bytes().filter(|b| !b.is_ascii_whitespace()));
        std::borrow::Cow::Owned(buf)
    } else {
        std::borrow::Cow::Borrowed(raw.as_bytes())
    };

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_ref())
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(cleaned.as_ref()))
        .map_err(|e| InlineDecodeError::Corrupt(e.to_string()))?;

    if bytes.len() > max_decoded_bytes {
        return Err(InlineDecodeError::TooLarge {
            max_bytes: max_decoded_bytes,
        });
    }
    Ok(bytes)
}

/// Which attachments sub-directory owns an [`AttachmentRef`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentOwner {
    /// `<attachments>/<session_id>/…`
    Session(String),
    /// `<attachments>/comms/…`
    Comms,
}

/// A `source_path` proven to name a regular file at `<attachments>/<owner>/<file>`, with every
/// symlink resolved. Construct it only via [`AttachmentRef::resolve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentRef {
    path: PathBuf,
    owner: AttachmentOwner,
}

impl AttachmentRef {
    /// Validates an untrusted `candidate` path against `attachments_root`.
    ///
    /// The candidate is checked *lexically* first (absolute, no `.`/`..` components, exactly
    /// `<root>/<owner>/<file>`), so paths outside the attachments tree are rejected without
    /// any filesystem access — no existence/size oracle. Only then is it canonicalized to
    /// rule out symlink escapes, and it must be a regular file.
    pub fn resolve(attachments_root: &Path, candidate: &Path) -> Option<Self> {
        if !candidate.is_absolute() || !attachments_root.is_absolute() {
            return None;
        }
        if candidate
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        {
            return None;
        }
        let canonical_root = std::fs::canonicalize(attachments_root).ok();
        let lexical_rest = candidate.strip_prefix(attachments_root).ok().or_else(|| {
            canonical_root
                .as_deref()
                .and_then(|root| candidate.strip_prefix(root).ok())
        })?;
        let parts: Vec<&str> = lexical_rest
            .components()
            .map(|c| match c {
                Component::Normal(s) => s.to_str(),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        let [owner_name, file_name] = parts.as_slice() else {
            return None;
        };
        if !is_safe_path_component(owner_name) || !is_safe_path_component(file_name) {
            return None;
        }
        // Dot-files are temp files / metadata sidecars, never attachments.
        if file_name.starts_with('.') || file_name.ends_with(".meta.json") {
            return None;
        }

        let canonical_root = canonical_root?;
        let canonical = std::fs::canonicalize(candidate).ok()?;
        let canonical_owner_dir = canonical_root.join(owner_name);
        if canonical.parent() != Some(canonical_owner_dir.as_path())
            || !canonical.starts_with(&canonical_root)
        {
            return None;
        }
        if !std::fs::metadata(&canonical).ok()?.is_file() {
            return None;
        }
        let owner = if *owner_name == COMMS_ATTACHMENTS_DIR_NAME {
            AttachmentOwner::Comms
        } else {
            AttachmentOwner::Session((*owner_name).to_string())
        };
        Some(Self {
            path: canonical,
            owner,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn owner(&self) -> &AttachmentOwner {
        &self.owner
    }

    /// `true` when this file already lives in `session_id`'s own attachments directory.
    pub fn is_owned_by_session(&self, session_id: &str) -> bool {
        matches!(&self.owner, AttachmentOwner::Session(s) if s == session_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("horsie-att-{tag}-{}", crate::new_id()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn raster_image_mime_parses_rasters_and_rejects_svg() {
        assert_eq!(RasterImageMime::parse("image/png"), Some(RasterImageMime::Png));
        assert_eq!(
            RasterImageMime::parse(" Image/JPEG; q=1"),
            Some(RasterImageMime::Jpeg)
        );
        assert_eq!(RasterImageMime::parse("image/jpg"), Some(RasterImageMime::Jpeg));
        for m in RasterImageMime::ALL {
            assert_eq!(RasterImageMime::parse(m.as_str()), Some(m));
        }
        assert!(!is_raster_image_mime("image/svg+xml"));
        assert!(!is_raster_image_mime("IMAGE/SVG+XML"));
        assert!(!is_raster_image_mime("image/x-icon"));
        assert!(!is_raster_image_mime("text/html"));
        assert!(!is_raster_image_mime(""));
        assert_eq!(
            RasterImageMime::sniff(b"\x89PNG\r\n\x1a\nrest"),
            Some(RasterImageMime::Png)
        );
        assert_eq!(RasterImageMime::sniff(b"<svg"), None);
    }

    #[test]
    fn decode_inline_base64_handles_data_uri_and_limits() {
        assert_eq!(decode_inline_base64("aGk=", 10).unwrap(), b"hi");
        assert_eq!(decode_inline_base64("aGk", 10).unwrap(), b"hi");
        assert_eq!(
            decode_inline_base64("data:image/png;base64, aG k=", 10).unwrap(),
            b"hi"
        );
        assert!(matches!(
            decode_inline_base64("aGVsbG8gd29ybGQ=", 4),
            Err(InlineDecodeError::TooLarge { .. })
        ));
        assert!(matches!(
            decode_inline_base64("!!!", 10),
            Err(InlineDecodeError::Corrupt(_))
        ));
    }

    #[test]
    fn attachment_ref_rejects_paths_outside_attachments_without_touching_them() {
        let tmp = TempDir::new("ref-outside");
        let root = tmp.0.join("attachments");
        std::fs::create_dir_all(root.join("sess-1")).unwrap();
        let secret = tmp.0.join("secret.txt");
        std::fs::write(&secret, b"top secret").unwrap();

        // Existing file outside the attachments tree: rejected exactly like a missing one.
        assert_eq!(AttachmentRef::resolve(&root, &secret), None);
        assert_eq!(AttachmentRef::resolve(&root, Path::new("/etc/passwd")), None);
        assert_eq!(
            AttachmentRef::resolve(&root, &tmp.0.join("does-not-exist")),
            None
        );
        // Relative paths and traversal components.
        assert_eq!(AttachmentRef::resolve(&root, Path::new("secret.txt")), None);
        assert_eq!(
            AttachmentRef::resolve(&root, &root.join("sess-1").join("..").join("..").join("secret.txt")),
            None
        );
        // Root-level files (legacy desktop pastes) and nested paths are not attachments.
        std::fs::write(root.join("pasted-1234abcd.png"), b"png").unwrap();
        assert_eq!(
            AttachmentRef::resolve(&root, &root.join("pasted-1234abcd.png")),
            None
        );
        std::fs::create_dir_all(root.join("sess-1").join("nested")).unwrap();
        std::fs::write(root.join("sess-1").join("nested").join("a.txt"), b"a").unwrap();
        assert_eq!(
            AttachmentRef::resolve(&root, &root.join("sess-1").join("nested").join("a.txt")),
            None
        );
        // Directories and metadata sidecars are rejected.
        assert_eq!(AttachmentRef::resolve(&root, &root.join("sess-1")), None);
        std::fs::create_dir_all(root.join("comms")).unwrap();
        std::fs::write(root.join("comms").join("x.meta.json"), b"{}").unwrap();
        assert_eq!(
            AttachmentRef::resolve(&root, &root.join("comms").join("x.meta.json")),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn attachment_ref_rejects_symlink_escapes() {
        let tmp = TempDir::new("ref-symlink");
        let root = tmp.0.join("attachments");
        std::fs::create_dir_all(root.join("sess-1")).unwrap();
        let secret = tmp.0.join("secret.txt");
        std::fs::write(&secret, b"top secret").unwrap();
        let link = root.join("sess-1").join("id-link.txt");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        assert_eq!(AttachmentRef::resolve(&root, &link), None);

        // A symlinked owner directory pointing outside the tree is rejected too.
        let outside_dir = tmp.0.join("outside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("f.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(&outside_dir, root.join("evil")).unwrap();
        assert_eq!(
            AttachmentRef::resolve(&root, &root.join("evil").join("f.txt")),
            None
        );
    }

    #[test]
    fn attachment_ref_accepts_session_and_comms_files() {
        let tmp = TempDir::new("ref-ok");
        let root = tmp.0.join("attachments");
        std::fs::create_dir_all(root.join("sess-1")).unwrap();
        std::fs::create_dir_all(root.join("comms")).unwrap();
        let sess_file = root.join("sess-1").join("abc-notes.txt");
        std::fs::write(&sess_file, b"n").unwrap();
        let comms_file = root.join("comms").join("def-photo.png");
        std::fs::write(&comms_file, b"p").unwrap();

        let r = AttachmentRef::resolve(&root, &sess_file).expect("session file");
        assert!(r.is_owned_by_session("sess-1"));
        assert!(!r.is_owned_by_session("sess-2"));
        assert_eq!(r.path(), std::fs::canonicalize(&sess_file).unwrap());

        let c = AttachmentRef::resolve(&root, &comms_file).expect("comms file");
        assert_eq!(c.owner(), &AttachmentOwner::Comms);

        // Canonical spelling of the root (e.g. /private/var on macOS) is accepted as well.
        let canonical = std::fs::canonicalize(&comms_file).unwrap();
        assert!(AttachmentRef::resolve(&root, &canonical).is_some());
    }

    #[test]
    fn sanitize_and_stored_name() {
        assert_eq!(sanitize_attachment_filename(Some("../../etc/passwd")), "passwd");
        assert_eq!(stored_attachment_name("id1", "a/b.png"), "id1-b.png");
        assert!(is_valid_attachment_id("550E8400-e29b_1"));
        assert!(!is_valid_attachment_id("../x"));
        assert!(!is_valid_attachment_id(""));
    }
}
