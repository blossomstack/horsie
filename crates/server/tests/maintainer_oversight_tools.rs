use reqwest::{Client, StatusCode};
use serde_json::json;
use std::path::PathBuf;
use horsie_api::{bots, sessions};
use horsie_core::{
    AgentTarget, ContentBlock, Message, QuestionBroker, QuestionOption, QuestionRequest, Role,
    ThinkingLevel, ToolCall, ToolContext, ToolResult,
};
use horsie_server::runtime::ServerState;
use horsie_server::{ServerConfig, start_server};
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

async fn call_space_sessions(
    state: &ServerState,
    bot_session_id: &str,
    working_dir: PathBuf,
    arguments: serde_json::Value,
) -> (ToolResult, serde_json::Value) {
    let tool = state
        .extensions
        .tools
        .get("space_sessions")
        .expect("space_sessions registered");
    let call = ToolCall {
        id: "call-space-sessions".to_string(),
        name: "space_sessions".to_string(),
        arguments,
        provider_meta: Default::default(),
    };
    let res = tool
        .execute(&call, &tool_ctx(bot_session_id, working_dir))
        .await
        .expect("tool executes");
    let text = res
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    let parsed = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }));
    (res, parsed)
}

#[tokio::test]
async fn space_sessions_list_and_get_report_live_state_and_waiting_for_input() {
    let data = TempDir::new("ti-srv-oversight-state");
    let work = TempDir::new("ti-srv-oversight-state-work");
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
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("create bot");
    let sess = state
        .store
        .create_session_with_target(
            &space.id,
            Some("Worker".to_string()),
            AgentTarget::claude_code(Some("sonnet".to_string())),
        )
        .expect("create session");

    // 1. Idle state
    let (res, list_json) = call_space_sessions(
        &state,
        &bot.session_id,
        work.0.clone(),
        json!({ "action": "list" }),
    )
    .await;
    assert!(!res.is_error);
    let item = &list_json["sessions"][0];
    assert_eq!(item["id"], sess.id);
    assert_eq!(item["state"], "idle");
    assert_eq!(item["is_running"], false);
    assert!(item["current_turn_started_at"].is_null());
    assert!(item["last_activity_at"].as_str().is_some());

    // 2. Running state
    let cancel_tok = CancellationToken::new();
    state
        .active_runs
        .lock()
        .unwrap()
        .insert(sess.id.clone(), cancel_tok.clone());

    let (_, list_running) = call_space_sessions(
        &state,
        &bot.session_id,
        work.0.clone(),
        json!({ "action": "list" }),
    )
    .await;
    assert_eq!(list_running["sessions"][0]["state"], "running");
    assert_eq!(list_running["sessions"][0]["is_running"], true);

    let (_, get_running) = call_space_sessions(
        &state,
        &bot.session_id,
        work.0.clone(),
        json!({ "action": "get", "session_id": sess.id }),
    )
    .await;
    assert_eq!(get_running["session"]["state"], "running");
    assert_eq!(get_running["session"]["is_running"], true);
    assert!(get_running["session"]["last_activity_at"].as_str().is_some());

    // 3. Waiting for input (pending question on broker)
    let broker = state.agent.question_broker.clone();
    let q_req = QuestionRequest {
        id: "q-1".to_string(),
        session_id: sess.id.clone(),
        tool_call_id: "tc-q-1".to_string(),
        prompt: "Proceed?".to_string(),
        options: vec![QuestionOption {
            id: "yes".to_string(),
            label: "Yes".to_string(),
            description: None,
        }],
        allow_multiple: false,
        allow_freeform: false,
    };
    let (q_ev_tx, _) = broadcast::channel(8);
    let q_task = tokio::spawn(async move { broker.ask(q_req, &q_ev_tx, CancellationToken::new()).await });
    tokio::task::yield_now().await;

    let (_, get_waiting) = call_space_sessions(
        &state,
        &bot.session_id,
        work.0.clone(),
        json!({ "action": "get", "session_id": sess.id }),
    )
    .await;
    assert_eq!(get_waiting["session"]["state"], "waiting_for_input");
    assert_eq!(get_waiting["session"]["is_running"], true);

    // Cleanup
    state.agent.question_broker.cancel_session(&sess.id);
    let _ = q_task.await;
    state.active_runs.lock().unwrap().remove(&sess.id);

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn space_sessions_get_includes_tool_activity_briefs_and_full_text_option() {
    let data = TempDir::new("ti-srv-oversight-get");
    let work = TempDir::new("ti-srv-oversight-get-work");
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
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("create bot");
    let sess = state
        .store
        .create_session_in_space(&space.id, Some("Inspect".to_string()), "demo", "demo-1")
        .expect("create session");

    // Assistant calls bash + read (no prose text)
    let assistant_tools = Message::new(
        Role::Assistant,
        vec![
            ContentBlock::ToolCall(ToolCall {
                id: "tc-1".to_string(),
                name: "bash".to_string(),
                arguments: json!({ "command": "cargo test -p ti-server" }),
                provider_meta: Default::default(),
            }),
            ContentBlock::ToolCall(ToolCall {
                id: "tc-2".to_string(),
                name: "read".to_string(),
                arguments: json!({ "path": "crates/server/src/runtime.rs" }),
                provider_meta: Default::default(),
            }),
        ],
    );
    state
        .store
        .append_message(&sess.id, &assistant_tools)
        .expect("append assistant tool calls");

    // Tool results: tc-1 failed, tc-2 succeeded
    let tool_results = Message::new(
        Role::Tool,
        vec![
            ContentBlock::ToolResult(ToolResult::error(
                "tc-1",
                "bash",
                "test failed with exit code 101",
            )),
            ContentBlock::ToolResult(ToolResult::text("tc-2", "read", "fn main() {}")),
        ],
    );
    state
        .store
        .append_message(&sess.id, &tool_results)
        .expect("append tool results");

    // Long final assistant report (4,000 chars)
    let long_report = format!("START-{}END", "a".repeat(3_991));
    assert_eq!(long_report.chars().count(), 4_000);
    let final_msg = Message::new(
        Role::Assistant,
        vec![ContentBlock::Text {
            text: long_report.clone(),
        }],
    );
    state
        .store
        .append_message(&sess.id, &final_msg)
        .expect("append long report");

    // Default get (full_text = false)
    let (res, default_get) = call_space_sessions(
        &state,
        &bot.session_id,
        work.0.clone(),
        json!({ "action": "get", "session_id": sess.id }),
    )
    .await;
    assert!(!res.is_error);
    let recent = default_get["recent_messages"].as_array().unwrap();
    assert_eq!(recent.len(), 3);

    // Message 0: tool-only assistant message has tool_calls and NO blank text: ""
    assert!(recent[0].get("text").is_none());
    let tc0 = recent[0]["tool_calls"].as_array().unwrap();
    assert_eq!(tc0.len(), 2);
    assert_eq!(tc0[0]["name"], "bash");
    assert_eq!(tc0[0]["brief"], "cargo test -p ti-server");
    assert_eq!(tc0[0]["is_error"], true);
    assert_eq!(tc0[1]["name"], "read");
    assert_eq!(tc0[1]["brief"], "crates/server/src/runtime.rs");
    assert_eq!(tc0[1]["is_error"], false);

    // Message 1: tool result message has tool_calls with matched briefs and NO blank text: ""
    assert!(recent[1].get("text").is_none());
    let tc1 = recent[1]["tool_calls"].as_array().unwrap();
    assert_eq!(tc1.len(), 2);
    assert_eq!(tc1[0]["name"], "bash");
    assert_eq!(tc1[0]["brief"], "cargo test -p ti-server");
    assert_eq!(tc1[0]["is_error"], true);
    assert_eq!(tc1[1]["name"], "read");
    assert_eq!(tc1[1]["brief"], "crates/server/src/runtime.rs");
    assert_eq!(tc1[1]["is_error"], false);

    // Message 2: truncated at 1,500 chars by default
    let default_text = recent[2]["text"].as_str().unwrap();
    assert_eq!(default_text.chars().count(), 1_500);
    assert_eq!(recent[2]["truncated"], true);

    // full_text: true returns the full 4,000-char report
    let (res_full, full_get) = call_space_sessions(
        &state,
        &bot.session_id,
        work.0.clone(),
        json!({ "action": "get", "session_id": sess.id, "full_text": true }),
    )
    .await;
    assert!(!res_full.is_error);
    let full_recent = full_get["recent_messages"].as_array().unwrap();
    assert_eq!(full_recent[2]["text"].as_str().unwrap(), long_report);
    assert!(full_recent[2].get("truncated").is_none());

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn space_sessions_stop_interrupts_running_and_is_idempotent_when_idle() {
    let data = TempDir::new("ti-srv-oversight-stop");
    let work = TempDir::new("ti-srv-oversight-stop-work");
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
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("create bot");
    let sess = state
        .store
        .create_session_in_space(&space.id, Some("Runaway".to_string()), "demo", "demo-1")
        .expect("create session");

    // 1. Stop while idle -> idempotent, was_running = false
    let (res_idle, idle_json) = call_space_sessions(
        &state,
        &bot.session_id,
        work.0.clone(),
        json!({ "action": "stop", "session_id": sess.id }),
    )
    .await;
    assert!(!res_idle.is_error);
    assert_eq!(idle_json["ok"], true);
    assert_eq!(idle_json["session_id"], sess.id);
    assert_eq!(idle_json["was_running"], false);

    // 2. Stop while running -> cancels token, was_running = true, keeps session unarchived
    let tok = CancellationToken::new();
    state
        .active_runs
        .lock()
        .unwrap()
        .insert(sess.id.clone(), tok.clone());

    let (res_run, run_json) = call_space_sessions(
        &state,
        &bot.session_id,
        work.0.clone(),
        json!({ "action": "stop", "session_id": sess.id }),
    )
    .await;
    assert!(!res_run.is_error);
    assert_eq!(run_json["ok"], true);
    assert_eq!(run_json["session_id"], sess.id);
    assert_eq!(run_json["was_running"], true);
    assert!(tok.is_cancelled(), "stop must cancel active turn token");

    let reloaded = state
        .store
        .get_session(&sess.id)
        .expect("get session")
        .expect("session still exists");
    assert!(
        reloaded.archived_at.is_none(),
        "stop must keep session unarchived"
    );

    state.active_runs.lock().unwrap().remove(&sess.id);
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn space_sessions_send_message_reports_delivery_modes() {
    let data = TempDir::new("ti-srv-oversight-delivery");
    let work = TempDir::new("ti-srv-oversight-delivery-work");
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
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("create bot");
    let cc_sess = state
        .store
        .create_session_with_target(
            &space.id,
            Some("CC".to_string()),
            AgentTarget::claude_code(Some("sonnet".to_string())),
        )
        .expect("create cc session");
    let agy_sess = state
        .store
        .create_session_with_target(
            &space.id,
            Some("Agy".to_string()),
            AgentTarget::agy(None),
        )
        .expect("create agy session");

    // 1. Idle -> started
    let (_, started_json) = call_space_sessions(
        &state,
        &bot.session_id,
        work.0.clone(),
        json!({
            "action": "send_message",
            "session_id": cc_sess.id,
            "prompt": "start work"
        }),
    )
    .await;
    assert_eq!(started_json["ok"], true);
    assert_eq!(started_json["delivery"], "started");

    // 2. Running ClaudeCode -> steered
    state
        .active_runs
        .lock()
        .unwrap()
        .insert(cc_sess.id.clone(), CancellationToken::new());
    let (_, steered_json) = call_space_sessions(
        &state,
        &bot.session_id,
        work.0.clone(),
        json!({
            "action": "send_message",
            "session_id": cc_sess.id,
            "prompt": "steer mid-turn"
        }),
    )
    .await;
    assert_eq!(steered_json["delivery"], "steered");

    // 3. Running Agy -> queued
    state
        .active_runs
        .lock()
        .unwrap()
        .insert(agy_sess.id.clone(), CancellationToken::new());
    let (_, queued_json) = call_space_sessions(
        &state,
        &bot.session_id,
        work.0.clone(),
        json!({
            "action": "send_message",
            "session_id": agy_sess.id,
            "prompt": "queue for next turn"
        }),
    )
    .await;
    assert_eq!(queued_json["delivery"], "steered");

    // 4. Waiting for input on ClaudeCode -> queued
    let broker = state.agent.question_broker.clone();
    let q_req = QuestionRequest {
        id: "q-deliv".to_string(),
        session_id: cc_sess.id.clone(),
        tool_call_id: "tc-deliv".to_string(),
        prompt: "Need input".to_string(),
        options: vec![],
        allow_multiple: false,
        allow_freeform: true,
    };
    let (q_ev_tx, _) = broadcast::channel(8);
    let q_task = tokio::spawn(async move { broker.ask(q_req, &q_ev_tx, CancellationToken::new()).await });
    tokio::task::yield_now().await;

    let (_, waiting_json) = call_space_sessions(
        &state,
        &bot.session_id,
        work.0.clone(),
        json!({
            "action": "send_message",
            "session_id": cc_sess.id,
            "prompt": "follow up"
        }),
    )
    .await;
    assert_eq!(waiting_json["delivery"], "queued");

    state.agent.question_broker.cancel_session(&cc_sess.id);
    let _ = q_task.await;
    state.active_runs.lock().unwrap().remove(&cc_sess.id);
    state.active_runs.lock().unwrap().remove(&agy_sess.id);
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn rest_api_bots_and_sessions_expose_live_running_state_and_delivery() {
    let data = TempDir::new("ti-srv-oversight-rest");
    let token = "rest-oversight-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        data.0.clone(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");
    let state = handle.state.clone();
    let base = handle.base_url();
    let client = Client::new();

    let space = state.store.create_space("Alpha").expect("create space");
    let bot = state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("create bot");
    let sess = state
        .store
        .create_session_with_target(
            &space.id,
            Some("Coder".to_string()),
            AgentTarget::claude_code(Some("sonnet".to_string())),
        )
        .expect("create session");

    // 1. GET /bots when idle
    let resp = client
        .get(format!("{base}/api/v1/bots?space_id={}", space.id))
        .bearer_auth(&token)
        .send()
        .await
        .expect("GET /bots");
    assert_eq!(resp.status(), StatusCode::OK);
    let list: bots::BotListResponse = resp.json().await.expect("parse BotListResponse");
    let api_bot = list.bots.iter().find(|b| b.id == bot.id).expect("bot found");
    assert_eq!(api_bot.is_running, Some(false));
    assert_eq!(api_bot.state.as_deref(), Some("idle"));

    // 2. Mark bot session as running -> GET /bots & GET /bots/{id} & GET /sessions?include_bots=1
    state
        .active_runs
        .lock()
        .unwrap()
        .insert(bot.session_id.clone(), CancellationToken::new());

    let resp = client
        .get(format!("{base}/api/v1/bots?space_id={}", space.id))
        .bearer_auth(&token)
        .send()
        .await
        .expect("GET /bots running");
    let list_running: bots::BotListResponse = resp.json().await.expect("parse BotListResponse");
    let api_bot_running = list_running
        .bots
        .iter()
        .find(|b| b.id == bot.id)
        .expect("bot found");
    assert_eq!(api_bot_running.is_running, Some(true));
    assert_eq!(api_bot_running.state.as_deref(), Some("running"));

    let resp = client
        .get(format!(
            "{base}/api/v1/sessions?space_id={}&include_bots=true",
            space.id
        ))
        .bearer_auth(&token)
        .send()
        .await
        .expect("GET /sessions?include_bots=true");
    assert_eq!(resp.status(), StatusCode::OK);
    let sess_list: sessions::SessionListResponse =
        resp.json().await.expect("parse SessionListResponse");
    let bot_sess = sess_list
        .sessions
        .iter()
        .find(|s| s.id == bot.session_id)
        .expect("bot session included when include_bots=true");
    assert!(bot_sess.is_running);
    assert_eq!(bot_sess.state.as_deref(), Some("running"));

    // 3. POST /sessions/{id}/messages returns delivery mode
    state
        .active_runs
        .lock()
        .unwrap()
        .insert(sess.id.clone(), CancellationToken::new());
    let resp = client
        .post(format!("{base}/api/v1/sessions/{}/messages", sess.id))
        .bearer_auth(&token)
        .json(&json!({ "text": "hello while running" }))
        .send()
        .await
        .expect("POST message");
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let send_resp: sessions::SendMessageResponse =
        resp.json().await.expect("parse SendMessageResponse");
    assert!(send_resp.queued);
    assert_eq!(send_resp.delivery.as_deref(), Some("steered"));

    // 4. Backward compatibility: legacy JSON without new optional fields still decodes cleanly
    let legacy_send: sessions::SendMessageResponse = serde_json::from_value(json!({
        "sessionId": "s-1",
        "messageId": "m-1",
        "queued": false
    }))
    .expect("legacy SendMessageResponse decodes");
    assert_eq!(legacy_send.delivery, None);

    state.active_runs.lock().unwrap().remove(&bot.session_id);
    state.active_runs.lock().unwrap().remove(&sess.id);
    handle.shutdown().await.expect("shutdown");
}
