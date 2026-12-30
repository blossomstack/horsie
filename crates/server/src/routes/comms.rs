use crate::comms_router::{
    CommsRouterTarget, RoutingConfidence, build_routing_request, comms_auto_route_enabled,
};
use crate::convert::{
    to_api_comms_attachment, to_api_comms_feed_item, to_api_comms_feed_item_with_avatar,
    to_api_inter_space_message,
};
use crate::error::{ApiResult, ServerError};
use crate::routes::sessions::{MAX_ATTACHMENT_UPLOAD_BYTES, sanitize_attachment_filename};
use crate::runtime::ServerState;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path as StdPath;
use std::sync::Arc;
use horsie_api::comms::{
    CommsFeedResponse, CommsSendDelivery, InterSpaceMessageListResponse, SendCommsMessageRequest,
    SendCommsMessageResponse, UploadCommsAttachmentResponse,
};
use horsie_core::{ContentBlock, FileAttachment, ImageAttachment, SpaceMeta, guess_media_type};
use horsie_extensions::{
    CommsAttachmentRecord, CommsFeedItemRecord, DEFAULT_COMMS_LIST_LIMIT, ROOT_SPACE_ID,
};

const DEFAULT_COMMS_MEDIA_TYPE: &str = "application/octet-stream";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CommsAttachmentMeta {
    id: String,
    filename: String,
    stored_name: String,
    mime_type: String,
    size_bytes: i64,
    is_image: bool,
}

pub(crate) fn is_valid_attachment_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn parse_comms_media_type(headers: &HeaderMap, filename: &str) -> String {
    let raw = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    match raw {
        Some(ref mt) if mt != DEFAULT_COMMS_MEDIA_TYPE => mt.clone(),
        _ => {
            let guessed = guess_media_type(StdPath::new(filename));
            if guessed.is_empty() {
                DEFAULT_COMMS_MEDIA_TYPE.to_string()
            } else {
                guessed.to_ascii_lowercase()
            }
        }
    }
}

fn is_safe_raster_image_mime(mime_type: &str) -> bool {
    matches!(
        mime_type,
        "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "image/avif"
            | "image/bmp"
            | "image/heic"
            | "image/heif"
    )
}

fn content_disposition_value(filename: &str, mime_type: &str) -> String {
    let safe: String = filename
        .chars()
        .filter(|&c| c != '\0' && c != '\r' && c != '\n')
        .map(|c| match c {
            '"' | '\\' => '_',
            _ => c,
        })
        .collect();
    let disp = if is_safe_raster_image_mime(mime_type) {
        "inline"
    } else {
        "attachment"
    };
    format!("{disp}; filename=\"{safe}\"")
}

/// Uploads a raw attachment for Comms group chat (`POST /api/v1/comms/attachments`).
pub async fn upload_comms_attachment(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<UploadCommsAttachmentResponse>)> {
    if body.is_empty() {
        return Err(ServerError::bad_request("attachment body cannot be empty"));
    }

    let raw_filename = headers.get("x-filename").and_then(|v| v.to_str().ok());
    let filename = sanitize_attachment_filename(raw_filename);
    let mime_type = parse_comms_media_type(&headers, &filename);
    let is_image = is_safe_raster_image_mime(&mime_type);

    let comms_dir = state.store.comms_attachments_dir();
    tokio::fs::create_dir_all(&comms_dir)
        .await
        .map_err(|e| ServerError::internal(format!("failed to create comms attachments dir: {e}")))?;
    let canonical_dir = tokio::fs::canonicalize(&comms_dir).await.map_err(|e| {
        ServerError::internal(format!("failed to canonicalize comms attachments dir: {e}"))
    })?;

    let id = horsie_core::new_id();
    let stored_name = format!("{id}-{filename}");
    let target_path = canonical_dir.join(&stored_name);
    let meta_path = canonical_dir.join(format!("{id}.meta.json"));

    if target_path.parent() != Some(canonical_dir.as_path())
        || !target_path.starts_with(&canonical_dir)
        || meta_path.parent() != Some(canonical_dir.as_path())
        || !meta_path.starts_with(&canonical_dir)
    {
        return Err(ServerError::bad_request("invalid attachment filename"));
    }

    tokio::fs::write(&target_path, &body)
        .await
        .map_err(|e| ServerError::internal(format!("failed to write attachment: {e}")))?;

    let size_bytes = body.len() as i64;
    let meta = CommsAttachmentMeta {
        id: id.clone(),
        filename: filename.clone(),
        stored_name,
        mime_type: mime_type.clone(),
        size_bytes,
        is_image,
    };
    let meta_bytes = serde_json::to_vec(&meta).map_err(|e| {
        ServerError::internal(format!("failed to serialize attachment metadata: {e}"))
    })?;
    if let Err(e) = tokio::fs::write(&meta_path, &meta_bytes).await {
        let _ = tokio::fs::remove_file(&target_path).await;
        return Err(ServerError::internal(format!(
            "failed to write attachment metadata: {e}"
        )));
    }

    let record = CommsAttachmentRecord {
        id: id.clone(),
        filename,
        mime_type,
        size_bytes,
        url: format!("/api/v1/comms/attachments/{id}"),
        is_image,
    };

    Ok((
        StatusCode::CREATED,
        Json(UploadCommsAttachmentResponse::new(to_api_comms_attachment(
            &record,
        ))),
    ))
}

fn infer_safe_mime_type(bytes: &[u8], filename: &str) -> String {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png".to_string();
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return "image/jpeg".to_string();
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "image/gif".to_string();
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp".to_string();
    }
    let guessed = guess_media_type(StdPath::new(filename));
    if guessed.is_empty() {
        DEFAULT_COMMS_MEDIA_TYPE.to_string()
    } else {
        guessed.to_ascii_lowercase()
    }
}

async fn load_attachment_from_comms_dir(
    state: &ServerState,
    id: &str,
) -> ApiResult<(CommsAttachmentMeta, std::path::PathBuf, Vec<u8>)> {
    let comms_dir = state.store.comms_attachments_dir();
    let canonical_dir = tokio::fs::canonicalize(&comms_dir).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ServerError::not_found(format!("attachment not found: {id}"))
        } else {
            ServerError::internal(format!("failed to access comms attachments dir: {e}"))
        }
    })?;

    let meta_path = canonical_dir.join(format!("{id}.meta.json"));
    if meta_path.parent() != Some(canonical_dir.as_path()) || !meta_path.starts_with(&canonical_dir) {
        return Err(ServerError::bad_request("invalid attachment id"));
    }

    let meta_bytes = tokio::fs::read(&meta_path).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ServerError::not_found(format!("attachment not found: {id}"))
        } else {
            ServerError::internal(format!("failed to read attachment metadata: {e}"))
        }
    })?;
    let meta: CommsAttachmentMeta = serde_json::from_slice(&meta_bytes)
        .map_err(|e| ServerError::internal(format!("corrupt attachment metadata: {e}")))?;

    let file_path = canonical_dir.join(&meta.stored_name);
    if file_path.parent() != Some(canonical_dir.as_path()) || !file_path.starts_with(&canonical_dir) {
        return Err(ServerError::bad_request("invalid attachment path"));
    }
    let canonical_file_path = tokio::fs::canonicalize(&file_path).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ServerError::not_found(format!("attachment file not found: {id}"))
        } else {
            ServerError::internal(format!("failed to canonicalize attachment file: {e}"))
        }
    })?;
    if canonical_file_path.parent() != Some(canonical_dir.as_path())
        || !canonical_file_path.starts_with(&canonical_dir)
    {
        return Err(ServerError::bad_request("invalid attachment path"));
    }

    let bytes = tokio::fs::read(&canonical_file_path).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ServerError::not_found(format!("attachment file not found: {id}"))
        } else {
            ServerError::internal(format!("failed to read attachment file: {e}"))
        }
    })?;

    Ok((meta, canonical_file_path, bytes))
}

async fn load_session_attachment_fallback(
    state: &ServerState,
    id: &str,
) -> ApiResult<(CommsAttachmentMeta, std::path::PathBuf, Vec<u8>)> {
    let attachments_dir = state.store.attachments_dir();
    let canonical_root = tokio::fs::canonicalize(&attachments_dir).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ServerError::not_found(format!("attachment not found: {id}"))
        } else {
            ServerError::internal(format!("failed to access attachments dir: {e}"))
        }
    })?;

    let prefix_dash = format!("{id}-");
    let prefix_dot = format!("{id}.");
    let meta_name = format!("{id}.meta.json");

    let mut root_entries = tokio::fs::read_dir(&canonical_root)
        .await
        .map_err(|e| ServerError::internal(format!("failed to read attachments dir: {e}")))?;

    while let Some(dir_entry) = root_entries
        .next_entry()
        .await
        .map_err(|e| ServerError::internal(format!("failed to iterate attachments dir: {e}")))?
    {
        if dir_entry.file_name() == "comms" {
            continue;
        }
        let dir_type = match dir_entry.file_type().await {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if dir_type.is_symlink() || !dir_type.is_dir() {
            continue;
        }
        let canonical_session_dir = match tokio::fs::canonicalize(dir_entry.path()).await {
            Ok(p) => p,
            Err(_) => continue,
        };
        if canonical_session_dir.parent() != Some(canonical_root.as_path())
            || !canonical_session_dir.starts_with(&canonical_root)
        {
            continue;
        }

        let mut session_entries = match tokio::fs::read_dir(&canonical_session_dir).await {
            Ok(rd) => rd,
            Err(_) => continue,
        };

        while let Some(file_entry) = session_entries
            .next_entry()
            .await
            .map_err(|e| ServerError::internal(format!("failed to iterate session attachments dir: {e}")))?
        {
            let file_name = file_entry.file_name().to_string_lossy().into_owned();
            if file_name == meta_name {
                continue;
            }
            if file_name != id
                && !file_name.starts_with(&prefix_dash)
                && !file_name.starts_with(&prefix_dot)
            {
                continue;
            }

            let file_path = canonical_session_dir.join(&file_name);
            if file_path.parent() != Some(canonical_session_dir.as_path())
                || !file_path.starts_with(&canonical_root)
            {
                return Err(ServerError::bad_request("invalid attachment path"));
            }
            let canonical_file_path = match tokio::fs::canonicalize(&file_path).await {
                Ok(p) => p,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(ServerError::internal(format!(
                        "failed to canonicalize attachment file: {e}"
                    )));
                }
            };
            if canonical_file_path.parent() != Some(canonical_session_dir.as_path())
                || !canonical_file_path.starts_with(&canonical_root)
            {
                return Err(ServerError::bad_request("invalid attachment path"));
            }

            let fs_meta = match tokio::fs::metadata(&canonical_file_path).await {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(ServerError::internal(format!(
                        "failed to stat attachment file: {e}"
                    )));
                }
            };
            if !fs_meta.is_file() {
                continue;
            }

            let bytes = tokio::fs::read(&canonical_file_path).await.map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    ServerError::not_found(format!("attachment file not found: {id}"))
                } else {
                    ServerError::internal(format!("failed to read attachment file: {e}"))
                }
            })?;

            let mut filename = if let Some(rest) = file_name.strip_prefix(&prefix_dash) {
                sanitize_attachment_filename(Some(rest))
            } else {
                sanitize_attachment_filename(Some(&file_name))
            };
            let mut mime_type = infer_safe_mime_type(&bytes, &filename);

            let meta_path = canonical_session_dir.join(&meta_name);
            if meta_path.parent() == Some(canonical_session_dir.as_path())
                && meta_path.starts_with(&canonical_root)
            {
                if let Ok(canonical_meta_path) = tokio::fs::canonicalize(&meta_path).await {
                    if canonical_meta_path.parent() == Some(canonical_session_dir.as_path())
                        && canonical_meta_path.starts_with(&canonical_root)
                    {
                        if let Ok(meta_bytes) = tokio::fs::read(&canonical_meta_path).await {
                            if let Ok(parsed) =
                                serde_json::from_slice::<CommsAttachmentMeta>(&meta_bytes)
                            {
                                let meta_filename =
                                    sanitize_attachment_filename(Some(&parsed.filename));
                                if !meta_filename.is_empty() {
                                    filename = meta_filename;
                                }
                                let trimmed_mime = parsed.mime_type.trim().to_ascii_lowercase();
                                if !trimmed_mime.is_empty() {
                                    mime_type = trimmed_mime;
                                }
                            }
                        }
                    }
                }
            }

            let is_image = is_safe_raster_image_mime(&mime_type);
            let meta = CommsAttachmentMeta {
                id: id.to_string(),
                filename,
                stored_name: file_name,
                mime_type,
                size_bytes: bytes.len() as i64,
                is_image,
            };
            return Ok((meta, canonical_file_path, bytes));
        }
    }

    Err(ServerError::not_found(format!("attachment not found: {id}")))
}

async fn load_comms_attachment_from_disk(
    state: &ServerState,
    id: &str,
) -> ApiResult<(CommsAttachmentMeta, std::path::PathBuf, Vec<u8>)> {
    if !is_valid_attachment_id(id) {
        return Err(ServerError::bad_request("invalid attachment id"));
    }

    load_attachment_from_comms_dir(state, id).await
}

fn strip_data_uri_base64_prefix(input: &str) -> &str {
    let trimmed = input.trim();
    if trimmed
        .as_bytes()
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"data:"))
    {
        if let Some(comma_idx) = trimmed.find(',') {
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
    }
    trimmed
}

fn decode_inline_base64_with_limit(encoded: &str, max_decoded_bytes: usize) -> ApiResult<Vec<u8>> {
    let raw = strip_data_uri_base64_prefix(encoded);
    // Count non-whitespace bytes before allocating so huge payloads fail fast.
    let non_ws_len = raw
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .count();
    let max_b64_len = (max_decoded_bytes / 3 + 2) * 4;
    if non_ws_len > max_b64_len {
        return Err(ServerError::payload_too_large(format!(
            "inline attachment exceeds maximum size of {max_decoded_bytes} bytes"
        )));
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
        .map_err(|e| ServerError::internal(format!("corrupt inline attachment payload: {e}")))?;

    if bytes.len() > max_decoded_bytes {
        return Err(ServerError::payload_too_large(format!(
            "inline attachment exceeds maximum size of {max_decoded_bytes} bytes"
        )));
    }
    Ok(bytes)
}

pub(crate) fn decode_inline_base64(encoded: &str) -> ApiResult<Vec<u8>> {
    decode_inline_base64_with_limit(encoded, MAX_ATTACHMENT_UPLOAD_BYTES)
}

fn normalize_inline_mime_type(raw_mime: &str, bytes: &[u8], filename: &str) -> String {
    let raw = raw_mime
        .split(';')
        .next()
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();
    let candidate = match raw.as_str() {
        "image/jpg" => "image/jpeg".to_string(),
        _ => raw,
    };
    if !candidate.is_empty()
        && candidate.contains('/')
        && candidate != DEFAULT_COMMS_MEDIA_TYPE
        && axum::http::HeaderValue::from_str(&candidate).is_ok()
    {
        candidate
    } else {
        infer_safe_mime_type(bytes, filename)
    }
}

/// Materializes inline base64 attachments (`ContentBlock::Image` / `ContentBlock::File`) from a
/// live message into `<attachments_dir>/<session_id>/<id>-<filename>` BEFORE broadcasting
/// `CommsFeedItemCreated`, eliminating the SSE-before-JSONL / pending-dequeue race window.
pub(crate) fn persist_inline_session_attachments(
    store: &horsie_extensions::SessionStore,
    session_id: &str,
    msg: &horsie_core::Message,
) {
    if session_id.is_empty()
        || session_id.contains('/')
        || session_id.contains('\\')
        || session_id.contains("..")
        || session_id.contains('\0')
    {
        return;
    }

    let mut items: Vec<(&str, &str, &str)> = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::Image(img) if !img.data_base64.trim().is_empty() => {
                let filename = img.filename.as_deref().unwrap_or("image");
                items.push((img.id.as_str(), filename, img.data_base64.as_str()));
            }
            ContentBlock::File(file) => {
                if let Some(b64) = file
                    .data_base64
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    items.push((file.id.as_str(), file.filename.as_str(), b64));
                }
            }
            _ => {}
        }
    }
    if items.is_empty() {
        return;
    }

    let attachments_root = store.attachments_dir();
    if std::fs::create_dir_all(&attachments_root).is_err() {
        return;
    }
    let Ok(canonical_root) = std::fs::canonicalize(&attachments_root) else {
        return;
    };
    let session_dir = store.session_attachments_dir(session_id);
    if std::fs::create_dir_all(&session_dir).is_err() {
        return;
    }
    let Ok(canonical_session_dir) = std::fs::canonicalize(&session_dir) else {
        return;
    };
    if canonical_session_dir.parent() != Some(canonical_root.as_path())
        || !canonical_session_dir.starts_with(&canonical_root)
    {
        return;
    }

    let comms_dir = store.comms_attachments_dir();
    for (id, raw_filename, data_base64) in items {
        if !is_valid_attachment_id(id) {
            continue;
        }
        // Skip if already stored as a Comms-uploaded attachment.
        if comms_dir.join(format!("{id}.meta.json")).exists() {
            continue;
        }
        let filename = sanitize_attachment_filename(Some(raw_filename));
        let target_path = canonical_session_dir.join(format!("{id}-{filename}"));
        if target_path.parent() != Some(canonical_session_dir.as_path())
            || !target_path.starts_with(&canonical_root)
        {
            continue;
        }
        if target_path.exists() {
            continue;
        }

        let bytes = match decode_inline_base64(data_base64) {
            Ok(b) => b,
            Err(err) => {
                tracing::warn!(
                    session_id = %session_id,
                    attachment_id = %id,
                    error = %err.message,
                    "skipping inline session attachment persistence"
                );
                continue;
            }
        };

        // Atomic write via temp file + rename so concurrent GETs never see partial bytes.
        let tmp_path = canonical_session_dir.join(format!(".tmp-{id}-{}", horsie_core::new_id()));
        if std::fs::write(&tmp_path, &bytes).is_ok() {
            if std::fs::rename(&tmp_path, &target_path).is_err() {
                let _ = std::fs::remove_file(&tmp_path);
            }
        } else {
            let _ = std::fs::remove_file(&tmp_path);
        }
    }
}

async fn load_inline_comms_attachment_fallback(
    state: &ServerState,
    id: &str,
) -> ApiResult<(CommsAttachmentMeta, Vec<u8>)> {
    let store = state.store.clone();
    let id_owned = id.to_string();
    let found = tokio::task::spawn_blocking(move || store.find_comms_inline_attachment(&id_owned))
        .await
        .map_err(|e| ServerError::internal(format!("failed to join inline attachment task: {e}")))?
        .map_err(ServerError::from)?;

    let Some(att) = found else {
        return Err(ServerError::not_found(format!("attachment not found: {id}")));
    };

    let bytes = decode_inline_base64(&att.data_base64)?;
    let filename = sanitize_attachment_filename(Some(&att.filename));
    let mime_type = normalize_inline_mime_type(&att.mime_type, &bytes, &filename);
    let is_image = is_safe_raster_image_mime(&mime_type);
    let meta = CommsAttachmentMeta {
        id: att.id,
        filename,
        stored_name: String::new(),
        mime_type,
        size_bytes: bytes.len() as i64,
        is_image,
    };
    Ok((meta, bytes))
}

/// Serves an uploaded Comms attachment (`GET /api/v1/comms/attachments/{id}`).
pub async fn get_comms_attachment(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let (meta, bytes) = match load_comms_attachment_from_disk(&state, &id).await {
        Ok((meta, _file_path, bytes)) => (meta, bytes),
        Err(err) if err.status == StatusCode::NOT_FOUND => {
            match load_session_attachment_fallback(&state, &id).await {
                Ok((meta, _file_path, bytes)) => (meta, bytes),
                Err(err) if err.status == StatusCode::NOT_FOUND => {
                    load_inline_comms_attachment_fallback(&state, &id).await?
                }
                Err(err) => return Err(err),
            }
        }
        Err(err) => return Err(err),
    };
    let disposition = content_disposition_value(&meta.filename, &meta.mime_type);
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, meta.mime_type),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            (header::CONTENT_DISPOSITION, disposition),
            (header::CACHE_CONTROL, "private, max-age=3600".to_string()),
        ],
        bytes,
    )
        .into_response())
}

#[derive(Debug, Deserialize, Default)]
pub struct ListCommsMessagesQuery {
    pub space_id: Option<String>,
    pub thread_id: Option<String>,
    pub limit: Option<usize>,
}

pub async fn list_comms_messages(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<ListCommsMessagesQuery>,
) -> ApiResult<Json<InterSpaceMessageListResponse>> {
    let space_filter = query
        .space_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let thread_filter = query
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = query.limit.unwrap_or(DEFAULT_COMMS_LIST_LIMIT);

    let records = state
        .store
        .list_inter_space_messages(space_filter, thread_filter, limit)?;

    let spaces: HashMap<String, (String, String)> = state
        .store
        .list_spaces()
        .unwrap_or_default()
        .into_iter()
        .map(|s| {
            let icon = state
                .store
                .get_space_bot(&s.id)
                .ok()
                .flatten()
                .map(|b| b.icon)
                .unwrap_or_default();
            (s.id, (s.name, icon))
        })
        .collect();

    let messages = records
        .iter()
        .map(|r| to_api_inter_space_message(r, &spaces))
        .collect();

    Ok(Json(InterSpaceMessageListResponse::new(messages)))
}

pub async fn list_comms_feed(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<ListCommsMessagesQuery>,
) -> ApiResult<Json<CommsFeedResponse>> {
    let space_filter = query
        .space_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let thread_filter = query
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = query.limit.unwrap_or(DEFAULT_COMMS_LIST_LIMIT);

    let records = state
        .store
        .list_comms_feed(space_filter, thread_filter, limit)?;
    let space_avatar_urls: HashMap<String, String> = state
        .store
        .list_all_bots()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|bot| bot.avatar_url().map(|url| (bot.space_id, url)))
        .collect();
    let items = records
        .iter()
        .map(|record| {
            let sender_avatar_url = if record.sender_type == "bot" {
                record
                    .sender_space_id
                    .as_deref()
                    .and_then(|sid| space_avatar_urls.get(sid))
                    .cloned()
            } else {
                None
            };
            to_api_comms_feed_item_with_avatar(record, sender_avatar_url)
        })
        .collect();
    Ok(Json(CommsFeedResponse::new(items)))
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedCommsTargets {
    broadcast_all: bool,
    matched_space_ids: Vec<String>,
    stripped_body: String,
}

fn is_alias_boundary(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ':' | ',' | ';' | '!' | '?' | '.' | ')' | ']')
}

fn skip_mention_separator(mut rest: &str) -> &str {
    rest = rest.trim_start_matches(|c: char| matches!(c, ':' | ',' | ';'));
    rest.trim_start()
}

fn match_mention_at<'a>(
    after_at: &'a str,
    candidates: &[(&str, &'a str)],
) -> Option<(Option<&'a str>, usize)> {
    // Check @all first.
    let lower_prefix: String = after_at.chars().take(3).collect();
    if lower_prefix.eq_ignore_ascii_case("all") {
        let byte_len: usize = after_at.chars().take(3).map(char::len_utf8).sum();
        let tail = &after_at[byte_len..];
        if tail.is_empty() || tail.chars().next().is_some_and(is_alias_boundary) {
            return Some((None, byte_len));
        }
    }

    for &(name, space_id) in candidates {
        let name_chars = name.chars().count();
        if name_chars == 0 {
            continue;
        }
        let prefix_chars: String = after_at.chars().take(name_chars).collect();
        if prefix_chars.chars().count() == name_chars && prefix_chars.eq_ignore_ascii_case(name) {
            let byte_len: usize = after_at.chars().take(name_chars).map(char::len_utf8).sum();
            let tail = &after_at[byte_len..];
            if tail.is_empty() || tail.chars().next().is_some_and(is_alias_boundary) {
                return Some((Some(space_id), byte_len));
            }
        }
    }

    None
}

/// Parses all `@<alias>` / `@all` tokens anywhere in `message` (case-insensitive, longest space
/// name first, supporting `@Ti`, `@all`, and multi-word space names like `@My Space`).
/// Mentions are only recognized at start-of-string or when preceded by whitespace so emails like
/// `user@example.com` are never matched.
///
/// For the dispatched `stripped_body`:
/// - Leading `@<alias>` tokens (and separators) are stripped.
/// - Trailing standalone `@<alias>` tokens are stripped.
/// - Inline mentions inside a sentence are kept for readability, while `stripped_body` becomes
///   empty if the entire message consists only of mentions.
fn parse_mentions(message: &str, spaces: &[SpaceMeta]) -> ParsedCommsTargets {
    let mut candidates: Vec<(&str, &str)> = spaces
        .iter()
        .map(|s| (s.name.as_str(), s.id.as_str()))
        .collect();
    // Accept legacy `@Ti` alias for the root space when no user space already claims that name.
    let has_root_space = spaces.iter().any(|s| s.id == ROOT_SPACE_ID);
    let legacy_name_claimed = spaces
        .iter()
        .any(|s| s.name.eq_ignore_ascii_case(horsie_core::LEGACY_ROOT_SPACE_NAME));
    if has_root_space && !legacy_name_claimed {
        candidates.push((horsie_core::LEGACY_ROOT_SPACE_NAME, ROOT_SPACE_ID));
    }
    // Match longest alias first so "@My Space" beats "@My".
    candidates.sort_by(|a, b| b.0.chars().count().cmp(&a.0.chars().count()));

    let mut broadcast_all = false;
    let mut matched_space_ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // 1. Consume all leading @<alias> tokens (preserving exact separator stripping behavior).
    let mut rest = message.trim_start();
    while let Some(after_at) = rest.strip_prefix('@') {
        if let Some((target, byte_len)) = match_mention_at(after_at, &candidates) {
            match target {
                None => broadcast_all = true,
                Some(space_id) => {
                    if seen.insert(space_id.to_string()) {
                        matched_space_ids.push(space_id.to_string());
                    }
                }
            }
            rest = skip_mention_separator(&after_at[byte_len..]);
        } else {
            break;
        }
    }

    let body_without_leading = rest.trim();

    // 2. Scan the remaining text for inline/trailing mentions preceded by start or whitespace.
    let mut inline_spans: Vec<(usize, usize)> = Vec::new();
    let mut idx = 0usize;
    let mut prev_ch: Option<char> = None;
    while idx < body_without_leading.len() {
        let ch = body_without_leading[idx..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        if ch == '@' && prev_ch.is_none_or(char::is_whitespace) {
            let after_at = &body_without_leading[idx + ch_len..];
            if let Some((target, byte_len)) = match_mention_at(after_at, &candidates) {
                match target {
                    None => broadcast_all = true,
                    Some(space_id) => {
                        if seen.insert(space_id.to_string()) {
                            matched_space_ids.push(space_id.to_string());
                        }
                    }
                }
                let end = idx + ch_len + byte_len;
                inline_spans.push((idx, end));
                prev_ch = body_without_leading[..end].chars().last();
                idx = end;
                continue;
            }
        }
        prev_ch = Some(ch);
        idx += ch_len;
    }

    // 3. Reject as empty if there is no non-mention text left anywhere.
    let mut has_non_mention_text = false;
    let mut cursor = 0usize;
    for &(start, end) in &inline_spans {
        if !body_without_leading[cursor..start].trim().is_empty() {
            has_non_mention_text = true;
            break;
        }
        cursor = end;
    }
    if !has_non_mention_text && !body_without_leading[cursor..].trim().is_empty() {
        has_non_mention_text = true;
    }

    let stripped_body = if !has_non_mention_text {
        String::new()
    } else {
        // Strip trailing standalone matched mentions while keeping inline text clean.
        let mut end = body_without_leading.len();
        for &(span_start, span_end) in inline_spans.iter().rev() {
            if body_without_leading[span_end..end].trim().is_empty() {
                end = span_start;
            } else {
                break;
            }
        }
        body_without_leading[..end].trim().to_string()
    };

    ParsedCommsTargets {
        broadcast_all,
        matched_space_ids,
        stripped_body,
    }
}

fn resolve_single_alias(alias_raw: &str, spaces: &[SpaceMeta]) -> Result<Option<String>, String> {
    let trimmed = alias_raw.trim().trim_start_matches('@').trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.eq_ignore_ascii_case("all") {
        return Ok(Some("__all__".to_string()));
    }
    if trimmed.eq_ignore_ascii_case("horsie") || trimmed.eq_ignore_ascii_case("ti") {
        return Ok(Some(ROOT_SPACE_ID.to_string()));
    }
    if let Some(space) = spaces.iter().find(|s| s.name.eq_ignore_ascii_case(trimmed)) {
        return Ok(Some(space.id.clone()));
    }
    Err(format!("unknown target alias '@{trimmed}'"))
}

pub async fn send_comms_message(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<SendCommsMessageRequest>,
) -> ApiResult<(StatusCode, Json<SendCommsMessageResponse>)> {
    if state.is_draining() {
        return Err(ServerError::service_unavailable(
            "Server is draining for restart; new turns are temporarily rejected.",
        ));
    }

    let spaces = state.store.list_spaces()?;
    let space_by_id: HashMap<&str, &SpaceMeta> =
        spaces.iter().map(|s| (s.id.as_str(), s)).collect();

    let mut target_space_ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_unique = |id: &str| {
        if seen.insert(id.to_string()) {
            target_space_ids.push(id.to_string());
        }
    };

    let mut broadcast_all = req.broadcast_all.unwrap_or(false);

    // 1. Explicit single targetSpaceId
    if let Some(raw_id) = req
        .target_space_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !space_by_id.contains_key(raw_id) {
            return Err(ServerError::bad_request(format!(
                "unknown target space id '{raw_id}'"
            )));
        }
        push_unique(raw_id);
    }

    // 2. Explicit targetSpaceIds
    if let Some(ids) = req.target_space_ids.as_ref() {
        for raw_id in ids {
            let trimmed = raw_id.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !space_by_id.contains_key(trimmed) {
                return Err(ServerError::bad_request(format!(
                    "unknown target space id '{trimmed}'"
                )));
            }
            push_unique(trimmed);
        }
    }

    // 3. Explicit targetAlias
    if let Some(alias) = req.target_alias.as_deref() {
        match resolve_single_alias(alias, &spaces).map_err(ServerError::bad_request)? {
            Some(ref s) if s == "__all__" => broadcast_all = true,
            Some(id) => push_unique(&id),
            None => {}
        }
    }

    // 4. @<alias> / @all tokens anywhere in message
    let parsed = parse_mentions(&req.message, &spaces);
    if parsed.broadcast_all {
        broadcast_all = true;
    }
    for sid in parsed.matched_space_ids {
        push_unique(&sid);
    }

    if broadcast_all {
        // Target Ti (__ti_root__) + all active spaces that have a maintainer bot.
        // `list_spaces()` returns root space first, then user spaces oldest first.
        for s in &spaces {
            if state.store.get_space_bot(&s.id).ok().flatten().is_some() {
                push_unique(&s.id);
            }
        }
    }

    let body = parsed.stripped_body;
    let attachment_ids: Vec<String> = req
        .attachment_ids
        .unwrap_or_default()
        .into_iter()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();

    if body.is_empty() && attachment_ids.is_empty() {
        return Err(ServerError::bad_request(
            "message body cannot be empty without attachments",
        ));
    }

    let mut content_blocks: Vec<ContentBlock> = Vec::new();
    if !body.is_empty() {
        content_blocks.push(ContentBlock::Text { text: body.clone() });
    }
    let mut attachment_records: Vec<CommsAttachmentRecord> = Vec::with_capacity(attachment_ids.len());
    let mut seen_att = HashSet::new();
    for att_id in attachment_ids {
        if !seen_att.insert(att_id.clone()) {
            continue;
        }
        let (meta, file_path, bytes) = load_comms_attachment_from_disk(&state, &att_id)
            .await
            .map_err(|err| {
                if err.status == StatusCode::NOT_FOUND {
                    ServerError::bad_request(format!("unknown attachment id '{att_id}'"))
                } else {
                    err
                }
            })?;
        let record = CommsAttachmentRecord {
            id: meta.id.clone(),
            filename: meta.filename.clone(),
            mime_type: meta.mime_type.clone(),
            size_bytes: meta.size_bytes,
            url: format!("/api/v1/comms/attachments/{}", meta.id),
            is_image: meta.is_image,
        };
        if meta.is_image {
            content_blocks.push(ContentBlock::Image(ImageAttachment {
                id: meta.id,
                media_type: meta.mime_type,
                data_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
                filename: Some(meta.filename),
                source_path: Some(file_path),
            }));
        } else {
            let (text_content, data_base64) = match String::from_utf8(bytes.clone()) {
                Ok(text) => (Some(text), None),
                Err(_) => (
                    None,
                    Some(base64::engine::general_purpose::STANDARD.encode(&bytes)),
                ),
            };
            content_blocks.push(ContentBlock::File(FileAttachment {
                id: meta.id,
                filename: meta.filename,
                media_type: meta.mime_type,
                size_bytes: meta.size_bytes.max(0) as u64,
                source_path: Some(file_path),
                text_content,
                data_base64,
            }));
        }
        attachment_records.push(record);
    }

    let mut routed_by: Option<String> = None;
    let mut routed_targets: Option<Vec<String>> = None;
    let mut routing_confidence: Option<String> = None;
    let mut routing_reason: Option<String> = None;

    if target_space_ids.is_empty() {
        if !comms_auto_route_enabled() {
            return Err(ServerError::bad_request(
                "no valid target agent specified; use @Horsie, @<SpaceName>, @all, targetSpaceId, targetSpaceIds, or targetAlias",
            ));
        }

        let attachment_filenames: Vec<String> = attachment_records
            .iter()
            .map(|a| a.filename.clone())
            .collect();
        let routing_req =
            build_routing_request(&state.store, &spaces, &body, attachment_filenames);

        let router = state.comms_auto_router();
        let started = std::time::Instant::now();
        let outcome = router.route(&routing_req).await;
        let latency_ms = started.elapsed().as_millis() as u64;

        match outcome {
            Ok(decision) => {
                let (resolved_ids, resolved_names, has_unknown) =
                    resolve_routed_targets(&decision.targets, &routing_req.targets);
                let model_label = decision.model.as_deref().unwrap_or("unknown");

                if decision.confidence == RoutingConfidence::High
                    && !resolved_ids.is_empty()
                    && !has_unknown
                {
                    tracing::info!(
                        model = %model_label,
                        latency_ms,
                        confidence = decision.confidence.as_str(),
                        targets = ?resolved_names,
                        ambiguous = false,
                        "comms auto-routing decision"
                    );
                    target_space_ids = resolved_ids;
                    routed_by = Some("auto".to_string());
                    routed_targets = Some(resolved_names);
                    routing_confidence = Some(decision.confidence.as_str().to_string());
                    routing_reason = decision.reason;
                } else {
                    let mut candidate_targets =
                        Vec::with_capacity(decision.targets.len() + decision.suggested_targets.len());
                    candidate_targets.extend(decision.targets.iter().cloned());
                    candidate_targets.extend(decision.suggested_targets.iter().cloned());
                    let (_suggested_ids, suggested_names, _suggested_has_unknown) =
                        resolve_routed_targets(&candidate_targets, &routing_req.targets);
                    let suggested = if !suggested_names.is_empty() {
                        suggested_names
                    } else {
                        fallback_suggested_targets(&routing_req.targets)
                    };
                    let reason = decision.reason.unwrap_or_else(|| {
                        if has_unknown || resolved_ids.is_empty() {
                            "Auto-router did not match a known target agent.".to_string()
                        } else {
                            "Not certain enough to auto-route; please choose a target.".to_string()
                        }
                    });
                    tracing::info!(
                        model = %model_label,
                        latency_ms,
                        confidence = decision.confidence.as_str(),
                        targets = ?suggested,
                        ambiguous = true,
                        "comms auto-routing decision"
                    );
                    return Ok((
                        StatusCode::OK,
                        Json(SendCommsMessageResponse::new(
                            false,
                            Vec::new(),
                            None,
                            None,
                            Some(decision.confidence.as_str().to_string()),
                            Some(true),
                            Some(suggested),
                            Some(reason),
                        )),
                    ));
                }
            }
            Err(err) => {
                let suggested = fallback_suggested_targets(&routing_req.targets);
                tracing::info!(
                    model = "unavailable",
                    latency_ms,
                    confidence = "error",
                    targets = ?suggested,
                    ambiguous = true,
                    error = %err,
                    "comms auto-routing decision"
                );
                return Ok((
                    StatusCode::OK,
                    Json(SendCommsMessageResponse::new(
                        false,
                        Vec::new(),
                        None,
                        None,
                        None,
                        Some(true),
                        Some(suggested),
                        Some(err),
                    )),
                ));
            }
        }
    }

    let is_grouped = broadcast_all || target_space_ids.len() > 1;
    let mut deliveries = Vec::with_capacity(target_space_ids.len());

    if is_grouped {
        let mut delivered_targets = Vec::with_capacity(target_space_ids.len());
        let mut first_err: Option<ServerError> = None;

        for space_id in target_space_ids {
            let Some(space) = space_by_id.get(space_id.as_str()).copied() else {
                let err = ServerError::bad_request(format!("unknown target space id '{space_id}'"));
                if first_err.is_none() {
                    first_err = Some(err);
                }
                continue;
            };
            let bot = match state.store.get_space_bot(&space.id) {
                Ok(Some(bot)) => bot,
                Ok(None) => {
                    let err = ServerError::bad_request(format!(
                        "space '{}' has no maintainer bot",
                        space.name
                    ));
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    continue;
                }
                Err(e) => {
                    let err = ServerError::from(e);
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    continue;
                }
            };

            match state.send_or_queue_content_message_with_options(
                &bot.session_id,
                content_blocks.clone(),
                None,
                false,
                None,
                Some(horsie_core::MESSAGE_ORIGIN_HUMAN),
                true,
            ) {
                Ok((_message_id, _queued, delivery_mode, created_at)) => {
                    delivered_targets.push((space, bot.session_id, delivery_mode, created_at));
                }
                Err(e) => {
                    tracing::warn!(
                        space_id = %space.id,
                        session_id = %bot.session_id,
                        error = %e,
                        "failed to dispatch grouped comms message to target session"
                    );
                    if first_err.is_none() {
                        first_err = Some(ServerError::internal(e.to_string()));
                    }
                }
            }
        }

        if delivered_targets.is_empty() {
            return Err(first_err.unwrap_or_else(|| {
                ServerError::internal("failed to deliver grouped comms message to any target")
            }));
        }

        let recipient_alias = if broadcast_all {
            "@all".to_string()
        } else {
            delivered_targets
                .iter()
                .map(|(space, ..)| format!("@{}", space.name))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let recipient_space_ids: Vec<String> = delivered_targets
            .iter()
            .map(|(space, ..)| space.id.clone())
            .collect();
        let grouped_item = CommsFeedItemRecord {
            id: horsie_core::new_id(),
            source_kind: "user_to_maintainer".to_string(),
            created_at: delivered_targets[0].3.to_rfc3339(),
            sender_type: "user".to_string(),
            sender_name: "You".to_string(),
            sender_icon: None,
            sender_space_id: None,
            sender_space_name: None,
            recipient_alias,
            recipient_space_id: None,
            recipient_space_name: None,
            recipient_session_id: None,
            recipient_session_title: None,
            subject: None,
            body: body.clone(),
            kind: None,
            thread_id: None,
            hop_count: None,
            attachments: attachment_records.clone(),
            routed_by: routed_by.clone(),
        };

        if let Err(err) = state
            .store
            .insert_comms_feed_item_with_recipient_spaces(&grouped_item, Some(&recipient_space_ids))
        {
            tracing::warn!(
                message_id = %grouped_item.id,
                error = %err,
                "failed to persist grouped comms feed item"
            );
        }
        state.emit_comms_feed_item_created(&grouped_item);

        let api_item = to_api_comms_feed_item(&grouped_item);
        for (space, session_id, delivery_mode, _created_at) in delivered_targets {
            deliveries.push(CommsSendDelivery::new(
                session_id,
                space.id.clone(),
                space.name.clone(),
                delivery_mode.as_str().to_string(),
                api_item.clone(),
            ));
        }
    } else {
        for space_id in target_space_ids {
            let Some(space) = space_by_id.get(space_id.as_str()).copied() else {
                return Err(ServerError::bad_request(format!(
                    "unknown target space id '{space_id}'"
                )));
            };
            let bot = state
                .store
                .get_space_bot(&space.id)?
                .ok_or_else(|| {
                    ServerError::bad_request(format!(
                        "space '{}' has no maintainer bot",
                        space.name
                    ))
                })?;

            let suppress_emit = routed_by.is_some();
            let (message_id, _queued, delivery_mode, created_at) = state
                .send_or_queue_content_message_with_options(
                    &bot.session_id,
                    content_blocks.clone(),
                    None,
                    false,
                    None,
                    Some(horsie_core::MESSAGE_ORIGIN_HUMAN),
                    suppress_emit,
                )
                .map_err(|e| ServerError::internal(e.to_string()))?;

            let feed_item = CommsFeedItemRecord {
                id: message_id,
                source_kind: "user_to_maintainer".to_string(),
                created_at: created_at.to_rfc3339(),
                sender_type: "user".to_string(),
                sender_name: "You".to_string(),
                sender_icon: None,
                sender_space_id: None,
                sender_space_name: None,
                recipient_alias: format!("@{}", space.name),
                recipient_space_id: Some(space.id.clone()),
                recipient_space_name: Some(space.name.clone()),
                recipient_session_id: Some(bot.session_id.clone()),
                recipient_session_title: None,
                subject: None,
                body: body.clone(),
                kind: None,
                thread_id: None,
                hop_count: None,
                attachments: attachment_records.clone(),
                routed_by: routed_by.clone(),
            };

            if suppress_emit {
                if let Err(err) = state.store.insert_comms_feed_item(&feed_item) {
                    tracing::warn!(
                        message_id = %feed_item.id,
                        error = %err,
                        "failed to persist auto-routed comms feed item"
                    );
                }
                state.emit_comms_feed_item_created(&feed_item);
            }

            deliveries.push(CommsSendDelivery::new(
                bot.session_id,
                space.id.clone(),
                space.name.clone(),
                delivery_mode.as_str().to_string(),
                to_api_comms_feed_item(&feed_item),
            ));
        }
    }

    Ok((
        StatusCode::ACCEPTED,
        Json(SendCommsMessageResponse::new(
            true,
            deliveries,
            routed_by,
            routed_targets,
            routing_confidence,
            None,
            None,
            routing_reason,
        )),
    ))
}

fn resolve_routed_targets(
    proposed: &[String],
    available: &[CommsRouterTarget],
) -> (Vec<String>, Vec<String>, bool) {
    let mut ids = Vec::new();
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    let mut has_unknown = false;

    for raw in proposed {
        let cleaned = raw.trim().trim_start_matches('@').trim();
        if cleaned.is_empty() {
            continue;
        }
        let matched = available.iter().find(|t| {
            t.name.eq_ignore_ascii_case(cleaned)
                || (t.space_id == ROOT_SPACE_ID
                    && (cleaned.eq_ignore_ascii_case("horsie")
                        || cleaned.eq_ignore_ascii_case("ti")))
        });
        if let Some(target) = matched {
            if seen.insert(target.space_id.clone()) {
                ids.push(target.space_id.clone());
                names.push(target.name.clone());
            }
        } else {
            has_unknown = true;
        }
    }

    (ids, names, has_unknown)
}

fn fallback_suggested_targets(available: &[CommsRouterTarget]) -> Vec<String> {
    available.iter().take(3).map(|t| t.name.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::path::PathBuf;

    fn make_space(id: &str, name: &str) -> SpaceMeta {
        SpaceMeta {
            id: id.to_string(),
            name: name.to_string(),
            created_at: Utc::now(),
            workspace_dir: PathBuf::from("/tmp"),
            default_target: None,
            default_thinking_level: None,
            computer_control_enabled: false,
            computer_control_allowed_apps: Vec::new(),
            tags: Vec::new(),
        }
    }

    #[test]
    fn parse_mentions_supports_leading_inline_trailing_dedup_multiword_all_and_skips_emails() {
        let spaces = vec![
            make_space(ROOT_SPACE_ID, horsie_core::ROOT_SPACE_NAME),
            make_space("s-infra", "Infra"),
            make_space("s-mkt", "Marketing"),
            make_space("s-my", "My"),
            make_space("s-myspace", "My Space"),
        ];

        assert_eq!(
            parse_mentions("@Infra check status", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec!["s-infra".into()],
                stripped_body: "check status".into(),
            }
        );

        // Multi-target with case-insensitive deduplication
        assert_eq!(
            parse_mentions("@infra @Marketing @INFRA: hello team", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec!["s-infra".into(), "s-mkt".into()],
                stripped_body: "hello team".into(),
            }
        );

        // Longest multi-word match wins over prefix space name
        assert_eq!(
            parse_mentions("@My Space status?", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec!["s-myspace".into()],
                stripped_body: "status?".into(),
            }
        );

        // @all broadcast
        assert_eq!(
            parse_mentions("@all status update", &spaces),
            ParsedCommsTargets {
                broadcast_all: true,
                matched_space_ids: vec![],
                stripped_body: "status update".into(),
            }
        );

        // @Horsie canonical root space & legacy @Ti alias
        assert_eq!(
            parse_mentions("@horsie, what's up?", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec![ROOT_SPACE_ID.into()],
                stripped_body: "what's up?".into(),
            }
        );
        assert_eq!(
            parse_mentions("@ti, what's up?", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec![ROOT_SPACE_ID.into()],
                stripped_body: "what's up?".into(),
            }
        );

        // Trailing mention stripped cleanly
        assert_eq!(
            parse_mentions("check status @Infra", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec!["s-infra".into()],
                stripped_body: "check status".into(),
            }
        );

        // Inline mentions preserved for readability and collected in order
        assert_eq!(
            parse_mentions("hey @Infra @Marketing status", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec!["s-infra".into(), "s-mkt".into()],
                stripped_body: "hey @Infra @Marketing status".into(),
            }
        );

        // Email address must NOT be matched as a mention
        assert_eq!(
            parse_mentions("email foo@bar.com", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec![],
                stripped_body: "email foo@bar.com".into(),
            }
        );
        assert_eq!(
            parse_mentions("email foo@Infra", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec![],
                stripped_body: "email foo@Infra".into(),
            }
        );

        // Only mentions -> empty body (caller rejects with 400)
        assert_eq!(
            parse_mentions("@Infra @Marketing", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec!["s-infra".into(), "s-mkt".into()],
                stripped_body: "".into(),
            }
        );

        // Unknown alias stops leading parse and leaves text intact
        assert_eq!(
            parse_mentions("@Unknown hello", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec![],
                stripped_body: "@Unknown hello".into(),
            }
        );
    }

    #[test]
    fn decode_inline_base64_strips_data_uri_whitespace_and_enforces_limit() {
        let payload = b"\xFF\xD8\xFF\xE0hello-jpeg";
        let b64 = base64::engine::general_purpose::STANDARD.encode(payload);

        // Plain standard base64
        assert_eq!(decode_inline_base64(&b64).unwrap(), payload);

        // Data URI prefix (mixed case) + embedded newlines/spaces
        let wrapped = format!("  DATA:image/jpeg;BASE64, {} \r\n {} ", &b64[..4], &b64[4..]);
        assert_eq!(decode_inline_base64(&wrapped).unwrap(), payload);

        // Unpadded base64
        let unpadded = b64.trim_end_matches('=');
        assert_eq!(decode_inline_base64(unpadded).unwrap(), payload);

        // Multi-byte UTF-8 inputs must never panic on byte-boundary slicing
        assert_eq!(strip_data_uri_base64_prefix("ééé"), "ééé");
        assert_eq!(strip_data_uri_base64_prefix("data:éééé,AAAA"), "data:éééé,AAAA");
        assert!(decode_inline_base64("ééé").is_err());
        assert!(decode_inline_base64("data:éééé,AAAA").is_err());

        // Exceeds limit -> 413 PAYLOAD_TOO_LARGE
        let err = decode_inline_base64_with_limit(&b64, payload.len() - 1)
            .expect_err("must reject oversized payload");
        assert_eq!(err.status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[test]
    fn normalize_inline_mime_type_normalizes_jpg_and_rejects_malformed() {
        let jpeg_bytes = [0xFF, 0xD8, 0xFF, 0xE0];
        let png_bytes = *b"\x89PNG\r\n\x1a\n";

        assert_eq!(
            normalize_inline_mime_type("image/jpg", &jpeg_bytes, "photo.jpg"),
            "image/jpeg"
        );
        assert_eq!(
            normalize_inline_mime_type("IMAGE/JPG; charset=binary", &jpeg_bytes, "photo.jpg"),
            "image/jpeg"
        );
        // Missing '/' falls back to magic-byte sniffing
        assert_eq!(
            normalize_inline_mime_type("jpeg", &png_bytes, "photo.bin"),
            "image/png"
        );
        // Default octet-stream falls back to magic-byte sniffing
        assert_eq!(
            normalize_inline_mime_type("application/octet-stream", &jpeg_bytes, "photo.bin"),
            "image/jpeg"
        );
    }
}
