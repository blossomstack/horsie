//! User Inbox v2 (#HorsieDev/236): `fyi` / `question` items, the answer + acknowledge
//! endpoints, legacy back-compat, approvals / `ask_user` through the question shape, and the
//! structured `user_inbox_resolved` bot event.

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;
use horsie_api::events::ServerEvent;
use horsie_api::user_inbox::{
    UserInboxItem, UserInboxItemType as ApiType, UserInboxListResponse, UserInboxStatus as ApiStatus,
};
use horsie_core::{InboxMessage, InboxSeverity, ThinkingLevel};
use horsie_extensions::{
    UpsertUserInboxItem, UserInboxContent, UserInboxItemType, UserInboxKind, UserInboxOption,
    UserInboxQuestion, UserInboxStatus, UserInboxUrgency,
};
use horsie_server::{ServerConfig, ServerHandle, start_server};
use tokio::sync::broadcast;

const AUTH: &str = "Bearer test-token";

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

async fn start(prefix: &str) -> (TempDir, ServerHandle) {
    let dir = TempDir::new(prefix);
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");
    (dir, handle)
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

async fn post(base: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let res = Client::new()
        .post(format!("{base}/api/v1{path}"))
        .header("Authorization", AUTH)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = res.status();
    let body = res.json::<Value>().await.unwrap_or(Value::Null);
    (status, body)
}

async fn list(base: &str, status: &str) -> UserInboxListResponse {
    Client::new()
        .get(format!("{base}/api/v1/user-inbox?status={status}"))
        .header("Authorization", AUTH)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

fn input(space_id: &str, bot_id: &str, title: &str, urgency: UserInboxUrgency) -> UpsertUserInboxItem {
    UpsertUserInboxItem {
        space_id: space_id.to_string(),
        bot_id: Some(bot_id.to_string()),
        session_id: None,
        title: title.to_string(),
        summary: String::new(),
        kind: UserInboxKind::Decision,
        urgency,
        link: Some("horsie://issue/Dev/1".to_string()),
        dedup_key: None,
    }
}

fn question(id: &str, options: &[(&str, &str)], multi: bool, allow_other: bool) -> UserInboxQuestion {
    UserInboxQuestion {
        id: id.to_string(),
        prompt: format!("{id}?"),
        options: options
            .iter()
            .map(|(i, l)| UserInboxOption {
                id: i.to_string(),
                label: l.to_string(),
                description: None,
            })
            .collect(),
        multi,
        allow_other,
        default: Vec::new(),
    }
}

fn resolved_events(handle: &ServerHandle, bot_id: &str) -> Vec<InboxMessage> {
    handle
        .state
        .store
        .list_bot_inbox_messages(bot_id, true, 50)
        .unwrap()
        .into_iter()
        .filter(|m| m.event_type == "user_inbox_resolved")
        .collect()
}

#[tokio::test]
async fn question_items_answer_partially_then_resolve_and_deliver_structured_answers() {
    let (_dir, handle) = start("horsie-inbox-v2-question").await;
    let base = handle.base_url();
    let space = handle.state.store.create_space("Matrical").unwrap();
    let bot = handle
        .state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .unwrap();

    let item = handle
        .state
        .store
        .upsert_user_inbox_item_with_content(
            input(&space.id, &bot.id, "Matrical: 2 decisions", UserInboxUrgency::Low),
            Some(UserInboxContent {
                item_type: UserInboxItemType::Question,
                questions: vec![
                    question("db", &[("pg", "Postgres"), ("sqlite", "SQLite")], false, false),
                    question("targets", &[("mac", "macOS"), ("win", "Windows"), ("linux", "Linux")], true, true),
                ],
                system: false,
            }),
        )
        .unwrap();

    // The list carries the structure.
    let open = list(&base, "open").await;
    let listed = open.items.iter().find(|i| i.id == item.id).unwrap();
    assert_eq!(listed.item_type, Some(ApiType::Question));
    assert_eq!(listed.questions.as_ref().unwrap().len(), 2);
    assert_eq!(listed.questions.as_ref().unwrap()[1].multi, true);
    assert_eq!(listed.answers.as_ref().unwrap().len(), 0);
    assert_eq!(listed.legacy, None);

    // Validation errors are 400s and save nothing.
    for bad in [
        json!({ "answers": [] }),
        json!({ "answers": [{ "questionId": "db", "optionIds": ["pg", "sqlite"] }] }),
        json!({ "answers": [{ "questionId": "db", "optionIds": [], "otherText": "MySQL" }] }),
        json!({ "answers": [{ "questionId": "nope", "optionIds": ["pg"] }] }),
        json!({ "answers": [{ "questionId": "db", "optionIds": ["mysql"] }] }),
    ] {
        let (status, body) = post(&base, &format!("/user-inbox/{}/answer", item.id), bad.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} → {body}");
    }

    // Partial answer: saved, still open, no bot event.
    let (status, body) = post(
        &base,
        &format!("/user-inbox/{}/answer", item.id),
        json!({ "answers": [{ "questionId": "db", "optionIds": ["pg"] }] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let partial: UserInboxItem = serde_json::from_value(body).unwrap();
    assert_eq!(partial.status, ApiStatus::Open);
    assert_eq!(partial.answers.as_ref().unwrap()[0].option_labels, vec!["Postgres"]);
    assert!(resolved_events(&handle, &bot.id).is_empty());

    // Final answer (multi + other) with a note resolves and delivers the structured event.
    let (status, body) = post(
        &base,
        &format!("/user-inbox/{}/answer", item.id),
        json!({
            "answers": [{ "questionId": "targets", "optionIds": ["mac", "linux"], "otherText": "FreeBSD later" }],
            "note": "ship it"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let done: UserInboxItem = serde_json::from_value(body).unwrap();
    assert_eq!(done.status, ApiStatus::Done);
    assert_eq!(done.resolution_note.as_deref(), Some("ship it"));
    assert_eq!(done.answers.as_ref().unwrap().len(), 2);

    let events = resolved_events(&handle, &bot.id);
    assert_eq!(events.len(), 1);
    let ev = &events[0];
    // Low urgency, no note would be Info; user answers make it Urgent so the bot acts.
    assert_eq!(ev.severity, InboxSeverity::Urgent);
    let meta: Value = serde_json::from_str(&ev.metadata_json).unwrap();
    assert_eq!(meta["event"], "user_inbox_resolved");
    assert_eq!(meta["type"], "question");
    assert_eq!(meta["action"], "answered");
    assert_eq!(meta["status"], "done");
    assert_eq!(meta["complete"], true);
    assert_eq!(meta["acknowledged"], false);
    assert_eq!(meta["legacy"], false);
    assert_eq!(meta["note"], "ship it");
    assert_eq!(
        meta["answers"],
        json!([
            { "question_id": "db", "prompt": "db?", "option_ids": ["pg"], "option_labels": ["Postgres"], "other_text": null },
            { "question_id": "targets", "prompt": "targets?", "option_ids": ["mac", "linux"], "option_labels": ["macOS", "Linux"], "other_text": "FreeBSD later" },
        ])
    );
    assert!(ev.body.contains("- db?: Postgres"), "{}", ev.body);
    assert!(ev.body.contains("- targets?: macOS, Linux — Other: FreeBSD later"), "{}", ev.body);

    // Answering a resolved item is rejected; old `resolve` still works on v2 items.
    let (status, _) = post(
        &base,
        &format!("/user-inbox/{}/answer", item.id),
        json!({ "answers": [{ "questionId": "db", "optionIds": ["sqlite"] }] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn fyi_items_acknowledge_with_low_priority_event_and_reject_answers() {
    let (_dir, handle) = start("horsie-inbox-v2-fyi").await;
    let base = handle.base_url();
    let space = handle.state.store.create_space("Dev").unwrap();
    let bot = handle
        .state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .unwrap();
    let fyi_content = || {
        Some(UserInboxContent {
            item_type: UserInboxItemType::Fyi,
            questions: Vec::new(),
            system: false,
        })
    };
    let fyi = handle
        .state
        .store
        .upsert_user_inbox_item_with_content(
            input(&space.id, &bot.id, "Deployed v1.2", UserInboxUrgency::Normal),
            fyi_content(),
        )
        .unwrap();
    let noted = handle
        .state
        .store
        .upsert_user_inbox_item_with_content(
            input(&space.id, &bot.id, "Nightly failed, retried", UserInboxUrgency::Normal),
            fyi_content(),
        )
        .unwrap();

    let (status, _) = post(
        &base,
        &format!("/user-inbox/{}/answer", fyi.id),
        json!({ "answers": [{ "questionId": "x", "optionIds": ["y"] }] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Acknowledge with no body at all.
    let res = Client::new()
        .post(format!("{base}/api/v1/user-inbox/{}/acknowledge", fyi.id))
        .header("Authorization", AUTH)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let acked: UserInboxItem = res.json().await.unwrap();
    assert_eq!(acked.status, ApiStatus::Done);
    assert_eq!(acked.item_type, Some(ApiType::Fyi));
    assert_eq!(acked.questions.as_deref(), Some(&[][..]));

    // Idempotent: a second acknowledge returns the item and sends nothing new.
    let (status, _) = post(&base, &format!("/user-inbox/{}/acknowledge", fyi.id), json!({})).await;
    assert_eq!(status, StatusCode::OK);

    // With a note.
    let (status, body) = post(
        &base,
        &format!("/user-inbox/{}/acknowledge", noted.id),
        json!({ "note": "watch the next run" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let events = resolved_events(&handle, &bot.id);
    assert_eq!(events.len(), 2, "one event per acknowledged item");
    let plain = events
        .iter()
        .find(|m| m.metadata_json.contains(&fyi.id))
        .unwrap();
    assert_eq!(plain.severity, InboxSeverity::Low);
    let meta: Value = serde_json::from_str(&plain.metadata_json).unwrap();
    assert_eq!(meta["type"], "fyi");
    assert_eq!(meta["action"], "acknowledged");
    assert_eq!(meta["acknowledged"], true);
    assert_eq!(meta["answers"], json!([]));
    let with_note = events
        .iter()
        .find(|m| m.metadata_json.contains(&noted.id))
        .unwrap();
    assert_eq!(with_note.severity, InboxSeverity::Urgent);
    assert!(with_note.body.contains("watch the next run"));

    // Acknowledge is only for fyi.
    let q = handle
        .state
        .store
        .upsert_user_inbox_item(input(&space.id, &bot.id, "Legacy", UserInboxUrgency::Normal))
        .unwrap();
    let (status, _) = post(&base, &format!("/user-inbox/{}/acknowledge", q.id), json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_items_map_to_done_not_now_and_old_resolve_still_works() {
    let (_dir, handle) = start("horsie-inbox-v2-legacy").await;
    let base = handle.base_url();
    let space = handle.state.store.create_space("Dev").unwrap();
    let bot = handle
        .state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .unwrap();
    let a = handle
        .state
        .store
        .upsert_user_inbox_item(input(&space.id, &bot.id, "Review docs", UserInboxUrgency::Normal))
        .unwrap();
    let b = handle
        .state
        .store
        .upsert_user_inbox_item(input(&space.id, &bot.id, "Rotate key", UserInboxUrgency::Normal))
        .unwrap();

    let open = list(&base, "open").await;
    let listed = open.items.iter().find(|i| i.id == a.id).unwrap();
    assert_eq!(listed.legacy, Some(true));
    assert_eq!(listed.item_type, Some(ApiType::Question));
    let q = &listed.questions.as_ref().unwrap()[0];
    assert_eq!(q.id, "status");
    let labels: Vec<&str> = q.options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(labels, vec!["Done", "Not now"]);

    // Old clients: `resolve` keeps working; the event carries the computed Done answer.
    let (status, body) = post(
        &base,
        &format!("/user-inbox/{}/resolve", a.id),
        json!({ "status": "done" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resolved: UserInboxItem = serde_json::from_value(body).unwrap();
    assert_eq!(resolved.status, ApiStatus::Done);
    assert_eq!(resolved.answers.as_ref().unwrap()[0].option_ids, vec!["done"]);

    // New clients: answering Not now dismisses.
    let (status, body) = post(
        &base,
        &format!("/user-inbox/{}/answer", b.id),
        json!({ "answers": [{ "questionId": "status", "optionIds": ["not_now"] }] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let dismissed: UserInboxItem = serde_json::from_value(body).unwrap();
    assert_eq!(dismissed.status, ApiStatus::Dismissed);

    let events = resolved_events(&handle, &bot.id);
    assert_eq!(events.len(), 2);
    for ev in &events {
        // Legacy resolutions keep their old severity and text.
        assert_eq!(ev.severity, InboxSeverity::Info);
        let meta: Value = serde_json::from_str(&ev.metadata_json).unwrap();
        assert_eq!(meta["legacy"], true);
        assert_eq!(meta["action"], "resolved");
        if meta["item_id"] == a.id {
            assert_eq!(meta["status"], "done");
            assert_eq!(meta["answers"][0]["option_labels"], json!(["Done"]));
            assert!(ev.body.contains("as done"));
        } else {
            assert_eq!(meta["status"], "dismissed");
            assert_eq!(meta["answers"][0]["option_ids"], json!(["not_now"]));
        }
    }

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn approvals_and_ask_user_answered_through_inbox_reach_the_waiting_turn() {
    use horsie_core::{
        ApprovalDecision, ApprovalRequest, PolicyDecisionSource, QuestionOption, QuestionRequest,
    };
    use tokio_util::sync::CancellationToken;

    let (_dir, handle) = start("horsie-inbox-v2-system").await;
    let base = handle.base_url();
    let mut sse = handle.state.event_tx.subscribe();
    let space = handle.state.store.create_space("Core").unwrap();
    let maintainer = handle
        .state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .unwrap();
    // One pending prompt per session (the brokers gate per session).
    let new_session = |title: &str| {
        handle
            .state
            .store
            .create_session_in_space(&space.id, Some(title.into()), "demo", "demo-1")
            .unwrap()
    };
    let sess = new_session("Build");
    let sess_q1 = new_session("Ask 1");
    let sess_q2 = new_session("Ask 2");

    let approval_broker = handle.state.agent.approval_broker.clone();
    let question_broker = handle.state.agent.question_broker.clone();
    let agent_events = handle.state.agent.event_sender();

    let approval_task = {
        let broker = approval_broker.clone();
        let events = agent_events.clone();
        let req = ApprovalRequest {
            id: "appr-v2".into(),
            session_id: sess.id.clone(),
            tool_call_id: "tc-appr".into(),
            tool_name: "bash".into(),
            arguments: json!({ "command": "cargo test" }),
            reason: "Confirm bash".into(),
            source: PolicyDecisionSource::Rule,
        };
        tokio::spawn(async move { broker.request(req, &events, CancellationToken::new()).await })
    };
    let ask = |id: &str, session_id: &str| QuestionRequest {
        id: id.to_string(),
        session_id: session_id.to_string(),
        tool_call_id: format!("tc-{id}"),
        prompt: "Which color?".into(),
        options: vec![
            QuestionOption { id: "red".into(), label: "Red".into(), description: None },
            QuestionOption { id: "blue".into(), label: "Blue".into(), description: Some("calm".into()) },
        ],
        allow_multiple: true,
        allow_freeform: true,
    };
    let inbox_q_task = {
        let broker = question_broker.clone();
        let events = agent_events.clone();
        let req = ask("q-inbox", &sess_q1.id);
        tokio::spawn(async move { broker.ask(req, &events, CancellationToken::new()).await })
    };
    let session_q_task = {
        let broker = question_broker.clone();
        let events = agent_events.clone();
        let req = ask("q-session", &sess_q2.id);
        tokio::spawn(async move { broker.ask(req, &events, CancellationToken::new()).await })
    };

    next_matching(&mut sse, |ev| {
        matches!(ev, ServerEvent::UserInboxUpdated(e) if e.open_count == 3)
    })
    .await;

    let open = list(&base, "open").await;
    let by_key = |key: &str| -> UserInboxItem {
        open.items
            .iter()
            .find(|i| i.dedup_key.as_deref() == Some(key))
            .cloned()
            .unwrap_or_else(|| panic!("no item for {key}"))
    };
    let appr = by_key("approval:appr-v2");
    // Same question shape as everything else, live payload still hydrated for old clients.
    assert!(appr.pending_approval.is_some());
    assert_eq!(appr.item_type, Some(ApiType::Question));
    let aq = &appr.questions.as_ref().unwrap()[0];
    assert_eq!(aq.id, "decision");
    assert_eq!(aq.prompt, "Allow bash?");
    let ids: Vec<&str> = aq.options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, vec!["allow_once", "allow_session", "deny"]);
    assert!(!aq.allow_other);
    let qi = by_key("question:q-inbox");
    assert!(qi.pending_question.is_some());
    let qq = &qi.questions.as_ref().unwrap()[0];
    assert_eq!(qq.id, "answer");
    assert_eq!(qq.prompt, "Which color?");
    assert!(qq.multi && qq.allow_other);
    assert_eq!(qq.options[1].description.as_deref(), Some("calm"));

    // Validation before touching the broker.
    let (status, _) = post(
        &base,
        &format!("/user-inbox/{}/answer", appr.id),
        json!({ "answers": [{ "questionId": "decision", "optionIds": ["maybe"] }] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(approval_broker.get_pending_by_id("appr-v2").is_some());

    // A note only goes with deny (as the reason); ask_user takes free text in otherText.
    let (status, _) = post(
        &base,
        &format!("/user-inbox/{}/answer", appr.id),
        json!({ "answers": [{ "questionId": "decision", "optionIds": ["allow_once"] }], "note": "ok" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = post(
        &base,
        &format!("/user-inbox/{}/answer", qi.id),
        json!({ "answers": [{ "questionId": "answer", "optionIds": ["red"] }], "note": "hi" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(approval_broker.get_pending_by_id("appr-v2").is_some());
    assert!(question_broker.get_pending("q-inbox").is_some());

    // Approval answered in the inbox → the waiting turn gets AllowOnce.
    let (status, body) = post(
        &base,
        &format!("/user-inbox/{}/answer", appr.id),
        json!({ "answers": [{ "questionId": "decision", "optionIds": ["allow_once"] }] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let appr_after: UserInboxItem = serde_json::from_value(body).unwrap();
    // Status/note unchanged from before v2 (dismissed), now with the structured answer.
    assert_eq!(appr_after.status, ApiStatus::Dismissed);
    assert_eq!(appr_after.resolution_note.as_deref(), Some("Approval resolved"));
    assert_eq!(appr_after.answers.as_ref().unwrap()[0].option_labels, vec!["Allow once"]);
    let decision = tokio::time::timeout(Duration::from_secs(5), approval_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(decision, ApprovalDecision::AllowOnce);

    // A second answer is rejected: the prompt is closed.
    let (status, _) = post(
        &base,
        &format!("/user-inbox/{}/answer", appr.id),
        json!({ "answers": [{ "questionId": "decision", "optionIds": ["deny"] }] }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // ask_user answered in the inbox → the tool result is the same QuestionAnswer.
    let (status, body) = post(
        &base,
        &format!("/user-inbox/{}/answer", qi.id),
        json!({ "answers": [{ "questionId": "answer", "optionIds": ["red", "blue"], "otherText": "and green" }] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let qi_after: UserInboxItem = serde_json::from_value(body).unwrap();
    assert_eq!(qi_after.status, ApiStatus::Dismissed);
    assert_eq!(qi_after.resolution_note.as_deref(), Some("Question answered"));
    let answer = tokio::time::timeout(Duration::from_secs(5), inbox_q_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(answer.selected_options, vec!["red", "blue"]);
    assert_eq!(answer.freeform_text.as_deref(), Some("and green"));
    assert!(!answer.declined);

    // ask_user answered from the session view (old path) → the item records the answer too.
    let (status, body) = post(
        &base,
        "/questions/q-session/answer",
        json!({ "selectedOptions": ["blue"], "declined": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer = tokio::time::timeout(Duration::from_secs(5), session_q_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(answer.selected_options, vec!["blue"]);
    let qs = by_key("question:q-session");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let qs_after = loop {
        let rec = handle.state.store.get_user_inbox_item(&qs.id).unwrap().unwrap();
        if rec.status != UserInboxStatus::Open {
            break rec;
        }
        assert!(tokio::time::Instant::now() < deadline, "session answer never closed the item");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(qs_after.status, UserInboxStatus::Dismissed);
    assert_eq!(qs_after.answers[0].option_labels, vec!["Blue"]);

    // Deny with a note → the note is the denial reason the turn sees, and is recorded.
    let sess_deny = new_session("Deny");
    let deny_task = {
        let broker = approval_broker.clone();
        let events = agent_events.clone();
        let req = ApprovalRequest {
            id: "appr-deny".into(),
            session_id: sess_deny.id.clone(),
            tool_call_id: "tc-deny".into(),
            tool_name: "bash".into(),
            arguments: json!({ "command": "rm -rf build" }),
            reason: "Confirm bash".into(),
            source: PolicyDecisionSource::Rule,
        };
        tokio::spawn(async move { broker.request(req, &events, CancellationToken::new()).await })
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let deny_item = loop {
        let open = list(&base, "open").await;
        if let Some(item) = open
            .items
            .into_iter()
            .find(|i| i.dedup_key.as_deref() == Some("approval:appr-deny"))
        {
            break item;
        }
        assert!(tokio::time::Instant::now() < deadline, "deny approval never surfaced");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let (status, body) = post(
        &base,
        &format!("/user-inbox/{}/answer", deny_item.id),
        json!({ "answers": [{ "questionId": "decision", "optionIds": ["deny"] }], "note": "use the staging DB" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let denied: UserInboxItem = serde_json::from_value(body).unwrap();
    let recorded = &denied.answers.as_ref().unwrap()[0];
    assert_eq!(recorded.option_ids, vec!["deny"]);
    assert_eq!(recorded.other_text.as_deref(), Some("use the staging DB"));
    let decision = tokio::time::timeout(Duration::from_secs(5), deny_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(decision, ApprovalDecision::Deny("use the staging DB".into()));

    // System prompts never send `user_inbox_resolved` to the maintainer (the turn gets them).
    assert!(resolved_events(&handle, &maintainer.id).is_empty());

    handle.shutdown().await.unwrap();
}

/// Spawns a live approval request for `session_id` and waits for its inbox item.
async fn spawn_approval(
    handle: &ServerHandle,
    id: &str,
    session_id: &str,
    timeout: Option<Duration>,
) -> (
    tokio::task::JoinHandle<Option<horsie_core::ApprovalDecision>>,
    UserInboxItem,
) {
    use horsie_core::{ApprovalRequest, PolicyDecisionSource};
    use tokio_util::sync::CancellationToken;
    let broker = handle.state.agent.approval_broker.clone();
    let events = handle.state.agent.event_sender();
    let req = ApprovalRequest {
        id: id.to_string(),
        session_id: session_id.to_string(),
        tool_call_id: format!("tc-{id}"),
        tool_name: "bash".into(),
        arguments: json!({ "command": "echo hi" }),
        reason: "Confirm bash".into(),
        source: PolicyDecisionSource::Rule,
    };
    let task = tokio::spawn(async move {
        match timeout {
            Some(t) => broker
                .request_with_timeout(req, &events, CancellationToken::new(), t)
                .await
                .and_then(|r| r.ok()),
            None => broker.request(req, &events, CancellationToken::new()).await.ok(),
        }
    });
    let key = format!("approval:{id}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let item = loop {
        if let Some(item) = list(&handle.base_url(), "open")
            .await
            .items
            .into_iter()
            .find(|i| i.dedup_key.as_deref() == Some(key.as_str()))
        {
            break item;
        }
        assert!(tokio::time::Instant::now() < deadline, "{key} never surfaced");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    (task, item)
}

/// Waits until the item leaves `open` (the event loop closes system prompts asynchronously).
async fn wait_closed(handle: &ServerHandle, id: &str) -> horsie_extensions::UserInboxItemRecord {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let rec = handle.state.store.get_user_inbox_item(id).unwrap().unwrap();
        if rec.status != UserInboxStatus::Open {
            return rec;
        }
        assert!(tokio::time::Instant::now() < deadline, "item {id} never closed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn answer_decision(base: &str, item_id: &str, option: &str, note: Option<&str>) -> StatusCode {
    let mut body = json!({ "answers": [{ "questionId": "decision", "optionIds": [option] }] });
    if let Some(note) = note {
        body["note"] = json!(note);
    }
    post(base, &format!("/user-inbox/{item_id}/answer"), body).await.0
}

#[tokio::test]
async fn inbox_answer_losing_to_the_session_view_records_the_session_decision() {
    use horsie_core::ApprovalDecision;
    let (_dir, handle) = start("horsie-inbox-v2-race").await;
    let base = handle.base_url();
    let space = handle.state.store.create_space("Race").unwrap();
    let mk = |t: &str| {
        handle
            .state
            .store
            .create_session_in_space(&space.id, Some(t.into()), "demo", "demo-1")
            .unwrap()
    };
    let (s1, s2, s3) = (mk("custom reason"), mk("default reason"), mk("timeout word"));

    for (sess, id, reason, recorded_other) in [
        (&s1, "race-custom", "wrong repo", Some("wrong repo")),
        (&s2, "race-default", "User denied tool execution", None),
        // A user reason mentioning a timeout is still the user's deny, not "Timed out".
        (&s3, "race-timeout-word", "this will timeout on prod", Some("this will timeout on prod")),
    ] {
        let (task, item) = spawn_approval(&handle, id, &sess.id, None).await;
        // The session view wins the broker...
        let (status, body) = post(
            &base,
            &format!("/approvals/{id}/decision"),
            json!({ "decision": { "type": "Deny", "value": reason } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["delivered"], true);
        let decision = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(decision, Some(ApprovalDecision::Deny(reason.into())));
        // ...so the inbox's later Allow is a 409 and records nothing.
        assert_eq!(
            answer_decision(&base, &item.id, "allow_once", None).await,
            StatusCode::CONFLICT
        );
        let rec = wait_closed(&handle, &item.id).await;
        assert_eq!(rec.status, UserInboxStatus::Dismissed);
        assert_eq!(rec.answers.len(), 1, "{id}");
        assert_eq!(rec.answers[0].option_ids, vec!["deny"], "{id}: the real decision");
        assert_eq!(rec.answers[0].other_text.as_deref(), recorded_other, "{id}");
        assert_eq!(rec.resolution_note.as_deref(), Some("Approval resolved"), "{id}");
    }
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn system_prompt_allow_session_validation_timeout_cancel_and_restart() {
    use horsie_core::ApprovalDecision;
    let (dir, handle) = start("horsie-inbox-v2-lifecycle").await;
    let base = handle.base_url();
    let space = handle.state.store.create_space("Life").unwrap();
    let mk = |t: &str| {
        handle
            .state
            .store
            .create_session_in_space(&space.id, Some(t.into()), "demo", "demo-1")
            .unwrap()
    };

    // allow_session through the inbox → AllowForSession; validation first, broker untouched.
    let s = mk("allow session");
    let (task, item) = spawn_approval(&handle, "a-sess", &s.id, None).await;
    for bad in [
        json!({ "answers": [{ "questionId": "nope", "optionIds": ["allow_once"] }] }),
        json!({ "answers": [{ "questionId": "decision", "optionIds": ["allow_once", "deny"] }] }),
        json!({ "answers": [{ "questionId": "decision", "optionIds": ["deny"], "otherText": "why" }] }),
        json!({ "answers": [
            { "questionId": "decision", "optionIds": ["deny"] },
            { "questionId": "decision", "optionIds": ["deny"] }
        ] }),
    ] {
        let (status, body) = post(&base, &format!("/user-inbox/{}/answer", item.id), bad.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} → {body}");
    }
    assert!(handle.state.agent.approval_broker.get_pending_by_id("a-sess").is_some());
    assert_eq!(answer_decision(&base, &item.id, "allow_session", None).await, StatusCode::OK);
    let decision = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
    assert_eq!(decision, Some(ApprovalDecision::AllowForSession));
    let rec = wait_closed(&handle, &item.id).await;
    assert_eq!(rec.answers[0].option_labels, vec!["Allow for session"]);

    // Timeout after the item exists: closed "Timed out", no answer, no longer answerable.
    let s = mk("timeout");
    let (task, item) = spawn_approval(&handle, "a-timeout", &s.id, Some(Duration::from_millis(300))).await;
    assert_eq!(tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap(), None);
    let rec = wait_closed(&handle, &item.id).await;
    assert_eq!(rec.resolution_note.as_deref(), Some("Timed out"));
    assert!(rec.answers.is_empty());
    assert_eq!(answer_decision(&base, &item.id, "allow_once", None).await, StatusCode::CONFLICT);

    // Cancel (session stop) after the item exists: closed, no answer recorded.
    let s = mk("cancel");
    let (task, item) = spawn_approval(&handle, "a-cancel", &s.id, None).await;
    handle.state.agent.approval_broker.cancel_session(&s.id);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap();
    let rec = wait_closed(&handle, &item.id).await;
    assert_eq!(rec.status, UserInboxStatus::Dismissed);
    assert!(rec.answers.is_empty(), "a cancelled prompt has no user answer");
    assert_eq!(answer_decision(&base, &item.id, "deny", None).await, StatusCode::CONFLICT);

    // Restart with a prompt still open: startup expires it; answering is rejected.
    let s = mk("restart");
    let (_task, item) = spawn_approval(&handle, "a-restart", &s.id, None).await;
    handle.shutdown().await.unwrap();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("restart server");
    let base = handle.base_url();
    let rec = handle.state.store.get_user_inbox_item(&item.id).unwrap().unwrap();
    assert_eq!(rec.status, UserInboxStatus::Dismissed);
    assert_eq!(rec.resolution_note.as_deref(), Some("Expired on server restart"));
    assert!(rec.answers.is_empty());
    assert_eq!(answer_decision(&base, &item.id, "allow_once", None).await, StatusCode::CONFLICT);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn old_client_done_maps_to_acknowledged_for_fyi_and_incomplete_for_questions() {
    let (_dir, handle) = start("horsie-inbox-v2-old-done").await;
    let base = handle.base_url();
    let space = handle.state.store.create_space("Dev").unwrap();
    let bot = handle
        .state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .unwrap();
    let fyi = handle
        .state
        .store
        .upsert_user_inbox_item_with_content(
            input(&space.id, &bot.id, "Deployed", UserInboxUrgency::Normal),
            Some(UserInboxContent {
                item_type: UserInboxItemType::Fyi,
                questions: Vec::new(),
                system: false,
            }),
        )
        .unwrap();
    let question_item = handle
        .state
        .store
        .upsert_user_inbox_item_with_content(
            input(&space.id, &bot.id, "Pick DB", UserInboxUrgency::Normal),
            Some(UserInboxContent {
                item_type: UserInboxItemType::Question,
                questions: vec![question("db", &[("pg", "Postgres"), ("sqlite", "SQLite")], false, false)],
                system: false,
            }),
        )
        .unwrap();
    for id in [&fyi.id, &question_item.id] {
        let (status, body) =
            post(&base, &format!("/user-inbox/{id}/resolve"), json!({ "status": "done" })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let events = resolved_events(&handle, &bot.id);
    let meta_of = |id: &str| -> (InboxSeverity, Value) {
        let ev = events.iter().find(|m| m.metadata_json.contains(id)).unwrap();
        (ev.severity, serde_json::from_str(&ev.metadata_json).unwrap())
    };
    let (sev, meta) = meta_of(&fyi.id);
    assert_eq!(sev, InboxSeverity::Low);
    assert_eq!(meta["action"], "acknowledged");
    assert_eq!(meta["acknowledged"], true);
    let (_, meta) = meta_of(&question_item.id);
    assert_eq!(meta["action"], "resolved");
    assert_eq!(meta["complete"], false, "closed without answering");
    assert_eq!(meta["answers"], json!([]));
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn answering_a_prompt_that_is_no_longer_pending_is_a_conflict() {
    let (_dir, handle) = start("horsie-inbox-v2-orphan").await;
    let base = handle.base_url();
    let space = handle.state.store.create_space("Dev").unwrap();
    let mut orphan = input(&space.id, "none", "Approval needed: bash", UserInboxUrgency::Urgent);
    orphan.bot_id = None;
    orphan.dedup_key = Some("approval:gone".to_string());
    let item = handle
        .state
        .store
        .upsert_user_inbox_item_with_content(
            orphan,
            Some(UserInboxContent {
                item_type: UserInboxItemType::Question,
                questions: vec![horsie_extensions::approval_user_inbox_question("Allow bash?")],
                system: true,
            }),
        )
        .unwrap();
    let (status, body) = post(
        &base,
        &format!("/user-inbox/{}/answer", item.id),
        json!({ "answers": [{ "questionId": "decision", "optionIds": ["deny"] }] }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    // Nothing recorded on a 409; the next list dismisses the orphan.
    let rec = handle.state.store.get_user_inbox_item(&item.id).unwrap().unwrap();
    assert_eq!(rec.status, UserInboxStatus::Open);
    assert!(rec.answers.is_empty());
    let all = list(&base, "all").await;
    let listed = all.items.iter().find(|i| i.id == item.id).unwrap();
    assert_eq!(listed.status, ApiStatus::Dismissed);
    assert_eq!(listed.resolution_note.as_deref(), Some("No longer pending"));
    assert_eq!(listed.answers.as_deref(), Some(&[][..]));
    handle.shutdown().await.unwrap();
}
