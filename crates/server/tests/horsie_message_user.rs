use horsie_api::events::ServerEvent;
use horsie_core::{
    HookAction, InboxSeverity, ModelRequest, PermissionMode, QuestionBroker, RuleOutcome,
    ThinkingLevel, ToolCall, ToolContext,
};
use horsie_extensions::{
    BUILTIN_HORSIE_SESSION_ID, LEGACY_TI_SESSION_ID, ROOT_SPACE_ID, ROOT_SPACE_NAME,
    prepare_bridge_context,
};
use horsie_server::horsie_message_user_tool::{
    BOT_TO_USER_SOURCE_KIND, HORSIE_MESSAGE_USER_TOOL_NAME,
};
use horsie_server::notifications::NotificationPayload;
use horsie_server::{ServerConfig, start_server};
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn call_tool(name: &str, args: serde_json::Value) -> ToolCall {
    ToolCall {
        id: format!("call-{}", horsie_core::new_id()),
        name: name.to_string(),
        arguments: args,
        provider_meta: Default::default(),
    }
}

fn tool_ctx(session_id: &str) -> ToolContext {
    let (events, _) = tokio::sync::broadcast::channel(32);
    ToolContext {
        session_id: session_id.to_string(),
        working_dir: std::env::temp_dir(),
        cancel: CancellationToken::new(),
        question_broker: QuestionBroker::new(),
        events,
        subagent_executor: None,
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

async fn recv_matching_event<F>(
    rx: &mut tokio::sync::broadcast::Receiver<ServerEvent>,
    predicate: F,
) -> ServerEvent
where
    F: Fn(&ServerEvent) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for SSE event");
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(ev)) if predicate(&ev) => return ev,
            Ok(Ok(_)) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(e)) => panic!("event channel closed: {e}"),
            Err(_) => panic!("timed out waiting for matching SSE event"),
        }
    }
}

#[cfg(unix)] // Unix-only: drives gate hooks through /bin/sh and needs the sqlite3 CLI (#HorsieDev/211)
#[tokio::test]
async fn horsie_message_user_gate_matrix_persistence_sse_feed_and_notifications() {
    let dir = TempDir::new("horsie-message-user-e2e");
    let token = "test-token".to_string();
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let state = handle.state.clone();
    let store = state.store.clone();
    let base_url = handle.base_url();
    let mut sse_rx = state.event_tx.subscribe();

    // Ensure the built-in Horsie root bot exists.
    let _root_bot = store
        .ensure_builtin_ti_bot(ThinkingLevel::Medium)
        .expect("ensure root bot");

    // Create a user space + Space Maintainer.
    let space_alpha = store.create_space("Alpha").expect("create space Alpha");
    let bot_alpha = store
        .ensure_space_bot(&space_alpha.id, ThinkingLevel::Medium)
        .expect("bot Alpha");

    // Coding session inside Alpha (must be DENIED).
    let coding_session = store
        .create_session_in_space(
            &space_alpha.id,
            Some("coding".into()),
            "anthropic",
            "claude-sonnet-4-5",
        )
        .expect("coding session");

    // Legacy non-maintainer bot inside Alpha (must be DENIED).
    let legacy_bot_id = "legacy-helper-bot";
    let legacy_bot_session_id = "bot-legacy-helper-bot";
    {
        let now = chrono::Utc::now().to_rfc3339();
        let legacy_dir = dir.0.join("bots").join(legacy_bot_id);
        let sql = format!(
            "INSERT INTO bots (id, space_id, name, icon, session_id, bot_dir, paused, created_at, updated_at) \
             VALUES ('{legacy_bot_id}', '{}', 'Legacy Helper', '🤖', '{legacy_bot_session_id}', '{}', 0, '{now}', '{now}');",
            space_alpha.id,
            legacy_dir.display()
        );
        let status = std::process::Command::new("sqlite3")
            .arg(horsie_core::resolve_db_path(&dir.0))
            .arg(sql)
            .status()
            .expect("run sqlite3");
        assert!(status.success(), "sqlite3 insert failed");
    }

    // Orphan session not attached to any space or bot (must be DENIED).
    let orphan_session_id = "orphan-session-xyz";

    let tools = state.agent.extensions.tools.clone();
    let hooks = state.agent.extensions.hooks();
    let msg_tool = tools
        .get(HORSIE_MESSAGE_USER_TOOL_NAME)
        .expect("horsie_message_user tool must be registered");

    // Verify auto-allow in permission_rule for authorized callers.
    assert!(matches!(
        msg_tool.permission_rule(
            PermissionMode::default(),
            &call_tool(HORSIE_MESSAGE_USER_TOOL_NAME, json!({ "body": "hi" }))
        ),
        Some(RuleOutcome::Allow(_))
    ));

    // ------------------------------------------------------------------------
    // 1. End-to-end Gate Matrix:
    //    TiAdminToolGateHook + SpaceBotGateHook + prepare_bridge_context + execute
    // ------------------------------------------------------------------------
    let all_defs = tools.definitions();
    for (label, sid, expected_allowed) in [
        ("Horsie root bot", BUILTIN_HORSIE_SESSION_ID, true),
        ("Legacy Ti root bot session", LEGACY_TI_SESSION_ID, true),
        ("Space Alpha Maintainer", bot_alpha.session_id.as_str(), true),
        ("Coding session", coding_session.id.as_str(), false),
        ("Legacy non-maintainer bot", legacy_bot_session_id, false),
        ("Orphan session", orphan_session_id, false),
    ] {
        // 1a. Model request visibility across all registered hooks.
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
        let visible = req
            .tools
            .iter()
            .any(|t| t.name == HORSIE_MESSAGE_USER_TOOL_NAME);
        assert_eq!(
            visible, expected_allowed,
            "{label}: horsie_message_user visibility mismatch"
        );

        // 1b. Pre-tool hook gate check.
        let mut call = call_tool(HORSIE_MESSAGE_USER_TOOL_NAME, json!({ "body": "ping" }));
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

        // 1c. prepare_bridge_context visibility check.
        let bridge = prepare_bridge_context(&state.agent.extensions, sid, None, None)
            .await
            .expect("prepare_bridge_context");
        let bridge_visible = bridge
            .bridge_tools
            .iter()
            .any(|t| t.definition().name == HORSIE_MESSAGE_USER_TOOL_NAME);
        assert_eq!(
            bridge_visible, expected_allowed,
            "{label}: prepare_bridge_context visibility mismatch"
        );

        // 1d. Execute-time guard check (use empty body for allowed callers so we don't pollute
        //     comms_feed_items during the gate matrix check — wait: we verify auth error vs
        //     validation error!).
        if !expected_allowed {
            let exec_res = msg_tool
                .execute(
                    &call_tool(HORSIE_MESSAGE_USER_TOOL_NAME, json!({ "body": "blocked" })),
                    &tool_ctx(sid),
                )
                .await
                .expect("execute");
            assert!(
                exec_res.is_error,
                "{label}: unauthorized caller must be rejected at execute-time"
            );
            assert!(
                result_text(&exec_res).contains("only available to Space Maintainers"),
                "{label}: unexpected error text: {}",
                result_text(&exec_res)
            );
        }
    }

    // ------------------------------------------------------------------------
    // 2. Attach local notification hook to observe warning/urgent dispatch
    // ------------------------------------------------------------------------
    let delivered: Arc<Mutex<Vec<(NotificationPayload, InboxSeverity)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let delivered_clone = delivered.clone();
    state.notifications.set_local_hook(
        "test-local",
        Arc::new(|| true),
        Arc::new(move |payload, severity| {
            delivered_clone
                .lock()
                .expect("delivered lock")
                .push((payload, severity));
            Ok(())
        }),
    );

    // ------------------------------------------------------------------------
    // 3. Space Maintainer sends `info` message with subject & link
    // ------------------------------------------------------------------------
    let info_res = msg_tool
        .execute(
            &call_tool(
                HORSIE_MESSAGE_USER_TOOL_NAME,
                json!({
                    "body": "PR #118 tests are green.",
                    "severity": "info",
                    "subject": "Build Green",
                    "link": "horsie://issue/HorsieDev/118"
                }),
            ),
            &tool_ctx(&bot_alpha.session_id),
        )
        .await
        .expect("execute info");
    assert!(
        !info_res.is_error,
        "Space Maintainer info message failed: {}",
        result_text(&info_res)
    );
    let info_json: serde_json::Value =
        serde_json::from_str(&result_text(&info_res)).expect("parse info result");
    let info_id = info_json["id"].as_str().expect("info id").to_string();
    assert_eq!(info_json["sent"], true);
    assert_eq!(info_json["source_kind"], BOT_TO_USER_SOURCE_KIND);
    assert_eq!(info_json["sender_name"], "Alpha");
    assert_eq!(info_json["recipient_alias"], "@You");
    assert_eq!(info_json["severity"], "info");
    assert_eq!(info_json["notified"], false);

    // Verify live SSE event `ServerEvent::CommsFeedItemCreated`.
    let sse_info = recv_matching_event(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e) if e.item.id == info_id)
    })
    .await;
    match sse_info {
        ServerEvent::CommsFeedItemCreated(ev) => {
            assert_eq!(ev.item.source_kind, BOT_TO_USER_SOURCE_KIND);
            assert_eq!(ev.item.sender_type, "bot");
            assert_eq!(ev.item.sender_name, "Alpha");
            assert_eq!(ev.item.recipient_alias, "@You");
            assert_eq!(ev.item.subject.as_deref(), Some("Build Green"));
            assert_eq!(ev.item.kind.as_deref(), Some("info"));
            assert!(
                ev.item
                    .body
                    .contains("[horsie://issue/HorsieDev/118](horsie://issue/HorsieDev/118)"),
                "expected clickable link in body: {}",
                ev.item.body
            );
        }
        other => panic!("expected CommsFeedItemCreated, got {other:?}"),
    }

    // Give background tasks a moment and verify `info` did NOT trigger notifications.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        delivered.lock().expect("lock").is_empty(),
        "info severity must not trigger native/push notification"
    );

    // ------------------------------------------------------------------------
    // 4. Space Maintainer sends `warning` message -> triggers notification
    // ------------------------------------------------------------------------
    let warn_res = msg_tool
        .execute(
            &call_tool(
                HORSIE_MESSAGE_USER_TOOL_NAME,
                json!({
                    "body": "Disk usage crossed 85%.",
                    "severity": "warning",
                    "subject": "Disk Warning"
                }),
            ),
            &tool_ctx(&bot_alpha.session_id),
        )
        .await
        .expect("execute warning");
    assert!(
        !warn_res.is_error,
        "Space Maintainer warning message failed: {}",
        result_text(&warn_res)
    );
    let warn_json: serde_json::Value =
        serde_json::from_str(&result_text(&warn_res)).expect("parse warning result");
    let warn_id = warn_json["id"].as_str().expect("warn id").to_string();
    assert_eq!(warn_json["notified"], true);

    let _ = recv_matching_event(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e) if e.item.id == warn_id)
    })
    .await;

    // ------------------------------------------------------------------------
    // 5. Horsie root bot sends `urgent` message -> persists + SSE + notification
    // ------------------------------------------------------------------------
    let urgent_res = msg_tool
        .execute(
            &call_tool(
                HORSIE_MESSAGE_USER_TOOL_NAME,
                json!({
                    "body": "Production deploy needs immediate approval.",
                    "severity": "urgent",
                    "subject": "Approval Needed",
                    "link": "horsie://page/deploy-123"
                }),
            ),
            &tool_ctx(BUILTIN_HORSIE_SESSION_ID),
        )
        .await
        .expect("execute urgent");
    assert!(
        !urgent_res.is_error,
        "Horsie root bot urgent message failed: {}",
        result_text(&urgent_res)
    );
    let urgent_json: serde_json::Value =
        serde_json::from_str(&result_text(&urgent_res)).expect("parse urgent result");
    let urgent_id = urgent_json["id"].as_str().expect("urgent id").to_string();
    assert_eq!(urgent_json["sender_space_id"], ROOT_SPACE_ID);
    assert_eq!(urgent_json["sender_name"], ROOT_SPACE_NAME);
    assert_eq!(urgent_json["severity"], "urgent");
    assert_eq!(urgent_json["notified"], true);

    let _ = recv_matching_event(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e) if e.item.id == urgent_id)
    })
    .await;

    // Wait briefly for async notification tasks to deliver warning + urgent.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if delivered.lock().expect("lock").len() >= 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for warning + urgent notifications, got: {:?}",
            delivered.lock().expect("lock")
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    {
        let notifs = delivered.lock().expect("lock");
        assert_eq!(notifs.len(), 2, "expected exactly warning + urgent notifications");
        assert!(notifs.iter().any(|(p, sev)| {
            p.event_type == "bot_message_user"
                && *sev == InboxSeverity::Warning
                && p.space_id.as_deref() == Some(space_alpha.id.as_str())
                && p.title == "Alpha: Disk Warning"
                && p.body.contains("Disk usage crossed 85%")
        }));
        assert!(notifs.iter().any(|(p, sev)| {
            p.event_type == "bot_message_user"
                && *sev == InboxSeverity::Urgent
                && p.space_id.as_deref() == Some(ROOT_SPACE_ID)
                && p.title == "Horsie: Approval Needed"
                && p.body.contains("horsie://page/deploy-123")
        }));
    }

    // ------------------------------------------------------------------------
    // 6. Verify items are persisted in SQLite and returned by GET /api/v1/comms/feed
    // ------------------------------------------------------------------------
    let http = reqwest::Client::new();
    let feed_resp = http
        .get(format!("{base_url}/api/v1/comms/feed?limit=50"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("GET /api/v1/comms/feed");
    assert_eq!(feed_resp.status(), reqwest::StatusCode::OK);
    let feed_json: serde_json::Value = feed_resp.json().await.expect("parse feed json");
    let items = feed_json["items"].as_array().expect("feed items array");

    let find_item = |id: &str| {
        items
            .iter()
            .find(|i| i["id"].as_str() == Some(id))
            .unwrap_or_else(|| panic!("expected item {id} in GET /api/v1/comms/feed: {items:?}"))
    };

    let feed_info = find_item(&info_id);
    assert_eq!(feed_info["sourceKind"], BOT_TO_USER_SOURCE_KIND);
    assert_eq!(feed_info["senderType"], "bot");
    assert_eq!(feed_info["senderName"], "Alpha");
    assert_eq!(feed_info["recipientAlias"], "@You");
    assert_eq!(feed_info["subject"], "Build Green");
    assert_eq!(feed_info["kind"], "info");
    assert!(
        feed_info["body"]
            .as_str()
            .unwrap_or("")
            .contains("[horsie://issue/HorsieDev/118](horsie://issue/HorsieDev/118)")
    );

    let feed_warn = find_item(&warn_id);
    assert_eq!(feed_warn["sourceKind"], BOT_TO_USER_SOURCE_KIND);
    assert_eq!(feed_warn["kind"], "warning");

    let feed_urgent = find_item(&urgent_id);
    assert_eq!(feed_urgent["sourceKind"], BOT_TO_USER_SOURCE_KIND);
    assert_eq!(feed_urgent["senderName"], ROOT_SPACE_NAME);
    assert_eq!(feed_urgent["kind"], "urgent");

    // ------------------------------------------------------------------------
    // 7. Validation errors: empty body & invalid severity
    // ------------------------------------------------------------------------
    let empty_body = msg_tool
        .execute(
            &call_tool(HORSIE_MESSAGE_USER_TOOL_NAME, json!({ "body": "   " })),
            &tool_ctx(&bot_alpha.session_id),
        )
        .await
        .expect("execute empty body");
    assert!(empty_body.is_error);

    let bad_severity = msg_tool
        .execute(
            &call_tool(
                HORSIE_MESSAGE_USER_TOOL_NAME,
                json!({ "body": "hello", "severity": "critical" }),
            ),
            &tool_ctx(&bot_alpha.session_id),
        )
        .await
        .expect("execute bad severity");
    assert!(bad_severity.is_error);

    handle.shutdown().await.expect("shutdown server");
}
