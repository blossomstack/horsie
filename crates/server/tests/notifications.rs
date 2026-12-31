//! End-to-end integration tests for server-side notifications:
//! device registration API, webhook + ntfy delivery, rules/muting, and non-blocking failures (#HorsieDev/26).

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use horsie_api::bots::InboxSeverity as ApiInboxSeverity;
use horsie_api::notifications::{
    DevicePlatform, NotificationDevice, NotificationDeviceListResponse, NotificationEventRules,
    NotificationHeader, NotificationsConfig, NtfyChannelConfig, RegisterDeviceRequest,
    SpaceNotificationOverride, TestNotificationRequest, TestNotificationResponse,
    WebhookChannelConfig,
};
use horsie_api::sessions::SendMessageRequest;
use horsie_api::settings::{Settings, UpdateSettingsRequest};
use horsie_core::{AgentEvent, QuestionRequest};
use horsie_server::{ServerConfig, ServerHandle, start_server};
use tokio::net::TcpListener;

const TOKEN: &str = "test-notif-token";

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

async fn start(data: &TempDir) -> ServerHandle {
    start_server(ServerConfig::local_ephemeral(
        data.0.clone(),
        Some(TOKEN.to_string()),
    ))
    .await
    .expect("start server")
}

#[derive(Debug, Clone)]
struct RecordedWebhook {
    auth: Option<String>,
    custom_header: Option<String>,
    body: Value,
}

#[derive(Debug, Clone)]
struct RecordedNtfy {
    topic: String,
    auth: Option<String>,
    title: Option<String>,
    priority: Option<String>,
    tags: Option<String>,
    body: String,
}

#[derive(Default)]
struct MockSinkState {
    webhooks: Mutex<Vec<RecordedWebhook>>,
    ntfys: Mutex<Vec<RecordedNtfy>>,
}

async fn handle_webhook(
    State(sink): State<Arc<MockSinkState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> StatusCode {
    sink.webhooks.lock().unwrap().push(RecordedWebhook {
        auth: headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        custom_header: headers
            .get("x-ti-test")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        body,
    });
    StatusCode::OK
}

async fn handle_ntfy(
    State(sink): State<Arc<MockSinkState>>,
    Path(topic): Path<String>,
    headers: HeaderMap,
    body: String,
) -> StatusCode {
    sink.ntfys.lock().unwrap().push(RecordedNtfy {
        topic,
        auth: headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        title: headers
            .get("title")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        priority: headers
            .get("priority")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        tags: headers
            .get("tags")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        body,
    });
    StatusCode::OK
}

async fn start_mock_sink() -> (String, Arc<MockSinkState>, tokio::task::JoinHandle<()>) {
    let sink = Arc::new(MockSinkState::default());
    let app = Router::new()
        .route("/webhook", post(handle_webhook))
        .route("/ntfy/{topic}", post(handle_ntfy))
        .with_state(sink.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), sink, handle)
}

async fn patch_notifications(
    client: &reqwest::Client,
    base: &str,
    cfg: NotificationsConfig,
) -> Settings {
    let req = UpdateSettingsRequest::new(
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(cfg),
        None,
        None,
    );
    let resp = client
        .patch(format!("{base}/api/v1/settings"))
        .bearer_auth(TOKEN)
        .json(&req)
        .send()
        .await
        .expect("PATCH /settings");
    assert_eq!(resp.status(), StatusCode::OK);
    resp.json().await.expect("decode Settings")
}

async fn wait_for_webhook<F>(sink: &Arc<MockSinkState>, predicate: F) -> RecordedWebhook
where
    F: Fn(&RecordedWebhook) -> bool,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(found) = sink.webhooks.lock().unwrap().iter().find(|w| predicate(w)) {
                return found.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for expected webhook")
}

async fn wait_for_ntfy<F>(sink: &Arc<MockSinkState>, predicate: F) -> RecordedNtfy
where
    F: Fn(&RecordedNtfy) -> bool,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(found) = sink.ntfys.lock().unwrap().iter().find(|n| predicate(n)) {
                return found.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for expected ntfy message")
}

#[tokio::test]
async fn device_registration_list_redacts_tokens_and_delete() {
    let data = TempDir::new("ti-notif-devices");
    let handle = start(&data).await;
    let base = handle.base_url();
    let client = reqwest::Client::new();

    let raw_token = "apns_device_token_super_secret_1234567890";
    let reg_resp = client
        .post(format!("{base}/api/v1/notifications/devices"))
        .bearer_auth(TOKEN)
        .json(&RegisterDeviceRequest::new(
            raw_token.to_string(),
            DevicePlatform::Ios,
            "com.blossomstack.ti".to_string(),
            Some("Test iPhone".to_string()),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(reg_resp.status(), StatusCode::OK);
    let dev: NotificationDevice = reg_resp.json().await.unwrap();
    assert_eq!(dev.platform, DevicePlatform::Ios);
    assert_eq!(dev.app_id, "com.blossomstack.ti");
    assert_eq!(dev.label.as_deref(), Some("Test iPhone"));
    assert_eq!(dev.token_redacted, "apns...7890");
    assert!(!dev.token_redacted.contains(raw_token));

    // Upsert same token updates platform & label without duplicating.
    let upsert_resp: NotificationDevice = client
        .post(format!("{base}/api/v1/notifications/devices"))
        .bearer_auth(TOKEN)
        .json(&RegisterDeviceRequest::new(
            raw_token.to_string(),
            DevicePlatform::Macos,
            "com.blossomstack.ti.mac".to_string(),
            Some("Test Mac".to_string()),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(upsert_resp.id, dev.id);
    assert_eq!(upsert_resp.platform, DevicePlatform::Macos);
    assert_eq!(upsert_resp.label.as_deref(), Some("Test Mac"));

    // GET lists redacted token only.
    let list_text = client
        .get(format!("{base}/api/v1/notifications/devices"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!list_text.contains(raw_token), "raw token must never appear in GET response");
    let list: NotificationDeviceListResponse = serde_json::from_str(&list_text).unwrap();
    assert_eq!(list.devices.len(), 1);
    assert_eq!(list.devices[0].token_redacted, "apns...7890");

    // DELETE unregisters the device; second DELETE returns 404.
    let del_resp = client
        .delete(format!("{base}/api/v1/notifications/devices/{raw_token}"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    let del_again = client
        .delete(format!("{base}/api/v1/notifications/devices/{raw_token}"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(del_again.status(), StatusCode::NOT_FOUND);

    let list_after: NotificationDeviceListResponse = client
        .get(format!("{base}/api/v1/notifications/devices"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(list_after.devices.is_empty());

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_failed_and_waiting_for_input_fire_webhook_and_ntfy() {
    let (sink_url, sink, sink_handle) = start_mock_sink().await;
    let data = TempDir::new("ti-notif-events");
    let handle = start(&data).await;
    let base = handle.base_url();
    let client = reqwest::Client::new();

    // Configure webhook + ntfy via PATCH /api/v1/settings.
    let cfg = NotificationsConfig::new(
        true,
        ApiInboxSeverity::Info,
        NotificationEventRules::new(true, true, true, true, false, true),
        vec![],
        Some(WebhookChannelConfig::new(
            true,
            format!("{sink_url}/webhook"),
            Some("wh-secret-xyz".to_string()),
            None,
            vec![NotificationHeader::new(
                "X-Ti-Test".to_string(),
                "yes".to_string(),
            )],
        )),
        Some(NtfyChannelConfig::new(
            true,
            format!("{sink_url}/ntfy"),
            "ti-alerts".to_string(),
            Some("ntfy-tok-abc".to_string()),
            None,
        )),
        None,
    );
    let updated = patch_notifications(&client, &base, cfg).await;
    let notif = updated.notifications.expect("notifications present in Settings");
    assert!(notif.enabled);
    // Secrets are write-only and never echoed back.
    assert_eq!(notif.webhook.as_ref().unwrap().secret, None);
    assert_eq!(notif.webhook.as_ref().unwrap().secret_set, Some(true));
    assert_eq!(notif.ntfy.as_ref().unwrap().token, None);
    assert_eq!(notif.ntfy.as_ref().unwrap().token_set, Some(true));

    // 1. Test endpoint sends to both webhook and ntfy and reports per-channel results.
    let test_resp: TestNotificationResponse = client
        .post(format!("{base}/api/v1/notifications/test"))
        .bearer_auth(TOKEN)
        .json(&TestNotificationRequest::new(
            Some("Ping".to_string()),
            Some("Hello channels".to_string()),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(test_resp.results.len(), 2);
    assert!(test_resp.results.iter().all(|r| r.ok));

    let test_wh = wait_for_webhook(&sink, |w| w.body["event_type"] == "test").await;
    assert_eq!(test_wh.auth.as_deref(), Some("Bearer wh-secret-xyz"));
    assert_eq!(test_wh.custom_header.as_deref(), Some("yes"));
    assert_eq!(test_wh.body["title"], "Ping");
    assert_eq!(test_wh.body["body"], "Hello channels");

    let test_ntfy = wait_for_ntfy(&sink, |n| n.tags.as_deref() == Some("test")).await;
    assert_eq!(test_ntfy.topic, "ti-alerts");
    assert_eq!(test_ntfy.auth.as_deref(), Some("Bearer ntfy-tok-abc"));
    assert_eq!(test_ntfy.title.as_deref(), Some("Ping"));
    assert_eq!(test_ntfy.body, "Hello channels");

    // Create a space and coding session.
    let space = handle.state.store.create_space("Payments").unwrap();
    let sess = handle
        .state
        .store
        .create_session_in_space(&space.id, Some("Fix checkout".to_string()), "missing-provider", "m1")
        .unwrap();

    // 2. Trigger `session_waiting_for_input` via QuestionAsked.
    let _ = handle
        .state
        .agent
        .event_sender()
        .send(AgentEvent::QuestionAsked {
            request: QuestionRequest {
                id: "q-42".to_string(),
                session_id: sess.id.clone(),
                tool_call_id: "tc-42".to_string(),
                prompt: "Deploy to prod?".to_string(),
                options: vec![],
                allow_multiple: false,
                allow_freeform: true,
            },
        });

    let wait_wh = wait_for_webhook(&sink, |w| {
        w.body["event_type"] == "session_waiting_for_input"
            && w.body["session_id"] == sess.id
    })
    .await;
    assert_eq!(wait_wh.body["severity"], "urgent");
    assert_eq!(wait_wh.body["space_id"], space.id);
    assert_eq!(wait_wh.body["space_name"], "Payments");
    assert!(wait_wh.body["title"].as_str().unwrap().contains("Fix checkout"));
    assert!(wait_wh.body["body"].as_str().unwrap().contains("Deploy to prod?"));
    assert!(wait_wh.body["timestamp"].as_str().is_some());

    let wait_ntfy = wait_for_ntfy(&sink, |n| {
        n.tags.as_deref() == Some("session_waiting_for_input")
    })
    .await;
    assert_eq!(wait_ntfy.priority.as_deref(), Some("5"));
    assert!(wait_ntfy.body.contains("Deploy to prod?"));

    // 3. Trigger `session_failed` by sending a message to a session whose provider is unregistered.
    let send_resp = client
        .post(format!("{base}/api/v1/sessions/{}/messages", sess.id))
        .bearer_auth(TOKEN)
        .json(&SendMessageRequest::new(
            "run build".to_string(),
            None,
            None,
            None,
        ))
        .send()
        .await
        .unwrap();
    assert!(send_resp.status().is_success());

    let fail_wh = wait_for_webhook(&sink, |w| {
        w.body["event_type"] == "session_failed" && w.body["session_id"] == sess.id
    })
    .await;
    assert_eq!(fail_wh.body["severity"], "urgent");
    assert_eq!(fail_wh.body["space_id"], space.id);
    assert_eq!(fail_wh.body["space_name"], "Payments");
    assert!(fail_wh.body["title"].as_str().unwrap().contains("Fix checkout"));

    let fail_ntfy =
        wait_for_ntfy(&sink, |n| n.tags.as_deref() == Some("session_failed")).await;
    assert_eq!(fail_ntfy.priority.as_deref(), Some("5"));

    sink_handle.abort();
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn muted_space_and_disabled_rule_do_not_fire() {
    let (sink_url, sink, sink_handle) = start_mock_sink().await;
    let data = TempDir::new("ti-notif-mute");
    let handle = start(&data).await;
    let base = handle.base_url();
    let client = reqwest::Client::new();

    let muted_space = handle.state.store.create_space("Noisy").unwrap();
    let active_space = handle.state.store.create_space("Critical").unwrap();
    let muted_sess = handle
        .state
        .store
        .create_session_in_space(&muted_space.id, Some("Muted task".to_string()), "demo", "demo-1")
        .unwrap();
    let active_sess = handle
        .state
        .store
        .create_session_in_space(&active_space.id, Some("Active task".to_string()), "demo", "demo-1")
        .unwrap();

    // Mute `muted_space`, keep `active_space` unmuted.
    let cfg = NotificationsConfig::new(
        true,
        ApiInboxSeverity::Info,
        NotificationEventRules::new(true, true, true, true, false, true),
        vec![SpaceNotificationOverride::new(
            muted_space.id.clone(),
            true,
            None,
        )],
        Some(WebhookChannelConfig::new(
            true,
            format!("{sink_url}/webhook"),
            None,
            None,
            vec![],
        )),
        None,
        None,
    );
    patch_notifications(&client, &base, cfg).await;

    // Emit waiting event in muted space, then in active space.
    let _ = handle
        .state
        .agent
        .event_sender()
        .send(AgentEvent::QuestionAsked {
            request: QuestionRequest {
                id: "q-muted".to_string(),
                session_id: muted_sess.id.clone(),
                tool_call_id: "tc-m".to_string(),
                prompt: "Should be suppressed".to_string(),
                options: vec![],
                allow_multiple: false,
                allow_freeform: true,
            },
        });
    let _ = handle
        .state
        .agent
        .event_sender()
        .send(AgentEvent::QuestionAsked {
            request: QuestionRequest {
                id: "q-active".to_string(),
                session_id: active_sess.id.clone(),
                tool_call_id: "tc-a".to_string(),
                prompt: "Should fire".to_string(),
                options: vec![],
                allow_multiple: false,
                allow_freeform: true,
            },
        });

    let active_wh = wait_for_webhook(&sink, |w| w.body["session_id"] == active_sess.id).await;
    assert_eq!(active_wh.body["space_id"], active_space.id);
    // Give any stray dispatch a brief moment, then assert muted_space never fired.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !sink
            .webhooks
            .lock()
            .unwrap()
            .iter()
            .any(|w| w.body["space_id"] == muted_space.id),
        "muted space must not fire notifications"
    );

    // Now disable `session_waiting_for_input` rule and emit again on active_space.
    let count_before = sink.webhooks.lock().unwrap().len();
    let cfg_disabled_rule = NotificationsConfig::new(
        true,
        ApiInboxSeverity::Info,
        NotificationEventRules::new(true, false, true, true, false, true),
        vec![],
        Some(WebhookChannelConfig::new(
            true,
            format!("{sink_url}/webhook"),
            None,
            None,
            vec![],
        )),
        None,
        None,
    );
    patch_notifications(&client, &base, cfg_disabled_rule).await;

    let _ = handle
        .state
        .agent
        .event_sender()
        .send(AgentEvent::QuestionAsked {
            request: QuestionRequest {
                id: "q-disabled".to_string(),
                session_id: active_sess.id.clone(),
                tool_call_id: "tc-d".to_string(),
                prompt: "Rule disabled".to_string(),
                options: vec![],
                allow_multiple: false,
                allow_freeform: true,
            },
        });
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        sink.webhooks.lock().unwrap().len(),
        count_before,
        "disabled rule must not fire notifications"
    );

    sink_handle.abort();
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn unreachable_channel_fails_cleanly_without_blocking_session_turn() {
    // Bind and immediately drop a TCP listener to guarantee a closed loopback port.
    let closed_port = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };

    let data = TempDir::new("ti-notif-unreachable");
    let handle = start(&data).await;
    let base = handle.base_url();
    let client = reqwest::Client::new();

    let cfg = NotificationsConfig::new(
        true,
        ApiInboxSeverity::Info,
        NotificationEventRules::new(true, true, true, false, false, true),
        vec![],
        Some(WebhookChannelConfig::new(
            true,
            format!("http://127.0.0.1:{closed_port}/unreachable"),
            None,
            None,
            vec![],
        )),
        None,
        None,
    );
    patch_notifications(&client, &base, cfg).await;

    // 1. Test endpoint reports channel failure cleanly.
    let test_resp: TestNotificationResponse = client
        .post(format!("{base}/api/v1/notifications/test"))
        .bearer_auth(TOKEN)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(test_resp.results.len(), 1);
    assert_eq!(test_resp.results[0].channel, "webhook");
    assert!(!test_resp.results[0].ok);
    assert!(test_resp.results[0].error.is_some());

    // 2. A real session turn using the Demo provider succeeds promptly even with an unreachable webhook.
    let space = handle.state.store.create_space("Demo").unwrap();
    let sess = handle
        .state
        .store
        .create_session_in_space(&space.id, Some("Quick demo".to_string()), "demo", "demo-1")
        .unwrap();

    let started = Instant::now();
    let send_resp = client
        .post(format!("{base}/api/v1/sessions/{}/messages", sess.id))
        .bearer_auth(TOKEN)
        .json(&SendMessageRequest::new(
            "hello".to_string(),
            None,
            None,
            None,
        ))
        .send()
        .await
        .unwrap();
    assert!(send_resp.status().is_success());

    // Wait for the demo assistant reply to be persisted.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let msgs = handle.state.store.load_messages(&sess.id).unwrap_or_default();
            if msgs.len() >= 2 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("demo session turn must complete despite unreachable webhook");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "unreachable webhook must not block session turn"
    );

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn local_desktop_hook_receives_matching_events_and_respects_rules() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use horsie_server::bot_inbox_tool::{SessionTurnOutcome, WaitingForInputKind};
    use horsie_server::notifications::NotificationPayload;

    let data = TempDir::new("ti-notif-local-hook");
    let handle = start(&data).await;
    let base = handle.base_url();
    let client = reqwest::Client::new();

    let enabled = Arc::new(AtomicBool::new(true));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<NotificationPayload>();

    {
        let enabled_flag = enabled.clone();
        handle.state.notifications.set_local_hook(
            "desktop",
            Arc::new(move || enabled_flag.load(Ordering::Relaxed)),
            Arc::new(move |payload, _severity| {
                tx.send(payload)
                    .map_err(|_| "local hook channel closed".to_string())
            }),
        );
    }

    let space = handle.state.store.create_space("DesktopSpace").unwrap();
    let muted_space = handle.state.store.create_space("MutedDesktopSpace").unwrap();
    let sess = handle
        .state
        .store
        .create_session_in_space(&space.id, Some("Build task".to_string()), "demo", "demo-1")
        .unwrap();
    let muted_sess = handle
        .state
        .store
        .create_session_in_space(
            &muted_space.id,
            Some("Muted task".to_string()),
            "demo",
            "demo-1",
        )
        .unwrap();

    // Mute `muted_space` in server settings, while keeping remote notifications disabled.
    let cfg = NotificationsConfig::new(
        false,
        ApiInboxSeverity::Info,
        NotificationEventRules::new(true, true, true, true, false, true),
        vec![SpaceNotificationOverride::new(
            muted_space.id.clone(),
            true,
            None,
        )],
        None,
        None,
        None,
    );
    patch_notifications(&client, &base, cfg).await;

    // 1. Waiting-for-input approval fires on local hook with request_id populated.
    handle.state.notifications.dispatch_waiting_for_input(
        &sess,
        &WaitingForInputKind::Approval {
            request_id: "req-desktop-1".to_string(),
            tool_name: "bash".to_string(),
            reason: "needs user approval".to_string(),
            brief: "cargo test".to_string(),
        },
    );
    let approval = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for local approval notification")
        .expect("channel open");
    assert_eq!(approval.event_type, "session_waiting_for_input");
    assert_eq!(approval.space_id.as_deref(), Some(space.id.as_str()));
    assert_eq!(approval.space_name.as_deref(), Some("DesktopSpace"));
    assert_eq!(approval.session_id.as_deref(), Some(sess.id.as_str()));
    assert_eq!(approval.request_id.as_deref(), Some("req-desktop-1"));

    // 2. Muted space is suppressed on local hook too.
    handle.state.notifications.dispatch_session_turn_outcome(
        &muted_sess,
        &SessionTurnOutcome::Failed("should be muted".to_string()),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), rx.recv())
            .await
            .is_err(),
        "muted space must not fire on local hook"
    );

    // 3. Disabling local hook suppresses events.
    enabled.store(false, Ordering::Relaxed);
    handle.state.notifications.dispatch_session_turn_outcome(
        &sess,
        &SessionTurnOutcome::Failed("hook disabled".to_string()),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), rx.recv())
            .await
            .is_err(),
        "disabled local hook must not fire"
    );

    // 4. Re-enabling local hook receives `POST /api/v1/notifications/test`.
    enabled.store(true, Ordering::Relaxed);
    let test_resp: TestNotificationResponse = client
        .post(format!("{base}/api/v1/notifications/test"))
        .bearer_auth(TOKEN)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(test_resp.results.len(), 1);
    assert_eq!(test_resp.results[0].channel, "desktop");
    assert!(test_resp.results[0].ok);
    let test_payload = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for local test notification")
        .expect("channel open");
    assert_eq!(test_payload.event_type, "test");

    handle.shutdown().await.unwrap();
}
