use horsie_api::bots::{
    AckInboxRequest, CreateBotRequest, CreateScheduleRequest, InboxSeverity,
    UpdateBotInboxSettingsRequest, UpdateBotRequest,
};
use horsie_api::events::{
    ApprovalDecision, ServerEvent, SubmitApprovalDecisionRequest, SubmitQuestionAnswerRequest,
};
use horsie_api::issues::{
    CreateIssueCommentRequest, CreateIssueRequest, IssueStatus, MoveIssueRequest,
    ReorderIssueRequest, UpdateIssueRequest,
};
use horsie_api::common::{AgentTarget, NativeAgentTarget};
use horsie_api::sessions::{CreateSessionRequest, UpdateSessionRequest};
use horsie_api::settings::UpdateSettingsRequest;
use horsie_api::spaces::{
    CreateSpaceRequest, UpdateSpacePermissionsRequest, UpdateSpaceRequest,
};
use horsie_client::{ConnectionState, TiClient, StreamItem};
use horsie_core::{
    ApprovalDecision as CoreApprovalDecision, ApprovalRequest, PolicyDecisionSource,
    QuestionOption, QuestionRequest,
};
use horsie_server::{ServerConfig, start_server};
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
async fn client_crud_roundtrips_for_spaces_sessions_issues_bots_and_settings() {
    let dir = TempDir::new("ti-client-crud");
    let token = "client-test-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    // Unauthorized client gets 401
    let bad_client = TiClient::new(handle.base_url(), Some("wrong".into())).unwrap();
    let err = bad_client.health().await.unwrap_err();
    assert!(err.is_unauthorized());

    // Valid client
    let client = TiClient::new(handle.base_url(), Some(token)).unwrap();
    let health = client.health().await.expect("health");
    assert_eq!(health.status, "ok");
    assert!(health.capabilities.sse);

    // Spaces
    let space = client
        .create_space(&CreateSpaceRequest::new("Client Space".into(), None))
        .await
        .expect("create space");
    assert_eq!(space.name, "Client Space");

    let spaces = client.list_spaces().await.expect("list spaces");
    assert!(spaces.iter().any(|s| s.id == space.id));

    let renamed = client
        .update_space(
            &space.id,
            &UpdateSpaceRequest::new(
                Some("Renamed Space".into()),
                None,
                None,
                None,
                None,
                None,
            ),
        )
        .await
        .expect("update space");
    assert_eq!(renamed.name, "Renamed Space");

    // The test server registers no computer-control tool (only the macOS desktop app does),
    // so enabling it is refused; disabling and the allow-list still work.
    let enable_cc = false;
    {
        client
            .update_space_permissions(
                &space.id,
                &UpdateSpacePermissionsRequest::new(Some(true), None),
            )
            .await
            .expect_err("enabling computer control without the tool is refused");
    }
    let perms = client
        .update_space_permissions(
            &space.id,
            &UpdateSpacePermissionsRequest::new(Some(enable_cc), Some(vec!["Finder".into()])),
        )
        .await
        .expect("update permissions");
    assert_eq!(perms.computer_control_enabled, enable_cc);
    assert_eq!(perms.computer_control_allowed_apps, vec!["Finder"]);

    let fetched_perms = client
        .get_space_permissions(&space.id)
        .await
        .expect("get permissions");
    assert_eq!(fetched_perms, perms);

    assert!(std::path::Path::new(&space.workspace_dir).is_dir());

    let _stats = client
        .get_global_stats(Some("7d"), None)
        .await
        .expect("global stats");
    let _space_stats = client
        .get_space_stats(&space.id, Some("24h"))
        .await
        .expect("space stats");

    // Sessions & Messages
    let sess = client
        .create_session(&CreateSessionRequest::new(
            space.id.clone(),
            Some("Client Session".into()),
            Some(AgentTarget::Native(NativeAgentTarget::new("demo".into(), "demo-1".into()))),
        ))
        .await
        .expect("create session");
    assert_eq!(sess.title, "Client Session");

    let sess_updated = client
        .update_session(
            &sess.id,
            &UpdateSessionRequest::new(
                Some("Updated Title".into()),
                None,
                None,
                None,
                None,
            ),
        )
        .await
        .expect("update session");
    assert_eq!(sess_updated.title, "Updated Title");

    let fetched_sess = client.get_session(&sess.id).await.expect("get session");
    assert_eq!(fetched_sess.title, "Updated Title");

    let sessions = client
        .list_sessions(Some(&space.id), false)
        .await
        .expect("list sessions");
    assert!(sessions.iter().any(|s| s.id == sess.id));

    let msgs = client
        .list_messages(&sess.id, false, Some(20))
        .await
        .expect("list messages");
    assert_eq!(msgs.session_id, sess.id);

    let usage = client
        .get_session_usage(&sess.id)
        .await
        .expect("session usage");
    assert_eq!(usage.session_id, sess.id);

    let interrupt_res = client
        .interrupt_session(&sess.id)
        .await
        .expect("interrupt session");
    assert!(!interrupt_res.ok); // not currently running

    // Kanban Issues
    let issue1 = client
        .create_space_issue(
            &space.id,
            &CreateIssueRequest::new(
                "First issue".into(),
                Some("Initial description".into()),
                Some(IssueStatus::Todo),
                None,
                None,
                None,
                None,
            ),
        )
        .await
        .expect("create issue 1");
    let issue2 = client
        .create_space_issue(
            &space.id,
            &CreateIssueRequest::new(
                "Second issue".into(),
                None,
                Some(IssueStatus::Todo),
                None,
                None,
                None,
                None,
            ),
        )
        .await
        .expect("create issue 2");

    let reordered = client
        .reorder_issue(&issue2.id, &ReorderIssueRequest::new(0))
        .await
        .expect("reorder issue");
    assert_eq!(reordered.position, 0);

    let moved = client
        .move_issue(
            &issue1.id,
            &MoveIssueRequest::new(IssueStatus::InProgress, Some(0)),
        )
        .await
        .expect("move issue");
    assert_eq!(moved.status, IssueStatus::InProgress);

    let updated_issue = client
        .update_issue(
            &issue1.id,
            &UpdateIssueRequest::new(Some("First issue edited".into()), None, None, None, None),
        )
        .await
        .expect("update issue");
    assert_eq!(updated_issue.title, "First issue edited");

    let comment = client
        .add_issue_comment(
            &issue1.id,
            &CreateIssueCommentRequest::new(
                "Looks great".into(),
                Some("user".into()),
                None,
                Some("Tester".into()),
            ),
        )
        .await
        .expect("add comment");
    assert_eq!(comment.body, "Looks great");

    let detail = client.get_issue(&issue1.id).await.expect("get issue detail");
    assert_eq!(detail.comments.len(), 1);
    assert_eq!(client.list_issue_comments(&issue1.id).await.unwrap().len(), 1);
    assert!(client.list_issue_links(&issue1.id).await.unwrap().is_empty());

    let space_issues = client
        .list_space_issues(&space.id, None)
        .await
        .expect("list issues");
    assert_eq!(space_issues.len(), 2);

    // Bots, Inbox & Schedules
    let bot = client
        .create_bot(&CreateBotRequest::new(
            space.id.clone(),
            "Ops Bot".into(),
            Some("🤖".into()),
            None,
            None,
            Some("# Ops".into()),
        ))
        .await
        .expect("create bot");
    assert_eq!(bot.name, "Ops Bot");

    let bot_updated = client
        .update_bot(
            &bot.id,
            &UpdateBotRequest::new(
                Some("Ops Bot v2".into()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            ),
        )
        .await
        .expect("update bot");
    assert_eq!(bot_updated.name, "Ops Bot v2");

    let paused = client.pause_bot(&bot.id).await.expect("pause bot");
    assert!(paused.paused);
    let resumed = client.resume_bot(&bot.id).await.expect("resume bot");
    assert!(!resumed.paused);

    let inbox_settings = client
        .update_bot_inbox_settings(
            &bot.id,
            &UpdateBotInboxSettingsRequest::new(Some(InboxSeverity::Warning), Some(120), None),
        )
        .await
        .expect("update inbox settings");
    assert_eq!(inbox_settings.immediate_min_severity, InboxSeverity::Warning);
    assert_eq!(inbox_settings.digest_interval_secs, 120);

    let _inbox_msgs = client
        .list_bot_inbox(&bot.id, false, Some(10))
        .await
        .expect("list inbox");
    let ack = client
        .ack_bot_inbox(&bot.id, &AckInboxRequest::new(None, Some(true)))
        .await
        .expect("ack inbox");
    assert_eq!(ack.acked_count, 0);

    let sched = client
        .create_bot_schedule(
            &bot.id,
            &CreateScheduleRequest::new(
                "Ping status".into(),
                Some("Hourly".into()),
                None,
                None,
                Some(3600),
                None,
                None,
                None,
                Some(InboxSeverity::Info),
            ),
        )
        .await
        .expect("create schedule");
    let paused_sched = client
        .pause_bot_schedule(&bot.id, &sched.id)
        .await
        .expect("pause schedule");
    assert!(!paused_sched.enabled);
    let resumed_sched = client
        .resume_bot_schedule(&bot.id, &sched.id)
        .await
        .expect("resume schedule");
    assert!(resumed_sched.enabled);
    assert_eq!(
        client.list_bot_schedules(&bot.id, true).await.unwrap().len(),
        1
    );
    client
        .delete_bot_schedule(&bot.id, &sched.id)
        .await
        .expect("delete schedule");

    // Settings, Providers, Plugins, MCP
    let settings = client
        .update_settings(&UpdateSettingsRequest::new(
            Some("light".into()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(space.id.clone()),
            Some(14),
            Some(8),
            None,
            None,
            None,
        ))
        .await
        .expect("update settings");
    assert_eq!(settings.theme, "light");
    assert_eq!(settings.archive_retention_days, 14);

    let providers = client.list_providers().await.expect("list providers");
    assert!(!providers.is_empty());

    assert!(client.list_space_plugins(&space.id).await.unwrap().is_empty());
    assert!(client.list_space_mcp(&space.id).await.unwrap().is_empty());
    assert!(client.list_bot_plugins(&bot.id).await.unwrap().is_empty());
    assert!(client.list_bot_mcp(&bot.id).await.unwrap().is_empty());

    // Bot avatar upload / download / delete roundtrip via HorsieClient
    let sample_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89";
    let uploaded_bot = client
        .upload_bot_avatar(&bot.id, "image/png", sample_png.to_vec())
        .await
        .expect("upload bot avatar");
    assert_eq!(uploaded_bot.has_avatar, Some(true));
    let ver = uploaded_bot.avatar_version.clone().expect("avatar_version");
    let (dl_bytes, dl_mime) = client
        .download_bot_avatar(&bot.id, Some(&ver))
        .await
        .expect("download bot avatar");
    assert_eq!(dl_bytes, sample_png);
    assert_eq!(dl_mime, "image/png");
    let cleared_bot = client
        .delete_bot_avatar(&bot.id)
        .await
        .expect("delete bot avatar");
    assert_eq!(cleared_bot.has_avatar, Some(false));
    assert!(cleared_bot.avatar_url.is_none());

    // Cleanup CRUD
    client.archive_session(&sess.id).await.expect("archive session");
    client.delete_session(&sess.id).await.expect("delete session");
    client.delete_issue(&issue1.id).await.expect("delete issue 1");
    // Deleting a space's maintainer bot directly is rejected by store policy; deleting the space cleans it up.
    assert!(client.delete_bot(&bot.id).await.is_err());
    client.delete_space(&space.id).await.expect("delete space");

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn client_interactive_brokers_question_and_approval_roundtrip() {
    let dir = TempDir::new("ti-client-brokers");
    let token = "broker-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let client = TiClient::new(handle.base_url(), Some(token)).unwrap();

    // 1. Question broker roundtrip
    let q_id = "q-req-1".to_string();
    let q_broker = handle.state.agent.question_broker.clone();
    let (ev_tx, _ev_rx) = tokio::sync::broadcast::channel(16);
    let q_ev_tx = ev_tx.clone();
    let q_wait = tokio::spawn({
        let q_id = q_id.clone();
        async move {
            let req = QuestionRequest {
                id: q_id,
                session_id: "sess-1".into(),
                tool_call_id: "tc-1".into(),
                prompt: "Pick an option".into(),
                options: vec![QuestionOption {
                    id: "opt-a".into(),
                    label: "Option A".into(),
                    description: None,
                }],
                allow_multiple: false,
                allow_freeform: true,
            };
            q_broker.ask(req, &q_ev_tx, CancellationToken::new()).await
        }
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    let q_resp = client
        .submit_question_answer(
            &q_id,
            &SubmitQuestionAnswerRequest::new(vec!["opt-a".into()], Some("looks good".into()), false),
        )
        .await
        .expect("submit question answer");
    assert!(q_resp.delivered);

    let answer = q_wait.await.unwrap().expect("question answer");
    assert_eq!(answer.selected_options, vec!["opt-a"]);
    assert_eq!(answer.freeform_text.as_deref(), Some("looks good"));
    assert!(!answer.declined);

    // 2. Approval broker roundtrip
    let a_id = "a-req-1".to_string();
    let a_broker = handle.state.agent.approval_broker.clone();
    let a_wait = tokio::spawn({
        let a_id = a_id.clone();
        async move {
            let req = ApprovalRequest {
                id: a_id,
                session_id: "sess-1".into(),
                tool_call_id: "tc-2".into(),
                tool_name: "bash".into(),
                arguments: serde_json::json!({"command": "echo hi"}),
                reason: "confirm bash".into(),
                source: PolicyDecisionSource::Rule,
            };
            a_broker.request(req, &ev_tx, CancellationToken::new()).await
        }
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    let a_resp = client
        .submit_approval_decision(
            &a_id,
            &SubmitApprovalDecisionRequest::new(ApprovalDecision::AllowOnce),
        )
        .await
        .expect("submit approval decision");
    assert!(a_resp.delivered);

    let decision = a_wait.await.unwrap().expect("approval decision");
    assert_eq!(decision, CoreApprovalDecision::AllowOnce);

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn client_sse_streams_events_and_auto_reconnects_after_server_restart() {
    let dir = TempDir::new("ti-client-sse-reconnect");
    let token = "sse-token".to_string();
    let handle1 = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server 1");
    let addr = handle1.local_addr;

    let client = TiClient::new(handle1.base_url(), Some(token.clone())).unwrap();
    let mut sub = client
        .subscribe_events(None, None)
        .expect("subscribe events");

    // 1. Expect initial Connected state
    let first = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("timeout waiting for connected")
        .expect("stream open");
    assert!(matches!(first, StreamItem::State(ConnectionState::Connected)));

    // 2. Trigger a mutation and verify SSE delivers SpacesUpdated
    let created = client
        .create_space(&CreateSpaceRequest::new("SSE Space".into(), None))
        .await
        .expect("create space");

    let ev = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match sub.recv().await {
                Some(StreamItem::Event(ServerEvent::SpacesUpdated(p)))
                    if p.space_id.as_deref() == Some(created.id.as_str()) =>
                {
                    break p;
                }
                Some(_) => continue,
                None => panic!("stream ended prematurely"),
            }
        }
    })
    .await
    .expect("timeout waiting for SpacesUpdated");
    assert_eq!(ev.space_id.as_deref(), Some(created.id.as_str()));

    // 3. Shut down server 1 -> client should transition to Reconnecting
    handle1.shutdown().await.expect("shutdown server 1");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match sub.recv().await {
                Some(StreamItem::State(ConnectionState::Reconnecting { .. })) => break,
                Some(_) => continue,
                None => panic!("stream closed instead of reconnecting"),
            }
        }
    })
    .await
    .expect("timeout waiting for Reconnecting state");

    // 4. Restart server on the exact same SocketAddr -> client should auto-reconnect!
    let handle2 = start_server(ServerConfig {
        bind_addr: addr,
        data_dir: dir.path(),
        token: Some(token),
        disable_auth: false,
    })
    .await
    .expect("restart server on same port");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match sub.recv().await {
                Some(StreamItem::State(ConnectionState::Connected)) => break,
                Some(_) => continue,
                None => panic!("stream closed while waiting to reconnect"),
            }
        }
    })
    .await
    .expect("timeout waiting for reconnected state");

    // 5. Verify events flow again after reconnect
    let created2 = client
        .create_space(&CreateSpaceRequest::new("After Reconnect".into(), None))
        .await
        .expect("create space 2");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match sub.recv().await {
                Some(StreamItem::Event(ServerEvent::SpacesUpdated(p)))
                    if p.space_id.as_deref() == Some(created2.id.as_str()) =>
                {
                    break;
                }
                Some(_) => continue,
                None => panic!("stream ended prematurely after reconnect"),
            }
        }
    })
    .await
    .expect("timeout waiting for post-reconnect SpacesUpdated");

    sub.close();
    handle2.shutdown().await.expect("shutdown server 2");
}

#[tokio::test]
async fn client_composite_endpoints_and_sse_rich_deltas() {
    let dir = TempDir::new("client-composite");
    let token = "client-composite-token".to_string();
    let cfg = ServerConfig::local_ephemeral(dir.path().to_path_buf(), Some(token.clone()));
    let handle = start_server(cfg).await.expect("start server");
    let client = TiClient::new(handle.base_url(), Some(token)).expect("build client");

    let mut sub = client
        .subscribe_events(None, None)
        .expect("subscribe events");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match sub.recv().await {
                Some(StreamItem::State(ConnectionState::Connected)) => break,
                Some(_) => continue,
                None => panic!("SSE closed before connected"),
            }
        }
    })
    .await
    .expect("timeout waiting for SSE Connected");

    // Create space, session, bot, issue, and delete issue while streaming SSE
    let space = client
        .create_space(&CreateSpaceRequest::new("Client Composite".into(), None))
        .await
        .expect("create space");

    let session = client
        .create_session(&CreateSessionRequest::new(
            space.id.clone(),
            Some("Client View Session".into()),
            Some(AgentTarget::Native(NativeAgentTarget::new("demo".into(), "demo-1".into()))),
        ))
        .await
        .expect("create session");

    let bot = client
        .create_bot(&CreateBotRequest::new(
            space.id.clone(),
            "Client Bot".into(),
            Some("🤖".into()),
            None,
            None,
            Some("# Instructions".into()),
        ))
        .await
        .expect("create bot");

    let issue = client
        .create_space_issue(
            &space.id,
            &CreateIssueRequest::new(
                "Client Board Issue".into(),
                Some("Body".into()),
                Some(IssueStatus::InProgress),
                Some(bot.id.clone()),
                None,
                None,
                None,
            ),
        )
        .await
        .expect("create issue");

    // Composite 1: get_space_view
    let ws = client
        .get_space_view(&space.id, false)
        .await
        .expect("get_space_view");
    assert_eq!(ws.active_space_id, space.id);
    assert!(ws.sessions.iter().any(|s| s.id == session.id));
    assert_eq!(ws.bots.len(), 1);
    assert_eq!(ws.bots[0].bot.id, bot.id);
    assert_eq!(ws.open_issue_count, 1);

    // Composite 2: get_session_view
    let view = client
        .get_session_view(&session.id, Some(20), None, false)
        .await
        .expect("get_session_view");
    assert_eq!(view.session.id, session.id);
    assert!(!view.has_more_messages);

    // Composite 3: get_space_board
    let board = client
        .get_space_board(&space.id)
        .await
        .expect("get_space_board");
    assert_eq!(board.issues.len(), 1);
    assert_eq!(board.issues[0].issue.id, issue.id);

    // Delete issue to trigger IssueDeleted SSE delta
    client.delete_issue(&issue.id).await.expect("delete issue");

    // Verify rich SSE deltas arrived over the live HTTP SSE stream
    let mut saw_session = false;
    let mut saw_bot = false;
    let mut saw_issue_updated = false;
    let mut saw_issue_deleted = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(saw_session && saw_bot && saw_issue_updated && saw_issue_deleted) {
            match sub.recv().await {
                Some(StreamItem::Event(ServerEvent::SessionUpdated(e)))
                    if e.session.id == session.id =>
                {
                    saw_session = true;
                }
                Some(StreamItem::Event(ServerEvent::BotUpdated(e))) if e.bot.id == bot.id => {
                    saw_bot = true;
                }
                Some(StreamItem::Event(ServerEvent::IssueUpdated(e))) if e.issue.id == issue.id => {
                    saw_issue_updated = true;
                }
                Some(StreamItem::Event(ServerEvent::IssueDeleted(e)))
                    if e.issue_id == issue.id && e.space_id == space.id =>
                {
                    saw_issue_deleted = true;
                }
                Some(_) => continue,
                None => panic!("SSE stream ended before all rich deltas received"),
            }
        }
    })
    .await
    .expect("timeout waiting for rich SSE deltas");

    sub.close();
    handle.shutdown().await.expect("shutdown server");
}

/// Serves `GET /v1/models` once per connection, recording each request's Authorization header.
async fn spawn_models_endpoint(
    models: &'static str,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_bg = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let auth = req
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("authorization").then(|| v.trim().to_string())
                });
            seen_bg.lock().unwrap().push(auth);
            let body = format!(r#"{{"data":[{models}]}}"#);
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    (format!("http://{addr}/v1"), seen)
}

#[tokio::test]
async fn client_provider_configs_mask_keys_and_edit_through_the_server() {
    use horsie_api::settings::{ProviderKind, UpdateProviderConfigRequest};

    let dir = TempDir::new("ti-client-providers");
    // Pin Anthropic unconfigured so an ANTHROPIC_API_KEY in the env can't leak in.
    std::fs::write(
        dir.path().join("settings.json"),
        r#"{"anthropic":{"base_url":"https://api.anthropic.com","api_key":null,"models":["claude-sonnet-4-5"]}}"#,
    )
    .unwrap();
    let token = "client-test-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(dir.path(), Some(token.clone())))
        .await
        .expect("start server");
    let client = TiClient::new(handle.base_url(), Some(token.clone())).unwrap();

    let configs = client.list_provider_configs().await.unwrap();
    let ids: Vec<&str> = configs.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, vec!["vertex", "openai", "anthropic"]);
    let anthropic = configs.iter().find(|c| c.id == "anthropic").unwrap();
    assert_eq!(anthropic.kind, ProviderKind::Anthropic);
    assert!(!anthropic.api_key_set && !anthropic.active);

    let set_key = |key: &str| {
        UpdateProviderConfigRequest::new(
            None,
            None,
            Some(key.to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
    };
    let anthropic = client
        .update_provider_config("anthropic", &set_key("sk-secret"))
        .await
        .unwrap();
    assert!(anthropic.api_key_set && anthropic.active);
    let raw = reqwest::Client::new()
        .get(format!("{}/api/v1/provider-configs", handle.base_url()))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!raw.contains("sk-secret"), "API key leaked: {raw}");
    let stored = handle
        .state
        .store
        .get_server_setting("app_settings")
        .unwrap()
        .expect("app_settings row in SQLite");
    assert!(stored.contains("sk-secret"));
    // Legacy settings.json on disk is left untouched as backup.
    let on_disk = std::fs::read_to_string(dir.path().join("settings.json")).unwrap();
    assert!(!on_disk.contains("sk-secret"));

    let anthropic = client.add_provider_model("anthropic", "claude-x").await.unwrap();
    assert_eq!(anthropic.models, vec!["claude-sonnet-4-5", "claude-x"]);
    let anthropic = client
        .remove_provider_model("anthropic", "claude-sonnet-4-5")
        .await
        .unwrap();
    assert_eq!(anthropic.models, vec!["claude-x"]);
    let catalog = client.list_providers().await.unwrap();
    let live = catalog.iter().find(|p| p.id == "anthropic").expect("anthropic live");
    assert_eq!(live.models.len(), 1);
    assert!(live.models[0].context_window > 0);

    // Custom endpoint: created unconfigured, active once it has a base URL.
    let custom = client.create_custom_provider(None, None).await.unwrap();
    assert_eq!(custom.id, "openai-custom-2");
    assert_eq!(custom.kind, ProviderKind::CustomOpenAi);
    assert!(!custom.active);
    let (models_url, seen) = spawn_models_endpoint(r#"{"id":"m-1"},{"id":"m-2"}"#).await;
    let custom = client
        .update_provider_config(
            &custom.id,
            &UpdateProviderConfigRequest::new(
                Some("Local".to_string()),
                Some(models_url.clone()),
                Some("k-custom".to_string()),
                None,
                None,
                None,
                Some(vec!["m-1".to_string()]),
                None,
                None,
                None,
            ),
        )
        .await
        .unwrap();
    assert!(custom.active && custom.api_key_set);
    assert_eq!(custom.name, "Local");
    assert!(client.list_providers().await.unwrap().iter().any(|p| p.id == custom.id));

    // Discovery uses the saved key unless the caller overrides it.
    let found = client
        .discover_provider_models(&custom.id, None, None)
        .await
        .unwrap();
    assert_eq!(found, vec!["m-1", "m-2"]);
    client
        .discover_provider_models(&custom.id, Some(models_url), Some(String::new()))
        .await
        .unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![Some("Bearer k-custom".to_string()), None]
    );

    client.delete_custom_provider(&custom.id).await.unwrap();
    assert!(!client.list_provider_configs().await.unwrap().iter().any(|c| c.id == custom.id));
    assert!(!client.list_providers().await.unwrap().iter().any(|p| p.id == custom.id));
    assert!(client.delete_custom_provider("anthropic").await.is_err());
    assert!(client.get_provider_config("nope").await.is_err());

    handle.shutdown().await.expect("shutdown");
}

/// A mock Anthropic-compatible service: `GET /v1/models` lists `model`, any `POST` streams a
/// reply naming `tag`. Records each request's (request line, x-api-key, authorization, body).
async fn spawn_anthropic_endpoint(
    tag: &'static str,
    model: &'static str,
) -> (
    String,
    std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>, Option<String>, String)>>>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_bg = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let seen = seen_bg.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 16384];
                let (head, body) = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let Some(end) = text.find("\r\n\r\n") else { continue };
                    let head = text[..end].to_string();
                    let len = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if buf.len() >= end + 4 + len {
                        break (head, String::from_utf8_lossy(&buf[end + 4..]).to_string());
                    }
                };
                let header = |name: &str| {
                    head.lines().find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
                    })
                };
                let line = head.lines().next().unwrap_or("").to_string();
                seen.lock().unwrap().push((
                    line.clone(),
                    header("x-api-key"),
                    header("authorization"),
                    body,
                ));
                let (ctype, payload) = if line.starts_with("GET /v1/models") {
                    (
                        "application/json",
                        format!(r#"{{"data":[{{"id":"{model}"}}],"has_more":false}}"#),
                    )
                } else {
                    let events = [
                        r#"{"type":"message_start","message":{"usage":{"input_tokens":5}}}"#.to_string(),
                        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#.to_string(),
                        format!(r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"reply-from-{tag}"}}}}"#),
                        r#"{"type":"content_block_stop","index":0}"#.to_string(),
                        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#.to_string(),
                        r#"{"type":"message_stop"}"#.to_string(),
                    ];
                    (
                        "text/event-stream",
                        events.iter().map(|e| format!("data: {e}\n\n")).collect(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), seen)
}

async fn wait_for_reply(client: &TiClient, session_id: &str, needle: &str) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let msgs = client.list_messages(session_id, false, None).await.unwrap();
            if serde_json::to_string(&msgs).unwrap().contains(needle) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no reply containing {needle} in {session_id}"));
}

#[tokio::test]
async fn client_custom_anthropic_providers_run_side_by_side() {
    use horsie_api::settings::{
        AnthropicAuthStyle, AnthropicThinkingMode, CustomProviderKind, ProviderKind,
        UpdateProviderConfigRequest,
    };

    let dir = TempDir::new("ti-client-custom-anthropic");
    std::fs::write(
        dir.path().join("settings.json"),
        r#"{"anthropic":{"base_url":"https://api.anthropic.com","api_key":"sk-builtin","models":["claude-opus-5-5"]}}"#,
    )
    .unwrap();
    let token = "client-test-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(dir.path(), Some(token.clone())))
        .await
        .expect("start server");
    let client = TiClient::new(handle.base_url(), Some(token.clone())).unwrap();

    let (kimi_url, kimi_seen) = spawn_anthropic_endpoint("kimi", "kimi-k2").await;
    let (glm_url, glm_seen) = spawn_anthropic_endpoint("glm", "glm-4.6").await;

    let kimi = client
        .create_custom_provider(Some("Kimi".into()), Some(CustomProviderKind::Anthropic))
        .await
        .unwrap();
    let glm = client
        .create_custom_provider(Some("GLM".into()), Some(CustomProviderKind::Anthropic))
        .await
        .unwrap();
    // An OpenAI-compatible one alongside: ids stay unique across kinds.
    let openai = client.create_custom_provider(None, None).await.unwrap();
    assert_eq!(kimi.id, "anthropic-custom-2");
    assert_eq!(glm.id, "anthropic-custom-3");
    // One counter for both kinds.
    assert_eq!(openai.id, "openai-custom-4");
    assert_eq!(kimi.kind, ProviderKind::CustomAnthropic);
    assert_eq!(openai.kind, ProviderKind::CustomOpenAi);
    // Safe defaults: x-api-key, no thinking, no caching; inactive until it has a URL.
    assert_eq!(kimi.auth_style, Some(AnthropicAuthStyle::ApiKey));
    assert_eq!(kimi.thinking_mode, Some(AnthropicThinkingMode::Off));
    assert_eq!(kimi.prompt_caching, Some(false));
    assert!(!kimi.active);

    let configure = |url: &str, key: &str, style: AnthropicAuthStyle| {
        let mut req = UpdateProviderConfigRequest::new(
            None,
            Some(url.to_string()),
            Some(key.to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        req.auth_style = Some(style);
        req
    };
    let kimi = client
        .update_provider_config(&kimi.id, &configure(&kimi_url, "sk-kimi-secret", AnthropicAuthStyle::Bearer))
        .await
        .unwrap();
    let glm = client
        .update_provider_config(&glm.id, &configure(&glm_url, "sk-glm-secret", AnthropicAuthStyle::ApiKey))
        .await
        .unwrap();
    assert!(kimi.active && kimi.api_key_set);
    assert_eq!(kimi.auth_style, Some(AnthropicAuthStyle::Bearer));
    assert!(glm.active && glm.api_key_set);

    // Keys are write-only: never in any provider response.
    for path in ["provider-configs", "providers"] {
        let raw = reqwest::Client::new()
            .get(format!("{}/api/v1/{path}", handle.base_url()))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        for secret in ["sk-kimi-secret", "sk-glm-secret", "sk-builtin"] {
            assert!(!raw.contains(secret), "API key leaked in /{path}: {raw}");
        }
    }

    // Discovery (Anthropic models list) and the connection test, with each auth style.
    assert_eq!(
        client.discover_provider_models(&kimi.id, None, None).await.unwrap(),
        vec!["kimi-k2"]
    );
    assert_eq!(
        client.discover_provider_models(&glm.id, None, None).await.unwrap(),
        vec!["glm-4.6"]
    );
    let test = client.test_provider_auth(&glm.id).await.unwrap();
    assert!(test.ok, "{}", test.message);
    client.add_provider_model(&kimi.id, "kimi-k2").await.unwrap();
    client.add_provider_model(&glm.id, "glm-4.6").await.unwrap();

    // Both are registered for turns, next to the built-in Anthropic.
    let catalog = client.list_providers().await.unwrap();
    for id in [kimi.id.as_str(), glm.id.as_str(), "anthropic"] {
        assert!(catalog.iter().any(|p| p.id == id), "{id} not registered");
    }
    let names: Vec<&str> = catalog.iter().map(|p| p.name.as_str()).collect();
    assert!(names.contains(&"Kimi") && names.contains(&"GLM"));

    // A session runs on one, a bot on the other.
    let space = client
        .create_space(&CreateSpaceRequest::new("Compat".into(), None))
        .await
        .unwrap();
    let session = client
        .create_session(&CreateSessionRequest::new(
            space.id.clone(),
            Some("On Kimi".into()),
            Some(AgentTarget::Native(NativeAgentTarget::new(kimi.id.clone(), "kimi-k2".into()))),
        ))
        .await
        .unwrap();
    client
        .send_message(
            &session.id,
            &horsie_api::sessions::SendMessageRequest::new("hello".into(), None, None, None),
        )
        .await
        .unwrap();
    wait_for_reply(&client, &session.id, "reply-from-kimi").await;

    let bot = client
        .create_bot(&CreateBotRequest::new(
            space.id.clone(),
            "GLM Bot".into(),
            None,
            Some(AgentTarget::Native(NativeAgentTarget::new(glm.id.clone(), "glm-4.6".into()))),
            None,
            None,
        ))
        .await
        .unwrap();
    client
        .send_message(
            &bot.session_id,
            &horsie_api::sessions::SendMessageRequest::new("hello".into(), None, None, None),
        )
        .await
        .unwrap();
    wait_for_reply(&client, &bot.session_id, "reply-from-glm").await;

    // Each service saw only its own key, in its own style, with no thinking or cache fields.
    let kimi_turns: Vec<_> = kimi_seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.0.starts_with("POST /v1/messages"))
        .cloned()
        .collect();
    assert!(!kimi_turns.is_empty());
    for (_, x_api_key, auth, body) in &kimi_turns {
        assert_eq!(auth.as_deref(), Some("Bearer sk-kimi-secret"));
        assert_eq!(x_api_key, &None);
        assert!(body.contains("\"model\":\"kimi-k2\""));
        assert!(!body.contains("cache_control") && !body.contains("\"thinking\":{"), "{body}");
    }
    let glm_turns: Vec<_> = glm_seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.0.starts_with("POST /v1/messages"))
        .cloned()
        .collect();
    assert!(!glm_turns.is_empty());
    for (_, x_api_key, auth, body) in &glm_turns {
        assert_eq!(x_api_key.as_deref(), Some("sk-glm-secret"));
        assert_eq!(auth, &None);
        assert!(body.contains("\"model\":\"glm-4.6\""));
    }

    // Turning caching and budget thinking on changes the next request.
    let mut req = UpdateProviderConfigRequest::new(None, None, None, None, None, None, None, None, None, None);
    req.thinking_mode = Some(AnthropicThinkingMode::Budget);
    req.prompt_caching = Some(true);
    let kimi = client.update_provider_config(&kimi.id, &req).await.unwrap();
    assert_eq!(kimi.thinking_mode, Some(AnthropicThinkingMode::Budget));
    assert_eq!(kimi.prompt_caching, Some(true));
    let before = kimi_seen.lock().unwrap().len();
    client
        .send_message(
            &session.id,
            &horsie_api::sessions::SendMessageRequest::new("again".into(), None, None, None),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let hit = kimi_seen.lock().unwrap()[before..].iter().any(|r| {
                r.0.starts_with("POST /v1/messages")
                    && r.3.contains("\"budget_tokens\"")
                    && r.3.contains("cache_control")
            });
            if hit {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("request with thinking and caching");

    // Settings persist across a restart; delete removes and unregisters.
    let stored = handle
        .state
        .store
        .get_server_setting("app_settings")
        .unwrap()
        .expect("settings row");
    assert!(stored.contains("\"custom_anthropic\""));
    client.delete_custom_provider(&glm.id).await.unwrap();
    assert!(!client.list_providers().await.unwrap().iter().any(|p| p.id == glm.id));
    assert!(client.list_providers().await.unwrap().iter().any(|p| p.id == kimi.id));
    // A deleted id is never handed out again.
    let next = client
        .create_custom_provider(None, Some(CustomProviderKind::Anthropic))
        .await
        .unwrap();
    assert_eq!(next.id, "anthropic-custom-5");

    // Moving a provider to another host drops its saved key, for every kind, so the key is
    // never sent to the new host by a turn, a test or a discovery.
    let url_only = |url: &str| {
        let mut req = UpdateProviderConfigRequest::new(
            None, None, None, None, None, None, None, None, None, None,
        );
        req.base_url = Some(url.to_string());
        req
    };
    let set_key = |url: &str, key: &str| {
        let mut req = url_only(url);
        req.api_key = Some(key.to_string());
        req
    };
    let openai = client
        .update_provider_config(&openai.id, &set_key("http://127.0.0.1:9/v1", "sk-openai-secret"))
        .await
        .unwrap();
    assert!(openai.api_key_set);
    for id in [kimi.id.as_str(), "anthropic", openai.id.as_str()] {
        let before = client.get_provider_config(id).await.unwrap();
        assert!(before.api_key_set, "{id} should start with a key");
        // Same host, other path: kept.
        let same = format!("{}/other", origin_of(&before.base_url));
        assert!(client.update_provider_config(id, &url_only(&same)).await.unwrap().api_key_set);
        // Another host: cleared.
        let moved = client
            .update_provider_config(id, &url_only("https://other-host.example/anthropic"))
            .await
            .unwrap();
        assert!(!moved.api_key_set, "{id} kept its key on a new host");
        // A key sent with the new URL is kept.
        let rekeyed = client
            .update_provider_config(id, &set_key("https://third.example", "sk-new"))
            .await
            .unwrap();
        assert!(rekeyed.api_key_set);
    }
    // The cleared kimi key no longer reaches anyone: discovery against the old mock sends none.
    let kimi_now = client
        .update_provider_config(&kimi.id, &url_only(&kimi_url))
        .await
        .unwrap();
    assert!(!kimi_now.api_key_set);
    let before = kimi_seen.lock().unwrap().len();
    client.discover_provider_models(&kimi.id, None, None).await.unwrap();
    let last = kimi_seen.lock().unwrap()[before..].last().cloned().unwrap();
    assert_eq!((last.1, last.2), (None, None));

    handle.shutdown().await.expect("shutdown");
}

fn origin_of(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap();
    format!("{scheme}://{}", rest.split('/').next().unwrap())
}

#[tokio::test]
async fn client_uploads_attachment() {
    let dir = TempDir::new("ti-client-upload-att");
    let token = "client-upload-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let client = TiClient::new(handle.base_url(), Some(token)).expect("build TiClient");
    let space = client
        .create_space(&CreateSpaceRequest::new("Upload Space".to_string(), None))
        .await
        .expect("create space");
    let session = client
        .create_session(&CreateSessionRequest::new(
            space.id,
            Some("Upload Session".to_string()),
            Some(horsie_api::common::AgentTarget::Native(
                horsie_api::common::NativeAgentTarget::new(
                    "demo".to_string(),
                    "demo-default".to_string(),
                ),
            )),
        ))
        .await
        .expect("create session");

    let payload = b"hello from TiClient".to_vec();
    let uploaded = client
        .upload_attachment(&session.id, "hello.txt", "text/plain", payload.clone())
        .await
        .expect("upload attachment");
    assert_eq!(uploaded.filename, "hello.txt");
    assert_eq!(uploaded.media_type, "text/plain");
    assert_eq!(uploaded.size_bytes, payload.len() as u64);
    assert!(!uploaded.is_image);
    let path = uploaded.source_path.expect("source_path present");
    assert_eq!(std::fs::read(&path).expect("read uploaded file"), payload);

    handle.shutdown().await.expect("shutdown");
}
