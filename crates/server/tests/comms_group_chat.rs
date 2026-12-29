use reqwest::Client;
use std::path::PathBuf;
use std::time::Duration;
use ti_api::comms::{CommsFeedResponse, SendCommsMessageRequest, SendCommsMessageResponse};
use ti_api::events::ServerEvent;
use ti_core::ThinkingLevel;
use ti_extensions::{InterSpaceMessageKind, NewInterSpaceMessage, ROOT_SPACE_ID};
use ti_server::{ServerConfig, start_server};
use tokio::sync::broadcast;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", ti_core::new_id()));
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
        .expect("ensure ti bot");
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

    // 1. Unknown target -> 400
    let resp = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            "hello nobody".to_string(),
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
        ))
        .send()
        .await
        .expect("send to __ti_root__");
    assert_eq!(resp.status().as_u16(), 202);
    let root_resp: SendCommsMessageResponse = resp.json().await.expect("parse root response");
    assert_eq!(root_resp.deliveries.len(), 1);
    assert_eq!(root_resp.deliveries[0].session_id, ti_bot.session_id);
    assert_eq!(root_resp.deliveries[0].item.recipient_alias, "@Ti");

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
        ServerEvent::CommsFeedItemCreated(e) if e.item.source_kind == "inter_space"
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
    assert_eq!(feed_resp.items[0].recipient_alias, "@Marketing");

    let _ = handle.shutdown().await;
}
