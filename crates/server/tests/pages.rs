use reqwest::Client;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;
use horsie_api::events::ServerEvent;
use horsie_core::Role;
use horsie_extensions::{ChoiceKind, ChoiceOption, PageBlock, PageSection};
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

fn sample_sections() -> Vec<PageSection> {
    vec![PageSection {
        id: "sec-1".to_string(),
        title: "Decisions".to_string(),
        blocks: vec![PageBlock::Choice {
            id: "ch-1".to_string(),
            title: "Ship it?".to_string(),
            description: None,
            kind: ChoiceKind::Single,
            options: vec![
                ChoiceOption {
                    id: "yes".to_string(),
                    label: "Yes, ship now".to_string(),
                    description: None,
                    default: true,
                },
                ChoiceOption {
                    id: "wait".to_string(),
                    label: "Wait".to_string(),
                    description: None,
                    default: false,
                },
            ],
            allow_note: true,
            required: true,
        }],
    }]
}

#[tokio::test]
async fn pages_http_crud_submit_wakes_session_and_emits_sse() {
    let dir = TempDir::new("ti-pages-http");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");
    let base = handle.base_url();
    let client = Client::new();
    let auth = "Bearer test-token";

    let mut events = handle.state.event_tx.subscribe();

    let space = handle.state.store.create_space("PagesHTTP").unwrap();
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
            "Release Check",
            "Verify release",
            sample_sections(),
        )
        .unwrap();

    // 1. GET list (ti-api camelCase wire format)
    let list_resp: Value = client
        .get(format!(
            "{base}/api/v1/spaces/{}/pages?session_id={}&status=open",
            space.id, session.id
        ))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list_resp["pages"].as_array().unwrap().len(), 1);
    assert_eq!(list_resp["pages"][0]["id"], page.id);
    assert_eq!(list_resp["pages"][0]["spaceId"], space.id);
    assert_eq!(list_resp["pages"][0]["choiceCount"], 1);
    assert_eq!(list_resp["pages"][0]["answeredCount"], 0);

    // 2. GET detail
    let detail_resp: Value = client
        .get(format!("{base}/api/v1/pages/{}", page.id))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail_resp["title"], "Release Check");
    assert_eq!(detail_resp["status"], "Open");
    assert_eq!(detail_resp["sections"][0]["blocks"][0]["type"], "Choice");

    // 3. PUT draft responses (ti-api camelCase entry list) -> emits PagesUpdated
    let put_resp: Value = client
        .put(format!("{base}/api/v1/pages/{}/responses", page.id))
        .header("Authorization", auth)
        .json(&json!({
            "responses": [
                {
                    "blockId": "ch-1",
                    "response": { "selected": ["yes"], "note": "Draft note" }
                }
            ]
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(put_resp["responses"][0]["blockId"], "ch-1");
    assert_eq!(put_resp["responses"][0]["response"]["selected"][0], "yes");
    next_matching(
        &mut events,
        |ev| matches!(ev, ServerEvent::PagesUpdated(p) if p.entity_id.as_deref() == Some(page.id.as_str())),
    )
    .await;

    // 3b. PUT invalid option returns 400
    let bad_put = client
        .put(format!("{base}/api/v1/pages/{}/responses", page.id))
        .header("Authorization", auth)
        .json(&json!({
            "responses": [
                {
                    "blockId": "ch-1",
                    "response": { "selected": ["nonexistent"] }
                }
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_put.status(), reqwest::StatusCode::BAD_REQUEST);

    // 4. POST submit -> persists status='Submitted', emits PagesUpdated, wakes owning session
    let submit_resp: Value = client
        .post(format!("{base}/api/v1/pages/{}/submit", page.id))
        .header("Authorization", auth)
        .json(&json!({
            "responses": [
                {
                    "blockId": "ch-1",
                    "response": { "selected": ["yes"], "note": "Ready to roll" }
                }
            ]
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(submit_resp["page"]["status"], "Submitted");
    assert_eq!(submit_resp["notifiedSession"], true);
    assert!(submit_resp["messageId"].as_str().is_some());

    // Confirm structured summary user message landed in owning session history
    let msgs = handle.state.store.load_messages(&session.id).unwrap();
    let user_msg = msgs
        .iter()
        .find(|m| m.role == Role::User)
        .expect("submit must post user summary message to owning session");
    let text = user_msg
        .content
        .iter()
        .filter_map(|b| match b {
            horsie_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Release Check"), "summary missing title: {text}");
    assert!(text.contains("Yes, ship now"), "summary missing option label: {text}");
    assert!(text.contains("Ready to roll"), "summary missing note: {text}");

    // 5. POST reopen
    let reopen_resp: Value = client
        .post(format!("{base}/api/v1/pages/{}/reopen", page.id))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reopen_resp["status"], "Open");

    // 6. DELETE -> emits PageDeleted
    let del_resp: Value = client
        .delete(format!("{base}/api/v1/pages/{}", page.id))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(del_resp["ok"], true);
    next_matching(
        &mut events,
        |ev| matches!(ev, ServerEvent::PageDeleted(e) if e.page_id == page.id),
    )
    .await;

    // 404 after delete
    let gone = client
        .get(format!("{base}/api/v1/pages/{}", page.id))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap();
    assert_eq!(gone.status(), reqwest::StatusCode::NOT_FOUND);

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn pages_http_submit_notify_false_and_deleted_session() {
    let dir = TempDir::new("ti-pages-http-edge");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");
    let base = handle.base_url();
    let client = Client::new();
    let auth = "Bearer test-token";

    let space = handle.state.store.create_space("PagesEdge").unwrap();
    let session = handle
        .state
        .store
        .create_session_in_space(&space.id, Some("Owner".into()), "unconfigured", "m")
        .unwrap();

    // (a) notifySession: false -> succeeds without posting a user message
    let page_no_notify = handle
        .state
        .store
        .create_page(
            &space.id,
            &session.id,
            "Silent Submit",
            "",
            sample_sections(),
        )
        .unwrap();
    let silent_resp: Value = client
        .post(format!("{base}/api/v1/pages/{}/submit", page_no_notify.id))
        .header("Authorization", auth)
        .json(&json!({
            "notifySession": false,
            "responses": [
                {
                    "blockId": "ch-1",
                    "response": { "selected": ["wait"] }
                }
            ]
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(silent_resp["page"]["status"], "Submitted");
    assert_eq!(silent_resp["notifiedSession"], false);
    assert!(silent_resp.get("messageId").is_none());
    let msgs = handle.state.store.load_messages(&session.id).unwrap();
    assert!(
        msgs.iter().all(|m| m.role != Role::User),
        "notifySession: false must not post to owning session"
    );

    // (b) deleted owning session -> submit still succeeds and saves responses
    let page_orphan = handle
        .state
        .store
        .create_page(
            &space.id,
            &session.id,
            "Orphaned Submit",
            "",
            sample_sections(),
        )
        .unwrap();
    handle.state.store.delete_session(&session.id).unwrap();

    let orphan_resp: Value = client
        .post(format!("{base}/api/v1/pages/{}/submit", page_orphan.id))
        .header("Authorization", auth)
        .json(&json!({
            "responses": [
                {
                    "blockId": "ch-1",
                    "response": { "selected": ["yes"], "note": "After deletion" }
                }
            ]
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(orphan_resp["page"]["status"], "Submitted");
    assert_eq!(orphan_resp["notifiedSession"], false);
    assert_eq!(
        orphan_resp["page"]["responses"][0]["response"]["note"],
        "After deletion"
    );

    handle.shutdown().await.unwrap();
}
