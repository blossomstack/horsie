use reqwest::Client;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;
use horsie_api::events::ServerEvent;
use horsie_core::{HookAction, InboxSeverity, ModelRequest, QuestionBroker, ThinkingLevel, ToolCall, ToolContext};
use horsie_extensions::{
    BUILTIN_TI_SESSION_ID, MAX_INTER_SPACE_HOPS, MAX_INTER_SPACE_PAIR_HOPS, ROOT_SPACE_ID,
    prepare_bridge_context,
};
use horsie_server::bot_inbox_tool::{BotInboxWakeupMode, claim_bot_inbox_wakeup};
use horsie_server::inter_space_tool::{
    SPACE_MESSAGE_EVENT_TYPE, SPACE_MESSAGE_LOOP_ALERT_EVENT_TYPE, SPACE_MESSAGE_TOOL_NAME,
};
use horsie_server::oversight::{
    DELEGATION_FINISHED_EVENT_TYPE, ESCALATE_TOOL_NAME, ESCALATION_EVENT_TYPE,
    MAINTAINER_REPORT_EVENT_TYPE, MAINTAINER_SOURCE, TI_DELEGATE_TOOL_NAME,
};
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

fn call_tool(name: &str, args: Value) -> ToolCall {
    ToolCall {
        id: horsie_core::new_id(),
        name: name.to_string(),
        arguments: args,
        provider_meta: Default::default(),
    }
}

fn result_text(res: &horsie_core::ToolResult) -> String {
    res.content
        .iter()
        .filter_map(|b| match b {
            horsie_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_ctx(session_id: &str) -> ToolContext {
    let (events, _) = broadcast::channel(32);
    ToolContext {
        session_id: session_id.to_string(),
        working_dir: std::env::temp_dir(),
        cancel: CancellationToken::new(),
        question_broker: QuestionBroker::new(),
        events,
        subagent_executor: None,
    }
}

#[cfg(unix)] // Unix-only: drives gate hooks through /bin/sh and needs the sqlite3 CLI (#HorsieDev/211)
#[tokio::test]
async fn space_message_gate_matrix_loop_guard_and_comms_feed() {
    let dir = TempDir::new("ti-inter-space-comms");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    let state = handle.state.clone();
    let store = state.store.clone();
    let mut sse_rx = state.event_tx.subscribe();

    // Ensure the built-in Horsie root bot exists so loop-guard alerts and escalations route to it.
    let _ti_bot = store
        .ensure_builtin_ti_bot(ThinkingLevel::Medium)
        .expect("ensure Horsie root bot");

    // Create three spaces with maintainer bots.
    let space_a = store.create_space("Alpha").expect("create space A");
    let bot_a = store
        .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
        .expect("bot A");

    let space_b = store.create_space("Beta").expect("create space B");
    let bot_b = store
        .ensure_space_bot(&space_b.id, ThinkingLevel::Medium)
        .expect("bot B");

    let space_c = store.create_space("Gamma").expect("create space C");
    let _bot_c = store
        .ensure_space_bot(&space_c.id, ThinkingLevel::Medium)
        .expect("bot C");

    // Coding session inside space A (must be blocked).
    let coding_session = store
        .create_session_in_space(&space_a.id, Some("coding".into()), "anthropic", "claude-sonnet-4-5")
        .expect("coding session");

    // Legacy non-maintainer bot inside space A (inserted directly into SQLite to simulate
    // a pre-single-maintainer DB with a second bot in the same space; must be blocked).
    let legacy_bot_id = "legacy-helper-bot";
    let legacy_bot_session_id = "bot-legacy-helper-bot";
    {
        let now = chrono::Utc::now().to_rfc3339();
        let legacy_dir = dir.0.join("bots").join(legacy_bot_id);
        let sql = format!(
            "INSERT INTO bots (id, space_id, name, icon, session_id, bot_dir, paused, created_at, updated_at) \
             VALUES ('{legacy_bot_id}', '{}', 'Legacy Helper', '🤖', '{legacy_bot_session_id}', '{}', 0, '{now}', '{now}');",
            space_a.id,
            legacy_dir.display()
        );
        let status = std::process::Command::new("sqlite3")
            .arg(horsie_core::resolve_db_path(&dir.0))
            .arg(sql)
            .status()
            .expect("run sqlite3");
        assert!(status.success(), "sqlite3 insert failed");
    }

    // Orphan session ID not attached to any space or bot (must be blocked).
    let orphan_session_id = "orphan-session-xyz";

    let tools = state.agent.extensions.tools.clone();
    let hooks = state.agent.extensions.hooks();
    let space_msg_tool = tools
        .get(SPACE_MESSAGE_TOOL_NAME)
        .expect("space_message tool must be registered");

    // ------------------------------------------------------------------------
    // 1. End-to-end gate matrix: TiAdminToolGateHook + SpaceBotGateHook + prepare_bridge_context
    // ------------------------------------------------------------------------
    let all_defs = tools.definitions();

    for (label, sid, expected_allowed) in [
        ("Horsie root bot", BUILTIN_TI_SESSION_ID, true),
        ("Space A Maintainer", bot_a.session_id.as_str(), true),
        ("Space B Maintainer", bot_b.session_id.as_str(), true),
        ("Coding session", coding_session.id.as_str(), false),
        ("Legacy non-maintainer bot", legacy_bot_session_id, false),
        ("Orphan session", orphan_session_id, false),
    ] {
        // Model request visibility check via all registered hooks.
        let mut req = ModelRequest {
            model: "test".into(),
            system_prompt: None,
            messages: vec![],
            tools: all_defs.clone(),
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            provider_options: Default::default(),
        };
        for hook in hooks.iter() {
            let _ = hook
                .before_model_request(sid, &mut req)
                .await
                .expect("before_model_request");
        }
        let visible = req.tools.iter().any(|t| t.name == SPACE_MESSAGE_TOOL_NAME);
        assert_eq!(
            visible, expected_allowed,
            "{label}: space_message visibility mismatch"
        );

        // Pre-tool hook gate check.
        let mut call = call_tool(SPACE_MESSAGE_TOOL_NAME, json!({ "action": "list_spaces" }));
        let mut blocked = false;
        for hook in hooks.iter() {
            if let HookAction::Block(_) = hook
                .before_tool_call(sid, &mut call)
                .await
                .expect("before_tool_call")
            {
                blocked = true;
                break;
            }
        }
        assert_eq!(
            !blocked, expected_allowed,
            "{label}: before_tool_call allow mismatch"
        );

        // Bridge context visibility check.
        let bridge = prepare_bridge_context(
            &state.agent.extensions,
            sid,
            None,
            None,
        )
        .await
        .expect("prepare_bridge_context");
        let bridge_visible = bridge
            .bridge_tools
            .iter()
            .any(|t| t.definition().name == SPACE_MESSAGE_TOOL_NAME);
        assert_eq!(
            bridge_visible, expected_allowed,
            "{label}: prepare_bridge_context visibility mismatch"
        );

        // Execute-time guard check.
        let exec_res = space_msg_tool
            .execute(
                &call_tool(SPACE_MESSAGE_TOOL_NAME, json!({ "action": "list_spaces" })),
                &tool_ctx(sid),
            )
            .await
            .expect("execute");
        assert_eq!(
            !exec_res.is_error,
            expected_allowed,
            "{label}: execute-time guard mismatch: {}",
            result_text(&exec_res)
        );
    }

    // ------------------------------------------------------------------------
    // 2. list_spaces, send (including self-send rejection), and list_thread isolation
    // ------------------------------------------------------------------------
    let self_send = space_msg_tool
        .execute(
            &call_tool(
                SPACE_MESSAGE_TOOL_NAME,
                json!({
                    "action": "send",
                    "to_space_id": space_a.id,
                    "kind": "info",
                    "body": "talking to myself"
                }),
            ),
            &tool_ctx(&bot_a.session_id),
        )
        .await
        .expect("self send");
    assert!(self_send.is_error, "sending to own space must fail");

    let send_res = space_msg_tool
        .execute(
            &call_tool(
                SPACE_MESSAGE_TOOL_NAME,
                json!({
                    "action": "send",
                    "to_space_name": "beta",
                    "kind": "request",
                    "subject": "API schema sync",
                    "body": "Please confirm v2 fields."
                }),
            ),
            &tool_ctx(&bot_a.session_id),
        )
        .await
        .expect("send A->B");
    assert!(!send_res.is_error, "send failed: {}", result_text(&send_res));
    let send_json: Value = serde_json::from_str(&result_text(&send_res)).expect("json");
    let thread_id = send_json["thread_id"].as_str().expect("thread_id").to_string();
    assert_eq!(send_json["hop_count"], 1);
    assert_eq!(send_json["to_space_id"], space_b.id);

    // SSE event emitted for A->B message.
    let _ev = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::InterSpaceMessageCreated(e) if e.message.thread_id == thread_id)
    })
    .await;

    // Target maintainer B received structured inbox event.
    let b_inbox = store
        .list_bot_inbox_messages(&bot_b.id, false, 10)
        .expect("B inbox");
    assert!(
        b_inbox.iter().any(|m| m.event_type == SPACE_MESSAGE_EVENT_TYPE),
        "expected space_message event in Space B maintainer inbox"
    );

    // Unrelated Space C cannot inject itself into A<->B's thread via send.
    let c_inject = space_msg_tool
        .execute(
            &call_tool(
                SPACE_MESSAGE_TOOL_NAME,
                json!({
                    "action": "send",
                    "to_space_id": space_a.id,
                    "thread_id": thread_id,
                    "kind": "reply",
                    "body": "Trying to hijack A<->B thread"
                }),
            ),
            &tool_ctx(&_bot_c.session_id),
        )
        .await
        .expect("C inject send");
    assert!(
        c_inject.is_error,
        "unrelated Space C must be denied sending into A<->B thread"
    );

    // Unrelated Space C cannot read thread A<->B.
    let c_read = space_msg_tool
        .execute(
            &call_tool(
                SPACE_MESSAGE_TOOL_NAME,
                json!({
                    "action": "list_thread",
                    "thread_id": thread_id,
                }),
            ),
            &tool_ctx(&_bot_c.session_id),
        )
        .await
        .expect("C list_thread");
    assert!(c_read.is_error, "unrelated Space C must be denied list_thread");

    // Participant B and Horsie root bot can read the thread.
    let b_read = space_msg_tool
        .execute(
            &call_tool(
                SPACE_MESSAGE_TOOL_NAME,
                json!({
                    "action": "list_thread",
                    "thread_id": thread_id,
                }),
            ),
            &tool_ctx(&bot_b.session_id),
        )
        .await
        .expect("B list_thread");
    assert!(!b_read.is_error, "participant B must read thread");

    let ti_read = space_msg_tool
        .execute(
            &call_tool(
                SPACE_MESSAGE_TOOL_NAME,
                json!({
                    "action": "list_thread",
                    "thread_id": thread_id,
                }),
            ),
            &tool_ctx(BUILTIN_TI_SESSION_ID),
        )
        .await
        .expect("Ti list_thread");
    assert!(!ti_read.is_error, "Horsie root bot must read any thread");

    // ------------------------------------------------------------------------
    // 3. Loop guard: hops 2..=10 succeed; 11th hop is blocked and alerts Horsie root bot
    // ------------------------------------------------------------------------
    for hop in 2..=MAX_INTER_SPACE_HOPS {
        let sender = if hop % 2 == 0 {
            &bot_b.session_id
        } else {
            &bot_a.session_id
        };
        let to_id = if hop % 2 == 0 {
            &space_a.id
        } else {
            &space_b.id
        };
        let res = space_msg_tool
            .execute(
                &call_tool(
                    SPACE_MESSAGE_TOOL_NAME,
                    json!({
                        "action": "send",
                        "to_space_id": to_id,
                        "thread_id": thread_id,
                        "kind": "reply",
                        "body": format!("Reply hop {hop}")
                    }),
                ),
                &tool_ctx(sender),
            )
            .await
            .expect("reply");
        assert!(!res.is_error, "hop {hop} should succeed: {}", result_text(&res));
        let payload: Value = serde_json::from_str(&result_text(&res)).expect("json");
        assert_eq!(payload["hop_count"], hop as i64);
    }

    // 11th hop must be refused AND notify Horsie root bot with warning severity.
    let blocked_hop = space_msg_tool
        .execute(
            &call_tool(
                SPACE_MESSAGE_TOOL_NAME,
                json!({
                    "action": "send",
                    "to_space_id": space_b.id,
                    "thread_id": thread_id,
                    "kind": "reply",
                    "body": "One hop too many"
                }),
            ),
            &tool_ctx(&bot_a.session_id),
        )
        .await
        .expect("11th hop");
    assert!(blocked_hop.is_error, "11th hop must be blocked by loop guard");

    let ti_bot = store
        .get_space_bot(ROOT_SPACE_ID)
        .expect("get Horsie root bot")
        .expect("Horsie root bot exists");
    let ti_inbox = store
        .list_bot_inbox_messages(&ti_bot.id, false, 20)
        .expect("Ti inbox");
    assert!(
        ti_inbox.iter().any(|m| {
            m.event_type == SPACE_MESSAGE_LOOP_ALERT_EVENT_TYPE
                && m.severity == InboxSeverity::Warning
        }),
        "expected warning loop-guard alert in Horsie root bot inbox"
    );

    // ------------------------------------------------------------------------
    // 4. ti_delegate and escalate_to_horsie auto-log into GET /api/v1/comms/messages
    // ------------------------------------------------------------------------
    let delegate_tool = tools
        .get(TI_DELEGATE_TOOL_NAME)
        .expect("ti_delegate tool");
    let delegate_res = delegate_tool
        .execute(
            &call_tool(
                TI_DELEGATE_TOOL_NAME,
                json!({
                    "space": space_a.name,
                    "title": "Audit comms",
                    "task": "Verify inter-space feed logging."
                }),
            ),
            &tool_ctx(BUILTIN_TI_SESSION_ID),
        )
        .await
        .expect("ti_delegate");
    assert!(!delegate_res.is_error, "ti_delegate failed: {}", result_text(&delegate_res));
    let delegate_json: Value = serde_json::from_str(&result_text(&delegate_res)).expect("json");
    let delegation_id = delegate_json["delegation_id"]
        .as_str()
        .expect("delegation_id")
        .to_string();

    let escalate_tool = tools
        .get(ESCALATE_TOOL_NAME)
        .expect("escalate_to_horsie tool");
    let report_res = escalate_tool
        .execute(
            &call_tool(
                ESCALATE_TOOL_NAME,
                json!({
                    "kind": "report",
                    "summary": "Audit complete",
                    "delegation_id": delegation_id,
                }),
            ),
            &tool_ctx(&bot_a.session_id),
        )
        .await
        .expect("escalate report");
    assert!(!report_res.is_error, "escalate failed: {}", result_text(&report_res));

    let esc_res = escalate_tool
        .execute(
            &call_tool(
                ESCALATE_TOOL_NAME,
                json!({
                    "kind": "blocked",
                    "summary": "Waiting on Beta review",
                }),
            ),
            &tool_ctx(&bot_a.session_id),
        )
        .await
        .expect("escalate blocked");
    assert!(!esc_res.is_error, "escalate blocked failed: {}", result_text(&esc_res));

    // Verify via raw HTTP GET /api/v1/comms/messages.
    let http = Client::new();
    let resp = http
        .get(format!("{}/api/v1/comms/messages", handle.base_url()))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("GET /api/v1/comms/messages");
    assert!(resp.status().is_success());
    let body: Value = resp.json().await.expect("json");
    let msgs = body["messages"].as_array().expect("messages array");
    assert!(msgs.iter().any(|m| {
        m["kind"] == "Delegation"
            && m["threadId"] == delegation_id
            && m["toSpaceName"] == "Alpha"
    }));
    assert!(msgs.iter().any(|m| {
        m["kind"] == "Report"
            && m["threadId"] == delegation_id
            && m["fromSpaceName"] == "Alpha"
    }));
    assert!(msgs.iter().any(|m| {
        m["kind"] == "Escalation"
            && m["fromSpaceName"] == "Alpha"
    }));

    // Verify GET /api/v1/comms/messages with thread_id filter returns chronological delegation + report.
    let thread_resp = http
        .get(format!(
            "{}/api/v1/comms/messages?thread_id={delegation_id}",
            handle.base_url()
        ))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("GET thread comms messages");
    assert!(thread_resp.status().is_success());
    let thread_body: Value = thread_resp.json().await.expect("json");
    let del_thread = thread_body["messages"].as_array().expect("messages array");
    assert_eq!(del_thread.len(), 2);
    assert_eq!(del_thread[0]["threadId"], delegation_id);
    assert_eq!(del_thread[0]["kind"], "Delegation");
    assert_eq!(del_thread[1]["threadId"], delegation_id);
    assert_eq!(del_thread[1]["kind"], "Report");

    // ------------------------------------------------------------------------
    // 5. Space C cannot forge Space A's delegation_id via escalate_to_horsie
    // ------------------------------------------------------------------------
    let c_forge_delegation = escalate_tool
        .execute(
            &call_tool(
                ESCALATE_TOOL_NAME,
                json!({
                    "kind": "report",
                    "summary": "Forged report on Alpha delegation",
                    "delegation_id": delegation_id,
                }),
            ),
            &tool_ctx(&_bot_c.session_id),
        )
        .await
        .expect("C forge delegation");
    assert!(
        c_forge_delegation.is_error,
        "unrelated Space C must be rejected when forging Space A's delegation_id"
    );
    let del_thread_after = store
        .list_inter_space_messages(None, Some(&delegation_id), 20)
        .expect("list delegation thread");
    assert_eq!(
        del_thread_after.len(),
        2,
        "forged delegation report must not be persisted"
    );

    // ------------------------------------------------------------------------
    // 6. Omitting thread_id hits MAX_INTER_SPACE_PAIR_HOPS (24) for A<->B
    // ------------------------------------------------------------------------
    let existing_ab_count = store
        .list_inter_space_messages(Some(&space_a.id), None, 100)
        .expect("list A msgs")
        .into_iter()
        .filter(|m| {
            (m.from_space_id == space_a.id && m.to_space_id == space_b.id)
                || (m.from_space_id == space_b.id && m.to_space_id == space_a.id)
        })
        .count();
    for i in existing_ab_count..MAX_INTER_SPACE_PAIR_HOPS {
        let sender = if i % 2 == 0 {
            &bot_a.session_id
        } else {
            &bot_b.session_id
        };
        let to_id = if i % 2 == 0 {
            &space_b.id
        } else {
            &space_a.id
        };
        let res = space_msg_tool
            .execute(
                &call_tool(
                    SPACE_MESSAGE_TOOL_NAME,
                    json!({
                        "action": "send",
                        "to_space_id": to_id,
                        "kind": "info",
                        "body": format!("Fresh thread ping {i}")
                    }),
                ),
                &tool_ctx(sender),
            )
            .await
            .expect("pair cap send");
        assert!(
            !res.is_error,
            "pair message {i} should succeed: {}",
            result_text(&res)
        );
    }
    let over_pair_cap = space_msg_tool
        .execute(
            &call_tool(
                SPACE_MESSAGE_TOOL_NAME,
                json!({
                    "action": "send",
                    "to_space_id": space_b.id,
                    "kind": "info",
                    "body": "Over pair cap with fresh thread"
                }),
            ),
            &tool_ctx(&bot_a.session_id),
        )
        .await
        .expect("over pair cap send");
    assert!(
        over_pair_cap.is_error,
        "omitting thread_id must still hit the per-space-pair cap"
    );

    // ------------------------------------------------------------------------
    // 7. Sending to a paused maintainer leaves NO phantom row in inter_space_messages
    // ------------------------------------------------------------------------
    store
        .set_bot_paused(&_bot_c.id, true, chrono::Utc::now())
        .expect("pause C");
    let before_paused_count = store
        .list_inter_space_messages(Some(&_bot_c.space_id), None, 100)
        .expect("list C msgs before")
        .len();
    let paused_send = space_msg_tool
        .execute(
            &call_tool(
                SPACE_MESSAGE_TOOL_NAME,
                json!({
                    "action": "send",
                    "to_space_id": space_c.id,
                    "kind": "request",
                    "body": "Should not leave phantom row"
                }),
            ),
            &tool_ctx(&bot_a.session_id),
        )
        .await
        .expect("send to paused C");
    assert!(
        paused_send.is_error,
        "sending to a paused maintainer must return an error"
    );
    let after_paused_count = store
        .list_inter_space_messages(Some(&_bot_c.space_id), None, 100)
        .expect("list C msgs after")
        .len();
    assert_eq!(
        after_paused_count, before_paused_count,
        "paused maintainer send must not leave a phantom row or burn a hop"
    );

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn communication_events_wake_immediately_despite_urgent_threshold_and_long_digest() {
    let dir = TempDir::new("ti-inter-space-immediate");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");
    let state = handle.state.clone();
    let store = state.store.clone();

    let ti_bot = store
        .ensure_builtin_ti_bot(ThinkingLevel::Medium)
        .expect("ensure Horsie root bot");
    let space_a = store.create_space("Alpha").expect("create Alpha");
    let bot_a = store
        .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
        .expect("bot A");
    let space_b = store.create_space("Beta").expect("create Beta");
    let bot_b = store
        .ensure_space_bot(&space_b.id, ThinkingLevel::Medium)
        .expect("bot B");

    // Configure strict settings: immediate_min_severity = Urgent and a long 1-hour digest interval.
    for bot_id in [&bot_a.id, &bot_b.id, &ti_bot.id] {
        store
            .update_bot_inbox_settings(
                bot_id,
                Some(InboxSeverity::Urgent),
                Some(3600),
                None,
                None,
            )
            .expect("update inbox settings");
    }

    let tools = state.agent.extensions.tools.clone();
    let space_msg_tool = tools
        .get(SPACE_MESSAGE_TOOL_NAME)
        .expect("space_message tool");
    let escalate_tool = tools.get(ESCALATE_TOOL_NAME).expect("escalate tool");
    let delegate_tool = tools.get(TI_DELEGATE_TOOL_NAME).expect("delegate tool");

    // 1. `space_message` with kind = "info" (default severity = Info) wakes Beta immediately.
    let info_send = space_msg_tool
        .execute(
            &call_tool(
                SPACE_MESSAGE_TOOL_NAME,
                json!({
                    "action": "send",
                    "to_space_id": space_b.id,
                    "kind": "info",
                    "subject": "FYI deploy complete",
                    "body": "API v2 is live."
                }),
            ),
            &tool_ctx(&bot_a.session_id),
        )
        .await
        .expect("send info");
    assert!(!info_send.is_error, "info send failed: {}", result_text(&info_send));
    let info_json: Value = serde_json::from_str(&result_text(&info_send)).expect("json");
    assert_eq!(info_json["severity"], "info");
    let thread_id = info_json["thread_id"].as_str().expect("thread_id").to_string();

    let now = chrono::Utc::now();
    let b_wakeup = claim_bot_inbox_wakeup(&store, &bot_b.id, BotInboxWakeupMode::Immediate, false, now)
        .expect("claim Beta wakeup")
        .expect("space_message kind=info must wake immediately");
    assert!(!b_wakeup.is_digest, "space_message kind=info must not wait for digest");
    assert!(b_wakeup.messages.iter().any(|m| m.event_type == SPACE_MESSAGE_EVENT_TYPE));

    // 2. `space_message` with kind = "reply" (default severity = Info) wakes Alpha immediately.
    let reply_send = space_msg_tool
        .execute(
            &call_tool(
                SPACE_MESSAGE_TOOL_NAME,
                json!({
                    "action": "send",
                    "to_space_id": space_a.id,
                    "thread_id": thread_id,
                    "kind": "reply",
                    "body": "Thanks, noted!"
                }),
            ),
            &tool_ctx(&bot_b.session_id),
        )
        .await
        .expect("send reply");
    assert!(!reply_send.is_error, "reply send failed: {}", result_text(&reply_send));
    let reply_json: Value = serde_json::from_str(&result_text(&reply_send)).expect("json");
    assert_eq!(reply_json["severity"], "info");

    let a_wakeup = claim_bot_inbox_wakeup(&store, &bot_a.id, BotInboxWakeupMode::Immediate, false, now)
        .expect("claim Alpha wakeup")
        .expect("space_message kind=reply must wake immediately");
    assert!(!a_wakeup.is_digest, "space_message kind=reply must not wait for digest");
    assert!(a_wakeup.messages.iter().any(|m| m.event_type == SPACE_MESSAGE_EVENT_TYPE));

    // 3. `escalate_to_horsie` with kind = "report" (Info `maintainer_report`) wakes root bot immediately.
    let report_res = escalate_tool
        .execute(
            &call_tool(
                ESCALATE_TOOL_NAME,
                json!({
                    "kind": "report",
                    "summary": "Release branch cut cleanly"
                }),
            ),
            &tool_ctx(&bot_a.session_id),
        )
        .await
        .expect("send report");
    assert!(!report_res.is_error, "report failed: {}", result_text(&report_res));

    let ti_wakeup = claim_bot_inbox_wakeup(&store, &ti_bot.id, BotInboxWakeupMode::Immediate, false, now)
        .expect("claim Ti wakeup")
        .expect("maintainer_report must wake root bot immediately");
    assert!(!ti_wakeup.is_digest);
    assert!(ti_wakeup.messages.iter().any(|m| m.event_type == MAINTAINER_REPORT_EVENT_TYPE));

    // 4. `horsie_delegate` with severity = "info" wakes target maintainer immediately.
    let delegate_res = delegate_tool
        .execute(
            &call_tool(
                TI_DELEGATE_TOOL_NAME,
                json!({
                    "space": "Beta",
                    "task": "Verify staging metrics",
                    "severity": "info"
                }),
            ),
            &tool_ctx(BUILTIN_TI_SESSION_ID),
        )
        .await
        .expect("delegate task");
    assert!(!delegate_res.is_error, "delegate failed: {}", result_text(&delegate_res));

    let b_del_wakeup = claim_bot_inbox_wakeup(&store, &bot_b.id, BotInboxWakeupMode::Immediate, false, now)
        .expect("claim Beta delegation wakeup")
        .expect("delegated_task at Info must wake immediately");
    assert!(!b_del_wakeup.is_digest);

    // 5. `delegation_finished` and `escalation` at Info wake root bot immediately.
    store
        .enqueue_bot_inbox_message(
            &ti_bot.id,
            MAINTAINER_SOURCE,
            DELEGATION_FINISHED_EVENT_TYPE,
            InboxSeverity::Info,
            "[Beta] Finished task",
            "Done.",
            "{}",
        )
        .expect("enqueue delegation_finished");
    let ti_del_done = claim_bot_inbox_wakeup(&store, &ti_bot.id, BotInboxWakeupMode::Immediate, false, now)
        .expect("claim Ti delegation_finished wakeup")
        .expect("delegation_finished at Info must wake immediately");
    assert!(!ti_del_done.is_digest);

    store
        .enqueue_bot_inbox_message(
            &ti_bot.id,
            MAINTAINER_SOURCE,
            ESCALATION_EVENT_TYPE,
            InboxSeverity::Info,
            "[Alpha] Info escalation",
            "FYI.",
            "{}",
        )
        .expect("enqueue info escalation");
    let ti_esc = claim_bot_inbox_wakeup(&store, &ti_bot.id, BotInboxWakeupMode::Immediate, false, now)
        .expect("claim Ti escalation wakeup")
        .expect("escalation at Info must wake immediately");
    assert!(!ti_esc.is_digest);

    // 6. Explicitly muting `space_message` prevents immediate wake-up.
    store
        .update_bot_inbox_settings(
            &bot_b.id,
            None,
            None,
            Some(vec![SPACE_MESSAGE_EVENT_TYPE.to_string()]),
            None,
        )
        .expect("mute space_message");
    let muted_send = space_msg_tool
        .execute(
            &call_tool(
                SPACE_MESSAGE_TOOL_NAME,
                json!({
                    "action": "send",
                    "to_space_id": space_b.id,
                    "kind": "info",
                    "body": "Muted message"
                }),
            ),
            &tool_ctx(&bot_a.session_id),
        )
        .await
        .expect("send muted info");
    assert!(!muted_send.is_error);
    let b_muted = claim_bot_inbox_wakeup(&store, &bot_b.id, BotInboxWakeupMode::Immediate, false, now)
        .expect("claim muted Beta wakeup");
    assert!(b_muted.is_none(), "muted space_message must not wake immediately");

    handle.shutdown().await.expect("shutdown");
}
