//! #HorsieDev/235: what each stop path does with prompts queued behind a tool-approval wait.
//!
//! - `space_sessions stop` (maintainer tool): cancels the blocked turn, then runs the queued
//!   prompts as the next turn, oldest first.
//! - `POST /sessions/{id}/interrupt` (the desktop / web / iOS Stop button): cancels the turn and
//!   drops the queue, but reports it (`discarded_messages`) and leaves a transcript notice.

use async_trait::async_trait;
use axum::Json;
use axum::extract::{Path as AxumPath, State};
use futures::StreamExt;
use horsie_core::{
    AgentTarget, ContentBlock, ModelCapabilities, ModelEventStream, ModelInfo, ModelProvider,
    ModelRequest, ModelStreamEvent, PermissionMode, QuestionBroker, Result, Role, StopReason,
    ThinkingLevel, ToolCall, ToolContext,
};
use horsie_server::runtime::ServerState;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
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

const BLOCK_PROMPT: &str = "run the risky command";

/// Asks for a mutating `bash` call (which needs approval in Ask mode) when the latest user prompt
/// is [`BLOCK_PROMPT`], and otherwise just answers. Records the latest user prompt of every
/// request, so tests can see which prompts ran and in what order.
struct ApprovalScriptProvider {
    prompts: Arc<Mutex<Vec<String>>>,
}

fn latest_user_text(req: &ModelRequest) -> String {
    req.messages
        .iter()
        .rev()
        .filter(|m| m.role == Role::User)
        .find_map(|m| {
            let text: String = m
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            (!text.is_empty()).then_some(text)
        })
        .unwrap_or_default()
}

#[async_trait]
impl ModelProvider for ApprovalScriptProvider {
    fn id(&self) -> &str {
        "approval-script"
    }

    fn name(&self) -> &str {
        "Approval Script"
    }

    fn models(&self) -> Vec<ModelInfo> {
        vec![ModelInfo {
            id: "script-1".to_string(),
            name: "Script 1".to_string(),
            provider_id: "approval-script".to_string(),
            context_window: Some(32_000),
            capabilities: ModelCapabilities::default(),
        }]
    }

    async fn stream(
        &self,
        request: ModelRequest,
        _cancel: CancellationToken,
    ) -> Result<ModelEventStream> {
        let prompt = latest_user_text(&request);
        self.prompts.lock().unwrap().push(prompt.clone());
        let events = if prompt.contains(BLOCK_PROMPT) {
            let id = format!("tc-{}", horsie_core::new_id());
            vec![
                Ok(ModelStreamEvent::ToolCallStart {
                    id: id.clone(),
                    name: "bash".to_string(),
                }),
                Ok(ModelStreamEvent::ToolCallArgsDelta {
                    id: id.clone(),
                    delta: json!({ "command": "rm -rf ./build-output" }).to_string(),
                }),
                Ok(ModelStreamEvent::ToolCallEnd { id }),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::ToolUse,
                }),
            ]
        } else {
            vec![
                Ok(ModelStreamEvent::TextDelta(format!("done: {prompt}"))),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ]
        };
        Ok(futures::stream::iter(events).boxed())
    }
}

struct Fixture {
    _dir: TempDir,
    state: Arc<ServerState>,
    prompts: Arc<Mutex<Vec<String>>>,
    space_id: String,
    maintainer_session_id: String,
    session_id: String,
}

fn fixture(prefix: &str) -> Fixture {
    let dir = TempDir::new(prefix);
    let state = ServerState::initialize(dir.0.clone(), |_| Vec::new()).expect("init server");
    state
        .settings
        .update(|s| s.permission_mode = PermissionMode::Ask)
        .expect("ask mode");
    let prompts = Arc::new(Mutex::new(Vec::new()));
    state.providers.register(Arc::new(ApprovalScriptProvider {
        prompts: prompts.clone(),
    }));
    let space = state.store.create_space("StopQueueSpace").expect("space");
    let maintainer = state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("maintainer");
    let sess = state
        .store
        .create_session_with_target(
            &space.id,
            Some("Blocked session".to_string()),
            AgentTarget::native("approval-script", "script-1"),
        )
        .expect("session");
    Fixture {
        _dir: dir,
        state,
        prompts,
        space_id: space.id,
        maintainer_session_id: maintainer.session_id,
        session_id: sess.id,
    }
}

fn tool_ctx(session_id: &str, working_dir: &Path) -> ToolContext {
    let (events, _) = broadcast::channel(64);
    ToolContext {
        session_id: session_id.to_string(),
        working_dir: working_dir.to_path_buf(),
        cancel: CancellationToken::new(),
        question_broker: QuestionBroker::new(),
        events,
        subagent_executor: None,
    }
}

/// Runs `space_sessions` as the space's maintainer and returns the JSON body.
async fn space_sessions(f: &Fixture, args: Value) -> Value {
    let tool = f
        .state
        .extensions
        .tools
        .get("space_sessions")
        .expect("space_sessions registered");
    let call = ToolCall {
        id: format!("call-{}", horsie_core::new_id()),
        name: "space_sessions".into(),
        arguments: args,
        provider_meta: Default::default(),
    };
    let res = tokio::time::timeout(
        Duration::from_secs(10),
        tool.execute(
            &call,
            &tool_ctx(&f.maintainer_session_id, &f.state.data_dir),
        ),
    )
    .await
    .expect("space_sessions finishes")
    .expect("space_sessions executes");
    assert!(!res.is_error, "space_sessions error: {res:?}");
    match &res.content[0] {
        ContentBlock::Text { text } => serde_json::from_str(text).expect("json body"),
        other => panic!("unexpected result: {other:?}"),
    }
}

async fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Starts a turn that ends up waiting on a `bash` approval.
async fn block_on_approval(f: &Fixture) {
    f.state
        .send_or_queue_message(&f.session_id, BLOCK_PROMPT.to_string(), None, false)
        .expect("start blocked turn");
    let broker = f.state.agent.approval_broker.clone();
    let sid = f.session_id.clone();
    wait_until("turn waits on approval", || {
        broker.pending_for_session(&sid).is_some()
    })
    .await;
}

/// Queues `prompt` via `space_sessions send_message`, checks it was queued (not steered), and
/// waits for it to land in the queue (the tool hands it to the server asynchronously).
async fn queue_prompt(f: &Fixture, prompt: &str) {
    let before = f
        .state
        .store
        .list_pending_messages(&f.session_id)
        .unwrap()
        .len();
    let body = space_sessions(
        f,
        json!({ "action": "send_message", "session_id": f.session_id, "prompt": prompt }),
    )
    .await;
    assert_eq!(body["delivery"], "queued", "send_message body: {body}");
    let state = f.state.clone();
    let sid = f.session_id.clone();
    wait_until("prompt queued", || {
        state.store.list_pending_messages(&sid).unwrap().len() == before + 1
    })
    .await;
}

fn assert_approval_cancelled(f: &Fixture) {
    assert!(
        f.state
            .agent
            .approval_broker
            .pending_for_session(&f.session_id)
            .is_none(),
        "stop must resolve the pending approval"
    );
    assert_eq!(
        f.state
            .store
            .count_open_user_inbox_items(Some(&f.space_id))
            .unwrap(),
        0,
        "the approval's User Inbox item must be closed"
    );
}

fn prompts(f: &Fixture) -> Vec<String> {
    f.prompts.lock().unwrap().clone()
}

async fn wait_idle_with_empty_queue(f: &Fixture) {
    let state = f.state.clone();
    let sid = f.session_id.clone();
    wait_until("session idle with an empty queue", || {
        !state.is_session_running(&sid)
            && state.store.list_pending_messages(&sid).unwrap().is_empty()
    })
    .await;
}

#[tokio::test]
async fn space_sessions_stop_runs_queued_prompts_in_order_after_cancelling_approval() {
    let f = fixture("stop-queue-tool");
    block_on_approval(&f).await;
    queue_prompt(&f, "queued prompt one").await;
    queue_prompt(&f, "queued prompt two").await;

    let body = space_sessions(&f, json!({ "action": "stop", "session_id": f.session_id })).await;
    assert_eq!(body["ok"], true);
    assert_eq!(body["was_running"], true);
    assert_eq!(body["queued_messages"], 2, "stop body: {body}");
    assert_eq!(body["queued_resumed"], true, "stop body: {body}");
    assert_approval_cancelled(&f);

    wait_idle_with_empty_queue(&f).await;
    let seen = prompts(&f);
    assert_eq!(seen.len(), 3, "prompts the model saw: {seen:?}");
    assert!(seen[0].contains(BLOCK_PROMPT));
    assert!(seen[1].contains("queued prompt one"), "{seen:?}");
    assert!(seen[2].contains("queued prompt two"), "{seen:?}");

    // Both queued prompts are in the transcript, in order, after the stopped turn.
    let texts: Vec<String> = f
        .state
        .store
        .load_messages(&f.session_id)
        .unwrap()
        .iter()
        .filter(|m| m.role == Role::User)
        .map(horsie_extensions::extract_visible_text)
        .collect();
    let one = texts.iter().position(|t| t.contains("queued prompt one"));
    let two = texts.iter().position(|t| t.contains("queued prompt two"));
    assert!(one.is_some() && two.is_some() && one < two, "{texts:?}");

    f.state.graceful_shutdown().await;
}

#[tokio::test]
async fn space_sessions_stop_with_empty_queue_is_unchanged() {
    let f = fixture("stop-queue-tool-empty");
    block_on_approval(&f).await;

    let body = space_sessions(&f, json!({ "action": "stop", "session_id": f.session_id })).await;
    assert_eq!(body["was_running"], true);
    assert_eq!(body["queued_messages"], 0);
    assert_eq!(body["queued_resumed"], false);
    assert_approval_cancelled(&f);
    assert!(!f.state.is_session_running(&f.session_id));
    assert_eq!(prompts(&f).len(), 1, "no new turn after stop");

    // Stopping an idle session is still a no-op.
    let body = space_sessions(&f, json!({ "action": "stop", "session_id": f.session_id })).await;
    assert_eq!(body["was_running"], false);
    assert_eq!(body["queued_messages"], 0);
    assert_eq!(prompts(&f).len(), 1);

    f.state.graceful_shutdown().await;
}

#[tokio::test]
async fn user_stop_route_discards_queue_and_reports_it() {
    let f = fixture("stop-queue-route");
    let mut events = f.state.event_tx.subscribe();
    block_on_approval(&f).await;
    queue_prompt(&f, "queued prompt one").await;
    queue_prompt(&f, &format!("queued prompt two {}", "x".repeat(200))).await;

    let Json(res) = horsie_server::routes::sessions::interrupt_session(
        State(f.state.clone()),
        AxumPath(f.session_id.clone()),
    )
    .await
    .expect("interrupt route");
    assert!(res.ok);
    let discarded = res.discarded_messages.expect("discarded_messages reported");
    assert_eq!(discarded.count, 2);
    assert_eq!(discarded.previews.len(), 2);
    assert_eq!(discarded.previews[0], "queued prompt one");
    assert!(discarded.previews[1].starts_with("queued prompt two x"));
    assert!(
        discarded.previews[1].ends_with('…'),
        "long previews are cut"
    );
    assert!(discarded.previews[1].chars().count() <= 81);

    let json = serde_json::to_value(&discarded).unwrap();
    assert_eq!(json["count"], 2);

    wait_until("stopped turn exits", || {
        !f.state.is_session_running(&f.session_id)
    })
    .await;
    assert_approval_cancelled(&f);
    assert!(
        f.state
            .store
            .list_pending_messages(&f.session_id)
            .unwrap()
            .is_empty()
    );

    // The transcript says what was dropped, and the live notice went out.
    let notices = f.state.store.load_trailing_notices(&f.session_id).unwrap();
    assert!(
        notices.iter().any(|(text, _)| text
            .contains("Stop discarded 2 queued messages without running: \"queued prompt one\"")),
        "{notices:?}"
    );
    let mut saw_notice = false;
    while let Ok(ev) = events.try_recv() {
        if serde_json::to_string(&ev)
            .unwrap()
            .contains("Stop discarded 2 queued messages")
        {
            saw_notice = true;
        }
    }
    assert!(saw_notice, "a live notice event must be emitted");

    // Nothing queued ever ran.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(prompts(&f).len(), 1, "{:?}", prompts(&f));

    f.state.graceful_shutdown().await;
}

#[tokio::test]
async fn message_sent_after_user_stop_runs_once_the_stopped_turn_exits() {
    let f = fixture("stop-queue-route-after");
    block_on_approval(&f).await;

    let Json(res) = horsie_server::routes::sessions::interrupt_session(
        State(f.state.clone()),
        AxumPath(f.session_id.clone()),
    )
    .await
    .expect("interrupt route");
    assert!(res.discarded_messages.is_none());
    // The stopped turn hasn't exited yet, so this is queued, not started.
    assert!(f.state.is_session_running(&f.session_id));
    f.state
        .send_or_queue_message(&f.session_id, "sent after stop".to_string(), None, false)
        .expect("send after stop");

    let state = f.state.clone();
    let sid = f.session_id.clone();
    let seen = f.prompts.clone();
    wait_until("prompt sent after stop runs", || {
        !state.is_session_running(&sid)
            && seen
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.contains("sent after stop"))
    })
    .await;
    assert!(
        f.state
            .store
            .list_pending_messages(&f.session_id)
            .unwrap()
            .is_empty()
    );

    f.state.graceful_shutdown().await;
}

#[tokio::test]
async fn user_stop_route_with_empty_queue_is_unchanged() {
    let f = fixture("stop-queue-route-empty");
    block_on_approval(&f).await;

    let Json(res) = horsie_server::routes::sessions::interrupt_session(
        State(f.state.clone()),
        AxumPath(f.session_id.clone()),
    )
    .await
    .expect("interrupt route");
    assert!(res.ok);
    assert!(res.discarded_messages.is_none());
    // Same wire shape as before: `{"ok": true}`.
    assert_eq!(serde_json::to_value(&res).unwrap(), json!({ "ok": true }));

    wait_until("stopped turn exits", || {
        !f.state.is_session_running(&f.session_id)
    })
    .await;
    assert_approval_cancelled(&f);
    let notices = f.state.store.load_trailing_notices(&f.session_id).unwrap();
    assert!(
        notices.iter().all(|(text, _)| !text.contains("discarded")),
        "{notices:?}"
    );

    f.state.graceful_shutdown().await;
}
