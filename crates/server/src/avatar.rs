//! Bot avatar image validation, magic-byte sniffing, and content-hash versioning.

use crate::error::ServerError;
use ring::digest::{SHA256, digest};
use std::path::Path;

/// Maximum permitted avatar image payload size (2 MiB).
pub const MAX_BOT_AVATAR_BYTES: usize = 2 * 1024 * 1024;

/// Axum body limit for avatar uploads — slightly larger than [`MAX_BOT_AVATAR_BYTES`] so the
/// handler can return a structured JSON `413 Payload Too Large` error instead of a plain text
/// body-limit error, while still capping runaway uploads.
pub const MAX_BOT_AVATAR_HTTP_BODY_BYTES: usize = MAX_BOT_AVATAR_BYTES + 256 * 1024;

/// Error returned when validating a bot avatar payload or file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AvatarValidationError {
    BadRequest(String),
    PayloadTooLarge(String),
}

impl AvatarValidationError {
    pub fn message(&self) -> &str {
        match self {
            Self::BadRequest(msg) | Self::PayloadTooLarge(msg) => msg,
        }
    }
}

impl From<AvatarValidationError> for ServerError {
    fn from(err: AvatarValidationError) -> Self {
        match err {
            AvatarValidationError::BadRequest(msg) => ServerError::bad_request(msg),
            AvatarValidationError::PayloadTooLarge(msg) => ServerError::payload_too_large(msg),
        }
    }
}

/// Sniffs safe raster image formats solely from magic bytes (ignoring caller-supplied
/// `Content-Type` or file extension). Only PNG, JPEG, and WebP are permitted.
pub fn sniff_avatar_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// Computes the 16-character lowercase hex SHA-256 prefix used as `avatar_version` and ETag.
pub fn compute_avatar_version(bytes: &[u8]) -> String {
    let hash = digest(&SHA256, bytes);
    let mut out = String::with_capacity(16);
    for byte in &hash.as_ref()[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Validates raw avatar image bytes (non-empty, `<= 2 MiB`, PNG/JPEG/WebP magic bytes) and
/// returns `(canonical_mime, avatar_version)`.
pub fn validate_avatar_bytes(bytes: &[u8]) -> Result<(&'static str, String), AvatarValidationError> {
    if bytes.is_empty() {
        return Err(AvatarValidationError::BadRequest(
            "avatar payload cannot be empty".to_string(),
        ));
    }
    if bytes.len() > MAX_BOT_AVATAR_BYTES {
        return Err(AvatarValidationError::PayloadTooLarge(format!(
            "avatar image exceeds maximum size of {} bytes (got {} bytes)",
            MAX_BOT_AVATAR_BYTES,
            bytes.len()
        )));
    }
    let mime = sniff_avatar_mime(bytes).ok_or_else(|| {
        AvatarValidationError::BadRequest(
            "unsupported avatar image format: only PNG, JPEG, and WebP raster images are allowed"
                .to_string(),
        )
    })?;
    let version = compute_avatar_version(bytes);
    Ok((mime, version))
}

/// Reads and validates a local avatar image file from disk (canonicalizes path, verifies regular
/// file, checks size before reading, sniffs magic bytes).
pub fn load_and_validate_avatar_file(
    raw_path: &str,
) -> Result<(&'static str, Vec<u8>, String), AvatarValidationError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err(AvatarValidationError::BadRequest(
            "avatar_path cannot be empty".to_string(),
        ));
    }
    let canonical = std::fs::canonicalize(Path::new(trimmed)).map_err(|e| {
        AvatarValidationError::BadRequest(format!("avatar_path '{trimmed}' not found or unreadable: {e}"))
    })?;
    let meta = std::fs::metadata(&canonical).map_err(|e| {
        AvatarValidationError::BadRequest(format!("failed to stat avatar_path '{}': {e}", canonical.display()))
    })?;
    if !meta.is_file() {
        return Err(AvatarValidationError::BadRequest(format!(
            "avatar_path '{}' must be a regular file",
            canonical.display()
        )));
    }
    if meta.len() > MAX_BOT_AVATAR_BYTES as u64 {
        return Err(AvatarValidationError::PayloadTooLarge(format!(
            "avatar file '{}' exceeds maximum size of {} bytes (got {} bytes)",
            canonical.display(),
            MAX_BOT_AVATAR_BYTES,
            meta.len()
        )));
    }
    let bytes = std::fs::read(&canonical).map_err(|e| {
        AvatarValidationError::BadRequest(format!("failed to read avatar file '{}': {e}", canonical.display()))
    })?;
    let (mime, version) = validate_avatar_bytes(&bytes)?;
    Ok((mime, bytes, version))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_png_jpeg_webp_and_rejects_svg_html_arbitrary() {
        assert_eq!(
            sniff_avatar_mime(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"),
            Some("image/png")
        );
        assert_eq!(
            sniff_avatar_mime(b"\xFF\xD8\xFF\xE0\x00\x10JFIF"),
            Some("image/jpeg")
        );
        assert_eq!(
            sniff_avatar_mime(b"RIFF\x24\x00\x00\x00WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(sniff_avatar_mime(b"<svg xmlns='http://www.w3.org/2000/svg'></svg>"), None);
        assert_eq!(sniff_avatar_mime(b"<html><body>hi</body></html>"), None);
        assert_eq!(sniff_avatar_mime(b"GIF89a\x01\x00\x01\x00"), None);
        assert_eq!(sniff_avatar_mime(b""), None);
    }

    #[test]
    fn version_is_16_lowercase_hex_chars_of_sha256() {
        let v = compute_avatar_version(b"\x89PNG\r\n\x1a\n");
        assert_eq!(v.len(), 16);
        assert!(v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    }

    #[test]
    fn validates_size_and_format() {
        let mut oversized = vec![0u8; MAX_BOT_AVATAR_BYTES + 1];
        oversized[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        assert!(matches!(
            validate_avatar_bytes(&oversized),
            Err(AvatarValidationError::PayloadTooLarge(_))
        ));

        assert!(matches!(
            validate_avatar_bytes(b"<svg></svg>"),
            Err(AvatarValidationError::BadRequest(_))
        ));
    }
}
