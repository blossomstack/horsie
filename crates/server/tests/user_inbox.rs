use reqwest::Client;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;
use horsie_api::events::ServerEvent;
use horsie_api::user_inbox::{
    ResolveUserInboxItemRequest, UserInboxItem, UserInboxListResponse, UserInboxStatus as ApiStatus,
    UserInboxUrgency as ApiUrgency,
};
use horsie_core::{InboxSeverity, ThinkingLevel};
use horsie_extensions::{
    ChoiceKind, ChoiceOption, PageBlock, PageSection, UpsertUserInboxItem, UserInboxKind,
    UserInboxStatus, UserInboxUrgency,
};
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
async fn user_inbox_http_list_resolve_reopen_sse_and_bot_wake() {
    let dir = TempDir::new("ti-user-inbox-http");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");
    let base = handle.base_url();
    let http = Client::new();
    let auth = "Bearer test-token";

    let mut events = handle.state.event_tx.subscribe();

    let space_a = handle.state.store.create_space("Alpha").unwrap();
    let bot_a = handle
        .state
        .store
        .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
        .unwrap();
    let space_b = handle.state.store.create_space("Beta").unwrap();
    let bot_b = handle
        .state
        .store
        .ensure_space_bot(&space_b.id, ThinkingLevel::Medium)
        .unwrap();

    // Seed items across spaces with different urgencies + dedup_key
    let low_item = handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space_a.id.clone(),
            bot_id: Some(bot_a.id.clone()),
            session_id: Some(bot_a.session_id.clone()),
            title: "Review docs".to_string(),
            summary: "Check README tweaks".to_string(),
            kind: UserInboxKind::Review,
            urgency: UserInboxUrgency::Low,
            link: None,
            dedup_key: None,
        })
        .unwrap();

    let urgent_item = handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space_b.id.clone(),
            bot_id: Some(bot_b.id.clone()),
            session_id: Some(bot_b.session_id.clone()),
            title: "Rotate prod key".to_string(),
            summary: "Key expires soon".to_string(),
            kind: UserInboxKind::Credentials,
            urgency: UserInboxUrgency::Urgent,
            link: Some("ti://issue/Beta/7".to_string()),
            dedup_key: Some("rotate-prod-key".to_string()),
        })
        .unwrap();

    // Dedup upsert updates in place instead of duplicating
    let urgent_updated = handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space_b.id.clone(),
            bot_id: Some(bot_b.id.clone()),
            session_id: None,
            title: "Rotate prod key NOW".to_string(),
            summary: "Expires in 2h".to_string(),
            kind: UserInboxKind::Credentials,
            urgency: UserInboxUrgency::Urgent,
            link: None,
            dedup_key: Some("rotate-prod-key".to_string()),
        })
        .unwrap();
    assert_eq!(urgent_updated.id, urgent_item.id);

    // 1. GET /api/v1/user-inbox?status=open -> camelCase wire format, urgency DESC, enriched space badge
    let list_json: Value = http
        .get(format!("{base}/api/v1/user-inbox?status=open"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list_json["openCount"], 2);
    let items = list_json["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["id"], urgent_item.id);
    assert_eq!(items[0]["title"], "Rotate prod key NOW");
    assert_eq!(items[0]["spaceName"], "Beta");
    assert_eq!(items[0]["spaceIcon"], bot_b.icon);
    assert_eq!(items[1]["id"], low_item.id);
    assert_eq!(items[1]["spaceName"], "Alpha");

    // 2. POST /api/v1/user-inbox/{id}/resolve with note -> marks done, emits UserInboxUpdated, notifies bot_b with Urgent
    let resolve_resp: Value = http
        .post(format!("{base}/api/v1/user-inbox/{}/resolve", urgent_item.id))
        .header("Authorization", auth)
        .json(&json!({
            "status": "done",
            "note": "Rotated key in vault"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resolve_resp["status"], "Done");
    assert_eq!(resolve_resp["resolutionNote"], "Rotated key in vault");

    let ev = next_matching(&mut events, |e| {
        matches!(
            e,
            ServerEvent::UserInboxUpdated(u)
                if u.item_id.as_deref() == Some(urgent_item.id.as_str()) && u.open_count == 1
        )
    })
    .await;
    assert!(matches!(ev, ServerEvent::UserInboxUpdated(_)));

    // Verify originating maintainer bot_b received user_inbox_resolved with Urgent severity
    let bot_b_inbox = handle
        .state
        .store
        .list_bot_inbox_messages(&bot_b.id, true, 10)
        .unwrap();
    let notif = bot_b_inbox
        .iter()
        .find(|m| m.event_type == "user_inbox_resolved")
        .expect("bot_b should receive user_inbox_resolved notification");
    assert_eq!(notif.severity, InboxSeverity::Urgent);
    assert!(notif.body.contains("Rotated key in vault"));

    // 3. Resolving a low-urgency item without a note sends Info severity to bot_a
    let dismissed: UserInboxItem = http
        .post(format!("{base}/api/v1/user-inbox/{}/resolve", low_item.id))
        .header("Authorization", auth)
        .json(&ResolveUserInboxItemRequest::new(
            "dismissed".to_string(),
            None,
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(dismissed.status, ApiStatus::Dismissed);

    let bot_a_inbox = handle
        .state
        .store
        .list_bot_inbox_messages(&bot_a.id, true, 10)
        .unwrap();
    let notif_a = bot_a_inbox
        .iter()
        .find(|m| m.event_type == "user_inbox_resolved")
        .expect("bot_a should receive user_inbox_resolved notification");
    assert_eq!(notif_a.severity, InboxSeverity::Info);

    let after_dismiss: UserInboxListResponse = http
        .get(format!("{base}/api/v1/user-inbox?status=open"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after_dismiss.open_count, 0);
    assert!(after_dismiss.items.is_empty());

    // 4. Reopen -> restores Open and emits UserInboxUpdated
    let reopened: UserInboxItem = http
        .post(format!("{base}/api/v1/user-inbox/{}/reopen", urgent_item.id))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reopened.status, ApiStatus::Open);
    assert_eq!(reopened.urgency, ApiUrgency::Urgent);
    assert!(reopened.resolution_note.is_none());

    let _reopen_ev = next_matching(&mut events, |e| {
        matches!(
            e,
            ServerEvent::UserInboxUpdated(u)
                if u.item_id.as_deref() == Some(urgent_item.id.as_str()) && u.open_count == 1
        )
    })
    .await;

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn submitting_linked_page_auto_resolves_user_inbox_item_and_emits_sse() {
    let dir = TempDir::new("ti-user-inbox-page-auto");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");
    let base = handle.base_url();
    let http = Client::new();
    let auth = "Bearer test-token";

    let mut events = handle.state.event_tx.subscribe();

    let space = handle.state.store.create_space("PagesSpace").unwrap();
    let session = handle
        .state
        .store
        .create_session_in_space(&space.id, Some("Owner".into()), "unconfigured", "m")
        .unwrap();

    let page = handle
        .state
        .store
        .create_page(
            &space.id,
            &session.id,
            "Deploy Approval",
            "Confirm deployment",
            vec![PageSection {
                id: "s1".to_string(),
                title: "Confirm".to_string(),
                blocks: vec![PageBlock::Choice {
                    id: "c1".to_string(),
                    title: "Ship?".to_string(),
                    description: None,
                    kind: ChoiceKind::Single,
                    options: vec![ChoiceOption {
                        id: "yes".to_string(),
                        label: "Yes".to_string(),
                        description: None,
                        default: true,
                    }],
                    allow_note: false,
                    required: true,
                }],
            }],
        )
        .unwrap();

    let inbox_item = handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space.id.clone(),
            bot_id: None,
            session_id: Some(session.id.clone()),
            title: "Approve deploy page".to_string(),
            summary: "Please answer the deployment page".to_string(),
            kind: UserInboxKind::Decision,
            urgency: UserInboxUrgency::High,
            link: Some(format!("horsie://page/{}", page.id)),
            dedup_key: Some("deploy-page".to_string()),
        })
        .unwrap();
    assert_eq!(inbox_item.status, UserInboxStatus::Open);

    // Submit the linked page
    let resp = http
        .post(format!("{base}/api/v1/pages/{}/submit", page.id))
        .header("Authorization", auth)
        .json(&json!({
            "responses": [{
                "blockId": "c1",
                "response": { "selected": ["yes"] }
            }],
            "notifySession": false
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(resp.status().is_success());

    // Linked user inbox item should be auto-resolved and SSE emitted
    let _ev = next_matching(&mut events, |e| {
        matches!(
            e,
            ServerEvent::UserInboxUpdated(u)
                if u.item_id.as_deref() == Some(inbox_item.id.as_str()) && u.open_count == 0
        )
    })
    .await;

    let updated = handle
        .state
        .store
        .get_user_inbox_item(&inbox_item.id)
        .unwrap()
        .unwrap();
    assert_eq!(updated.status, UserInboxStatus::Done);
    assert_eq!(updated.resolution_note.as_deref(), Some("Page submitted"));

    handle.shutdown().await.unwrap();
}
