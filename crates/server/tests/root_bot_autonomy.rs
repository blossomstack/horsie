//! Integration and security tests for `root_bot_autonomy` (`"confirm"` | `"full"`, default
//! `"confirm"`), hard-stop enforcement, audit trail, and strict root-bot isolation.

use horsie_api::events::ServerEvent;
use horsie_api::settings::{Settings, UpdateSettingsRequest};
use horsie_core::{
    AgentEvent, AgentRunConfig, ClassifierConfig, PermissionMode, PolicyDenials, PolicyVerdict,
    QuestionBroker, ThinkingLevel, ToolCall, ToolContext,
};
use horsie_extensions::{
    BUILTIN_HORSIE_SESSION_ID, LEGACY_TI_SESSION_ID, ROOT_BOT_AUTONOMY_KEY, RootBotAutonomy,
};
use horsie_server::runtime::{
    ROOT_AUTONOMY_AUDIT_SOURCE_KIND, ServerState, format_root_autonomy_audit_brief,
};
use horsie_server::{ServerConfig, ServerHandle, start_server};
use serde_json::json;
use std::path::PathBuf;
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

const TOKEN: &str = "test-token";

async fn start(data: &TempDir) -> ServerHandle {
    start_server(ServerConfig::local_ephemeral(
        data.0.clone(),
        Some(TOKEN.to_string()),
    ))
    .await
    .expect("start server")
}

fn run_config(session_id: &str, mode: PermissionMode, unattended: bool) -> AgentRunConfig {
    AgentRunConfig {
        session_id: session_id.to_string(),
        provider_id: "demo".to_string(),
        model_id: "demo-1".to_string(),
        working_dir: std::env::temp_dir(),
        system_prompt: None,
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        max_subagents: 2,
        permission_mode: mode,
        unattended,
        classifier: ClassifierConfig::default(),
        allowed_tools: None,
    }
}

fn make_call(name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        id: format!("call-{}", horsie_core::new_id()),
        name: name.to_string(),
        arguments,
        provider_meta: Default::default(),
    }
}

async fn authorize_unattended(
    state: &ServerState,
    session_id: &str,
    mode: PermissionMode,
    mut call: ToolCall,
) -> Option<String> {
    let tool = state
        .extensions
        .tools
        .get(&call.name)
        .unwrap_or_else(|e| panic!("tool '{}' not registered: {e}", call.name));
    let cfg = run_config(session_id, mode, true);
    let denials = PolicyDenials::default();
    state
        .agent
        .authorize_external_tool_call(
            &cfg,
            &[],
            &mut call,
            tool.as_ref(),
            &denials,
            CancellationToken::new(),
        )
        .await
        .expect("authorize_external_tool_call")
}

/// Checks whether an attended call prompts the user (`ApprovalRequested`) rather than
/// auto-approving. Cancels the pending approval promptly so the call returns cleanly.
async fn attended_requires_approval(
    state: &ServerState,
    session_id: &str,
    mode: PermissionMode,
    mut call: ToolCall,
) -> bool {
    let tool = state
        .extensions
        .tools
        .get(&call.name)
        .unwrap_or_else(|e| panic!("tool '{}' not registered: {e}", call.name));
    let cfg = run_config(session_id, mode, false);
    let denials = PolicyDenials::default();
    let cancel = CancellationToken::new();
    let cancel_child = cancel.clone();
    let mut agent_rx = state.agent.subscribe();
    let target_call_id = call.id.clone();

    let waiter = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            match tokio::time::timeout(remaining, agent_rx.recv()).await {
                Ok(Ok(AgentEvent::ApprovalRequested { request }))
                    if request.tool_call_id == target_call_id =>
                {
                    cancel_child.cancel();
                    return true;
                }
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => return false,
            }
        }
    });

    let res = state
        .agent
        .authorize_external_tool_call(&cfg, &[], &mut call, tool.as_ref(), &denials, cancel)
        .await;
    let prompted = waiter.await.expect("waiter task");
    if prompted {
        assert!(
            matches!(res, Err(horsie_core::AgentError::Interrupted)),
            "expected cancellation after ApprovalRequested, got {res:?}"
        );
    }
    prompted
}

fn autonomy_update_req(value: Option<&str>) -> UpdateSettingsRequest {
    UpdateSettingsRequest::new(
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        value.map(str::to_string),
    )
}

#[tokio::test]
async fn root_bot_autonomy_http_store_roundtrip_and_strict_validation() {
    let data = TempDir::new("horsie-root-autonomy-http");
    let handle = start(&data).await;
    let state = handle.state.clone();
    let client = reqwest::Client::new();

    // Default is "confirm" in store, HTTP GET, and horsie_settings tool.
    assert_eq!(
        state.store.get_root_bot_autonomy().expect("store default"),
        RootBotAutonomy::Confirm
    );
    let initial: Settings = client
        .get(format!("{}/api/v1/settings", handle.base_url()))
        .bearer_auth(TOKEN)
        .send()
        .await
        .expect("GET /settings")
        .json()
        .await
        .expect("decode Settings");
    assert_eq!(initial.root_bot_autonomy.as_deref(), Some("confirm"));

    // Invalid values are strictly rejected with 400 Bad Request.
    for bad in ["Full", "CONFIRM", "auto", "bypass", "", " full "] {
        let resp = client
            .patch(format!("{}/api/v1/settings", handle.base_url()))
            .bearer_auth(TOKEN)
            .json(&autonomy_update_req(Some(bad)))
            .send()
            .await
            .expect("PATCH invalid");
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "expected 400 for root_bot_autonomy={bad:?}"
        );
    }
    assert_eq!(
        state.store.get_root_bot_autonomy().expect("still confirm"),
        RootBotAutonomy::Confirm
    );

    // PUT /api/v1/settings with "full" persists to SQLite server_settings under "root_bot_autonomy".
    let resp = client
        .put(format!("{}/api/v1/settings", handle.base_url()))
        .bearer_auth(TOKEN)
        .json(&autonomy_update_req(Some("full")))
        .send()
        .await
        .expect("PUT full");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let updated: Settings = resp.json().await.expect("decode updated");
    assert_eq!(updated.root_bot_autonomy.as_deref(), Some("full"));
    assert_eq!(
        state.store.get_root_bot_autonomy().expect("store full"),
        RootBotAutonomy::Full
    );
    assert_eq!(
        state
            .store
            .get_server_setting(ROOT_BOT_AUTONOMY_KEY)
            .expect("raw row")
            .as_deref(),
        Some("\"full\"")
    );

    // horsie_settings get reflects "full".
    let tool = state
        .extensions
        .tools
        .get("horsie_settings")
        .expect("horsie_settings tool");
    let (events, _) = broadcast::channel(16);
    let ctx = ToolContext {
        session_id: BUILTIN_HORSIE_SESSION_ID.to_string(),
        working_dir: std::env::temp_dir(),
        cancel: CancellationToken::new(),
        question_broker: QuestionBroker::new(),
        events,
        subagent_executor: None,
    };
    let get_res = tool
        .execute(&make_call("horsie_settings", json!({ "action": "get" })), &ctx)
        .await
        .expect("horsie_settings get");
    assert!(!get_res.is_error);
    let text = get_res
        .content
        .iter()
        .filter_map(|b| match b {
            horsie_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let parsed: serde_json::Value = serde_json::from_str(&text).expect("parse horsie_settings get");
    assert_eq!(parsed["root_bot_autonomy"], "full");

    // Survives server restart.
    handle.shutdown().await.expect("shutdown");
    let restarted = start(&data).await;
    let reloaded: Settings = client
        .get(format!("{}/api/v1/settings", restarted.base_url()))
        .bearer_auth(TOKEN)
        .send()
        .await
        .expect("GET after restart")
        .json()
        .await
        .expect("decode reloaded");
    assert_eq!(reloaded.root_bot_autonomy.as_deref(), Some("full"));
    restarted.shutdown().await.expect("shutdown restarted");
}

#[tokio::test]
async fn default_confirm_mode_gates_root_bot_attended_and_unattended() {
    let data = TempDir::new("horsie-root-autonomy-confirm");
    let handle = start(&data).await;
    let state = handle.state.clone();

    state
        .store
        .ensure_space_bot(horsie_core::ROOT_SPACE_ID, ThinkingLevel::Medium)
        .expect("ensure root bot");
    let space = state.store.create_space("Alpha").expect("create space");
    let bot = state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("create bot");

    let calls = vec![
        make_call(
            "horsie_secrets",
            json!({ "action": "set_command", "space_id": space.id, "name": "gh.token", "argv": ["/bin/echo", "x"] }),
        ),
        make_call(
            "horsie_bots",
            json!({ "action": "update", "bot_id": bot.id, "readonly_bin_scripts": ["check.sh"] }),
        ),
        make_call(
            "horsie_mcp_servers",
            json!({ "action": "upsert", "space_id": space.id, "name": "docs", "transport": "http", "url": "https://example.com/mcp" }),
        ),
        make_call(
            "horsie_plugins",
            json!({ "action": "write", "path": "hooks/hooks.json", "content": "{}" }),
        ),
        make_call(
            "horsie_settings",
            json!({ "action": "update", "fleet_maintainer_instructions_md": "Be careful." }),
        ),
    ];

    for call in calls {
        // Unattended turn is blocked even in FullAuto mode.
        let blocked = authorize_unattended(
            &state,
            BUILTIN_HORSIE_SESSION_ID,
            PermissionMode::FullAuto,
            call.clone(),
        )
        .await;
        assert!(
            blocked
                .as_deref()
                .is_some_and(|m| m.contains("Blocked in unattended/subagent mode")),
            "expected unattended block in confirm mode for {}, got {:?}",
            call.name,
            blocked
        );

        // Attended turn prompts for explicit user approval.
        assert!(
            attended_requires_approval(
                &state,
                BUILTIN_HORSIE_SESSION_ID,
                PermissionMode::FullAuto,
                call.clone(),
            )
            .await,
            "expected attended approval prompt in confirm mode for {}",
            call.name
        );
    }

    // No audit items were created.
    let items = state
        .store
        .list_comms_feed(None, None, 50)
        .expect("list comms");
    assert!(
        !items
            .iter()
            .any(|i| i.source_kind == ROOT_AUTONOMY_AUDIT_SOURCE_KIND),
        "confirm mode must not emit root_autonomy_audit items"
    );

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn full_mode_bypasses_non_hard_stop_for_root_bot_and_emits_comms_audit() {
    let data = TempDir::new("horsie-root-autonomy-full");
    let handle = start(&data).await;
    let state = handle.state.clone();

    state
        .store
        .ensure_space_bot(horsie_core::ROOT_SPACE_ID, ThinkingLevel::Medium)
        .expect("ensure root bot");
    let space = state.store.create_space("Beta").expect("create space");
    let bot = state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("create bot");

    // Flip live to "full" without restarting the server.
    state
        .store
        .set_root_bot_autonomy(RootBotAutonomy::Full)
        .expect("enable full autonomy");

    let mut sse_rx = state.event_tx.subscribe();
    let mut agent_rx = state.agent.subscribe();

    let non_hard_stop_calls = vec![
        (
            BUILTIN_HORSIE_SESSION_ID,
            true,
            make_call(
                "horsie_secrets",
                json!({
                    "action": "set_command",
                    "space_id": "space-x",
                    "name": "api.token",
                    "argv": ["/usr/bin/op", "read", "op://SUPER_SECRET_TOKEN"]
                }),
            ),
            "name=api.token",
        ),
        (
            BUILTIN_HORSIE_SESSION_ID,
            false,
            make_call(
                "horsie_bots",
                json!({
                    "action": "update",
                    "bot_id": bot.id.clone(),
                    "readonly_bin_scripts": ["lint.sh"]
                }),
            ),
            "fields=readonly_bin_scripts",
        ),
        (
            BUILTIN_HORSIE_SESSION_ID,
            true,
            make_call(
                "horsie_mcp_servers",
                json!({
                    "action": "upsert",
                    "space_id": space.id.clone(),
                    "name": "docs",
                    "transport": "http",
                    "url": "https://example.com/mcp?token=SUPER_SECRET_TOKEN",
                    "headers": { "Authorization": "Bearer SUPER_SECRET_BEARER" }
                }),
            ),
            "name=docs",
        ),
        (
            BUILTIN_HORSIE_SESSION_ID,
            true,
            make_call(
                "horsie_plugins",
                json!({
                    "action": "write",
                    "path": "hooks/hooks.json",
                    "content": "SECRET_HOOK_PAYLOAD"
                }),
            ),
            "path=hooks/hooks.json",
        ),
        (
            BUILTIN_HORSIE_SESSION_ID,
            false,
            make_call(
                "horsie_settings",
                json!({
                    "action": "update",
                    "fleet_maintainer_instructions_md": "Keep diffs focused."
                }),
            ),
            "fields=fleet_maintainer_instructions_md",
        ),
    ];

    for (session_id, unattended, mut call, expected_brief_fragment) in non_hard_stop_calls {
        let tool = state
            .extensions
            .tools
            .get(&call.name)
            .expect("tool registered");
        let cfg = run_config(session_id, PermissionMode::Ask, unattended);
        let denials = PolicyDenials::default();
        let call_id = call.id.clone();
        let tool_name = call.name.clone();

        let verdict = state
            .agent
            .authorize_external_tool_call(
                &cfg,
                &[],
                &mut call,
                tool.as_ref(),
                &denials,
                CancellationToken::new(),
            )
            .await
            .expect("authorize_external_tool_call");
        assert!(
            verdict.is_none(),
            "expected full mode to auto-approve {} (unattended={}), got {:?}",
            tool_name,
            unattended,
            verdict
        );

        // Verify AgentEvent::ToolPolicyEvaluated emitted Allow.
        let mut saw_allow = false;
        while let Ok(ev) = agent_rx.try_recv() {
            if let AgentEvent::ToolPolicyEvaluated {
                tool_call_id,
                verdict,
                ..
            } = ev
            {
                if tool_call_id == call_id && verdict == PolicyVerdict::Allow {
                    saw_allow = true;
                }
            }
        }
        assert!(saw_allow, "expected ToolPolicyEvaluated(Allow) for {tool_name}");

        // Verify SSE CommsFeedItemCreated broadcast with root_autonomy_audit.
        let ev = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match sse_rx.recv().await {
                    Ok(ServerEvent::CommsFeedItemCreated(e))
                        if e.item.source_kind == ROOT_AUTONOMY_AUDIT_SOURCE_KIND =>
                    {
                        return e.item;
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => panic!("sse closed"),
                }
            }
        })
        .await
        .expect("timed out waiting for root_autonomy_audit SSE event");

        assert_eq!(ev.sender_type, "bot");
        assert_eq!(ev.sender_name, "Horsie");
        assert_eq!(ev.subject.as_deref(), Some("Auto-approved action"));
        assert!(
            ev.body.contains(&tool_name) && ev.body.contains(expected_brief_fragment),
            "audit body missing expected summary: {}",
            ev.body
        );
        // Secret hygiene: never leak secret values/headers/tokens/payloads.
        assert!(!ev.body.contains("SUPER_SECRET_TOKEN"));
        assert!(!ev.body.contains("SUPER_SECRET_BEARER"));
        assert!(!ev.body.contains("SECRET_HOOK_PAYLOAD"));
    }

    // Also verify LEGACY_TI_SESSION_ID is recognized by the confirmation-bypass gate directly.
    let legacy_call = make_call(
        "horsie_secrets",
        json!({ "action": "set_command", "space_id": "space-x", "name": "legacy.token", "argv": ["/bin/echo"] }),
    );
    let legacy_tool = state
        .extensions
        .tools
        .get("horsie_secrets")
        .expect("horsie_secrets tool");
    let legacy_verdict = state
        .agent
        .confirm_external_tool_call(
            &run_config(LEGACY_TI_SESSION_ID, PermissionMode::Ask, true),
            &legacy_call,
            legacy_tool.as_ref(),
            &PolicyDenials::default(),
            CancellationToken::new(),
        )
        .await
        .expect("confirm_external_tool_call for legacy root id");
    assert!(
        legacy_verdict.is_none(),
        "LEGACY_TI_SESSION_ID must be recognized by root autonomy bypass, got {legacy_verdict:?}"
    );

    // Verify all 6 audit items persisted in SQLite.
    let persisted = state
        .store
        .list_comms_feed(None, None, 50)
        .expect("list comms");
    let audit_count = persisted
        .iter()
        .filter(|i| i.source_kind == ROOT_AUTONOMY_AUDIT_SOURCE_KIND)
        .count();
    assert_eq!(audit_count, 6);

    // Revoking live back to "confirm" takes effect immediately without restart.
    state
        .store
        .set_root_bot_autonomy(RootBotAutonomy::Confirm)
        .expect("revoke to confirm");
    let blocked = authorize_unattended(
        &state,
        BUILTIN_HORSIE_SESSION_ID,
        PermissionMode::FullAuto,
        make_call(
            "horsie_secrets",
            json!({ "action": "set_command", "space_id": "space-x", "name": "api.token", "argv": ["/bin/echo"] }),
        ),
    )
    .await;
    assert!(
        blocked
            .as_deref()
            .is_some_and(|m| m.contains("Blocked in unattended/subagent mode")),
        "expected immediate revocation to block unattended, got {blocked:?}"
    );

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn full_mode_still_enforces_every_hard_stop_for_root_bot() {
    let data = TempDir::new("horsie-root-autonomy-hardstops");
    let handle = start(&data).await;
    let state = handle.state.clone();

    state
        .store
        .set_root_bot_autonomy(RootBotAutonomy::Full)
        .expect("enable full autonomy");

    let hard_stops = vec![
        make_call(
            "horsie_spaces",
            json!({ "action": "delete", "space_id": "sp-1" }),
        ),
        make_call(
            "horsie_bots",
            json!({ "action": "delete", "bot_id": "bot-1" }),
        ),
        make_call(
            "horsie_settings",
            json!({
                "action": "update",
                "root_bot_autonomy": "confirm",
                "fleet_maintainer_instructions_md": "also updating fleet md"
            }),
        ),
        make_call(
            "horsie_server_control",
            json!({ "action": "restart", "force": false }),
        ),
        make_call(
            "horsie_server_control",
            json!({ "action": "deploy", "ref": "main" }),
        ),
    ];

    for call in hard_stops {
        let tool = state
            .extensions
            .tools
            .get(&call.name)
            .unwrap_or_else(|e| panic!("tool '{}' missing: {e}", call.name));
        assert!(
            tool.is_hard_stop_confirmation(&call),
            "expected is_hard_stop_confirmation == true for {} ({:?})",
            call.name,
            call.arguments
        );

        // Unattended turn MUST be blocked even in FullAuto + root_bot_autonomy=full.
        let blocked = authorize_unattended(
            &state,
            BUILTIN_HORSIE_SESSION_ID,
            PermissionMode::FullAuto,
            call.clone(),
        )
        .await;
        assert!(
            blocked
                .as_deref()
                .is_some_and(|m| m.contains("Blocked in unattended/subagent mode")),
            "hard-stop {} MUST be blocked in unattended mode, got {:?}",
            call.name,
            blocked
        );

        // Attended turn MUST still prompt for explicit user confirmation.
        assert!(
            attended_requires_approval(
                &state,
                BUILTIN_HORSIE_SESSION_ID,
                PermissionMode::FullAuto,
                call.clone(),
            )
            .await,
            "hard-stop {} MUST prompt for approval in attended mode",
            call.name
        );
    }

    // No audit items should have been emitted for blocked hard-stops.
    let items = state
        .store
        .list_comms_feed(None, None, 50)
        .expect("list comms");
    assert!(
        !items
            .iter()
            .any(|i| i.source_kind == ROOT_AUTONOMY_AUDIT_SOURCE_KIND),
        "hard-stops must never emit root_autonomy_audit items"
    );

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn full_mode_never_bypasses_maintainers_coding_sessions_subagents_or_plan_mode() {
    let data = TempDir::new("horsie-root-autonomy-isolation");
    let handle = start(&data).await;
    let state = handle.state.clone();

    state
        .store
        .set_root_bot_autonomy(RootBotAutonomy::Full)
        .expect("enable full autonomy");

    let space = state.store.create_space("Gamma").expect("create space");
    let maintainer = state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("create maintainer");
    let coding_session = state
        .store
        .create_session_in_space(&space.id, Some("Code".into()), "demo", "demo-1")
        .expect("create coding session");

    // Subagent spawned by the root bot (has parent_session_id = BUILTIN_HORSIE_SESSION_ID).
    let now = chrono::Utc::now();
    let subagent_meta = state
        .store
        .create_subagent_session(&horsie_core::SessionMeta {
            id: horsie_core::new_id(),
            space_id: horsie_core::ROOT_SPACE_ID.to_string(),
            parent_session_id: Some(BUILTIN_HORSIE_SESSION_ID.to_string()),
            parent_tool_call_id: Some("subagent-call-1".to_string()),
            title: "Root Subagent".to_string(),
            created_at: now,
            updated_at: now,
            provider_id: "demo".to_string(),
            model_id: "demo-1".to_string(),
            target: horsie_core::AgentTarget::native("demo", "demo-1"),
            external_session_id: None,
            jsonl_path: PathBuf::new(),
            message_count: 0,
            archived_at: None,
        })
        .expect("create subagent session");

    let hook_write = || {
        make_call(
            "horsie_plugins",
            json!({ "action": "write", "path": "hooks/hooks.json", "content": "{}" }),
        )
    };

    for (label, sid) in [
        ("space maintainer", maintainer.session_id.as_str()),
        ("coding session", coding_session.id.as_str()),
        ("root subagent", subagent_meta.id.as_str()),
    ] {
        let blocked =
            authorize_unattended(&state, sid, PermissionMode::FullAuto, hook_write()).await;
        assert!(
            blocked
                .as_deref()
                .is_some_and(|m| m.contains("Blocked in unattended/subagent mode")),
            "{label} MUST be blocked in unattended mode even when root_bot_autonomy=full, got {blocked:?}"
        );
        assert!(
            attended_requires_approval(&state, sid, PermissionMode::FullAuto, hook_write()).await,
            "{label} MUST still require approval in attended mode even when root_bot_autonomy=full"
        );
    }

    // Plan mode blocks mutations even for root bot under full autonomy.
    let plan_blocked = authorize_unattended(
        &state,
        BUILTIN_HORSIE_SESSION_ID,
        PermissionMode::Plan,
        make_call(
            "horsie_secrets",
            json!({ "action": "set_command", "space_id": "space-x", "name": "plan.test", "argv": ["/bin/echo"] }),
        ),
    )
    .await;
    assert!(
        plan_blocked
            .as_deref()
            .is_some_and(|m| m.contains("Plan (read-only) mode")),
        "Plan mode MUST block mutations even under root_bot_autonomy=full, got {plan_blocked:?}"
    );

    handle.shutdown().await.expect("shutdown");
}

#[test]
fn audit_brief_formatter_never_leaks_secret_values() {
    let call = make_call(
        "horsie_providers",
        json!({
            "action": "update",
            "provider_id": "anthropic",
            "api_key": "sk-ant-secret-value-12345"
        }),
    );
    let brief = format_root_autonomy_audit_brief(&call);
    assert!(brief.contains("update"));
    assert!(brief.contains("provider_id=anthropic"));
    assert!(brief.contains("fields=api_key"));
    assert!(!brief.contains("sk-ant-secret-value-12345"));
}
