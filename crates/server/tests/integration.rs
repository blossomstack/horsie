use futures::StreamExt;
use horsie_api::{bots, common, events, issues, sessions, settings, spaces};
use horsie_core::{
    ApprovalDecision, ApprovalRequest, PolicyDecisionSource, QuestionOption, QuestionRequest,
};
use horsie_server::{ServerConfig, start_server};
use reqwest::{Client, StatusCode};
use std::path::PathBuf;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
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

#[tokio::test]
async fn health_and_bearer_auth_enforcement_and_shutdown() {
    let dir = TempDir::new("ti-srv-auth");
    let token = "super-secret-test-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let base = handle.base_url();
    let client = Client::new();

    // 1. Missing token -> 401
    let resp = client
        .get(format!("{base}/api/v1/health"))
        .send()
        .await
        .expect("send unauthenticated health");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let err: common::ApiError = resp.json().await.expect("parse ApiError");
    assert_eq!(err.code, "unauthorized");

    // 2. Wrong token -> 401
    let resp = client
        .get(format!("{base}/api/v1/health"))
        .bearer_auth("wrong-token")
        .send()
        .await
        .expect("send bad token health");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 3. Valid Authorization: Bearer <token> -> 200
    let resp = client
        .get(format!("{base}/api/v1/health"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("send valid bearer health");
    assert_eq!(resp.status(), StatusCode::OK);
    let health: common::HealthResponse = resp.json().await.expect("parse HealthResponse");
    assert_eq!(health.status, "ok");
    assert!(health.capabilities.sse);
    assert!(health.capabilities.interactive_brokers);
    assert!(health.capabilities.kanban_issues);
    assert!(health.capabilities.bots);

    // 4. Valid ?token=<token> query param -> 200 (for SSE EventSource)
    let resp = client
        .get(format!("{base}/api/v1/health?token={token}"))
        .send()
        .await
        .expect("send query token health");
    assert_eq!(resp.status(), StatusCode::OK);

    // 5. Graceful shutdown
    handle.shutdown().await.expect("clean shutdown");

    // Server should no longer accept connections
    let after = client.get(format!("{base}/api/v1/health")).send().await;
    assert!(after.is_err());
}

#[tokio::test]
async fn non_loopback_requires_token_and_loopback_auto_persists_token() {
    let dir = TempDir::new("ti-srv-token-policy");

    // Non-loopback without token must fail fast
    let non_loopback = ServerConfig {
        bind_addr: "0.0.0.0:0".parse().unwrap(),
        data_dir: dir.path(),
        token: None,
        disable_auth: false,
    };
    let err = start_server(non_loopback).await;
    assert!(err.is_err(), "non-loopback bind without token must fail");

    // Loopback without explicit token auto-generates and persists server.token
    let handle = start_server(ServerConfig::local_ephemeral(dir.path(), None))
        .await
        .expect("start loopback server with auto token");
    let generated_token = handle
        .token()
        .expect("auto-generated token should exist")
        .to_string();
    let persisted = std::fs::read_to_string(dir.path().join("server.token"))
        .expect("server.token should be written");
    assert_eq!(persisted.trim(), generated_token);

    let client = Client::new();
    let resp = client
        .get(format!("{}/api/v1/health", handle.base_url()))
        .bearer_auth(&generated_token)
        .send()
        .await
        .expect("health with auto token");
    assert_eq!(resp.status(), StatusCode::OK);

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn crud_roundtrips_for_spaces_sessions_issues_bots_and_settings() {
    let dir = TempDir::new("ti-srv-crud");
    let token = "crud-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let base = handle.base_url();
    let client = Client::new();

    // --- Spaces & Permissions ---
    let created_space: spaces::Space = client
        .post(format!("{base}/api/v1/spaces"))
        .bearer_auth(&token)
        .json(&spaces::CreateSpaceRequest::new("Alpha Space".to_string(), None))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created_space.name, "Alpha Space");

    let updated_space: spaces::Space = client
        .patch(format!("{base}/api/v1/spaces/{}", created_space.id))
        .bearer_auth(&token)
        .json(&spaces::UpdateSpaceRequest::new(
            Some("Alpha Renamed".to_string()),
            Some(common::AgentTarget::Native(common::NativeAgentTarget::new(
                "demo".to_string(),
                "demo-1".to_string(),
            ))),
            Some(common::ThinkingLevel::High),
            None,
            None,
            None,
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated_space.name, "Alpha Renamed");
    assert!(matches!(
        updated_space.default_target,
        Some(common::AgentTarget::Native(ref t)) if t.provider_id == "demo"
    ));

    let permissions_url = format!("{base}/api/v1/spaces/{}/permissions", created_space.id);
    // This server registers no computer-control tool (only the macOS desktop app does), so
    // enabling it is refused (#HorsieDev/213); disabling and the allow-list still work.
    // tests/computer_control.rs covers a server with the tool.
    let enable_cc = false;
    {
        let refused = client
            .put(&permissions_url)
            .bearer_auth(&token)
            .json(&spaces::UpdateSpacePermissionsRequest::new(
                Some(true),
                Some(vec!["Safari".to_string()]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    }
    let perms: spaces::SpacePermissions = client
        .put(&permissions_url)
        .bearer_auth(&token)
        .json(&spaces::UpdateSpacePermissionsRequest::new(
            Some(enable_cc),
            Some(vec!["Safari".to_string()]),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(perms.computer_control_enabled, enable_cc);
    assert_eq!(perms.computer_control_allowed_apps, vec!["Safari"]);

    // --- Sessions ---
    let created_session: sessions::Session = client
        .post(format!("{base}/api/v1/sessions"))
        .bearer_auth(&token)
        .json(&sessions::CreateSessionRequest::new(
            created_space.id.clone(),
            Some("Initial Session".to_string()),
            Some(common::AgentTarget::Native(common::NativeAgentTarget::new(
                "demo".to_string(),
                "demo-1".to_string(),
            ))),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created_session.title, "Initial Session");
    assert_eq!(created_session.space_id, created_space.id);
    assert_eq!(
        created_session.target,
        common::AgentTarget::Native(common::NativeAgentTarget::new(
            "demo".to_string(),
            "demo-1".to_string(),
        ))
    );

    let renamed_session: sessions::Session = client
        .patch(format!("{base}/api/v1/sessions/{}", created_session.id))
        .bearer_auth(&token)
        .json(&sessions::UpdateSessionRequest::new(
            Some("Renamed Session".to_string()),
            None,
            None,
            None,
            Some(common::ThinkingLevel::Low),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(renamed_session.title, "Renamed Session");

    let usage: sessions::SessionUsageSummary = client
        .get(format!("{base}/api/v1/sessions/{}/usage", created_session.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(usage.session_id, created_session.id);

    // --- Kanban Issues ---
    let issue1: issues::Issue = client
        .post(format!("{base}/api/v1/spaces/{}/issues", created_space.id))
        .bearer_auth(&token)
        .json(&issues::CreateIssueRequest::new(
            "Build server mode".to_string(),
            Some("Phase 1".to_string()),
            Some(issues::IssueStatus::Todo),
            None,
            None,
            None,
            None,
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(issue1.title, "Build server mode");
    assert_eq!(issue1.number, 1);

    let moved_issue: issues::Issue = client
        .post(format!("{base}/api/v1/issues/{}/move", issue1.id))
        .bearer_auth(&token)
        .json(&issues::MoveIssueRequest::new(
            issues::IssueStatus::InProgress,
            Some(0),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(moved_issue.status, issues::IssueStatus::InProgress);

    let comment: issues::IssueComment = client
        .post(format!("{base}/api/v1/issues/{}/comments", issue1.id))
        .bearer_auth(&token)
        .json(&issues::CreateIssueCommentRequest::new(
            "Looking great!".to_string(),
            Some("user".to_string()),
            None,
            Some("Alice".to_string()),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(comment.body, "Looking great!");

    let detail: issues::IssueDetail = client
        .get(format!("{base}/api/v1/issues/{}", issue1.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail.comments.len(), 1);

    // --- Bots, Inbox & Schedules ---
    let created_bot: bots::Bot = client
        .post(format!("{base}/api/v1/bots"))
        .bearer_auth(&token)
        .json(&bots::CreateBotRequest::new(
            created_space.id.clone(),
            "Space Maintainer".to_string(),
            Some("🤖".to_string()),
            Some(common::AgentTarget::Native(common::NativeAgentTarget::new(
                "demo".to_string(),
                "demo-1".to_string(),
            ))),
            Some(common::ThinkingLevel::Medium),
            Some("Manage this space".to_string()),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created_bot.name, "Space Maintainer");
    assert!(!created_bot.paused);

    let paused_bot: bots::Bot = client
        .post(format!("{base}/api/v1/bots/{}/pause", created_bot.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(paused_bot.paused);

    let resumed_bot: bots::Bot = client
        .post(format!("{base}/api/v1/bots/{}/resume", created_bot.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!resumed_bot.paused);

    let inbox_settings: bots::BotInboxSettings = client
        .put(format!(
            "{base}/api/v1/bots/{}/inbox/settings",
            created_bot.id
        ))
        .bearer_auth(&token)
        .json(&bots::UpdateBotInboxSettingsRequest::new(
            Some(bots::InboxSeverity::Warning),
            Some(120),
            Some(vec!["session_created".to_string()]),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(inbox_settings.digest_interval_secs, 120);
    assert_eq!(
        inbox_settings.immediate_min_severity,
        bots::InboxSeverity::Warning
    );

    let sched: bots::ScheduledTask = client
        .post(format!("{base}/api/v1/bots/{}/schedules", created_bot.id))
        .bearer_auth(&token)
        .json(&bots::CreateScheduleRequest::new(
            "Check board status".to_string(),
            Some("Daily check".to_string()),
            None,
            None,
            Some(60),
            None,
            None,
            Some(5),
            Some(bots::InboxSeverity::Info),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(sched.enabled);

    let paused_sched: bots::ScheduledTask = client
        .post(format!(
            "{base}/api/v1/bots/{}/schedules/{}/pause",
            created_bot.id, sched.id
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!paused_sched.enabled);

    // --- Settings, Providers, Plugins, MCP ---
    let updated_settings: settings::Settings = client
        .patch(format!("{base}/api/v1/settings"))
        .bearer_auth(&token)
        .json(&settings::UpdateSettingsRequest::new(
            Some("light".to_string()),
            Some(common::ThinkingLevel::High),
            Some(common::PermissionMode::Auto),
            None,
            None,
            None,
            None,
            None,
            Some(created_space.id.clone()),
            Some(14),
            Some(6),
            None,
            None,
            None,
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated_settings.theme, "light");
    assert_eq!(updated_settings.archive_retention_days, 14);
    assert_eq!(updated_settings.max_subagents_per_session, 6);

    let providers: settings::ProviderListResponse = client
        .get(format!("{base}/api/v1/providers"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(providers.providers.iter().any(|p| p.id == "demo"));

    let plugins: settings::PluginListResponse = client
        .get(format!("{base}/api/v1/spaces/{}/plugins", created_space.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(plugins.plugins.is_empty());

    let mcp: settings::McpServerListResponse = client
        .get(format!("{base}/api/v1/spaces/{}/mcp", created_space.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(mcp.servers.is_empty());

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn live_turn_streams_sse_events_and_persists_messages() {
    let dir = TempDir::new("ti-srv-sse");
    let token = "sse-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let base = handle.base_url();
    let client = Client::new();

    let spaces: spaces::SpaceListResponse = client
        .get(format!("{base}/api/v1/spaces"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Create a session using the built-in deterministic DemoProvider
    let sess: sessions::Session = client
        .post(format!("{base}/api/v1/sessions"))
        .bearer_auth(&token)
        .json(&sessions::CreateSessionRequest::new(
            spaces.spaces[0].id.clone(),
            Some("SSE Live Turn".to_string()),
            Some(common::AgentTarget::Native(common::NativeAgentTarget::new(
                "demo".to_string(),
                "demo-1".to_string(),
            ))),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Open SSE stream filtered to this session using ?token= query param
    let sse_resp = client
        .get(format!(
            "{base}/api/v1/events?session_id={}&token={token}",
            sess.id
        ))
        .send()
        .await
        .expect("connect SSE");
    assert_eq!(sse_resp.status(), StatusCode::OK);

    // Send a user message with a deterministic client message_id to trigger a live turn
    let client_msg_id = "client-optimistic-msg-001".to_string();
    let send_resp: sessions::SendMessageResponse = client
        .post(format!("{base}/api/v1/sessions/{}/messages", sess.id))
        .bearer_auth(&token)
        .json(&sessions::SendMessageRequest::new(
            "Hello Horsie server!".to_string(),
            None,
            None,
            Some(client_msg_id.clone()),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!send_resp.queued);
    assert_eq!(
        send_resp.message_id, client_msg_id,
        "server should preserve client-supplied message_id"
    );

    // Read SSE chunks until TurnEnd arrives
    let mut byte_stream = sse_resp.bytes_stream();
    let mut buffer = String::new();
    let mut saw_text_delta = false;
    let mut saw_message_added = false;
    let mut saw_turn_end = false;

    let collect = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(chunk) = byte_stream.next().await {
            let bytes = chunk.expect("sse chunk");
            buffer.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(pos) = buffer.find("\n\n") {
                let frame = buffer[..pos].to_string();
                buffer.drain(..pos + 2);
                for line in frame.lines() {
                    if let Some(data) = line.strip_prefix("data:") {
                        let trimmed = data.trim();
                        if let Ok(ev) = serde_json::from_str::<events::ServerEvent>(trimmed) {
                            match ev {
                                events::ServerEvent::TextDelta(_) => saw_text_delta = true,
                                events::ServerEvent::MessageAdded(_) => saw_message_added = true,
                                events::ServerEvent::TurnEnd(_) => {
                                    saw_turn_end = true;
                                    return;
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    })
    .await;

    assert!(collect.is_ok(), "timed out waiting for TurnEnd over SSE");
    assert!(saw_text_delta, "expected TextDelta event over SSE");
    assert!(saw_message_added, "expected MessageAdded event over SSE");
    assert!(saw_turn_end, "expected TurnEnd event over SSE");

    // Verify persisted messages via GET /api/v1/sessions/{id}/messages?text_only=true
    let msg_list: sessions::MessageListResponse = client
        .get(format!(
            "{base}/api/v1/sessions/{}/messages?text_only=true",
            sess.id
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        msg_list.messages.len() >= 2,
        "expected at least user + assistant messages, got {}",
        msg_list.messages.len()
    );
    assert!(
        msg_list.messages.iter().any(|m| m.id == client_msg_id),
        "persisted messages should preserve client-supplied message_id"
    );

    // Sending without message_id falls back to a server-generated UUID.
    let send_resp2: sessions::SendMessageResponse = client
        .post(format!("{base}/api/v1/sessions/{}/messages", sess.id))
        .bearer_auth(&token)
        .json(&sessions::SendMessageRequest::new(
            "Second turn without client id".to_string(),
            None,
            None,
            None,
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!send_resp2.message_id.is_empty());
    assert_ne!(send_resp2.message_id, client_msg_id);

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn interactive_question_and_approval_broker_http_roundtrips() {
    let dir = TempDir::new("ti-srv-brokers");
    let token = "broker-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let base = handle.base_url();
    let client = Client::new();

    // --- 1. QuestionBroker round-trip ---
    let q_id = "q-req-1".to_string();
    let q_broker = handle.state.agent.question_broker.clone();
    let (ev_tx, _ev_rx) = tokio::sync::broadcast::channel(16);
    let q_req = QuestionRequest {
        id: q_id.clone(),
        session_id: "sess-broker".to_string(),
        tool_call_id: "tc-1".to_string(),
        prompt: "Pick an option".to_string(),
        options: vec![QuestionOption {
            id: "opt-a".to_string(),
            label: "Option A".to_string(),
            description: None,
        }],
        allow_multiple: false,
        allow_freeform: true,
    };
    let ev_tx_q = ev_tx.clone();
    let q_task = tokio::spawn(async move {
        q_broker
            .ask(q_req, &ev_tx_q, CancellationToken::new())
            .await
    });

    tokio::time::sleep(Duration::from_millis(25)).await;

    let q_resp: events::BrokerSubmitResponse = client
        .post(format!("{base}/api/v1/questions/{q_id}/answer"))
        .bearer_auth(&token)
        .json(&events::SubmitQuestionAnswerRequest::new(
            vec!["opt-a".to_string()],
            Some("custom note".to_string()),
            false,
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(q_resp.delivered);

    let answer = q_task.await.unwrap().expect("question broker resolved");
    assert_eq!(answer.question_id, q_id);
    assert_eq!(answer.selected_options, vec!["opt-a"]);
    assert_eq!(answer.freeform_text.as_deref(), Some("custom note"));
    assert!(!answer.declined);

    // --- 2. ApprovalBroker round-trip ---
    let a_id = "appr-req-1".to_string();
    let a_broker = handle.state.agent.approval_broker.clone();
    let a_req = ApprovalRequest {
        id: a_id.clone(),
        session_id: "sess-broker".to_string(),
        tool_call_id: "tc-2".to_string(),
        tool_name: "bash".to_string(),
        arguments: serde_json::json!({"command": "echo hi"}),
        reason: "needs user approval".to_string(),
        source: PolicyDecisionSource::Rule,
    };
    let a_task = tokio::spawn(async move {
        a_broker
            .request(a_req, &ev_tx, CancellationToken::new())
            .await
    });

    tokio::time::sleep(Duration::from_millis(25)).await;

    let a_resp: events::BrokerSubmitResponse = client
        .post(format!("{base}/api/v1/approvals/{a_id}/decision"))
        .bearer_auth(&token)
        .json(&events::SubmitApprovalDecisionRequest::new(
            events::ApprovalDecision::AllowForSession,
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(a_resp.delivered);

    let decision = a_task.await.unwrap().expect("approval broker resolved");
    assert_eq!(decision, ApprovalDecision::AllowForSession);

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn composite_space_view_board_and_rich_sse_deltas() {
    let dir = TempDir::new("composite");
    let token = "test-composite-token".to_string();
    let cfg = ServerConfig::local_ephemeral(dir.path().to_path_buf(), Some(token.clone()));
    let handle = start_server(cfg).await.expect("start server");
    let base = handle.base_url();
    let client = reqwest::Client::new();

    // Subscribe to broadcast directly to assert rich SSE delta events
    let mut ev_rx = handle.state.event_tx.subscribe();

    // Create space
    let space: spaces::Space = client
        .post(format!("{base}/api/v1/spaces"))
        .bearer_auth(&token)
        .json(&spaces::CreateSpaceRequest::new("Composite Space".to_string(), None))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Create session -> expect SessionUpdated rich delta
    let session: sessions::Session = client
        .post(format!("{base}/api/v1/sessions"))
        .bearer_auth(&token)
        .json(&sessions::CreateSessionRequest::new(
            space.id.clone(),
            Some("Composite Session".to_string()),
            Some(common::AgentTarget::Native(common::NativeAgentTarget::new(
                "demo".to_string(),
                "demo-1".to_string(),
            ))),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Create bot -> expect BotUpdated rich delta
    let bot: bots::Bot = client
        .post(format!("{base}/api/v1/bots"))
        .bearer_auth(&token)
        .json(&bots::CreateBotRequest::new(
            space.id.clone(),
            "Composite Bot".to_string(),
            Some("🤖".to_string()),
            None,
            None,
            Some("# Composite Bot Instructions".to_string()),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Enqueue an inbox message so the bot has unread inbox items
    let _ = handle.state.store.enqueue_bot_inbox_message(
        &bot.id,
        "test",
        "test_event",
        horsie_core::InboxSeverity::Info,
        "Test title",
        "Test body",
        "{}",
    );
    handle
        .state
        .emit_bot_inbox_updated(space.id.clone(), bot.id.clone());

    // Create issue + comment -> expect IssueUpdated rich delta
    let issue: issues::Issue = client
        .post(format!("{base}/api/v1/spaces/{}/issues", space.id))
        .bearer_auth(&token)
        .json(&issues::CreateIssueRequest::new(
            "Composite Issue".to_string(),
            Some("Test description".to_string()),
            Some(issues::IssueStatus::Todo),
            Some(bot.id.clone()),
            None,
            None,
            None,
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let _comment: issues::IssueComment = client
        .post(format!("{base}/api/v1/issues/{}/comments", issue.id))
        .bearer_auth(&token)
        .json(&issues::CreateIssueCommentRequest::new(
            "Looks good".to_string(),
            None,
            None,
            None,
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // 1. Verify GET /api/v1/spaces/{id}/view composite single-round-trip
    let view: spaces::SpaceViewResponse = client
        .get(format!("{base}/api/v1/spaces/{}/view", space.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(view.active_space_id, space.id);
    assert!(view.spaces.iter().any(|s| s.id == space.id));
    assert!(view.sessions.iter().any(|s| s.id == session.id));
    assert_eq!(view.bots.len(), 1);
    assert_eq!(view.bots[0].bot.id, bot.id);
    // The test event plus `issue_created` from the issue created above.
    assert_eq!(view.bots[0].unread_inbox_count, 2);
    assert_eq!(view.open_issue_count, 1);
    assert!(view.root_bot.is_some());
    assert_eq!(view.spaces[0].id, horsie_extensions::ROOT_SPACE_ID);
    assert_eq!(view.spaces[0].is_root, Some(true));

    // 1b. The root space has its own view like any space: the Horsie root bot is its only bot, and
    // sessions and issues created in it show up there.
    let root_session = handle
        .state
        .store
        .create_session_in_space(horsie_extensions::ROOT_SPACE_ID, None, "openai", "gpt-4o")
        .unwrap();
    handle
        .state
        .store
        .create_issue(horsie_extensions::ROOT_SPACE_ID, "Root issue", "", horsie_core::IssueStatus::Todo, None)
        .unwrap();
    let root_view: spaces::SpaceViewResponse = client
        .get(format!("{base}/api/v1/spaces/{}/view", horsie_extensions::ROOT_SPACE_ID))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(root_view.active_space_id, horsie_extensions::ROOT_SPACE_ID);
    assert_eq!(root_view.bots.len(), 1);
    assert_eq!(root_view.bots[0].bot.id, horsie_extensions::BUILTIN_TI_BOT_ID);
    assert!(root_view.sessions.iter().any(|s| s.id == root_session.id));
    assert!(root_view.sessions.iter().all(|s| s.id != session.id));
    assert_eq!(root_view.open_issue_count, 1);

    // An unknown space falls back to the first user space, not the root space.
    let fallback: spaces::SpaceViewResponse = client
        .get(format!("{base}/api/v1/spaces/no-such-space/view"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(fallback.active_space_id, horsie_extensions::ROOT_SPACE_ID);

    // 2. Verify GET /api/v1/spaces/{id}/board composite single-round-trip
    let board: issues::SpaceBoardResponse = client
        .get(format!("{base}/api/v1/spaces/{}/board", space.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(board.space_id, space.id);
    assert_eq!(board.issues.len(), 1);
    assert_eq!(board.issues[0].issue.id, issue.id);
    assert_eq!(board.issues[0].comment_count, 1);

    // 3. Verify GET /api/v1/sessions/{id}/view composite single-round-trip with pagination
    let m1 = horsie_core::Message::user_text("msg 1");
    let m2 = horsie_core::Message::user_text("msg 2");
    let m3 = horsie_core::Message::user_text("msg 3");
    handle.state.store.append_message(&session.id, &m1).unwrap();
    handle.state.store.append_message(&session.id, &m2).unwrap();
    handle.state.store.append_message(&session.id, &m3).unwrap();

    let view: sessions::SessionViewResponse = client
        .get(format!("{base}/api/v1/sessions/{}/view?limit=2", session.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(view.session.id, session.id);
    assert_eq!(view.messages.len(), 2);
    assert!(view.has_more_messages);
    assert_eq!(view.oldest_message_id.as_deref(), Some(m2.id.as_str()));

    let older: sessions::SessionViewResponse = client
        .get(format!(
            "{base}/api/v1/sessions/{}/view?limit=2&before_id={}",
            session.id, m2.id
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(older.messages.len(), 1);
    assert!(!older.has_more_messages);
    assert_eq!(older.messages[0].id, m1.id);

    // 4. Verify rich SSE delta events were emitted
    let mut saw_session_updated = false;
    let mut saw_bot_updated = false;
    let mut saw_bot_inbox = false;
    let mut saw_issue_updated = false;
    while let Ok(ev) = ev_rx.try_recv() {
        match ev {
            events::ServerEvent::SessionUpdated(e) if e.session.id == session.id => {
                saw_session_updated = true;
            }
            events::ServerEvent::BotUpdated(e) if e.bot.id == bot.id => {
                saw_bot_updated = true;
            }
            events::ServerEvent::BotInboxUpdated(e)
                if e.bot_id == bot.id && e.unread_count == 1 =>
            {
                saw_bot_inbox = true;
            }
            events::ServerEvent::IssueUpdated(e) if e.issue.id == issue.id => {
                saw_issue_updated = true;
            }
            _ => {}
        }
    }
    assert!(saw_session_updated, "expected SessionUpdated rich delta");
    assert!(saw_bot_updated, "expected BotUpdated rich delta");
    assert!(saw_bot_inbox, "expected BotInboxUpdated rich delta with unread_count=1");
    assert!(saw_issue_updated, "expected IssueUpdated rich delta");

    // 5. Verify bot agent.md & memory endpoints (agent.md is DB-backed with zero disk writes)
    let bot_meta = handle.state.store.get_bot(&bot.id).unwrap().unwrap();
    assert!(
        !bot_meta.bot_dir.join("agent.md").exists(),
        "creating a bot must not write agent.md on disk"
    );
    let md: bots::AgentMdResponse = client
        .get(format!("{base}/api/v1/bots/{}/agent-md", bot.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(md.content.contains("Composite Bot Instructions"));

    let updated_md: bots::AgentMdResponse = client
        .put(format!("{base}/api/v1/bots/{}/agent-md", bot.id))
        .bearer_auth(&token)
        .json(&bots::UpdateAgentMdRequest {
            content: "# Updated via HTTP\n\nStored in SQLite only.\n".to_string(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        updated_md.content,
        "# Updated via HTTP\n\nStored in SQLite only.\n"
    );
    assert!(
        !bot_meta.bot_dir.join("agent.md").exists(),
        "PUT /bots/{{id}}/agent-md must not write agent.md on disk"
    );
    let md_after: bots::AgentMdResponse = client
        .get(format!("{base}/api/v1/bots/{}/agent-md", bot.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        md_after.content,
        "# Updated via HTTP\n\nStored in SQLite only.\n"
    );

    let mem: common::MemoryFilesResponse = client
        .get(format!("{base}/api/v1/bots/{}/memory", bot.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!mem.memory_dir.is_empty());
    assert!(mem.files.contains(&"index.md".to_string()));

    // Single-file memory CRUD over HTTP (SQLite-backed, zero disk writes)
    let put_bot_file: serde_json::Value = client
        .put(format!("{base}/api/v1/bots/{}/memory/file", bot.id))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "path": "notes/release.md",
            "content": "# Release Notes\nAll good.\n"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(put_bot_file["path"], "notes/release.md");
    assert_eq!(put_bot_file["content"], "# Release Notes\nAll good.\n");

    let mem_after: common::MemoryFilesResponse = client
        .get(format!("{base}/api/v1/bots/{}/memory", bot.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(mem_after.files.contains(&"notes/release.md".to_string()));

    let get_bot_file: serde_json::Value = client
        .get(format!(
            "{base}/api/v1/bots/{}/memory/file?path=notes/release.md",
            bot.id
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(get_bot_file["content"], "# Release Notes\nAll good.\n");

    // Path traversal returns 400 Bad Request
    let bad_resp = client
        .get(format!(
            "{base}/api/v1/bots/{}/memory/file?path=../secret.md",
            bot.id
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), reqwest::StatusCode::BAD_REQUEST);

    let del_resp = client
        .delete(format!(
            "{base}/api/v1/bots/{}/memory/file?path=notes/release.md",
            bot.id
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), reqwest::StatusCode::OK);

    // Space memory HTTP CRUD
    let space_id = bot.space_id.clone();
    let put_space_file = client
        .put(format!("{base}/api/v1/spaces/{space_id}/memory/file"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "path": "architecture/db.md",
            "content": "SQLite WAL mode.\n"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_space_file.status(), reqwest::StatusCode::OK);

    let space_mem: common::MemoryFilesResponse = client
        .get(format!("{base}/api/v1/spaces/{space_id}/memory"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(space_mem.files.contains(&"architecture/db.md".to_string()));

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn app_started_enqueued_for_unpaused_space_bots_and_the_ti_bot() {
    let dir = TempDir::new("app_started_startup");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    // Ensure two visible spaces: one active bot, one paused bot
    let active_space = handle
        .state
        .store
        .create_space("Active Space")
        .expect("create active space");
    let active_bot = handle
        .state
        .store
        .create_bot(
            &active_space.id,
            "Active Maintainer",
            "bot",
            "system prompt",
            Some(horsie_core::AgentTarget::native("openai", "gpt-4o")),
            horsie_core::ThinkingLevel::Off,
        )
        .expect("create active bot");

    let paused_space = handle
        .state
        .store
        .create_space("Paused Space")
        .expect("create paused space");
    let paused_bot = handle
        .state
        .store
        .create_bot(
            &paused_space.id,
            "Paused Maintainer",
            "bot",
            "system prompt",
            Some(horsie_core::AgentTarget::native("openai", "gpt-4o")),
            horsie_core::ThinkingLevel::Off,
        )
        .expect("create paused bot");
    handle
        .state
        .store
        .set_bot_paused(&paused_bot.id, true, chrono::Utc::now())
        .expect("pause bot");
    let ti_bot = handle
        .state
        .store
        .ensure_builtin_ti_bot(horsie_core::ThinkingLevel::Off)
        .expect("ensure Horsie root bot");

    let delivered = handle
        .state
        .emit_app_started_events(&std::collections::HashSet::new());

    // Active bot must receive app_started
    assert!(
        delivered
            .iter()
            .any(|(sid, bid)| sid == &active_space.id && bid == &active_bot.id),
        "expected app_started for active space bot, got {delivered:?}"
    );
    let active_inbox = handle
        .state
        .store
        .list_unnotified_bot_inbox_messages(&active_bot.id)
        .expect("list active inbox");
    assert_eq!(active_inbox.len(), 1);
    assert_eq!(active_inbox[0].event_type, "app_started");
    // Nothing was cut off by the restart, so it doesn't wake the maintainer.
    assert_eq!(active_inbox[0].severity, horsie_core::InboxSeverity::Low);
    assert!(
        active_inbox[0].title.starts_with("Horsie started (v"),
        "unexpected title: {}",
        active_inbox[0].title
    );
    let meta: serde_json::Value =
        serde_json::from_str(&active_inbox[0].metadata_json).expect("valid json metadata");
    assert_eq!(meta["event"], "app_started");
    assert_eq!(meta["space_id"], active_space.id);

    // Paused bot must NOT receive app_started
    assert!(
        !delivered.iter().any(|(_, bid)| bid == &paused_bot.id),
        "paused bot must not receive app_started"
    );
    let paused_inbox = handle
        .state
        .store
        .list_unnotified_bot_inbox_messages(&paused_bot.id)
        .expect("list paused inbox");
    assert!(paused_inbox.is_empty());

    // The root space's maintainer, the Horsie root bot, receives it like any maintainer
    assert!(
        delivered
            .iter()
            .any(|(sid, bid)| sid == horsie_extensions::ROOT_SPACE_ID && *bid == ti_bot.id),
        "the Horsie root bot must receive app_started"
    );
    let root_inbox = handle
        .state
        .store
        .list_bot_inbox_messages(&ti_bot.id, true, 10)
        .expect("list root bot inbox");
    assert!(
        root_inbox
            .iter()
            .any(|m| m.event_type == "app_started"
                && m.severity == horsie_core::InboxSeverity::Urgent)
    );

    handle.shutdown().await.expect("shutdown");
}

/// Starts a server whose `settings.json` holds `settings`, and creates one space in it.
async fn server_with_space(
    dir: &TempDir,
    settings: serde_json::Value,
) -> (horsie_server::ServerHandle, Client, String, String) {
    std::fs::write(dir.path().join("settings.json"), settings.to_string()).unwrap();
    let token = "space-default-target-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(dir.path(), Some(token.clone())))
        .await
        .expect("start server");
    let client = Client::new();
    let space: spaces::Space = client
        .post(format!("{}/api/v1/spaces", handle.base_url()))
        .bearer_auth(&token)
        .json(&spaces::CreateSpaceRequest::new("Targets".to_string(), None))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    (handle, client, token, space.id)
}

async fn create_untargeted_session(
    handle: &horsie_server::ServerHandle,
    client: &Client,
    token: &str,
    space_id: &str,
) -> sessions::Session {
    let resp = client
        .post(format!("{}/api/v1/sessions", handle.base_url()))
        .bearer_auth(token)
        .json(&sessions::CreateSessionRequest::new(space_id.to_string(), None, None))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    resp.json().await.unwrap()
}

fn external_agents_enabled() -> serde_json::Value {
    serde_json::json!({
        "claude_code": { "enabled": true },
        "pi": { "enabled": true },
    })
}

#[tokio::test]
async fn new_session_uses_the_space_default_target() {
    let dir = TempDir::new("ti-srv-space-target");
    let (handle, client, token, space_id) = server_with_space(
        &dir,
        serde_json::json!({
            "default_target": { "type": "pi" },
            "external_agents": external_agents_enabled(),
        }),
    )
    .await;

    let updated: spaces::Space = client
        .patch(format!("{}/api/v1/spaces/{space_id}", handle.base_url()))
        .bearer_auth(&token)
        .json(&spaces::UpdateSpaceRequest::new(
            None,
            Some(common::AgentTarget::ClaudeCode(
                common::ClaudeCodeAgentTarget::new(Some("opus".to_string())),
            )),
            None,
            None,
            None,
            None,
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(matches!(updated.default_target, Some(common::AgentTarget::ClaudeCode(_))));

    let sess = create_untargeted_session(&handle, &client, &token, &space_id).await;
    match sess.target {
        common::AgentTarget::ClaudeCode(t) => assert_eq!(t.model.as_deref(), Some("opus")),
        other => panic!("expected the space's Claude Code default, got {other:?}"),
    }

    // Clearing the space default falls back to the global default.
    let cleared: spaces::Space = client
        .patch(format!("{}/api/v1/spaces/{space_id}", handle.base_url()))
        .bearer_auth(&token)
        .json(&spaces::UpdateSpaceRequest::new(None, None, None, Some(true), None, None))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(cleared.default_target.is_none());
    let sess = create_untargeted_session(&handle, &client, &token, &space_id).await;
    assert!(matches!(sess.target, common::AgentTarget::Pi(_)), "{:?}", sess.target);

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn new_session_without_space_default_uses_the_global_default_target() {
    let dir = TempDir::new("ti-srv-global-target");
    let (handle, client, token, space_id) = server_with_space(
        &dir,
        serde_json::json!({
            "default_target": { "type": "pi", "model": "glm" },
            "external_agents": external_agents_enabled(),
        }),
    )
    .await;

    let sess = create_untargeted_session(&handle, &client, &token, &space_id).await;
    match sess.target {
        common::AgentTarget::Pi(t) => assert_eq!(t.model.as_deref(), Some("glm")),
        other => panic!("expected the global Pi default, got {other:?}"),
    }

    // Clearing the global default leaves nothing to fall back on.
    let cleared: settings::Settings = client
        .patch(format!("{}/api/v1/settings", handle.base_url()))
        .bearer_auth(&token)
        .json(&settings::UpdateSettingsRequest::new(
            None, None, None, None, None, None, Some(true), None, None, None, None, None, None,
            None,
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(cleared.default_target.is_none());
    let resp = client
        .post(format!("{}/api/v1/sessions", handle.base_url()))
        .bearer_auth(&token)
        .json(&sessions::CreateSessionRequest::new(space_id.clone(), None, None))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn new_session_without_any_default_target_is_rejected() {
    let dir = TempDir::new("ti-srv-no-default-target");
    let (handle, client, token, space_id) =
        server_with_space(&dir, serde_json::json!({})).await;

    let resp = client
        .post(format!("{}/api/v1/sessions", handle.base_url()))
        .bearer_auth(&token)
        .json(&sessions::CreateSessionRequest::new(space_id.clone(), None, None))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let err: common::ApiError = resp.json().await.unwrap();
    assert_eq!(err.message, "No default model: set one in Settings or for this space.");
    assert!(handle.state.store.list_sessions_in_space(&space_id).unwrap().is_empty());

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn issue_labels_crud_assignment_filtering_and_inbox() {
    let dir = TempDir::new("ti-srv-issue-labels");
    let (handle, client, token, space_id) =
        server_with_space(&dir, serde_json::json!({})).await;
    let base = handle.base_url();

    // Ensure space maintainer bot exists so we can assert inbox events on label updates.
    let bot = handle
        .state
        .store
        .ensure_space_bot(&space_id, horsie_core::ThinkingLevel::Medium)
        .unwrap();

    // Create a label explicitly.
    let resp = client
        .post(format!("{base}/api/v1/spaces/{space_id}/labels"))
        .bearer_auth(&token)
        .json(&issues::CreateIssueLabelRequest::new(
            "bug".to_string(),
            Some("#d73a4a".to_string()),
            Some("Defect".to_string()),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let bug: issues::IssueLabel = resp.json().await.unwrap();
    assert_eq!(bug.name, "bug");
    assert_eq!(bug.color, "#d73a4a");

    // Duplicate label (case-insensitive) returns 409 Conflict.
    let dup = client
        .post(format!("{base}/api/v1/spaces/{space_id}/labels"))
        .bearer_auth(&token)
        .json(&issues::CreateIssueLabelRequest::new(
            "BUG".to_string(),
            None,
            None,
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(dup.status(), StatusCode::CONFLICT);

    // Create two issues with labels (auto-creating 'ios' and 'server').
    let i1: issues::Issue = client
        .post(format!("{base}/api/v1/spaces/{space_id}/issues"))
        .bearer_auth(&token)
        .json(&issues::CreateIssueRequest::new(
            "Crash on launch".to_string(),
            Some("Happens on iOS".to_string()),
            Some(issues::IssueStatus::Todo),
            None,
            None,
            None,
            Some(vec!["bug".to_string(), "ios".to_string()]),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let i1_names: Vec<&str> = i1
        .labels
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|l| l.name.as_str())
        .collect();
    assert_eq!(i1_names, vec!["bug", "ios"]);

    let i2: issues::Issue = client
        .post(format!("{base}/api/v1/spaces/{space_id}/issues"))
        .bearer_auth(&token)
        .json(&issues::CreateIssueRequest::new(
            "Timeout on sync".to_string(),
            Some("Backend timeout".to_string()),
            Some(issues::IssueStatus::Review),
            None,
            None,
            None,
            Some(vec!["bug".to_string(), "server".to_string()]),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Update labels via PUT /issues/{id}/labels -> emits Low issue_updated inbox event.
    let i1_upd: issues::Issue = client
        .put(format!("{base}/api/v1/issues/{}/labels", i1.id))
        .bearer_auth(&token)
        .json(&issues::SetIssueLabelsRequest::new(vec![
            "bug".to_string(),
            "ios".to_string(),
            "ux".to_string(),
        ]))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(i1_upd.labels.as_deref().unwrap().len(), 3);

    let inbox = handle
        .state
        .store
        .list_bot_inbox_messages(&bot.id, false, 50)
        .unwrap();
    assert!(inbox.iter().any(|m| {
        m.event_type == "issue_updated"
            && m.severity == horsie_core::InboxSeverity::Low
            && m.body.contains("changed: labels")
    }));

    // Filter issues by labels (any / all), multi-status, and q.
    let list_all: issues::IssueListResponse = client
        .get(format!(
            "{base}/api/v1/spaces/{space_id}/issues?labels=bug,ux&label_match=all"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list_all.issues.len(), 1);
    assert_eq!(list_all.issues[0].id, i1.id);

    let list_multi: issues::IssueListResponse = client
        .get(format!(
            "{base}/api/v1/spaces/{space_id}/issues?status=todo,review&labels=ios,server&q=sync"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list_multi.issues.len(), 1);
    assert_eq!(list_multi.issues[0].id, i2.id);

    // Board includes space labels and supports the same filters.
    let board: issues::SpaceBoardResponse = client
        .get(format!("{base}/api/v1/spaces/{space_id}/board?labels=server"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(board.issues.len(), 1);
    assert_eq!(board.issues[0].issue.id, i2.id);
    assert_eq!(board.labels.as_deref().unwrap().len(), 4); // bug, ios, server, ux

    // Update & delete a label.
    let renamed: issues::IssueLabel = client
        .patch(format!("{base}/api/v1/labels/{}", bug.id))
        .bearer_auth(&token)
        .json(&issues::UpdateIssueLabelRequest::new(
            Some("defect".to_string()),
            Some("#ff0000".to_string()),
            None,
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(renamed.name, "defect");
    assert_eq!(renamed.color, "#ff0000");

    let del_ok: common::OkResponse = client
        .delete(format!("{base}/api/v1/labels/{}", bug.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(del_ok.ok);

    let labels_after: issues::IssueLabelListResponse = client
        .get(format!("{base}/api/v1/spaces/{space_id}/labels"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!labels_after.labels.iter().any(|l| l.id == bug.id));

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn space_tags_http_lifecycle_and_validation() {
    let dir = TempDir::new("ti-srv-space-tags");
    let token = "space-tags-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(dir.path(), Some(token.clone())))
        .await
        .expect("start server");
    let base = handle.base_url();
    let client = Client::new();

    // Invalid tags on POST return 400.
    let bad_create = client
        .post(format!("{base}/api/v1/spaces"))
        .bearer_auth(&token)
        .json(&spaces::CreateSpaceRequest::new(
            "Bad Tags".to_string(),
            Some(vec!["  ".to_string()]),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_create.status(), StatusCode::BAD_REQUEST);

    // POST with tags normalizes & deduplicates.
    let created: spaces::Space = client
        .post(format!("{base}/api/v1/spaces"))
        .bearer_auth(&token)
        .json(&spaces::CreateSpaceRequest::new(
            "Tagged Space".to_string(),
            Some(vec![
                "  Work ".to_string(),
                "iOS  App".to_string(),
                "WORK".to_string(),
            ]),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        created.tags,
        Some(vec!["work".to_string(), "ios app".to_string()])
    );

    // GET /spaces/{id} returns tags.
    let fetched: spaces::Space = client
        .get(format!("{base}/api/v1/spaces/{}", created.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        fetched.tags,
        Some(vec!["work".to_string(), "ios app".to_string()])
    );

    // PATCH omitting `tags` preserves existing tags.
    let renamed: spaces::Space = client
        .patch(format!("{base}/api/v1/spaces/{}", created.id))
        .bearer_auth(&token)
        .json(&spaces::UpdateSpaceRequest::new(
            Some("Tagged Renamed".to_string()),
            None,
            None,
            None,
            None,
            None,
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(renamed.name, "Tagged Renamed");
    assert_eq!(
        renamed.tags,
        Some(vec!["work".to_string(), "ios app".to_string()])
    );

    // PATCH with invalid tags returns 400 and does NOT rename the space.
    let bad_patch = client
        .patch(format!("{base}/api/v1/spaces/{}", created.id))
        .bearer_auth(&token)
        .json(&spaces::UpdateSpaceRequest::new(
            Some("Should Not Rename".to_string()),
            None,
            None,
            None,
            None,
            Some(vec!["bad\ntag".to_string()]),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_patch.status(), StatusCode::BAD_REQUEST);

    let after_bad: spaces::Space = client
        .get(format!("{base}/api/v1/spaces/{}", created.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after_bad.name, "Tagged Renamed");
    assert_eq!(
        after_bad.tags,
        Some(vec!["work".to_string(), "ios app".to_string()])
    );

    // PATCH with `tags: []` clears tags.
    let cleared: spaces::Space = client
        .patch(format!("{base}/api/v1/spaces/{}", created.id))
        .bearer_auth(&token)
        .json(&spaces::UpdateSpaceRequest::new(
            None,
            None,
            None,
            None,
            None,
            Some(vec![]),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cleared.tags, Some(vec![]));

    // GET /spaces returns all spaces including the cleared tags field.
    let list: spaces::SpaceListResponse = client
        .get(format!("{base}/api/v1/spaces"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entry = list
        .spaces
        .iter()
        .find(|s| s.id == created.id)
        .expect("space in list");
    assert_eq!(entry.tags, Some(vec![]));

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn space_and_bot_plugins_http_routes_read_write_sqlite() {
    let dir = std::env::temp_dir().join(format!("ti-server-plugins-http-{}", horsie_core::new_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let token = "test-plugins-token".to_string();
    let cfg = ServerConfig::local_ephemeral(dir.clone(), Some(token.clone()));
    let handle = start_server(cfg).await.expect("start server");
    let base = format!("http://{}", handle.local_addr);
    let client = reqwest::Client::new();

    let space = handle.state.store.create_space("PluginSpace").unwrap();
    let bot = handle
        .state
        .store
        .ensure_space_bot(&space.id, horsie_core::ThinkingLevel::Medium)
        .unwrap();

    // Seed a custom skill in SQLite for both space and bot.
    handle
        .state
        .store
        .write_plugin_file(
            &horsie_extensions::SessionStore::space_profile_id(&space.id),
            horsie_extensions::PLUGIN_KIND_CUSTOM,
            "skills/deploy/SKILL.md",
            "---\nname: deploy\ndescription: Deploy app\n---\nRun deploy\n",
        )
        .unwrap();
    handle
        .state
        .store
        .write_plugin_file(
            &horsie_extensions::SessionStore::bot_profile_id(&bot.id),
            horsie_extensions::PLUGIN_KIND_CUSTOM,
            "skills/triage/SKILL.md",
            "---\nname: triage\ndescription: Triage issues\n---\nRun triage\n",
        )
        .unwrap();

    // 1. Space list plugins returns Custom plugin from SQLite.
    let list: settings::PluginListResponse = client
        .get(format!("{base}/api/v1/spaces/{}/plugins", space.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list.plugins.len(), 1);
    assert_eq!(list.plugins[0].id, "custom");
    assert!(list.plugins[0].enabled);
    assert_eq!(list.plugins[0].skill_names, vec!["deploy"]);

    // 2. Toggle space plugin enabled=false persists in SQLite.
    let toggled: settings::PluginListResponse = client
        .put(format!("{base}/api/v1/spaces/{}/plugins/custom", space.id))
        .bearer_auth(&token)
        .json(&settings::SetPluginEnabledRequest::new(false))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!toggled.plugins[0].enabled);

    // 3. Install a local plugin bundle into Space via HTTP -> stored in SQLite.
    let local_bundle = dir.join("my-pack");
    std::fs::create_dir_all(local_bundle.join("skills/greet")).unwrap();
    std::fs::write(
        local_bundle.join("skills/greet/SKILL.md"),
        "---\nname: greet\ndescription: Greet user\n---\nHello\n",
    )
    .unwrap();
    let installed: settings::InstallPluginResponse = client
        .post(format!("{base}/api/v1/spaces/{}/plugins/install", space.id))
        .bearer_auth(&token)
        .json(&settings::InstallPluginRequest::new(
            local_bundle.to_string_lossy().to_string(),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(installed.installed_name, "my-pack");
    assert!(installed.plugins.iter().any(|p| p.id == "my-pack"));

    // 4. Bot plugins list & toggle read/write SQLite independently of space.
    let bot_list: settings::PluginListResponse = client
        .get(format!("{base}/api/v1/bots/{}/plugins", bot.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bot_list.plugins.len(), 1);
    assert_eq!(bot_list.plugins[0].id, "custom");
    assert!(bot_list.plugins[0].enabled);
    assert_eq!(bot_list.plugins[0].skill_names, vec!["triage"]);

    let bot_toggled: settings::PluginListResponse = client
        .put(format!("{base}/api/v1/bots/{}/plugins/custom", bot.id))
        .bearer_auth(&token)
        .json(&settings::SetPluginEnabledRequest::new(false))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!bot_toggled.plugins[0].enabled);

    handle.shutdown().await.expect("shutdown");
}
