use horsie_api::common::{AgentTarget, NativeAgentTarget};
use horsie_api::events::ServerEvent;
use horsie_api::issues::CreateIssueRequest;
use horsie_api::sessions::CreateSessionRequest;
use horsie_api::spaces::CreateSpaceRequest;
use horsie_client::{ConnectionState, IN_PROCESS_BASE_URL, StreamItem, TiClient};
use horsie_server::runtime::ServerState;
use horsie_server::{start_embedded_server, start_embedded_server_with_state};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;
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

async fn wait_for_connected(sub: &mut horsie_client::EventSubscription) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match sub.recv().await {
                Some(StreamItem::State(ConnectionState::Connected)) => return,
                Some(other) => {
                    panic!("expected ConnectionState::Connected, got {other:?}");
                }
                None => panic!("SSE stream closed before connecting"),
            }
        }
    })
    .await
    .expect("timed out waiting for SSE Connected");
}

async fn wait_for_event<F>(sub: &mut horsie_client::EventSubscription, mut pred: F) -> ServerEvent
where
    F: FnMut(&ServerEvent) -> bool,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match sub.recv().await {
                Some(StreamItem::Event(ev)) if pred(&ev) => return ev,
                Some(StreamItem::Event(_)) => continue,
                Some(StreamItem::State(state)) => {
                    panic!("unexpected SSE state transition while waiting for event: {state:?}");
                }
                None => panic!("SSE stream closed before matching event arrived"),
            }
        }
    })
    .await
    .expect("timed out waiting for matching SSE event")
}

#[tokio::test]
async fn in_process_rest_attachments_and_sse_with_zero_tcp_listeners() {
    let dir = TempDir::new("horsie-inproc-rest-sse");
    let token = "inproc-secret-token".to_string();
    let handle = start_embedded_server(dir.path(), Some(token.clone()))
        .expect("start embedded server");

    // Zero TCP listeners bound in default Desktop-only mode.
    assert!(!handle.is_remote_listening().await);
    assert!(handle.remote_addr().await.is_none());
    assert!(handle.remote_base_url().await.is_none());

    // Auth enforcement still works identically over in-process transport.
    let bad_client = TiClient::in_process(handle.transport(), Some("wrong-token".into()));
    assert!(bad_client.health().await.unwrap_err().is_unauthorized());

    let unauth_client = TiClient::in_process(handle.transport(), None);
    assert!(unauth_client.health().await.unwrap_err().is_unauthorized());

    // Valid in-process client.
    let client = handle.client();
    assert!(client.is_in_process());
    assert_eq!(client.base_url(), IN_PROCESS_BASE_URL);
    assert_eq!(client.token(), Some(token.as_str()));

    // 1. Health
    let health = client.health().await.expect("in-process health");
    assert_eq!(health.status, "ok");
    assert!(health.capabilities.sse);
    assert!(health.capabilities.kanban_issues);

    // 2. Spaces CRUD
    let space = client
        .create_space(&CreateSpaceRequest::new("In-Process Space".into(), None))
        .await
        .expect("create space");
    assert_eq!(space.name, "In-Process Space");

    let spaces = client.list_spaces().await.expect("list spaces");
    assert!(spaces.iter().any(|s| s.id == space.id));

    let fetched_space = client.get_space(&space.id).await.expect("get space");
    assert_eq!(fetched_space.id, space.id);

    // 3. Live SSE subscription over zero-TCP in-process transport
    let mut sub = client
        .subscribe_events(Some(&space.id), None)
        .expect("subscribe in-process SSE");
    wait_for_connected(&mut sub).await;

    // 4. Sessions & Messages (and verify live SSE event delivery)
    let session = client
        .create_session(&CreateSessionRequest::new(
            space.id.clone(),
            Some("In-Process Session".into()),
            Some(AgentTarget::Native(NativeAgentTarget::new(
                "demo".into(),
                "demo-1".into(),
            ))),
        ))
        .await
        .expect("create session");
    assert_eq!(session.title, "In-Process Session");

    let sessions = client
        .list_sessions(Some(&space.id), false)
        .await
        .expect("list sessions");
    assert!(sessions.iter().any(|s| s.id == session.id));

    let msgs = client
        .list_messages(&session.id, false, None)
        .await
        .expect("list messages");
    assert!(msgs.messages.is_empty());

    // Create an issue to confirm IssueUpdated arrives over the in-process SSE stream.
    let issue = client
        .create_space_issue(
            &space.id,
            &CreateIssueRequest::new(
                "Verify in-process SSE".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            ),
        )
        .await
        .expect("create issue");

    let ev = wait_for_event(&mut sub, |ev| {
        matches!(ev, ServerEvent::IssueUpdated(e) if e.issue.id == issue.id)
    })
    .await;
    assert!(matches!(ev, ServerEvent::IssueUpdated(e) if e.issue.title == "Verify in-process SSE"));

    // 5. Binary attachments upload & download over in-process transport
    let session_payload = b"hello from zero-tcp in-process attachment".to_vec();
    let uploaded = client
        .upload_attachment(&session.id, "notes.txt", "text/plain", session_payload.clone())
        .await
        .expect("upload session attachment");
    assert_eq!(uploaded.filename, "notes.txt");
    assert_eq!(uploaded.media_type, "text/plain");
    assert_eq!(uploaded.size_bytes, session_payload.len() as u64);

    let comms_payload = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 42, 99];
    let comms_att = client
        .upload_comms_attachment("pixel.png", "image/png", comms_payload.clone())
        .await
        .expect("upload comms attachment");
    let downloaded = client
        .download_comms_attachment(&comms_att.id)
        .await
        .expect("download comms attachment");
    assert_eq!(downloaded, comms_payload);

    // Still zero TCP listeners bound after all REST, binary, and SSE operations.
    assert!(!handle.is_remote_listening().await);

    sub.close();
    handle.shutdown().await.expect("clean shutdown");
}

#[tokio::test]
async fn dynamic_remote_listener_start_stop_without_disrupting_in_process_client() {
    let dir = TempDir::new("horsie-dynamic-listener");
    let token = "dynamic-listener-token".to_string();
    let handle = start_embedded_server(dir.path(), Some(token.clone()))
        .expect("start embedded server");

    let inproc = handle.client();
    let mut inproc_sub = inproc
        .subscribe_events(None, None)
        .expect("subscribe in-process SSE");
    wait_for_connected(&mut inproc_sub).await;

    assert!(!handle.is_remote_listening().await);
    assert_eq!(inproc.health().await.expect("inproc health").status, "ok");

    // 1. Dynamically enable remote TCP listener on the exact same Router.
    let loopback_ephemeral: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let bound_addr = handle
        .start_remote_listener(loopback_ephemeral)
        .await
        .expect("start remote listener");
    assert!(handle.is_remote_listening().await);
    assert_eq!(handle.remote_addr().await, Some(bound_addr));

    let remote_url = handle
        .remote_base_url()
        .await
        .expect("remote base url present");
    let http_client = TiClient::new(&remote_url, Some(token.clone())).expect("http client");
    assert!(!http_client.is_in_process());

    // HTTP returns 200 with valid token and 401 without token.
    assert_eq!(http_client.health().await.expect("http health").status, "ok");
    let unauth_http = TiClient::new(&remote_url, None).expect("unauth http client");
    assert!(unauth_http.health().await.unwrap_err().is_unauthorized());

    // Mutations via HTTP hit the exact same ServerState & broadcast to the in-process SSE stream.
    let space = http_client
        .create_space(&CreateSpaceRequest::new("Remote Created Space".into(), None))
        .await
        .expect("create space via HTTP");

    let via_inproc = inproc
        .get_space(&space.id)
        .await
        .expect("inproc sees HTTP-created space");
    assert_eq!(via_inproc.name, "Remote Created Space");

    let _ = wait_for_event(&mut inproc_sub, |ev| {
        matches!(ev, ServerEvent::SpacesUpdated(_))
    })
    .await;

    // 2. Dynamically stop the TCP listener; HTTP must fail while in-process stays 100% uninterrupted.
    assert!(handle.stop_remote_listener().await);
    assert!(!handle.is_remote_listening().await);
    assert!(handle.remote_addr().await.is_none());
    assert!(!handle.stop_remote_listener().await);

    // HTTP request to the stopped port must fail (connection refused).
    let fresh_http = TiClient::new(&remote_url, Some(token.clone())).expect("fresh http client");
    assert!(
        fresh_http.health().await.is_err(),
        "HTTP request should fail after remote listener is stopped"
    );

    // In-process client & existing SSE stream remain 100% healthy without reconnecting.
    assert_eq!(
        inproc
            .health()
            .await
            .expect("inproc health after stop")
            .status,
        "ok"
    );

    let session = inproc
        .create_session(&CreateSessionRequest::new(
            space.id.clone(),
            Some("Offline Session".into()),
            Some(AgentTarget::Native(NativeAgentTarget::new(
                "demo".into(),
                "demo-1".into(),
            ))),
        ))
        .await
        .expect("create session in-process while TCP stopped");

    let _ = wait_for_event(&mut inproc_sub, |ev| {
        matches!(ev, ServerEvent::SessionsUpdated(_) | ServerEvent::SessionUpdated(_))
    })
    .await;

    // 3. Dynamically re-enable the TCP listener again and confirm full state continuity.
    let bound_addr_2 = handle
        .start_remote_listener(loopback_ephemeral)
        .await
        .expect("restart remote listener");
    assert!(handle.is_remote_listening().await);
    assert_eq!(handle.remote_addr().await, Some(bound_addr_2));

    let remote_url_2 = handle
        .remote_base_url()
        .await
        .expect("restarted remote base url");
    let http_client_2 = TiClient::new(&remote_url_2, Some(token.clone())).expect("http client 2");
    assert_eq!(
        http_client_2
            .health()
            .await
            .expect("restarted http health")
            .status,
        "ok"
    );
    let remote_sessions = http_client_2
        .list_sessions(Some(&space.id), false)
        .await
        .expect("list sessions via restarted HTTP listener");
    assert!(remote_sessions.iter().any(|s| s.id == session.id));

    inproc_sub.close();
    handle.shutdown().await.expect("clean shutdown");
}

#[tokio::test]
async fn non_loopback_remote_listener_requires_bearer_token() {
    let dir = TempDir::new("horsie-inproc-nonloopback");
    let state = ServerState::initialize(dir.path(), |_| Vec::new()).expect("init state");
    let handle = start_embedded_server_with_state(state, &dir.path(), None, true)
        .expect("start unauthenticated embedded server");

    // In-process works without auth when disable_auth = true.
    assert_eq!(handle.client().health().await.expect("health").status, "ok");

    // Binding non-loopback without a bearer token must be refused.
    let wildcard: SocketAddr = "0.0.0.0:0".parse().unwrap();
    let err = handle
        .start_remote_listener(wildcard)
        .await
        .expect_err("non-loopback without token must fail");
    assert!(
        err.to_string().contains("non-loopback"),
        "unexpected error: {err}"
    );
    assert!(!handle.is_remote_listening().await);

    handle.shutdown().await.expect("clean shutdown");
}
