use reqwest::Client;
use std::path::PathBuf;
use std::time::Duration;
use horsie_api::comms::{CommsFeedResponse, SendCommsMessageRequest, SendCommsMessageResponse};
use horsie_api::events::ServerEvent;
use horsie_core::ThinkingLevel;
use horsie_extensions::{InterSpaceMessageKind, NewInterSpaceMessage, ROOT_SPACE_ID};
use horsie_server::{ServerConfig, start_server};
use tokio::sync::broadcast;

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

async fn next_matching(
    rx: &mut broadcast::Receiver<ServerEvent>,
    pred: impl Fn(&ServerEvent) -> bool,
) -> ServerEvent {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let ev = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("timed out waiting for SSE event")
            .expect("event channel closed");
        if pred(&ev) {
            return ev;
        }
    }
}

#[tokio::test]
async fn comms_send_single_multi_all_and_live_sse() {
    let dir = TempDir::new("ti-comms-group-chat");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    let state = handle.state.clone();
    let store = state.store.clone();
    let mut sse_rx = state.event_tx.subscribe();

    let ti_bot = store
        .ensure_builtin_ti_bot(ThinkingLevel::Medium)
        .expect("ensure Horsie root bot");
    let infra = store.create_space("Infra").expect("create infra");
    let infra_bot = store
        .ensure_space_bot(&infra.id, ThinkingLevel::Medium)
        .expect("ensure infra bot");
    let mkt = store.create_space("Marketing").expect("create mkt");
    let mkt_bot = store
        .ensure_space_bot(&mkt.id, ThinkingLevel::Medium)
        .expect("ensure mkt bot");

    let base_url = format!("http://{}", handle.local_addr);
    let http = Client::new();

    // 1. Unknown explicit target alias -> 400
    let resp = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            Some("@Unknown".to_string()),
            None,
            "hello nobody".to_string(),
            None,
        ))
        .send()
        .await
        .expect("send request");
    assert_eq!(resp.status().as_u16(), 400);

    // 2. Empty remaining body -> 400
    let resp = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            "@Infra".to_string(),
            None,
        ))
        .send()
        .await
        .expect("send request");
    assert_eq!(resp.status().as_u16(), 400);

    // 3. Single @Space send + live SSE CommsFeedItemCreated
    let resp = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            "@Infra check deploys".to_string(),
            None,
        ))
        .send()
        .await
        .expect("send single @Infra");
    assert_eq!(resp.status().as_u16(), 202);
    let single_resp: SendCommsMessageResponse = resp.json().await.expect("parse single response");
    assert!(single_resp.ok);
    assert_eq!(single_resp.deliveries.len(), 1);
    let d0 = &single_resp.deliveries[0];
    assert_eq!(d0.space_id, infra.id);
    assert_eq!(d0.session_id, infra_bot.session_id);
    assert_eq!(d0.item.body, "check deploys");
    assert_eq!(d0.item.recipient_alias, "@Infra");

    let sse = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e) if e.item.id == d0.item.id)
    })
    .await;
    match sse {
        ServerEvent::CommsFeedItemCreated(e) => {
            assert_eq!(e.item.created_at, d0.item.created_at);
        }
        _ => panic!("expected CommsFeedItemCreated"),
    }

    // 4. Multiple @SpaceA @SpaceB with dedup
    let resp = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            "@infra @Marketing @INFRA sync up".to_string(),
            None,
        ))
        .send()
        .await
        .expect("send multi");
    assert_eq!(resp.status().as_u16(), 202);
    let multi_resp: SendCommsMessageResponse = resp.json().await.expect("parse multi response");
    assert!(multi_resp.ok);
    assert_eq!(multi_resp.deliveries.len(), 2);
    let target_ids: Vec<&str> = multi_resp
        .deliveries
        .iter()
        .map(|d| d.space_id.as_str())
        .collect();
    assert_eq!(target_ids, vec![infra.id.as_str(), mkt.id.as_str()]);
    assert!(multi_resp.deliveries.iter().all(|d| d.item.body == "sync up"));

    // 5. @all broadcast targets Ti + all active spaces
    let resp = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            "@all status check".to_string(),
            None,
        ))
        .send()
        .await
        .expect("send @all");
    assert_eq!(resp.status().as_u16(), 202);
    let all_resp: SendCommsMessageResponse = resp.json().await.expect("parse @all response");
    assert!(all_resp.ok);
    assert_eq!(all_resp.deliveries.len(), 3);
    let all_ids: Vec<&str> = all_resp
        .deliveries
        .iter()
        .map(|d| d.space_id.as_str())
        .collect();
    assert!(all_ids.contains(&ROOT_SPACE_ID));
    assert!(all_ids.contains(&infra.id.as_str()));
    assert!(all_ids.contains(&mkt.id.as_str()));
    assert!(all_resp.deliveries.iter().all(|d| d.item.body == "status check"));

    // 6. Explicit targetSpaceId for __ti_root__
    let resp = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            Some(ROOT_SPACE_ID.to_string()),
            None,
            None,
            None,
            "Direct ping to Ti".to_string(),
            None,
        ))
        .send()
        .await
        .expect("send to __ti_root__");
    assert_eq!(resp.status().as_u16(), 202);
    let root_resp: SendCommsMessageResponse = resp.json().await.expect("parse root response");
    assert_eq!(root_resp.deliveries.len(), 1);
    assert_eq!(root_resp.deliveries[0].session_id, ti_bot.session_id);
    assert_eq!(root_resp.deliveries[0].item.recipient_alias, "@Horsie");

    // 6b. Mentioning @Horsie and legacy @Ti in message body both resolve to root space
    for mention_msg in ["@Horsie status check", "@Ti legacy status check"] {
        let resp = http
            .post(format!("{base_url}/api/v1/comms/send"))
            .bearer_auth("test-token")
            .json(&SendCommsMessageRequest::new(
                None,
                None,
                None,
                None,
                mention_msg.to_string(),
                None,
            ))
            .send()
            .await
            .expect("send root mention");
        assert_eq!(resp.status().as_u16(), 202, "failed for {mention_msg}");
        let m_resp: SendCommsMessageResponse = resp.json().await.expect("parse mention response");
        assert_eq!(m_resp.deliveries.len(), 1);
        assert_eq!(m_resp.deliveries[0].session_id, ti_bot.session_id);
        assert_eq!(m_resp.deliveries[0].item.recipient_alias, "@Horsie");
    }

    // 7. Inter-space message emits CommsFeedItemCreated too
    let rec = store
        .insert_inter_space_message(NewInterSpaceMessage {
            id: None,
            thread_id: Some("t-sse".into()),
            from_space_id: infra.id.clone(),
            from_bot_id: Some(infra_bot.id.clone()),
            to_space_id: mkt.id.clone(),
            to_bot_id: Some(mkt_bot.id.clone()),
            kind: InterSpaceMessageKind::Info,
            subject: "Launch ready".into(),
            body: "All green".into(),
            hop_count: 1,
        })
        .expect("insert inter-space");
    state.emit_inter_space_message_created(&rec);
    let inter_sse = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e) if e.item.id == rec.id)
    })
    .await;
    assert!(matches!(
        inter_sse,
        ServerEvent::CommsFeedItemCreated(e)
            if e.item.source_kind == "inter_space" && e.item.sender_name == "Infra"
    ));

    // 8. Unified feed endpoint includes our inter-space item
    let feed_resp: CommsFeedResponse = http
        .get(format!("{base_url}/api/v1/comms/feed?thread_id=t-sse&limit=50"))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get feed")
        .json()
        .await
        .expect("parse feed");
    assert_eq!(feed_resp.items.len(), 1);
    assert_eq!(feed_resp.items[0].id, rec.id);
    assert_eq!(feed_resp.items[0].sender_name, "Infra");
    assert_eq!(feed_resp.items[0].recipient_alias, "@Marketing");

    let _ = handle.shutdown().await;
}

#[tokio::test]
async fn comms_feed_excludes_bot_delegated_and_legacy_session_prompts() {
    let dir = TempDir::new("ti-comms-origin-filter");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    let state = handle.state.clone();
    let store = state.store.clone();
    let mut sse_rx = state.event_tx.subscribe();

    let infra = store.create_space("Infra").expect("create infra");
    let _infra_bot = store
        .ensure_space_bot(&infra.id, ThinkingLevel::Medium)
        .expect("ensure infra bot");
    let coding_sess = store
        .create_session_in_space(&infra.id, Some("Origin test".into()), "demo", "demo-1")
        .expect("create coding session");

    let base_url = format!("http://{}", handle.local_addr);
    let http = Client::new();

    // 1. Human message sent via HTTP POST /api/v1/sessions/{id}/messages -> emits SSE & persists origin = "human"
    let resp = http
        .post(format!("{base_url}/api/v1/sessions/{}/messages", coding_sess.id))
        .bearer_auth("test-token")
        .json(&serde_json::json!({ "text": "Human coding prompt" }))
        .send()
        .await
        .expect("send human session message");
    assert_eq!(resp.status().as_u16(), 202);
    let body: serde_json::Value = resp.json().await.expect("parse send response");
    let human_msg_id = body["messageId"].as_str().expect("messageId").to_string();

    let sse = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e) if e.item.id == human_msg_id)
    })
    .await;
    assert!(matches!(
        sse,
        ServerEvent::CommsFeedItemCreated(e) if e.item.source_kind == "user_to_session"
    ));

    // 2. Maintainer-delegated message (same path as TiStateChange::SendSessionMessage) -> NO SSE
    let (delegated_id, _, _, _) = state
        .send_or_queue_content_message_with_origin(
            &coding_sess.id,
            vec![horsie_core::ContentBlock::Text {
                text: "Delegated by maintainer".to_string(),
            }],
            None,
            false,
            None,
            Some(horsie_core::MESSAGE_ORIGIN_BOT_DELEGATED),
        )
        .expect("send delegated message");

    let got_delegated_sse = tokio::time::timeout(Duration::from_millis(250), async {
        loop {
            match sse_rx.recv().await {
                Ok(ServerEvent::CommsFeedItemCreated(e)) if e.item.id == delegated_id => {
                    return true;
                }
                Ok(_) => continue,
                Err(_) => return false,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        !got_delegated_sse,
        "bot_delegated coding-session prompt must not emit CommsFeedItemCreated SSE"
    );

    // 3. Persist legacy untagged message directly to verify feed filtering
    let legacy_msg = horsie_core::Message::user_text("Legacy untagged prompt");
    store
        .append_message(&coding_sess.id, &legacy_msg)
        .expect("append legacy msg");

    let feed_resp: CommsFeedResponse = http
        .get(format!("{base_url}/api/v1/comms/feed?space_id={}&limit=50", infra.id))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get feed")
        .json()
        .await
        .expect("parse feed");

    assert!(
        feed_resp.items.iter().all(|i| i.id != delegated_id),
        "bot_delegated message must be excluded from comms feed"
    );
    assert!(
        feed_resp.items.iter().all(|i| i.id != legacy_msg.id),
        "legacy untagged coding-session message must be excluded from comms feed"
    );

    let _ = handle.shutdown().await;
}

#[tokio::test]
async fn comms_attachments_upload_serve_send_and_feed() {
    use reqwest::header;
    use horsie_api::comms::UploadCommsAttachmentResponse;

    let dir = TempDir::new("ti-comms-attachments");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    let state = handle.state.clone();
    let store = state.store.clone();
    let mut sse_rx = state.event_tx.subscribe();

    let _ti_bot = store
        .ensure_builtin_ti_bot(ThinkingLevel::Medium)
        .expect("ensure Horsie root bot");
    let infra = store.create_space("Infra").expect("create infra");
    let infra_bot = store
        .ensure_space_bot(&infra.id, ThinkingLevel::Medium)
        .expect("ensure infra bot");
    let mkt = store.create_space("Marketing").expect("create mkt");
    let mkt_bot = store
        .ensure_space_bot(&mkt.id, ThinkingLevel::Medium)
        .expect("ensure mkt bot");

    // Configure demo target so bot turns execute and persist user messages with attachments.
    let demo_target = horsie_core::AgentTarget::native("demo", "demo-default");
    for sess_id in [&_ti_bot.session_id, &infra_bot.session_id, &mkt_bot.session_id] {
        store
            .set_session_target(sess_id, &demo_target)
            .expect("set demo target on bot session");
    }
    state
        .settings
        .update(|s| {
            s.default_target = Some(demo_target.clone());
        })
        .expect("set global default target");

    let base_url = format!("http://{}", handle.local_addr);
    let http = Client::new();

    // 1. Empty upload -> 400
    let empty_resp = http
        .post(format!("{base_url}/api/v1/comms/attachments"))
        .bearer_auth("test-token")
        .header(header::CONTENT_TYPE, "image/png")
        .header("x-filename", "empty.png")
        .body(Vec::<u8>::new())
        .send()
        .await
        .expect("upload empty");
    assert_eq!(empty_resp.status().as_u16(), 400);

    // 2. Upload an image attachment with traversal filename -> sanitized inside attachments/comms
    let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x01, 0x02];
    let img_resp = http
        .post(format!("{base_url}/api/v1/comms/attachments"))
        .bearer_auth("test-token")
        .header(header::CONTENT_TYPE, "image/png; charset=binary")
        .header("x-filename", "../../etc/screenshot.png")
        .body(png_bytes.clone())
        .send()
        .await
        .expect("upload png");
    assert_eq!(img_resp.status().as_u16(), 201);
    let img_uploaded: UploadCommsAttachmentResponse = img_resp.json().await.expect("parse upload");
    let img = img_uploaded.attachment;
    assert_eq!(img.filename, "screenshot.png");
    assert_eq!(img.mime_type, "image/png");
    assert_eq!(img.size_bytes, png_bytes.len() as i64);
    assert!(img.is_image);
    assert_eq!(img.url, format!("/api/v1/comms/attachments/{}", img.id));

    // 3. Unauthenticated GET -> 401
    let unauth_resp = http
        .get(format!("{base_url}{}", img.url))
        .send()
        .await
        .expect("unauth get");
    assert_eq!(unauth_resp.status().as_u16(), 401);

    // 4. Path-traversal ID rejection -> 400
    let trav_resp = http
        .get(format!("{base_url}/api/v1/comms/attachments/..%2F..%2Fetc%2Fpasswd"))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("traversal get");
    assert!(
        trav_resp.status().as_u16() == 400 || trav_resp.status().as_u16() == 404,
        "unexpected status for traversal id: {}",
        trav_resp.status()
    );
    let dot_id_resp = http
        .get(format!("{base_url}/api/v1/comms/attachments/bad.id"))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("dot id get");
    assert_eq!(dot_id_resp.status().as_u16(), 400);

    // 5. Authenticated GET serves image with nosniff and inline Content-Disposition
    let get_img = http
        .get(format!("{base_url}{}", img.url))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get uploaded png");
    assert_eq!(get_img.status().as_u16(), 200);
    assert_eq!(
        get_img.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(
        get_img
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );
    let disp = get_img
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(disp.starts_with("inline;"), "unexpected disposition: {disp}");
    let fetched_bytes = get_img.bytes().await.expect("read png bytes");
    assert_eq!(fetched_bytes.as_ref(), png_bytes.as_slice());

    // 6. Upload a non-image file and verify attachment Content-Disposition
    let txt_bytes = b"deploy log line 1\ndeploy log line 2\n".to_vec();
    let txt_uploaded: UploadCommsAttachmentResponse = http
        .post(format!("{base_url}/api/v1/comms/attachments"))
        .bearer_auth("test-token")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header("x-filename", "deploy.txt")
        .body(txt_bytes.clone())
        .send()
        .await
        .expect("upload txt")
        .error_for_status()
        .expect("upload txt 2xx")
        .json()
        .await
        .expect("parse txt upload");
    let txt = txt_uploaded.attachment;
    assert!(!txt.is_image);
    assert_eq!(txt.mime_type, "text/plain");
    let get_txt = http
        .get(format!("{base_url}{}", txt.url))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get txt");
    assert_eq!(get_txt.status().as_u16(), 200);
    assert!(
        get_txt
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("attachment;"),
        "non-image should use attachment Content-Disposition"
    );

    // 6b. SVG image must NEVER be served inline (XSS prevention) and must have nosniff
    let svg_bytes = b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec();
    let svg_uploaded: UploadCommsAttachmentResponse = http
        .post(format!("{base_url}/api/v1/comms/attachments"))
        .bearer_auth("test-token")
        .header(header::CONTENT_TYPE, "image/svg+xml")
        .header("x-filename", "icon.svg")
        .body(svg_bytes)
        .send()
        .await
        .expect("upload svg")
        .error_for_status()
        .expect("upload svg 2xx")
        .json()
        .await
        .expect("parse svg upload");
    let svg = svg_uploaded.attachment;
    assert!(!svg.is_image, "image/svg+xml must not be marked as safe raster image");
    let get_svg = http
        .get(format!("{base_url}{}", svg.url))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get svg");
    assert_eq!(get_svg.status().as_u16(), 200);
    assert_eq!(
        get_svg
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );
    let svg_disp = get_svg
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        svg_disp.starts_with("attachment;"),
        "image/svg+xml must use attachment Content-Disposition, got: {svg_disp}"
    );

    // 6c. Unknown attachment_ids on POST /api/v1/comms/send must return 400 Bad Request
    let bad_att_resp = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            "@Infra check".to_string(),
            Some(vec!["nonexistent-attachment-id".to_string()]),
        ))
        .send()
        .await
        .expect("send with unknown attachment id");
    assert_eq!(bad_att_resp.status().as_u16(), 400);

    // 7. Send @Infra + image attachment with EMPTY caption text -> 202 + SSE + persisted Image block + feed
    let send_resp: SendCommsMessageResponse = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            "@Infra".to_string(),
            Some(vec![img.id.clone()]),
        ))
        .send()
        .await
        .expect("send image-only @Infra")
        .error_for_status()
        .expect("send image-only 2xx")
        .json()
        .await
        .expect("parse send response");
    assert_eq!(send_resp.deliveries.len(), 1);
    let d0 = &send_resp.deliveries[0];
    assert_eq!(d0.item.body, "");
    let d0_atts = d0.item.attachments.as_ref().expect("delivery attachments");
    assert_eq!(d0_atts.len(), 1);
    assert_eq!(d0_atts[0].id, img.id);
    assert_eq!(d0_atts[0].url, img.url);
    assert!(d0_atts[0].is_image);

    let sse = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e) if e.item.id == d0.item.id)
    })
    .await;
    match sse {
        ServerEvent::CommsFeedItemCreated(e) => {
            assert_eq!(e.item.body, "");
            let sse_atts = e.item.attachments.as_ref().expect("SSE attachments");
            assert_eq!(sse_atts.len(), 1);
            assert_eq!(sse_atts[0].id, img.id);
            assert_eq!(sse_atts[0].url, img.url);
        }
        _ => panic!("expected CommsFeedItemCreated"),
    }

    // Verify persisted message in Infra bot session contains ContentBlock::Image
    // (message persistence runs asynchronously in the spawned turn task after SSE emit).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let found_img_msg = loop {
        let infra_msgs = store
            .load_messages(&infra_bot.session_id)
            .expect("load infra bot messages");
        if let Some(msg) = infra_msgs.into_iter().find(|m| m.id == d0.item.id) {
            break msg;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for image-only message to persist"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert!(found_img_msg.content.iter().any(|b| matches!(
        b,
        horsie_core::ContentBlock::Image(i) if i.id == img.id && i.media_type == "image/png"
    )));

    // 8. Send @all + file attachment with caption text -> delivered to all 3 bots
    let all_resp: SendCommsMessageResponse = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            "@all check logs".to_string(),
            Some(vec![txt.id.clone()]),
        ))
        .send()
        .await
        .expect("send @all with file")
        .error_for_status()
        .expect("send @all 2xx")
        .json()
        .await
        .expect("parse @all response");
    assert_eq!(all_resp.deliveries.len(), 3);
    assert!(all_resp.deliveries.iter().all(|d| {
        d.item
            .attachments
            .as_ref()
            .is_some_and(|a| a.len() == 1 && a[0].id == txt.id)
    }));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let mkt_msgs = store
            .load_messages(&mkt_bot.session_id)
            .expect("load mkt bot messages");
        if mkt_msgs.iter().any(|m| {
            m.content.iter().any(|b| {
                matches!(
                    b,
                    horsie_core::ContentBlock::File(f) if f.id == txt.id && f.filename == "deploy.txt"
                )
            })
        }) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for file message to persist in Marketing bot session"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // 9. GET /api/v1/comms/feed includes image-only and file messages with attachments
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let feed_resp: CommsFeedResponse = loop {
        let resp: CommsFeedResponse = http
            .get(format!("{base_url}/api/v1/comms/feed?space_id={}&limit=50", infra.id))
            .bearer_auth("test-token")
            .send()
            .await
            .expect("get feed")
            .error_for_status()
            .expect("get feed 2xx")
            .json()
            .await
            .expect("parse feed");
        if resp.items.iter().any(|i| i.id == d0.item.id)
            && resp.items.iter().any(|i| i.body == "check logs")
        {
            break resp;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for attachment messages in comms feed"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let feed_img = feed_resp
        .items
        .iter()
        .find(|i| i.id == d0.item.id)
        .expect("image-only item present in feed");
    assert_eq!(
        feed_img.attachments.as_ref().map(|a| a[0].id.as_str()),
        Some(img.id.as_str())
    );
    let feed_txt = feed_resp
        .items
        .iter()
        .find(|i| i.body == "check logs")
        .expect("file item present in feed");
    assert_eq!(
        feed_txt.attachments.as_ref().map(|a| a[0].id.as_str()),
        Some(txt.id.as_str())
    );

    let _ = handle.shutdown().await;
}

#[tokio::test]
async fn comms_feed_survives_compaction_and_emits_compaction_indicator_sse() {
    let dir = TempDir::new("ti-comms-compact-sse");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    let state = handle.state.clone();
    let store = state.store.clone();
    let mut sse_rx = state.event_tx.subscribe();

    let infra = store.create_space("Infra").expect("create infra");
    let infra_bot = store
        .ensure_space_bot(&infra.id, ThinkingLevel::Medium)
        .expect("ensure infra bot");

    let base_url = format!("http://{}", handle.local_addr);
    let http = Client::new();

    // 1. Send a real human message via POST /api/v1/comms/send
    let resp = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            "@Infra Check staging health before deploy".to_string(),
            None,
        ))
        .send()
        .await
        .expect("send comms message");
    assert_eq!(resp.status().as_u16(), 202);
    let send_resp: SendCommsMessageResponse = resp.json().await.expect("parse send response");
    let human_id = send_resp.deliveries[0].item.id.clone();

    // Wait for the human SSE event so we know it was persisted into comms_feed_items.
    let _ = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e) if e.item.id == human_id)
    })
    .await;

    // Seed enough messages in JSONL + a persisted maintainer reply so compaction compacts older turns.
    let reply_msg = horsie_core::Message::new(
        horsie_core::Role::Assistant,
        vec![horsie_core::ContentBlock::Text {
            text: "Staging is green and ready.".into(),
        }],
    );
    let reply_id = reply_msg.id.clone();
    store
        .append_message(&infra_bot.session_id, &reply_msg)
        .expect("append reply");
    store
        .insert_comms_feed_item(&horsie_extensions::CommsFeedItemRecord {
            id: reply_id.clone(),
            source_kind: "maintainer_to_user".into(),
            created_at: reply_msg.created_at.to_rfc3339(),
            sender_type: "bot".into(),
            sender_name: "Infra".into(),
            sender_icon: Some(infra_bot.icon.clone()),
            sender_space_id: Some(infra.id.clone()),
            sender_space_name: Some("Infra".into()),
            recipient_alias: "@You".into(),
            recipient_space_id: None,
            recipient_space_name: None,
            recipient_session_id: Some(infra_bot.session_id.clone()),
            recipient_session_title: None,
            subject: None,
            body: "Staging is green and ready.".into(),
            kind: None,
            thread_id: None,
            hop_count: None,
            attachments: Vec::new(),
            routed_by: None,
        })
        .expect("insert reply feed item");

    for i in 0..4 {
        let mut sys_msg = horsie_core::Message::user_text(format!("System wake-up {i}"));
        sys_msg.origin = Some(horsie_core::MESSAGE_ORIGIN_SYSTEM_INBOX.to_string());
        store
            .append_message(&infra_bot.session_id, &sys_msg)
            .expect("append sys msg");
    }

    // Also verify sending a non-human origin message directly via ServerState never emits/persists "You".
    let (sys_live_id, _, _, _) = state
        .send_or_queue_content_message_with_origin(
            &infra_bot.session_id,
            vec![horsie_core::ContentBlock::Text {
                text: "Automated system inbox notification".into(),
            }],
            None,
            false,
            None,
            Some(horsie_core::MESSAGE_ORIGIN_SYSTEM_INBOX),
        )
        .expect("send system_inbox message");

    // 2. Compact the maintainer bot session via HTTP POST /api/v1/sessions/{id}/compact
    let compact_resp = http
        .post(format!(
            "{base_url}/api/v1/sessions/{}/compact",
            infra_bot.session_id
        ))
        .bearer_auth("test-token")
        .json(&serde_json::json!({ "keepRecent": 2 }))
        .send()
        .await
        .expect("compact session");
    assert_eq!(compact_resp.status().as_u16(), 200);

    // 3. Verify live SSE emits the brief compaction system indicator (NOT "You")
    let compact_sse = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e) if e.item.source_kind == "compaction")
    })
    .await;
    let compact_item_id = match compact_sse {
        ServerEvent::CommsFeedItemCreated(e) => {
            assert_eq!(e.item.source_kind, "compaction");
            assert_eq!(e.item.sender_type, "system");
            assert_eq!(e.item.sender_name, "System");
            assert_eq!(e.item.recipient_alias, "@Infra");
            assert!(
                e.item.body.starts_with("Compacted "),
                "unexpected compaction body: {}",
                e.item.body
            );
            e.item.id
        }
        _ => panic!("expected CommsFeedItemCreated"),
    };

    // 4. Verify GET /api/v1/comms/feed still returns the earlier human message + maintainer reply
    //    AND the new compaction system indicator, and NEVER the system_inbox message.
    let feed_resp: CommsFeedResponse = http
        .get(format!(
            "{base_url}/api/v1/comms/feed?space_id={}&limit=50",
            infra.id
        ))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get feed after compaction")
        .error_for_status()
        .expect("get feed 2xx")
        .json()
        .await
        .expect("parse feed");

    assert!(
        feed_resp
            .items
            .iter()
            .any(|i| i.id == human_id && i.sender_type == "user" && i.sender_name == "You"),
        "human message must survive compaction in comms feed: {:#?}",
        feed_resp.items
    );
    assert!(
        feed_resp
            .items
            .iter()
            .any(|i| i.id == reply_id && i.sender_type == "bot" && i.source_kind == "maintainer_to_user"),
        "maintainer reply must survive compaction in comms feed: {:#?}",
        feed_resp.items
    );
    assert!(
        feed_resp.items.iter().any(|i| {
            i.id == compact_item_id
                && i.source_kind == "compaction"
                && i.sender_type == "system"
                && i.sender_name == "System"
        }),
        "compaction system indicator must be persisted in comms feed: {:#?}",
        feed_resp.items
    );
    assert!(
        feed_resp.items.iter().all(|i| i.id != sys_live_id),
        "system_inbox message must never appear in comms feed"
    );

    // 5. Verify GET /api/v1/sessions/{id}/messages still returns ALL pre-compaction messages
    //    intact (append-only JSONL), while load_active_context returns only the compacted window.
    let msgs_resp: horsie_api::sessions::MessageListResponse = http
        .get(format!(
            "{base_url}/api/v1/sessions/{}/messages",
            infra_bot.session_id
        ))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get session messages after compaction")
        .error_for_status()
        .expect("get session messages 2xx")
        .json()
        .await
        .expect("parse session messages");
    assert_eq!(
        msgs_resp.messages.len(),
        5,
        "all 5 pre-compaction JSONL messages must remain in GET /sessions/{{id}}/messages"
    );
    assert!(
        msgs_resp.messages.iter().any(|m| m.id == reply_id),
        "earlier maintainer reply must remain in GET /sessions/{{id}}/messages after compaction"
    );
    let active_ctx = state
        .store
        .load_active_context(&infra_bot.session_id)
        .expect("load active context");
    assert_eq!(active_ctx.len(), 3, "1 compaction summary + 2 keep_recent");
    assert_eq!(
        active_ctx[0].origin.as_deref(),
        Some(horsie_core::MESSAGE_ORIGIN_COMPACTION)
    );
    assert!(active_ctx.iter().all(|m| m.id != reply_id));

    let _ = handle.shutdown().await;
}

#[tokio::test]
async fn ti_state_bridge_dispatches_bot_delegated_prompt_even_when_drive_sessions_is_false() {
    let dir = TempDir::new("ti-comms-bridge-delegated");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    let state = handle.state.clone();
    let store = state.store.clone();
    let mut sse_rx = state.event_tx.subscribe();

    let infra = store.create_space("Infra").expect("create infra");
    let coding_sess = store
        .create_session_in_space(&infra.id, Some("Delegated task".into()), "demo", "demo-1")
        .expect("create coding session");

    // Attach a bridge configured like desktop embedded mode (`drive_sessions = false`).
    let (tx, rx) = tokio::sync::broadcast::channel(16);
    state.spawn_ti_state_bridge(rx, false);

    tx.send(horsie_server::ti_tools::TiStateChange::SendSessionMessage {
        space_id: infra.id.clone(),
        session_id: coding_sess.id.clone(),
        prompt: "Implement delegated feature".to_string(),
    })
    .expect("send TiStateChange::SendSessionMessage");

    // Wait for the delegated message to persist into JSONL with `MESSAGE_ORIGIN_BOT_DELEGATED`.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let delegated_msg = loop {
        let msgs = store.load_messages(&coding_sess.id).unwrap_or_default();
        if let Some(m) = msgs.into_iter().find(|m| {
            m.role == horsie_core::Role::User
                && horsie_extensions::extract_visible_text(m) == "Implement delegated feature"
        }) {
            break m;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for delegated prompt to execute via spawn_ti_state_bridge(false)"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(
        delegated_msg.origin.as_deref(),
        Some(horsie_core::MESSAGE_ORIGIN_BOT_DELEGATED)
    );

    // Must NOT emit a CommsFeedItemCreated SSE event for the bot-delegated prompt.
    let got_sse = tokio::time::timeout(Duration::from_millis(250), async {
        loop {
            match sse_rx.recv().await {
                Ok(ServerEvent::CommsFeedItemCreated(e)) if e.item.id == delegated_msg.id => {
                    return true;
                }
                Ok(_) => continue,
                Err(_) => return false,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        !got_sse,
        "bot-delegated prompt via desktop embedded bridge must not emit CommsFeedItemCreated SSE"
    );

    // Must NOT appear in GET /api/v1/comms/feed as "You".
    let base_url = format!("http://{}", handle.local_addr);
    let http = Client::new();
    let feed_resp: CommsFeedResponse = http
        .get(format!(
            "{base_url}/api/v1/comms/feed?space_id={}&limit=50",
            infra.id
        ))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get feed")
        .error_for_status()
        .expect("get feed 2xx")
        .json()
        .await
        .expect("parse feed");
    assert!(
        feed_resp.items.iter().all(|i| i.id != delegated_msg.id),
        "bot-delegated prompt must never appear in comms feed: {:#?}",
        feed_resp.items
    );

    let _ = handle.shutdown().await;
}

#[tokio::test]
async fn comms_send_grouped_bubble_for_multi_and_all_and_dedup_single() {
    let dir = TempDir::new("ti-comms-grouped-send");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    let state = handle.state.clone();
    let store = state.store.clone();
    let mut sse_rx = state.event_tx.subscribe();

    let horsie_bot = store
        .ensure_builtin_ti_bot(ThinkingLevel::Medium)
        .expect("ensure horsie bot");
    let space_a = store.create_space("SpaceA").expect("create SpaceA");
    let bot_a = store
        .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
        .expect("ensure SpaceA bot");
    let space_b = store.create_space("SpaceB").expect("create SpaceB");
    let bot_b = store
        .ensure_space_bot(&space_b.id, ThinkingLevel::Medium)
        .expect("ensure SpaceB bot");
    let space_c = store.create_space("SpaceC").expect("create SpaceC");
    let bot_c = store
        .ensure_space_bot(&space_c.id, ThinkingLevel::Medium)
        .expect("ensure SpaceC bot");

    let demo_target = horsie_core::AgentTarget::native("demo", "demo-default");
    for sess_id in [
        &horsie_bot.session_id,
        &bot_a.session_id,
        &bot_b.session_id,
        &bot_c.session_id,
    ] {
        store
            .set_session_target(sess_id, &demo_target)
            .expect("set demo target");
    }
    state
        .settings
        .update(|s| {
            s.default_target = Some(demo_target.clone());
        })
        .expect("set global default target");

    let base_url = format!("http://{}", handle.local_addr);
    let http = Client::new();

    async fn collect_comms_sse(
        rx: &mut broadcast::Receiver<ServerEvent>,
        body: &str,
    ) -> Vec<horsie_api::comms::CommsFeedItem> {
        let mut out = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(350);
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Ok(ServerEvent::CommsFeedItemCreated(e))) if e.item.body == body => {
                    out.push(e.item);
                }
                Ok(Ok(_)) => continue,
                Ok(Err(_)) | Err(_) => break,
            }
        }
        out
    }

    async fn wait_for_session_text(
        store: &horsie_extensions::SessionStore,
        session_id: &str,
        needle: &str,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let msgs = store.load_messages(session_id).expect("load messages");
            if msgs.iter().any(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, horsie_core::ContentBlock::Text { text } if text == needle))
            }) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for '{needle}' in session {session_id}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    // 1. Multi-agent send: @SpaceA @SpaceB hello multi
    let multi_body = "hello multi";
    let multi_resp: SendCommsMessageResponse = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            format!("@SpaceA @SpaceB {multi_body}"),
            None,
        ))
        .send()
        .await
        .expect("send multi")
        .error_for_status()
        .expect("send multi 2xx")
        .json()
        .await
        .expect("parse multi response");
    assert_eq!(multi_resp.deliveries.len(), 2);
    assert_eq!(multi_resp.deliveries[0].item.id, multi_resp.deliveries[1].item.id);
    assert_eq!(multi_resp.deliveries[0].item.recipient_alias, "@SpaceA, @SpaceB");
    assert_eq!(multi_resp.deliveries[0].item.recipient_space_id, None);

    wait_for_session_text(&store, &bot_a.session_id, multi_body).await;
    wait_for_session_text(&store, &bot_b.session_id, multi_body).await;

    let multi_sse = collect_comms_sse(&mut sse_rx, multi_body).await;
    assert_eq!(multi_sse.len(), 1, "expected exactly 1 SSE event for multi-agent send");
    assert_eq!(multi_sse[0].recipient_alias, "@SpaceA, @SpaceB");
    assert_eq!(multi_sse[0].recipient_space_id, None);

    let full_feed: CommsFeedResponse = http
        .get(format!("{base_url}/api/v1/comms/feed?limit=50"))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get full feed")
        .json()
        .await
        .expect("parse full feed");
    let multi_rows: Vec<_> = full_feed
        .items
        .iter()
        .filter(|i| i.body == multi_body)
        .collect();
    assert_eq!(multi_rows.len(), 1, "expected exactly 1 DB row for multi-agent send");
    assert_eq!(multi_rows[0].recipient_alias, "@SpaceA, @SpaceB");
    assert_eq!(multi_rows[0].recipient_space_id, None);

    for (sid, should_include) in [
        (&space_a.id, true),
        (&space_b.id, true),
        (&space_c.id, false),
    ] {
        let filtered: CommsFeedResponse = http
            .get(format!("{base_url}/api/v1/comms/feed?space_id={sid}&limit=50"))
            .bearer_auth("test-token")
            .send()
            .await
            .expect("get filtered feed")
            .json()
            .await
            .expect("parse filtered feed");
        let found = filtered.items.iter().any(|i| i.body == multi_body);
        assert_eq!(
            found, should_include,
            "space_id={sid} inclusion mismatch for multi-agent send"
        );
    }

    // 2. Broadcast send: @all hello everyone
    let all_body = "hello everyone";
    let all_resp: SendCommsMessageResponse = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            format!("@all {all_body}"),
            None,
        ))
        .send()
        .await
        .expect("send @all")
        .error_for_status()
        .expect("send @all 2xx")
        .json()
        .await
        .expect("parse @all response");
    assert_eq!(all_resp.deliveries.len(), 4);
    assert!(all_resp
        .deliveries
        .iter()
        .all(|d| d.item.id == all_resp.deliveries[0].item.id));
    assert_eq!(all_resp.deliveries[0].item.recipient_alias, "@all");
    assert_eq!(all_resp.deliveries[0].item.recipient_space_id, None);

    for sess_id in [
        &horsie_bot.session_id,
        &bot_a.session_id,
        &bot_b.session_id,
        &bot_c.session_id,
    ] {
        wait_for_session_text(&store, sess_id, all_body).await;
    }

    let all_sse = collect_comms_sse(&mut sse_rx, all_body).await;
    assert_eq!(all_sse.len(), 1, "expected exactly 1 SSE event for @all send");
    assert_eq!(all_sse[0].recipient_alias, "@all");
    assert_eq!(all_sse[0].recipient_space_id, None);

    let full_feed: CommsFeedResponse = http
        .get(format!("{base_url}/api/v1/comms/feed?limit=50"))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get full feed")
        .json()
        .await
        .expect("parse full feed");
    let all_rows: Vec<_> = full_feed
        .items
        .iter()
        .filter(|i| i.body == all_body)
        .collect();
    assert_eq!(all_rows.len(), 1, "expected exactly 1 DB row for @all send");
    assert_eq!(all_rows[0].recipient_alias, "@all");
    assert_eq!(all_rows[0].recipient_space_id, None);

    for sid in [ROOT_SPACE_ID, space_a.id.as_str(), space_b.id.as_str(), space_c.id.as_str()] {
        let filtered: CommsFeedResponse = http
            .get(format!("{base_url}/api/v1/comms/feed?space_id={sid}&limit=50"))
            .bearer_auth("test-token")
            .send()
            .await
            .expect("get filtered feed for @all")
            .json()
            .await
            .expect("parse filtered feed for @all");
        assert!(
            filtered.items.iter().any(|i| i.body == all_body),
            "space_id={sid} should include @all grouped message"
        );
    }

    // 3. Duplicate mention of a single agent: @SpaceA @SpaceA hello dedup
    let dedup_body = "hello dedup";
    let dedup_resp: SendCommsMessageResponse = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            format!("@SpaceA @SpaceA {dedup_body}"),
            None,
        ))
        .send()
        .await
        .expect("send dedup")
        .error_for_status()
        .expect("send dedup 2xx")
        .json()
        .await
        .expect("parse dedup response");
    assert_eq!(dedup_resp.deliveries.len(), 1);
    assert_eq!(dedup_resp.deliveries[0].item.recipient_alias, "@SpaceA");
    assert_eq!(
        dedup_resp.deliveries[0].item.recipient_space_id.as_deref(),
        Some(space_a.id.as_str())
    );

    wait_for_session_text(&store, &bot_a.session_id, dedup_body).await;
    let dedup_sse = collect_comms_sse(&mut sse_rx, dedup_body).await;
    assert_eq!(dedup_sse.len(), 1, "expected exactly 1 SSE event for dedup single send");
    assert_eq!(dedup_sse[0].recipient_alias, "@SpaceA");
    assert_eq!(
        dedup_sse[0].recipient_space_id.as_deref(),
        Some(space_a.id.as_str())
    );

    let _ = handle.shutdown().await;
}

#[tokio::test]
async fn comms_get_attachment_falls_back_to_session_attachments_and_enforces_security() {
    use reqwest::header;

    let dir = TempDir::new("ti-comms-session-att");
    let outside_dir = TempDir::new("ti-comms-session-att-outside");
    let secret_file = outside_dir.0.join("secret.png");
    std::fs::write(&secret_file, b"TOP_SECRET_DATA").expect("write outside secret");

    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");
    let store = handle.state.store.clone();

    let space = store
        .create_space("DirectChat")
        .expect("create space");
    let bot = store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("ensure bot");

    let base_url = format!("http://{}", handle.local_addr);
    let http = Client::new();

    // 1. Upload PNG via session attachment endpoint (stored in <attachments_dir>/<session_id>/<id>-photo.png)
    let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x42, 0x99];
    let upload_resp: serde_json::Value = http
        .post(format!("{base_url}/api/v1/sessions/{}/attachments", bot.session_id))
        .bearer_auth("test-token")
        .header(header::CONTENT_TYPE, "image/png")
        .header("x-filename", "photo.png")
        .body(png_bytes.clone())
        .send()
        .await
        .expect("upload session png")
        .error_for_status()
        .expect("upload session png 2xx")
        .json()
        .await
        .expect("parse session upload");
    let att_id = upload_resp["id"].as_str().expect("attachment id").to_string();

    // 2. Fetch via GET /api/v1/comms/attachments/{id} -> 200 OK with exact bytes and safe headers
    let get_png = http
        .get(format!("{base_url}/api/v1/comms/attachments/{att_id}"))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get session png via comms endpoint");
    assert_eq!(get_png.status().as_u16(), 200);
    assert_eq!(
        get_png.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(
        get_png
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );
    assert_eq!(
        get_png.headers().get(header::CACHE_CONTROL).unwrap(),
        "private, max-age=3600"
    );
    let png_disp = get_png
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        png_disp.starts_with("inline;"),
        "safe raster image should be inline, got: {png_disp}"
    );
    assert_eq!(
        get_png.bytes().await.expect("read png bytes").as_ref(),
        png_bytes.as_slice()
    );

    // 2b. POST /api/v1/comms/send must reject a session-only attachment ID with 400
    // (fallback is strictly scoped to GET /api/v1/comms/attachments/{id}).
    let send_session_att_resp = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            "@DirectChat check".to_string(),
            Some(vec![att_id.clone()]),
        ))
        .send()
        .await
        .expect("send with session-only attachment id");
    assert_eq!(send_session_att_resp.status().as_u16(), 400);

    // 3. Non-image (SVG) in session dir must be served with attachment disposition + nosniff
    let session_dir = store.session_attachments_dir(&bot.session_id);
    std::fs::create_dir_all(&session_dir).expect("create session dir");
    let svg_id = "svg-fallback-id-001";
    std::fs::write(
        session_dir.join(format!("{svg_id}-icon.svg")),
        b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
    )
    .expect("write svg");
    let get_svg = http
        .get(format!("{base_url}/api/v1/comms/attachments/{svg_id}"))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get svg via comms endpoint");
    assert_eq!(get_svg.status().as_u16(), 200);
    assert_eq!(
        get_svg
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );
    let svg_disp = get_svg
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        svg_disp.starts_with("attachment;"),
        "svg must never be served inline, got: {svg_disp}"
    );

    // 4. Reject path traversal IDs
    for bad in ["..%2F..%2Fetc%2Fpasswd", "bad.id", "a%2Fb"] {
        let resp = http
            .get(format!("{base_url}/api/v1/comms/attachments/{bad}"))
            .bearer_auth("test-token")
            .send()
            .await
            .expect("get bad id");
        assert!(
            resp.status().as_u16() == 400 || resp.status().as_u16() == 404,
            "unexpected status for bad id {bad}: {}",
            resp.status()
        );
    }

    // 5. Reject symlink inside session dir escaping attachments_dir()
    #[cfg(unix)]
    {
        let escape_id = "escape-symlink-001";
        std::os::unix::fs::symlink(
            &secret_file,
            session_dir.join(format!("{escape_id}-secret.png")),
        )
        .expect("create escaping file symlink");
        let escape_resp = http
            .get(format!("{base_url}/api/v1/comms/attachments/{escape_id}"))
            .bearer_auth("test-token")
            .send()
            .await
            .expect("get escaping symlink");
        assert_eq!(escape_resp.status().as_u16(), 400);

        // 6. Symlinked session directory escaping attachments_dir() must not be served
        let dir_escape_id = "dir-escape-001";
        std::fs::write(
            outside_dir.0.join(format!("{dir_escape_id}-leak.png")),
            b"LEAK",
        )
        .expect("write outside file");
        std::os::unix::fs::symlink(
            &outside_dir.0,
            store.attachments_dir().join("symlink-session"),
        )
        .expect("create escaping dir symlink");
        let dir_escape_resp = http
            .get(format!("{base_url}/api/v1/comms/attachments/{dir_escape_id}"))
            .bearer_auth("test-token")
            .send()
            .await
            .expect("get escaping dir symlink");
        assert_eq!(dir_escape_resp.status().as_u16(), 404);
    }

    let _ = handle.shutdown().await;
}

#[tokio::test]
async fn user_inbox_resolve_and_dismiss_mirror_to_comms_once() {
    use horsie_extensions::{UpsertUserInboxItem, UserInboxKind, UserInboxUrgency};

    let dir = TempDir::new("horsie-comms-user-inbox-mirror");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    let state = handle.state.clone();
    let store = state.store.clone();
    let mut sse_rx = state.event_tx.subscribe();

    let infra = store.create_space("Infra").expect("create infra");
    let infra_bot = store
        .ensure_space_bot(&infra.id, ThinkingLevel::Medium)
        .expect("ensure infra bot");
    let _root_bot = store
        .ensure_builtin_ti_bot(ThinkingLevel::Medium)
        .expect("ensure root bot");

    let done_item = store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: infra.id.clone(),
            bot_id: Some(infra_bot.id.clone()),
            session_id: Some(infra_bot.session_id.clone()),
            kind: UserInboxKind::Approval,
            urgency: UserInboxUrgency::High,
            title: "Approve production deploy".to_string(),
            summary: "Ready to roll out v2.".to_string(),
            link: None,
            dedup_key: Some("deploy-v2".to_string()),
        })
        .expect("create done item");

    let dismiss_item = store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: ROOT_SPACE_ID.to_string(),
            bot_id: Some(_root_bot.id.clone()),
            session_id: Some(_root_bot.session_id.clone()),
            kind: UserInboxKind::Action,
            urgency: UserInboxUrgency::Normal,
            title: "Review weekly summary".to_string(),
            summary: "Optional read.".to_string(),
            link: None,
            dedup_key: Some("weekly".to_string()),
        })
        .expect("create dismiss item");

    let base_url = format!("http://{}", handle.local_addr);
    let http = Client::new();

    // 1. Resolve with note -> mirrors to Comms addressed to @Infra
    let resp = http
        .post(format!(
            "{base_url}/api/v1/user-inbox/{}/resolve",
            done_item.id
        ))
        .bearer_auth("test-token")
        .json(&serde_json::json!({ "status": "done", "note": "Ship it!" }))
        .send()
        .await
        .expect("resolve done item");
    assert_eq!(resp.status().as_u16(), 200);

    let sse_done = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e)
            if e.item.sender_type == "user"
                && e.item.recipient_alias == "@Infra"
                && e.item.body.contains("Approve production deploy"))
    })
    .await;
    match sse_done {
        ServerEvent::CommsFeedItemCreated(e) => {
            assert_eq!(e.item.body, "**Done:** Approve production deploy\n\nShip it!");
            assert_eq!(e.item.recipient_space_id.as_deref(), Some(infra.id.as_str()));
        }
        _ => panic!("expected CommsFeedItemCreated"),
    }

    // 2. Repeated resolve on already-done item must NOT duplicate in Comms
    let resp_dup = http
        .post(format!(
            "{base_url}/api/v1/user-inbox/{}/resolve",
            done_item.id
        ))
        .bearer_auth("test-token")
        .json(&serde_json::json!({ "status": "done", "note": "Ship it again" }))
        .send()
        .await
        .expect("repeat resolve");
    assert_eq!(resp_dup.status().as_u16(), 200);

    // 3. Dismiss root-space item without note -> mirrors to Comms addressed to @Horsie
    let resp_dismiss = http
        .post(format!(
            "{base_url}/api/v1/user-inbox/{}/resolve",
            dismiss_item.id
        ))
        .bearer_auth("test-token")
        .json(&serde_json::json!({ "status": "dismissed" }))
        .send()
        .await
        .expect("dismiss item");
    assert_eq!(resp_dismiss.status().as_u16(), 200);

    let sse_dismiss = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e)
            if e.item.sender_type == "user"
                && e.item.recipient_alias == "@Horsie"
                && e.item.body.contains("Review weekly summary"))
    })
    .await;
    match sse_dismiss {
        ServerEvent::CommsFeedItemCreated(e) => {
            assert_eq!(e.item.body, "**Dismissed:** Review weekly summary");
            assert_eq!(e.item.recipient_space_id.as_deref(), Some(ROOT_SPACE_ID));
        }
        _ => panic!("expected CommsFeedItemCreated"),
    }

    let feed: CommsFeedResponse = http
        .get(format!("{base_url}/api/v1/comms/feed?limit=50"))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get feed")
        .json()
        .await
        .expect("parse feed");
    let deploy_entries: Vec<_> = feed
        .items
        .iter()
        .filter(|i| i.body.contains("Approve production deploy"))
        .collect();
    assert_eq!(
        deploy_entries.len(),
        1,
        "repeated resolve must not duplicate Comms feed item"
    );

    let _ = handle.shutdown().await;
}

#[tokio::test]
async fn ask_user_answer_mirrors_for_maintainer_only_not_coding_session() {
    use horsie_core::{QuestionOption, QuestionRequest};

    let dir = TempDir::new("horsie-comms-question-answer-mirror");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    let state = handle.state.clone();
    let store = state.store.clone();
    let mut sse_rx = state.event_tx.subscribe();

    let infra = store.create_space("Infra").expect("create infra");
    let infra_bot = store
        .ensure_space_bot(&infra.id, ThinkingLevel::Medium)
        .expect("ensure infra bot");
    let coding_sess = store
        .create_session_in_space(&infra.id, Some("Code task".into()), "demo", "demo-1")
        .expect("create coding session");

    let base_url = format!("http://{}", handle.local_addr);
    let http = Client::new();

    // 1. Maintainer bot asks a question -> answer mirrors into Comms
    let bot_q_id = horsie_core::new_id();
    let bot_req = QuestionRequest {
        id: bot_q_id.clone(),
        session_id: infra_bot.session_id.clone(),
        tool_call_id: "tc-bot".to_string(),
        prompt: "Which region should we deploy to?".to_string(),
        options: vec![
            QuestionOption {
                id: "us-west".to_string(),
                label: "US West".to_string(),
                description: None,
            },
            QuestionOption {
                id: "eu-central".to_string(),
                label: "EU Central".to_string(),
                description: None,
            },
        ],
        allow_multiple: false,
        allow_freeform: true,
    };
    let (ask_tx, _ask_rx) = broadcast::channel(8);
    let broker = state.agent.question_broker.clone();
    let cancel = tokio_util::sync::CancellationToken::new();
    let bot_req_task = bot_req.clone();
    let ask_handle = tokio::spawn(async move {
        broker.ask(bot_req_task, &ask_tx, cancel).await
    });

    // Wait until question is registered in broker
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while state.agent.question_broker.get_pending(&bot_q_id).is_none() {
        assert!(tokio::time::Instant::now() < deadline, "question not registered");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let answer_resp = http
        .post(format!("{base_url}/api/v1/questions/{bot_q_id}/answer"))
        .bearer_auth("test-token")
        .json(&serde_json::json!({
            "selectedOptions": ["us-west"],
            "freeformText": "Keep latency low",
            "declined": false
        }))
        .send()
        .await
        .expect("submit bot question answer");
    assert_eq!(answer_resp.status().as_u16(), 200);
    let _ = ask_handle.await.expect("ask join").expect("ask ok");

    let sse = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e)
            if e.item.sender_type == "user"
                && e.item.recipient_alias == "@Infra"
                && e.item.body.contains("US West"))
    })
    .await;
    match sse {
        ServerEvent::CommsFeedItemCreated(e) => {
            assert_eq!(
                e.item.body,
                "> Which region should we deploy to?\n\nUS West\n\nKeep latency low"
            );
        }
        _ => panic!("expected CommsFeedItemCreated"),
    }

    // 2. Coding session asks a question -> answer must NOT mirror into Comms
    let code_q_id = horsie_core::new_id();
    let code_req = QuestionRequest {
        id: code_q_id.clone(),
        session_id: coding_sess.id.clone(),
        tool_call_id: "tc-code".to_string(),
        prompt: "Rename local variable?".to_string(),
        options: vec![QuestionOption {
            id: "yes".to_string(),
            label: "Yes".to_string(),
            description: None,
        }],
        allow_multiple: false,
        allow_freeform: false,
    };
    let (ask_tx, _ask_rx) = broadcast::channel(8);
    let broker = state.agent.question_broker.clone();
    let cancel = tokio_util::sync::CancellationToken::new();
    let code_ask_handle = tokio::spawn(async move {
        broker.ask(code_req, &ask_tx, cancel).await
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while state.agent.question_broker.get_pending(&code_q_id).is_none() {
        assert!(tokio::time::Instant::now() < deadline, "code question not registered");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let code_answer_resp = http
        .post(format!("{base_url}/api/v1/questions/{code_q_id}/answer"))
        .bearer_auth("test-token")
        .json(&serde_json::json!({
            "selectedOptions": ["yes"],
            "freeformText": null,
            "declined": false
        }))
        .send()
        .await
        .expect("submit coding question answer");
    assert_eq!(code_answer_resp.status().as_u16(), 200);
    let _ = code_ask_handle.await.expect("code ask join").expect("code ask ok");

    let feed: CommsFeedResponse = http
        .get(format!("{base_url}/api/v1/comms/feed?limit=50"))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get feed")
        .json()
        .await
        .expect("parse feed");
    assert!(
        feed.items
            .iter()
            .all(|i| !i.body.contains("Rename local variable?")),
        "coding-session ask_user answer must NOT appear in Comms"
    );

    let _ = handle.shutdown().await;
}

#[tokio::test]
async fn maintainer_reply_mirrors_for_user_inbox_resolved_wakeup_only() {
    let dir = TempDir::new("horsie-comms-wakeup-reply-mirror");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    let state = handle.state.clone();
    let store = state.store.clone();
    let mut sse_rx = state.event_tx.subscribe();

    let infra = store.create_space("Infra").expect("create infra");
    let infra_bot = store
        .ensure_space_bot(&infra.id, ThinkingLevel::Medium)
        .expect("ensure infra bot");
    let demo_target = horsie_core::AgentTarget::native("demo", "demo-default");
    store
        .set_session_target(&infra_bot.session_id, &demo_target)
        .expect("set demo target");
    state
        .settings
        .update(|s| {
            s.default_target = Some(demo_target.clone());
        })
        .expect("set default target");

    // 1. user_inbox_resolved wake-up -> maintainer's reply MUST mirror to Comms
    store
        .enqueue_bot_inbox_message(
            &infra_bot.id,
            "user",
            "user_inbox_resolved",
            horsie_core::InboxSeverity::Urgent,
            "User inbox item done: Deploy v2",
            "The user marked Deploy v2 as done.",
            "{}",
        )
        .expect("enqueue user_inbox_resolved");
    state.process_bot_inbox_wakeups(chrono::Utc::now());

    let sse = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e)
            if e.item.source_kind == "maintainer_to_user"
                && e.item.sender_space_id.as_deref() == Some(infra.id.as_str()))
    })
    .await;
    let first_reply_id = match sse {
        ServerEvent::CommsFeedItemCreated(e) => e.item.id,
        _ => panic!("expected maintainer_to_user CommsFeedItemCreated"),
    };

    // Wait for the session loop to become idle before next wake-up
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while state.is_session_running(&infra_bot.session_id) {
        assert!(tokio::time::Instant::now() < deadline, "bot stayed running");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 2. session_finished wake-up -> maintainer's reply MUST NOT mirror to Comms
    store
        .enqueue_bot_inbox_message(
            &infra_bot.id,
            "session",
            "session_finished",
            horsie_core::InboxSeverity::Urgent,
            "Session finished",
            "Automated coding session finished.",
            "{}",
        )
        .expect("enqueue session_finished");
    state.process_bot_inbox_wakeups(chrono::Utc::now());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if !state.is_session_running(&infra_bot.session_id)
            && store
                .in_flight_bot_inbox_prompts(&infra_bot.id)
                .unwrap_or_default()
                .is_empty()
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "second wakeup stayed running");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let feed: CommsFeedResponse = Client::new()
        .get(format!("http://{}/api/v1/comms/feed?limit=50", handle.local_addr))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get feed")
        .json()
        .await
        .expect("parse feed");
    let bot_replies: Vec<_> = feed
        .items
        .iter()
        .filter(|i| i.source_kind == "maintainer_to_user")
        .collect();
    assert_eq!(bot_replies.len(), 1, "only user_inbox_resolved reply should mirror");
    assert_eq!(bot_replies[0].id, first_reply_id);

    let _ = handle.shutdown().await;
}

#[tokio::test]
async fn approvals_from_all_sources_go_to_user_inbox_and_not_comms() {
    use horsie_core::{AgentEvent, ApprovalRequest, PolicyDecisionSource};
    use horsie_extensions::{
        BUILTIN_HORSIE_SESSION_ID, UserInboxKind, UserInboxStatus, UserInboxUrgency,
    };

    let data = TempDir::new("horsie-comms-approval");
    let handle = start_server(ServerConfig::local_ephemeral(
        data.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");
    let state = handle.state.clone();
    let store = state.store.clone();
    let mut sse_rx = state.event_tx.subscribe();

    let space = store.create_space("Ops").expect("create space");
    let maintainer = store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("ensure maintainer");
    let coding_sess = store
        .create_session_in_space(&space.id, Some("Feature work".into()), "demo", "demo-1")
        .expect("create coding session");
    let _root = store
        .ensure_space_bot(ROOT_SPACE_ID, ThinkingLevel::Off)
        .expect("ensure root bot");

    // 1. Coding session approval -> User Inbox (Urgent), NOT Comms.
    let _ = state.agent.event_sender().send(AgentEvent::ApprovalRequested {
        request: ApprovalRequest {
            id: "appr-coding-1".into(),
            session_id: coding_sess.id.clone(),
            tool_call_id: "tc-coding".into(),
            tool_name: "bash".into(),
            arguments: serde_json::json!({ "command": "rm -rf /tmp/foo" }),
            reason: "Destructive command".into(),
            source: PolicyDecisionSource::Rule,
        },
    });

    // 2. Maintainer bot approval -> User Inbox (Urgent), NOT Comms (deduplicated by request.id).
    let maintainer_req = ApprovalRequest {
        id: "appr-maint-1".into(),
        session_id: maintainer.session_id.clone(),
        tool_call_id: "tc-maint".into(),
        tool_name: "horsie_mcp_servers".into(),
        arguments: serde_json::json!({ "action": "upsert" }),
        reason: "Needs confirmation before modifying MCP server config.".into(),
        source: PolicyDecisionSource::Rule,
    };
    let _ = state.agent.event_sender().send(AgentEvent::ApprovalRequested {
        request: maintainer_req.clone(),
    });
    let _ = state.agent.event_sender().send(AgentEvent::ApprovalRequested {
        request: maintainer_req,
    });

    // 3. Root bot approval -> User Inbox (Urgent), NOT Comms.
    let _ = state.agent.event_sender().send(AgentEvent::ApprovalRequested {
        request: ApprovalRequest {
            id: "appr-root-1".into(),
            session_id: BUILTIN_HORSIE_SESSION_ID.into(),
            tool_call_id: "tc-root".into(),
            tool_name: "horsie_secrets".into(),
            arguments: serde_json::json!({ "action": "upsert_policy" }),
            reason: "Secret policy changes require approval.".into(),
            source: PolicyDecisionSource::Rule,
        },
    });

    let _ = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::UserInboxUpdated(e) if e.open_count == 3)
    })
    .await;

    tokio::time::sleep(Duration::from_millis(100)).await;

    // Zero approval mirroring into Comms feed.
    let feed = store
        .list_comms_feed(None, None, 50)
        .expect("list comms feed");
    let approvals: Vec<_> = feed
        .iter()
        .filter(|i| i.source_kind == "approval")
        .collect();
    assert!(
        approvals.is_empty(),
        "approvals must not be mirrored into Comms feed, got: {approvals:?}"
    );

    // All 3 approvals exist as open Urgent items in User Inbox.
    let open = store
        .list_user_inbox_items(Some(UserInboxStatus::Open), None, None, None)
        .expect("list open user inbox");
    assert_eq!(open.len(), 3);
    assert!(open.iter().all(|i| i.kind == UserInboxKind::Approval));
    assert!(open.iter().all(|i| i.urgency == UserInboxUrgency::Urgent));
    assert!(open.iter().any(|i| i.dedup_key.as_deref() == Some("approval:appr-coding-1")));
    assert!(open.iter().any(|i| i.dedup_key.as_deref() == Some("approval:appr-maint-1")));
    assert!(open.iter().any(|i| i.dedup_key.as_deref() == Some("approval:appr-root-1")));

    let _ = handle.shutdown().await;
}

#[tokio::test]
async fn coding_session_approval_creates_and_auto_dismisses_user_inbox_item() {
    use horsie_core::{AgentEvent, ApprovalDecision, ApprovalRequest, PolicyDecisionSource};
    use horsie_extensions::{UserInboxKind, UserInboxStatus, UserInboxUrgency};

    let data = TempDir::new("horsie-coding-approval-inbox");
    let handle = start_server(ServerConfig::local_ephemeral(
        data.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");
    let state = handle.state.clone();
    let store = state.store.clone();
    let mut sse_rx = state.event_tx.subscribe();

    let space = store.create_space("App").expect("create space");
    let maintainer = store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("ensure maintainer");
    let coding_sess = store
        .create_session_in_space(&space.id, Some("Fix login bug".into()), "demo", "demo-1")
        .expect("create coding session");

    // 1. Coding session ApprovalRequested creates 1 open Urgent User Inbox item.
    let approval_id = "appr-coding-inbox-1".to_string();
    let _ = state.agent.event_sender().send(AgentEvent::ApprovalRequested {
        request: ApprovalRequest {
            id: approval_id.clone(),
            session_id: coding_sess.id.clone(),
            tool_call_id: "tc-coding-1".into(),
            tool_name: "bash".into(),
            arguments: serde_json::json!({ "command": "cargo test" }),
            reason: "Needs approval to run command.".into(),
            source: PolicyDecisionSource::Rule,
        },
    });

    let _created_ev = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::UserInboxUpdated(e) if e.open_count == 1)
    })
    .await;

    let open_items = store
        .list_user_inbox_items(Some(UserInboxStatus::Open), Some(&space.id), None, None)
        .expect("list open user inbox");
    assert_eq!(open_items.len(), 1);
    let item = &open_items[0];
    assert_eq!(item.kind, UserInboxKind::Approval);
    assert_eq!(item.urgency, UserInboxUrgency::Urgent);
    assert_eq!(item.dedup_key.as_deref(), Some("approval:appr-coding-inbox-1"));
    assert_eq!(
        item.link.as_deref(),
        Some(format!("horsie://session/{}", coding_sess.id).as_str())
    );
    assert_eq!(item.session_id.as_deref(), Some(coding_sess.id.as_str()));
    assert!(item.title.contains("bash"));
    assert!(item.title.contains("Fix login bug"));
    assert!(item.summary.contains("cargo test"));
    assert!(item.summary.contains("Needs approval to run command."));

    // Clear any existing comms feed count baseline before resolving.
    let comms_before = store
        .list_comms_feed(None, None, 50)
        .expect("list comms before resolve")
        .len();
    let bot_inbox_before = store
        .list_bot_inbox_messages(&maintainer.id, false, 100)
        .expect("list bot inbox before resolve")
        .into_iter()
        .filter(|m| m.event_type == "user_inbox_resolved")
        .count();

    // 2. ApprovalResolved auto-dismisses the User Inbox item with zero noise.
    let _ = state.agent.event_sender().send(AgentEvent::ApprovalResolved {
        session_id: coding_sess.id.clone(),
        approval_id: approval_id.clone(),
        decision: ApprovalDecision::AllowOnce,
    });

    let _dismissed_ev = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::UserInboxUpdated(e)
            if e.item_id.as_deref() == Some(item.id.as_str()) && e.open_count == 0)
    })
    .await;

    let item_after = store
        .get_user_inbox_item(&item.id)
        .expect("get item after resolve")
        .expect("item exists");
    assert_eq!(item_after.status, UserInboxStatus::Dismissed);
    assert_eq!(item_after.resolution_note.as_deref(), Some("Approval resolved"));
    assert!(item_after.resolved_at.is_some());

    tokio::time::sleep(Duration::from_millis(100)).await;

    let comms_after = store
        .list_comms_feed(None, None, 50)
        .expect("list comms after resolve")
        .len();
    assert_eq!(
        comms_after, comms_before,
        "auto-dismissing approval must not emit a Comms feed item"
    );

    let bot_inbox_after = store
        .list_bot_inbox_messages(&maintainer.id, false, 100)
        .expect("list bot inbox after resolve")
        .into_iter()
        .filter(|m| m.event_type == "user_inbox_resolved")
        .count();
    assert_eq!(
        bot_inbox_after, bot_inbox_before,
        "auto-dismissing approval must not wake the maintainer bot"
    );

    let _ = handle.shutdown().await;
}

#[tokio::test]
async fn comms_get_attachment_serves_inline_base64_session_image() {
    use base64::Engine as _;
    use reqwest::header;

    let dir = TempDir::new("ti-comms-inline-img");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");
    let store = handle.state.store.clone();

    let space = store
        .create_space("InlinePhotos")
        .expect("create space");
    let bot = store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("ensure bot");

    let base_url = format!("http://{}", handle.local_addr);
    let http = Client::new();

    // 1. Persist a human message with an inline base64 JPEG (uppercase UUID like iOS sends,
    //    source_path: None) and mirror it into comms_feed_items (simulating historical/live chat).
    let jpeg_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01];
    let ios_att_id = "550E8400-E29B-41D4-A716-446655440000";
    let mut img_msg = horsie_core::Message::new(
        horsie_core::Role::User,
        vec![
            horsie_core::ContentBlock::Text {
                text: "Look at this photo".to_string(),
            },
            horsie_core::ContentBlock::Image(horsie_core::ImageAttachment {
                id: ios_att_id.to_string(),
                media_type: "image/jpeg".to_string(),
                data_base64: base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes),
                filename: Some("photo.jpg".to_string()),
                source_path: None,
            }),
        ],
    );
    img_msg.origin = Some(horsie_core::MESSAGE_ORIGIN_HUMAN.to_string());
    store
        .append_message(&bot.session_id, &img_msg)
        .expect("append inline image message");
    store
        .backfill_comms_feed_from_history()
        .expect("backfill comms feed");

    // Verify feed item advertises the attachment URL with the uppercase UUID.
    let feed = store
        .list_comms_feed(Some(&space.id), None, 20)
        .expect("list comms feed");
    let feed_item = feed
        .iter()
        .find(|item| item.id == img_msg.id)
        .expect("mirrored comms feed item");
    assert_eq!(feed_item.attachments.len(), 1);
    assert_eq!(feed_item.attachments[0].id, ios_att_id);
    assert_eq!(
        feed_item.attachments[0].url,
        format!("/api/v1/comms/attachments/{ios_att_id}")
    );
    assert!(feed_item.attachments[0].is_image);

    // Fetch via GET /api/v1/comms/attachments/{id} -> 200 OK with exact decoded bytes & headers.
    let get_jpeg = http
        .get(format!("{base_url}/api/v1/comms/attachments/{ios_att_id}"))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get inline jpeg");
    assert_eq!(get_jpeg.status().as_u16(), 200);
    assert_eq!(
        get_jpeg.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/jpeg"
    );
    assert_eq!(
        get_jpeg
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );
    assert_eq!(
        get_jpeg.headers().get(header::CACHE_CONTROL).unwrap(),
        "private, max-age=3600"
    );
    let jpeg_disp = get_jpeg
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(jpeg_disp, "inline; filename=\"photo.jpg\"");
    assert_eq!(
        get_jpeg.bytes().await.expect("read jpeg bytes").as_ref(),
        jpeg_bytes.as_slice()
    );

    // 2. Non-raster inline image (SVG) must never be served with inline disposition.
    let svg_id = "660E8400-E29B-41D4-A716-446655440001";
    let svg_bytes = b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec();
    let mut svg_msg = horsie_core::Message::new(
        horsie_core::Role::User,
        vec![horsie_core::ContentBlock::Image(
            horsie_core::ImageAttachment {
                id: svg_id.to_string(),
                media_type: "image/svg+xml".to_string(),
                data_base64: base64::engine::general_purpose::STANDARD.encode(&svg_bytes),
                filename: Some("vector.svg".to_string()),
                source_path: None,
            },
        )],
    );
    svg_msg.origin = Some(horsie_core::MESSAGE_ORIGIN_HUMAN.to_string());
    store
        .append_message(&bot.session_id, &svg_msg)
        .expect("append svg message");
    store
        .backfill_comms_feed_from_history()
        .expect("backfill svg comms feed");

    let get_svg = http
        .get(format!("{base_url}/api/v1/comms/attachments/{svg_id}"))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get inline svg");
    assert_eq!(get_svg.status().as_u16(), 200);
    assert_eq!(
        get_svg
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );
    let svg_disp = get_svg
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        svg_disp.starts_with("attachment;"),
        "svg must never be served inline, got: {svg_disp}"
    );
    assert_eq!(
        get_svg.bytes().await.expect("read svg bytes").as_ref(),
        svg_bytes.as_slice()
    );

    // 3. Inline image in a message NOT mirrored into comms_feed_items returns 404.
    let unmirrored_id = "770E8400-E29B-41D4-A716-446655440002";
    let unmirrored_msg = horsie_core::Message::new(
        horsie_core::Role::User,
        vec![horsie_core::ContentBlock::Image(
            horsie_core::ImageAttachment {
                id: unmirrored_id.to_string(),
                media_type: "image/jpeg".to_string(),
                data_base64: base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes),
                filename: Some("secret.jpg".to_string()),
                source_path: None,
            },
        )],
    );
    store
        .append_message(&bot.session_id, &unmirrored_msg)
        .expect("append unmirrored message");
    let get_unmirrored = http
        .get(format!(
            "{base_url}/api/v1/comms/attachments/{unmirrored_id}"
        ))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get unmirrored image");
    assert_eq!(get_unmirrored.status().as_u16(), 404);

    // 4. Unknown attachment ID returns 404.
    let get_unknown = http
        .get(format!(
            "{base_url}/api/v1/comms/attachments/880E8400-E29B-41D4-A716-446655440099"
        ))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get unknown image");
    assert_eq!(get_unknown.status().as_u16(), 404);

    // 5. Invalid / path-traversal IDs return 400 or 404.
    for bad in ["..%2F..%2Fetc%2Fpasswd", "bad.id", "a%2Fb"] {
        let resp = http
            .get(format!("{base_url}/api/v1/comms/attachments/{bad}"))
            .bearer_auth("test-token")
            .send()
            .await
            .expect("get invalid id");
        assert!(
            resp.status().as_u16() == 400 || resp.status().as_u16() == 404,
            "unexpected status for invalid id {bad}: {}",
            resp.status()
        );
    }

    // 6. POST /api/v1/comms/send must reject an inline-only attachment ID with 400.
    let send_inline_resp = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            "@InlinePhotos check".to_string(),
            Some(vec![ios_att_id.to_string()]),
        ))
        .send()
        .await
        .expect("send with inline-only attachment id");
    assert_eq!(send_inline_resp.status().as_u16(), 400);

    let _ = handle.shutdown().await;
}

#[tokio::test]
async fn comms_live_sse_inline_image_is_fetchable_before_jsonl_flush() {
    use base64::Engine as _;
    use reqwest::header;

    let dir = TempDir::new("ti-comms-live-inline-race");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");
    let state = handle.state.clone();
    let store = state.store.clone();

    let space = store.create_space("LivePhotos").expect("create space");
    let bot = store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("ensure bot");

    let base_url = format!("http://{}", handle.local_addr);
    let http = Client::new();
    let mut sse_rx = state.event_tx.subscribe();

    let jpeg_bytes = vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x99,
    ];
    let live_att_id = "990E8400-E29B-41D4-A716-446655440010";

    // Send a live message with an inline base64 ContentBlock::Image (no disk upload, source_path: None).
    let req_body = horsie_api::sessions::SendMessageRequest::new(
        String::new(),
        None,
        Some(vec![
            horsie_api::sessions::ContentBlock::Text(horsie_api::sessions::TextBlock::new(
                "Live photo".to_string(),
            )),
            horsie_api::sessions::ContentBlock::Image(horsie_api::sessions::ImageAttachment::new(
                live_att_id.to_string(),
                "image/jpeg".to_string(),
                base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes),
                Some("photo.jpg".to_string()),
                None,
            )),
        ]),
        None,
    );
    let send_resp = http
        .post(format!("{base_url}/api/v1/sessions/{}/messages", bot.session_id))
        .bearer_auth("test-token")
        .json(&req_body)
        .send()
        .await
        .expect("send live inline image message");
    assert_eq!(send_resp.status().as_u16(), 202);

    // Wait for the live CommsFeedItemCreated SSE event carrying our attachment ID.
    let _ev = next_matching(&mut sse_rx, |ev| {
        matches!(
            ev,
            ServerEvent::CommsFeedItemCreated(e)
                if e.item
                    .attachments
                    .as_ref()
                    .is_some_and(|atts| atts.iter().any(|a| a.id == live_att_id))
        )
    })
    .await;

    // Immediately fetch via GET /api/v1/comms/attachments/{id} on SSE arrival — must return 200 OK
    // without racing JSONL persistence.
    let get_live = http
        .get(format!("{base_url}/api/v1/comms/attachments/{live_att_id}"))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get live inline image on sse arrival");
    assert_eq!(get_live.status().as_u16(), 200);
    assert_eq!(
        get_live.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/jpeg"
    );
    assert_eq!(
        get_live
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );
    assert_eq!(
        get_live
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap(),
        "inline; filename=\"photo.jpg\""
    );
    assert_eq!(
        get_live.bytes().await.expect("read live jpeg bytes").as_ref(),
        jpeg_bytes.as_slice()
    );

    let _ = handle.shutdown().await;
}
