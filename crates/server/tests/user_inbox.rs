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

#[tokio::test]
async fn approvals_and_questions_from_all_sources_hydrate_notify_and_auto_dismiss() {
    use horsie_api::user_inbox::UserInboxKind as ApiKind;
    use horsie_core::{
        ApprovalDecision, ApprovalRequest, PolicyDecisionSource, QuestionOption, QuestionRequest,
        ROOT_SPACE_ID,
    };
    use horsie_extensions::BUILTIN_HORSIE_SESSION_ID;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    let dir = TempDir::new("horsie-user-inbox-inline-hydration");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");
    let base = handle.base_url();
    let http = Client::new();
    let auth = "Bearer test-token";

    let mut sse_rx = handle.state.event_tx.subscribe();

    // Register a local notification hook to verify notifications fire for all 3 session sources.
    let (notif_tx, mut notif_rx) = tokio::sync::mpsc::unbounded_channel();
    handle.state.notifications.set_local_hook(
        "test-local",
        Arc::new(|| true),
        Arc::new(move |payload, _sev| {
            let _ = notif_tx.send(payload);
            Ok(())
        }),
    );

    let space = handle.state.store.create_space("Core").unwrap();
    let maintainer = handle
        .state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .unwrap();
    let coding_sess = handle
        .state
        .store
        .create_session_in_space(&space.id, Some("Build API".into()), "demo", "demo-1")
        .unwrap();
    let _root = handle
        .state
        .store
        .ensure_space_bot(ROOT_SPACE_ID, ThinkingLevel::Off)
        .unwrap();

    // Spawn 3 live approval requests (root bot, space maintainer, coding session)
    // and 3 live question requests (root bot, space maintainer, coding session).
    let approval_broker = handle.state.agent.approval_broker.clone();
    let question_broker = handle.state.agent.question_broker.clone();
    let agent_events = handle.state.agent.event_sender();

    let spawn_approval = |id: &str, sid: &str, tool: &str| {
        let broker = approval_broker.clone();
        let events = agent_events.clone();
        let req = ApprovalRequest {
            id: id.to_string(),
            session_id: sid.to_string(),
            tool_call_id: format!("tc-{id}"),
            tool_name: tool.to_string(),
            arguments: json!({ "command": "echo ok" }),
            reason: format!("Confirm {tool}"),
            source: PolicyDecisionSource::Rule,
        };
        tokio::spawn(async move { broker.request(req, &events, CancellationToken::new()).await })
    };

    let spawn_question = |id: &str, sid: &str, prompt: &str| {
        let broker = question_broker.clone();
        let events = agent_events.clone();
        let req = QuestionRequest {
            id: id.to_string(),
            session_id: sid.to_string(),
            tool_call_id: format!("tc-{id}"),
            prompt: prompt.to_string(),
            options: vec![
                QuestionOption {
                    id: "opt-a".into(),
                    label: "Option A".into(),
                    description: Some("First choice".into()),
                },
                QuestionOption {
                    id: "opt-b".into(),
                    label: "Option B".into(),
                    description: None,
                },
            ],
            allow_multiple: false,
            allow_freeform: true,
        };
        tokio::spawn(async move { broker.ask(req, &events, CancellationToken::new()).await })
    };

    let appr_root_task = spawn_approval("appr-root", BUILTIN_HORSIE_SESSION_ID, "horsie_secrets");
    let appr_maint_task = spawn_approval("appr-maint", &maintainer.session_id, "horsie_plugins");
    let appr_coding_task = spawn_approval("appr-coding", &coding_sess.id, "bash");

    let q_root_task = spawn_question("q-root", BUILTIN_HORSIE_SESSION_ID, "Root question?");
    let q_maint_task = spawn_question("q-maint", &maintainer.session_id, "Maintainer question?");
    let q_coding_task = spawn_question("q-coding", &coding_sess.id, "Coding question?");

    // Wait until all 6 open items exist and SSE carries a hydrated item.
    let sixth_ev = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::UserInboxUpdated(e) if e.open_count == 6)
    })
    .await;
    if let ServerEvent::UserInboxUpdated(u) = sixth_ev {
        let hydrated = u
            .item
            .expect("UserInboxUpdated should include hydrated item");
        assert!(
            hydrated.pending_approval.is_some() || hydrated.pending_question.is_some(),
            "UserInboxUpdated item should be live-hydrated"
        );
    }

    // GET /api/v1/user-inbox?status=open returns all 6 items, Urgent approvals before High questions.
    let list: UserInboxListResponse = http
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
    assert_eq!(list.open_count, 6);
    assert_eq!(list.items.len(), 6);

    // First 3 must be Urgent Approvals, next 3 High Decisions.
    for item in &list.items[0..3] {
        assert_eq!(item.kind, ApiKind::Approval);
        assert_eq!(item.urgency, ApiUrgency::Urgent);
        let appr = item
            .pending_approval
            .as_ref()
            .expect("open approval item must hydrate pending_approval");
        assert!(item.pending_question.is_none());
        let expires_at = item
            .expires_at
            .as_ref()
            .expect("open approval item must include expires_at");
        let created = chrono::DateTime::parse_from_rfc3339(&item.created_at).unwrap();
        let expires = chrono::DateTime::parse_from_rfc3339(expires_at).unwrap();
        assert_eq!((expires - created).num_seconds(), 570);
        assert_eq!(
            item.link.as_deref(),
            Some(format!("horsie://session/{}", appr.session_id).as_str())
        );
    }
    for item in &list.items[3..6] {
        assert_eq!(item.kind, ApiKind::Decision);
        assert_eq!(item.urgency, ApiUrgency::High);
        let q = item
            .pending_question
            .as_ref()
            .expect("open question item must hydrate pending_question");
        assert!(item.pending_approval.is_none());
        assert!(item.expires_at.is_none());
        assert_eq!(q.options.len(), 2);
        assert_eq!(
            item.link.as_deref(),
            Some(format!("horsie://session/{}", q.session_id).as_str())
        );
    }

    // Verify notifications fired for all 6 (root bot, maintainer, and coding session).
    let mut notified_ids = std::collections::HashSet::new();
    let notif_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while notified_ids.len() < 6 {
        let payload = tokio::time::timeout_at(notif_deadline, notif_rx.recv())
            .await
            .expect("timed out waiting for notifications across all sources")
            .expect("notif channel open");
        assert_eq!(payload.event_type, "session_waiting_for_input");
        if let Some(req_id) = payload.request_id {
            notified_ids.insert(req_id);
        }
    }
    for expected in [
        "appr-root",
        "appr-maint",
        "appr-coding",
        "q-root",
        "q-maint",
        "q-coding",
    ] {
        assert!(
            notified_ids.contains(expected),
            "expected notification for {expected}, got {notified_ids:?}"
        );
    }

    // Baseline Comms approval items (must be 0) and maintainer user_inbox_resolved wake events.
    let comms_approvals_before = handle
        .state
        .store
        .list_comms_feed(None, None, 100)
        .unwrap()
        .into_iter()
        .filter(|i| i.source_kind == "approval")
        .count();
    assert_eq!(comms_approvals_before, 0);

    let bot_wakes_before = handle
        .state
        .store
        .list_bot_inbox_messages(&maintainer.id, false, 100)
        .unwrap()
        .into_iter()
        .filter(|m| m.event_type == "user_inbox_resolved")
        .count();

    // Answer all 3 approvals via HTTP endpoint.
    for id in ["appr-root", "appr-maint", "appr-coding"] {
        let resp = http
            .post(format!("{base}/api/v1/approvals/{id}/decision"))
            .header("Authorization", auth)
            .json(&json!({ "decision": { "type": "AllowOnce" } }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(resp["delivered"], true);
    }

    // Answer all 3 questions via HTTP endpoint.
    for id in ["q-root", "q-maint", "q-coding"] {
        let resp = http
            .post(format!("{base}/api/v1/questions/{id}/answer"))
            .header("Authorization", auth)
            .json(&json!({
                "selectedOptions": ["opt-a"],
                "freeformText": null,
                "declined": false
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(resp["delivered"], true);
    }

    assert!(matches!(
        appr_root_task.await.unwrap(),
        Ok(ApprovalDecision::AllowOnce)
    ));
    assert!(matches!(
        appr_maint_task.await.unwrap(),
        Ok(ApprovalDecision::AllowOnce)
    ));
    assert!(matches!(
        appr_coding_task.await.unwrap(),
        Ok(ApprovalDecision::AllowOnce)
    ));
    assert_eq!(q_root_task.await.unwrap().unwrap().selected_options, vec!["opt-a"]);
    assert_eq!(q_maint_task.await.unwrap().unwrap().selected_options, vec!["opt-a"]);
    assert_eq!(q_coding_task.await.unwrap().unwrap().selected_options, vec!["opt-a"]);

    // Wait for open_count == 0 via SSE.
    let _ = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::UserInboxUpdated(e) if e.open_count == 0)
    })
    .await;

    // All 6 items are now Dismissed with pending_approval/pending_question/expires_at cleared.
    let all_items: UserInboxListResponse = http
        .get(format!("{base}/api/v1/user-inbox?status=all"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all_items.open_count, 0);
    assert_eq!(all_items.items.len(), 6);
    for item in &all_items.items {
        assert_eq!(item.status, ApiStatus::Dismissed);
        assert!(item.pending_approval.is_none());
        assert!(item.pending_question.is_none());
        assert!(item.expires_at.is_none());
    }

    // Zero maintainer wake-ups and zero Comms approval spam.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let bot_wakes_after = handle
        .state
        .store
        .list_bot_inbox_messages(&maintainer.id, false, 100)
        .unwrap()
        .into_iter()
        .filter(|m| m.event_type == "user_inbox_resolved")
        .count();
    assert_eq!(bot_wakes_after, bot_wakes_before);

    let comms_approvals_after = handle
        .state
        .store
        .list_comms_feed(None, None, 100)
        .unwrap()
        .into_iter()
        .filter(|i| i.source_kind == "approval")
        .count();
    assert_eq!(comms_approvals_after, 0);

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn approval_timeout_records_timed_out_note_and_startup_cleans_up_approvals_and_questions() {
    use horsie_core::{ApprovalRequest, PolicyDecisionSource};
    use tokio_util::sync::CancellationToken;

    let dir = TempDir::new("horsie-user-inbox-timeout-startup");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    let mut sse_rx = handle.state.event_tx.subscribe();
    let space = handle.state.store.create_space("TimeoutSpace").unwrap();
    let sess = handle
        .state
        .store
        .create_session_in_space(&space.id, Some("Runner".into()), "demo", "demo-1")
        .unwrap();

    // 1. Trigger a real timeout via ApprovalBroker::request_with_timeout.
    let broker = handle.state.agent.approval_broker.clone();
    let events = handle.state.agent.event_sender();
    let req = ApprovalRequest {
        id: "appr-timeout-e2e".into(),
        session_id: sess.id.clone(),
        tool_call_id: "tc-timeout".into(),
        tool_name: "bash".into(),
        arguments: json!({ "command": "sleep 1" }),
        reason: "Needs approval".into(),
        source: PolicyDecisionSource::Rule,
    };
    let task = tokio::spawn(async move {
        broker
            .request_with_timeout(
                req,
                &events,
                CancellationToken::new(),
                Duration::from_millis(80),
            )
            .await
    });

    // Wait for item creation then auto-dismissal on timeout.
    let _created = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::UserInboxUpdated(e) if e.open_count == 1)
    })
    .await;
    let dismissed = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::UserInboxUpdated(e) if e.open_count == 0)
    })
    .await;
    assert!(task.await.unwrap().is_none());

    let ServerEvent::UserInboxUpdated(u) = dismissed else {
        unreachable!();
    };
    let item = u.item.expect("dismissed SSE event should carry item");
    assert_eq!(item.status, ApiStatus::Dismissed);
    assert_eq!(item.resolution_note.as_deref(), Some("Timed out"));
    assert!(item.pending_approval.is_none());
    assert!(item.expires_at.is_none());

    // 2. Seed stale open approval, question, and normal items, then restart server to verify startup cleanup.
    let stale_appr = handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space.id.clone(),
            bot_id: None,
            session_id: Some(sess.id.clone()),
            title: "Stale approval".into(),
            summary: "Should expire on restart".into(),
            kind: UserInboxKind::Approval,
            urgency: UserInboxUrgency::Urgent,
            link: Some(format!("horsie://session/{}", sess.id)),
            dedup_key: Some("approval:stale-1".into()),
        })
        .unwrap();
    let stale_q = handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space.id.clone(),
            bot_id: None,
            session_id: Some(sess.id.clone()),
            title: "Stale question".into(),
            summary: "Should expire on restart".into(),
            kind: UserInboxKind::Decision,
            urgency: UserInboxUrgency::High,
            link: Some(format!("horsie://session/{}", sess.id)),
            dedup_key: Some("question:stale-1".into()),
        })
        .unwrap();
    let normal = handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space.id.clone(),
            bot_id: None,
            session_id: None,
            title: "Normal inbox task".into(),
            summary: "Must survive restart".into(),
            kind: UserInboxKind::Action,
            urgency: UserInboxUrgency::Normal,
            link: None,
            dedup_key: Some("normal:1".into()),
        })
        .unwrap();

    handle.shutdown().await.unwrap();

    // Restart server on the same data directory.
    let handle2 = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("restart server");

    let appr_after = handle2
        .state
        .store
        .get_user_inbox_item(&stale_appr.id)
        .unwrap()
        .unwrap();
    assert_eq!(appr_after.status, UserInboxStatus::Dismissed);
    assert_eq!(
        appr_after.resolution_note.as_deref(),
        Some("Expired on server restart")
    );

    let q_after = handle2
        .state
        .store
        .get_user_inbox_item(&stale_q.id)
        .unwrap()
        .unwrap();
    assert_eq!(q_after.status, UserInboxStatus::Dismissed);
    assert_eq!(
        q_after.resolution_note.as_deref(),
        Some("Expired on server restart")
    );

    let normal_after = handle2
        .state
        .store
        .get_user_inbox_item(&normal.id)
        .unwrap()
        .unwrap();
    assert_eq!(normal_after.status, UserInboxStatus::Open);
    assert!(normal_after.resolved_at.is_none());

    handle2.shutdown().await.unwrap();
}

#[tokio::test]
async fn turn_end_and_interrupted_auto_dismiss_open_transient_items_only() {
    use horsie_core::AgentEvent;

    let dir = TempDir::new("horsie-user-inbox-turn-end");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    let mut sse_rx = handle.state.event_tx.subscribe();
    let space = handle.state.store.create_space("TurnCleanupSpace").unwrap();
    let maintainer = handle
        .state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .unwrap();
    let sess_turn_end = handle
        .state
        .store
        .create_session_in_space(&space.id, Some("Turn End".into()), "demo", "demo-1")
        .unwrap();
    let sess_interrupt = handle
        .state
        .store
        .create_session_in_space(&space.id, Some("Interrupt".into()), "demo", "demo-1")
        .unwrap();

    let appr_end = handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space.id.clone(),
            bot_id: Some(maintainer.id.clone()),
            session_id: Some(sess_turn_end.id.clone()),
            title: "Stale approval on turn end".into(),
            summary: "Should be dismissed".into(),
            kind: UserInboxKind::Approval,
            urgency: UserInboxUrgency::Urgent,
            link: Some(format!("horsie://session/{}", sess_turn_end.id)),
            dedup_key: Some("approval:turn-end-1".into()),
        })
        .unwrap();
    let q_end = handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space.id.clone(),
            bot_id: Some(maintainer.id.clone()),
            session_id: Some(sess_turn_end.id.clone()),
            title: "Stale question on turn end".into(),
            summary: "Should be dismissed".into(),
            kind: UserInboxKind::Decision,
            urgency: UserInboxUrgency::High,
            link: Some(format!("horsie://session/{}", sess_turn_end.id)),
            dedup_key: Some("question:turn-end-1".into()),
        })
        .unwrap();
    let normal_end = handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space.id.clone(),
            bot_id: Some(maintainer.id.clone()),
            session_id: Some(sess_turn_end.id.clone()),
            title: "Normal task on turn end".into(),
            summary: "Must remain open".into(),
            kind: UserInboxKind::Action,
            urgency: UserInboxUrgency::Normal,
            link: None,
            dedup_key: Some("task:keep-1".into()),
        })
        .unwrap();
    let q_interrupt = handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space.id.clone(),
            bot_id: Some(maintainer.id.clone()),
            session_id: Some(sess_interrupt.id.clone()),
            title: "Stale question on interrupt".into(),
            summary: "Should be dismissed".into(),
            kind: UserInboxKind::Decision,
            urgency: UserInboxUrgency::High,
            link: Some(format!("horsie://session/{}", sess_interrupt.id)),
            dedup_key: Some("question:interrupt-1".into()),
        })
        .unwrap();

    let bot_wakes_before = handle
        .state
        .store
        .list_bot_inbox_messages(&maintainer.id, false, 100)
        .unwrap()
        .into_iter()
        .filter(|m| m.event_type == "user_inbox_resolved")
        .count();
    let comms_before = handle
        .state
        .store
        .list_comms_feed(None, None, 100)
        .unwrap()
        .len();

    let agent_events = handle.state.agent.event_sender();
    let _ = agent_events.send(AgentEvent::TurnEnd {
        session_id: sess_turn_end.id.clone(),
        stop_reason: horsie_core::StopReason::EndTurn,
    });

    // Wait for both turn-end items to be dismissed while normal_end and q_interrupt stay open (open_count == 2).
    let _ = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::UserInboxUpdated(e) if e.open_count == 2)
    })
    .await;

    assert_eq!(
        handle
            .state
            .store
            .get_user_inbox_item(&appr_end.id)
            .unwrap()
            .unwrap()
            .status,
        UserInboxStatus::Dismissed
    );
    let q_end_after = handle
        .state
        .store
        .get_user_inbox_item(&q_end.id)
        .unwrap()
        .unwrap();
    assert_eq!(q_end_after.status, UserInboxStatus::Dismissed);
    assert_eq!(
        q_end_after.resolution_note.as_deref(),
        Some("Session turn ended")
    );
    assert_eq!(
        handle
            .state
            .store
            .get_user_inbox_item(&normal_end.id)
            .unwrap()
            .unwrap()
            .status,
        UserInboxStatus::Open
    );
    assert_eq!(
        handle
            .state
            .store
            .get_user_inbox_item(&q_interrupt.id)
            .unwrap()
            .unwrap()
            .status,
        UserInboxStatus::Open
    );

    let _ = agent_events.send(AgentEvent::Interrupted {
        session_id: sess_interrupt.id.clone(),
    });
    let _ = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::UserInboxUpdated(e) if e.open_count == 1)
    })
    .await;

    let q_interrupt_after = handle
        .state
        .store
        .get_user_inbox_item(&q_interrupt.id)
        .unwrap()
        .unwrap();
    assert_eq!(q_interrupt_after.status, UserInboxStatus::Dismissed);
    assert_eq!(
        q_interrupt_after.resolution_note.as_deref(),
        Some("Session turn ended")
    );

    // Zero maintainer wake-ups and zero Comms noise.
    tokio::time::sleep(Duration::from_millis(80)).await;
    let bot_wakes_after = handle
        .state
        .store
        .list_bot_inbox_messages(&maintainer.id, false, 100)
        .unwrap()
        .into_iter()
        .filter(|m| m.event_type == "user_inbox_resolved")
        .count();
    assert_eq!(bot_wakes_after, bot_wakes_before);
    let comms_after = handle
        .state
        .store
        .list_comms_feed(None, None, 100)
        .unwrap()
        .len();
    assert_eq!(comms_after, comms_before);

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn get_user_inbox_self_heals_orphaned_transient_items() {
    use horsie_core::{QuestionOption, QuestionRequest};
    use tokio_util::sync::CancellationToken;

    let dir = TempDir::new("horsie-user-inbox-self-heal");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");
    let base = handle.base_url();
    let http = Client::new();
    let auth = "Bearer test-token";

    let mut sse_rx = handle.state.event_tx.subscribe();
    let space = handle.state.store.create_space("SelfHealSpace").unwrap();
    let sess = handle
        .state
        .store
        .create_session_in_space(&space.id, Some("Heal".into()), "demo", "demo-1")
        .unwrap();

    // Live pending question in QuestionBroker (should remain open & hydrated).
    let question_broker = handle.state.agent.question_broker.clone();
    let agent_events = handle.state.agent.event_sender();
    let cancel = CancellationToken::new();
    let live_cancel = cancel.clone();
    let live_req = QuestionRequest {
        id: "q-live".into(),
        session_id: sess.id.clone(),
        tool_call_id: "tc-live".into(),
        prompt: "Still waiting?".into(),
        options: vec![QuestionOption {
            id: "yes".into(),
            label: "Yes".into(),
            description: None,
        }],
        allow_multiple: false,
        allow_freeform: true,
    };
    let live_task =
        tokio::spawn(async move { question_broker.ask(live_req, &agent_events, live_cancel).await });
    let _ = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::UserInboxUpdated(e) if e.open_count == 1)
    })
    .await;

    // Seed orphaned approval:* and question:* items with no broker entries, plus a normal item.
    let orphan_appr = handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space.id.clone(),
            bot_id: None,
            session_id: Some(sess.id.clone()),
            title: "Ghost approval".into(),
            summary: "Broker entry is gone".into(),
            kind: UserInboxKind::Approval,
            urgency: UserInboxUrgency::Urgent,
            link: Some(format!("horsie://session/{}", sess.id)),
            dedup_key: Some("approval:ghost-1".into()),
        })
        .unwrap();
    let orphan_q = handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space.id.clone(),
            bot_id: None,
            session_id: Some(sess.id.clone()),
            title: "Ghost question".into(),
            summary: "Broker entry is gone".into(),
            kind: UserInboxKind::Decision,
            urgency: UserInboxUrgency::High,
            link: Some(format!("horsie://session/{}", sess.id)),
            dedup_key: Some("question:ghost-1".into()),
        })
        .unwrap();
    let normal = handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space.id.clone(),
            bot_id: None,
            session_id: Some(sess.id.clone()),
            title: "Normal action".into(),
            summary: "Must remain open".into(),
            kind: UserInboxKind::Action,
            urgency: UserInboxUrgency::Normal,
            link: None,
            dedup_key: Some("normal:keep-2".into()),
        })
        .unwrap();

    // GET /api/v1/user-inbox?status=open must self-heal the two ghosts and return only live + normal.
    let resp: UserInboxListResponse = http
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
    assert_eq!(resp.open_count, 2);
    assert_eq!(resp.items.len(), 2);
    assert!(resp.items.iter().any(|i| i.id == normal.id));
    let live_item = resp
        .items
        .iter()
        .find(|i| i.dedup_key.as_deref() == Some("question:q-live"))
        .expect("live question must remain open");
    assert!(live_item.pending_question.is_some());

    // Orphans are persisted as Dismissed with note "No longer pending".
    let orphan_appr_after = handle
        .state
        .store
        .get_user_inbox_item(&orphan_appr.id)
        .unwrap()
        .unwrap();
    assert_eq!(orphan_appr_after.status, UserInboxStatus::Dismissed);
    assert_eq!(
        orphan_appr_after.resolution_note.as_deref(),
        Some("No longer pending")
    );
    let orphan_q_after = handle
        .state
        .store
        .get_user_inbox_item(&orphan_q.id)
        .unwrap()
        .unwrap();
    assert_eq!(orphan_q_after.status, UserInboxStatus::Dismissed);
    assert_eq!(
        orphan_q_after.resolution_note.as_deref(),
        Some("No longer pending")
    );

    // Clean up live question task.
    cancel.cancel();
    let _ = live_task.await;
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn turn_end_and_stop_session_cancel_stale_brokers_and_release_session_gates() {
    use horsie_core::{
        AgentError, AgentEvent, ApprovalRequest, PolicyDecisionSource, QuestionOption,
        QuestionRequest,
    };
    use tokio_util::sync::CancellationToken;

    let dir = TempDir::new("horsie-user-inbox-broker-cancel");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    let mut sse_rx = handle.state.event_tx.subscribe();
    let space = handle.state.store.create_space("BrokerCancelSpace").unwrap();
    let sess = handle
        .state
        .store
        .create_session_in_space(&space.id, Some("KeptAlive".into()), "demo", "demo-1")
        .unwrap();

    let question_broker = handle.state.agent.question_broker.clone();
    let approval_broker = handle.state.agent.approval_broker.clone();
    let agent_events = handle.state.agent.event_sender();

    // Spawn lingering question + approval whose own cancel tokens are NEVER cancelled
    // (simulating a kept-alive runtime where TurnEnd fires while an in-flight broker call lingers).
    let q_req = QuestionRequest {
        id: "q-linger-1".into(),
        session_id: sess.id.clone(),
        tool_call_id: "tc-q1".into(),
        prompt: "Lingering question?".into(),
        options: vec![QuestionOption {
            id: "a".into(),
            label: "A".into(),
            description: None,
        }],
        allow_multiple: false,
        allow_freeform: true,
    };
    let a_req = ApprovalRequest {
        id: "appr-linger-1".into(),
        session_id: sess.id.clone(),
        tool_call_id: "tc-a1".into(),
        tool_name: "bash".into(),
        arguments: json!({ "command": "echo linger" }),
        reason: "Lingering approval".into(),
        source: PolicyDecisionSource::Rule,
    };

    let qb1 = question_broker.clone();
    let ev1 = agent_events.clone();
    let q_task_1 =
        tokio::spawn(async move { qb1.ask(q_req, &ev1, CancellationToken::new()).await });

    let ab1 = approval_broker.clone();
    let ev2 = agent_events.clone();
    let a_task_1 =
        tokio::spawn(async move { ab1.request(a_req, &ev2, CancellationToken::new()).await });

    // Wait until both inbox items exist and both brokers hold pending entries.
    let _ = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::UserInboxUpdated(e) if e.open_count == 2)
    })
    .await;
    assert!(question_broker.pending_for_session(&sess.id).is_some());
    assert!(approval_broker.pending_for_session(&sess.id).is_some());

    // Emit TurnEnd: must cancel BOTH brokers, release session_gates, and dismiss DB rows.
    let _ = agent_events.send(AgentEvent::TurnEnd {
        session_id: sess.id.clone(),
        stop_reason: horsie_core::StopReason::EndTurn,
    });

    let q_res = tokio::time::timeout(Duration::from_secs(3), q_task_1)
        .await
        .expect("TurnEnd must wake lingering QuestionBroker::ask")
        .unwrap();
    assert!(matches!(q_res, Err(AgentError::Interrupted)));

    let a_res = tokio::time::timeout(Duration::from_secs(3), a_task_1)
        .await
        .expect("TurnEnd must wake lingering ApprovalBroker::request")
        .unwrap();
    assert!(matches!(a_res, Err(AgentError::Interrupted)));

    let _ = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::UserInboxUpdated(e) if e.open_count == 0)
    })
    .await;
    assert!(question_broker.pending_for_session(&sess.id).is_none());
    assert!(approval_broker.pending_for_session(&sess.id).is_none());

    // Subsequent question + approval on the SAME session must NOT deadlock on session_gates.
    let q_req_2 = QuestionRequest {
        id: "q-next-2".into(),
        session_id: sess.id.clone(),
        tool_call_id: "tc-q2".into(),
        prompt: "Next turn question?".into(),
        options: vec![QuestionOption {
            id: "b".into(),
            label: "B".into(),
            description: None,
        }],
        allow_multiple: false,
        allow_freeform: true,
    };
    let a_req_2 = ApprovalRequest {
        id: "appr-next-2".into(),
        session_id: sess.id.clone(),
        tool_call_id: "tc-a2".into(),
        tool_name: "bash".into(),
        arguments: json!({ "command": "echo next" }),
        reason: "Next turn approval".into(),
        source: PolicyDecisionSource::Rule,
    };

    let qb2 = question_broker.clone();
    let ev3 = agent_events.clone();
    let q_task_2 =
        tokio::spawn(async move { qb2.ask(q_req_2, &ev3, CancellationToken::new()).await });

    let ab2 = approval_broker.clone();
    let ev4 = agent_events.clone();
    let a_task_2 =
        tokio::spawn(async move { ab2.request(a_req_2, &ev4, CancellationToken::new()).await });

    let _ = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::UserInboxUpdated(e) if e.open_count == 2)
    })
    .await;
    assert_eq!(
        question_broker.pending_for_session(&sess.id).map(|r| r.id),
        Some("q-next-2".to_string())
    );
    assert_eq!(
        approval_broker.pending_for_session(&sess.id).map(|r| r.id),
        Some("appr-next-2".to_string())
    );

    // stop_session must also cancel both brokers and dismiss DB rows even without TurnEnd.
    let _ = handle.state.stop_session(&sess.id).await;
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), q_task_2)
            .await
            .expect("stop_session must wake QuestionBroker::ask")
            .unwrap(),
        Err(AgentError::Interrupted)
    ));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), a_task_2)
            .await
            .expect("stop_session must wake ApprovalBroker::request")
            .unwrap(),
        Err(AgentError::Interrupted)
    ));
    assert_eq!(
        handle
            .state
            .store
            .count_open_user_inbox_items(Some(&space.id))
            .unwrap(),
        0
    );

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_get_user_inbox_all_never_returns_stale_open_orphan() {
    let dir = TempDir::new("horsie-user-inbox-concurrent-all");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");
    let base = handle.base_url();
    let http = Client::new();
    let auth = "Bearer test-token";

    let space = handle.state.store.create_space("ConcurrentSpace").unwrap();
    let sess = handle
        .state
        .store
        .create_session_in_space(&space.id, Some("Race".into()), "demo", "demo-1")
        .unwrap();

    // Seed orphaned approval & question rows with no broker entries.
    for i in 0..4 {
        handle
            .state
            .store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some(sess.id.clone()),
                title: format!("Ghost approval {i}"),
                summary: "Orphaned".into(),
                kind: UserInboxKind::Approval,
                urgency: UserInboxUrgency::Urgent,
                link: Some(format!("horsie://session/{}", sess.id)),
                dedup_key: Some(format!("approval:race-{i}")),
            })
            .unwrap();
        handle
            .state
            .store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some(sess.id.clone()),
                title: format!("Ghost question {i}"),
                summary: "Orphaned".into(),
                kind: UserInboxKind::Decision,
                urgency: UserInboxUrgency::High,
                link: Some(format!("horsie://session/{}", sess.id)),
                dedup_key: Some(format!("question:race-{i}")),
            })
            .unwrap();
    }

    // Fire 12 concurrent GET requests (mix of omitted status and status=all).
    let mut tasks = Vec::new();
    for idx in 0..12 {
        let client = http.clone();
        let url = if idx % 2 == 0 {
            format!("{base}/api/v1/user-inbox")
        } else {
            format!("{base}/api/v1/user-inbox?status=all")
        };
        tasks.push(tokio::spawn(async move {
            client
                .get(url)
                .header("Authorization", auth)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<UserInboxListResponse>()
                .await
                .unwrap()
        }));
    }

    for task in tasks {
        let resp = task.await.unwrap();
        assert_eq!(resp.open_count, 0, "open_count must be 0 after self-heal");
        assert_eq!(resp.items.len(), 8);
        for item in &resp.items {
            assert_eq!(
                item.status, ApiStatus::Dismissed,
                "concurrent GET must never return stale open orphan {}",
                item.id
            );
            assert_eq!(item.resolution_note.as_deref(), Some("No longer pending"));
        }
    }

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn get_user_inbox_open_with_limit_heals_orphans_before_limit() {
    let dir = TempDir::new("horsie-user-inbox-limit-heal");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");
    let base = handle.base_url();
    let http = Client::new();
    let auth = "Bearer test-token";

    let space = handle.state.store.create_space("LimitHealSpace").unwrap();
    let sess = handle
        .state
        .store
        .create_session_in_space(&space.id, Some("Limit".into()), "demo", "demo-1")
        .unwrap();

    // Seed 5 Urgent/High orphans that sort ahead of normal items.
    let mut orphan_ids = Vec::new();
    for i in 0..3 {
        let item = handle
            .state
            .store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some(sess.id.clone()),
                title: format!("Orphan approval {i}"),
                summary: "Dead".into(),
                kind: UserInboxKind::Approval,
                urgency: UserInboxUrgency::Urgent,
                link: Some(format!("horsie://session/{}", sess.id)),
                dedup_key: Some(format!("approval:limit-orphan-{i}")),
            })
            .unwrap();
        orphan_ids.push(item.id);
    }
    for i in 0..2 {
        let item = handle
            .state
            .store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some(sess.id.clone()),
                title: format!("Orphan question {i}"),
                summary: "Dead".into(),
                kind: UserInboxKind::Decision,
                urgency: UserInboxUrgency::High,
                link: Some(format!("horsie://session/{}", sess.id)),
                dedup_key: Some(format!("question:limit-orphan-{i}")),
            })
            .unwrap();
        orphan_ids.push(item.id);
    }

    // Seed 3 live normal items.
    let mut normal_ids = Vec::new();
    for i in 0..3 {
        let item = handle
            .state
            .store
            .upsert_user_inbox_item(UpsertUserInboxItem {
                space_id: space.id.clone(),
                bot_id: None,
                session_id: Some(sess.id.clone()),
                title: format!("Live task {i}"),
                summary: "Still open".into(),
                kind: UserInboxKind::Action,
                urgency: UserInboxUrgency::Normal,
                link: None,
                dedup_key: Some(format!("task:live-{i}")),
            })
            .unwrap();
        normal_ids.push(item.id);
    }

    // GET with status=open&limit=2 must heal all 5 orphans first and return 2 live items (not []).
    let resp: UserInboxListResponse = http
        .get(format!("{base}/api/v1/user-inbox?status=open&limit=2"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resp.open_count, 3);
    assert_eq!(resp.items.len(), 2);
    for item in &resp.items {
        assert_eq!(item.status, ApiStatus::Open);
        assert!(
            normal_ids.contains(&item.id),
            "expected live normal item, got {}",
            item.id
        );
    }

    for oid in orphan_ids {
        let rec = handle
            .state
            .store
            .get_user_inbox_item(&oid)
            .unwrap()
            .unwrap();
        assert_eq!(rec.status, UserInboxStatus::Dismissed);
        assert_eq!(rec.resolution_note.as_deref(), Some("No longer pending"));
    }

    handle.shutdown().await.unwrap();
}
