use reqwest::{Client, StatusCode};
use std::path::{Path, PathBuf};
use std::time::Duration;
use horsie_api::{common, sessions, spaces};
use horsie_server::routes::sessions::MAX_ATTACHMENT_UPLOAD_BYTES;
use horsie_server::{ServerConfig, start_server};
use uuid::Uuid;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> PathBuf {
        self.0.clone()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn create_demo_session(
    http: &Client,
    base: &str,
    token: &str,
) -> (spaces::Space, sessions::Session) {
    let space: spaces::Space = http
        .post(format!("{base}/api/v1/spaces"))
        .bearer_auth(token)
        .json(&spaces::CreateSpaceRequest::new("Attachments Space".to_string(), None))
        .send()
        .await
        .expect("create space")
        .error_for_status()
        .expect("create space 2xx")
        .json()
        .await
        .expect("parse space");

    let target = common::AgentTarget::Native(common::NativeAgentTarget::new(
        "demo".to_string(),
        "demo-default".to_string(),
    ));
    let session: sessions::Session = http
        .post(format!("{base}/api/v1/sessions"))
        .bearer_auth(token)
        .json(&sessions::CreateSessionRequest::new(
            space.id.clone(),
            Some("Attachment Test".to_string()),
            Some(target),
        ))
        .send()
        .await
        .expect("create session")
        .error_for_status()
        .expect("create session 2xx")
        .json()
        .await
        .expect("parse session");

    (space, session)
}

#[tokio::test]
async fn upload_attachment_send_file_block_and_runtime_receives_it() {
    let dir = TempDir::new("ti-srv-att-e2e");
    let token = "att-test-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let base = handle.base_url();
    let http = Client::new();
    let (_space, session) = create_demo_session(&http, &base, &token).await;

    let payload = b"%PDF-1.4\nhello attachment payload\n%%EOF".to_vec();
    let resp = http
        .post(format!("{base}/api/v1/sessions/{}/attachments", session.id))
        .bearer_auth(&token)
        .header(reqwest::header::CONTENT_TYPE, "application/pdf")
        .header("x-filename", "quarterly-report.pdf")
        .body(payload.clone())
        .send()
        .await
        .expect("upload attachment");
    assert_eq!(resp.status(), StatusCode::CREATED);

    let raw_json: serde_json::Value = resp.json().await.expect("parse json");
    let uploaded: sessions::UploadAttachmentResponse =
        serde_json::from_value(raw_json.clone()).expect("decode UploadAttachmentResponse");
    // Also verify wire compatibility with FileAttachment
    let as_file: sessions::FileAttachment =
        serde_json::from_value(raw_json).expect("decode as FileAttachment");
    assert_eq!(as_file.id, uploaded.id);
    assert_eq!(as_file.filename, "quarterly-report.pdf");
    assert_eq!(as_file.media_type, "application/pdf");
    assert_eq!(as_file.size_bytes, payload.len() as u64);
    assert!(!uploaded.is_image);

    let source_path = uploaded
        .source_path
        .as_deref()
        .expect("upload response must include source_path");
    let on_disk = std::fs::read(source_path).expect("uploaded file should exist on disk");
    assert_eq!(on_disk, payload);

    let expected_dir = std::fs::canonicalize(
        dir.path().join("attachments").join(&session.id),
    )
    .expect("canonical session attachments dir");
    assert!(
        Path::new(source_path).starts_with(&expected_dir),
        "source_path {source_path} should live inside {}",
        expected_dir.display()
    );

    // Send a message referencing the uploaded file as ContentBlock::File
    let send_resp: sessions::SendMessageResponse = http
        .post(format!("{base}/api/v1/sessions/{}/messages", session.id))
        .bearer_auth(&token)
        .json(&sessions::SendMessageRequest::new(
            "Please inspect this PDF.".to_string(),
            None,
            Some(vec![
                sessions::ContentBlock::Text(sessions::TextBlock::new(
                    "Please inspect this PDF.".to_string(),
                )),
                sessions::ContentBlock::File(as_file),
            ]),
            None,
        ))
        .send()
        .await
        .expect("send message")
        .error_for_status()
        .expect("send message 2xx")
        .json()
        .await
        .expect("parse send response");
    assert!(!send_resp.message_id.is_empty());

    // Wait for the demo provider turn to finish and verify it received the file block
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut assistant_text = None;
    while tokio::time::Instant::now() < deadline {
        let list: sessions::MessageListResponse = http
            .get(format!("{base}/api/v1/sessions/{}/messages", session.id))
            .bearer_auth(&token)
            .send()
            .await
            .expect("list messages")
            .error_for_status()
            .expect("list messages 2xx")
            .json()
            .await
            .expect("parse messages");
        if let Some(reply) = list
            .messages
            .iter()
            .rev()
            .find(|m| m.role == common::Role::Assistant)
        {
            let text: String = reply
                .content
                .iter()
                .filter_map(|b| match b {
                    sessions::ContentBlock::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("");
            if text.contains("quarterly-report.pdf") {
                assistant_text = Some(text);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let reply = assistant_text.expect("assistant reply should acknowledge uploaded file");
    assert!(
        reply.contains("quarterly-report.pdf"),
        "expected reply to mention uploaded filename, got: {reply}"
    );

    // Also verify image uploads set is_image = true and strip MIME parameters
    let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let img_upload: sessions::UploadAttachmentResponse = http
        .post(format!("{base}/api/v1/sessions/{}/attachments", session.id))
        .bearer_auth(&token)
        .header(reqwest::header::CONTENT_TYPE, "image/png; charset=binary")
        .header("x-filename", "photo.png")
        .body(png_bytes)
        .send()
        .await
        .expect("upload image")
        .error_for_status()
        .expect("upload image 2xx")
        .json()
        .await
        .expect("parse image upload");
    assert!(img_upload.is_image);
    assert_eq!(img_upload.media_type, "image/png");

    handle.shutdown().await.expect("clean shutdown");
}

#[tokio::test]
async fn oversize_attachment_upload_returns_413() {
    let dir = TempDir::new("ti-srv-att-oversize");
    let token = "att-oversize-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let base = handle.base_url();
    let http = Client::new();
    let (_space, session) = create_demo_session(&http, &base, &token).await;

    let oversize = vec![0u8; MAX_ATTACHMENT_UPLOAD_BYTES + 1];
    let resp = http
        .post(format!("{base}/api/v1/sessions/{}/attachments", session.id))
        .bearer_auth(&token)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .header("x-filename", "huge.bin")
        .body(oversize)
        .send()
        .await
        .expect("send oversize upload");

    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    handle.shutdown().await.expect("clean shutdown");
}

#[tokio::test]
async fn malicious_filename_is_sanitized_inside_session_dir() {
    let dir = TempDir::new("ti-srv-att-sanitize");
    let token = "att-sanitize-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let base = handle.base_url();
    let http = Client::new();
    let (_space, session) = create_demo_session(&http, &base, &token).await;

    let uploaded: sessions::UploadAttachmentResponse = http
        .post(format!("{base}/api/v1/sessions/{}/attachments", session.id))
        .bearer_auth(&token)
        .header(reqwest::header::CONTENT_TYPE, "text/plain")
        .header("x-filename", "../../etc/passwd")
        .body("not-a-passwd-file")
        .send()
        .await
        .expect("upload with traversal filename")
        .error_for_status()
        .expect("upload 2xx")
        .json()
        .await
        .expect("parse upload");

    assert_eq!(uploaded.filename, "passwd");
    let source_path = PathBuf::from(uploaded.source_path.expect("source_path present"));
    let expected_dir = std::fs::canonicalize(
        dir.path().join("attachments").join(&session.id),
    )
    .expect("canonical session attachments dir");
    assert_eq!(source_path.parent(), Some(expected_dir.as_path()));
    assert!(source_path.starts_with(&expected_dir));
    assert!(source_path.exists());

    // Pure traversal with no usable filename falls back to "attachment"
    let fallback: sessions::UploadAttachmentResponse = http
        .post(format!("{base}/api/v1/sessions/{}/attachments", session.id))
        .bearer_auth(&token)
        .header(reqwest::header::CONTENT_TYPE, "text/plain")
        .header("x-filename", "../../..")
        .body("x")
        .send()
        .await
        .expect("upload with dotdot filename")
        .error_for_status()
        .expect("upload fallback 2xx")
        .json()
        .await
        .expect("parse fallback upload");
    assert_eq!(fallback.filename, "attachment");
    let fallback_path = PathBuf::from(fallback.source_path.expect("fallback source_path"));
    assert_eq!(fallback_path.parent(), Some(expected_dir.as_path()));

    handle.shutdown().await.expect("clean shutdown");
}

#[tokio::test]
async fn deleting_session_and_space_removes_attachments_from_disk() {
    let dir = TempDir::new("ti-srv-att-cleanup");
    let token = "att-cleanup-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let base = handle.base_url();
    let http = Client::new();
    let (space, session) = create_demo_session(&http, &base, &token).await;

    let uploaded: sessions::UploadAttachmentResponse = http
        .post(format!("{base}/api/v1/sessions/{}/attachments", session.id))
        .bearer_auth(&token)
        .header(reqwest::header::CONTENT_TYPE, "text/plain")
        .header("x-filename", "notes.txt")
        .body("hello")
        .send()
        .await
        .expect("upload attachment")
        .error_for_status()
        .expect("upload 2xx")
        .json()
        .await
        .expect("parse upload");
    let att_dir = dir.path().join("attachments").join(&session.id);
    assert!(att_dir.exists());
    assert!(Path::new(uploaded.source_path.as_deref().unwrap()).exists());

    // Delete session -> session attachments dir removed
    http.delete(format!("{base}/api/v1/sessions/{}", session.id))
        .bearer_auth(&token)
        .send()
        .await
        .expect("delete session")
        .error_for_status()
        .expect("delete session 2xx");
    assert!(
        !att_dir.exists(),
        "session attachments dir should be deleted when session is deleted"
    );

    // Create another session in the same space, upload a file, then delete the whole space
    let target = common::AgentTarget::Native(common::NativeAgentTarget::new(
        "demo".to_string(),
        "demo-default".to_string(),
    ));
    let session2: sessions::Session = http
        .post(format!("{base}/api/v1/sessions"))
        .bearer_auth(&token)
        .json(&sessions::CreateSessionRequest::new(
            space.id.clone(),
            Some("Space Delete Test".to_string()),
            Some(target),
        ))
        .send()
        .await
        .expect("create second session")
        .error_for_status()
        .expect("create second session 2xx")
        .json()
        .await
        .expect("parse second session");
    http.post(format!("{base}/api/v1/sessions/{}/attachments", session2.id))
        .bearer_auth(&token)
        .header(reqwest::header::CONTENT_TYPE, "text/plain")
        .header("x-filename", "doc.txt")
        .body("bye")
        .send()
        .await
        .expect("upload attachment to session2")
        .error_for_status()
        .expect("upload 2xx");
    let att_dir2 = dir.path().join("attachments").join(&session2.id);
    assert!(att_dir2.exists());

    http.delete(format!("{base}/api/v1/spaces/{}", space.id))
        .bearer_auth(&token)
        .send()
        .await
        .expect("delete space")
        .error_for_status()
        .expect("delete space 2xx");
    assert!(
        !att_dir2.exists(),
        "session attachments dir should be deleted when parent space is deleted"
    );

    handle.shutdown().await.expect("clean shutdown");
}

#[tokio::test]
async fn upload_to_nonexistent_or_archived_session_returns_404_or_409() {
    let dir = TempDir::new("ti-srv-att-errors");
    let token = "att-errors-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let base = handle.base_url();
    let http = Client::new();

    // Nonexistent session -> 404
    let resp = http
        .post(format!("{base}/api/v1/sessions/does-not-exist/attachments"))
        .bearer_auth(&token)
        .header(reqwest::header::CONTENT_TYPE, "text/plain")
        .header("x-filename", "a.txt")
        .body("hello")
        .send()
        .await
        .expect("send upload to nonexistent session");
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Archived session -> 409
    let (_space, session) = create_demo_session(&http, &base, &token).await;
    http.post(format!("{base}/api/v1/sessions/{}/archive", session.id))
        .bearer_auth(&token)
        .send()
        .await
        .expect("archive session")
        .error_for_status()
        .expect("archive session 2xx");

    let resp = http
        .post(format!("{base}/api/v1/sessions/{}/attachments", session.id))
        .bearer_auth(&token)
        .header(reqwest::header::CONTENT_TYPE, "text/plain")
        .header("x-filename", "a.txt")
        .body("hello")
        .send()
        .await
        .expect("send upload to archived session");
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    handle.shutdown().await.expect("clean shutdown");
}

#[tokio::test]
async fn large_inline_image_message_above_default_2mb_limit_succeeds() {
    let dir = TempDir::new("ti-srv-msg-limit");
    let token = "msg-limit-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let base = handle.base_url();
    let http = Client::new();
    let (_space, session) = create_demo_session(&http, &base, &token).await;

    // 3 MiB base64 payload exceeds axum's default 2 MiB limit but fits comfortably inside 20 MiB.
    let big_b64 = "A".repeat(3 * 1024 * 1024);
    let img_block = sessions::ContentBlock::Image(sessions::ImageAttachment::new(
        "img-large-1".to_string(),
        "image/jpeg".to_string(),
        big_b64,
        Some("phone-photo.jpg".to_string()),
        None,
    ));
    let resp: sessions::SendMessageResponse = http
        .post(format!("{base}/api/v1/sessions/{}/messages", session.id))
        .bearer_auth(&token)
        .json(&sessions::SendMessageRequest::new(
            "Describe this photo".to_string(),
            None,
            Some(vec![
                sessions::ContentBlock::Text(sessions::TextBlock::new(
                    "Describe this photo".to_string(),
                )),
                img_block,
            ]),
            None,
        ))
        .send()
        .await
        .expect("send 3 MiB inline image message")
        .error_for_status()
        .expect("3 MiB inline image message should succeed under 20 MiB body limit")
        .json()
        .await
        .expect("parse send response");
    assert!(!resp.message_id.is_empty());

    handle.shutdown().await.expect("clean shutdown");
}
