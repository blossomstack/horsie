//! Horsie root bot server status and lifecycle control tools (`#HorsieDev/9`).
//!
//! - `ti_server_status` (Horsie root bot only, `ToolRisk::ReadOnly`): reports version, git commit, PID,
//!   uptime, server mode (desktop local vs headless server), active runtimes & configured
//!   providers/models, draining/restarting state, and currently running sessions grouped by space.
//! - `ti_server_control` (Horsie root bot only, `ToolRisk::HighRisk`, always-ask confirmation via
//!   [`Tool::confirmation_required`]): safe restart (drain active turns up to timeout, or `force`)
//!   and detached deploy hook (`TI_DEPLOY_SCRIPT` or standard ops `ti-desktop-deploy.sh`).

use crate::runtime::ServerState;
use crate::ti_tools::TiAdminContext;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Weak};
use std::time::Duration;
use horsie_core::{
    Extension, ExtensionContext, Hook, HookAction, ModelRequest, Result, Tool, ToolCall,
    ToolContext, ToolDefinition, ToolResult, ToolRisk,
};

pub const TI_SERVER_STATUS_TOOL_NAME: &str = "horsie_server_status";
pub const TI_SERVER_CONTROL_TOOL_NAME: &str = "horsie_server_control";

const DEFAULT_DRAIN_TIMEOUT_SECS: u64 = 60;
const MAX_DRAIN_TIMEOUT_SECS: u64 = 3600;
const ONLY_TI_BOT_MSG: &str =
    "Horsie server control tools are only available to the built-in Horsie bot.";

/// Whether this `ServerState` is running inside the desktop app (Local mode) or as a standalone
/// headless `ti-server` daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerRunMode {
    DesktopLocal,
    HeadlessServer,
}

impl ServerRunMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DesktopLocal => "desktop_local",
            Self::HeadlessServer => "headless_server",
        }
    }

    pub(crate) fn to_u8(self) -> u8 {
        match self {
            Self::HeadlessServer => 0,
            Self::DesktopLocal => 1,
        }
    }

    pub(crate) fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::DesktopLocal,
            _ => Self::HeadlessServer,
        }
    }
}

/// Request passed to [`ServerControlExecutor::restart`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartRequest {
    pub force: bool,
    pub mode: ServerRunMode,
    pub data_dir: PathBuf,
}

/// Request passed to [`ServerControlExecutor::deploy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployRequest {
    pub git_ref: String,
    pub force: bool,
    pub mode: ServerRunMode,
    pub data_dir: PathBuf,
}

/// Result returned by [`ServerControlExecutor`] on success.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlActionOutcome {
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

/// Injectable executor for process-level restart and deploy operations.
///
/// The default implementation ([`DefaultServerControlExecutor`]) launches a detached relaunch
/// helper for `restart` and invokes the configured deploy script in detached mode for `deploy`.
/// Tests inject a mock implementation on [`ServerState`] to exercise draining, timeout-with-busy,
/// force restart, and confirmation gating without terminating the test process.
#[async_trait]
pub trait ServerControlExecutor: Send + Sync {
    async fn restart(&self, req: RestartRequest) -> std::result::Result<ControlActionOutcome, String>;
    async fn deploy(&self, req: DeployRequest) -> std::result::Result<ControlActionOutcome, String>;
}

/// Default process-level executor for `ti_server_control`.
#[derive(Debug, Default)]
pub struct DefaultServerControlExecutor;

impl DefaultServerControlExecutor {
    /// Detects the enclosing macOS `.app` bundle path when `exe` lives at
    /// `<Bundle>.app/Contents/MacOS/<binary>`.
    fn macos_app_bundle_for_exe(exe: &Path) -> Option<PathBuf> {
        let macos_dir = exe.parent()?;
        if macos_dir.file_name()?.to_str()? != "MacOS" {
            return None;
        }
        let contents_dir = macos_dir.parent()?;
        if contents_dir.file_name()?.to_str()? != "Contents" {
            return None;
        }
        let bundle_dir = contents_dir.parent()?;
        if bundle_dir.extension().and_then(|e| e.to_str()) == Some("app") {
            Some(bundle_dir.to_path_buf())
        } else {
            None
        }
    }

    /// Resolves the deploy script path from `HORSIE_DEPLOY_SCRIPT` (falling back to
    /// `TI_DEPLOY_SCRIPT`), then the standard ops repo script path if present on disk.
    pub fn resolve_deploy_script() -> std::result::Result<PathBuf, String> {
        for var in ["HORSIE_DEPLOY_SCRIPT", "TI_DEPLOY_SCRIPT"] {
            if let Ok(env_path) = std::env::var(var) {
                let trimmed = env_path.trim();
                if !trimmed.is_empty() {
                    let p = PathBuf::from(trimmed);
                    if p.is_file() {
                        return Ok(p);
                    }
                    return Err(format!(
                        "{var} is set to '{}', but that file does not exist.",
                        p.display()
                    ));
                }
            }
        }

        if let Ok(home) = std::env::var("HOME") {
            let standard = PathBuf::from(home)
                .join("works/repos/bloomstack/jarvis-dev-ops/scripts/horsie-desktop-deploy.sh");
            if standard.is_file() {
                return Ok(standard);
            }
        }

        Err(
            "Deploy script not configured or not found. Set the HORSIE_DEPLOY_SCRIPT environment \
             variable to the path of horsie-desktop-deploy.sh (or place it at \
             ~/works/repos/bloomstack/jarvis-dev-ops/scripts/horsie-desktop-deploy.sh)."
                .to_string(),
        )
    }

    fn spawn_detached(cmd: &mut std::process::Command) -> std::result::Result<u32, String> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn detached process: {e}"))?;
        Ok(child.id())
    }
}

#[async_trait]
impl ServerControlExecutor for DefaultServerControlExecutor {
    async fn restart(&self, req: RestartRequest) -> std::result::Result<ControlActionOutcome, String> {
        let exe = std::env::current_exe()
            .map_err(|e| format!("Failed to locate current executable: {e}"))?;
        let pid = std::process::id();

        #[cfg(unix)]
        {
            if let Some(bundle) = Self::macos_app_bundle_for_exe(&exe) {
                let mut cmd = std::process::Command::new("/bin/sh");
                // Brief sleep lets the tool response flush before SIGTERM; wait up to 10s,
                // escalate to SIGKILL if still alive, and abort relaunch if the old PID still
                // refuses to exit (avoiding EADDRINUSE or re-focusing a wedged instance).
                cmd.arg("-c")
                    .arg(
                        "pid=\"$1\"; bundle=\"$2\"; sleep 1; \
                         kill -TERM \"$pid\" 2>/dev/null || true; \
                         i=0; while [ \"$i\" -lt 100 ]; do \
                             kill -0 \"$pid\" 2>/dev/null || break; \
                             sleep 0.1; i=$((i + 1)); \
                         done; \
                         if kill -0 \"$pid\" 2>/dev/null; then \
                             kill -KILL \"$pid\" 2>/dev/null || true; \
                             i=0; while [ \"$i\" -lt 30 ]; do \
                                 kill -0 \"$pid\" 2>/dev/null || break; \
                                 sleep 0.1; i=$((i + 1)); \
                             done; \
                         fi; \
                         if kill -0 \"$pid\" 2>/dev/null; then \
                             exit 1; \
                         fi; \
                         open \"$bundle\"",
                    )
                    .arg("_")
                    .arg(pid.to_string())
                    .arg(&bundle);
                let helper_pid = Self::spawn_detached(&mut cmd)?;
                return Ok(ControlActionOutcome {
                    message: format!(
                        "Scheduled detached restart of desktop app bundle '{}' (helper PID {helper_pid}).",
                        bundle.display()
                    ),
                    detail: Some(json!({
                        "helper_pid": helper_pid,
                        "target_pid": pid,
                        "bundle": bundle.display().to_string(),
                        "force": req.force,
                    })),
                });
            }

            let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.arg("-c")
                .arg(
                    "pid=\"$1\"; exe=\"$2\"; shift 2; sleep 1; \
                     kill -TERM \"$pid\" 2>/dev/null || true; \
                     i=0; while [ \"$i\" -lt 100 ]; do \
                         kill -0 \"$pid\" 2>/dev/null || break; \
                         sleep 0.1; i=$((i + 1)); \
                     done; \
                     if kill -0 \"$pid\" 2>/dev/null; then \
                         kill -KILL \"$pid\" 2>/dev/null || true; \
                         i=0; while [ \"$i\" -lt 30 ]; do \
                             kill -0 \"$pid\" 2>/dev/null || break; \
                             sleep 0.1; i=$((i + 1)); \
                         done; \
                     fi; \
                     if kill -0 \"$pid\" 2>/dev/null; then \
                         exit 1; \
                     fi; \
                     exec \"$exe\" \"$@\"",
                )
                .arg("_")
                .arg(pid.to_string())
                .arg(&exe)
                .args(&args);
            let helper_pid = Self::spawn_detached(&mut cmd)?;
            Ok(ControlActionOutcome {
                message: format!(
                    "Scheduled detached restart of '{}' (helper PID {helper_pid}).",
                    exe.display()
                ),
                detail: Some(json!({
                    "helper_pid": helper_pid,
                    "target_pid": pid,
                    "executable": exe.display().to_string(),
                    "force": req.force,
                })),
            })
        }

        #[cfg(not(unix))]
        {
            let _ = (exe, pid, req);
            Err("Detached self-restart is only supported on Unix platforms.".to_string())
        }
    }

    async fn deploy(&self, req: DeployRequest) -> std::result::Result<ControlActionOutcome, String> {
        let script = Self::resolve_deploy_script()?;
        let mut cmd = std::process::Command::new(&script);
        cmd.arg("deploy");
        if req.force {
            cmd.arg("--force");
        }
        cmd.arg(&req.git_ref);
        let pid = Self::spawn_detached(&mut cmd)?;
        Ok(ControlActionOutcome {
            message: format!(
                "Started detached deploy of ref '{}' via '{}' (PID {pid}).",
                req.git_ref,
                script.display()
            ),
            detail: Some(json!({
                "deploy_pid": pid,
                "script": script.display().to_string(),
                "ref": req.git_ref,
                "force": req.force,
            })),
        })
    }
}

/// Summary of a currently running session (returned by status and busy-drain reports).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BusySessionInfo {
    pub session_id: String,
    pub space_id: String,
    pub space_name: String,
    pub title: String,
    pub is_bot: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bot_name: Option<String>,
}

/// Returns compile-time git commit metadata if present.
pub fn build_git_commit() -> Option<&'static str> {
    option_env!("TI_GIT_COMMIT")
        .or(option_env!("GIT_COMMIT"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Collects running sessions from `state`, optionally excluding one session ID (e.g. the Horsie root bot's
/// own current turn when draining for a restart).
pub fn collect_busy_sessions(
    state: &ServerState,
    exclude_session_id: Option<&str>,
) -> Vec<BusySessionInfo> {
    let running_ids = state
        .store
        .running_session_ids()
        .unwrap_or_else(|| state.running_session_ids());
    let spaces: HashMap<String, String> = state
        .store
        .list_spaces()
        .unwrap_or_default()
        .into_iter()
        .map(|s| (s.id, s.name))
        .collect();

    let mut out = Vec::new();
    for sid in running_ids {
        if exclude_session_id.is_some_and(|ex| ex == sid) {
            continue;
        }
        let sess = state.store.get_session(&sid).ok().flatten();
        let bot = state.store.get_bot_by_session_id(&sid).ok().flatten();
        let space_id = sess
            .as_ref()
            .map(|s| s.space_id.clone())
            .or_else(|| bot.as_ref().map(|b| b.space_id.clone()))
            .unwrap_or_default();
        let space_name = spaces
            .get(&space_id)
            .cloned()
            .unwrap_or_else(|| space_id.clone());
        let title = sess
            .as_ref()
            .map(|s| s.title.clone())
            .or_else(|| bot.as_ref().map(|b| b.name.clone()))
            .unwrap_or_else(|| sid.clone());
        out.push(BusySessionInfo {
            session_id: sid,
            space_id,
            space_name,
            title,
            is_bot: bot.is_some(),
            bot_id: bot.as_ref().map(|b| b.id.clone()),
            bot_name: bot.as_ref().map(|b| b.name.clone()),
        });
    }
    out.sort_by(|a, b| {
        a.space_name
            .cmp(&b.space_name)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    out
}

/// Builds the JSON payload for `ti_server_status`.
pub async fn build_server_status(state: &ServerState) -> Value {
    let version = env!("CARGO_PKG_VERSION");
    let git_commit = build_git_commit();
    let pid = std::process::id();
    let uptime_secs = state.started_at.elapsed().as_secs();
    let mode = state.server_mode();

    let providers: Vec<Value> = state
        .providers
        .list()
        .into_iter()
        .map(|p| {
            let models: Vec<String> = p.models().into_iter().map(|m| m.id).collect();
            json!({
                "id": p.id(),
                "name": p.name(),
                "model_count": models.len(),
                "models": models,
            })
        })
        .collect();

    let runtime_names: HashMap<String, String> = state
        .runtimes
        .list()
        .into_iter()
        .map(|info| (info.id, info.name))
        .collect();

    let runtimes: Vec<Value> = state
        .runtimes
        .probe_all()
        .await
        .into_iter()
        .map(|r| {
            let display_name = runtime_names
                .get(&r.runtime_id)
                .cloned()
                .unwrap_or_else(|| r.runtime_id.clone());
            json!({
                "runtime_id": r.runtime_id,
                "display_name": display_name,
                "available": r.available,
                "version": r.version,
                "binary_path": r.resolved_binary_path,
                "default_model": r.default_model,
                "models": r.discovered_models,
                "error": r.error,
            })
        })
        .collect();

    let default_target = state.settings.read(|s| s.default_target.clone());

    let running = collect_busy_sessions(state, None);
    let total_running = running.len();
    let spaces = state.store.list_spaces().unwrap_or_default();
    let mut by_space_map: HashMap<String, Vec<Value>> = HashMap::new();
    for info in &running {
        by_space_map
            .entry(info.space_id.clone())
            .or_default()
            .push(json!({
                "session_id": info.session_id,
                "title": info.title,
                "is_bot": info.is_bot,
                "bot_id": info.bot_id,
                "bot_name": info.bot_name,
            }));
    }

    let mut by_space: Vec<Value> = spaces
        .into_iter()
        .filter_map(|space| {
            let sessions = by_space_map.remove(&space.id)?;
            Some(json!({
                "space_id": space.id,
                "space_name": space.name,
                "is_root": space.is_root(),
                "running_count": sessions.len(),
                "sessions": sessions,
            }))
        })
        .collect();
    // Include any running session whose space wasn't in list_spaces (defensive).
    for (space_id, sessions) in by_space_map {
        by_space.push(json!({
            "space_id": space_id,
            "space_name": space_id,
            "is_root": false,
            "running_count": sessions.len(),
            "sessions": sessions,
        }));
    }

    json!({
        "version": version,
        "git_commit": git_commit,
        "pid": pid,
        "uptime_secs": uptime_secs,
        "mode": mode.as_str(),
        "data_dir": state.data_dir.display().to_string(),
        "state": {
            "draining": state.is_draining(),
            "restarting": state.is_restarting(),
            "deploying_ref": state.deploying_ref(),
        },
        "default_target": default_target,
        "providers": providers,
        "runtimes": runtimes,
        "running_sessions": {
            "total": total_running,
            "by_space": by_space,
        },
    })
}

/// Waits for all active turns other than `exclude_session_id` to finish, up to `timeout`.
/// Returns `Ok(())` when idle, or `Err(busy_sessions)` if sessions remain active at timeout.
async fn wait_for_idle_except(
    state: &ServerState,
    exclude_session_id: &str,
    timeout: Duration,
) -> std::result::Result<(), Vec<BusySessionInfo>> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let notified = state.run_finished_notify().notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let busy = collect_busy_sessions(state, Some(exclude_session_id));
        if busy.is_empty() {
            return Ok(());
        }

        if tokio::time::Instant::now() >= deadline {
            return Err(busy);
        }

        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            let still_busy = collect_busy_sessions(state, Some(exclude_session_id));
            if still_busy.is_empty() {
                return Ok(());
            }
            return Err(still_busy);
        }
    }
}

/// Executes a `restart` control action against `state`.
pub async fn execute_restart(
    state: &ServerState,
    caller_session_id: &str,
    force: bool,
    drain_timeout: Duration,
) -> std::result::Result<Value, String> {
    if !state.try_begin_draining() {
        return Err(
            "Server is already draining or restarting; wait for the in-progress operation to finish."
                .to_string(),
        );
    }

    let bypassed_busy = if force {
        collect_busy_sessions(state, Some(caller_session_id))
    } else {
        match wait_for_idle_except(state, caller_session_id, drain_timeout).await {
            Ok(()) => Vec::new(),
            Err(busy) => {
                state.clear_draining();
                return Ok(json!({
                    "status": "aborted_busy",
                    "draining": false,
                    "restarting": false,
                    "force": false,
                    "drain_timeout_secs": drain_timeout.as_secs(),
                    "busy_sessions": busy,
                    "message": format!(
                        "Restart aborted: {} session(s) were still running after waiting {}s. \
                         Draining has been cleared; ask the user whether to wait longer or retry with force: true.",
                        busy.len(),
                        drain_timeout.as_secs(),
                    ),
                }));
            }
        }
    };

    state.set_restarting(true);
    let executor = state.server_control_executor();
    let req = RestartRequest {
        force,
        mode: state.server_mode(),
        data_dir: state.data_dir.clone(),
    };
    match executor.restart(req).await {
        Ok(outcome) => Ok(json!({
            "status": "restarting",
            "draining": true,
            "restarting": true,
            "force": force,
            "drained": !force,
            "busy_sessions_bypassed": bypassed_busy,
            "message": outcome.message,
            "detail": outcome.detail,
        })),
        Err(err) => {
            state.set_restarting(false);
            state.clear_draining();
            Err(err)
        }
    }
}

/// Validates that `git_ref` is a safe git ref (branch, tag, or commit SHA) using a strict
/// allowlist (`[A-Za-z0-9._/-]`) and rejecting leading `-`, `..`, `//`, leading/trailing `.` or
/// `/`, control characters, whitespace, and shell metacharacters.
pub fn validate_deploy_ref(git_ref: &str) -> std::result::Result<&str, String> {
    let git_ref = git_ref.trim();
    if git_ref.is_empty() {
        return Err("`ref` is required for action 'deploy'.".to_string());
    }
    if git_ref.len() > 256 {
        return Err("Invalid git ref: exceeds maximum length of 256 characters.".to_string());
    }
    if git_ref.starts_with('-')
        || git_ref.starts_with('.')
        || git_ref.ends_with('.')
        || git_ref.starts_with('/')
        || git_ref.ends_with('/')
        || git_ref.contains("..")
        || git_ref.contains("//")
    {
        return Err(format!(
            "Invalid git ref '{git_ref}': must not start with '-', '.', or '/', end with '.' or '/', or contain '..' or '//'."
        ));
    }
    if !git_ref
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'))
    {
        return Err(format!(
            "Invalid git ref '{git_ref}': only ASCII letters, digits, '.', '_', '/', and '-' are allowed."
        ));
    }
    Ok(git_ref)
}

/// Executes a `deploy` control action against `state`.
pub async fn execute_deploy(
    state: &ServerState,
    git_ref: &str,
    force: bool,
) -> std::result::Result<Value, String> {
    let git_ref = validate_deploy_ref(git_ref)?;

    state.set_deploying_ref(Some(git_ref.to_string()));
    let executor = state.server_control_executor();
    let req = DeployRequest {
        git_ref: git_ref.to_string(),
        force,
        mode: state.server_mode(),
        data_dir: state.data_dir.clone(),
    };
    match executor.deploy(req).await {
        Ok(outcome) => Ok(json!({
            "status": "deploy_started",
            "ref": git_ref,
            "force": force,
            "message": outcome.message,
            "detail": outcome.detail,
        })),
        Err(err) => {
            state.set_deploying_ref(None);
            Err(err)
        }
    }
}

// ============================================================================
// Tools & Extension
// ============================================================================

fn json_text(call: &ToolCall, payload: &Value) -> ToolResult {
    ToolResult::text(
        &call.id,
        &call.name,
        serde_json::to_string_pretty(payload).unwrap_or_else(|_| payload.to_string()),
    )
}

fn is_server_control_tool(name: &str) -> bool {
    matches!(name, TI_SERVER_STATUS_TOOL_NAME | TI_SERVER_CONTROL_TOOL_NAME)
}

/// Defense-in-depth gate restricting `ti_server_status` and `ti_server_control` strictly to the
/// built-in Horsie root bot (`CallerScope::RootAdmin`).
struct ServerControlGateHook {
    store: Arc<horsie_extensions::SessionStore>,
}

#[async_trait]
impl Hook for ServerControlGateHook {
    fn id(&self) -> &str {
        "ti.server_control_gate"
    }

    async fn before_model_request(
        &self,
        session_id: &str,
        request: &mut ModelRequest,
    ) -> Result<HookAction> {
        let is_root_admin = self
            .store
            .resolve_session_identity(session_id)
            .ok()
            .flatten()
            .is_some_and(|id| id.is_root_admin());
        if !is_root_admin {
            request.tools.retain(|t| !is_server_control_tool(&t.name));
        }
        Ok(HookAction::Continue)
    }

    async fn before_tool_call(
        &self,
        session_id: &str,
        call: &mut ToolCall,
    ) -> Result<HookAction> {
        let is_root_admin = self
            .store
            .resolve_session_identity(session_id)
            .ok()
            .flatten()
            .is_some_and(|id| id.is_root_admin());
        if !is_root_admin && is_server_control_tool(&call.name) {
            return Ok(HookAction::Block(ONLY_TI_BOT_MSG.to_string()));
        }
        Ok(HookAction::Continue)
    }
}

struct TiServerStatusTool {
    admin: Arc<TiAdminContext>,
}

#[async_trait]
impl Tool for TiServerStatusTool {
    fn risk(&self) -> ToolRisk {
        ToolRisk::ReadOnly
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: TI_SERVER_STATUS_TOOL_NAME.to_string(),
            description: "Inspect the running Horsie server/app status: version, git commit, \
                PID, uptime, server mode (desktop_local vs headless_server), draining/restarting \
                state, configured providers/models, external runtime availability, and currently \
                running sessions grouped by space. Read-only; Horsie root bot only."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {}
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        if !self.admin.is_root_admin_session(&ctx.session_id) {
            return Ok(ToolResult::error(&call.id, &call.name, ONLY_TI_BOT_MSG));
        }
        let Some(state) = self.admin.server_state() else {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                "Server runtime is not attached to this engine.",
            ));
        };
        let payload = build_server_status(&state).await;
        Ok(json_text(call, &payload))
    }
}

struct TiServerControlTool {
    admin: Arc<TiAdminContext>,
}

#[async_trait]
impl Tool for TiServerControlTool {
    fn risk(&self) -> ToolRisk {
        ToolRisk::HighRisk
    }

    /// Server lifecycle actions (`restart`, `deploy`) are always-ask: confirmed by the user even
    /// in FullAuto mode, never cached for the session, and blocked in unattended runs.
    fn confirmation_required(&self, call: &ToolCall) -> Option<String> {
        let action = call
            .arguments
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        let force = call
            .arguments
            .get("force")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match action {
            "restart" => {
                let timeout = call
                    .arguments
                    .get("drain_timeout_secs")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_DRAIN_TIMEOUT_SECS);
                Some(format!(
                    "'ti_server_control' action 'restart' (force={force}, drain_timeout_secs={timeout}) \
                     will restart the Horsie server/app and requires the user's confirmation"
                ))
            }
            "deploy" => {
                let git_ref = call
                    .arguments
                    .get("ref")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("<missing>");
                Some(format!(
                    "'ti_server_control' action 'deploy' (ref='{git_ref}', force={force}) \
                     will build, install, and restart Horsie and requires the user's confirmation"
                ))
            }
            other => Some(format!(
                "'ti_server_control' action '{other}' is a destructive server control operation \
                 and requires the user's confirmation"
            )),
        }
    }

    /// Server lifecycle control is ALWAYS a hard-stop that requires explicit user confirmation
    /// in an attended turn and can never be bypassed by `root_bot_autonomy == "full"`.
    fn is_hard_stop_confirmation(&self, _call: &ToolCall) -> bool {
        true
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: TI_SERVER_CONTROL_TOOL_NAME.to_string(),
            description: "Control the Horsie server/app lifecycle (Horsie root bot only; ALWAYS requires \
                user confirmation). Supports `restart` (drains active turns in other sessions up \
                to `drain_timeout_secs` unless `force: true`, then restarts cleanly) and `deploy` \
                (triggers the configured deploy script for a git `ref` in detached mode)."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["restart", "deploy"],
                        "description": "Lifecycle action to perform."
                    },
                    "force": {
                        "type": "boolean",
                        "description": "For `restart`: skip draining active turns and restart immediately (default false). For `deploy`: pass `--force` to the deploy script (default false)."
                    },
                    "drain_timeout_secs": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 3600,
                        "description": "For `restart` when `force` is false: maximum seconds to wait for other sessions to finish their current turn before aborting and returning the busy list (default 60)."
                    },
                    "ref": {
                        "type": "string",
                        "description": "For `deploy`: git ref (branch, tag, or commit SHA) to build and deploy."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        if !self.admin.is_root_admin_session(&ctx.session_id) {
            return Ok(ToolResult::error(&call.id, &call.name, ONLY_TI_BOT_MSG));
        }
        let Some(state) = self.admin.server_state() else {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                "Server runtime is not attached to this engine.",
            ));
        };

        let action = call
            .arguments
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let force = call
            .arguments
            .get("force")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        match action {
            "restart" => {
                let drain_timeout_secs = call
                    .arguments
                    .get("drain_timeout_secs")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_DRAIN_TIMEOUT_SECS)
                    .min(MAX_DRAIN_TIMEOUT_SECS);
                match execute_restart(
                    &state,
                    &ctx.session_id,
                    force,
                    Duration::from_secs(drain_timeout_secs),
                )
                .await
                {
                    Ok(payload) => Ok(json_text(call, &payload)),
                    Err(err) => Ok(ToolResult::error(&call.id, &call.name, err)),
                }
            }
            "deploy" => {
                let git_ref = call
                    .arguments
                    .get("ref")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match execute_deploy(&state, git_ref, force).await {
                    Ok(payload) => Ok(json_text(call, &payload)),
                    Err(err) => Ok(ToolResult::error(&call.id, &call.name, err)),
                }
            }
            other => Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!("Unknown action '{other}': expected 'restart' or 'deploy'."),
            )),
        }
    }
}

/// Registers `ti_server_status`, `ti_server_control`, and their Ti-bot-only gate hook.
pub struct ServerControlExtension {
    admin: Arc<TiAdminContext>,
}

impl ServerControlExtension {
    pub fn new(admin: Arc<TiAdminContext>) -> Self {
        Self { admin }
    }
}

impl Extension for ServerControlExtension {
    fn id(&self) -> &str {
        "ti.extension.server_control"
    }

    fn name(&self) -> &str {
        "Horsie Root Bot Server Status & Lifecycle Control"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_hook(Arc::new(ServerControlGateHook {
            store: self.admin.store.clone(),
        }));
        ctx.register_tool(Arc::new(TiServerStatusTool {
            admin: self.admin.clone(),
        }));
        ctx.register_tool(Arc::new(TiServerControlTool {
            admin: self.admin.clone(),
        }));
        Ok(())
    }
}

/// Weak handle stored in [`TiAdminContext`] so server-control tools can access [`ServerState`]
/// without creating an `Arc` reference cycle.
pub type WeakServerState = Weak<ServerState>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_run_mode_roundtrips() {
        assert_eq!(ServerRunMode::HeadlessServer.as_str(), "headless_server");
        assert_eq!(ServerRunMode::DesktopLocal.as_str(), "desktop_local");
        assert_eq!(
            ServerRunMode::from_u8(ServerRunMode::HeadlessServer.to_u8()),
            ServerRunMode::HeadlessServer
        );
        assert_eq!(
            ServerRunMode::from_u8(ServerRunMode::DesktopLocal.to_u8()),
            ServerRunMode::DesktopLocal
        );
    }

    #[test]
    fn macos_app_bundle_detection() {
        let bundled = Path::new("/Applications/Horsie.app/Contents/MacOS/ti-app");
        assert_eq!(
            DefaultServerControlExecutor::macos_app_bundle_for_exe(bundled),
            Some(PathBuf::from("/Applications/Horsie.app"))
        );

        let standalone = Path::new("/usr/local/bin/ti-server");
        assert_eq!(
            DefaultServerControlExecutor::macos_app_bundle_for_exe(standalone),
            None
        );

        let wrong_ext = Path::new("/tmp/HorsieDev/Contents/MacOS/ti-app");
        assert_eq!(
            DefaultServerControlExecutor::macos_app_bundle_for_exe(wrong_ext),
            None
        );
    }

    #[test]
    fn validate_deploy_ref_strict_allowlist() {
        for valid in [
            "main",
            "origin/main",
            "feat/ti-bot-server-control",
            "v0.1.0",
            "release-1.2.3_rc1",
            "4178180abcdef0123456789",
            "  main  ",
        ] {
            assert!(
                validate_deploy_ref(valid).is_ok(),
                "expected valid ref '{valid}'"
            );
        }

        for invalid in [
            "",
            "   ",
            "-flag",
            "--force",
            ".hidden",
            "trailing.",
            "/leading",
            "trailing/",
            "a..b",
            "a//b",
            "main;rm -rf /",
            "main|cat",
            "main&bg",
            "$(whoami)",
            "`id`",
            "main\nnewline",
            "main\x00nul",
            "main with spaces",
            "HEAD~1",
            "HEAD^",
            "refs/heads/a:b",
            &"a".repeat(257),
        ] {
            assert!(
                validate_deploy_ref(invalid).is_err(),
                "expected invalid ref '{invalid:?}' to be rejected"
            );
        }
    }
}
