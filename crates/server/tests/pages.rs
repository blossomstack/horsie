use reqwest::Client;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;
use ti_api::events::ServerEvent;
use ti_core::Role;
use ti_extensions::{ChoiceKind, ChoiceOption, PageBlock, PageSection};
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

    let sections = vec![PageSection {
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
    }];
    let page = handle
        .state
        .store
        .create_page(&space.id, &session.id, "Release Check", "Verify release", sections)
        .unwrap();

    // 1. GET list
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
    assert_eq!(list_resp["pages"][0]["choice_count"], 1);
    assert_eq!(list_resp["pages"][0]["answered_count"], 0);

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

    // 3. PUT draft responses (valid) -> emits PagesUpdated
    let put_resp: Value = client
        .put(format!("{base}/api/v1/pages/{}/responses", page.id))
        .header("Authorization", auth)
        .json(&json!({
            "responses": {
                "ch-1": { "selected": ["yes"], "note": "Draft note" }
            }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(put_resp["responses"]["ch-1"]["selected"][0], "yes");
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
            "responses": {
                "ch-1": { "selected": ["nonexistent"] }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_put.status(), reqwest::StatusCode::BAD_REQUEST);

    // 4. POST submit -> persists status='submitted', emits PagesUpdated, wakes owning session
    let submit_resp: Value = client
        .post(format!("{base}/api/v1/pages/{}/submit", page.id))
        .header("Authorization", auth)
        .json(&json!({
            "responses": {
                "ch-1": { "selected": ["yes"], "note": "Ready to roll" }
            }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(submit_resp["page"]["status"], "submitted");
    assert_eq!(submit_resp["notified_session"], true);
    assert!(submit_resp["message_id"].as_str().is_some());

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
            ti_core::ContentBlock::Text { text } => Some(text.as_str()),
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
    assert_eq!(reopen_resp["status"], "open");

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
