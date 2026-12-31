//! Regression tests for attachment & Comms unification (A-1, A-2, A-5, A-6, A-7, A-8): every
//! attachment a session receives lands in `<data_dir>/attachments/<session_id>/`, untrusted client
//! `source_path`s are never stat'ed or read, raster-vs-SVG classification is consistent, and
//! cancelling a queued message via HTTP clears its Comms feed mirror.

use base64::Engine as _;
use horsie_api::comms::{SendCommsMessageRequest, SendCommsMessageResponse, UploadCommsAttachmentResponse};
use horsie_api::{common, sessions, spaces};
use horsie_core::{ContentBlock, Message, ThinkingLevel};
use horsie_server::{ServerConfig, start_server};
use reqwest::Client;
use std::path::{Path, PathBuf};
use std::time::Duration;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const TOKEN: &str = "att-unify-token";

async fn create_demo_session(http: &Client, base: &str) -> sessions::Session {
    let space: spaces::Space = http
        .post(format!("{base}/api/v1/spaces"))
        .bearer_auth(TOKEN)
        .json(&spaces::CreateSpaceRequest::new("Att Unify".to_string(), None))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let target = common::AgentTarget::Native(common::NativeAgentTarget::new(
        "demo".to_string(),
        "demo-default".to_string(),
    ));
    http.post(format!("{base}/api/v1/sessions"))
        .bearer_auth(TOKEN)
        .json(&sessions::CreateSessionRequest::new(
            space.id,
            Some("Att".to_string()),
            Some(target),
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn send_blocks(
    http: &Client,
    base: &str,
    session_id: &str,
    blocks: Vec<sessions::ContentBlock>,
) -> String {
    let resp: sessions::SendMessageResponse = http
        .post(format!("{base}/api/v1/sessions/{session_id}/messages"))
        .bearer_auth(TOKEN)
        .json(&sessions::SendMessageRequest::new(String::new(), None, Some(blocks), None))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    resp.message_id
}

async fn wait_for_message(
    store: &horsie_extensions::SessionStore,
    session_id: &str,
    message_id: &str,
) -> Message {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(m) = store
            .load_messages(session_id)
            .unwrap()
            .into_iter()
            .find(|m| m.id == message_id)
        {
            return m;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for message {message_id}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn session_dir(data_dir: &Path, session_id: &str) -> PathBuf {
    std::fs::canonicalize(data_dir.join("attachments").join(session_id))
        .expect("session attachments dir exists")
}

fn block_source_path(msg: &Message, id: &str) -> Option<PathBuf> {
    msg.content.iter().find_map(|b| match b {
        ContentBlock::Image(i) if i.id == id => Some(i.source_path.clone()),
        ContentBlock::File(f) if f.id == id => Some(f.source_path.clone()),
        _ => None,
    })?
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// A-6: client `source_path`s outside the attachments tree are dropped without being stat'ed
/// (no size oracle in the Comms feed) or read; the inline payload is stored in the session dir.
#[tokio::test]
async fn untrusted_source_path_is_rejected_and_never_used_as_oracle() {
    let dir = TempDir::new("horsie-att-a6");
    let handle = start_server(ServerConfig::local_ephemeral(dir.0.clone(), Some(TOKEN.into())))
        .await
        .unwrap();
    let base = handle.base_url();
    let http = Client::new();
    let store = handle.state.store.clone();
    let session = create_demo_session(&http, &base).await;

    let secret = dir.0.join("secret.bin");
    std::fs::write(&secret, vec![7u8; 12_345]).unwrap();
    let png = b"\x89PNG\r\n\x1a\nxy".to_vec();
    let img_id = horsie_core::new_id();
    let file_id = horsie_core::new_id();

    let msg_id = send_blocks(
        &http,
        &base,
        &session.id,
        vec![
            sessions::ContentBlock::Image(sessions::ImageAttachment::new(
                img_id.clone(),
                "image/png".into(),
                b64(&png),
                Some("shot.png".into()),
                Some(secret.to_string_lossy().into_owned()),
            )),
            sessions::ContentBlock::File(sessions::FileAttachment::new(
                file_id.clone(),
                "passwd".into(),
                "text/plain".into(),
                1,
                Some("/etc/passwd".into()),
                None,
                None,
            )),
        ],
    )
    .await;

    // The Comms feed size comes from the inline payload, never from stat'ing the client path.
    let feed = store.list_comms_feed(None, None, 50).unwrap();
    let item = feed.iter().find(|i| i.id == msg_id).expect("feed item");
    let att = item.attachments.iter().find(|a| a.id == img_id).unwrap();
    assert_eq!(att.size_bytes, png.len() as i64);

    let msg = wait_for_message(&store, &session.id, &msg_id).await;
    let own = session_dir(&dir.0, &session.id);
    let img_path = block_source_path(&msg, &img_id).expect("image materialized");
    assert_eq!(img_path, own.join(format!("{img_id}-shot.png")));
    assert_eq!(std::fs::read(&img_path).unwrap(), png);
    assert_eq!(
        block_source_path(&msg, &file_id),
        None,
        "untrusted path without inline data must be dropped"
    );
    for entry in std::fs::read_dir(&own).unwrap() {
        let len = entry.unwrap().metadata().unwrap().len();
        assert_ne!(len, 12_345, "secret file must never be copied into the session");
    }

    handle.shutdown().await.unwrap();
}

/// A-1: a desktop paste that used to reference `attachments/pasted-<id8>.png` at the root is
/// stored as `<session_dir>/<id>-pasted-….png` and is served by the Comms attachment route.
#[tokio::test]
async fn desktop_paste_is_stored_per_session_and_served_in_comms() {
    let dir = TempDir::new("horsie-att-a1");
    let handle = start_server(ServerConfig::local_ephemeral(dir.0.clone(), Some(TOKEN.into())))
        .await
        .unwrap();
    let base = handle.base_url();
    let http = Client::new();
    let store = handle.state.store.clone();
    let session = create_demo_session(&http, &base).await;

    let png = b"\x89PNG\r\n\x1a\npaste".to_vec();
    let id = horsie_core::new_id();
    let filename = format!("pasted-{}.png", &id[..8]);
    let legacy_root = dir.0.join("attachments").join(&filename);
    std::fs::create_dir_all(legacy_root.parent().unwrap()).unwrap();
    std::fs::write(&legacy_root, &png).unwrap();

    let msg_id = send_blocks(
        &http,
        &base,
        &session.id,
        vec![sessions::ContentBlock::Image(sessions::ImageAttachment::new(
            id.clone(),
            "image/png".into(),
            b64(&png),
            Some(filename.clone()),
            Some(legacy_root.to_string_lossy().into_owned()),
        ))],
    )
    .await;
    let msg = wait_for_message(&store, &session.id, &msg_id).await;
    let stored = block_source_path(&msg, &id).expect("stored path");
    assert_eq!(stored, session_dir(&dir.0, &session.id).join(format!("{id}-{filename}")));

    // Served even after the legacy root file is gone (it is not an attachment location).
    std::fs::remove_file(&legacy_root).unwrap();
    let resp = http
        .get(format!("{base}/api/v1/comms/attachments/{id}"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.headers()["content-type"], "image/png");
    assert_eq!(resp.bytes().await.unwrap().as_ref(), png.as_slice());

    handle.shutdown().await.unwrap();
}

/// A-2: Comms attachments delivered to a bot are copied into the bot session's own attachments
/// directory, the only one Claude Code / Agy mount via `additional_dirs`.
#[tokio::test]
async fn comms_attachment_is_readable_from_bot_session_dir() {
    let dir = TempDir::new("horsie-att-a2");
    let handle = start_server(ServerConfig::local_ephemeral(dir.0.clone(), Some(TOKEN.into())))
        .await
        .unwrap();
    let base = handle.base_url();
    let http = Client::new();
    let state = handle.state.clone();
    let store = state.store.clone();

    let infra = store.create_space("Infra").unwrap();
    let infra_bot = store.ensure_space_bot(&infra.id, ThinkingLevel::Medium).unwrap();
    let demo = horsie_core::AgentTarget::native("demo", "demo-default");
    store.set_session_target(&infra_bot.session_id, &demo).unwrap();
    state
        .settings
        .update(|s| s.default_target = Some(demo.clone()))
        .unwrap();

    let body = b"deploy log line\n".to_vec();
    let up: UploadCommsAttachmentResponse = http
        .post(format!("{base}/api/v1/comms/attachments"))
        .bearer_auth(TOKEN)
        .header("content-type", "text/plain")
        .header("x-filename", "deploy.log")
        .body(body.clone())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let att_id = up.attachment.id.clone();

    let sent: SendCommsMessageResponse = http
        .post(format!("{base}/api/v1/comms/send"))
        .bearer_auth(TOKEN)
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            "@Infra please check".to_string(),
            Some(vec![att_id.clone()]),
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let msg_id = sent.deliveries[0].item.id.clone();

    let msg = wait_for_message(&store, &infra_bot.session_id, &msg_id).await;
    let path = block_source_path(&msg, &att_id).expect("comms file localized");
    let bot_dir = session_dir(&dir.0, &infra_bot.session_id);
    assert!(
        path.parent() == Some(bot_dir.as_path()),
        "{} should live in the bot's session dir {}",
        path.display(),
        bot_dir.display()
    );
    assert_eq!(std::fs::read(&path).unwrap(), body);
    let comms_dir = std::fs::canonicalize(store.comms_attachments_dir()).unwrap();
    assert!(!path.starts_with(&comms_dir));

    handle.shutdown().await.unwrap();
}

/// A-5: SVG is never an inline image — not on upload, not in Comms feed records.
#[tokio::test]
async fn svg_is_not_an_image_on_upload_or_in_comms_feed() {
    let dir = TempDir::new("horsie-att-a5");
    let handle = start_server(ServerConfig::local_ephemeral(dir.0.clone(), Some(TOKEN.into())))
        .await
        .unwrap();
    let base = handle.base_url();
    let http = Client::new();
    let store = handle.state.store.clone();
    let session = create_demo_session(&http, &base).await;

    let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_vec();
    let up: sessions::UploadAttachmentResponse = http
        .post(format!("{base}/api/v1/sessions/{}/attachments", session.id))
        .bearer_auth(TOKEN)
        .header("content-type", "image/svg+xml")
        .header("x-filename", "logo.svg")
        .body(svg.clone())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!up.is_image, "session upload must not flag SVG as image");

    let img_id = horsie_core::new_id();
    let msg_id = send_blocks(
        &http,
        &base,
        &session.id,
        vec![
            sessions::ContentBlock::File(sessions::FileAttachment::new(
                up.id.clone(),
                up.filename.clone(),
                up.media_type.clone(),
                up.size_bytes,
                up.source_path.clone(),
                None,
                None,
            )),
            sessions::ContentBlock::Image(sessions::ImageAttachment::new(
                img_id.clone(),
                "image/svg+xml".into(),
                b64(&svg),
                Some("inline.svg".into()),
                None,
            )),
        ],
    )
    .await;
    let feed = store.list_comms_feed(None, None, 50).unwrap();
    let item = feed.iter().find(|i| i.id == msg_id).expect("feed item");
    assert_eq!(item.attachments.len(), 2);
    assert!(item.attachments.iter().all(|a| !a.is_image), "{:?}", item.attachments);

    // The uploaded file's server path is trusted and kept as-is.
    let msg = wait_for_message(&store, &session.id, &msg_id).await;
    assert_eq!(
        block_source_path(&msg, &up.id),
        Some(std::fs::canonicalize(up.source_path.unwrap()).unwrap())
    );

    handle.shutdown().await.unwrap();
}

/// A-7: a fork gets its own copies of the source session's attachments, so they stay readable
/// by the fork's runtime and survive deleting the source session.
#[tokio::test]
async fn forked_session_owns_copies_of_attachments() {
    let dir = TempDir::new("horsie-att-a7");
    let handle = start_server(ServerConfig::local_ephemeral(dir.0.clone(), Some(TOKEN.into())))
        .await
        .unwrap();
    let base = handle.base_url();
    let http = Client::new();
    let store = handle.state.store.clone();
    let session = create_demo_session(&http, &base).await;

    let png = b"\x89PNG\r\n\x1a\nfork".to_vec();
    let img_id = horsie_core::new_id();
    let msg_id = send_blocks(
        &http,
        &base,
        &session.id,
        vec![sessions::ContentBlock::Image(sessions::ImageAttachment::new(
            img_id.clone(),
            "image/png".into(),
            b64(&png),
            Some("chart.png".into()),
            None,
        ))],
    )
    .await;
    let original = wait_for_message(&store, &session.id, &msg_id).await;
    let original_path = block_source_path(&original, &img_id).unwrap();
    assert!(original_path.starts_with(session_dir(&dir.0, &session.id)));

    let forked = store
        .fork_session_from_message(&session.id, &msg_id)
        .expect("fork");
    let forked_msgs = store.load_messages(&forked.id).unwrap();
    let forked_path = forked_msgs
        .iter()
        .find_map(|m| block_source_path(m, &img_id))
        .expect("forked image path");
    let fork_dir = session_dir(&dir.0, &forked.id);
    assert_eq!(forked_path.parent(), Some(fork_dir.as_path()));
    assert_eq!(std::fs::read(&forked_path).unwrap(), png);

    let source_id: horsie_core::SessionId = session.id.clone();
    store.delete_session(&source_id).unwrap();
    assert!(!original_path.exists());
    assert_eq!(std::fs::read(&forked_path).unwrap(), png);

    handle.shutdown().await.unwrap();
}

/// A-8: cancelling a queued pending message over HTTP removes both the pending row and its
/// mirrored Comms feed item so no ghost message lingers in Comms.
#[tokio::test]
async fn cancel_pending_message_via_http_removes_comms_ghost_item() {
    let dir = TempDir::new("horsie-att-a8");
    let handle = start_server(ServerConfig::local_ephemeral(dir.0.clone(), Some(TOKEN.into())))
        .await
        .unwrap();
    let base = handle.base_url();
    let http = Client::new();
    let store = handle.state.store.clone();

    let space = store.create_space("Ops").unwrap();
    let bot = store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .unwrap();

    let queued = Message::new(
        horsie_core::Role::User,
        vec![ContentBlock::Text {
            text: "queued message to cancel".into(),
        }],
    );
    store
        .enqueue_pending_message_with_mode(&bot.session_id, &queued, false)
        .unwrap();
    store
        .insert_comms_feed_item(&horsie_extensions::CommsFeedItemRecord {
            id: queued.id.clone(),
            source_kind: "user_to_maintainer".into(),
            created_at: queued.created_at.to_rfc3339(),
            sender_type: "user".into(),
            sender_name: "You".into(),
            sender_icon: None,
            sender_space_id: None,
            sender_space_name: None,
            recipient_alias: "@Ops".into(),
            recipient_space_id: Some(space.id.clone()),
            recipient_space_name: Some(space.name.clone()),
            recipient_session_id: Some(bot.session_id.clone()),
            recipient_session_title: None,
            subject: None,
            body: "queued message to cancel".into(),
            kind: None,
            thread_id: None,
            hop_count: None,
            attachments: Vec::new(),
            routed_by: None,
        })
        .unwrap();

    assert!(store
        .list_comms_feed(None, None, 50)
        .unwrap()
        .iter()
        .any(|i| i.id == queued.id));

    let resp = http
        .delete(format!(
            "{base}/api/v1/sessions/{}/pending/{}",
            bot.session_id, queued.id
        ))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);

    assert!(store.list_pending_messages(&bot.session_id).unwrap().is_empty());
    assert!(
        !store
            .list_comms_feed(None, None, 50)
            .unwrap()
            .iter()
            .any(|i| i.id == queued.id),
        "cancelled queued message must not remain in the Comms feed"
    );

    handle.shutdown().await.unwrap();
}
