//! End-to-end server tests for Horsie root bot cross-space oversight and delegation (#HorsieDev/8).

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use horsie_core::{
    AgentTarget, ContentBlock, InboxSeverity, ModelCapabilities, ModelEventStream, ModelInfo,
    ModelProvider, ModelRequest, ModelStreamEvent, QuestionBroker, ROOT_SPACE_ID, Result,
    StopReason, ThinkingLevel, ToolCall, ToolContext,
};
use horsie_extensions::BUILTIN_TI_SESSION_ID;
use horsie_server::oversight::{
    DELEGATION_FAILED_EVENT_TYPE, DELEGATION_FINISHED_EVENT_TYPE, MAINTAINER_SOURCE,
    TI_DELEGATE_TOOL_NAME, TI_SPACES_OVERVIEW_TOOL_NAME,
};
use horsie_server::runtime::ServerState;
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

struct StaticReplyProvider {
    reply: String,
}

#[async_trait]
impl ModelProvider for StaticReplyProvider {
    fn id(&self) -> &str {
        "static-test"
    }

    fn name(&self) -> &str {
        "Static Test Provider"
    }

    fn models(&self) -> Vec<ModelInfo> {
        vec![ModelInfo {
            id: "static-1".to_string(),
            name: "Static 1".to_string(),
            provider_id: "static-test".to_string(),
            context_window: Some(32_000),
            capabilities: ModelCapabilities::default(),
        }]
    }

    async fn stream(
        &self,
        _request: ModelRequest,
        _cancel: CancellationToken,
    ) -> Result<ModelEventStream> {
        let events = vec![
            Ok(ModelStreamEvent::TextDelta(self.reply.clone())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ];
        Ok(futures::stream::iter(events).boxed())
    }
}

async fn call_tool(
    state: &Arc<ServerState>,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> Value {
    let tool = state.extensions.tools.get(tool_name).expect("tool registered");
    let call = ToolCall {
        id: format!("call-{}", horsie_core::new_id()),
        name: tool_name.to_string(),
        arguments,
        provider_meta: Default::default(),
    };
    let (events, _) = broadcast::channel(8);
    let ctx = ToolContext {
        session_id: session_id.to_string(),
        working_dir: state.data_dir.clone(),
        cancel: CancellationToken::new(),
        question_broker: QuestionBroker::new(),
        events,
        subagent_executor: None,
    };
    let res = tool.execute(&call, &ctx).await.expect("tool execute");
    let text: String = res
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!res.is_error, "expected ok tool result, got: {text}");
    serde_json::from_str(&text).expect("valid json")
}

async fn wait_for<F>(what: &str, timeout_secs: u64, mut cond: F)
where
    F: FnMut() -> bool,
{
    tokio::time::timeout(Duration::from_secs(timeout_secs), async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

#[tokio::test]
async fn delegated_task_wakes_maintainer_and_reports_outcome_to_ti_bot() {
    let dir = TempDir::new("ti-oversight-e2e-ok");
    let state = ServerState::initialize(dir.0.clone(), |_| Vec::new()).expect("init server");
    state.providers.register(Arc::new(StaticReplyProvider {
        reply: "On it — opened issue #1.".to_string(),
    }));

    // Keep Horsie root bot on digest-only for info so `delegation_finished` (Info) stays unread.
    let ti = state
        .store
        .ensure_space_bot(ROOT_SPACE_ID, ThinkingLevel::Off)
        .expect("Horsie root bot");
    state
        .store
        .update_bot_inbox_settings(
            &ti.id,
            Some(InboxSeverity::Urgent),
            Some(3600),
            None,
            None,
        )
        .unwrap();

    let space = state.store.create_space("Backend").unwrap();
    let mut maintainer = state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Off)
        .unwrap();
    maintainer.target = Some(AgentTarget::native("static-test", "static-1"));
    state.store.update_bot(&maintainer).unwrap();
    state
        .store
        .set_session_target(
            &maintainer.session_id,
            &AgentTarget::native("static-test", "static-1"),
        )
        .unwrap();

    let delegated = call_tool(
        &state,
        BUILTIN_TI_SESSION_ID,
        TI_DELEGATE_TOOL_NAME,
        json!({
            "space": "Backend",
            "title": "Run health check",
            "task": "Verify the backend builds and tests pass."
        }),
    )
    .await;
    let delegation_id = delegated["delegation_id"].as_str().unwrap().to_string();

    wait_for("delegation_finished in Horsie root bot inbox", 15, || {
        state
            .store
            .list_bot_inbox_messages(&ti.id, true, 20)
            .unwrap()
            .iter()
            .any(|m| {
                m.event_type == DELEGATION_FINISHED_EVENT_TYPE
                    && m.body.contains(&delegation_id)
            })
    })
    .await;

    let msg = state
        .store
        .list_bot_inbox_messages(&ti.id, true, 20)
        .unwrap()
        .into_iter()
        .find(|m| m.event_type == DELEGATION_FINISHED_EVENT_TYPE)
        .expect("delegation_finished message");
    assert_eq!(msg.source, MAINTAINER_SOURCE);
    assert_eq!(msg.severity, InboxSeverity::Info);
    assert!(msg.title.contains("[Backend]"));
    assert!(msg.body.contains("On it — opened issue #1."));

    state.graceful_shutdown().await;
}

#[tokio::test]
async fn failed_delegation_turn_reports_delegation_failed_to_ti_bot() {
    let dir = TempDir::new("ti-oversight-e2e-fail");
    let state = ServerState::initialize(dir.0.clone(), |_| Vec::new()).expect("init server");
    state.set_wake_retry_base(Duration::from_secs(60));

    let ti = state
        .store
        .ensure_space_bot(ROOT_SPACE_ID, ThinkingLevel::Off)
        .expect("Horsie root bot");
    // Mute `delegation_failed` for automatic wake-up so it stays unread for inspection,
    // while still being enqueued in the Horsie root bot's inbox.
    state
        .store
        .update_bot_inbox_settings(
            &ti.id,
            Some(InboxSeverity::Urgent),
            Some(3600),
            Some(vec![DELEGATION_FAILED_EVENT_TYPE.to_string()]),
            None,
        )
        .unwrap();

    let space = state.store.create_space("Broken").unwrap();
    let mut maintainer = state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Off)
        .unwrap();
    // Point at a missing provider so the maintainer's wake-up turn fails immediately.
    maintainer.target = Some(AgentTarget::native("missing-provider", "no-such-model"));
    state.store.update_bot(&maintainer).unwrap();
    state
        .store
        .set_session_target(
            &maintainer.session_id,
            &AgentTarget::native("missing-provider", "no-such-model"),
        )
        .unwrap();

    let delegated = call_tool(
        &state,
        BUILTIN_TI_SESSION_ID,
        TI_DELEGATE_TOOL_NAME,
        json!({
            "space": "Broken",
            "title": "Deploy",
            "task": "Deploy the broken service."
        }),
    )
    .await;
    let delegation_id = delegated["delegation_id"].as_str().unwrap().to_string();

    wait_for("delegation_failed in Horsie root bot inbox", 15, || {
        state
            .store
            .list_bot_inbox_messages(&ti.id, true, 20)
            .unwrap()
            .iter()
            .any(|m| {
                m.event_type == DELEGATION_FAILED_EVENT_TYPE && m.body.contains(&delegation_id)
            })
    })
    .await;

    let msg = state
        .store
        .list_bot_inbox_messages(&ti.id, true, 20)
        .unwrap()
        .into_iter()
        .find(|m| m.event_type == DELEGATION_FAILED_EVENT_TYPE)
        .expect("delegation_failed message");
    assert_eq!(msg.source, MAINTAINER_SOURCE);
    assert_eq!(msg.severity, InboxSeverity::Urgent);
    assert!(msg.title.contains("[Broken]"));

    state.graceful_shutdown().await;
}

#[tokio::test]
async fn ti_spaces_overview_reports_live_running_sessions_via_server_probe() {
    let dir = TempDir::new("ti-oversight-e2e-probe");
    let state = ServerState::initialize(dir.0.clone(), |_| Vec::new()).expect("init server");

    let space = state.store.create_space("Live").unwrap();
    let sess = state
        .store
        .create_session_in_space(&space.id, Some("Active build".into()), "demo", "demo-1")
        .unwrap();

    // Mark session as running in `active_runs`.
    state
        .active_runs
        .lock()
        .unwrap()
        .insert(sess.id.clone(), CancellationToken::new());

    let overview = call_tool(
        &state,
        BUILTIN_TI_SESSION_ID,
        TI_SPACES_OVERVIEW_TOOL_NAME,
        json!({ "space": "Live" }),
    )
    .await;
    let running = overview["spaces"][0]["sessions"]["running"]
        .as_array()
        .expect("running array from live probe");
    assert_eq!(running.len(), 1);
    assert_eq!(running[0]["id"], sess.id);

    state.active_runs.lock().unwrap().remove(&sess.id);
    let overview_after = call_tool(
        &state,
        BUILTIN_TI_SESSION_ID,
        TI_SPACES_OVERVIEW_TOOL_NAME,
        json!({ "space": "Live" }),
    )
    .await;
    assert!(
        overview_after["spaces"][0]["sessions"]["running"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    state.graceful_shutdown().await;
}

#[tokio::test]
async fn forwarded_urgent_event_waits_for_digest_instead_of_immediate_wakeup() {
    let dir = TempDir::new("ti-oversight-e2e-forward");
    let state = ServerState::initialize(dir.0.clone(), |_| Vec::new()).expect("init server");

    let mut ti = state
        .store
        .ensure_space_bot(ROOT_SPACE_ID, ThinkingLevel::Off)
        .expect("Horsie root bot");
    ti.target = Some(AgentTarget::native("demo", "demo-1"));
    state.store.update_bot(&ti).unwrap();
    state
        .store
        .set_session_target(&ti.session_id, &AgentTarget::native("demo", "demo-1"))
        .unwrap();
    state
        .store
        .update_bot_inbox_settings(&ti.id, Some(InboxSeverity::Urgent), Some(3600), None, None)
        .unwrap();

    let space = state.store.create_space("Worker").unwrap();
    let sess = state
        .store
        .create_session_in_space(&space.id, Some("Build".into()), "demo", "demo-1")
        .unwrap();

    let msg = horsie_server::bot_inbox_tool::enqueue_space_session_event(
        &state.store,
        &sess,
        "session_failed",
        InboxSeverity::Urgent,
        "Session failed: Build",
        "compile error",
        json!({}),
    );
    state.deliver_bot_inbox_event(msg);
    state.process_bot_inbox_wakeups(chrono::Utc::now());

    // Forwarded urgent event is in Horsie root bot's inbox, still unnotified (no immediate wake).
    let unnotified = state
        .store
        .list_unnotified_bot_inbox_messages(&ti.id)
        .unwrap();
    assert_eq!(unnotified.len(), 1);
    assert_eq!(unnotified[0].source, horsie_server::oversight::FORWARDED_SOURCE);
    assert!(!state.is_session_running(&ti.session_id));

    // Once the digest interval elapses, the Horsie root bot wakes and consumes it.
    state.process_bot_inbox_wakeups(chrono::Utc::now() + chrono::Duration::seconds(3601));
    wait_for("Horsie root bot digest wake-up to finish", 15, || {
        state
            .store
            .list_unnotified_bot_inbox_messages(&ti.id)
            .unwrap()
            .is_empty()
            && !state.is_session_running(&ti.session_id)
    })
    .await;

    state.graceful_shutdown().await;
}

#[tokio::test]
async fn paused_maintainer_still_emits_ti_bot_inbox_updated_on_forward() {
    let dir = TempDir::new("ti-oversight-paused-sse");
    let state = ServerState::initialize(dir.0.clone(), |_| Vec::new()).expect("init server");

    let ti = state
        .store
        .ensure_space_bot(ROOT_SPACE_ID, ThinkingLevel::Off)
        .expect("Horsie root bot");
    let space = state.store.create_space("Worker").unwrap();
    let maintainer = state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Off)
        .expect("worker maintainer");
    state
        .store
        .set_bot_paused(&maintainer.id, true, chrono::Utc::now())
        .unwrap();
    let sess = state
        .store
        .create_session_in_space(&space.id, Some("Build".into()), "demo", "demo-1")
        .unwrap();

    let mut rx = state.event_tx.subscribe();
    let enqueued = horsie_server::bot_inbox_tool::enqueue_space_session_event_with_forwarded(
        &state.store,
        &sess,
        "session_failed",
        InboxSeverity::Urgent,
        "Session failed: Build",
        "compile error",
        json!({}),
    );
    assert!(enqueued.maintainer.is_none());
    assert!(enqueued.forwarded.is_some());

    state.deliver_bot_inbox_event(enqueued.delivery_target());

    let mut saw_ti_update = false;
    let mut saw_maintainer_update = false;
    while let Ok(ev) = rx.try_recv() {
        if let horsie_api::events::ServerEvent::BotInboxUpdated(ev) = ev {
            if ev.bot_id == ti.id && ev.space_id == ROOT_SPACE_ID {
                saw_ti_update = true;
            }
            if ev.bot_id == maintainer.id {
                saw_maintainer_update = true;
            }
        }
    }
    assert!(saw_ti_update, "expected BotInboxUpdated SSE event for Horsie root bot");
    assert!(
        !saw_maintainer_update,
        "paused maintainer should not receive BotInboxUpdated"
    );

    state.graceful_shutdown().await;
}
