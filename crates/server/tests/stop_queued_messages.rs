//! #HorsieDev/235: what each stop path does with prompts queued behind a tool-approval wait.
//!
//! - `space_sessions stop` (maintainer tool): cancels the blocked turn, then runs the queued
//!   prompts as the next turn, in queue order.
//! - `POST /sessions/{id}/interrupt` (the desktop / web / iOS Stop button): cancels the turn and
//!   drops the queue, but reports it (`discarded_messages`) and leaves a transcript notice.

use async_trait::async_trait;
use axum::Json;
use axum::extract::{Path as AxumPath, State};
use chrono::Utc;
use futures::StreamExt;
use horsie_core::{
    AgentTarget, ContentBlock, Extension, ExtensionContext, Hook, HookAction, InboxSeverity,
    Message, ModelCapabilities, ModelEventStream, ModelInfo, ModelProvider, ModelRequest,
    ModelStreamEvent, PermissionMode, QuestionBroker, Result, Role, StopReason, ThinkingLevel,
    ToolCall, ToolContext,
};
use horsie_server::runtime::ServerState;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, broadcast};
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
/// Calls [`WEDGED_TOOL`], whose `before_tool_call` hook ignores the turn's cancel until released,
/// so the turn outlives a stop's grace window.
const WEDGE_PROMPT: &str = "run the wedged tool";
const WEDGED_TOOL: &str = "wedged_tool";

/// Hook that holds every [`WEDGED_TOOL`] call until `release` is notified. Hooks run outside the
/// agent's cancel select, so a cancelled turn stays alive meanwhile.
struct WedgeHook {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Hook for WedgeHook {
    fn id(&self) -> &str {
        "wedge-hook"
    }

    async fn before_tool_call(&self, _session_id: &str, call: &mut ToolCall) -> Result<HookAction> {
        if call.name == WEDGED_TOOL {
            self.started.notify_one();
            self.release.notified().await;
        }
        Ok(HookAction::Continue)
    }
}

struct WedgeExtension(Arc<WedgeHook>);

impl Extension for WedgeExtension {
    fn id(&self) -> &str {
        "wedge-ext"
    }

    fn name(&self) -> &str {
        "Wedge"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_hook(self.0.clone());
        Ok(())
    }
}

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
        let tool = if prompt.contains(BLOCK_PROMPT) {
            Some("bash")
        } else if prompt.contains(WEDGE_PROMPT) {
            Some(WEDGED_TOOL)
        } else {
            None
        };
        let events = if let Some(tool) = tool {
            let id = format!("tc-{}", horsie_core::new_id());
            vec![
                Ok(ModelStreamEvent::ToolCallStart {
                    id: id.clone(),
                    name: tool.to_string(),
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

    assert_eq!(discarded.message_ids.len(), 2);
    let json = serde_json::to_value(&discarded).unwrap();
    assert_eq!(json["count"], 2);
    assert_eq!(json["messageIds"].as_array().map(Vec::len), Some(2));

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

async fn user_stop(f: &Fixture) -> horsie_api::sessions::InterruptSessionResponse {
    let Json(res) = horsie_server::routes::sessions::interrupt_session(
        State(f.state.clone()),
        AxumPath(f.session_id.clone()),
    )
    .await
    .expect("interrupt route");
    res
}

fn notices(f: &Fixture) -> Vec<String> {
    f.state
        .store
        .load_trailing_notices(&f.session_id)
        .unwrap()
        .into_iter()
        .map(|(text, _)| text)
        .collect()
}

#[tokio::test]
async fn user_stop_drops_and_reports_a_queued_scheduled_task() {
    let f = fixture("stop-queue-route-task");
    block_on_approval(&f).await;
    let task = Message::user_text("[Scheduled task] nightly sync");
    f.state
        .store
        .enqueue_pending_message_with_mode(&f.session_id, &task, true)
        .unwrap();

    let res = user_stop(&f).await;
    let discarded = res
        .discarded_messages
        .expect("the scheduled task is reported");
    assert_eq!(discarded.count, 1);
    assert_eq!(discarded.message_ids, vec![task.id.clone()]);
    assert_eq!(discarded.previews, vec!["[Scheduled task] nightly sync"]);

    wait_until("stopped turn exits", || {
        !f.state.is_session_running(&f.session_id)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        prompts(&f).len(),
        1,
        "the task must not run: {:?}",
        prompts(&f)
    );
    assert!(
        f.state
            .store
            .list_pending_messages(&f.session_id)
            .unwrap()
            .is_empty()
    );
    assert!(
        notices(&f)
            .iter()
            .any(|n| n.contains("\"[Scheduled task] nightly sync\"")),
        "{:?}",
        notices(&f)
    );

    f.state.graceful_shutdown().await;
}

/// Pops a queued prompt into a fresh run (as `next_session_messages` / a dispatch does), so the
/// run is cancelled before that prompt runs. On this single-threaded test runtime the spawned run
/// can't start until the test awaits.
fn pop_prompt_into_new_run(f: &Fixture, text: &str) {
    f.state
        .store
        .enqueue_pending_message_with_mode(&f.session_id, &Message::user_text(text), false)
        .unwrap();
    assert!(f.state.dispatch_pending_messages(&f.session_id));
    assert!(
        f.state
            .store
            .list_pending_messages(&f.session_id)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn tool_stop_puts_a_prompt_popped_before_the_cancel_back_and_runs_it() {
    let f = fixture("stop-queue-popped-tool");
    pop_prompt_into_new_run(&f, "popped prompt");

    let body = space_sessions(&f, json!({ "action": "stop", "session_id": f.session_id })).await;
    assert_eq!(body["was_running"], true);
    assert_eq!(body["queued_messages"], 1, "stop body: {body}");
    assert_eq!(body["queued_resumed"], true, "stop body: {body}");

    wait_idle_with_empty_queue(&f).await;
    let seen = prompts(&f);
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0].contains("popped prompt"), "{seen:?}");

    f.state.graceful_shutdown().await;
}

#[tokio::test]
async fn user_stop_reports_a_prompt_popped_before_the_cancel() {
    let f = fixture("stop-queue-popped-user");
    pop_prompt_into_new_run(&f, "popped prompt");

    let res = user_stop(&f).await;
    assert!(res.ok);
    // Not in the queue any more, so only the transcript can report it.
    assert!(res.discarded_messages.is_none());

    wait_until("stopped run exits", || {
        !f.state.is_session_running(&f.session_id)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(prompts(&f).is_empty(), "{:?}", prompts(&f));
    assert!(
        f.state
            .store
            .list_pending_messages(&f.session_id)
            .unwrap()
            .is_empty()
    );
    assert!(
        notices(&f)
            .iter()
            .any(|n| n
                .contains("Stop discarded 1 queued message without running: \"popped prompt\"")),
        "{:?}",
        notices(&f)
    );

    f.state.graceful_shutdown().await;
}

#[tokio::test]
async fn tool_stop_of_a_turn_outliving_the_grace_window_runs_the_queue_when_it_exits() {
    let f = fixture("stop-queue-wedged");
    let hook = Arc::new(WedgeHook {
        started: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    });
    f.state
        .extensions
        .register_extension(Arc::new(WedgeExtension(hook.clone())))
        .unwrap();
    f.state.agy.set_cancel_grace(Duration::from_millis(50));

    f.state
        .send_or_queue_message(&f.session_id, WEDGE_PROMPT.to_string(), None, false)
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), hook.started.notified())
        .await
        .expect("turn reaches the wedged tool");
    for text in ["queued prompt one", "queued prompt two"] {
        f.state
            .store
            .enqueue_pending_message_with_mode(&f.session_id, &Message::user_text(text), false)
            .unwrap();
    }

    let body = space_sessions(&f, json!({ "action": "stop", "session_id": f.session_id })).await;
    assert_eq!(body["was_running"], true);
    assert_eq!(body["queued_messages"], 2, "stop body: {body}");
    assert_eq!(
        body["queued_resumed"], false,
        "the turn hasn't exited, so nothing could start: {body}"
    );
    assert!(f.state.is_session_running(&f.session_id));
    assert_eq!(
        f.state
            .store
            .list_pending_messages(&f.session_id)
            .unwrap()
            .len(),
        2,
        "the queue is kept"
    );

    // The turn finally exits and starts the queue itself, in order.
    hook.release.notify_one();
    wait_idle_with_empty_queue(&f).await;
    let seen = prompts(&f);
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert!(seen[0].contains(WEDGE_PROMPT));
    assert!(seen[1].contains("queued prompt one"), "{seen:?}");
    assert!(seen[2].contains("queued prompt two"), "{seen:?}");

    f.state.graceful_shutdown().await;
}

#[tokio::test]
async fn tool_stop_of_a_bot_session_requeues_its_wake_up_and_runs_the_user_prompt() {
    let f = fixture("stop-queue-bot");
    let state = f.state.clone();
    let mut bot = state
        .store
        .get_bot_by_session_id(&f.maintainer_session_id)
        .unwrap()
        .expect("maintainer bot");
    bot.target = Some(AgentTarget::native("approval-script", "script-1"));
    state.store.update_bot(&bot).unwrap();
    let sid = bot.session_id.clone();
    // Bot turns don't wait on approvals, so hold the turn in a wedged tool instead.
    let hook = Arc::new(WedgeHook {
        started: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    });
    state
        .extensions
        .register_extension(Arc::new(WedgeExtension(hook.clone())))
        .unwrap();

    state
        .send_or_queue_message(&sid, WEDGE_PROMPT.to_string(), None, false)
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), hook.started.notified())
        .await
        .expect("bot turn reaches the wedged tool");

    // A wake-up delivered while the bot is busy, queued behind the turn, plus a user prompt.
    let event = state
        .store
        .enqueue_bot_inbox_message(
            &bot.id,
            "test",
            "issue_assigned",
            InboxSeverity::Urgent,
            "Queued wake event",
            "handle me after the stop",
            "{}",
        )
        .unwrap()
        .expect("event enqueued");
    let mut wake = Message::user_text("queued wake prompt");
    wake.id = "wake-prompt-1".into();
    state
        .store
        .enqueue_pending_message_with_mode(&sid, &wake, true)
        .unwrap();
    state
        .store
        .begin_bot_inbox_delivery(&bot.id, &[event.id.clone()], &wake.id, Utc::now())
        .unwrap();
    state
        .store
        .enqueue_pending_message_with_mode(&sid, &Message::user_text("queued user prompt"), false)
        .unwrap();

    // Let the wedged turn go once the stop has cancelled it (well inside the grace window).
    let release = hook.release.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        release.notify_one();
    });
    let outcome = state.stop_session(&sid).await;
    assert!(outcome.was_running);
    assert_eq!(
        outcome.queued_messages, 1,
        "the wake-up isn't counted: {outcome:?}"
    );
    assert!(outcome.queued_resumed, "{outcome:?}");
    // The wake-up went back to the inbox instead of running.
    assert!(
        !state
            .store
            .pending_message_ids(&sid)
            .unwrap()
            .contains(&wake.id)
    );
    assert!(
        state
            .store
            .list_unnotified_bot_inbox_messages(&bot.id)
            .unwrap()
            .iter()
            .any(|m| m.id == event.id),
        "the wake-up's event is un-notified again"
    );

    wait_until("user prompt runs", || {
        !state.is_session_running(&sid)
            && prompts(&f).iter().any(|p| p.contains("queued user prompt"))
    })
    .await;
    assert!(
        !prompts(&f).iter().any(|p| p.contains("queued wake prompt")),
        "{:?}",
        prompts(&f)
    );

    state.graceful_shutdown().await;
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
