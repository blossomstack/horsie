//! Bot avatar image validation, magic-byte sniffing, and content-hash versioning.

use crate::error::ServerError;
use ring::digest::{SHA256, digest};
use std::path::Path;

/// Maximum permitted avatar image payload size (2 MiB).
pub const MAX_BOT_AVATAR_BYTES: usize = 2 * 1024 * 1024;

/// Maximum permitted hosted page image asset payload size (5 MiB).
pub const MAX_PAGE_ASSET_BYTES: usize = 5 * 1024 * 1024;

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

/// Computes the full 64-character lowercase hex SHA-256 digest of `bytes`.
pub fn compute_sha256_hex(bytes: &[u8]) -> String {
    let hash = digest(&SHA256, bytes);
    let mut out = String::with_capacity(64);
    for byte in hash.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Computes the 16-character lowercase hex SHA-256 prefix used as `avatar_version` and ETag.
pub fn compute_avatar_version(bytes: &[u8]) -> String {
    let full = compute_sha256_hex(bytes);
    full[..16].to_string()
}

/// Validates raw raster image bytes (non-empty, `<= max_bytes`, PNG/JPEG/WebP magic bytes)
/// and returns `(canonical_mime, sha256_hex)`.
pub fn validate_raster_image_bytes(
    bytes: &[u8],
    max_bytes: usize,
    label: &str,
) -> Result<(&'static str, String), AvatarValidationError> {
    if bytes.is_empty() {
        return Err(AvatarValidationError::BadRequest(format!(
            "{label} payload cannot be empty"
        )));
    }
    if bytes.len() > max_bytes {
        return Err(AvatarValidationError::PayloadTooLarge(format!(
            "{label} image exceeds maximum size of {max_bytes} bytes (got {} bytes)",
            bytes.len()
        )));
    }
    let mime = sniff_avatar_mime(bytes).ok_or_else(|| {
        AvatarValidationError::BadRequest(format!(
            "unsupported {label} image format: only PNG, JPEG, and WebP raster images are allowed"
        ))
    })?;
    let sha256 = compute_sha256_hex(bytes);
    Ok((mime, sha256))
}

/// Reads and validates a local raster image file from disk (resolves relative paths against
/// `base_dir` if provided, canonicalizes path, verifies regular file, checks size before reading,
/// sniffs magic bytes) and returns `(canonical_mime, bytes, sha256_hex)`.
pub fn load_and_validate_raster_image_file(
    raw_path: &str,
    base_dir: Option<&Path>,
    max_bytes: usize,
    field_name: &str,
    label: &str,
) -> Result<(&'static str, Vec<u8>, String), AvatarValidationError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err(AvatarValidationError::BadRequest(format!(
            "{field_name} cannot be empty"
        )));
    }
    let candidate = Path::new(trimmed);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else if let Some(dir) = base_dir {
        dir.join(candidate)
    } else {
        candidate.to_path_buf()
    };
    let canonical = std::fs::canonicalize(&resolved).map_err(|e| {
        AvatarValidationError::BadRequest(format!(
            "{field_name} '{trimmed}' not found or unreadable: {e}"
        ))
    })?;
    let meta = std::fs::metadata(&canonical).map_err(|e| {
        AvatarValidationError::BadRequest(format!(
            "failed to stat {field_name} '{}': {e}",
            canonical.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(AvatarValidationError::BadRequest(format!(
            "{field_name} '{}' must be a regular file",
            canonical.display()
        )));
    }
    if meta.len() > max_bytes as u64 {
        return Err(AvatarValidationError::PayloadTooLarge(format!(
            "{label} file '{}' exceeds maximum size of {max_bytes} bytes (got {} bytes)",
            canonical.display(),
            meta.len()
        )));
    }
    let bytes = std::fs::read(&canonical).map_err(|e| {
        AvatarValidationError::BadRequest(format!(
            "failed to read {label} file '{}': {e}",
            canonical.display()
        ))
    })?;
    let (mime, sha256) = validate_raster_image_bytes(&bytes, max_bytes, label)?;
    Ok((mime, bytes, sha256))
}

/// Validates raw avatar image bytes (non-empty, `<= 2 MiB`, PNG/JPEG/WebP magic bytes) and
/// returns `(canonical_mime, avatar_version)`.
pub fn validate_avatar_bytes(bytes: &[u8]) -> Result<(&'static str, String), AvatarValidationError> {
    let (mime, sha256) = validate_raster_image_bytes(bytes, MAX_BOT_AVATAR_BYTES, "avatar")?;
    Ok((mime, sha256[..16].to_string()))
}

/// Reads and validates a local avatar image file from disk (canonicalizes path, verifies regular
/// file, checks size before reading, sniffs magic bytes).
pub fn load_and_validate_avatar_file(
    raw_path: &str,
) -> Result<(&'static str, Vec<u8>, String), AvatarValidationError> {
    let (mime, bytes, sha256) = load_and_validate_raster_image_file(
        raw_path,
        None,
        MAX_BOT_AVATAR_BYTES,
        "avatar_path",
        "avatar",
    )?;
    Ok((mime, bytes, sha256[..16].to_string()))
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
