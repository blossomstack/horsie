use reqwest::Client;
use std::path::PathBuf;
use std::sync::Arc;
use horsie_api::common::HealthResponse;
use horsie_core::{
    Extension, ExtensionContext, ModelRequest, Result, Tool, ToolCall, ToolContext,
    ToolDefinition, ToolResult,
};
use horsie_server::runtime::{COMPUTER_CONTROL_TOOL_NAME, ServerState};
use horsie_server::{ServerConfig, ServerHandle, start_server, start_server_with_state};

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

/// Stands in for the desktop app's extension: only the tool name matters to the server.
struct FakeComputerControl;

#[async_trait::async_trait]
impl Tool for FakeComputerControl {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: COMPUTER_CONTROL_TOOL_NAME.to_string(),
            description: "fake".to_string(),
            input_schema: serde_json::json!({ "type": "object" }),
        }
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
        Ok(ToolResult::text(&call.id, &call.name, "ok"))
    }
}

impl Extension for FakeComputerControl {
    fn id(&self) -> &str {
        "test.fake_computer_control"
    }

    fn name(&self) -> &str {
        "Fake Computer Control"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_tool(Arc::new(FakeComputerControl));
        Ok(())
    }
}

const TOKEN: &str = "computer-control-test-token";

/// Tools a session in a computer-control-enabled space would be offered.
async fn visible_tools(state: &ServerState) -> Vec<String> {
    let space = state.store.create_space("Desktop").expect("create space");
    state
        .store
        .set_space_computer_control(&space.id, true)
        .expect("enable computer control");
    let session = state
        .store
        .create_session_in_space(&space.id, Some("s".into()), "demo", "demo-1")
        .expect("create session");
    let mut request = ModelRequest {
        model: "demo-1".into(),
        system_prompt: None,
        messages: vec![],
        tools: state.extensions.tools.definitions(),
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        provider_options: Default::default(),
    };
    for hook in state.extensions.hooks() {
        hook.before_model_request(&session.id, &mut request)
            .await
            .expect("hook runs");
    }
    request.tools.into_iter().map(|t| t.name).collect()
}

async fn health(handle: &ServerHandle) -> HealthResponse {
    Client::new()
        .get(format!("{}/api/v1/health", handle.base_url()))
        .bearer_auth(TOKEN)
        .send()
        .await
        .expect("send health")
        .json()
        .await
        .expect("parse health")
}

/// `PUT /spaces/:id/permissions` with `computer_control_enabled`; returns the status code.
async fn put_computer_control(handle: &ServerHandle, space_id: &str, enabled: bool) -> u16 {
    Client::new()
        .put(format!(
            "{}/api/v1/spaces/{space_id}/permissions",
            handle.base_url()
        ))
        .bearer_auth(TOKEN)
        .json(&horsie_api::spaces::UpdateSpacePermissionsRequest::new(
            Some(enabled),
            None,
        ))
        .send()
        .await
        .expect("send permissions")
        .status()
        .as_u16()
}

#[tokio::test]
async fn computer_control_can_only_be_turned_on_where_the_tool_is_registered() {
    let data = TempDir::new("ti-srv-cc-toggle");
    let handle = start_server(ServerConfig::local_ephemeral(
        data.0.clone(),
        Some(TOKEN.to_string()),
    ))
    .await
    .expect("start server");
    let space = handle.state.store.create_space("Toggle").expect("space");

    assert_eq!(put_computer_control(&handle, &space.id, true).await, 400);
    assert_eq!(put_computer_control(&handle, &space.id, false).await, 200);
    // Already on (e.g. a data dir from a Mac): re-sending it is accepted, and it can be
    // turned off.
    handle
        .state
        .store
        .set_space_computer_control(&space.id, true)
        .expect("enable directly");
    assert_eq!(put_computer_control(&handle, &space.id, true).await, 200);
    assert_eq!(put_computer_control(&handle, &space.id, false).await, 200);
    handle.shutdown().await.expect("shutdown");

    let data = TempDir::new("ti-srv-cc-toggle-embedded");
    let state = ServerState::initialize(data.0.clone(), |_store| {
        vec![Arc::new(FakeComputerControl) as Arc<dyn Extension>]
    })
    .expect("initialize");
    let handle = start_server_with_state(
        ServerConfig::local_ephemeral(data.0.clone(), Some(TOKEN.to_string())),
        state,
    )
    .await
    .expect("start server");
    let space = handle.state.store.create_space("Toggle").expect("space");
    assert_eq!(put_computer_control(&handle, &space.id, true).await, 200);
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn headless_server_offers_no_computer_control() {
    let data = TempDir::new("ti-srv-cc-headless");
    let handle = start_server(ServerConfig::local_ephemeral(
        data.0.clone(),
        Some(TOKEN.to_string()),
    ))
    .await
    .expect("start server");

    let visible = visible_tools(&handle.state).await;
    assert!(!visible.is_empty());
    assert!(
        !visible.iter().any(|t| t == COMPUTER_CONTROL_TOOL_NAME),
        "headless server offered computer control: {visible:?}"
    );
    assert!(!health(&handle).await.capabilities.computer_control);

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn embedder_computer_control_registers_before_metrics_and_plugin_hooks() {
    let data = TempDir::new("ti-srv-cc-embedded");
    let state = ServerState::initialize(data.0.clone(), |_store| {
        vec![Arc::new(FakeComputerControl) as Arc<dyn Extension>]
    })
    .expect("initialize");
    let handle = start_server_with_state(
        ServerConfig::local_ephemeral(data.0.clone(), Some(TOKEN.to_string())),
        state,
    )
    .await
    .expect("start server");

    let names = handle.state.extensions.extension_names();
    let tail: Vec<&str> = names
        .iter()
        .rev()
        .take(3)
        .rev()
        .map(String::as_str)
        .collect();
    assert_eq!(
        tail,
        [
            "Fake Computer Control",
            "Metrics Telemetry (Token Usage, Cost & Productivity)",
            "Plugin Lifecycle Hooks (hooks/hooks.json)",
        ],
        "unexpected extension order: {names:?}"
    );
    let visible = visible_tools(&handle.state).await;
    assert!(visible.iter().any(|t| t == COMPUTER_CONTROL_TOOL_NAME));
    assert!(health(&handle).await.capabilities.computer_control);

    handle.shutdown().await.expect("shutdown");
}
