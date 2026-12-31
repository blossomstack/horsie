//! Session turns and user issue edits land in the Space Maintainer bot's inbox, whatever runtime
//! ran the turn (#HorsieDev/4).

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use horsie_core::{
    AgentTarget, BotMeta, ContentBlock, InboxMessage, InboxSeverity, QuestionBroker, SessionMeta,
    ThinkingLevel, ToolCall, ToolContext,
};
use horsie_api::events::ServerEvent;
use horsie_server::runtime::ServerState;
use horsie_server::{ServerConfig, ServerHandle, start_server};
use tokio::sync::broadcast;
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

const TOKEN: &str = "test-token";

/// A stand-in `claude` CLI that answers one stream-json turn with a final assistant message.
fn write_fake_claude(dir: &Path) -> PathBuf {
    let path = dir.join("fake-claude.sh");
    std::fs::write(
        &path,
        r#"#!/bin/sh
read -r _line
echo '{"type":"system","subtype":"init","session_id":"fake-cc-1"}'
echo '{"type":"assistant","message":{"id":"msg_1","content":[{"type":"text","text":"Opened PR #42."}]}}'
echo '{"type":"result","subtype":"success","session_id":"fake-cc-1","stop_reason":"end_turn","is_error":false,"result":"Opened PR #42."}'
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

async fn start(data: &TempDir, claude_binary: &str) -> ServerHandle {
    std::fs::write(
        data.0.join("settings.json"),
        json!({
            "external_agents": {
                "claude_code": { "enabled": true, "binary_path": claude_binary },
            }
        })
        .to_string(),
    )
    .unwrap();
    start_server(ServerConfig::local_ephemeral(
        data.0.clone(),
        Some(TOKEN.to_string()),
    ))
    .await
    .expect("start server")
}

fn space_with_maintainer(state: &ServerState) -> (String, BotMeta) {
    let space = state.store.create_space("Inbox").expect("create space");
    let bot = state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("create bot");
    (space.id, bot)
}

fn session(state: &ServerState, space_id: &str, title: &str, target: AgentTarget) -> SessionMeta {
    let sess = state
        .store
        .create_session_in_space(space_id, Some(title.to_string()), "demo", "demo-1")
        .expect("create session");
    state.store.set_session_target(&sess.id, &target).expect("set target");
    state.store.get_session(&sess.id).unwrap().unwrap()
}

fn send(state: &Arc<ServerState>, session_id: &str, text: &str) {
    state
        .send_or_queue_content_message_with_id(
            session_id,
            vec![ContentBlock::Text { text: text.to_string() }],
            None,
            true,
            None,
        )
        .expect("send");
}

async fn wait_idle(state: &ServerState, session_id: &str) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while state.is_session_running(session_id) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("turn ends");
}

async fn run_turn(state: &Arc<ServerState>, session_id: &str, text: &str) {
    send(state, session_id, text);
    wait_idle(state, session_id).await;
}

/// Inbox events of `event_type` about `session_id`.
fn session_events(state: &ServerState, bot: &BotMeta, session_id: &str, event_type: &str) -> Vec<InboxMessage> {
    state
        .store
        .list_bot_inbox_messages(&bot.id, false, 100)
        .unwrap()
        .into_iter()
        .filter(|m| m.event_type == event_type)
        .filter(|m| {
            serde_json::from_str::<Value>(&m.metadata_json).unwrap()["session_id"] == session_id
        })
        .collect()
}

fn session_lifecycle_events(state: &ServerState, bot: &BotMeta) -> Vec<InboxMessage> {
    state
        .store
        .list_bot_inbox_messages(&bot.id, false, 100)
        .unwrap()
        .into_iter()
        .filter(|m| {
            ["session_finished", "session_failed", "session_interrupted"]
                .contains(&m.event_type.as_str())
        })
        .collect()
}

#[tokio::test]
async fn native_turns_report_finished_and_failed_to_the_maintainer() {
    let data = TempDir::new("ti-inbox-native");
    let handle = start(&data, "/nonexistent/ti-test/claude").await;
    let state = handle.state.clone();
    let (space_id, bot) = space_with_maintainer(&state);

    let ok = session(&state, &space_id, "Native ok", AgentTarget::native("demo", "demo-1"));
    run_turn(&state, &ok.id, "hello").await;
    let finished = session_events(&state, &bot, &ok.id, "session_finished");
    assert_eq!(finished.len(), 1, "one session_finished per turn: {finished:?}");
    let msg = &finished[0];
    assert_eq!(msg.severity, InboxSeverity::Info);
    assert_eq!(msg.title, "Session finished: Native ok");
    assert!(msg.body.contains(&ok.id), "body names the session: {}", msg.body);
    assert!(msg.body.contains("Summary"), "body carries the final message: {}", msg.body);
    let meta: Value = serde_json::from_str(&msg.metadata_json).unwrap();
    assert!(!meta["summary"].as_str().unwrap().is_empty());
    assert!(session_events(&state, &bot, &ok.id, "session_failed").is_empty());

    let broken = session(
        &state,
        &space_id,
        "Native broken",
        AgentTarget::native("no-such-provider", "x"),
    );
    run_turn(&state, &broken.id, "hello").await;
    let failed = session_events(&state, &bot, &broken.id, "session_failed");
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].severity, InboxSeverity::Urgent);
    assert_eq!(failed[0].title, "Session failed: Native broken");
    assert!(
        failed[0].body.contains("no-such-provider"),
        "body carries the error: {}",
        failed[0].body
    );
    assert!(session_events(&state, &bot, &broken.id, "session_finished").is_empty());

    handle.shutdown().await.expect("shutdown");
}

#[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
#[tokio::test]
async fn claude_code_turns_report_finished_and_failed_to_the_maintainer() {
    let data = TempDir::new("ti-inbox-cc");
    let bin = write_fake_claude(&data.0);
    let handle = start(&data, &bin.to_string_lossy()).await;
    let state = handle.state.clone();
    let (space_id, bot) = space_with_maintainer(&state);

    let ok = session(&state, &space_id, "CC ok", AgentTarget::claude_code(None));
    run_turn(&state, &ok.id, "open a PR").await;
    let finished = session_events(&state, &bot, &ok.id, "session_finished");
    assert_eq!(finished.len(), 1, "{finished:?}");
    assert!(
        finished[0].body.contains("Summary: Opened PR #42."),
        "body: {}",
        finished[0].body
    );

    // Point Claude Code at a missing binary: the turn fails before it starts.
    state
        .settings
        .update(|s| {
            s.external_agents.claude_code.binary_path = "/nonexistent/ti-test/claude".to_string();
        })
        .expect("update settings");
    let broken = session(&state, &space_id, "CC broken", AgentTarget::claude_code(None));
    run_turn(&state, &broken.id, "open a PR").await;
    let failed = session_events(&state, &bot, &broken.id, "session_failed");
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].severity, InboxSeverity::Urgent);
    assert!(failed[0].body.contains("Claude Code"), "body: {}", failed[0].body);

    handle.shutdown().await.expect("shutdown");
}

fn tool_ctx(session_id: &str) -> ToolContext {
    let (events, _) = broadcast::channel(16);
    ToolContext {
        session_id: session_id.to_string(),
        working_dir: std::env::temp_dir(),
        cancel: CancellationToken::new(),
        question_broker: QuestionBroker::new(),
        events,
        subagent_executor: None,
    }
}

/// Starts a long demo turn and returns once the runtime is streaming it, so an interrupt hits a
/// turn that is really running.
async fn start_slow_turn(state: &Arc<ServerState>, session_id: &str) {
    let mut events = state.event_tx.subscribe();
    send(state, session_id, "slow run");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Ok(ServerEvent::TextDelta(e)) if e.session_id == session_id => return,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("event channel closed"),
            }
        }
    })
    .await
    .expect("slow turn starts streaming");
}

fn assistant_messages(state: &ServerState, session_id: &str) -> usize {
    state
        .store
        .load_messages(session_id)
        .unwrap()
        .iter()
        .filter(|m| m.role == horsie_core::Role::Assistant)
        .count()
}

#[tokio::test]
async fn interrupts_archives_and_own_turns() {
    let data = TempDir::new("ti-inbox-interrupt");
    let handle = start(&data, "/nonexistent/ti-test/claude").await;
    let state = handle.state.clone();
    let (space_id, bot) = space_with_maintainer(&state);
    let base = handle.base_url();
    let client = reqwest::Client::new();

    // A user pressing Stop is reported as `session_interrupted` (Info), not as a failure.
    let stopped = session(&state, &space_id, "Stopped", AgentTarget::native("demo", "demo-1"));
    start_slow_turn(&state, &stopped.id).await;
    assert!(state.interrupt_session(&stopped.id));
    wait_idle(&state, &stopped.id).await;
    let interrupted = session_events(&state, &bot, &stopped.id, "session_interrupted");
    assert_eq!(interrupted.len(), 1, "{interrupted:?}");
    assert_eq!(interrupted[0].severity, InboxSeverity::Info);
    assert_eq!(interrupted[0].title, "Session interrupted: Stopped");
    assert!(session_events(&state, &bot, &stopped.id, "session_failed").is_empty());

    // A user archiving a running session over HTTP is not reported.
    let user_archived =
        session(&state, &space_id, "User archived", AgentTarget::native("demo", "demo-1"));
    start_slow_turn(&state, &user_archived.id).await;
    client
        .post(format!("{base}/api/v1/sessions/{}/archive", user_archived.id))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    wait_idle(&state, &user_archived.id).await;
    assert!(
        session_lifecycle_events(&state, &bot)
            .iter()
            .all(|m| !m.metadata_json.contains(&user_archived.id)),
        "user archive must not notify the bot"
    );

    // The maintainer archiving a running session it delegated is not reported back to it.
    let archived = session(&state, &space_id, "Archived", AgentTarget::native("demo", "demo-1"));
    start_slow_turn(&state, &archived.id).await;
    let tool = state.extensions.tools.get("space_sessions").expect("tool");
    let call = ToolCall {
        id: "call-archive".to_string(),
        name: "space_sessions".to_string(),
        arguments: json!({ "action": "archive", "session_id": archived.id }),
        provider_meta: Default::default(),
    };
    let res = tool.execute(&call, &tool_ctx(&bot.session_id)).await.unwrap();
    assert!(!res.is_error, "archive failed: {res:?}");
    wait_idle(&state, &archived.id).await;
    assert!(
        session_lifecycle_events(&state, &bot)
            .iter()
            .all(|m| !m.metadata_json.contains(&archived.id)),
        "bot-initiated cancel must not notify the bot"
    );

    // The maintainer's own turns run but never land in its inbox.
    let mut demo_bot = state.store.get_bot(&bot.id).unwrap().unwrap();
    demo_bot.target = Some(AgentTarget::native("demo", "demo-1"));
    state.store.update_bot(&demo_bot).expect("update bot");
    state
        .store
        .set_session_target(&bot.session_id, &AgentTarget::native("demo", "demo-1"))
        .expect("set bot session target");
    let replies_before = assistant_messages(&state, &bot.session_id);
    let events_before = session_lifecycle_events(&state, &bot).len();
    run_turn(&state, &bot.session_id, "hello").await;
    assert!(
        assistant_messages(&state, &bot.session_id) > replies_before,
        "the bot's turn must really run"
    );
    assert_eq!(session_lifecycle_events(&state, &bot).len(), events_before);

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn user_issue_edits_reach_the_maintainer_inbox() {
    let data = TempDir::new("ti-inbox-issues");
    let handle = start(&data, "/nonexistent/ti-test/claude").await;
    let state = handle.state.clone();
    let (space_id, bot) = space_with_maintainer(&state);
    let base = handle.base_url();
    let client = reqwest::Client::new();

    let created: Value = client
        .post(format!("{base}/api/v1/spaces/{space_id}/issues"))
        .bearer_auth(TOKEN)
        .json(&json!({ "title": "Fix the inbox" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let issue_id = created["id"].as_str().expect("issue id").to_string();

    client
        .patch(format!("{base}/api/v1/issues/{issue_id}"))
        .bearer_auth(TOKEN)
        .json(&json!({ "description": "details" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    client
        .post(format!("{base}/api/v1/issues/{issue_id}/move"))
        .bearer_auth(TOKEN)
        .json(&horsie_api::issues::MoveIssueRequest::new(
            horsie_api::issues::IssueStatus::InProgress,
            None,
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    client
        .delete(format!("{base}/api/v1/issues/{issue_id}"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let events: Vec<(String, InboxSeverity)> = state
        .store
        .list_bot_inbox_messages(&bot.id, false, 100)
        .unwrap()
        .into_iter()
        .filter(|m| m.event_type.starts_with("issue_"))
        .map(|m| (m.event_type, m.severity))
        .collect();
    for (expected, severity) in [
        ("issue_created", InboxSeverity::Info),
        ("issue_updated", InboxSeverity::Low),
        // Moving into in_progress is Warning; other moves are Info.
        ("issue_moved", InboxSeverity::Warning),
        ("issue_deleted", InboxSeverity::Info),
    ] {
        assert!(
            events.iter().any(|(t, s)| t == expected && *s == severity),
            "missing {expected} at {severity:?}: {events:?}"
        );
    }

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn delegated_space_sessions_turn_reports_finished() {
    let data = TempDir::new("ti-inbox-delegated");
    let handle = start(&data, "/nonexistent/ti-test/claude").await;
    let state = handle.state.clone();
    let (space_id, bot) = space_with_maintainer(&state);

    let tool = state.extensions.tools.get("space_sessions").expect("tool");
    let call = ToolCall {
        id: "call-create".to_string(),
        name: "space_sessions".to_string(),
        arguments: json!({
            "action": "create",
            "title": "Delegated",
            "provider_id": "demo",
            "model_id": "demo-1",
            "prompt": "hello",
        }),
        provider_meta: Default::default(),
    };
    let res = tool.execute(&call, &tool_ctx(&bot.session_id)).await.unwrap();
    assert!(!res.is_error, "create failed: {res:?}");

    let delegated = state
        .store
        .list_sessions_in_space(&space_id)
        .unwrap()
        .into_iter()
        .find(|s| s.title == "Delegated")
        .expect("delegated session");
    let finished = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let events = session_events(&state, &bot, &delegated.id, "session_finished");
            if !events.is_empty() {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("session_finished reaches the maintainer");
    assert_eq!(finished[0].title, "Session finished: Delegated");

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn low_events_never_wake_the_maintainer_on_their_own() {
    let data = TempDir::new("ti-inbox-low");
    let handle = start(&data, "/nonexistent/ti-test/claude").await;
    let state = handle.state.clone();
    let (space_id, mut bot) = space_with_maintainer(&state);
    // A runtime that works, so the wake-up turn succeeds (a failed one is retried later).
    bot.target = Some(AgentTarget::native("demo", "demo-1"));
    state.store.update_bot(&bot).unwrap();
    state
        .store
        .set_session_target(&bot.session_id, &AgentTarget::native("demo", "demo-1"))
        .unwrap();
    // A 1 s digest: anything that may wake the bot would do so on the next 5 s tick.
    state
        .store
        .update_bot_inbox_settings(&bot.id, Some(InboxSeverity::Low), Some(1), None, None)
        .unwrap();
    let base = handle.base_url();
    let client = reqwest::Client::new();
    let issue = state
        .store
        .create_issue(&space_id, "Groom me", String::new(), horsie_core::IssueStatus::Todo, None)
        .unwrap();
    client
        .patch(format!("{base}/api/v1/issues/{}", issue.id))
        .bearer_auth(TOKEN)
        .json(&json!({ "title": "Groomed" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let low = state.store.list_unnotified_bot_inbox_messages(&bot.id).unwrap();
    assert_eq!(low.len(), 1, "{low:?}");
    assert_eq!(low[0].severity, InboxSeverity::Low);

    // Two wake-up ticks pass with only the Low event queued: no wake-up claims it.
    tokio::time::sleep(Duration::from_secs(11)).await;
    assert_eq!(
        state.store.list_unnotified_bot_inbox_messages(&bot.id).unwrap().len(),
        1,
        "a Low event woke the bot"
    );

    // An Info event wakes the bot, and the Low event is delivered with it.
    client
        .delete(format!("{base}/api/v1/issues/{}", issue.id))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while !state.store.list_unnotified_bot_inbox_messages(&bot.id).unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the Info event wakes the bot and delivers the Low one too");

    handle.shutdown().await.expect("shutdown");
}
