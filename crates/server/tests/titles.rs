use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use horsie_core::{
    ModelCapabilities, ModelEventStream, ModelInfo, ModelProvider, ModelRequest, ModelStreamEvent,
    StopReason,
};
use horsie_server::{ServerConfig, ServerHandle, start_server};
use tokio_util::sync::CancellationToken;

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

/// Answers every request with one fixed title and counts the calls.
struct TitleProvider {
    calls: AtomicUsize,
}

#[async_trait]
impl ModelProvider for TitleProvider {
    fn id(&self) -> &str {
        "titler"
    }

    fn name(&self) -> &str {
        "Titler"
    }

    fn models(&self) -> Vec<ModelInfo> {
        vec![ModelInfo {
            id: "t1".to_string(),
            name: "t1".to_string(),
            provider_id: "titler".to_string(),
            context_window: None,
            capabilities: ModelCapabilities::default(),
        }]
    }

    async fn stream(
        &self,
        _request: ModelRequest,
        _cancel: CancellationToken,
    ) -> horsie_core::Result<ModelEventStream> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Box::pin(futures::stream::iter(vec![
            Ok(ModelStreamEvent::TextDelta("Fixed Title".to_string())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ])))
    }
}

const TOKEN: &str = "test-token";

async fn api(handle: &ServerHandle, method: reqwest::Method, path: &str, body: Value) -> Value {
    let resp = reqwest::Client::new()
        .request(method, format!("{}/api/v1{path}", handle.base_url()))
        .bearer_auth(TOKEN)
        .json(&body)
        .send()
        .await
        .expect("request");
    assert!(resp.status().is_success(), "{path}: {}", resp.status());
    resp.json().await.expect("json body")
}

async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let ok = tokio::time::timeout(Duration::from_secs(5), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    assert!(ok.is_ok(), "timed out waiting for {what}");
}

#[tokio::test]
async fn server_titles_new_sessions_and_issues_with_the_title_model() {
    let data = TempDir::new("ti-srv-titles");
    let handle = start_server(ServerConfig::local_ephemeral(
        data.0.clone(),
        Some(TOKEN.to_string()),
    ))
    .await
    .expect("start server");
    let state = handle.state.clone();
    let titler = Arc::new(TitleProvider {
        calls: AtomicUsize::new(0),
    });
    state.providers.register(titler.clone());
    api(
        &handle,
        reqwest::Method::PATCH,
        "/settings",
        json!({ "titleModel": { "providerId": "titler", "modelId": "t1" } }),
    )
    .await;
    let space = state.store.create_space("Titles").expect("create space");

    let session = api(
        &handle,
        reqwest::Method::POST,
        "/sessions",
        json!({
            "spaceId": space.id,
            "target": { "type": "Native", "value": { "providerId": "demo", "modelId": "ti-demo-v1" } },
        }),
    )
    .await;
    let session_id = session["id"].as_str().expect("session id").to_string();
    assert_eq!(session["title"], "New Session");

    let mut events = state.event_tx.subscribe();
    api(
        &handle,
        reqwest::Method::POST,
        &format!("/sessions/{session_id}/messages"),
        json!({ "text": "please refactor the config parser" }),
    )
    .await;
    eventually("the generated session title", || {
        state
            .store
            .get_session(&session_id)
            .ok()
            .flatten()
            .is_some_and(|s| s.title == "Fixed Title")
    })
    .await;
    // Clients learn about it through the session-updated event.
    let announced = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(horsie_api::events::ServerEvent::SessionUpdated(e)) = events.recv().await {
                if e.session.id == session_id && e.session.title == "Fixed Title" {
                    return;
                }
            }
        }
    })
    .await;
    assert!(announced.is_ok(), "no SessionUpdated with the new title");
    assert_eq!(titler.calls.load(Ordering::SeqCst), 1);

    // Only a fresh session is titled.
    api(
        &handle,
        reqwest::Method::POST,
        &format!("/sessions/{session_id}/messages"),
        json!({ "text": "and add tests" }),
    )
    .await;

    // Issues are titled only on request; the raw text becomes the description.
    let plain = api(
        &handle,
        reqwest::Method::POST,
        &format!("/spaces/{}/issues", space.id),
        json!({ "title": "keep this exact title" }),
    )
    .await;
    let raw = "the login button does nothing on mobile safari";
    let generated = api(
        &handle,
        reqwest::Method::POST,
        &format!("/spaces/{}/issues", space.id),
        json!({ "title": raw, "description": "", "generateTitle": true }),
    )
    .await;
    let generated_id = generated["id"].as_str().expect("issue id").to_string();
    eventually("the generated issue title", || {
        state
            .store
            .get_issue(&generated_id)
            .ok()
            .flatten()
            .is_some_and(|i| i.title == "Fixed Title" && i.description == raw)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let plain = state
        .store
        .get_issue(plain["id"].as_str().expect("issue id"))
        .expect("get issue")
        .expect("issue exists");
    assert_eq!(plain.title, "keep this exact title");
    assert_eq!(titler.calls.load(Ordering::SeqCst), 2);

    handle.shutdown().await.expect("shutdown");
}
