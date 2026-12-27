use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;
use ti_api::common::ThinkingLevel;
use ti_api::events::ServerEvent;
use ti_api::settings::{ProviderListResponse, Settings, UpdateSettingsRequest};
use ti_core::{QuestionBroker, ToolCall, ToolContext, ToolResult};
use ti_server::runtime::ServerState;
use ti_server::{ServerConfig, ServerHandle, start_server};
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
        session_id: ti_extensions::BUILTIN_TI_SESSION_ID.to_string(),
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
        "ti_settings",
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

    let on_disk: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(data.0.join("settings.json")).expect("settings.json"),
    )
    .expect("settings.json parses");
    assert_eq!(on_disk["theme"], "light");
    assert_eq!(on_disk["thinking_level"], "high");
    assert_eq!(on_disk["archive_retention_days"], 9);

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
        "ti_providers",
        json!({ "action": "update", "provider_id": "anthropic", "api_key": "sk-test" }),
    )
    .await;
    call_tool(
        &state,
        "ti_models",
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
        "ti_providers",
        json!({ "action": "update", "provider_id": "anthropic", "api_key": "" }),
    )
    .await;
    assert!(state.providers.get("anthropic").is_err());

    handle.shutdown().await.expect("shutdown");
}
