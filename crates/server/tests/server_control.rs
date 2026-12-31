//! Integration tests for Horsie root bot server status & lifecycle control (`#HorsieDev/9`).

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use horsie_core::{
    AgentRunConfig, AgentTarget, ApprovalDecision, ClassifierConfig, ContentBlock, HookAction,
    ModelCapabilities, ModelEventStream, ModelInfo, ModelProvider, ModelRequest, ModelStreamEvent,
    PermissionMode, QuestionBroker, ROOT_SPACE_ID, Result, StopReason, ThinkingLevel, ToolCall,
    ToolContext, ToolResult, ToolRisk,
};
use horsie_extensions::BUILTIN_TI_SESSION_ID;
use horsie_server::runtime::ServerState;
use horsie_server::server_control::{
    ControlActionOutcome, DeployRequest, RestartRequest, ServerControlExecutor, ServerRunMode,
    TI_SERVER_CONTROL_TOOL_NAME, TI_SERVER_STATUS_TOOL_NAME,
};
use tokio::sync::{Notify, broadcast};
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

fn tool_result_text(res: &ToolResult) -> String {
    res.content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn run_before_model_request(
    state: &Arc<ServerState>,
    session_id: &str,
    req: &mut ModelRequest,
) {
    for hook in state.extensions.hooks() {
        let _ = hook.before_model_request(session_id, req).await;
    }
}

async fn run_before_tool_call(
    state: &Arc<ServerState>,
    session_id: &str,
    call: &mut ToolCall,
) -> HookAction {
    for hook in state.extensions.hooks() {
        match hook.before_tool_call(session_id, call).await.unwrap() {
            HookAction::Continue => {}
            block @ HookAction::Block(_) => return block,
        }
    }
    HookAction::Continue
}

/// Mock executor that records restart & deploy calls without killing the test process.
#[derive(Default)]
struct RecordingExecutor {
    restarts: Mutex<Vec<RestartRequest>>,
    deploys: Mutex<Vec<DeployRequest>>,
}

impl RecordingExecutor {
    fn restarts(&self) -> Vec<RestartRequest> {
        self.restarts.lock().unwrap().clone()
    }

    fn deploys(&self) -> Vec<DeployRequest> {
        self.deploys.lock().unwrap().clone()
    }
}

#[async_trait]
impl ServerControlExecutor for RecordingExecutor {
    async fn restart(&self, req: RestartRequest) -> std::result::Result<ControlActionOutcome, String> {
        self.restarts.lock().unwrap().push(req.clone());
        Ok(ControlActionOutcome {
            message: format!("mock restart (force={})", req.force),
            detail: Some(json!({ "mock": true, "force": req.force })),
        })
    }

    async fn deploy(&self, req: DeployRequest) -> std::result::Result<ControlActionOutcome, String> {
        self.deploys.lock().unwrap().push(req.clone());
        Ok(ControlActionOutcome {
            message: format!("mock deploy ref={} (force={})", req.git_ref, req.force),
            detail: Some(json!({ "mock": true, "ref": req.git_ref, "force": req.force })),
        })
    }
}

/// Provider whose turn stays open until `release` is notified.
struct GatedProvider {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl ModelProvider for GatedProvider {
    fn id(&self) -> &str {
        "gated-test"
    }

    fn name(&self) -> &str {
        "Gated Test Provider"
    }

    fn models(&self) -> Vec<ModelInfo> {
        vec![ModelInfo {
            id: "gated-1".to_string(),
            name: "Gated 1".to_string(),
            provider_id: "gated-test".to_string(),
            context_window: Some(32_000),
            capabilities: ModelCapabilities::default(),
        }]
    }

    async fn stream(
        &self,
        _request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelEventStream> {
        self.started.notify_waiters();
        tokio::select! {
            _ = self.release.notified() => {}
            _ = cancel.cancelled() => {}
        }
        let events = vec![
            Ok(ModelStreamEvent::TextDelta("done".to_string())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ];
        Ok(futures::stream::iter(events).boxed())
    }
}

/// Provider that emits one `ti_server_control` tool call on the first request, then finishes.
struct ControlCallingProvider {
    called_once: std::sync::atomic::AtomicBool,
    args: Value,
}

#[async_trait]
impl ModelProvider for ControlCallingProvider {
    fn id(&self) -> &str {
        "control-caller"
    }

    fn name(&self) -> &str {
        "Control Caller Provider"
    }

    fn models(&self) -> Vec<ModelInfo> {
        vec![ModelInfo {
            id: "caller-1".to_string(),
            name: "Caller 1".to_string(),
            provider_id: "control-caller".to_string(),
            context_window: Some(32_000),
            capabilities: ModelCapabilities::default(),
        }]
    }

    async fn stream(
        &self,
        _request: ModelRequest,
        _cancel: CancellationToken,
    ) -> Result<ModelEventStream> {
        let first = !self
            .called_once
            .swap(true, std::sync::atomic::Ordering::SeqCst);
        let events = if first {
            vec![
                Ok(ModelStreamEvent::ToolCallStart {
                    id: "tc-server-control".to_string(),
                    name: TI_SERVER_CONTROL_TOOL_NAME.to_string(),
                }),
                Ok(ModelStreamEvent::ToolCallArgsDelta {
                    id: "tc-server-control".to_string(),
                    delta: self.args.to_string(),
                }),
                Ok(ModelStreamEvent::ToolCallEnd {
                    id: "tc-server-control".to_string(),
                }),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::ToolUse,
                }),
            ]
        } else {
            vec![
                Ok(ModelStreamEvent::TextDelta("finished".to_string())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ]
        };
        Ok(futures::stream::iter(events).boxed())
    }
}

async fn execute_tool_raw(
    state: &Arc<ServerState>,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> ToolResult {
    let tool = state
        .extensions
        .tools
        .get(tool_name)
        .expect("tool registered");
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
    tool.execute(&call, &ctx).await.expect("tool execute")
}

fn make_agent_config(
    session_id: &str,
    working_dir: PathBuf,
    permission_mode: PermissionMode,
    unattended: bool,
) -> AgentRunConfig {
    AgentRunConfig {
        session_id: session_id.to_string(),
        provider_id: "control-caller".to_string(),
        model_id: "caller-1".to_string(),
        working_dir,
        system_prompt: None,
        max_tokens: None,
        temperature: None,
        thinking_level: Some(ThinkingLevel::Off),
        max_subagents: 1,
        permission_mode,
        unattended,
        classifier: ClassifierConfig::default(),
        allowed_tools: None,
    }
}

#[tokio::test]
async fn role_gating_restricts_server_tools_strictly_to_ti_bot() {
    let dir = TempDir::new("ti-server-control-gating");
    let state = ServerState::initialize(dir.0.clone(), |_| Vec::new()).expect("init server");
    let executor = Arc::new(RecordingExecutor::default());
    state.set_server_control_executor(executor.clone());

    let space = state
        .store
        .create_space("ProjectAlpha")
        .expect("create space");
    let maintainer = state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("create space maintainer");
    let regular = state
        .store
        .create_session_with_target(
            &space.id,
            Some("Coding".to_string()),
            AgentTarget::native("static", "m1"),
        )
        .expect("create regular session");

    let all_tools = state.extensions.tools.definitions();
    let make_req = || ModelRequest {
        model: "m1".to_string(),
        system_prompt: None,
        messages: Vec::new(),
        tools: all_tools.clone(),
        max_tokens: None,
        temperature: None,
        thinking_level: Some(ThinkingLevel::Off),
        provider_options: Default::default(),
    };

    // 1. Horsie root bot sees both tools and passes before_tool_call.
    let mut ti_req = make_req();
    run_before_model_request(&state, BUILTIN_TI_SESSION_ID, &mut ti_req).await;
    assert!(
        ti_req
            .tools
            .iter()
            .any(|t| t.name == TI_SERVER_STATUS_TOOL_NAME),
        "Horsie root bot must see ti_server_status"
    );
    assert!(
        ti_req
            .tools
            .iter()
            .any(|t| t.name == TI_SERVER_CONTROL_TOOL_NAME),
        "Horsie root bot must see ti_server_control"
    );

    let mut ti_call = ToolCall {
        id: "c1".into(),
        name: TI_SERVER_STATUS_TOOL_NAME.into(),
        arguments: json!({}),
        provider_meta: Default::default(),
    };
    assert!(matches!(
        run_before_tool_call(&state, BUILTIN_TI_SESSION_ID, &mut ti_call).await,
        HookAction::Continue
    ));
    let ti_res =
        execute_tool_raw(&state, BUILTIN_TI_SESSION_ID, TI_SERVER_STATUS_TOOL_NAME, json!({})).await;
    assert!(!ti_res.is_error, "Horsie root bot must be able to execute ti_server_status");

    // 2. Non-root space maintainer and regular session must NOT see or call either tool.
    for (label, sid) in [
        ("non-root maintainer", maintainer.session_id.as_str()),
        ("regular session", regular.id.as_str()),
    ] {
        let mut req = make_req();
        run_before_model_request(&state, sid, &mut req).await;
        assert!(
            !req.tools
                .iter()
                .any(|t| t.name == TI_SERVER_STATUS_TOOL_NAME),
            "{label} must not see ti_server_status"
        );
        assert!(
            !req.tools
                .iter()
                .any(|t| t.name == TI_SERVER_CONTROL_TOOL_NAME),
            "{label} must not see ti_server_control"
        );

        for tool_name in [TI_SERVER_STATUS_TOOL_NAME, TI_SERVER_CONTROL_TOOL_NAME] {
            let mut call = ToolCall {
                id: "c-deny".into(),
                name: tool_name.into(),
                arguments: json!({"action": "restart"}),
                provider_meta: Default::default(),
            };
            let action = run_before_tool_call(&state, sid, &mut call).await;
            assert!(
                matches!(action, HookAction::Block(_)),
                "{label} must be blocked from calling {tool_name}"
            );

            // Even direct execute() enforces the Ti-bot-only gate.
            let direct =
                execute_tool_raw(&state, sid, tool_name, json!({"action": "restart"})).await;
            assert!(
                direct.is_error,
                "{label} direct execute of {tool_name} must fail"
            );
        }
    }

    assert!(executor.restarts().is_empty());
    state.graceful_shutdown().await;
}

#[tokio::test]
async fn ti_server_status_reports_metadata_runtimes_and_running_sessions() {
    let dir = TempDir::new("ti-server-control-status");
    let state = ServerState::initialize(dir.0.clone(), |_| Vec::new()).expect("init server");

    let status_tool = state
        .extensions
        .tools
        .get(TI_SERVER_STATUS_TOOL_NAME)
        .expect("ti_server_status registered");
    assert_eq!(status_tool.risk(), ToolRisk::ReadOnly);
    assert!(
        status_tool
            .confirmation_required(&ToolCall {
                id: "c".into(),
                name: TI_SERVER_STATUS_TOOL_NAME.into(),
                arguments: json!({}),
                provider_meta: Default::default(),
            })
            .is_none()
    );

    state
        .store
        .ensure_space_bot(ROOT_SPACE_ID, ThinkingLevel::Medium)
        .expect("ensure Horsie root bot");

    let space = state
        .store
        .create_space("WorkSpace")
        .expect("create space");
    let sess = state
        .store
        .create_session_with_target(
            &space.id,
            Some("Active Coding".to_string()),
            AgentTarget::native("static", "m1"),
        )
        .expect("create session");

    // Mark both the coding session and Horsie root bot as running.
    {
        let mut runs = state.active_runs.lock().unwrap();
        runs.insert(sess.id.clone(), CancellationToken::new());
        runs.insert(BUILTIN_TI_SESSION_ID.to_string(), CancellationToken::new());
    }

    // Default mode is headless_server.
    let res =
        execute_tool_raw(&state, BUILTIN_TI_SESSION_ID, TI_SERVER_STATUS_TOOL_NAME, json!({})).await;
    assert!(!res.is_error, "status failed: {:?}", res.content);
    let payload: Value = serde_json::from_str(&tool_result_text(&res)).expect("valid json");

    assert_eq!(payload["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(payload["pid"], std::process::id());
    assert!(payload["uptime_secs"].is_u64());
    assert_eq!(payload["mode"], "headless_server");
    assert_eq!(payload["state"]["draining"], false);
    assert_eq!(payload["state"]["restarting"], false);
    assert!(
        payload["runtimes"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|r| r["runtime_id"] == horsie_core::RUNTIME_NATIVE)),
        "runtimes should include native runtime: {payload}"
    );
    assert_eq!(payload["running_sessions"]["total"], 2);
    let by_space = payload["running_sessions"]["by_space"]
        .as_array()
        .expect("by_space array");
    assert!(
        by_space.iter().any(|s| s["space_id"] == ROOT_SPACE_ID),
        "should group Horsie root bot under root space"
    );
    assert!(
        by_space.iter().any(|s| s["space_id"] == space.id
            && s["sessions"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|x| x["session_id"] == sess.id))),
        "should group coding session under WorkSpace"
    );

    // Switch mode to DesktopLocal and verify status reflects it.
    state.set_server_mode(ServerRunMode::DesktopLocal);
    let res2 =
        execute_tool_raw(&state, BUILTIN_TI_SESSION_ID, TI_SERVER_STATUS_TOOL_NAME, json!({})).await;
    let payload2: Value = serde_json::from_str(&tool_result_text(&res2)).expect("valid json");
    assert_eq!(payload2["mode"], "desktop_local");

    state.active_runs.lock().unwrap().clear();
    state.graceful_shutdown().await;
}

#[tokio::test]
async fn ti_server_control_restart_waits_for_active_turn_and_rejects_new_turns_with_503() {
    let dir = TempDir::new("ti-server-control-drain-ok");
    let state = ServerState::initialize(dir.0.clone(), |_| Vec::new()).expect("init server");
    let executor = Arc::new(RecordingExecutor::default());
    state.set_server_control_executor(executor.clone());

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    state.providers.register(Arc::new(GatedProvider {
        started: started.clone(),
        release: release.clone(),
    }));

    let space = state
        .store
        .create_space("DrainSpace")
        .expect("create space");
    let busy_sess = state
        .store
        .create_session_with_target(
            &space.id,
            Some("Busy Session".to_string()),
            AgentTarget::native("gated-test", "gated-1"),
        )
        .expect("create busy session");
    let other_sess = state
        .store
        .create_session_with_target(
            &space.id,
            Some("Other Session".to_string()),
            AgentTarget::native("gated-test", "gated-1"),
        )
        .expect("create other session");

    // Start a real turn in `busy_sess` and wait until the provider is mid-turn.
    let started_fut = started.notified();
    tokio::pin!(started_fut);
    started_fut.as_mut().enable();
    state
        .send_or_queue_message(&busy_sess.id, "hello".to_string(), None, false)
        .expect("start busy turn");
    tokio::time::timeout(Duration::from_secs(5), started_fut)
        .await
        .expect("busy turn started");

    // Simulate Horsie root bot itself being mid-turn (must NOT block its own restart).
    state
        .active_runs
        .lock()
        .unwrap()
        .insert(BUILTIN_TI_SESSION_ID.to_string(), CancellationToken::new());

    // Launch safe restart in the background; it must wait for `busy_sess` to finish.
    let restart_state = state.clone();
    let restart_task = tokio::spawn(async move {
        execute_tool_raw(
            &restart_state,
            BUILTIN_TI_SESSION_ID,
            TI_SERVER_CONTROL_TOOL_NAME,
            json!({
                "action": "restart",
                "force": false,
                "drain_timeout_secs": 10
            }),
        )
        .await
    });

    // Wait until draining flag is active.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !state.is_draining() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected server to enter draining state"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // While draining, restart executor must not have fired yet, and send_message returns 503.
    assert!(executor.restarts().is_empty());
    let send_err = horsie_server::routes::sessions::send_message(
        axum::extract::State(state.clone()),
        axum::extract::Path(other_sess.id.clone()),
        axum::Json(horsie_api::sessions::SendMessageRequest::new(
            "should be rejected".to_string(),
            None,
            None,
            None,
        )),
    )
    .await
    .expect_err("new turns must be rejected while draining");
    assert_eq!(
        send_err.status,
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "new turns must be rejected with 503 while draining"
    );

    // Release the busy turn; restart should now proceed cleanly.
    release.notify_waiters();
    let res = tokio::time::timeout(Duration::from_secs(5), restart_task)
        .await
        .expect("restart task finished")
        .expect("restart join");
    assert!(!res.is_error, "restart should succeed: {:?}", res.content);
    let payload: Value = serde_json::from_str(&tool_result_text(&res)).expect("valid json");
    assert_eq!(payload["status"], "restarting");
    assert_eq!(payload["drained"], true);
    assert_eq!(payload["force"], false);
    assert_eq!(executor.restarts().len(), 1);
    assert!(!executor.restarts()[0].force);

    state.active_runs.lock().unwrap().clear();
    state.graceful_shutdown().await;
}

#[tokio::test]
async fn ti_server_control_restart_timeout_clears_draining_and_lists_busy_sessions() {
    let dir = TempDir::new("ti-server-control-timeout");
    let state = ServerState::initialize(dir.0.clone(), |_| Vec::new()).expect("init server");
    let executor = Arc::new(RecordingExecutor::default());
    state.set_server_control_executor(executor.clone());

    let space = state
        .store
        .create_space("BusySpace")
        .expect("create space");
    let busy = state
        .store
        .create_session_with_target(
            &space.id,
            Some("Long Build".to_string()),
            AgentTarget::native("static", "m1"),
        )
        .expect("create session");

    {
        let mut runs = state.active_runs.lock().unwrap();
        runs.insert(busy.id.clone(), CancellationToken::new());
        runs.insert(BUILTIN_TI_SESSION_ID.to_string(), CancellationToken::new());
    }

    let res = execute_tool_raw(
        &state,
        BUILTIN_TI_SESSION_ID,
        TI_SERVER_CONTROL_TOOL_NAME,
        json!({
            "action": "restart",
            "force": false,
            "drain_timeout_secs": 0
        }),
    )
    .await;
    assert!(!res.is_error, "timeout should return structured result");
    let payload: Value = serde_json::from_str(&tool_result_text(&res)).expect("valid json");
    assert_eq!(payload["status"], "aborted_busy");
    assert_eq!(payload["draining"], false);
    assert!(!state.is_draining(), "draining must be cleared on timeout");
    assert!(!state.is_restarting());
    assert!(executor.restarts().is_empty(), "executor must not run on timeout");

    let busy_list = payload["busy_sessions"]
        .as_array()
        .expect("busy_sessions array");
    assert_eq!(busy_list.len(), 1);
    assert_eq!(busy_list[0]["session_id"], busy.id);
    assert_eq!(busy_list[0]["space_name"], "BusySpace");

    state.active_runs.lock().unwrap().clear();
    state.graceful_shutdown().await;
}

#[tokio::test]
async fn ti_server_control_restart_force_succeeds_immediately_even_when_busy() {
    let dir = TempDir::new("ti-server-control-force");
    let state = ServerState::initialize(dir.0.clone(), |_| Vec::new()).expect("init server");
    let executor = Arc::new(RecordingExecutor::default());
    state.set_server_control_executor(executor.clone());

    let space = state
        .store
        .create_space("ForceSpace")
        .expect("create space");
    let busy = state
        .store
        .create_session_with_target(
            &space.id,
            Some("Stuck Turn".to_string()),
            AgentTarget::native("static", "m1"),
        )
        .expect("create session");

    {
        let mut runs = state.active_runs.lock().unwrap();
        runs.insert(busy.id.clone(), CancellationToken::new());
        runs.insert(BUILTIN_TI_SESSION_ID.to_string(), CancellationToken::new());
    }

    let res = execute_tool_raw(
        &state,
        BUILTIN_TI_SESSION_ID,
        TI_SERVER_CONTROL_TOOL_NAME,
        json!({
            "action": "restart",
            "force": true
        }),
    )
    .await;
    assert!(
        !res.is_error,
        "force restart should succeed: {:?}",
        res.content
    );
    let payload: Value = serde_json::from_str(&tool_result_text(&res)).expect("valid json");
    assert_eq!(payload["status"], "restarting");
    assert_eq!(payload["force"], true);
    assert_eq!(payload["drained"], false);
    assert_eq!(executor.restarts().len(), 1);
    assert!(executor.restarts()[0].force);
    assert_eq!(
        payload["busy_sessions_bypassed"].as_array().unwrap().len(),
        1
    );

    state.active_runs.lock().unwrap().clear();
    state.graceful_shutdown().await;
}

#[tokio::test]
async fn ti_server_control_deploy_invokes_executor_and_validates_ref() {
    let dir = TempDir::new("ti-server-control-deploy");
    let state = ServerState::initialize(dir.0.clone(), |_| Vec::new()).expect("init server");
    let executor = Arc::new(RecordingExecutor::default());
    state.set_server_control_executor(executor.clone());

    // Missing / invalid refs fail cleanly without calling executor.
    let bad_empty = execute_tool_raw(
        &state,
        BUILTIN_TI_SESSION_ID,
        TI_SERVER_CONTROL_TOOL_NAME,
        json!({ "action": "deploy", "ref": "   " }),
    )
    .await;
    assert!(bad_empty.is_error);

    let bad_flag = execute_tool_raw(
        &state,
        BUILTIN_TI_SESSION_ID,
        TI_SERVER_CONTROL_TOOL_NAME,
        json!({ "action": "deploy", "ref": "--evil" }),
    )
    .await;
    assert!(bad_flag.is_error);

    for bad_ref in ["main;echo", "a..b", "$(id)", "main with spaces", "main\nfoo"] {
        let bad = execute_tool_raw(
            &state,
            BUILTIN_TI_SESSION_ID,
            TI_SERVER_CONTROL_TOOL_NAME,
            json!({ "action": "deploy", "ref": bad_ref }),
        )
        .await;
        assert!(bad.is_error, "expected ref '{bad_ref:?}' to be rejected");
    }
    assert!(executor.deploys().is_empty());

    // Valid ref invokes executor and records deploying_ref in status.
    let ok = execute_tool_raw(
        &state,
        BUILTIN_TI_SESSION_ID,
        TI_SERVER_CONTROL_TOOL_NAME,
        json!({ "action": "deploy", "ref": "origin/main", "force": true }),
    )
    .await;
    assert!(!ok.is_error, "deploy should succeed: {:?}", ok.content);
    let payload: Value = serde_json::from_str(&tool_result_text(&ok)).expect("valid json");
    assert_eq!(payload["status"], "deploy_started");
    assert_eq!(payload["ref"], "origin/main");
    assert_eq!(payload["force"], true);
    assert_eq!(executor.deploys().len(), 1);
    assert_eq!(executor.deploys()[0].git_ref, "origin/main");
    assert!(executor.deploys()[0].force);

    let status_res =
        execute_tool_raw(&state, BUILTIN_TI_SESSION_ID, TI_SERVER_STATUS_TOOL_NAME, json!({})).await;
    let status: Value = serde_json::from_str(&tool_result_text(&status_res)).expect("valid json");
    assert_eq!(status["state"]["deploying_ref"], "origin/main");

    state.graceful_shutdown().await;
}

#[tokio::test]
async fn ti_server_control_always_asks_in_full_auto_and_blocks_unattended() {
    let dir = TempDir::new("ti-server-control-confirm");
    let state = ServerState::initialize(dir.0.clone(), |_| Vec::new()).expect("init server");
    let executor = Arc::new(RecordingExecutor::default());
    state.set_server_control_executor(executor.clone());

    let control_tool = state
        .extensions
        .tools
        .get(TI_SERVER_CONTROL_TOOL_NAME)
        .expect("ti_server_control registered");
    assert_eq!(control_tool.risk(), ToolRisk::HighRisk);
    assert!(
        control_tool
            .confirmation_required(&ToolCall {
                id: "c1".into(),
                name: TI_SERVER_CONTROL_TOOL_NAME.into(),
                arguments: json!({ "action": "restart" }),
                provider_meta: Default::default(),
            })
            .is_some()
    );
    assert!(
        control_tool
            .confirmation_required(&ToolCall {
                id: "c2".into(),
                name: TI_SERVER_CONTROL_TOOL_NAME.into(),
                arguments: json!({ "action": "deploy", "ref": "main" }),
                provider_meta: Default::default(),
            })
            .is_some()
    );

    // 1. Unattended + FullAuto: MUST be blocked without executing and without asking.
    state.providers.register(Arc::new(ControlCallingProvider {
        called_once: std::sync::atomic::AtomicBool::new(false),
        args: json!({ "action": "restart", "force": true }),
    }));
    let unattended_cfg = make_agent_config(
        BUILTIN_TI_SESSION_ID,
        dir.0.clone(),
        PermissionMode::FullAuto,
        true,
    );
    let mut history = Vec::new();
    let _ = state
        .agent
        .run_turn(
            &unattended_cfg,
            &mut history,
            vec![ContentBlock::Text {
                text: "restart now".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .expect("unattended run_turn");
    assert!(
        executor.restarts().is_empty(),
        "unattended FullAuto turn must NEVER execute ti_server_control"
    );

    // 2. Interactive + FullAuto: MUST request user approval via ApprovalBroker even in FullAuto.
    state.providers.register(Arc::new(ControlCallingProvider {
        called_once: std::sync::atomic::AtomicBool::new(false),
        args: json!({ "action": "restart", "force": true }),
    }));
    let interactive_cfg = make_agent_config(
        BUILTIN_TI_SESSION_ID,
        dir.0.clone(),
        PermissionMode::FullAuto,
        false,
    );

    let agent = state.agent.clone();
    let approver = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(req) = agent.approval_broker.pending_for_session(BUILTIN_TI_SESSION_ID) {
                assert_eq!(req.tool_name, TI_SERVER_CONTROL_TOOL_NAME);
                assert!(
                    agent
                        .approval_broker
                        .submit(&req.id, ApprovalDecision::AllowOnce)
                );
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "expected ApprovalBroker confirmation request even in FullAuto mode"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });

    let mut interactive_history = Vec::new();
    let _ = state
        .agent
        .run_turn(
            &interactive_cfg,
            &mut interactive_history,
            vec![ContentBlock::Text {
                text: "restart now".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .expect("interactive run_turn");
    approver.await.expect("approver task saw confirmation");
    assert_eq!(
        executor.restarts().len(),
        1,
        "approved interactive FullAuto call should execute restart"
    );

    state.graceful_shutdown().await;
}

struct FailingDeployExecutor;

#[async_trait]
impl ServerControlExecutor for FailingDeployExecutor {
    async fn restart(&self, _req: RestartRequest) -> std::result::Result<ControlActionOutcome, String> {
        Err("mock restart failure".to_string())
    }

    async fn deploy(&self, _req: DeployRequest) -> std::result::Result<ControlActionOutcome, String> {
        Err("spawn failed".to_string())
    }
}

#[tokio::test]
async fn ti_server_control_deploy_clears_deploying_ref_on_failure() {
    let dir = TempDir::new("ti-server-control-deploy-fail");
    let state = ServerState::initialize(dir.0.clone(), |_| Vec::new()).expect("init server");
    state.set_server_control_executor(Arc::new(FailingDeployExecutor));

    let res = execute_tool_raw(
        &state,
        BUILTIN_TI_SESSION_ID,
        TI_SERVER_CONTROL_TOOL_NAME,
        json!({ "action": "deploy", "ref": "main" }),
    )
    .await;
    assert!(res.is_error);
    assert_eq!(
        state.deploying_ref(),
        None,
        "deploying_ref must be cleared when deploy spawn fails"
    );

    state.graceful_shutdown().await;
}

#[tokio::test]
async fn draining_defers_due_schedules_without_dropping_them() {
    let dir = TempDir::new("ti-server-control-schedule-defer");
    let state = ServerState::initialize(dir.0.clone(), |_| Vec::new()).expect("init server");

    let space = state
        .store
        .create_space("SchedSpace")
        .expect("create space");
    let bot = state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("create space maintainer");

    let now = chrono::Utc::now();
    let task = horsie_extensions::ScheduledTask {
        id: format!("sched-{}", horsie_core::new_id()),
        session_id: bot.session_id.clone(),
        label: Some("One-shot check".to_string()),
        prompt: "run check".to_string(),
        kind: horsie_extensions::ScheduleKind::Once,
        next_run_at: Some(now - chrono::Duration::seconds(5)),
        last_run_at: None,
        run_count: 0,
        max_runs: Some(1),
        enabled: true,
        paused_by_bot: false,
        severity: horsie_core::InboxSeverity::Urgent,
        created_at: now - chrono::Duration::seconds(10),
    };
    state
        .store
        .create_schedule(&task)
        .expect("create due one-shot schedule");

    // Enter draining before the schedule tick runs.
    assert!(state.try_begin_draining());
    state.process_due_schedules(now);

    // Schedule must NOT have been claimed or dropped while draining.
    let after_drain_tick = state
        .store
        .list_schedules(&bot.session_id, true)
        .expect("list schedules");
    let saved = after_drain_tick
        .iter()
        .find(|s| s.id == task.id)
        .expect("schedule still present");
    assert!(saved.enabled, "due one-shot schedule must remain enabled during drain");
    assert_eq!(saved.run_count, 0, "schedule must not be claimed during drain");
    let inbox_during_drain = state
        .store
        .list_bot_inbox_messages(&bot.id, true, 100)
        .expect("list inbox");
    assert!(
        !inbox_during_drain
            .iter()
            .any(|m| m.event_type == "schedule_fired"),
        "schedule must not enqueue inbox event during drain"
    );

    // Once draining clears, the deferred schedule claims and fires normally.
    state.clear_draining();
    state.process_due_schedules(now);

    let after_clear = state
        .store
        .list_schedules(&bot.session_id, true)
        .expect("list schedules after clear");
    let fired = after_clear
        .iter()
        .find(|s| s.id == task.id)
        .expect("schedule still present");
    assert_eq!(fired.run_count, 1, "deferred schedule must fire after drain clears");
    let inbox_after = state
        .store
        .list_bot_inbox_messages(&bot.id, true, 100)
        .expect("list inbox after clear");
    assert!(
        inbox_after.iter().any(|m| m.event_type == "schedule_fired"),
        "deferred schedule must enqueue schedule_fired event once drain clears"
    );

    state.graceful_shutdown().await;
}
