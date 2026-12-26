use futures::StreamExt;
use jarvis_api::{bots, common, events, issues, sessions, settings, spaces};
use jarvis_core::{
    ApprovalDecision, ApprovalRequest, PolicyDecisionSource, QuestionOption, QuestionRequest,
};
use jarvis_server::{ServerConfig, start_server};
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
    let dir = TempDir::new("jarvis-srv-auth");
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
    let dir = TempDir::new("jarvis-srv-token-policy");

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
    let dir = TempDir::new("jarvis-srv-crud");
    let token = "crud-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let base = handle.base_url();
    let client = Client::new();

    // --- Spaces & Permissions & Projects ---
    let created_space: spaces::Space = client
        .post(format!("{base}/api/v1/spaces"))
        .bearer_auth(&token)
        .json(&spaces::CreateSpaceRequest::new("Alpha Space".to_string()))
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
            Some("demo".to_string()),
            Some("demo-1".to_string()),
            Some(common::ThinkingLevel::High),
            None,
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated_space.name, "Alpha Renamed");
    assert_eq!(updated_space.default_provider_id.as_deref(), Some("demo"));

    let perms: spaces::SpacePermissions = client
        .put(format!(
            "{base}/api/v1/spaces/{}/permissions",
            created_space.id
        ))
        .bearer_auth(&token)
        .json(&spaces::UpdateSpacePermissionsRequest::new(
            Some(true),
            Some(vec!["Safari".to_string()]),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(perms.computer_control_enabled);
    assert_eq!(perms.computer_control_allowed_apps, vec!["Safari"]);

    let project_path = dir.path().join("my-proj");
    std::fs::create_dir_all(&project_path).unwrap();
    let created_project: spaces::Project = client
        .post(format!("{base}/api/v1/projects"))
        .bearer_auth(&token)
        .json(&spaces::CreateProjectRequest::new(
            Some("My Proj".to_string()),
            project_path.to_string_lossy().into_owned(),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created_project.name, "My Proj");

    // --- Sessions ---
    let created_session: sessions::Session = client
        .post(format!("{base}/api/v1/sessions"))
        .bearer_auth(&token)
        .json(&sessions::CreateSessionRequest::new(
            Some(created_space.id.clone()),
            Some(created_project.id.clone()),
            Some("Initial Session".to_string()),
            Some("demo".to_string()),
            Some("demo-1".to_string()),
            None,
            Some(project_path.to_string_lossy().into_owned()),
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
            None,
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
            "Space Manager".to_string(),
            Some("🤖".to_string()),
            Some("demo".to_string()),
            Some("demo-1".to_string()),
            None,
            Some(common::ThinkingLevel::Medium),
            Some(project_path.to_string_lossy().into_owned()),
            Some("Manage this space".to_string()),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created_bot.name, "Space Manager");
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
            Some(created_space.id.clone()),
            Some(14),
            Some(6),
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
    let dir = TempDir::new("jarvis-srv-sse");
    let token = "sse-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let base = handle.base_url();
    let client = Client::new();

    // Create a session using the built-in deterministic DemoProvider
    let sess: sessions::Session = client
        .post(format!("{base}/api/v1/sessions"))
        .bearer_auth(&token)
        .json(&sessions::CreateSessionRequest::new(
            None,
            None,
            Some("SSE Live Turn".to_string()),
            Some("demo".to_string()),
            Some("demo-1".to_string()),
            None,
            Some(dir.path().to_string_lossy().into_owned()),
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

    // Send a user message to trigger a live turn
    let send_resp: sessions::SendMessageResponse = client
        .post(format!("{base}/api/v1/sessions/{}/messages", sess.id))
        .bearer_auth(&token)
        .json(&sessions::SendMessageRequest::new(
            "Hello Jarvis server!".to_string(),
            None,
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!send_resp.queued);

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

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn interactive_question_and_approval_broker_http_roundtrips() {
    let dir = TempDir::new("jarvis-srv-brokers");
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
