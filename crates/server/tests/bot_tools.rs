use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;
use ti_api::events::ServerEvent;
use ti_core::{
    ContentBlock, ModelRequest, QuestionBroker, Role, ThinkingLevel, ToolCall, ToolContext,
    ToolResult,
};
use ti_server::runtime::ServerState;
use ti_server::{ServerConfig, start_server};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", ti_core::new_id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tool_ctx(session_id: &str, working_dir: PathBuf) -> ToolContext {
    let (events, _) = broadcast::channel(16);
    ToolContext {
        session_id: session_id.to_string(),
        working_dir,
        cancel: CancellationToken::new(),
        question_broker: QuestionBroker::new(),
        events,
        subagent_executor: None,
    }
}

async fn call_tool(
    state: &ServerState,
    session_id: &str,
    working_dir: PathBuf,
    name: &str,
    arguments: serde_json::Value,
) -> ToolResult {
    let tool = state.extensions.tools.get(name).expect("tool registered");
    let call = ToolCall {
        id: format!("call-{name}"),
        name: name.to_string(),
        arguments,
        provider_meta: Default::default(),
    };
    tool.execute(&call, &tool_ctx(session_id, working_dir))
        .await
        .expect("tool executes")
}

async fn next_matching(
    rx: &mut broadcast::Receiver<ServerEvent>,
    pred: impl Fn(&ServerEvent) -> bool,
) -> ServerEvent {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Ok(ev) if pred(&ev) => return ev,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for server event")
}

#[tokio::test]
async fn headless_server_exposes_bot_tools_and_bridges_their_changes() {
    let data = TempDir::new("ti-srv-bot-tools");
    let project = TempDir::new("ti-srv-bot-tools-proj");
    let handle = start_server(ServerConfig::local_ephemeral(
        data.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");
    let state = handle.state.clone();

    let space = state.store.create_space("Alpha").expect("create space");
    let bot = state
        .store
        .ensure_space_bot(
            &space.id,
            "demo",
            "demo-1",
            ThinkingLevel::Medium,
            project.0.clone(),
        )
        .expect("create bot");

    // Hooks hand a bot session its space tools and the inbox, but not the Ti-only admin tools.
    let definitions = state.extensions.tools.definitions();
    for name in ["space_issues", "space_sessions", "bot_inbox", "ti_settings"] {
        assert!(
            definitions.iter().any(|d| d.name == name),
            "{name} not registered"
        );
    }
    let mut request = ModelRequest {
        model: "demo-1".into(),
        system_prompt: None,
        messages: vec![],
        tools: definitions,
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        provider_options: Default::default(),
    };
    for hook in state.extensions.hooks() {
        hook.before_model_request(&bot.session_id, &mut request)
            .await
            .expect("hook runs");
    }
    let visible: Vec<&str> = request.tools.iter().map(|t| t.name.as_str()).collect();
    for name in ["space_issues", "space_sessions", "bot_inbox"] {
        assert!(visible.contains(&name), "{name} hidden from bot: {visible:?}");
    }
    assert!(!visible.contains(&"ti_settings"), "admin tools leaked: {visible:?}");

    // A tool-driven change reaches SSE subscribers.
    let mut events = state.event_tx.subscribe();
    let res = call_tool(
        &state,
        &bot.session_id,
        project.0.clone(),
        "space_issues",
        json!({ "action": "create", "title": "From the bot" }),
    )
    .await;
    assert!(!res.is_error, "space_issues create failed: {res:?}");
    next_matching(&mut events, |ev| matches!(ev, ServerEvent::IssuesUpdated(_))).await;

    // Delegated prompts run on the server itself (no desktop app to pick them up).
    let res = call_tool(
        &state,
        &bot.session_id,
        project.0.clone(),
        "space_sessions",
        json!({
            "action": "create",
            "title": "Delegated",
            "provider_id": "demo",
            "model_id": "demo-1",
            "prompt": "do the thing",
        }),
    )
    .await;
    assert!(!res.is_error, "space_sessions create failed: {res:?}");
    next_matching(&mut events, |ev| matches!(ev, ServerEvent::SessionsUpdated(_))).await;
    let delegated = state
        .store
        .list_sessions_in_space(&space.id)
        .expect("list sessions")
        .into_iter()
        .find(|s| s.title == "Delegated")
        .expect("delegated session created");
    let received = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let messages = state.store.load_messages(&delegated.id).unwrap_or_default();
            let got = messages.iter().any(|m| {
                m.role == Role::User
                    && m.content.iter().any(
                        |b| matches!(b, ContentBlock::Text { text } if text == "do the thing"),
                    )
            });
            if got {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(received.is_ok(), "delegated prompt never reached the session");

    handle.shutdown().await.expect("shutdown");
}
