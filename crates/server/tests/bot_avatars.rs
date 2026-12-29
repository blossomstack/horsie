use horsie_api::bots::Bot;
use horsie_api::comms::CommsFeedResponse;
use horsie_api::user_inbox::UserInboxListResponse;
use horsie_core::ThinkingLevel;
use horsie_extensions::{
    BUILTIN_HORSIE_BOT_ID, CommsFeedItemRecord, UpsertUserInboxItem, UserInboxKind,
    UserInboxUrgency,
};
use horsie_server::avatar::{MAX_BOT_AVATAR_BYTES, compute_avatar_version};
use horsie_server::{ServerConfig, start_server};
use reqwest::StatusCode;
use std::time::{SystemTime, UNIX_EPOCH};

const SAMPLE_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89";
const SAMPLE_JPEG: &[u8] = b"\xFF\xD8\xFF\xE0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xFF\xD9";
const SAMPLE_WEBP: &[u8] = b"RIFF\x14\x00\x00\x00WEBPVP8 \x08\x00\x00\x00\x00\x00\x00\x00";

fn temp_dir(prefix: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn bot_avatar_http_lifecycle_validation_and_caching() {
    let data_dir = temp_dir("horsie-bot-avatars-http");
    let handle = start_server(ServerConfig::local_ephemeral(
        data_dir.clone(),
        Some("test-avatar-token".to_string()),
    ))
    .await
    .expect("start server");

    let base_url = handle.base_url();
    let token = handle.token().unwrap().to_string();
    let http = reqwest::Client::new();

    // Ensure root bot exists and has no avatar initially.
    handle
        .state
        .store
        .ensure_builtin_ti_bot(ThinkingLevel::Medium)
        .expect("ensure root bot");
    let bot_id = BUILTIN_HORSIE_BOT_ID;
    let initial_bot: Bot = http
        .get(format!("{base_url}/api/v1/bots/{bot_id}"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(initial_bot.has_avatar, Some(false));
    assert!(initial_bot.avatar_url.is_none());
    assert!(initial_bot.avatar_version.is_none());

    // GET when unset -> 404; GET for unknown bot -> 404.
    let resp_404 = http
        .get(format!("{base_url}/api/v1/bots/{bot_id}/avatar"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_404.status(), StatusCode::NOT_FOUND);

    let resp_unknown = http
        .get(format!("{base_url}/api/v1/bots/does-not-exist/avatar"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_unknown.status(), StatusCode::NOT_FOUND);

    // PUT SVG spoofed as image/png -> 400 Bad Request.
    let svg_resp = http
        .put(format!("{base_url}/api/v1/bots/{bot_id}/avatar"))
        .bearer_auth(&token)
        .header("content-type", "image/png")
        .body(b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(svg_resp.status(), StatusCode::BAD_REQUEST);

    // PUT HTML spoofed as image/jpeg -> 400 Bad Request.
    let html_resp = http
        .put(format!("{base_url}/api/v1/bots/{bot_id}/avatar"))
        .bearer_auth(&token)
        .header("content-type", "image/jpeg")
        .body(b"<!DOCTYPE html><html><body>nope</body></html>".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(html_resp.status(), StatusCode::BAD_REQUEST);

    // PUT oversized (> 2 MiB) PNG -> 413 Payload Too Large.
    let mut oversized = vec![0u8; MAX_BOT_AVATAR_BYTES + 1];
    oversized[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    let big_resp = http
        .put(format!("{base_url}/api/v1/bots/{bot_id}/avatar"))
        .bearer_auth(&token)
        .header("content-type", "image/png")
        .body(oversized)
        .send()
        .await
        .unwrap();
    assert_eq!(big_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // PUT valid PNG (even with spoofed text/plain Content-Type) -> 200 OK with sniffed image/png.
    let expected_png_version = compute_avatar_version(SAMPLE_PNG);
    let put_png_resp = http
        .put(format!("{base_url}/api/v1/bots/{bot_id}/avatar"))
        .bearer_auth(&token)
        .header("content-type", "text/plain")
        .body(SAMPLE_PNG.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(put_png_resp.status(), StatusCode::OK);
    let updated: Bot = put_png_resp.json().await.unwrap();
    assert_eq!(updated.has_avatar, Some(true));
    assert_eq!(
        updated.avatar_version.as_deref(),
        Some(expected_png_version.as_str())
    );
    assert_eq!(
        updated.avatar_url.as_deref(),
        Some(format!("/api/v1/bots/{bot_id}/avatar?v={expected_png_version}").as_str())
    );

    // GET avatar -> 200 OK, exact bytes, canonical Content-Type, ETag, Cache-Control, nosniff.
    let get_resp = http
        .get(format!("{base_url}/api/v1/bots/{bot_id}/avatar?v={expected_png_version}"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(get_resp.status(), StatusCode::OK);
    assert_eq!(get_resp.headers().get("content-type").unwrap(), "image/png");
    let expected_etag = format!("\"{expected_png_version}\"");
    assert_eq!(
        get_resp.headers().get("etag").unwrap(),
        expected_etag.as_str()
    );
    assert_eq!(
        get_resp.headers().get("cache-control").unwrap(),
        "private, max-age=300"
    );
    assert_eq!(
        get_resp.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    let body = get_resp.bytes().await.unwrap();
    assert_eq!(body.as_ref(), SAMPLE_PNG);

    // GET with matching If-None-Match -> 304 Not Modified.
    let not_mod = http
        .get(format!("{base_url}/api/v1/bots/{bot_id}/avatar"))
        .bearer_auth(&token)
        .header("if-none-match", &expected_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);

    // GET with weak ETag If-None-Match -> 304 Not Modified.
    let weak_not_mod = http
        .get(format!("{base_url}/api/v1/bots/{bot_id}/avatar"))
        .bearer_auth(&token)
        .header("if-none-match", format!("W/{expected_etag}"))
        .send()
        .await
        .unwrap();
    assert_eq!(weak_not_mod.status(), StatusCode::NOT_MODIFIED);

    // Replace with JPEG & WebP.
    let jpg_bot: Bot = http
        .put(format!("{base_url}/api/v1/bots/{bot_id}/avatar"))
        .bearer_auth(&token)
        .header("content-type", "application/octet-stream")
        .body(SAMPLE_JPEG.to_vec())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        jpg_bot.avatar_version.as_deref(),
        Some(compute_avatar_version(SAMPLE_JPEG).as_str())
    );
    let jpg_get = http
        .get(format!("{base_url}/api/v1/bots/{bot_id}/avatar"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(jpg_get.headers().get("content-type").unwrap(), "image/jpeg");
    assert_eq!(jpg_get.bytes().await.unwrap().as_ref(), SAMPLE_JPEG);

    let webp_bot: Bot = http
        .put(format!("{base_url}/api/v1/bots/{bot_id}/avatar"))
        .bearer_auth(&token)
        .header("content-type", "image/webp")
        .body(SAMPLE_WEBP.to_vec())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        webp_bot.avatar_version.as_deref(),
        Some(compute_avatar_version(SAMPLE_WEBP).as_str())
    );
    let webp_get = http
        .get(format!("{base_url}/api/v1/bots/{bot_id}/avatar"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        webp_get.headers().get("content-type").unwrap(),
        "image/webp"
    );
    assert_eq!(webp_get.bytes().await.unwrap().as_ref(), SAMPLE_WEBP);

    // DELETE clears avatar and reverts to emoji.
    let del_resp = http
        .delete(format!("{base_url}/api/v1/bots/{bot_id}/avatar"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);
    let cleared: Bot = del_resp.json().await.unwrap();
    assert_eq!(cleared.has_avatar, Some(false));
    assert!(cleared.avatar_url.is_none());
    assert!(cleared.avatar_version.is_none());

    let after_delete = http
        .get(format!("{base_url}/api/v1/bots/{bot_id}/avatar"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(after_delete.status(), StatusCode::NOT_FOUND);

    handle.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn bot_avatar_populates_comms_feed_and_user_inbox() {
    let data_dir = temp_dir("horsie-bot-avatars-feed-inbox");
    let handle = start_server(ServerConfig::local_ephemeral(
        data_dir.clone(),
        Some("test-avatar-feed-token".to_string()),
    ))
    .await
    .expect("start server");

    let base_url = handle.base_url();
    let token = handle.token().unwrap().to_string();
    let http = reqwest::Client::new();

    // Create a space and its maintainer bot.
    let space = handle.state.store.create_space("Design").unwrap();
    let bot = handle
        .state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .unwrap();

    // Upload avatar for the space bot.
    let updated_bot: Bot = http
        .put(format!("{base_url}/api/v1/bots/{}/avatar", bot.id))
        .bearer_auth(&token)
        .header("content-type", "image/png")
        .body(SAMPLE_PNG.to_vec())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let expected_url = updated_bot.avatar_url.clone().expect("avatar_url");

    // Insert a bot-authored comms feed item and a user-authored comms feed item.
    let now = chrono::Utc::now().to_rfc3339();
    handle
        .state
        .store
        .insert_comms_feed_item(&CommsFeedItemRecord {
            id: "comms-bot-1".to_string(),
            source_kind: "maintainer_to_user".to_string(),
            created_at: now.clone(),
            sender_type: "bot".to_string(),
            sender_name: bot.name.clone(),
            sender_icon: Some(bot.icon.clone()),
            sender_space_id: Some(space.id.clone()),
            sender_space_name: Some(space.name.clone()),
            recipient_alias: "You".to_string(),
            recipient_space_id: None,
            recipient_space_name: None,
            recipient_session_id: None,
            recipient_session_title: None,
            subject: None,
            body: "Design update ready".to_string(),
            kind: None,
            thread_id: None,
            hop_count: None,
            attachments: Vec::new(),
            routed_by: None,
        })
        .unwrap();
    handle
        .state
        .store
        .insert_comms_feed_item(&CommsFeedItemRecord {
            id: "comms-user-1".to_string(),
            source_kind: "user_to_maintainer".to_string(),
            created_at: now,
            sender_type: "user".to_string(),
            sender_name: "You".to_string(),
            sender_icon: None,
            sender_space_id: Some(space.id.clone()),
            sender_space_name: Some(space.name.clone()),
            recipient_alias: "@Design".to_string(),
            recipient_space_id: Some(space.id.clone()),
            recipient_space_name: Some(space.name.clone()),
            recipient_session_id: None,
            recipient_session_title: None,
            subject: None,
            body: "Looks great".to_string(),
            kind: None,
            thread_id: None,
            hop_count: None,
            attachments: Vec::new(),
            routed_by: None,
        })
        .unwrap();

    let feed: CommsFeedResponse = http
        .get(format!("{base_url}/api/v1/comms/feed?space_id={}&limit=20", space.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let bot_msg = feed
        .items
        .iter()
        .find(|i| i.id == "comms-bot-1")
        .expect("bot msg");
    let user_msg = feed
        .items
        .iter()
        .find(|i| i.id == "comms-user-1")
        .expect("user msg");
    assert_eq!(
        bot_msg.sender_avatar_url.as_deref(),
        Some(expected_url.as_str())
    );
    assert!(user_msg.sender_avatar_url.is_none());

    // Create two user inbox items: one with explicit bot_id, one relying on space maintainer fallback.
    handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space.id.clone(),
            bot_id: Some(bot.id.clone()),
            session_id: Some(bot.session_id.clone()),
            title: "Explicit bot item".to_string(),
            summary: "Summary 1".to_string(),
            kind: UserInboxKind::Review,
            urgency: UserInboxUrgency::Normal,
            link: None,
            dedup_key: Some("k1".to_string()),
        })
        .unwrap();
    handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space.id.clone(),
            bot_id: None,
            session_id: None,
            title: "Fallback space bot item".to_string(),
            summary: "Summary 2".to_string(),
            kind: UserInboxKind::Action,
            urgency: UserInboxUrgency::Normal,
            link: None,
            dedup_key: Some("k2".to_string()),
        })
        .unwrap();

    let inbox: UserInboxListResponse = http
        .get(format!("{base_url}/api/v1/user-inbox?status=open&space_id={}", space.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(inbox.items.len(), 2);
    for item in &inbox.items {
        assert_eq!(item.avatar_url.as_deref(), Some(expected_url.as_str()));
    }

    // Clear avatar -> both Comms feed and User Inbox dynamically return None.
    let del_status = http
        .delete(format!("{base_url}/api/v1/bots/{}/avatar", bot.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(del_status, StatusCode::OK);

    let feed_after: CommsFeedResponse = http
        .get(format!("{base_url}/api/v1/comms/feed?space_id={}&limit=20", space.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let bot_msg_after = feed_after
        .items
        .iter()
        .find(|i| i.id == "comms-bot-1")
        .unwrap();
    assert!(bot_msg_after.sender_avatar_url.is_none());

    let inbox_after: UserInboxListResponse = http
        .get(format!("{base_url}/api/v1/user-inbox?status=open&space_id={}", space.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for item in &inbox_after.items {
        assert!(item.avatar_url.is_none());
    }

    handle.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&data_dir);
}
