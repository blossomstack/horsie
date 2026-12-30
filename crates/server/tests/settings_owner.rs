use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;
use horsie_api::common::ThinkingLevel;
use horsie_api::events::ServerEvent;
use horsie_api::settings::{ProviderListResponse, Settings, UpdateSettingsRequest};
use horsie_core::{QuestionBroker, ToolCall, ToolContext, ToolResult};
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

async fn start(data: &TempDir) -> ServerHandle {
    start_server(ServerConfig::local_ephemeral(
        data.0.clone(),
        Some(TOKEN.to_string()),
    ))
    .await
    .expect("start server")
}

async fn call_tool(state: &ServerState, name: &str, arguments: serde_json::Value) -> ToolResult {
    let tool = state.extensions.tools.get(name).expect("tool registered");
    let call = ToolCall {
        id: format!("call-{name}"),
        name: name.to_string(),
        arguments,
        provider_meta: Default::default(),
    };
    let (events, _) = broadcast::channel(16);
    let ctx = ToolContext {
        session_id: horsie_extensions::BUILTIN_TI_SESSION_ID.to_string(),
        working_dir: std::env::temp_dir(),
        cancel: CancellationToken::new(),
        question_broker: QuestionBroker::new(),
        events,
        subagent_executor: None,
    };
    let res = tool.execute(&call, &ctx).await.expect("tool executes");
    assert!(!res.is_error, "{name} failed: {res:?}");
    res
}

async fn wait_settings_updated(rx: &mut broadcast::Receiver<ServerEvent>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Ok(ServerEvent::SettingsUpdated(_)) => return,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for SettingsUpdated");
}

async fn get_settings(handle: &ServerHandle) -> Settings {
    reqwest::Client::new()
        .get(format!("{}/api/v1/settings", handle.base_url()))
        .bearer_auth(TOKEN)
        .send()
        .await
        .expect("GET /settings")
        .json()
        .await
        .expect("settings json")
}

#[tokio::test]
async fn tool_change_is_visible_over_http_and_survives_a_later_patch() {
    let data = TempDir::new("ti-settings-owner");
    let handle = start(&data).await;
    let state = handle.state.clone();
    let mut events = state.event_tx.subscribe();

    call_tool(
        &state,
        "horsie_settings",
        json!({ "action": "update", "thinking_level": "high", "archive_retention_days": 9 }),
    )
    .await;
    wait_settings_updated(&mut events).await;

    let seen = get_settings(&handle).await;
    assert_eq!(seen.thinking_level, ThinkingLevel::High);
    assert_eq!(seen.archive_retention_days, 9);

    // PATCH another field; the tool's change must not be clobbered by a stale copy.
    let req = UpdateSettingsRequest::new(
        Some("light".to_string()),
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
    );
    let patched: Settings = reqwest::Client::new()
        .patch(format!("{}/api/v1/settings", handle.base_url()))
        .bearer_auth(TOKEN)
        .json(&req)
        .send()
        .await
        .expect("PATCH /settings")
        .json()
        .await
        .expect("settings json");
    assert_eq!(patched.theme, "light");
    assert_eq!(patched.thinking_level, ThinkingLevel::High);
    assert_eq!(patched.archive_retention_days, 9);

    // Settings are persisted in SQLite (`server_settings`) and never written to `settings.json`.
    assert!(!data.0.join("settings.json").exists());
    let stored_raw = state
        .store
        .get_server_setting(horsie_extensions::SERVER_SETTINGS_KEY)
        .expect("read server_settings")
        .expect("app_settings row exists");
    let stored: serde_json::Value =
        serde_json::from_str(&stored_raw).expect("server_settings JSON parses");
    assert_eq!(stored["theme"], "light");
    assert_eq!(stored["thinking_level"], "high");
    assert_eq!(stored["archive_retention_days"], 9);

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn provider_configured_by_tool_is_usable_without_restart() {
    let data = TempDir::new("ti-settings-provider");
    // An explicit unconfigured Anthropic section, so the env can't pre-configure it.
    std::fs::write(
        data.0.join("settings.json"),
        json!({
            "anthropic": {
                "base_url": "https://api.anthropic.com",
                "api_key": null,
                "models": ["claude-test-1"]
            }
        })
        .to_string(),
    )
    .expect("seed settings.json");
    let handle = start(&data).await;
    let state = handle.state.clone();
    assert!(state.providers.get("anthropic").is_err());

    let list_providers = || async {
        reqwest::Client::new()
            .get(format!("{}/api/v1/providers", handle.base_url()))
            .bearer_auth(TOKEN)
            .send()
            .await
            .expect("GET /providers")
            .json::<ProviderListResponse>()
            .await
            .expect("providers json")
    };
    assert!(!list_providers().await.providers.iter().any(|p| p.id == "anthropic"));

    call_tool(
        &state,
        "horsie_providers",
        json!({ "action": "update", "provider_id": "anthropic", "api_key": "sk-test" }),
    )
    .await;
    call_tool(
        &state,
        "horsie_models",
        json!({ "action": "add", "provider_id": "anthropic", "model_id": "claude-test-2" }),
    )
    .await;

    let provider = state.providers.get("anthropic").expect("anthropic registered live");
    let models: Vec<String> = provider.models().into_iter().map(|m| m.id).collect();
    assert_eq!(models, vec!["claude-test-1", "claude-test-2"]);
    assert_eq!(
        state.settings.anthropic().current_config().api_key.as_deref(),
        Some("sk-test")
    );
    let listed = list_providers().await;
    let anthropic = listed
        .providers
        .iter()
        .find(|p| p.id == "anthropic")
        .expect("anthropic listed");
    assert_eq!(anthropic.models.len(), 2);

    // Clearing the key takes the provider out again.
    call_tool(
        &state,
        "horsie_providers",
        json!({ "action": "update", "provider_id": "anthropic", "api_key": "" }),
    )
    .await;
    assert!(state.providers.get("anthropic").is_err());

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn fresh_db_defaults_and_round_trip_across_restart_without_settings_json() {
    let data = TempDir::new("ti-settings-restart");
    let handle = start(&data).await;

    let initial = get_settings(&handle).await;
    assert_eq!(initial.theme, "dark");
    assert_eq!(initial.thinking_level, ThinkingLevel::Medium);
    assert_eq!(initial.archive_retention_days, 30);
    assert!(!data.0.join("settings.json").exists());

    let req = UpdateSettingsRequest::new(
        Some("light".to_string()),
        Some(ThinkingLevel::High),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(12),
        None,
        None,
        None,
        None,
    );
    let updated: Settings = reqwest::Client::new()
        .patch(format!("{}/api/v1/settings", handle.base_url()))
        .bearer_auth(TOKEN)
        .json(&req)
        .send()
        .await
        .expect("PATCH /settings")
        .json()
        .await
        .expect("settings json");
    assert_eq!(updated.theme, "light");
    assert_eq!(updated.thinking_level, ThinkingLevel::High);
    assert_eq!(updated.archive_retention_days, 12);
    assert!(!data.0.join("settings.json").exists());

    handle.shutdown().await.expect("shutdown");

    // Restart server on the same data_dir: settings come back from SQLite, still no settings.json.
    let restarted = start(&data).await;
    let reloaded = get_settings(&restarted).await;
    assert_eq!(reloaded.theme, "light");
    assert_eq!(reloaded.thinking_level, ThinkingLevel::High);
    assert_eq!(reloaded.archive_retention_days, 12);
    assert!(!data.0.join("settings.json").exists());

    restarted.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn migrates_legacy_settings_json_once_and_does_not_overwrite_db_on_restart() {
    let data = TempDir::new("ti-settings-migrate");
    let legacy_path = data.0.join("settings.json");
    let legacy_json = json!({
        "theme": "light",
        "thinking_level": "high",
        "archive_retention_days": 15
    })
    .to_string();
    std::fs::write(&legacy_path, &legacy_json).expect("seed legacy settings.json");

    let handle = start(&data).await;
    let migrated = get_settings(&handle).await;
    assert_eq!(migrated.theme, "light");
    assert_eq!(migrated.thinking_level, ThinkingLevel::High);
    assert_eq!(migrated.archive_retention_days, 15);
    assert_eq!(
        std::fs::read_to_string(&legacy_path).expect("legacy backup"),
        legacy_json
    );

    // Mutate settings in DB via HTTP PATCH.
    let req = UpdateSettingsRequest::new(
        Some("dark".to_string()),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(45),
        None,
        None,
        None,
        None,
    );
    let patched: Settings = reqwest::Client::new()
        .patch(format!("{}/api/v1/settings", handle.base_url()))
        .bearer_auth(TOKEN)
        .json(&req)
        .send()
        .await
        .expect("PATCH /settings")
        .json()
        .await
        .expect("settings json");
    assert_eq!(patched.theme, "dark");
    assert_eq!(patched.archive_retention_days, 45);
    handle.shutdown().await.expect("shutdown");

    // Restart: stale settings.json on disk must NOT overwrite the updated DB row,
    // and settings.json itself must remain untouched as backup.
    let restarted = start(&data).await;
    let reloaded = get_settings(&restarted).await;
    assert_eq!(reloaded.theme, "dark");
    assert_eq!(reloaded.thinking_level, ThinkingLevel::High);
    assert_eq!(reloaded.archive_retention_days, 45);
    assert_eq!(
        std::fs::read_to_string(&legacy_path).expect("legacy backup unchanged"),
        legacy_json
    );

    restarted.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn fleet_maintainer_instructions_http_put_tool_gate_and_size_cap() {
    let data = TempDir::new("horsie-fleet-settings");
    let handle = start(&data).await;
    let state = handle.state.clone();
    let client = reqwest::Client::new();

    // 1. Default is empty string via GET /api/v1/settings and horsie_settings get.
    let initial = get_settings(&handle).await;
    assert_eq!(
        initial.fleet_maintainer_instructions_md.as_deref(),
        Some("")
    );

    // 2. Non-root bot / coding session is blocked from horsie_settings by ti.admin_tool_gate.
    let space = state.store.create_space("Alpha").expect("create space");
    let maintainer = state
        .store
        .ensure_space_bot(&space.id, horsie_core::ThinkingLevel::Medium)
        .expect("ensure space bot");
    let mut gate_call = horsie_core::ToolCall {
        id: "gate-test".to_string(),
        name: "horsie_settings".to_string(),
        arguments: json!({ "action": "get" }),
        provider_meta: Default::default(),
    };
    let mut blocked = false;
    for hook in state.agent.extensions.hooks() {
        let outcome = hook
            .before_tool_call(&maintainer.session_id, &mut gate_call)
            .await
            .expect("before_tool_call");
        if matches!(outcome, horsie_core::HookAction::Block(_)) {
            blocked = true;
            break;
        }
    }
    assert!(blocked, "space maintainer must be blocked from horsie_settings");

    // 3. PUT /api/v1/settings updates fleet instructions and persists to SQLite.
    let fleet_md = "Always keep secrets out of logs.";
    let put_req = UpdateSettingsRequest::new(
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
        Some(fleet_md.to_string()),
        None,
    );
    let put_resp = client
        .put(format!("{}/api/v1/settings", handle.base_url()))
        .bearer_auth(TOKEN)
        .json(&put_req)
        .send()
        .await
        .expect("PUT /settings");
    assert_eq!(put_resp.status(), reqwest::StatusCode::OK);
    let updated: Settings = put_resp.json().await.expect("decode Settings");
    assert_eq!(
        updated.fleet_maintainer_instructions_md.as_deref(),
        Some(fleet_md)
    );
    assert_eq!(
        state
            .store
            .get_fleet_maintainer_instructions()
            .expect("read store"),
        fleet_md
    );

    // 4. Rejects oversized payload (> 64 KiB) with 400 Bad Request.
    let too_big = "a".repeat(horsie_extensions::MAX_FLEET_MAINTAINER_INSTRUCTIONS_BYTES + 1);
    let bad_req = UpdateSettingsRequest::new(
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
        Some(too_big),
        None,
    );
    let bad_resp = client
        .put(format!("{}/api/v1/settings", handle.base_url()))
        .bearer_auth(TOKEN)
        .json(&bad_req)
        .send()
        .await
        .expect("PUT /settings too big");
    assert_eq!(bad_resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // 5. horsie_settings update from root bot updates fleet instructions and is visible via GET.
    let tool_md = "Updated via horsie_settings tool.";
    call_tool(
        &state,
        "horsie_settings",
        json!({ "action": "update", "fleet_maintainer_instructions_md": tool_md }),
    )
    .await;
    let after_tool = get_settings(&handle).await;
    assert_eq!(
        after_tool.fleet_maintainer_instructions_md.as_deref(),
        Some(tool_md)
    );
    assert_eq!(
        state
            .store
            .get_fleet_maintainer_instructions()
            .expect("read store after tool"),
        tool_md
    );

    // 6. Existing Space Maintainer receives the updated block via prepare_bridge_context.
    let bridge = horsie_extensions::prepare_bridge_context(
        &state.agent.extensions,
        &maintainer.session_id,
        None,
        None,
    )
    .await
    .expect("prepare_bridge_context");
    assert!(
        bridge
            .system_prompt
            .as_deref()
            .unwrap_or("")
            .contains(&format!(
                "<fleet_maintainer_instructions>\n{tool_md}\n</fleet_maintainer_instructions>"
            ))
    );

    handle.shutdown().await.expect("shutdown");
}
