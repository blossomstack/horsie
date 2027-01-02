//! #HorsieDev/181 regression tests: one DB-backed `SessionIdentity` / `CallerScope` drives every
//! gate. Covers I-1 (API-created maintainers), I-2 (bot backing session deletion), I-3 (legacy bot
//! subagent escalation), I-4 (extra root-space bots vs. root-only checks) across
//! `TiAdminToolGateHook` + `SpaceBotGateHook` + `BotInboxGateHook` + `prepare_bridge_context`.

use horsie_core::{
    AgentTarget, HookAction, ModelRequest, QuestionBroker, SessionMeta, ThinkingLevel, ToolCall,
    ToolContext,
};
use horsie_extensions::{
    BUILTIN_HORSIE_SESSION_ID, LEGACY_TI_SESSION_ID, ROOT_SPACE_ID, prepare_bridge_context,
};
use horsie_server::runtime::ServerState;
use horsie_server::{ServerConfig, start_server};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "test-token";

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

fn call(name: &str, args: Value) -> ToolCall {
    ToolCall {
        id: horsie_core::new_id(),
        name: name.to_string(),
        arguments: args,
        provider_meta: Default::default(),
    }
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

/// Inserts a pre-single-maintainer extra bot (and its `is_bot = 1` session) via `sqlite3`.
fn insert_legacy_bot(data_dir: &std::path::Path, bot_id: &str, space_id: &str) -> String {
    let session_id = format!("bot-{bot_id}");
    let now = chrono::Utc::now().to_rfc3339();
    let bot_dir = data_dir.join("bots").join(bot_id);
    let sql = format!(
        "INSERT INTO sessions (id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path, message_count, is_bot) \
         VALUES ('{session_id}', '{space_id}', 'Legacy', '{now}', '{now}', '', '', '', 0, 1); \
         INSERT INTO bots (id, space_id, name, icon, session_id, bot_dir, paused, created_at, updated_at) \
         VALUES ('{bot_id}', '{space_id}', 'Legacy', '🤖', '{session_id}', '{}', 0, '{now}', '{now}');",
        bot_dir.display()
    );
    let status = std::process::Command::new("sqlite3")
        .arg(horsie_core::resolve_db_path(data_dir))
        .arg(sql)
        .status()
        .expect("run sqlite3");
    assert!(status.success(), "sqlite3 insert failed");
    session_id
}

fn spawn_subagent(state: &ServerState, parent_sid: &str, space_id: &str) -> String {
    let now = chrono::Utc::now();
    state
        .store
        .create_subagent_session(&SessionMeta {
            id: horsie_core::new_id(),
            space_id: space_id.to_string(),
            parent_session_id: Some(parent_sid.to_string()),
            parent_tool_call_id: None,
            title: "sub".into(),
            created_at: now,
            updated_at: now,
            provider_id: "demo".into(),
            model_id: "demo-1".into(),
            target: AgentTarget::native("demo", "demo-1"),
            external_session_id: None,
            jsonl_path: PathBuf::new(),
            message_count: 0,
            archived_at: None,
        })
        .expect("create subagent")
        .id
}

async fn visible_tools(state: &Arc<ServerState>, sid: &str) -> Vec<String> {
    let mut req = ModelRequest {
        model: "test".into(),
        system_prompt: None,
        messages: vec![],
        tools: state.agent.extensions.tools.definitions(),
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        provider_options: Default::default(),
    };
    for hook in state.agent.extensions.hooks() {
        let _ = hook
            .before_model_request(sid, &mut req)
            .await
            .expect("before_model_request");
    }
    req.tools.into_iter().map(|t| t.name).collect()
}

async fn bridge_tools(state: &Arc<ServerState>, sid: &str) -> Vec<String> {
    prepare_bridge_context(&state.agent.extensions, sid, None, None)
        .await
        .expect("prepare_bridge_context")
        .bridge_tools
        .iter()
        .map(|t| t.definition().name)
        .collect()
}

async fn hook_allows(state: &Arc<ServerState>, sid: &str, mut c: ToolCall) -> bool {
    for hook in state.agent.extensions.hooks() {
        if let HookAction::Block(_) = hook
            .before_tool_call(sid, &mut c)
            .await
            .expect("before_tool_call")
        {
            return false;
        }
    }
    true
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Root,
    Maintainer,
    Coding,
    LegacyBot,
    Orphan,
}

#[cfg(unix)] // Unix-only: drives gate hooks through /bin/sh and needs the sqlite3 CLI (#HorsieDev/211)
#[tokio::test]
async fn caller_scope_gate_matrix_across_hooks_and_bridge() {
    let dir = TempDir::new("horsie-session-identity");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some(TOKEN.to_string()),
    ))
    .await
    .expect("start server");
    let state = handle.state.clone();
    let store = state.store.clone();
    store
        .ensure_builtin_ti_bot(ThinkingLevel::Medium)
        .expect("ensure root bot");

    let space = store.create_space("Alpha").expect("space");
    let maintainer = store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("maintainer");

    // I-1: a maintainer created over `POST /api/v1/bots` (session id `bot-<uuid>`).
    let api_space = store.create_space("Beta").expect("space");
    let resp = reqwest::Client::new()
        .post(format!("{}/api/v1/bots", handle.base_url()))
        .bearer_auth(TOKEN)
        .json(&horsie_api::bots::CreateBotRequest::new(
            api_space.id.clone(),
            "Beta Bot".to_string(),
            None,
            None,
            None,
            None,
        ))
        .send()
        .await
        .expect("POST /bots");
    assert!(resp.status().is_success(), "status: {}", resp.status());
    let api_bot: horsie_api::bots::Bot = resp.json().await.expect("bot json");
    let api_bot_sid = store
        .get_bot(&api_bot.id)
        .expect("get bot")
        .expect("bot row")
        .session_id;
    assert!(!api_bot_sid.starts_with("bot-space-bot-"));

    let coding = store
        .create_session_in_space(&space.id, Some("coding".into()), "demo", "demo-1")
        .expect("coding");
    let legacy_sid = insert_legacy_bot(&dir.0, "legacy-root-extra", ROOT_SPACE_ID);

    let root_sub = spawn_subagent(&state, BUILTIN_HORSIE_SESSION_ID, ROOT_SPACE_ID);
    let maint_sub = spawn_subagent(&state, &maintainer.session_id, &space.id);
    let coding_sub = spawn_subagent(&state, &coding.id, &space.id);
    let legacy_sub = spawn_subagent(&state, &legacy_sid, ROOT_SPACE_ID);
    let orphan_sub = spawn_subagent(&state, "missing-parent", &space.id);

    let cases: Vec<(&str, String, Kind)> = vec![
        ("root bot", BUILTIN_HORSIE_SESSION_ID.to_string(), Kind::Root),
        ("root bot (legacy id)", LEGACY_TI_SESSION_ID.to_string(), Kind::Root),
        ("space maintainer", maintainer.session_id.clone(), Kind::Maintainer),
        ("API-created maintainer (I-1)", api_bot_sid.clone(), Kind::Maintainer),
        ("coding session", coding.id.clone(), Kind::Coding),
        ("root bot subagent", root_sub.clone(), Kind::Coding),
        ("maintainer subagent", maint_sub.clone(), Kind::Coding),
        ("coding subagent", coding_sub.clone(), Kind::Coding),
        ("extra root-space bot (I-4)", legacy_sid.clone(), Kind::LegacyBot),
        ("legacy bot subagent (I-3)", legacy_sub.clone(), Kind::LegacyBot),
        ("orphan session", "orphan-session-xyz".to_string(), Kind::Orphan),
        ("orphan subagent", orphan_sub.clone(), Kind::Orphan),
    ];

    for (label, sid, kind) in &cases {
        let (admin, space_tools, sessions, memory, secrets, bot_inbox) = match kind {
            Kind::Root => (true, true, true, true, true, true),
            Kind::Maintainer => (false, true, true, true, true, true),
            Kind::Coding => (false, true, false, true, true, false),
            Kind::LegacyBot => (false, false, false, true, false, !label.contains("subagent")),
            Kind::Orphan => (false, false, false, false, false, false),
        };
        let expect = [
            ("horsie_settings", admin),
            ("space_issues", space_tools),
            ("horsie_page", space_tools),
            ("horsie_user_inbox", space_tools),
            ("space_sessions", sessions),
            ("horsie_memory", memory),
            ("horsie_plugins", memory),
            ("horsie_secrets", secrets),
            ("bot_inbox", bot_inbox),
        ];
        let visible = visible_tools(&state, sid).await;
        let bridged = bridge_tools(&state, sid).await;
        for (tool, allowed) in expect {
            assert_eq!(
                visible.iter().any(|t| t == tool),
                allowed,
                "{label}: model-request visibility of {tool}"
            );
            assert_eq!(
                bridged.iter().any(|t| t == tool),
                allowed,
                "{label}: prepare_bridge_context visibility of {tool}"
            );
        }

        // before_tool_call gates.
        assert_eq!(
            hook_allows(&state, sid, call("horsie_settings", json!({ "action": "get" }))).await,
            admin,
            "{label}: horsie_settings call"
        );
        assert_eq!(
            hook_allows(&state, sid, call("space_issues", json!({ "action": "list" }))).await,
            space_tools,
            "{label}: space_issues call"
        );
        assert_eq!(
            hook_allows(&state, sid, call("horsie_page", json!({ "action": "list" }))).await,
            space_tools,
            "{label}: horsie_page call"
        );
        assert_eq!(
            hook_allows(&state, sid, call("horsie_user_inbox", json!({ "action": "list" }))).await,
            space_tools,
            "{label}: horsie_user_inbox call"
        );
        assert_eq!(
            hook_allows(&state, sid, call("horsie_secrets", json!({ "action": "list" }))).await,
            secrets,
            "{label}: horsie_secrets list"
        );
        assert_eq!(
            hook_allows(
                &state,
                sid,
                call("horsie_secrets", json!({ "action": "declare", "name": "x.y" }))
            )
            .await,
            secrets,
            "{label}: horsie_secrets declare"
        );
        // Writes are root-only (Horsie-recorded root subagents are not root).
        for action in ["upsert", "set_command", "clear", "delete", "audit"] {
            assert_eq!(
                hook_allows(
                    &state,
                    sid,
                    call("horsie_secrets", json!({ "action": action, "name": "x.y" }))
                )
                .await,
                matches!(kind, Kind::Root),
                "{label}: horsie_secrets {action}"
            );
        }
        // Space memory writes: coding sessions (and their/maintainer/root subagents) only.
        assert_eq!(
            hook_allows(
                &state,
                sid,
                call(
                    "horsie_memory",
                    json!({ "action": "write", "scope": "space", "path": "x.md", "content": "x" })
                )
            )
            .await,
            matches!(kind, Kind::Coding),
            "{label}: horsie_memory space write"
        );
        // Plugins: space scope for coding callers only, bot scope for bots only.
        assert_eq!(
            hook_allows(
                &state,
                sid,
                call("horsie_plugins", json!({ "action": "list", "scope": "space" }))
            )
            .await,
            matches!(kind, Kind::Coding),
            "{label}: horsie_plugins space scope"
        );
    }

    // I-3: the legacy bot subagent's memory/plugin scope is its parent bot's profile.
    assert!(
        hook_allows(
            &state,
            &legacy_sub,
            call("horsie_memory", json!({ "action": "list", "scope": "bot" }))
        )
        .await
    );

    // I-4: root-only `bot_inbox` settings are refused to the extra root-space bot.
    let bot_inbox = state
        .agent
        .extensions
        .tools
        .get("bot_inbox")
        .expect("bot_inbox tool");
    let args = json!({ "action": "update_settings", "forward_min_severity": "urgent" });
    let legacy_res = bot_inbox
        .execute(&call("bot_inbox", args.clone()), &tool_ctx(&legacy_sid))
        .await
        .expect("execute");
    assert!(legacy_res.is_error, "extra root-space bot: {}", result_text(&legacy_res));
    let root_res = bot_inbox
        .execute(&call("bot_inbox", args), &tool_ctx(BUILTIN_HORSIE_SESSION_ID))
        .await
        .expect("execute");
    assert!(!root_res.is_error, "root bot: {}", result_text(&root_res));

    // I-2: bot backing sessions cannot be deleted/archived via `horsie_sessions` or HTTP.
    let sessions_tool = state
        .agent
        .extensions
        .tools
        .get("horsie_sessions")
        .expect("horsie_sessions tool");
    let client = reqwest::Client::new();
    for sid in [
        maintainer.session_id.as_str(),
        api_bot_sid.as_str(),
        legacy_sid.as_str(),
        BUILTIN_HORSIE_SESSION_ID,
    ] {
        for action in ["archive", "delete"] {
            let res = sessions_tool
                .execute(
                    &call("horsie_sessions", json!({ "action": action, "session_id": sid })),
                    &tool_ctx(BUILTIN_HORSIE_SESSION_ID),
                )
                .await
                .expect("execute");
            assert!(res.is_error, "horsie_sessions {action} {sid}: {}", result_text(&res));
        }
        let del = client
            .delete(format!("{}/api/v1/sessions/{sid}", handle.base_url()))
            .bearer_auth(TOKEN)
            .send()
            .await
            .expect("DELETE");
        assert!(!del.status().is_success(), "DELETE {sid}: {}", del.status());
        let arch = client
            .post(format!("{}/api/v1/sessions/{sid}/archive", handle.base_url()))
            .bearer_auth(TOKEN)
            .send()
            .await
            .expect("archive");
        assert!(!arch.status().is_success(), "archive {sid}: {}", arch.status());
        assert!(
            store
                .resolve_session_identity(sid)
                .expect("resolve")
                .is_some_and(|id| id.is_any_bot()),
            "{sid}: bot must survive"
        );
    }
    // Ordinary sessions are still deletable over HTTP.
    let del = client
        .delete(format!("{}/api/v1/sessions/{}", handle.base_url(), coding.id))
        .bearer_auth(TOKEN)
        .send()
        .await
        .expect("DELETE coding");
    assert!(del.status().is_success(), "DELETE coding: {}", del.status());
}
