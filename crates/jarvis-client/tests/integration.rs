use jarvis_api::bots::{
    AckInboxRequest, CreateBotRequest, CreateScheduleRequest, InboxSeverity,
    UpdateBotInboxSettingsRequest, UpdateBotRequest,
};
use jarvis_api::events::{
    ApprovalDecision, ServerEvent, SubmitApprovalDecisionRequest, SubmitQuestionAnswerRequest,
};
use jarvis_api::issues::{
    CreateIssueCommentRequest, CreateIssueRequest, IssueStatus, MoveIssueRequest,
    ReorderIssueRequest, UpdateIssueRequest,
};
use jarvis_api::sessions::{CreateSessionRequest, UpdateSessionRequest};
use jarvis_api::settings::UpdateSettingsRequest;
use jarvis_api::spaces::{
    CreateProjectRequest, CreateSpaceRequest, UpdateSpacePermissionsRequest, UpdateSpaceRequest,
};
use jarvis_client::{ConnectionState, JarvisClient, StreamItem};
use jarvis_core::{
    ApprovalDecision as CoreApprovalDecision, ApprovalRequest, PolicyDecisionSource,
    QuestionOption, QuestionRequest,
};
use jarvis_server::{ServerConfig, start_server};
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
    let dir = TempDir::new("jarvis-client-crud");
    let token = "client-test-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    // Unauthorized client gets 401
    let bad_client = JarvisClient::new(handle.base_url(), Some("wrong".into())).unwrap();
    let err = bad_client.health().await.unwrap_err();
    assert!(err.is_unauthorized());

    // Valid client
    let client = JarvisClient::new(handle.base_url(), Some(token)).unwrap();
    let health = client.health().await.expect("health");
    assert_eq!(health.status, "ok");
    assert!(health.capabilities.sse);

    // Spaces & Projects
    let space = client
        .create_space(&CreateSpaceRequest::new("Client Space".into()))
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
            ),
        )
        .await
        .expect("update space");
    assert_eq!(renamed.name, "Renamed Space");

    let perms = client
        .update_space_permissions(
            &space.id,
            &UpdateSpacePermissionsRequest::new(Some(true), Some(vec!["Finder".into()])),
        )
        .await
        .expect("update permissions");
    assert!(perms.computer_control_enabled);
    assert_eq!(perms.computer_control_allowed_apps, vec!["Finder"]);

    let fetched_perms = client
        .get_space_permissions(&space.id)
        .await
        .expect("get permissions");
    assert_eq!(fetched_perms, perms);

    let project = client
        .create_project(&CreateProjectRequest::new(
            Some("Demo Repo".into()),
            dir.path().to_string_lossy().into_owned(),
        ))
        .await
        .expect("create project");
    assert!(client
        .list_projects()
        .await
        .unwrap()
        .iter()
        .any(|p| p.id == project.id));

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
            Some(space.id.clone()),
            Some(project.id.clone()),
            Some("Client Session".into()),
            None,
            None,
            None,
            Some(dir.path().to_string_lossy().into_owned()),
        ))
        .await
        .expect("create session");
    assert_eq!(sess.title, "Client Session");

    let sess_updated = client
        .update_session(
            &sess.id,
            &UpdateSessionRequest::new(Some("Updated Title".into()), None, None, None, None, None),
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
            ),
        )
        .await
        .expect("create issue 1");
    let issue2 = client
        .create_space_issue(
            &space.id,
            &CreateIssueRequest::new("Second issue".into(), None, Some(IssueStatus::Todo), None),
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
            &UpdateIssueRequest::new(Some("First issue edited".into()), None, None, None),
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
            Some("# Ops".into()),
            None,
            None,
            None,
            None,
            None,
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
            Some(space.id.clone()),
            Some(14),
            Some(8),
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

    // Cleanup CRUD
    client.archive_session(&sess.id).await.expect("archive session");
    client.delete_session(&sess.id).await.expect("delete session");
    client.delete_issue(&issue1.id).await.expect("delete issue 1");
    // Deleting a space's manager bot directly is rejected by store policy; deleting the space cleans it up.
    assert!(client.delete_bot(&bot.id).await.is_err());
    client.delete_project(&project.id).await.expect("delete project");
    client.delete_space(&space.id).await.expect("delete space");

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn client_interactive_brokers_question_and_approval_roundtrip() {
    let dir = TempDir::new("jarvis-client-brokers");
    let token = "broker-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let client = JarvisClient::new(handle.base_url(), Some(token)).unwrap();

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
    let dir = TempDir::new("jarvis-client-sse-reconnect");
    let token = "sse-token".to_string();
    let handle1 = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server 1");
    let addr = handle1.local_addr;

    let client = JarvisClient::new(handle1.base_url(), Some(token.clone())).unwrap();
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
        .create_space(&CreateSpaceRequest::new("SSE Space".into()))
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
        .create_space(&CreateSpaceRequest::new("After Reconnect".into()))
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
