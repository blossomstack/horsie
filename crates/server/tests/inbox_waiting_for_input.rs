//! Pending tool approvals and `ask_user` questions enqueue `Urgent` `session_waiting_for_input`
//! events in the Space Maintainer bot's inbox (and forward to the Horsie root bot) (#HorsieDev/6).

use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use horsie_api::events::ServerEvent;
use horsie_core::{
    AgentEvent, ApprovalRequest, BotMeta, InboxMessage, InboxSeverity, PolicyDecisionSource,
    QuestionRequest, ROOT_SPACE_ID, SessionMeta, ThinkingLevel,
};
use horsie_server::runtime::ServerState;
use horsie_server::{ServerConfig, ServerHandle, start_server};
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

async fn start(data: &TempDir) -> ServerHandle {
    start_server(ServerConfig::local_ephemeral(
        data.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server")
}

fn space_with_maintainer(state: &ServerState, name: &str) -> (String, BotMeta) {
    let space = state.store.create_space(name).expect("create space");
    let bot = state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("create bot");
    (space.id, bot)
}

fn ti_bot(state: &ServerState) -> BotMeta {
    state
        .store
        .ensure_space_bot(ROOT_SPACE_ID, ThinkingLevel::Off)
        .expect("ensure Horsie root bot")
}

fn coding_session(state: &ServerState, space_id: &str, title: &str) -> SessionMeta {
    state
        .store
        .create_session_in_space(space_id, Some(title.to_string()), "demo", "demo-1")
        .expect("create session")
}

fn waiting_events(state: &ServerState, bot_id: &str, session_id: &str) -> Vec<InboxMessage> {
    state
        .store
        .list_bot_inbox_messages(bot_id, false, 100)
        .unwrap()
        .into_iter()
        .filter(|m| m.event_type == "session_waiting_for_input")
        .filter(|m| {
            serde_json::from_str::<Value>(&m.metadata_json)
                .ok()
                .and_then(|meta| meta["session_id"].as_str().map(str::to_string))
                .as_deref()
                == Some(session_id)
        })
        .collect()
}

fn emit_agent_event(state: &Arc<ServerState>, ev: AgentEvent) {
    let _ = state.agent.event_sender().send(ev);
}

async fn wait_for_waiting_event(
    state: &ServerState,
    bot_id: &str,
    session_id: &str,
) -> Vec<InboxMessage> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let msgs = waiting_events(state, bot_id, session_id);
            if !msgs.is_empty() {
                return msgs;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("session_waiting_for_input event should be enqueued")
}

#[tokio::test]
async fn question_asked_enqueues_urgent_waiting_event_and_forwards_to_ti() {
    let data = TempDir::new("ti-inbox-wait-q");
    let handle = start(&data).await;
    let state = handle.state.clone();
    let (space_id, maintainer) = space_with_maintainer(&state, "Alpha");
    let ti = ti_bot(&state);
    let sess = coding_session(&state, &space_id, "Refactor auth");

    let mut sse_rx = state.event_tx.subscribe();
    emit_agent_event(
        &state,
        AgentEvent::QuestionAsked {
            request: QuestionRequest {
                id: "q-101".into(),
                session_id: sess.id.clone(),
                tool_call_id: "tc-1".into(),
                prompt: "Should I rotate existing JWT signing keys?".into(),
                options: vec![],
                allow_multiple: false,
                allow_freeform: true,
            },
        },
    );

    let msgs = wait_for_waiting_event(&state, &maintainer.id, &sess.id).await;
    assert_eq!(msgs.len(), 1);
    let msg = &msgs[0];
    assert_eq!(msg.severity, InboxSeverity::Urgent);
    assert_eq!(msg.source, "session_event");
    assert!(msg.title.contains("Refactor auth"), "title: {}", msg.title);
    assert!(msg.body.contains(&sess.id), "body: {}", msg.body);
    assert!(
        msg.body.contains("Should I rotate existing JWT signing keys?"),
        "body: {}",
        msg.body
    );
    let meta: Value = serde_json::from_str(&msg.metadata_json).unwrap();
    assert_eq!(meta["kind"], "question");
    assert_eq!(meta["request_id"], "q-101");
    assert_eq!(meta["session_id"], sess.id);
    assert_eq!(meta["title"], "Refactor auth");
    assert_eq!(
        meta["prompt"],
        "Should I rotate existing JWT signing keys?"
    );

    // Forwarded to the Horsie root bot with Urgent severity (default forward_min_severity = Urgent).
    let ti_msgs = wait_for_waiting_event(&state, &ti.id, &sess.id).await;
    assert_eq!(ti_msgs.len(), 1);
    assert_eq!(ti_msgs[0].severity, InboxSeverity::Urgent);
    assert_eq!(ti_msgs[0].source, "space_event");
    assert!(
        ti_msgs[0].title.contains("[Alpha]"),
        "forwarded title should name space: {}",
        ti_msgs[0].title
    );
    let ti_meta: Value = serde_json::from_str(&ti_msgs[0].metadata_json).unwrap();
    assert_eq!(ti_meta["forwarded"], true);
    assert_eq!(ti_meta["kind"], "question");
    assert_eq!(ti_meta["request_id"], "q-101");

    // SSE BotInboxUpdated emitted for both maintainer and Horsie root bot.
    let mut saw_maintainer_update = false;
    let mut saw_ti_update = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && (!saw_maintainer_update || !saw_ti_update) {
        match tokio::time::timeout(Duration::from_millis(200), sse_rx.recv()).await {
            Ok(Ok(ServerEvent::BotInboxUpdated(ev))) => {
                if ev.bot_id == maintainer.id {
                    saw_maintainer_update = true;
                }
                if ev.bot_id == ti.id {
                    saw_ti_update = true;
                }
            }
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) => break,
            Err(_) => {}
        }
    }
    assert!(saw_maintainer_update, "expected BotInboxUpdated for maintainer");
    assert!(saw_ti_update, "expected BotInboxUpdated for Horsie root bot");

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn approval_requested_enqueues_waiting_event_with_tool_context() {
    let data = TempDir::new("ti-inbox-wait-appr");
    let handle = start(&data).await;
    let state = handle.state.clone();
    let (space_id, maintainer) = space_with_maintainer(&state, "Beta");
    let sess = coding_session(&state, &space_id, "Deploy worker");

    emit_agent_event(
        &state,
        AgentEvent::ApprovalRequested {
            request: ApprovalRequest {
                id: "appr-202".into(),
                session_id: sess.id.clone(),
                tool_call_id: "tc-2".into(),
                tool_name: "bash".into(),
                arguments: json!({ "command": "rm -rf build/cache" }),
                reason: "Command requires explicit approval".into(),
                source: PolicyDecisionSource::Rule,
            },
        },
    );

    let msgs = wait_for_waiting_event(&state, &maintainer.id, &sess.id).await;
    assert_eq!(msgs.len(), 1);
    let msg = &msgs[0];
    assert_eq!(msg.severity, InboxSeverity::Urgent);
    assert!(msg.title.contains("Deploy worker"), "title: {}", msg.title);
    assert!(msg.body.contains("bash"), "body: {}", msg.body);
    assert!(msg.body.contains("rm -rf build/cache"), "body: {}", msg.body);
    assert!(
        msg.body.contains("Command requires explicit approval"),
        "body: {}",
        msg.body
    );

    let meta: Value = serde_json::from_str(&msg.metadata_json).unwrap();
    assert_eq!(meta["kind"], "approval");
    assert_eq!(meta["request_id"], "appr-202");
    assert_eq!(meta["tool_name"], "bash");
    assert_eq!(meta["brief"], "rm -rf build/cache");
    assert_eq!(meta["session_id"], sess.id);

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn bot_and_root_space_sessions_do_not_enqueue_waiting_events() {
    let data = TempDir::new("ti-inbox-wait-skip");
    let handle = start(&data).await;
    let state = handle.state.clone();
    let (_space_id, maintainer) = space_with_maintainer(&state, "Gamma");
    let ti = ti_bot(&state);
    let root_session = coding_session(&state, ROOT_SPACE_ID, "Root chat");

    emit_agent_event(
        &state,
        AgentEvent::ApprovalRequested {
            request: ApprovalRequest {
                id: "appr-bot".into(),
                session_id: maintainer.session_id.clone(),
                tool_call_id: "tc-b".into(),
                tool_name: "bash".into(),
                arguments: json!({ "command": "echo hi" }),
                reason: "needs approval".into(),
                source: PolicyDecisionSource::Rule,
            },
        },
    );
    emit_agent_event(
        &state,
        AgentEvent::QuestionAsked {
            request: QuestionRequest {
                id: "q-root".into(),
                session_id: root_session.id.clone(),
                tool_call_id: "tc-r".into(),
                prompt: "Pick one".into(),
                options: vec![],
                allow_multiple: false,
                allow_freeform: true,
            },
        },
    );

    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        waiting_events(&state, &maintainer.id, &maintainer.session_id).is_empty(),
        "bot session must not emit session_waiting_for_input"
    );
    assert!(
        waiting_events(&state, &ti.id, &root_session.id).is_empty(),
        "root-space session must not emit session_waiting_for_input"
    );

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn duplicate_waiting_events_for_same_request_id_are_deduplicated() {
    let data = TempDir::new("ti-inbox-wait-dedup");
    let handle = start(&data).await;
    let state = handle.state.clone();
    let (space_id, maintainer) = space_with_maintainer(&state, "Delta");
    let ti = ti_bot(&state);
    let sess = coding_session(&state, &space_id, "Fix migration");

    let req = ApprovalRequest {
        id: "appr-dup-1".into(),
        session_id: sess.id.clone(),
        tool_call_id: "tc-d1".into(),
        tool_name: "bash".into(),
        arguments: json!({ "command": "cargo test" }),
        reason: "needs approval".into(),
        source: PolicyDecisionSource::Rule,
    };
    emit_agent_event(&state, AgentEvent::ApprovalRequested { request: req.clone() });
    let _ = wait_for_waiting_event(&state, &maintainer.id, &sess.id).await;

    // Emit the exact same pending request ID again while the first inbox item is unread.
    emit_agent_event(&state, AgentEvent::ApprovalRequested { request: req });
    tokio::time::sleep(Duration::from_millis(250)).await;

    assert_eq!(
        waiting_events(&state, &maintainer.id, &sess.id).len(),
        1,
        "duplicate request_id must not spam maintainer inbox"
    );
    assert_eq!(
        waiting_events(&state, &ti.id, &sess.id).len(),
        1,
        "duplicate request_id must not spam Horsie root bot inbox"
    );

    // A distinct request ID for the same session IS recorded.
    emit_agent_event(
        &state,
        AgentEvent::ApprovalRequested {
            request: ApprovalRequest {
                id: "appr-dup-2".into(),
                session_id: sess.id.clone(),
                tool_call_id: "tc-d2".into(),
                tool_name: "write_file".into(),
                arguments: json!({ "path": "src/main.rs" }),
                reason: "needs approval".into(),
                source: PolicyDecisionSource::Rule,
            },
        },
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if waiting_events(&state, &maintainer.id, &sess.id).len() == 2 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("distinct request_id should be enqueued");

    handle.shutdown().await.expect("shutdown");
}
