use crate::convert::{
    to_api_approval_request, to_api_bot_with_status, to_api_issue, to_api_message,
    to_api_question_request, to_api_server_event, to_api_session_with_status,
    to_api_thinking_level,
};
use crate::bot_inbox_tool::{
    AppStartedMetadata, BotInboxExtension, SessionTurnOutcome, WaitingForInputKind,
    enqueue_app_started_events, enqueue_session_interrupted_by_restart,
    enqueue_session_turn_outcome_with_forwarded,
    enqueue_session_waiting_for_input_with_forwarded, format_approval_brief,
};
use crate::pricing::estimate_turn_cost_usd;
use crate::server_control::{
    DefaultServerControlExecutor, ServerControlExecutor, ServerControlExtension, ServerRunMode,
};
use crate::settings::SettingsService;
use crate::oversight::{DelegationTurnOutcome, OversightExtension, report_delegations};
use crate::space_bot_tools::SpaceBotExtension;
use crate::ti_tools::{
    MessageDeliveryMode, SessionRunState, SessionStatusSnapshot, SessionStopOutcome,
    TiAdminContext, TiAdminExtension, TiStateChange, classify_message_delivery,
};
use chrono::{DateTime, Local, Utc};
use horsie_api::bots::BotSummary;
use horsie_api::events::{
    BotDeletedEvent, BotInboxUpdatedEvent, BotUpdatedEvent, CommsFeedItemCreatedEvent,
    InterSpaceMessageCreatedEvent,
    IssueDeletedEvent, IssueUpdatedEvent, PageDeletedEvent,
    ServerEvent, SessionDeletedEvent, SessionUpdatedEvent, StateChangePayload,
};
use horsie_api::sessions::{ActiveSubagentInfo, SessionUsageSummary, SessionViewResponse};
use horsie_core::{
    Agent, AgentEvent, AgentRunConfig, AgentTarget, BotMeta, ContentBlock, Extension,
    ExtensionHost, InboxSeverity,
    IssueMeta, Message, MetricsStore, NativeAgentRuntime, ProviderRegistry, Role, RuntimeRegistry,
    SessionMeta, StopReason, ThinkingLevel, ToolRegistry, WorkingHoursTransition,
    evaluate_working_hours_transition, is_in_working_hours,
};
use horsie_extensions::{
    AgyRuntime, AgySignIn, ClaudeCodeRuntime, ClaudeCodeSignIn, CoreToolsExtension,
    McpManager, MetricsExtension, ParkedCliEvent,
    PiAgentRuntime, PluginHooksExtension, ScheduleExtension, ScheduledTask,
    SessionContextExtension, SessionStore, SessionStoreExtension, SqliteMetricsStore,
    backfill_metrics_from_session_store, resolve_session_subagent_profile,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

const BOT_AUTOCOMPACT_KEEP_RECENT: usize = 8;
const BOT_IDLE_AUTOCOMPACT_SECS: i64 = 10 * 60;

/// Comms feed `source_kind` emitted whenever the built-in Horsie root bot auto-approves a
/// non-hard-stop confirmation-gated mutation under `root_bot_autonomy == "full"`.
pub const ROOT_AUTONOMY_AUDIT_SOURCE_KIND: &str = "root_autonomy_audit";

/// Formats a concise, secret-safe brief of a confirmation-gated tool call for audit logging
/// and the Comms `root_autonomy_audit` feed item. Never includes secret values, API keys,
/// tokens, environment variables, HTTP headers, or raw file/script contents.
pub fn format_root_autonomy_audit_brief(call: &horsie_core::ToolCall) -> String {
    let args = call.arguments.as_object();
    let str_arg = |key: &str| -> Option<String> {
        args.and_then(|m| m.get(key))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.chars().count() > 64 {
                    let truncated: String = s.chars().take(64).collect();
                    format!("{truncated}…")
                } else {
                    s.to_string()
                }
            })
    };

    let action = str_arg("action").unwrap_or_else(|| "call".to_string());
    let mut details: Vec<String> = Vec::new();

    match call.name.as_str() {
        // Only the target: never argv, env, or any other argument (#HorsieDev/262).
        "horsie_secrets" => {
            if let Some(space_id) = str_arg("space_id") {
                details.push(format!("space_id={space_id}"));
            }
            if let Some(name) = str_arg("name") {
                details.push(format!("name={name}"));
            }
        }
        "horsie_bots" => {
            if let Some(bot_id) = str_arg("bot_id") {
                details.push(format!("bot_id={bot_id}"));
            }
            if let Some(space_id) = str_arg("space_id") {
                details.push(format!("space_id={space_id}"));
            }
            if let Some(map) = args {
                let mut fields: Vec<&str> = map
                    .iter()
                    .filter(|(k, v)| {
                        !matches!(k.as_str(), "action" | "bot_id" | "space_id") && !v.is_null()
                    })
                    .map(|(k, _)| k.as_str())
                    .collect();
                fields.sort_unstable();
                if !fields.is_empty() {
                    details.push(format!("fields={}", fields.join(",")));
                }
            }
        }
        "horsie_mcp_servers" => {
            if let Some(name) = str_arg("name") {
                details.push(format!("name={name}"));
            }
            if let Some(space_id) = str_arg("space_id") {
                details.push(format!("space_id={space_id}"));
            }
            if let Some(bot_id) = str_arg("bot_id") {
                details.push(format!("bot_id={bot_id}"));
            }
            if let Some(transport) = str_arg("transport") {
                details.push(format!("transport={transport}"));
            }
        }
        "horsie_plugins" => {
            if let Some(path) = str_arg("path") {
                details.push(format!("path={path}"));
            }
            if let Some(scope) = str_arg("scope") {
                details.push(format!("scope={scope}"));
            }
        }
        "horsie_settings" => {
            if let Some(map) = args {
                let mut fields: Vec<&str> = map
                    .iter()
                    .filter(|(k, v)| k.as_str() != "action" && !v.is_null())
                    .map(|(k, _)| k.as_str())
                    .collect();
                fields.sort_unstable();
                if !fields.is_empty() {
                    details.push(format!("fields={}", fields.join(",")));
                }
            }
        }
        "horsie_providers" => {
            if let Some(provider_id) = str_arg("provider_id") {
                details.push(format!("provider_id={provider_id}"));
            }
            if let Some(map) = args {
                let mut fields: Vec<&str> = map
                    .iter()
                    .filter(|(k, v)| {
                        !matches!(k.as_str(), "action" | "provider_id") && !v.is_null()
                    })
                    .map(|(k, _)| k.as_str())
                    .collect();
                fields.sort_unstable();
                if !fields.is_empty() {
                    details.push(format!("fields={}", fields.join(",")));
                }
            }
        }
        "horsie_models" => {
            if let Some(provider_id) = str_arg("provider_id") {
                details.push(format!("provider_id={provider_id}"));
            }
            if let Some(model_id) = str_arg("model_id") {
                details.push(format!("model_id={model_id}"));
            }
        }
        "horsie_sessions" => {
            if let Some(session_id) = str_arg("session_id") {
                details.push(format!("session_id={session_id}"));
            }
            if let Some(space_id) = str_arg("space_id") {
                details.push(format!("space_id={space_id}"));
            }
        }
        _ => {
            if let Some(map) = args {
                let mut fields: Vec<&str> = map
                    .iter()
                    .filter(|(k, v)| k.as_str() != "action" && !v.is_null())
                    .map(|(k, _)| k.as_str())
                    .collect();
                fields.sort_unstable();
                if !fields.is_empty() {
                    details.push(format!("fields={}", fields.join(",")));
                }
            }
        }
    }

    if details.is_empty() {
        action
    } else {
        format!("{action} ({})", details.join(", "))
    }
}
// Bot wake-up retry policy (#HorsieDev/233). Any failed wake-up turn, whatever the error,
// backs the bot's wake-ups off: [`WAKE_RETRY_BASE`], doubling per consecutive failed turn, up
// to [`WAKE_RETRY_MAX`]. Events are never dropped: they retry on this schedule (and events that
// arrive meanwhile join them in one wake-up) until a turn finishes, which resets the backoff.
// The backoff is persisted (`bot_wake_backoff`), so it survives restarts.

/// First delay before a bot wake-up whose turn failed is delivered again.
const WAKE_RETRY_BASE: Duration = Duration::from_secs(30);
/// Cap of the doubling.
const WAKE_RETRY_MAX: Duration = Duration::from_secs(30 * 60);
/// A bot whose wake-up turns have been failing for this long gets one User Inbox alert
/// (updated in place while it keeps failing, dismissed once a turn finishes).
const WAKE_FAILING_ALERT_AFTER: Duration = Duration::from_secs(60 * 60);

/// The delay before the next wake-up of a bot after `failures` consecutive failed wake-up
/// turns: `base` doubling per failure, capped at [`WAKE_RETRY_MAX`] (or `base`, if larger).
fn wake_retry_delay(base: Duration, failures: u32) -> Duration {
    base.saturating_mul(1u32 << failures.saturating_sub(1).min(16))
        .min(WAKE_RETRY_MAX.max(base))
}

/// About how long a bot has been failing when its `failures`-th consecutive wake-up turn fails:
/// the backoffs it waited out in between.
fn wake_failing_for(base: Duration, failures: u32) -> Duration {
    (1..failures).map(|f| wake_retry_delay(base, f)).sum()
}

/// How the wake-up prompts consumed by a bot turn are settled.
#[derive(Debug, Clone, PartialEq, Eq)]
enum WakeSettle {
    /// The turn finished (`finished`), or a user stopped it: the events are handled. Only a
    /// finished turn clears the backoff.
    Delivered { finished: bool },
    /// The turn failed: back off one step, then deliver the events again.
    Failed(String),
    /// The prompt never ran, or shutdown cut its turn off: deliver again, no backoff step.
    Requeue,
}

/// Inserted at the top of a wake-up prompt that carries events delivered before.
const REDELIVERY_NOTE: &str = "(Delivered again: an earlier turn with some of these events failed or was cut off. Check what was already done before repeating any action.)";

/// At most this many entries in one wake-up prompt; older ones wait for a later wake-up.
const WAKE_PROMPT_MAX_ENTRIES: usize = 20;

/// What `schedule_fired` events are collapsed by: the schedule id from the metadata, else the
/// title and prompt (so unlabeled schedules, which share a default title, stay apart).
fn schedule_key(msg: &horsie_core::InboxMessage) -> String {
    serde_json::from_str::<serde_json::Value>(&msg.metadata_json)
        .ok()
        .and_then(|v| v["schedule_id"].as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{}\u{0}{}", msg.title, msg.body))
}

/// Formats inbox messages into a wake-up prompt recognized by `ti-app/src/timeline.rs`
/// (`parse_event_notification`; same header and entry format as
/// `crate::bot_inbox_tool::format_coalesced_wakeup`, which has none of the following).
/// Repeated `schedule_fired` events of one schedule collapse into their newest with a count,
/// and only the newest [`WAKE_PROMPT_MAX_ENTRIES`] entries are included, so a long backoff
/// doesn't grow the prompt without bound. Returns the prompt and the ids of the messages it
/// includes; the rest stay undelivered for a later wake-up. `redelivery` adds
/// [`REDELIVERY_NOTE`].
fn format_coalesced_wakeup(
    messages: &[&horsie_core::InboxMessage],
    is_digest: bool,
    redelivery: bool,
) -> (String, Vec<String>) {
    // (newest message, ids it stands for, oldest time), oldest first.
    let mut entries: Vec<(&horsie_core::InboxMessage, Vec<String>, DateTime<Utc>)> = Vec::new();
    for msg in messages {
        if msg.event_type == "schedule_fired" {
            let key = schedule_key(msg);
            if let Some(e) = entries
                .iter_mut()
                .find(|e| e.0.event_type == "schedule_fired" && schedule_key(e.0) == key)
            {
                e.1.push(msg.id.clone());
                e.2 = e.2.min(msg.created_at);
                if msg.created_at >= e.0.created_at {
                    e.0 = msg;
                }
                continue;
            }
        }
        entries.push((msg, vec![msg.id.clone()], msg.created_at));
    }
    entries.sort_by_key(|e| e.0.created_at);
    let hidden = entries.len().saturating_sub(WAKE_PROMPT_MAX_ENTRIES);
    let hidden_events: usize = entries[..hidden].iter().map(|e| e.1.len()).sum();
    let shown = &entries[hidden..];
    let included: Vec<String> = shown.iter().flat_map(|e| e.1.iter().cloned()).collect();
    let n = included.len();
    let header = if is_digest {
        format!(
            "[Bot Inbox Digest: {n} new notification{}]",
            if n == 1 { "" } else { "s" }
        )
    } else {
        // Only call it urgent when something in it is; routine comms get a neutral header.
        let label = if shown
            .iter()
            .any(|e| e.0.severity == InboxSeverity::Urgent)
        {
            "Bot Inbox Urgent Wake-Up"
        } else {
            "Bot Inbox Wake-Up"
        };
        format!("[{label}: {n} notification{}]", if n == 1 { "" } else { "s" })
    };

    let mut lines = Vec::with_capacity(shown.len() + 5);
    lines.push(header);
    if redelivery {
        lines.push(REDELIVERY_NOTE.to_string());
    }
    if hidden_events > 0 {
        lines.push(format!(
            "({hidden_events} older notification{} will follow in a later wake-up; `bot_inbox` `list` shows them now.)",
            if hidden_events == 1 { "" } else { "s" }
        ));
    }
    for (idx, (msg, ids, oldest)) in shown.iter().enumerate() {
        let count = ids.len();
        let ts = msg.created_at.format("%Y-%m-%d %H:%M:%S UTC");
        let mut entry = format!(
            "{}. [{}][{}] {} (id: {}, at: {})",
            idx + 1,
            msg.severity.as_str().to_uppercase(),
            msg.event_type,
            msg.title,
            msg.id,
            ts,
        );
        if count > 1 {
            entry.push_str(&format!(
                "\n   Fired {count} times since {}; only the newest is shown.",
                oldest.format("%Y-%m-%d %H:%M:%S UTC")
            ));
        }
        let trimmed_body = msg.body.trim();
        if !trimmed_body.is_empty() {
            for line in trimmed_body.lines() {
                if line.trim().is_empty() {
                    entry.push('\n');
                } else {
                    entry.push_str("\n   ");
                    entry.push_str(line);
                }
            }
        }
        lines.push(entry);
    }
    (lines.join("\n\n"), included)
}

/// The embedder tool whose registration `capabilities.computerControl` reports.
pub const COMPUTER_CONTROL_TOOL_NAME: &str = "computer_control";

/// Registers the engine's extensions in their one canonical order; shared by `ti-server` and
/// the desktop app. `embedder_extensions` (e.g. the desktop's computer control, whose macOS
/// permissions belong to the desktop process) land before Metrics / PluginHooks so the
/// built-in gates still run before any plugin hook.
pub fn register_engine_extensions(
    extensions: &ExtensionHost,
    store: Arc<SessionStore>,
    metrics: Arc<dyn MetricsStore>,
    admin_ctx: Arc<TiAdminContext>,
    embedder_extensions: Vec<Arc<dyn Extension>>,
) -> horsie_core::Result<()> {
    extensions.register_extension(Arc::new(SessionStoreExtension::new(store.clone())))?;
    extensions.register_extension(Arc::new(SessionContextExtension::new(store.clone())))?;
    extensions.register_extension(Arc::new(CoreToolsExtension))?;
    extensions.register_extension(Arc::new(ScheduleExtension::new(store.clone())))?;
    extensions.register_extension(Arc::new(TiAdminExtension::new(admin_ctx.clone())))?;
    extensions.register_extension(Arc::new(SpaceBotExtension::new(admin_ctx.clone())))?;
    extensions.register_extension(Arc::new(crate::ti_memory_tool::TiMemoryExtension::new(
        store.clone(),
    )))?;
    extensions.register_extension(Arc::new(crate::ti_plugins_tool::TiPluginsExtension::new(
        store.clone(),
    )))?;
    extensions.register_extension(Arc::new(crate::ti_page_tool::TiPageExtension::new(
        admin_ctx.clone(),
    )))?;
    extensions.register_extension(Arc::new(
        crate::ti_user_inbox_tool::TiUserInboxExtension::new(admin_ctx.clone()),
    ))?;
    extensions.register_extension(Arc::new(
        crate::inter_space_tool::InterSpaceExtension::new(admin_ctx.clone()),
    ))?;
    extensions.register_extension(Arc::new(
        crate::horsie_message_user_tool::HorsieMessageUserExtension::new(admin_ctx.clone()),
    ))?;
    extensions.register_extension(Arc::new(crate::ti_secrets_tool::TiSecretsExtension::new(
        admin_ctx.clone(),
    )))?;
    extensions.register_extension(Arc::new(OversightExtension::new(admin_ctx.clone())))?;
    extensions.register_extension(Arc::new(ServerControlExtension::new(admin_ctx)))?;
    extensions.register_extension(Arc::new(BotInboxExtension::new(store.clone())))?;
    for ext in embedder_extensions {
        extensions.register_extension(ext)?;
    }
    extensions.register_extension(Arc::new(MetricsExtension::new(
        store.clone(),
        metrics,
        Arc::new(estimate_turn_cost_usd),
    )))?;
    // Last, so the built-in security gates always run before any plugin hook.
    extensions.register_extension(Arc::new(PluginHooksExtension::new(store)))?;
    Ok(())
}

/// Builds the [`McpManager`] with the MCP credential store (#HorsieDev/262). `prefer_keyring`
/// selects the OS keyring for values (the desktop app); headless servers use the DB store.
/// `HORSIE_SECRETS_STORE=db|keyring` overrides either.
pub fn build_mcp_manager(store: Arc<SessionStore>, prefer_keyring: bool) -> Arc<McpManager> {
    let secrets = horsie_extensions::SecretManager::with_default_store(store.clone(), prefer_keyring);
    tracing::info!(
        value_store = secrets.value_store_kind().as_str(),
        "mcp secrets: credential store ready"
    );
    McpManager::with_secrets(store, Some(secrets))
}

/// Result of [`ServerState::reset_bot_worker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetWorkerResult {
    pub bot_id: String,
    pub session_id: String,
    pub killed_pid: Option<u32>,
    pub was_running: bool,
    pub drained_pending: bool,
}

/// Shared headless Ti Agent server runtime state.
pub struct ServerState {
    pub data_dir: PathBuf,
    pub started_at: Instant,
    pub store: Arc<SessionStore>,
    pub metrics: Arc<dyn MetricsStore>,
    pub mcp_manager: Arc<McpManager>,
    pub providers: Arc<ProviderRegistry>,
    pub extensions: Arc<ExtensionHost>,
    pub agent: Arc<Agent>,
    pub runtimes: Arc<RuntimeRegistry>,
    pub settings: Arc<SettingsService>,
    pub notifications: Arc<crate::notifications::NotificationDispatcher>,
    pub event_tx: broadcast::Sender<ServerEvent>,
    pub active_runs: Arc<Mutex<HashMap<String, CancellationToken>>>,
    /// Whether the currently executing turn for each active session is `unattended` (e.g., a Bot
    /// Inbox wake-up or scheduled wake-up) vs an interactive user turn (`false`). Used by the
    /// mid-turn pending-message drainer so wake-ups and real user messages are never merged into
    /// the same turn.
    active_run_unattended: Arc<Mutex<HashMap<String, bool>>>,
    /// When the current active turn for a session started.
    turn_started_at: Arc<Mutex<HashMap<String, DateTime<Utc>>>>,
    /// Most recent live activity timestamp (turn start/end or agent event) per session.
    last_activity_at: Arc<Mutex<HashMap<String, DateTime<Utc>>>>,
    /// Notified whenever a session is removed from `active_runs` so delete/archive waits wake up
    /// immediately as soon as the cancelled turn exits.
    run_finished_notify: Arc<tokio::sync::Notify>,
    /// Sessions whose Claude Code CLI woke up (a background task finished) while a run was
    /// active; that run takes one more turn before it exits. Locked after `active_runs`.
    resume_requests: Arc<Mutex<HashSet<String>>>,
    pub session_thinking_levels: Arc<Mutex<HashMap<String, ThinkingLevel>>>,
    /// Running sessions cancelled by archiving or deleting them (by a user or a bot tool); their
    /// interrupted turn is not reported to the maintainer. See [`Self::cancel_without_report`].
    pub unreported_cancels: Arc<Mutex<HashSet<String>>>,
    /// Running sessions cancelled by a user's Stop ([`Self::user_interrupt_session`]): messages
    /// their run popped but never ran are dropped and reported, not requeued. Cleared when the
    /// run loop exits.
    user_stops: Mutex<HashSet<String>>,
    /// Tool stops ([`Self::stop_session`]) in progress per session. While one is, it starts the
    /// queue itself, so a stopped run that exits doesn't (see `run_queue_left_by_stop`).
    tool_stops: Mutex<HashMap<String, usize>>,
    /// Held while a stop tears down a session's runtime resources (external CLI / worker), so a
    /// queue started after the stop never overlaps that teardown.
    resource_teardowns: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Running bot sessions cancelled by an API pause; if their turn finishes interrupted,
    /// [`Self::wake_settle_for`] requeues the turn's wake-up events for resume instead of
    /// treating the interrupt like a user Stop. Cleared when the run loop exits.
    pause_cancels: Arc<Mutex<HashSet<String>>>,
    /// Serializes sending a wake-up (record + send/queue) with settling a bot turn, so a turn
    /// that ends never mistakes a prompt that is about to be queued for one it consumed.
    wake_lock: Mutex<()>,
    /// Session run loops still running (cancelled ones included), for the shutdown wait.
    live_run_loops: std::sync::atomic::AtomicUsize,
    /// Base retry delay ([`WAKE_RETRY_BASE`]; tests shorten it).
    wake_retry_base_ms: AtomicU64,
    /// The last logged reason a bot's pending wake-up is held, so it is logged once per change.
    wake_hold_logged: Arc<Mutex<HashMap<String, String>>>,
    pub claude_code_sign_in: ClaudeCodeSignIn,
    pub agy_sign_in: AgySignIn,
    /// The Claude Code runtime, for its kept-alive CLIs (also registered in `runtimes`).
    pub claude_code: Arc<ClaudeCodeRuntime>,
    /// The Pi runtime, for mid-turn steering notifications (also registered in `runtimes`).
    pub pi: Arc<PiAgentRuntime>,
    /// The Antigravity (agy) runtime, for mid-turn steering notifications (also registered in `runtimes`).
    pub agy: Arc<AgyRuntime>,
    /// Whether this server is embedded in the desktop app or running headless.
    mode: AtomicU8,
    /// True while draining active turns before a restart; rejects new turn dispatches.
    draining: AtomicBool,
    /// True once a restart has been triggered.
    restarting: AtomicBool,
    /// Git ref currently being deployed, if a deploy was triggered via `ti_server_control`.
    deploying_ref: Mutex<Option<String>>,
    /// Injectable process-level executor for `ti_server_control` (`restart` / `deploy`).
    server_control_executor: std::sync::RwLock<Arc<dyn ServerControlExecutor>>,
    /// Injectable light-model auto-router for untagged Comms messages.
    comms_auto_router: std::sync::RwLock<Arc<dyn crate::comms_router::CommsAutoRouter>>,
    pub shutdown: CancellationToken,
}

impl ServerState {
    /// `embedder_extensions` builds extra extensions from the shared store; the headless
    /// `ti-server` passes none.
    pub fn initialize(
        data_dir: PathBuf,
        embedder_extensions: impl FnOnce(&Arc<SessionStore>) -> Vec<Arc<dyn Extension>>,
    ) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(&data_dir)?;
        let providers = ProviderRegistry::new();
        let (state_changes_tx, state_changes_rx) = broadcast::channel::<TiStateChange>(64);
        let store = SessionStore::open(&data_dir)?;
        let settings =
            SettingsService::load(store.clone(), providers.clone(), state_changes_tx.clone());
        let metrics: Arc<dyn MetricsStore> = SqliteMetricsStore::open_in_data_dir(&data_dir)?;
        store.set_metrics_store(metrics.clone());
        {
            let backfill_store = store.clone();
            let backfill_metrics = metrics.clone();
            tokio::task::spawn_blocking(move || {
                if let Err(err) = backfill_metrics_from_session_store(
                    &backfill_store,
                    backfill_metrics.as_ref(),
                    estimate_turn_cost_usd,
                ) {
                    tracing::warn!(error = %err, "failed to backfill baseline metrics");
                }
                if let Err(err) = backfill_store.backfill_issue_session_links() {
                    tracing::warn!(error = %err, "failed to backfill issue session links");
                }
            });
        }
        let _ = store
            .purge_expired_archived_sessions(settings.read(|s| s.archive_retention_days));

        let tools = ToolRegistry::new();
        let admin_ctx = TiAdminContext::new(store.clone(), settings.clone(), state_changes_tx);

        let extensions = ExtensionHost::new(tools, providers.clone());
        register_engine_extensions(
            &extensions,
            store.clone(),
            metrics.clone(),
            admin_ctx.clone(),
            embedder_extensions(&store),
        )?;

        let mcp_manager = build_mcp_manager(store.clone(), false);

        let agent = Agent::new(extensions.clone());
        {
            let policy_store = store.clone();
            agent.set_space_policy_resolver(Arc::new(move |session_id| {
                Some(policy_store.space_policy_for_session(session_id))
            }));
        }
        {
            let profile_store = store.clone();
            agent.set_subagent_profile_resolver(Arc::new(move |session_id, agent_name| {
                resolve_session_subagent_profile(&profile_store, session_id, agent_name)
            }));
        }
        agent.set_session_tool_provider(mcp_manager.clone());

        let state = Self::from_shared_components(
            data_dir,
            store,
            metrics,
            mcp_manager,
            providers,
            extensions,
            agent,
            settings,
            true,
        );
        state.bind_admin_context(&admin_ctx);
        state.spawn_ti_state_bridge(state_changes_rx, true);
        Ok(state)
    }

    /// True only when an embedder registered the computer-control tool.
    pub fn computer_control_available(&self) -> bool {
        self.extensions.tools.get(COMPUTER_CONTROL_TOOL_NAME).is_ok()
    }

    /// Forwards `ti_*` / space-bot tool state changes to SSE clients and dispatches
    /// server-owned session operations (`SendSessionMessage` with `MESSAGE_ORIGIN_BOT_DELEGATED`
    /// and `CancelSession`) on `ServerState` in both standalone and desktop embedded modes.
    pub fn spawn_ti_state_bridge(
        self: &Arc<Self>,
        mut state_rx: broadcast::Receiver<TiStateChange>,
        _drive_sessions: bool,
    ) {
        let bridge_state = self.clone();
        let bridge_shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = bridge_shutdown.cancelled() => break,
                    ev = state_rx.recv() => {
                        match ev {
                            Ok(TiStateChange::SettingsUpdated) => {
                                bridge_state.emit_settings_updated();
                            }
                            Ok(TiStateChange::SpacesUpdated) => {
                                bridge_state.emit_spaces_updated(None);
                            }
                            Ok(TiStateChange::BotsUpdated) => {
                                bridge_state.emit_bots_updated(None, None);
                            }
                            Ok(TiStateChange::SessionsUpdated) => {
                                bridge_state.emit_sessions_updated(None, None);
                            }
                            Ok(TiStateChange::IssuesUpdated) => {
                                bridge_state.emit_issues_updated(None, None);
                            }
                            Ok(TiStateChange::PagesUpdated { space_id, page_id }) => {
                                bridge_state.emit_pages_updated(Some(space_id), page_id);
                            }
                            Ok(TiStateChange::UserInboxUpdated { item_id, space_id }) => {
                                bridge_state.emit_user_inbox_updated(item_id, space_id);
                            }
                            Ok(TiStateChange::InterSpaceMessageCreated { message }) => {
                                bridge_state.emit_inter_space_message_created(&message);
                            }
                            Ok(TiStateChange::BotMessageUserCreated { item, severity }) => {
                                bridge_state.emit_comms_feed_item_created(&item);
                                if severity >= InboxSeverity::Warning {
                                    bridge_state
                                        .notifications
                                        .dispatch_bot_message_user(&item, severity);
                                }
                            }
                            Ok(TiStateChange::BotInboxUpdated { bot_id }) => {
                                let space_id = bridge_state
                                    .store
                                    .get_bot(&bot_id)
                                    .ok()
                                    .flatten()
                                    .map(|b| b.space_id)
                                    .unwrap_or_default();
                                bridge_state.emit_bot_inbox_updated(space_id, bot_id);
                                bridge_state.process_bot_inbox_wakeups(Utc::now());
                            }
                            Ok(TiStateChange::SendSessionMessage { session_id, prompt, .. }) => {
                                // Always dispatch on ServerState (which owns `active_runs` in both
                                // standalone and desktop embedded modes) with explicit
                                // `MESSAGE_ORIGIN_BOT_DELEGATED` so bot-delegated prompts never
                                // route through the human HTTP endpoint or appear as "You" in Comms.
                                if let Err(err) = bridge_state
                                    .send_or_queue_content_message_with_origin(
                                        &session_id,
                                        vec![ContentBlock::Text { text: prompt }],
                                        None,
                                        false,
                                        None,
                                        Some(horsie_core::MESSAGE_ORIGIN_BOT_DELEGATED),
                                    )
                                {
                                    tracing::warn!(session_id = %session_id, error = %err, "failed to send delegated session message");
                                }
                            }
                            Ok(TiStateChange::CancelSession { session_id }) => {
                                // Always cancel on ServerState (which owns `active_runs` in both
                                // standalone and desktop embedded modes).
                                bridge_state.cancel_without_report(&session_id);
                            }
                            Ok(_) => {}
                            Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });
    }

    /// Builds a [`ServerState`] backed by caller-owned shared runtime components
    /// (used by desktop Local Auto-Managed Server Mode so SQLite, MCP, and desktop
    /// extensions such as `computer_control` are shared with zero duplication).
    #[allow(clippy::too_many_arguments)]
    pub fn from_shared_components(
        data_dir: PathBuf,
        store: Arc<SessionStore>,
        metrics: Arc<dyn MetricsStore>,
        mcp_manager: Arc<McpManager>,
        providers: Arc<ProviderRegistry>,
        extensions: Arc<ExtensionHost>,
        agent: Arc<Agent>,
        settings: Arc<SettingsService>,
        spawn_background_loops: bool,
    ) -> Arc<Self> {
        let (event_tx, _) = broadcast::channel(4096);
        let shutdown = CancellationToken::new();
        let active_run_unattended = Arc::new(Mutex::new(HashMap::new()));
        let make_drainer = |drain_store: Arc<SessionStore>,
                            run_unattended: Arc<Mutex<HashMap<String, bool>>>|
         -> horsie_core::PendingMessagesDrainer {
            Arc::new(move |session_id| {
                let current_unattended = run_unattended
                    .lock()
                    .expect("active_run_unattended mutex poisoned")
                    .get(session_id)
                    .copied()
                    .unwrap_or(false);
                drain_store
                    .drain_pending_messages_for_mode(session_id, current_unattended)
                    .unwrap_or_default()
            })
        };
        agent.set_pending_messages_drainer(make_drainer(
            store.clone(),
            active_run_unattended.clone(),
        ));
        let runtimes = RuntimeRegistry::new();
        runtimes.register(NativeAgentRuntime::new(agent.clone()));
        let cc_runtime = {
            let cc_settings = settings.clone();
            let cc_runtime = ClaudeCodeRuntime::new(
                store.clone(),
                agent.clone(),
                Arc::new(move || cc_settings.read(|s| s.external_agents.claude_code.clone())),
            );
            cc_runtime.set_pending_messages_drainer(make_drainer(
                store.clone(),
                active_run_unattended.clone(),
            ));
            runtimes.register(cc_runtime.clone());
            cc_runtime
        };
        let pi_runtime = {
            let pi_settings = settings.clone();
            let pi_runtime = PiAgentRuntime::new(
                store.clone(),
                agent.clone(),
                Arc::new(move || pi_settings.read(|s| s.external_agents.pi.clone())),
            );
            pi_runtime.set_pending_messages_drainer(make_drainer(
                store.clone(),
                active_run_unattended.clone(),
            ));
            runtimes.register(pi_runtime.clone());
            pi_runtime
        };
        let agy_runtime = {
            let agy_settings = settings.clone();
            let agy_runtime = AgyRuntime::new(
                store.clone(),
                agent.clone(),
                Arc::new(move || agy_settings.read(|s| s.external_agents.agy.clone())),
            );
            agy_runtime.set_pending_messages_drainer(make_drainer(
                store.clone(),
                active_run_unattended.clone(),
            ));
            agy_runtime.set_mcp_manager(mcp_manager.clone());
            runtimes.register(agy_runtime.clone());
            agy_runtime
        };

        let claude_code_sign_in = ClaudeCodeSignIn::new(data_dir.clone());
        let agy_sign_in = AgySignIn::new();
        let notifications =
            crate::notifications::NotificationDispatcher::new(settings.clone(), store.clone());

        let state = Arc::new(Self {
            data_dir,
            started_at: Instant::now(),
            store,
            metrics,
            mcp_manager,
            providers: providers.clone(),
            extensions,
            agent,
            runtimes,
            settings: settings.clone(),
            notifications,
            event_tx,
            active_runs: Arc::new(Mutex::new(HashMap::new())),
            active_run_unattended,
            turn_started_at: Arc::new(Mutex::new(HashMap::new())),
            last_activity_at: Arc::new(Mutex::new(HashMap::new())),
            run_finished_notify: Arc::new(tokio::sync::Notify::new()),
            resume_requests: Arc::new(Mutex::new(HashSet::new())),
            session_thinking_levels: Arc::new(Mutex::new(HashMap::new())),
            unreported_cancels: Arc::new(Mutex::new(HashSet::new())),
            user_stops: Mutex::new(HashSet::new()),
            tool_stops: Mutex::new(HashMap::new()),
            resource_teardowns: Mutex::new(HashMap::new()),
            pause_cancels: Arc::new(Mutex::new(HashSet::new())),
            wake_lock: Mutex::new(()),
            live_run_loops: std::sync::atomic::AtomicUsize::new(0),
            wake_retry_base_ms: AtomicU64::new(WAKE_RETRY_BASE.as_millis() as u64),
            wake_hold_logged: Arc::new(Mutex::new(HashMap::new())),
            claude_code_sign_in,
            agy_sign_in,
            claude_code: cc_runtime.clone(),
            pi: pi_runtime,
            agy: agy_runtime,
            mode: AtomicU8::new(ServerRunMode::HeadlessServer.to_u8()),
            draining: AtomicBool::new(false),
            restarting: AtomicBool::new(false),
            deploying_ref: Mutex::new(None),
            server_control_executor: std::sync::RwLock::new(Arc::new(
                DefaultServerControlExecutor,
            )),
            comms_auto_router: std::sync::RwLock::new(Arc::new(
                crate::comms_router::LlmCommsAutoRouter::new(
                    providers.clone(),
                    settings.clone(),
                ),
            )),
            shutdown,
        });

        let weak_runs = Arc::downgrade(&state.active_runs);
        state.store.set_running_sessions_probe(Arc::new(move || {
            weak_runs
                .upgrade()
                .and_then(|runs| runs.lock().ok().map(|r| r.keys().cloned().collect()))
                .unwrap_or_default()
        }));

        let weak_state = Arc::downgrade(&state);
        cc_runtime.set_parked_cli_handler(Arc::new(move |session_id, event| {
            if let Some(state) = weak_state.upgrade() {
                state.on_parked_cli_event(session_id, event);
            }
        }));

        let weak_autonomy_state = Arc::downgrade(&state);
        state.agent.set_confirmation_bypass_resolver(Arc::new(
            move |session_id, call, reason, unattended| {
                weak_autonomy_state
                    .upgrade()
                    .and_then(|s| s.evaluate_root_autonomy_bypass(session_id, call, reason, unattended))
            },
        ));

        match state
            .store
            .dismiss_open_approval_user_inbox_items(Some("Expired on server restart"))
        {
            Ok(count) if count > 0 => {
                tracing::info!(
                    count,
                    "dismissed stale open approval/question user inbox items on startup"
                );
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "failed to dismiss stale open approval/question user inbox items on startup"
                );
            }
        }

        // "Secret not set" inbox items raised/resolved by the credential store (#HorsieDev/262).
        if let Some(secrets) = state.mcp_manager.secrets() {
            let weak = Arc::downgrade(&state);
            secrets.set_notifier(Arc::new(move |notice| {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                match notice {
                    horsie_extensions::SecretNotice::InboxUpdated { item_id, space_id } => {
                        state.emit_user_inbox_updated(item_id, Some(space_id));
                    }
                }
            }));
        }

        state.spawn_agent_event_bridge();
        if spawn_background_loops {
            state.spawn_background_loops();
        }

        state
    }

    pub fn emit_state_change(&self, event: ServerEvent) {
        let _ = self.event_tx.send(event);
    }

    pub fn emit_spaces_updated(&self, space_id: Option<String>) {
        self.emit_state_change(ServerEvent::SpacesUpdated(StateChangePayload::new(
            space_id.clone(),
            space_id,
        )));
    }

    pub fn emit_sessions_updated(&self, space_id: Option<String>, session_id: Option<String>) {
        self.emit_state_change(ServerEvent::SessionsUpdated(StateChangePayload::new(
            space_id,
            session_id,
        )));
    }

    pub fn emit_session_updated(&self, session: &SessionMeta) {
        let status = self.session_status(&session.id, session.updated_at);
        let api_session = to_api_session_with_status(session, &status);
        self.emit_state_change(ServerEvent::SessionUpdated(SessionUpdatedEvent::new(
            api_session,
        )));
    }

    pub fn emit_session_deleted(&self, space_id: String, session_id: String) {
        self.emit_state_change(ServerEvent::SessionDeleted(SessionDeletedEvent::new(
            space_id, session_id,
        )));
    }

    pub fn emit_issues_updated(&self, space_id: Option<String>, issue_id: Option<String>) {
        self.emit_state_change(ServerEvent::IssuesUpdated(StateChangePayload::new(
            space_id,
            issue_id,
        )));
    }

    pub fn emit_issue_updated(&self, issue: &IssueMeta) {
        self.emit_state_change(ServerEvent::IssueUpdated(IssueUpdatedEvent::new(
            to_api_issue(issue),
        )));
    }

    pub fn emit_issue_deleted(&self, space_id: String, issue_id: String) {
        self.emit_state_change(ServerEvent::IssueDeleted(IssueDeletedEvent::new(
            space_id, issue_id,
        )));
    }

    pub fn emit_pages_updated(&self, space_id: Option<String>, page_id: Option<String>) {
        self.emit_state_change(ServerEvent::PagesUpdated(StateChangePayload::new(
            space_id, page_id,
        )));
    }

    pub fn emit_page_deleted(&self, space_id: String, page_id: String) {
        self.emit_state_change(ServerEvent::PageDeleted(PageDeletedEvent::new(
            space_id, page_id,
        )));
    }

    pub fn emit_comms_feed_item_created(&self, record: &horsie_extensions::CommsFeedItemRecord) {
        let sender_avatar_url = if record.sender_type == "bot" {
            record
                .sender_space_id
                .as_deref()
                .and_then(|sid| self.store.get_space_bot(sid).ok().flatten())
                .and_then(|bot| bot.avatar_url())
        } else {
            None
        };
        let item =
            crate::convert::to_api_comms_feed_item_with_avatar(record, sender_avatar_url);
        self.emit_state_change(ServerEvent::CommsFeedItemCreated(
            CommsFeedItemCreatedEvent::new(item),
        ));
    }

    fn emit_user_comms_feed_item(&self, sess: &SessionMeta, msg: &Message) {
        if !horsie_extensions::is_human_user_message(msg, false) {
            return;
        }
        let body = horsie_extensions::extract_visible_text(msg);
        let attachments = horsie_extensions::extract_comms_attachments(msg);
        if body.is_empty() && attachments.is_empty() {
            return;
        }
        let is_maintainer = self
            .store
            .resolve_session_identity(&sess.id)
            .ok()
            .flatten()
            .is_some_and(|id| id.is_maintainer());
        if !is_maintainer && sess.parent_session_id.is_some() {
            return;
        }
        // Materialize inline base64 attachments to the session's attachments directory BEFORE
        // broadcasting CommsFeedItemCreated so SSE subscribers never race JSONL persistence
        // or pending-message dequeue.
        if !attachments.is_empty() {
            crate::routes::comms::persist_inline_session_attachments(&self.store, &sess.id, msg);
        }
        let space_name = self
            .store
            .get_space(&sess.space_id)
            .ok()
            .flatten()
            .map(|s| s.name)
            .unwrap_or_else(|| sess.space_id.clone());
        let record = if is_maintainer {
            horsie_extensions::CommsFeedItemRecord {
                id: msg.id.clone(),
                source_kind: "user_to_maintainer".to_string(),
                created_at: msg.created_at.to_rfc3339(),
                sender_type: "user".to_string(),
                sender_name: "You".to_string(),
                sender_icon: None,
                sender_space_id: None,
                sender_space_name: None,
                recipient_alias: format!("@{space_name}"),
                recipient_space_id: Some(sess.space_id.clone()),
                recipient_space_name: Some(space_name),
                recipient_session_id: Some(sess.id.clone()),
                recipient_session_title: None,
                subject: None,
                body,
                kind: None,
                thread_id: None,
                hop_count: None,
                attachments,
                routed_by: None,
            }
        } else {
            horsie_extensions::CommsFeedItemRecord {
                id: msg.id.clone(),
                source_kind: "user_to_session".to_string(),
                created_at: msg.created_at.to_rfc3339(),
                sender_type: "user".to_string(),
                sender_name: "You".to_string(),
                sender_icon: None,
                sender_space_id: None,
                sender_space_name: None,
                recipient_alias: format!("@{space_name} · {}", sess.title),
                recipient_space_id: Some(sess.space_id.clone()),
                recipient_space_name: Some(space_name),
                recipient_session_id: Some(sess.id.clone()),
                recipient_session_title: Some(sess.title.clone()),
                subject: None,
                body,
                kind: None,
                thread_id: None,
                hop_count: None,
                attachments,
                routed_by: None,
            }
        };
        if let Err(err) = self.store.insert_comms_feed_item(&record) {
            tracing::warn!(
                session_id = %sess.id,
                message_id = %record.id,
                error = %err,
                "failed to persist user comms feed item"
            );
        }
        self.emit_comms_feed_item_created(&record);
    }

    fn emit_maintainer_reply_comms_feed_item(
        &self,
        session_id: &str,
        space_id: &str,
        turn_messages: &[Message],
    ) {
        if !self
            .store
            .resolve_session_identity(session_id)
            .ok()
            .flatten()
            .is_some_and(|id| id.is_maintainer())
        {
            return;
        }
        let Some((msg, body, attachments)) = maintainer_reply_for_comms(turn_messages) else {
            return;
        };
        let space_map = self.store.comms_space_bot_map();
        let (space_name, _bot_name, bot_icon) = space_map
            .get(space_id)
            .map(|info| {
                (
                    info.space_name.clone(),
                    info.bot_name.clone(),
                    info.bot_icon.clone(),
                )
            })
            .unwrap_or_else(|| {
                let fallback = if space_id == horsie_core::ROOT_SPACE_ID {
                    horsie_extensions::ROOT_SPACE_NAME.to_string()
                } else {
                    space_id.to_string()
                };
                let icon = (space_id == horsie_core::ROOT_SPACE_ID).then(|| "🤖".to_string());
                (fallback.clone(), fallback, icon)
            });
        if !attachments.is_empty() {
            for m in turn_messages.iter().filter(|m| m.role == Role::Assistant) {
                crate::routes::comms::persist_inline_session_attachments(&self.store, session_id, m);
            }
        }
        let record = horsie_extensions::CommsFeedItemRecord {
            id: msg.id.clone(),
            source_kind: "maintainer_to_user".to_string(),
            created_at: msg.created_at.to_rfc3339(),
            sender_type: "bot".to_string(),
            sender_name: space_name.clone(),
            sender_icon: bot_icon,
            sender_space_id: Some(space_id.to_string()),
            sender_space_name: Some(space_name),
            recipient_alias: "@You".to_string(),
            recipient_space_id: None,
            recipient_space_name: None,
            recipient_session_id: Some(session_id.to_string()),
            recipient_session_title: None,
            subject: None,
            body,
            kind: None,
            thread_id: None,
            hop_count: None,
            attachments,
            routed_by: None,
        };
        if let Err(err) = self.store.insert_comms_feed_item(&record) {
            tracing::warn!(
                session_id = %session_id,
                message_id = %record.id,
                error = %err,
                "failed to persist maintainer reply comms feed item"
            );
        }
        self.emit_comms_feed_item_created(&record);
    }

    pub fn emit_inter_space_message_created(
        &self,
        record: &horsie_extensions::InterSpaceMessageRecord,
    ) {
        let space_bot_map = self.store.comms_space_bot_map();
        let spaces: HashMap<String, (String, String)> = space_bot_map
            .iter()
            .map(|(id, info)| {
                (
                    id.clone(),
                    (
                        info.space_name.clone(),
                        info.bot_icon.clone().unwrap_or_default(),
                    ),
                )
            })
            .collect();
        let message = crate::convert::to_api_inter_space_message(record, &spaces);
        self.emit_state_change(ServerEvent::InterSpaceMessageCreated(
            InterSpaceMessageCreatedEvent::new(message),
        ));
        let feed_item = horsie_extensions::inter_space_record_to_feed_item(record, &space_bot_map);
        self.emit_comms_feed_item_created(&feed_item);
    }

    pub fn emit_bots_updated(&self, space_id: Option<String>, bot_id: Option<String>) {
        self.emit_state_change(ServerEvent::BotsUpdated(StateChangePayload::new(
            space_id,
            bot_id,
        )));
    }

    pub fn unread_bot_inbox_count(&self, bot_id: &str) -> u64 {
        self.store
            .list_bot_inbox_messages(bot_id, true, 1000)
            .map(|list| list.len() as u64)
            .unwrap_or(0)
    }

    pub fn build_bot_summary(&self, bot: &BotMeta) -> BotSummary {
        let status = self.session_status(&bot.session_id, bot.updated_at);
        BotSummary::new(
            to_api_bot_with_status(bot, &status),
            self.unread_bot_inbox_count(&bot.id),
            status.is_running,
            Some(status.state.as_str().to_string()),
        )
    }

    pub fn emit_bot_updated(&self, bot: &BotMeta) {
        let status = self.session_status(&bot.session_id, bot.updated_at);
        self.emit_state_change(ServerEvent::BotUpdated(BotUpdatedEvent::new(
            to_api_bot_with_status(bot, &status),
            self.unread_bot_inbox_count(&bot.id),
            status.is_running,
        )));
    }

    pub fn emit_bot_deleted(&self, space_id: String, bot_id: String) {
        self.emit_state_change(ServerEvent::BotDeleted(BotDeletedEvent::new(
            space_id, bot_id,
        )));
    }

    pub fn emit_bot_inbox_updated(&self, space_id: String, bot_id: String) {
        let unread_count = self.unread_bot_inbox_count(&bot_id);
        self.emit_state_change(ServerEvent::BotInboxUpdated(BotInboxUpdatedEvent::new(
            space_id,
            bot_id,
            unread_count,
        )));
    }

    pub fn to_api_user_inbox_item(
        &self,
        record: &horsie_extensions::UserInboxItemRecord,
    ) -> horsie_api::user_inbox::UserInboxItem {
        crate::convert::to_api_user_inbox_item_hydrated(
            record,
            &self.agent.approval_broker,
            &self.agent.question_broker,
        )
    }

    pub fn emit_user_inbox_updated(&self, item_id: Option<String>, space_id: Option<String>) {
        let open_count = self
            .store
            .count_open_user_inbox_items(None)
            .unwrap_or(0);
        let item = item_id
            .as_deref()
            .and_then(|id| self.store.get_user_inbox_item(id).ok().flatten())
            .map(|rec| self.to_api_user_inbox_item(&rec));
        self.emit_state_change(ServerEvent::UserInboxUpdated(
            horsie_api::events::UserInboxUpdatedEvent::new(item_id, space_id, open_count, item),
        ));
    }

    pub fn emit_settings_updated(&self) {
        self.emit_state_change(ServerEvent::SettingsUpdated(StateChangePayload::new(
            None, None,
        )));
    }

    pub fn build_session_usage(
        &self,
        sess: &SessionMeta,
        messages: &[Message],
    ) -> SessionUsageSummary {
        let context_window = self
            .lookup_model_context_window(&sess.provider_id, &sess.model_id)
            .map(|w| w as u64);

        let mut context_used = 0u64;
        let mut total_input = 0u64;
        let mut total_output = 0u64;
        let mut total_cache_read = 0u64;
        let mut total_cache_write = 0u64;
        let mut turns_with_usage = 0u64;

        for msg in messages {
            let Some(u) = &msg.usage else {
                continue;
            };
            if u.is_empty() {
                continue;
            }
            turns_with_usage += 1;
            if u.input_tokens > 0 {
                context_used = u.input_tokens;
            }
            total_input = total_input.saturating_add(u.input_tokens);
            total_output = total_output.saturating_add(u.output_tokens);
            total_cache_read = total_cache_read.saturating_add(u.cache_read_tokens.unwrap_or(0));
            total_cache_write = total_cache_write.saturating_add(u.cache_write_tokens.unwrap_or(0));
        }

        SessionUsageSummary::new(
            sess.id.clone(),
            context_used,
            context_window,
            total_input,
            total_output,
            total_cache_read,
            total_cache_write,
            turns_with_usage,
            None,
        )
    }

    pub fn build_session_view(
        &self,
        sess: &SessionMeta,
        limit: Option<usize>,
        before_id: Option<&str>,
        text_only: bool,
    ) -> anyhow::Result<SessionViewResponse> {
        let all_messages = self.store.load_messages(&sess.id)?;
        let usage = self.build_session_usage(sess, &all_messages);

        let end_idx = if let Some(bid) = before_id {
            all_messages
                .iter()
                .position(|m| m.id == bid)
                .unwrap_or(all_messages.len())
        } else {
            all_messages.len()
        };

        let (start_idx, has_more) = if let Some(lim) = limit {
            if end_idx > lim {
                (end_idx - lim, true)
            } else {
                (0, false)
            }
        } else {
            (0, false)
        };

        let slice = &all_messages[start_idx..end_idx];
        let oldest_message_id = slice.first().map(|m| m.id.clone());
        let api_messages = slice
            .iter()
            .map(|m| to_api_message(m, text_only))
            .collect();

        let pending_question = self
            .agent
            .question_broker
            .pending_for_session(&sess.id)
            .map(|q| to_api_question_request(&q));
        let pending_approval = self
            .agent
            .approval_broker
            .pending_for_session(&sess.id)
            .map(|a| to_api_approval_request(&a));

        let active_subagents = self
            .agent
            .subagents
            .list_for_parent(&sess.id)
            .into_iter()
            .filter(|r| r.status == horsie_core::SubagentStatus::Running)
            .map(|r| {
                ActiveSubagentInfo::new(
                    r.subagent_id.clone(),
                    r.tool_call_id,
                    r.title,
                    r.subagent_id,
                )
            })
            .collect();

        let pending_messages = self
            .store
            .list_pending_messages(&sess.id)
            .unwrap_or_default()
            .iter()
            .map(|m| to_api_message(m, text_only))
            .collect();

        let status = self.session_status(&sess.id, sess.updated_at);
        Ok(SessionViewResponse::new(
            to_api_session_with_status(sess, &status),
            api_messages,
            has_more,
            oldest_message_id,
            usage,
            pending_question,
            pending_approval,
            active_subagents,
            pending_messages,
        ))
    }

    pub fn is_session_running(&self, session_id: &str) -> bool {
        self.active_runs
            .lock()
            .expect("active_runs mutex poisoned")
            .contains_key(session_id)
    }

    /// Computes live runtime status (`state`, `is_running`, `current_turn_started_at`,
    /// `last_activity_at`) for `session_id` using `active_runs`, question/approval brokers, and
    /// parked external CLIs.
    pub fn session_status(
        &self,
        session_id: &str,
        updated_at: DateTime<Utc>,
    ) -> SessionStatusSnapshot {
        let is_running = self.is_session_running(session_id);
        let waiting_for_input = self
            .agent
            .question_broker
            .pending_for_session(session_id)
            .is_some()
            || self
                .agent
                .approval_broker
                .pending_for_session(session_id)
                .is_some();

        let state = if waiting_for_input {
            SessionRunState::WaitingForInput
        } else if is_running {
            SessionRunState::Running
        } else if self.claude_code.is_parked(session_id) {
            SessionRunState::WaitingOnBackgroundTasks
        } else {
            SessionRunState::Idle
        };

        let current_turn_started_at = if is_running {
            self.turn_started_at
                .lock()
                .expect("turn_started_at mutex poisoned")
                .get(session_id)
                .copied()
        } else {
            None
        };

        let live_activity = self
            .last_activity_at
            .lock()
            .expect("last_activity_at mutex poisoned")
            .get(session_id)
            .copied();
        let last_activity_at = match live_activity {
            Some(ts) if ts > updated_at => ts,
            _ => updated_at,
        };

        SessionStatusSnapshot {
            state,
            is_running,
            current_turn_started_at,
            last_activity_at,
        }
    }

    /// Tool-initiated stop (`space_sessions stop`, `ti_bots reset_worker` fallback): interrupts the
    /// turn like [`Self::halt_session_turn`], then runs the messages queued for the session (e.g.
    /// sent while the turn waited on an approval) as the next turn, in queue order. It never drops
    /// them: a message the stopped run had already popped goes back to the front of the queue, a
    /// paused bot keeps them queued, and a turn that doesn't exit in time starts them itself when
    /// it does exit (see `run_queue_left_by_stop`). A bot's queued wake-ups go back to its inbox
    /// instead, so they aren't counted.
    pub async fn stop_session(self: &Arc<Self>, session_id: &str) -> SessionStopOutcome {
        let bot = self.store.get_bot_by_session_id(session_id).ok().flatten();
        // While this stop runs, it alone starts the queue (so `queued_resumed` is its own result).
        *self
            .tool_stops
            .lock()
            .expect("tool_stops mutex poisoned")
            .entry(session_id.to_string())
            .or_default() += 1;
        let was_running = self.halt_session_turn(session_id).await;
        // Counted once the stopped run has exited and put back anything it had popped.
        let queued_messages = self
            .store
            .count_pending_messages(session_id, bot.is_some())
            .unwrap_or(0);
        let can_resume = queued_messages > 0 && !bot.as_ref().is_some_and(|b| b.paused);
        let mut queued_resumed = can_resume
            && self.cancelled_run_exited(session_id)
            && self.dispatch_pending_messages(session_id);
        {
            let mut stops = self.tool_stops.lock().expect("tool_stops mutex poisoned");
            if let Some(n) = stops.get_mut(session_id) {
                *n -= 1;
                if *n == 0 {
                    stops.remove(session_id);
                }
            }
        }
        // The stopped run may have exited between the check above and now, when it still left
        // the queue to this stop.
        if can_resume && !queued_resumed && self.cancelled_run_exited(session_id) {
            queued_resumed = self.dispatch_pending_messages(session_id);
        }
        if queued_messages > 0 {
            tracing::info!(
                session_id = %session_id,
                queued_messages,
                queued_resumed,
                "stop kept queued messages for the next turn"
            );
        }
        SessionStopOutcome {
            was_running,
            queued_messages,
            queued_resumed,
        }
    }

    /// Clears `session_turns_in_flight` for `session_id` only when the server is not shutting
    /// down, no turn is active in `active_runs`, and no Claude Code CLI is parked waiting on
    /// background tasks. Serialized under `active_runs` so it cannot race with a turn starting
    /// or exiting.
    fn clear_turn_in_flight_if_idle(&self, session_id: &str) {
        let runs = self.active_runs.lock().expect("active_runs mutex poisoned");
        if !self.shutdown.is_cancelled()
            && !runs.contains_key(session_id)
            && !self.claude_code.is_parked(session_id)
        {
            let _ = self.store.clear_turn_in_flight(session_id);
        }
    }

    /// Discards any kept-alive Claude Code CLI parked for `session_id` and clears its in-flight
    /// restart marker if the session is now idle.
    pub async fn discard_parked_session(&self, session_id: &str) {
        self.claude_code.discard_parked(session_id).await;
        self.clear_turn_in_flight_if_idle(session_id);
    }

    /// Interrupts a running turn (or parked background-task CLI) on `session_id`, awaits runtime
    /// resource teardown, and keeps the session unarchived. If a wedged ACP worker ignores
    /// `session/cancel` past the cancel grace window, forcefully kills and evicts it.
    /// Returns `true` if the session was running or waiting on background tasks; safe and
    /// idempotent when already idle. Leaves queued messages alone.
    async fn halt_session_turn(self: &Arc<Self>, session_id: &str) -> bool {
        // Taken before the cancel, so the stopped run can't start its queue mid-teardown.
        let teardown = self.teardown_lock(session_id).lock_owned().await;
        let token = self
            .active_runs
            .lock()
            .expect("active_runs mutex poisoned")
            .get(session_id)
            .cloned();
        let was_parked = self.claude_code.is_parked(session_id);
        self.cancel_session_interactive_prompts(session_id, "Session cancelled");
        let was_running = if let Some(ref tok) = token {
            tok.cancel();
            true
        } else {
            was_parked
        };
        self.runtimes.cancel_session_resources(session_id).await;
        drop(teardown);

        if token.is_some() {
            let grace = self.agy.cancel_grace() + Duration::from_millis(500);
            if !self.wait_for_cancelled_run_exit(session_id, grace).await {
                tracing::warn!(
                    session_id = %session_id,
                    grace_ms = grace.as_millis() as u64,
                    "session did not stop within cancel grace; force-resetting wedged ACP worker"
                );
                let _ = self.agy.force_reset_worker(session_id).await;
                let _ = self
                    .wait_for_cancelled_run_exit(session_id, Duration::from_secs(2))
                    .await;
            }
        } else if was_parked {
            self.clear_turn_in_flight_if_idle(session_id);
            let report =
                self.record_session_turn_outcome(session_id, SessionTurnOutcome::Interrupted);
            if let Ok(Some(updated)) = self.store.get_session(session_id) {
                self.emit_session_updated(&updated);
            }
            self.deliver_bot_inbox_event(report);
        }
        was_running
    }

    async fn wait_for_session_idle(&self, session_id: &str, timeout: Duration) -> bool {
        self.wait_for_run_state(timeout, || !self.is_session_running(session_id))
            .await
    }

    /// Waits until the cancelled run of `session_id` has exited: the session is idle, or the run
    /// now registered is a new one (a cancelled run that exits starts the queued messages itself).
    async fn wait_for_cancelled_run_exit(&self, session_id: &str, timeout: Duration) -> bool {
        self.wait_for_run_state(timeout, || self.cancelled_run_exited(session_id))
            .await
    }

    /// The lock a stop holds while it tears down `session_id`'s runtime resources.
    fn teardown_lock(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.resource_teardowns
            .lock()
            .expect("resource_teardowns mutex poisoned")
            .entry(session_id.to_string())
            .or_default()
            .clone()
    }

    /// No cancelled run is left on `session_id` (it's idle, or running a new, live turn).
    fn cancelled_run_exited(&self, session_id: &str) -> bool {
        self.active_runs
            .lock()
            .expect("active_runs mutex poisoned")
            .get(session_id)
            .is_none_or(|tok| !tok.is_cancelled())
    }

    async fn wait_for_run_state(&self, timeout: Duration, done: impl Fn() -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.run_finished_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if done() {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return done();
            }
        }
    }

    /// Starts a fresh turn for `session_id` from the next queued `pending_messages` entry if the
    /// session is currently idle and the server is not draining. Returns `true` if a turn was
    /// dispatched.
    pub fn dispatch_pending_messages(self: &Arc<Self>, session_id: &str) -> bool {
        if self.is_draining() {
            return false;
        }
        let Ok(Some(sess)) = self.store.get_session(session_id) else {
            return false;
        };
        let now = Utc::now();
        let started = {
            let mut runs = self.active_runs.lock().expect("active_runs mutex poisoned");
            if self.is_draining() || runs.contains_key(session_id) {
                return false;
            }
            let Some((msg, unattended)) = self
                .store
                .pop_next_pending_message_with_mode(session_id)
                .ok()
                .flatten()
            else {
                return false;
            };
            let tok = self.shutdown.child_token();
            runs.insert(session_id.to_string(), tok.clone());
            self.active_run_unattended
                .lock()
                .expect("active_run_unattended mutex poisoned")
                .insert(session_id.to_string(), unattended);
            self.turn_started_at
                .lock()
                .expect("turn_started_at mutex poisoned")
                .insert(session_id.to_string(), now);
            self.last_activity_at
                .lock()
                .expect("last_activity_at mutex poisoned")
                .insert(session_id.to_string(), now);
            (msg, unattended, tok)
        };
        let (msg, unattended, cancel_token) = started;
        self.emit_session_updated(&sess);
        let state = self.clone();
        let sid = session_id.to_string();
        let space_id = sess.space_id.clone();
        tokio::spawn(async move {
            state
                .run_session_loop(sid, space_id, vec![msg], unattended, cancel_token)
                .await;
        });
        true
    }

    /// Terminates and evicts a bot's active or warm ACP worker (and cancels any wedged running
    /// turn cleanly without dropping queued `pending_messages`), waits for `running` state to
    /// clear, and optionally dispatches a fresh turn to drain queued `pending_messages`.
    pub async fn reset_bot_worker(
        self: &Arc<Self>,
        bot_id: &str,
        drain_pending: bool,
    ) -> anyhow::Result<ResetWorkerResult> {
        let Some(bot) = self.store.get_bot(bot_id)? else {
            anyhow::bail!("Bot '{bot_id}' not found.");
        };
        let sid = bot.session_id.clone();
        let token = self
            .active_runs
            .lock()
            .expect("active_runs mutex poisoned")
            .get(&sid)
            .cloned();
        let was_running = token.is_some() || self.claude_code.is_parked(&sid);
        let had_active_run = token.is_some();

        self.cancel_session_interactive_prompts(&sid, "Session cancelled");
        if let Some(tok) = token {
            tok.cancel();
        }
        let killed_pid = self.agy.force_reset_worker(&sid).await;
        self.runtimes.cancel_session_resources(&sid).await;
        if !had_active_run && was_running {
            self.clear_turn_in_flight_if_idle(&sid);
        }

        let idle = self
            .wait_for_session_idle(&sid, Duration::from_secs(5))
            .await;
        if !idle {
            tracing::warn!(
                bot_id = %bot.id,
                session_id = %sid,
                killed_pid = ?killed_pid,
                "bot session still marked running after reset_bot_worker wait timeout"
            );
        }

        let drained_pending = if drain_pending && !bot.paused && idle {
            let dispatched = self.dispatch_pending_messages(&sid);
            self.process_bot_inbox_wakeups(Utc::now());
            dispatched || self.is_session_running(&sid)
        } else {
            false
        };

        tracing::info!(
            bot_id = %bot.id,
            session_id = %sid,
            killed_pid = ?killed_pid,
            was_running,
            drained_pending,
            "reset bot worker completed"
        );

        Ok(ResetWorkerResult {
            bot_id: bot.id,
            session_id: sid,
            killed_pid,
            was_running,
            drained_pending,
        })
    }

    pub fn running_session_ids(&self) -> HashSet<String> {
        self.active_runs
            .lock()
            .expect("active_runs mutex poisoned")
            .keys()
            .cloned()
            .collect()
    }

    pub fn server_mode(&self) -> ServerRunMode {
        ServerRunMode::from_u8(self.mode.load(Ordering::Relaxed))
    }

    pub fn set_server_mode(&self, mode: ServerRunMode) {
        self.mode.store(mode.to_u8(), Ordering::Relaxed);
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// Atomically transitions `draining` from `false` to `true` while holding `active_runs` so
    /// no concurrent turn dispatch can insert into `active_runs` after draining begins. Returns
    /// `false` if already draining or restarting.
    pub fn try_begin_draining(&self) -> bool {
        let _runs = self.active_runs.lock().expect("active_runs mutex poisoned");
        self.draining
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub fn clear_draining(&self) {
        self.draining.store(false, Ordering::SeqCst);
    }

    pub fn is_restarting(&self) -> bool {
        self.restarting.load(Ordering::SeqCst)
    }

    pub fn set_restarting(&self, restarting: bool) {
        self.restarting.store(restarting, Ordering::SeqCst);
    }

    pub fn deploying_ref(&self) -> Option<String> {
        self.deploying_ref
            .lock()
            .expect("deploying_ref mutex poisoned")
            .clone()
    }

    pub fn set_deploying_ref(&self, git_ref: Option<String>) {
        *self
            .deploying_ref
            .lock()
            .expect("deploying_ref mutex poisoned") = git_ref;
    }

    pub fn server_control_executor(&self) -> Arc<dyn ServerControlExecutor> {
        self.server_control_executor
            .read()
            .expect("server_control_executor rwlock poisoned")
            .clone()
    }

    pub fn set_server_control_executor(&self, executor: Arc<dyn ServerControlExecutor>) {
        *self
            .server_control_executor
            .write()
            .expect("server_control_executor rwlock poisoned") = executor;
    }

    pub fn comms_auto_router(&self) -> Arc<dyn crate::comms_router::CommsAutoRouter> {
        self.comms_auto_router
            .read()
            .expect("comms_auto_router rwlock poisoned")
            .clone()
    }

    pub fn set_comms_auto_router(&self, router: Arc<dyn crate::comms_router::CommsAutoRouter>) {
        *self
            .comms_auto_router
            .write()
            .expect("comms_auto_router rwlock poisoned") = router;
    }

    pub(crate) fn run_finished_notify(&self) -> &Arc<tokio::sync::Notify> {
        &self.run_finished_notify
    }

    /// Wires `admin_ctx` so management tools (`space_sessions`, `ti_sessions`, `ti_spaces`,
    /// `ti_bots`, `ti_server_status`, `ti_server_control`) can inspect/control the live server,
    /// inspect live session state, and cancel/stop/await active session turns directly.
    pub fn bind_admin_context(self: &Arc<Self>, admin_ctx: &TiAdminContext) {
        admin_ctx.set_server_state(Arc::downgrade(self));
        let weak = Arc::downgrade(self);
        admin_ctx.set_session_canceller(Arc::new(move |session_ids| {
            let weak = weak.clone();
            Box::pin(async move {
                if let Some(state) = weak.upgrade() {
                    state.cancel_sessions_and_wait(&session_ids).await;
                }
            })
        }));

        let weak = Arc::downgrade(self);
        admin_ctx.set_session_status_probe(Arc::new(move |session_id, updated_at| {
            if let Some(state) = weak.upgrade() {
                state.session_status(session_id, updated_at)
            } else {
                SessionStatusSnapshot {
                    state: SessionRunState::Idle,
                    is_running: false,
                    current_turn_started_at: None,
                    last_activity_at: updated_at,
                }
            }
        }));

        let weak = Arc::downgrade(self);
        admin_ctx.set_session_stopper(Arc::new(move |session_id| {
            let weak = weak.clone();
            Box::pin(async move {
                if let Some(state) = weak.upgrade() {
                    state.stop_session(&session_id).await
                } else {
                    SessionStopOutcome::default()
                }
            })
        }));
    }

    /// Collects `session_id` and all descendant subagent session IDs.
    fn collect_session_tree(&self, session_id: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![session_id.to_string()];
        let mut seen = HashSet::new();
        while let Some(sid) = stack.pop() {
            if !seen.insert(sid.clone()) {
                continue;
            }
            if let Ok(children) = self.store.list_subagent_sessions(&sid) {
                for child in children {
                    stack.push(child.id);
                }
            }
            out.push(sid);
        }
        out
    }

    /// Cancels `session_ids` (plus any descendant subagent sessions) without reporting their
    /// interrupted turns, awaits runtime resource teardown (`cancel_session_resources`), and waits
    /// briefly for their active run loops to exit so no orphaned child process keeps mutating the
    /// workspace after delete/archive.
    pub async fn cancel_sessions_and_wait(&self, session_ids: &[String]) {
        const CANCEL_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

        let mut all_ids = Vec::new();
        let mut seen = HashSet::new();
        for sid in session_ids {
            for id in self.collect_session_tree(sid) {
                if seen.insert(id.clone()) {
                    all_ids.push(id);
                }
            }
        }
        if all_ids.is_empty() {
            return;
        }

        // 1. Drain pending messages, mark unreported, cancel brokers and active run tokens first
        //    so all turns begin tearing down concurrently.
        for sid in &all_ids {
            let _ = self.store.drain_pending_messages(sid);
            self.mark_unreported_cancel(sid);
            self.cancel_session_interactive_prompts(sid, "Session cancelled");
            if let Some(tok) = self
                .active_runs
                .lock()
                .expect("active_runs mutex poisoned")
                .get(sid)
                .cloned()
            {
                tok.cancel();
            }
        }

        // 2. Await runtime-level resource cancellation (e.g. active/parked external CLIs).
        for sid in &all_ids {
            self.runtimes.cancel_session_resources(sid).await;
            self.clear_turn_in_flight_if_idle(sid);
            if !self.is_session_running(sid) {
                self.unreported_cancels
                    .lock()
                    .expect("unreported_cancels mutex poisoned")
                    .remove(sid);
            }
        }

        // 3. Wait briefly for active run loops to finish and reap child processes.
        let deadline = tokio::time::Instant::now() + CANCEL_WAIT_TIMEOUT;
        loop {
            let notified = self.run_finished_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if all_ids.iter().all(|sid| !self.is_session_running(sid)) {
                break;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                let still_running: Vec<&str> = all_ids
                    .iter()
                    .filter(|sid| self.is_session_running(sid))
                    .map(String::as_str)
                    .collect();
                tracing::warn!(
                    sessions = ?still_running,
                    "timed out waiting for cancelled session turn(s) to exit"
                );
                break;
            }
        }

        // 4. Drop per-session policy grants ("Allow for this session", cached classifier
        //    allows): the sessions are being deleted or archived, so the grants must neither
        //    leak nor outlive them.
        for sid in &all_ids {
            self.agent.forget_session_policy_state(sid);
        }
    }

    /// Cancels a single session (plus any descendant subagent sessions) and waits for cleanup.
    pub async fn cancel_session_and_wait(&self, session_id: &str) {
        self.cancel_sessions_and_wait(&[session_id.to_string()])
            .await;
    }

    /// Cancels all sessions in `space_id` (regular, archived, bot, and subagent) before space
    /// deletion, skipping spaces that `SessionStore::delete_space` would reject.
    pub async fn cancel_space_sessions_and_wait(&self, space_id: &str) {
        if space_id == horsie_extensions::ROOT_SPACE_ID {
            return;
        }
        if self
            .store
            .list_user_spaces()
            .map(|s| s.len() <= 1)
            .unwrap_or(true)
        {
            return;
        }
        let session_ids = self
            .store
            .list_all_session_ids_in_space(space_id)
            .unwrap_or_default();
        self.cancel_sessions_and_wait(&session_ids).await;
    }

    /// Interrupts a running session (archive / delete) without reporting the interrupted turn to
    /// the space's maintainer bot.
    pub fn cancel_without_report(&self, session_id: &str) -> bool {
        self.mark_unreported_cancel(session_id);
        self.interrupt_session(session_id)
    }

    fn mark_unreported_cancel(&self, session_id: &str) {
        if self.is_session_running(session_id) || self.claude_code.is_parked(session_id) {
            self.unreported_cancels
                .lock()
                .expect("unreported_cancels mutex poisoned")
                .insert(session_id.to_string());
        }
    }

    /// A user's Stop (desktop / web / iOS, `POST /sessions/{id}/interrupt`): interrupts the turn
    /// and, because the user asked for everything to stop, drops the session's queued messages
    /// instead of running them. The drop is never silent: it returns one preview per dropped
    /// message and records a "queued message discarded" notice in the session transcript.
    /// Tools stop with [`Self::stop_session`] instead, which keeps the queue.
    pub fn user_interrupt_session(
        self: &Arc<Self>,
        session_id: &str,
    ) -> (bool, Vec<DiscardedMessage>) {
        // Marked before the cancel: a message the stopped run already popped is then dropped
        // and reported when the run exits, instead of requeued.
        self.user_stops
            .lock()
            .expect("user_stops mutex poisoned")
            .insert(session_id.to_string());
        // Drop the queue before cancelling, so the cancelled run can't exit first and start it.
        // Anything sent after this point runs once the stopped turn exits.
        let keep_unattended = matches!(self.store.get_bot_by_session_id(session_id), Ok(Some(_)));
        let discarded: Vec<DiscardedMessage> = self
            .store
            .discard_pending_messages_for_stop(session_id, keep_unattended)
            .unwrap_or_default()
            .iter()
            .map(|m| DiscardedMessage {
                id: m.id.clone(),
                preview: queued_message_preview(m),
            })
            .collect();
        let previews: Vec<String> = discarded.iter().map(|d| d.preview.clone()).collect();
        self.report_discarded_messages(session_id, &previews);
        let had_active_run = self.is_session_running(session_id);
        let (interrupted, report) = self.interrupt_session_inner(session_id);
        if !had_active_run {
            // No run loop to exit and clear the mark.
            self.user_stops
                .lock()
                .expect("user_stops mutex poisoned")
                .remove(session_id);
        }
        self.deliver_bot_inbox_event(report);
        (interrupted, discarded)
    }

    /// Records one transcript notice naming the queued messages a user's Stop dropped (`previews`,
    /// in queue order) and sends it live. Nothing when `previews` is empty.
    fn report_discarded_messages(&self, session_id: &str, previews: &[String]) {
        if previews.is_empty() {
            return;
        }
        let notice = discarded_messages_notice(previews);
        tracing::info!(
            session_id = %session_id,
            discarded = previews.len(),
            "user stop discarded queued messages"
        );
        let _ = self.store.record_error(session_id, &notice);
        let space_id = self
            .store
            .get_session(session_id)
            .ok()
            .flatten()
            .map(|s| s.space_id);
        let _ = self.event_tx.send(to_api_server_event(
            &AgentEvent::Error {
                session_id: session_id.to_string(),
                message: notice,
            },
            space_id,
        ));
    }

    pub fn interrupt_session(&self, session_id: &str) -> bool {
        let (interrupted, report) = self.interrupt_session_inner(session_id);
        if let Some(msg) = report {
            let space_id = self
                .store
                .get_bot(&msg.bot_id)
                .ok()
                .flatten()
                .map(|b| b.space_id)
                .unwrap_or_default();
            if space_id != horsie_core::ROOT_SPACE_ID
                && let Ok(Some(ti)) = self.store.get_space_bot(horsie_core::ROOT_SPACE_ID)
            {
                self.emit_bot_inbox_updated(ti.space_id, ti.id);
            }
            self.emit_bot_inbox_updated(space_id, msg.bot_id);
        }
        interrupted
    }

    fn interrupt_session_inner(
        &self,
        session_id: &str,
    ) -> (bool, Option<horsie_core::InboxMessage>) {
        // Check `active_runs` and claim any parked CLI synchronously under `active_runs` so
        // concurrent Stops or a racing `watch_parked_cli` exit can never double-emit an outcome,
        // and `is_parked(session_id)` flips to `false` before we return or deliver events.
        let (token, taken_parked) = {
            let runs = self.active_runs.lock().expect("active_runs mutex poisoned");
            let token = runs.get(session_id).cloned();
            let taken_parked = if token.is_none() {
                self.claude_code.take_parked_for_discard(session_id)
            } else {
                None
            };
            (token, taken_parked)
        };
        let was_parked = taken_parked.is_some();
        self.cancel_session_interactive_prompts(session_id, "Session cancelled");
        let runtimes = self.runtimes.clone();
        let sid = session_id.to_string();
        let event_tx = self.event_tx.clone();
        let space_id = if was_parked {
            self.store
                .get_session(session_id)
                .ok()
                .flatten()
                .map(|s| s.space_id)
        } else {
            None
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            // Taken now, before the cancel, so the stopped run can't start its queue before the
            // teardown below has finished (`run_queue_left_by_stop` waits on this lock).
            let lock = self.teardown_lock(session_id);
            let held = lock.clone().try_lock_owned().ok();
            handle.spawn(async move {
                let _teardown = match held {
                    Some(guard) => guard,
                    None => lock.lock_owned().await,
                };
                if let Some(discard) = taken_parked {
                    discard.kill().await;
                }
                runtimes.cancel_session_resources(&sid).await;
                if was_parked {
                    let _ = event_tx.send(ServerEvent::SessionsUpdated(StateChangePayload::new(
                        space_id,
                        Some(sid),
                    )));
                }
            });
        }
        if let Some(tok) = token {
            tok.cancel();
            (true, None)
        } else if was_parked {
            self.clear_turn_in_flight_if_idle(session_id);
            let report =
                self.record_session_turn_outcome(session_id, SessionTurnOutcome::Interrupted);
            (true, report)
        } else {
            (false, None)
        }
    }

    pub fn lookup_model_context_window(&self, provider_id: &str, model_id: &str) -> Option<usize> {
        let provider = self.providers.get(provider_id).ok()?;
        provider
            .models()
            .into_iter()
            .find(|m| m.id == model_id)
            .and_then(|m| m.context_window)
    }

    /// Sends a user message to a session immediately, or enqueues it if a turn is already active.
    pub fn send_or_queue_message(
        self: &Arc<Self>,
        session_id: &str,
        text: String,
        thinking_override: Option<ThinkingLevel>,
        unattended: bool,
    ) -> anyhow::Result<(String, bool)> {
        self.send_or_queue_content_message_with_id(
            session_id,
            vec![ContentBlock::Text { text }],
            thinking_override,
            unattended,
            None,
        )
    }

    /// Sends a multimodal user message (text, images, files) to a session immediately, or enqueues it.
    pub fn send_or_queue_content_message(
        self: &Arc<Self>,
        session_id: &str,
        content: Vec<ContentBlock>,
        thinking_override: Option<ThinkingLevel>,
        unattended: bool,
    ) -> anyhow::Result<(String, bool)> {
        self.send_or_queue_content_message_with_id(
            session_id,
            content,
            thinking_override,
            unattended,
            None,
        )
    }

    /// Sends or enqueues a multimodal user message, preserving a client-supplied `message_id` when
    /// provided (falling back to a newly generated UUID when omitted or blank).
    pub fn send_or_queue_content_message_with_id(
        self: &Arc<Self>,
        session_id: &str,
        content: Vec<ContentBlock>,
        thinking_override: Option<ThinkingLevel>,
        unattended: bool,
        message_id: Option<String>,
    ) -> anyhow::Result<(String, bool)> {
        let (msg_id, queued, _delivery) = self.send_or_queue_content_message_with_delivery(
            session_id,
            content,
            thinking_override,
            unattended,
            message_id,
        )?;
        Ok((msg_id, queued))
    }

    /// Same as [`Self::send_or_queue_content_message_with_id`], also returning how the message was
    /// delivered (`started`, `steered`, or `queued`).
    pub fn send_or_queue_content_message_with_delivery(
        self: &Arc<Self>,
        session_id: &str,
        content: Vec<ContentBlock>,
        thinking_override: Option<ThinkingLevel>,
        unattended: bool,
        message_id: Option<String>,
    ) -> anyhow::Result<(String, bool, MessageDeliveryMode)> {
        let (msg_id, queued, delivery, _created_at) = self
            .send_or_queue_content_message_with_delivery_and_timestamp(
                session_id,
                content,
                thinking_override,
                unattended,
                message_id,
            )?;
        Ok((msg_id, queued, delivery))
    }

    /// Same as [`Self::send_or_queue_content_message_with_delivery`], also returning the
    /// persisted `user_msg.created_at` timestamp so HTTP responses match SSE and stored rows.
    pub fn send_or_queue_content_message_with_delivery_and_timestamp(
        self: &Arc<Self>,
        session_id: &str,
        content: Vec<ContentBlock>,
        thinking_override: Option<ThinkingLevel>,
        unattended: bool,
        message_id: Option<String>,
    ) -> anyhow::Result<(String, bool, MessageDeliveryMode, chrono::DateTime<Utc>)> {
        self.send_or_queue_content_message_with_origin(
            session_id,
            content,
            thinking_override,
            unattended,
            message_id,
            None,
        )
    }

    /// Same as [`Self::send_or_queue_content_message_with_delivery_and_timestamp`], also
    /// persisting an explicit message `origin` (e.g. `MESSAGE_ORIGIN_HUMAN` for interactive HTTP
    /// sends or `MESSAGE_ORIGIN_BOT_DELEGATED` for maintainer-delegated session prompts).
    pub fn send_or_queue_content_message_with_origin(
        self: &Arc<Self>,
        session_id: &str,
        content: Vec<ContentBlock>,
        thinking_override: Option<ThinkingLevel>,
        unattended: bool,
        message_id: Option<String>,
        origin: Option<&str>,
    ) -> anyhow::Result<(String, bool, MessageDeliveryMode, chrono::DateTime<Utc>)> {
        self.send_or_queue_content_message_with_options(
            session_id,
            content,
            thinking_override,
            unattended,
            message_id,
            origin,
            false,
        )
    }

    /// Same as [`Self::send_or_queue_content_message_with_origin`], with an option to suppress
    /// emitting a per-session user `comms_feed_items` row & SSE event (used by grouped multi-agent
    /// and `@all` fan-out sends in `POST /api/v1/comms/send`).
    #[allow(clippy::too_many_arguments)]
    pub fn send_or_queue_content_message_with_options(
        self: &Arc<Self>,
        session_id: &str,
        content: Vec<ContentBlock>,
        thinking_override: Option<ThinkingLevel>,
        unattended: bool,
        message_id: Option<String>,
        origin: Option<&str>,
        suppress_comms_user_emit: bool,
    ) -> anyhow::Result<(String, bool, MessageDeliveryMode, chrono::DateTime<Utc>)> {
        if self.is_draining() {
            anyhow::bail!("server is draining for restart; new turns are temporarily rejected");
        }
        let sess = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| anyhow::anyhow!("session not found: {session_id}"))?;

        // Auto-resume a paused bot when the user sends an interactive message directly.
        if !unattended {
            if let Ok(Some(bot)) = self.store.get_bot_by_session_id(session_id) {
                if bot.paused {
                    tracing::info!(bot_id = %bot.id, reason = "user message", "resuming paused bot");
                    if self.store.set_bot_paused(&bot.id, false, Utc::now()).is_ok() {
                        if let Ok(Some(resumed)) = self.store.get_bot(&bot.id) {
                            self.emit_bot_updated(&resumed);
                        }
                    }
                }
            }
        }

        // Every attachment a session receives lands in its own attachments dir, the only one
        // its runtime can read; untrusted client `source_path`s are dropped here.
        let mut content = content;
        self.store.localize_attachments(session_id, &mut content);
        let mut user_msg = Message::new(Role::User, content);
        user_msg.origin = origin.map(str::to_string);
        if let Some(custom_id) = message_id
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
        {
            user_msg.id = custom_id;
        }
        let message_id = user_msg.id.clone();
        let created_at = user_msg.created_at;

        if let Some(level) = thinking_override {
            self.session_thinking_levels
                .lock()
                .expect("session_thinking_levels mutex poisoned")
                .insert(session_id.to_string(), level);
        }

        // Check if session already has an active turn; if so, enqueue as pending.
        // Re-check `is_draining()` under the `active_runs` lock to prevent a TOCTOU race with
        // `try_begin_draining()`.
        let now = Utc::now();
        let cancel_token = {
            let mut runs = self.active_runs.lock().expect("active_runs mutex poisoned");
            if self.is_draining() {
                anyhow::bail!("server is draining for restart; new turns are temporarily rejected");
            }
            if runs.contains_key(session_id) {
                self.store
                    .enqueue_pending_message_with_mode(session_id, &user_msg, unattended)?;
                let running_unattended = self
                    .active_run_unattended
                    .lock()
                    .expect("active_run_unattended mutex poisoned")
                    .get(session_id)
                    .copied()
                    .unwrap_or(false);
                let delivery = if running_unattended != unattended {
                    MessageDeliveryMode::Queued
                } else {
                    let waiting_for_input = self
                        .agent
                        .question_broker
                        .pending_for_session(session_id)
                        .is_some()
                        || self
                            .agent
                            .approval_broker
                            .pending_for_session(session_id)
                            .is_some();
                    let status = SessionStatusSnapshot {
                        state: if waiting_for_input {
                            SessionRunState::WaitingForInput
                        } else {
                            SessionRunState::Running
                        },
                        is_running: true,
                        current_turn_started_at: None,
                        last_activity_at: now,
                    };
                    let delivery = classify_message_delivery(&status, &sess.target);
                    if delivery == MessageDeliveryMode::Steered {
                        match sess.target {
                            AgentTarget::Agy { .. } => self.agy.notify_pending_message(session_id),
                            AgentTarget::Pi { .. } => self.pi.notify_steer(session_id),
                            _ => {}
                        }
                    }
                    delivery
                };
                if !unattended && !suppress_comms_user_emit {
                    self.emit_user_comms_feed_item(&sess, &user_msg);
                }
                return Ok((message_id, true, delivery, created_at));
            }
            let tok = self.shutdown.child_token();
            runs.insert(session_id.to_string(), tok.clone());
            self.active_run_unattended
                .lock()
                .expect("active_run_unattended mutex poisoned")
                .insert(session_id.to_string(), unattended);
            self.turn_started_at
                .lock()
                .expect("turn_started_at mutex poisoned")
                .insert(session_id.to_string(), now);
            self.last_activity_at
                .lock()
                .expect("last_activity_at mutex poisoned")
                .insert(session_id.to_string(), now);
            tok
        };

        if !unattended && !suppress_comms_user_emit {
            self.emit_user_comms_feed_item(&sess, &user_msg);
        }
        self.emit_session_updated(&sess);

        let state = self.clone();
        let sid = session_id.to_string();
        let space_id = sess.space_id.clone();
        tokio::spawn(async move {
            state
                .run_session_loop(sid, space_id, vec![user_msg], unattended, cancel_token)
                .await;
        });

        Ok((message_id, false, MessageDeliveryMode::Started, created_at))
    }

    /// Points a defaults-following bot's backing session at the current space/global default.
    /// `Ok(None)` when `sess` is not such a bot or already matches.
    fn follow_bot_default_target(&self, sess: &SessionMeta) -> Result<Option<SessionMeta>, String> {
        let Ok(Some(bot)) = self.store.get_bot_by_session_id(&sess.id) else {
            return Ok(None);
        };
        if bot.target.is_some() {
            return Ok(None);
        }
        let space = self.store.get_space(&sess.space_id).ok().flatten();
        let target = self
            .settings
            .default_target(space.as_ref())
            .map_err(|e| e.to_string())?;
        if target == sess.target {
            return Ok(None);
        }
        self.store
            .set_session_target(&sess.id, &target)
            .and_then(|_| self.store.get_session(&sess.id))
            .map_err(|e| format!("failed to apply the default target: {e}"))
    }

    /// A Claude Code CLI kept alive for background tasks woke up, timed out, or exited.
    fn on_parked_cli_event(self: &Arc<Self>, session_id: &str, event: ParkedCliEvent) {
        let outcome = match event {
            ParkedCliEvent::Woke => {
                self.resume_external_turn(session_id);
                return;
            }
            ParkedCliEvent::TimedOut {
                idle,
                background_tasks,
            } => SessionTurnOutcome::Failed(format!(
                "Claude Code was stopped after idling {} min with {background_tasks} background task(s) still running.",
                idle.as_secs() / 60
            )),
            ParkedCliEvent::Unclaimed { background_tasks } => {
                // A wake-up queued behind a running turn is moot now: the CLI is gone.
                self.resume_requests
                    .lock()
                    .expect("resume_requests mutex poisoned")
                    .remove(session_id);
                SessionTurnOutcome::Failed(format!(
                    "Claude Code finished background work ({background_tasks} task(s) left), but no turn picked it up in time, so it was stopped."
                ))
            }
            ParkedCliEvent::Exited { code: Some(0), .. } => SessionTurnOutcome::Interrupted,
            ParkedCliEvent::Exited {
                code,
                background_tasks,
            } => SessionTurnOutcome::Failed(format!(
                "Claude Code exited ({}) while {background_tasks} background task(s) were running.",
                code.map_or("terminated by signal".to_string(), |c| format!(
                    "exit code {c}"
                ))
            )),
        };
        self.clear_turn_in_flight_if_idle(session_id);
        let report = self.record_session_turn_outcome(session_id, outcome);
        if let Ok(Some(updated)) = self.store.get_session(session_id) {
            self.emit_session_updated(&updated);
        }
        self.deliver_bot_inbox_event(report);
    }

    /// Starts a turn with no new message for a session whose kept-alive Claude Code CLI started
    /// work on its own (a background task finished), so its output is persisted and reported.
    pub fn resume_external_turn(self: &Arc<Self>, session_id: &str) {
        if self.is_draining() {
            return;
        }
        let Ok(Some(sess)) = self.store.get_session(session_id) else {
            return;
        };
        // The session moved to another runtime: drop the CLI rather than run that runtime.
        if !matches!(sess.target, AgentTarget::ClaudeCode { .. }) {
            let state = self.clone();
            let sid = session_id.to_string();
            tokio::spawn(async move { state.discard_parked_session(&sid).await });
            return;
        }
        let unattended = matches!(self.store.get_bot_by_session_id(session_id), Ok(Some(_)));
        let cancel = {
            let mut runs = self.active_runs.lock().expect("active_runs mutex poisoned");
            if self.is_draining() {
                return;
            }
            if runs.contains_key(session_id) {
                self.resume_requests
                    .lock()
                    .expect("resume_requests mutex poisoned")
                    .insert(session_id.to_string());
                return;
            }
            let tok = self.shutdown.child_token();
            runs.insert(session_id.to_string(), tok.clone());
            self.active_run_unattended
                .lock()
                .expect("active_run_unattended mutex poisoned")
                .insert(session_id.to_string(), unattended);
            let now = Utc::now();
            self.turn_started_at
                .lock()
                .expect("turn_started_at mutex poisoned")
                .insert(session_id.to_string(), now);
            self.last_activity_at
                .lock()
                .expect("last_activity_at mutex poisoned")
                .insert(session_id.to_string(), now);
            tok
        };
        self.emit_session_updated(&sess);
        let state = self.clone();
        let sid = session_id.to_string();
        tokio::spawn(async move {
            state
                .run_session_loop(sid, sess.space_id, Vec::new(), unattended, cancel)
                .await;
        });
    }

    /// The next queued message (and its `unattended` flag), else an empty wake-up turn if one was
    /// requested; `None` ends the run (and sets `finished`, as the run is then already removed
    /// from `active_runs`).
    fn next_session_messages(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
        finished: &mut bool,
    ) -> Option<(Vec<Message>, bool)> {
        if self.is_draining() {
            let mut runs = self.active_runs.lock().expect("active_runs mutex poisoned");
            runs.remove(session_id);
            drop(runs);
            self.active_run_unattended
                .lock()
                .expect("active_run_unattended mutex poisoned")
                .remove(session_id);
            self.run_finished_notify.notify_waiters();
            *finished = true;
            return None;
        }
        if !cancel.is_cancelled()
            && let Some((m, msg_unattended)) = self
                .store
                .pop_next_pending_message_with_mode(session_id)
                .ok()
                .flatten()
        {
            return Some((vec![m], msg_unattended));
        }
        match self.resume_or_finish_run(session_id, cancel) {
            RunTransition::Message(m, msg_unattended) => Some((vec![m], msg_unattended)),
            RunTransition::Resume => {
                let resume_unattended =
                    matches!(self.store.get_bot_by_session_id(session_id), Ok(Some(_)));
                Some((Vec::new(), resume_unattended))
            }
            RunTransition::Finish => {
                *finished = true;
                None
            }
        }
    }

    /// Decides under the `active_runs` lock whether the run continues (for a queued message or a
    /// parked-CLI wake-up) or exits. Checking `pending_messages` under the same lock closes the
    /// race with `send_or_queue_content_message_with_delivery`, which enqueues under `active_runs`
    /// whenever the session is still running.
    fn resume_or_finish_run(&self, session_id: &str, cancel: &CancellationToken) -> RunTransition {
        let mut runs = self.active_runs.lock().expect("active_runs mutex poisoned");
        if !cancel.is_cancelled() && !self.is_draining() {
            // Preserves `ORDER BY unattended ASC, seq ASC` priority/mode separation from
            // #TiAgent/23, and runs before consuming `resume_requests` so a parked-CLI wake-up
            // isn't dropped when a queued message runs first.
            if let Some((m, msg_unattended)) = self
                .store
                .pop_next_pending_message_with_mode(session_id)
                .ok()
                .flatten()
            {
                return RunTransition::Message(m, msg_unattended);
            }
        }
        let resume = self
            .resume_requests
            .lock()
            .expect("resume_requests mutex poisoned")
            .remove(session_id);
        if resume && !cancel.is_cancelled() && !self.is_draining() {
            return RunTransition::Resume;
        }
        runs.remove(session_id);
        if !self.shutdown.is_cancelled() && !self.claude_code.is_parked(session_id) {
            let _ = self.store.clear_turn_in_flight(session_id);
        }
        self.pause_cancels
            .lock()
            .expect("pause_cancels mutex poisoned")
            .remove(session_id);
        drop(runs);
        self.active_run_unattended
            .lock()
            .expect("active_run_unattended mutex poisoned")
            .remove(session_id);
        self.turn_started_at
            .lock()
            .expect("turn_started_at mutex poisoned")
            .remove(session_id);
        self.last_activity_at
            .lock()
            .expect("last_activity_at mutex poisoned")
            .insert(session_id.to_string(), Utc::now());
        self.run_finished_notify.notify_waiters();
        RunTransition::Finish
    }

    async fn run_session_loop(
        self: Arc<Self>,
        session_id: String,
        space_id: String,
        initial_messages: Vec<Message>,
        unattended: bool,
        cancel: CancellationToken,
    ) {
        self.live_run_loops.fetch_add(1, Ordering::SeqCst);
        const MAX_CONSECUTIVE_IDLE_HANGS: u32 = 2;
        let mut next_messages = Some((initial_messages, unattended));
        let mut finished = false;
        let mut consecutive_idle_hangs: u32 = 0;
        // Inbox events for finished turns, delivered once the session shows as idle.
        let mut reports = Vec::new();

        while let Some((msgs, turn_unattended)) = next_messages {
            if cancel.is_cancelled() {
                // A wake-up among `msgs` (popped after a Stop, or at shutdown) never ran.
                self.settle_session_wakes(&session_id, WakeSettle::Requeue);
                self.keep_unrun_messages(&session_id, msgs, turn_unattended);
                break;
            }
            self.active_run_unattended
                .lock()
                .expect("active_run_unattended mutex poisoned")
                .insert(session_id.clone(), turn_unattended);

            let Ok(Some(mut sess)) = self.store.get_session(&session_id) else {
                break;
            };

            match self.follow_bot_default_target(&sess) {
                Ok(Some(resolved)) => sess = resolved,
                Ok(None) => {}
                Err(message) => {
                    tracing::warn!(session_id = %session_id, error = %message, "bot turn skipped");
                    reports.extend(
                        self.settle_session_wakes(&session_id, WakeSettle::Failed(message.clone())),
                    );
                    let api_ev = to_api_server_event(
                        &AgentEvent::Error {
                            session_id: session_id.clone(),
                            message,
                        },
                        Some(space_id.clone()),
                    );
                    let _ = self.event_tx.send(api_ev);
                    next_messages = self
                        .store
                        .pop_next_pending_message_with_mode(&session_id)
                        .ok()
                        .flatten()
                        .map(|(m, u)| (vec![m], u));
                    continue;
                }
            }

            let mut history = self
                .store
                .load_active_context(&session_id)
                .unwrap_or_default();

            let (permission_mode, default_thinking, max_subagents, classifier) =
                self.settings.read(|s| {
                    (
                        s.permission_mode,
                        s.thinking_level,
                        s.max_subagents_per_session,
                        s.classifier.clone(),
                    )
                });

            let thinking_level = self
                .session_thinking_levels
                .lock()
                .expect("session_thinking_levels mutex poisoned")
                .get(&session_id)
                .copied()
                .unwrap_or(default_thinking);

            // Every session and bot in a space runs in the space's workspace folder.
            let working_dir = match self.store.ensure_workspace_dir(&sess.space_id) {
                Ok(dir) => dir,
                Err(err) => {
                    let api_ev = to_api_server_event(
                        &AgentEvent::Error {
                            session_id: session_id.clone(),
                            message: format!("failed to prepare the space workspace: {err}"),
                        },
                        Some(space_id.clone()),
                    );
                    let _ = self.event_tx.send(api_ev);
                    let outcome = SessionTurnOutcome::Failed(format!(
                        "failed to prepare the space workspace: {err}"
                    ));
                    reports.extend(self.settle_session_wakes(
                        &session_id,
                        self.wake_settle_for(&session_id, &outcome),
                    ));
                    reports.extend(self.record_session_turn_outcome(&session_id, outcome));
                    break;
                }
            };

            let run_cfg = AgentRunConfig {
                session_id: session_id.clone(),
                provider_id: sess.provider_id.clone(),
                model_id: sess.model_id.clone(),
                working_dir,
                system_prompt: None,
                max_tokens: None,
                temperature: None,
                thinking_level: Some(thinking_level),
                max_subagents,
                permission_mode,
                unattended: turn_unattended,
                classifier,
                allowed_tools: None,
            };

            let had_real_user_message = !turn_unattended && !msgs.is_empty();
            let turn_triggered_by_human = !turn_unattended
                && msgs
                    .iter()
                    .rev()
                    .find(|m| m.role == Role::User)
                    .is_some_and(|m| {
                        horsie_extensions::is_human_user_message(m, false)
                            && (!horsie_extensions::extract_visible_text(m).is_empty()
                                || !horsie_extensions::extract_comms_attachments(m).is_empty())
                    });
            let history_len_before = history.len();

            // This turn takes the CLI if it already woke, so an earlier wake-up request is spent.
            self.resume_requests
                .lock()
                .expect("resume_requests mutex poisoned")
                .remove(&session_id);
            let in_flight = InFlightTurnMarker::mark(&self.store, &session_id, &self.shutdown);
            let outcome = match self.runtimes.get_for_target(&sess.target) {
                Ok(runtime) => {
                    match runtime
                        .run_turn_with_messages(&run_cfg, &mut history, msgs, cancel.clone())
                        .await
                    {
                        Ok(StopReason::Error) => SessionTurnOutcome::from_stop_reason(
                            &StopReason::Error,
                            self.last_turn_error(&session_id),
                        ),
                        Ok(stop_reason) => {
                            SessionTurnOutcome::from_stop_reason(&stop_reason, None)
                        }
                        // Nothing ran (an empty wake-up turn whose CLI hadn't woken).
                        Err(horsie_core::AgentError::NoTurn) => {
                            if self.claude_code.is_parked(&session_id) {
                                in_flight.keep();
                            } else {
                                in_flight.finish();
                            }
                            next_messages = self.next_session_messages(&session_id, &cancel, &mut finished);
                            continue;
                        }
                        Err(horsie_core::AgentError::Interrupted) => SessionTurnOutcome::Interrupted,
                        Err(_) if cancel.is_cancelled() => SessionTurnOutcome::Interrupted,
                        Err(err) => {
                            tracing::warn!(
                                session_id = %session_id,
                                runtime = %runtime.id(),
                                error = %err,
                                "runtime turn returned error"
                            );
                            SessionTurnOutcome::from_stop_reason(
                                &StopReason::Error,
                                self.last_turn_error(&session_id)
                                    .or_else(|| Some(err.to_string())),
                            )
                        }
                    }
                }
                Err(err) => {
                    let api_ev = to_api_server_event(
                        &AgentEvent::Error {
                            session_id: session_id.clone(),
                            message: err.to_string(),
                        },
                        Some(space_id.clone()),
                    );
                    let _ = self.event_tx.send(api_ev);
                    SessionTurnOutcome::Failed(err.to_string())
                }
            };
            let waiting_on_bg = self.claude_code.is_parked(&session_id);
            // A turn cut off by shutdown, or parked waiting on background tasks, stays in
            // `session_turns_in_flight` so a restart or crash reports it as `session_interrupted`.
            if waiting_on_bg
                || (self.shutdown.is_cancelled() && !matches!(outcome, SessionTurnOutcome::Finished))
            {
                in_flight.keep();
            } else {
                in_flight.finish();
            }
            // Settle bot wake-ups immediately once the turn result is known to narrow the
            // crash window between the turn's persisted messages and the settle commit.
            let (turn_reports, wake_triggered_by_human) = self
                .settle_session_wakes_with_human_flag(
                    &session_id,
                    self.wake_settle_for(&session_id, &outcome),
                );
            reports.extend(turn_reports);
            let turn_messages = history.get(history_len_before..).unwrap_or(&[]);
            if (turn_triggered_by_human || wake_triggered_by_human)
                && matches!(outcome, SessionTurnOutcome::Finished)
            {
                if !(wake_triggered_by_human
                    && !turn_triggered_by_human
                    && turn_called_horsie_message_user(turn_messages))
                {
                    self.emit_maintainer_reply_comms_feed_item(
                        &session_id,
                        &space_id,
                        turn_messages,
                    );
                }
            }
            if had_real_user_message && matches!(outcome, SessionTurnOutcome::Finished) {
                if let Some((reason, notice)) =
                    silent_user_turn_notice(history.get(history_len_before..).unwrap_or(&[]))
                {
                    tracing::warn!(
                        session_id = %session_id,
                        space_id = %space_id,
                        reason = %reason,
                        "interactive user turn ended without a substantive assistant reply"
                    );
                    let _ = self.store.record_error(&session_id, notice);
                    let api_ev = to_api_server_event(
                        &AgentEvent::Error {
                            session_id: session_id.clone(),
                            message: notice.to_string(),
                        },
                        Some(space_id.clone()),
                    );
                    let _ = self.event_tx.send(api_ev);
                }
            }
            let is_idle_hang = matches!(
                &outcome,
                SessionTurnOutcome::Failed(msg) if horsie_extensions::is_acp_idle_hang_message(msg)
            );
            if is_idle_hang {
                consecutive_idle_hangs += 1;
            } else {
                consecutive_idle_hangs = 0;
            }
            // Do not emit `session_finished` while the session is waiting on background tasks:
            // it will continue automatically and emit `session_finished` once it becomes idle.
            if !(waiting_on_bg && matches!(outcome, SessionTurnOutcome::Finished)) {
                reports.extend(self.record_session_turn_outcome(&session_id, outcome));
            }

            if consecutive_idle_hangs >= MAX_CONSECUTIVE_IDLE_HANGS {
                tracing::warn!(
                    session_id = %session_id,
                    consecutive_idle_hangs,
                    "stopping pending_messages drain after consecutive ACP idle-hang timeouts to prevent retry loop"
                );
                break;
            }

            if cancel.is_cancelled()
                && let Ok(Some(bot)) = self.store.get_bot_by_session_id(&session_id)
            {
                // Requeue any queued bot-inbox wake-ups BEFORE `next_session_messages` removes
                // `session_id` from `active_runs` and fires `run_finished_notify`, so callers
                // waiting on idle (e.g. `reset_bot_worker`) observe the requeued inbox rows.
                self.requeue_queued_wakes(&bot.id, &session_id);
            }

            next_messages = self.next_session_messages(&session_id, &cancel, &mut finished);
        }

        if !finished {
            if cancel.is_cancelled()
                && let Ok(Some(bot)) = self.store.get_bot_by_session_id(&session_id)
            {
                self.requeue_queued_wakes(&bot.id, &session_id);
            }
            let mut runs = self.active_runs.lock().expect("active_runs mutex poisoned");
            runs.remove(&session_id);
            if !self.shutdown.is_cancelled() && !self.claude_code.is_parked(&session_id) {
                let _ = self.store.clear_turn_in_flight(&session_id);
            }
            self.pause_cancels
                .lock()
                .expect("pause_cancels mutex poisoned")
                .remove(&session_id);
            drop(runs);
            self.active_run_unattended
                .lock()
                .expect("active_run_unattended mutex poisoned")
                .remove(&session_id);
            self.turn_started_at
                .lock()
                .expect("turn_started_at mutex poisoned")
                .remove(&session_id);
            self.last_activity_at
                .lock()
                .expect("last_activity_at mutex poisoned")
                .insert(session_id.clone(), Utc::now());
            self.run_finished_notify.notify_waiters();
        }
        self.unreported_cancels
            .lock()
            .expect("unreported_cancels mutex poisoned")
            .remove(&session_id);
        self.user_stops
            .lock()
            .expect("user_stops mutex poisoned")
            .remove(&session_id);
        if let Ok(Some(updated)) = self.store.get_session(&session_id) {
            self.emit_session_updated(&updated);
        } else {
            self.emit_sessions_updated(Some(space_id), Some(session_id.clone()));
        }
        // Only now, so a maintainer woken by these sees the session idle and can message it.
        for msg in reports {
            self.deliver_bot_inbox_event(Some(msg));
        }
        if cancel.is_cancelled() {
            self.run_queue_left_by_stop(&session_id);
        }
        self.live_run_loops.fetch_sub(1, Ordering::SeqCst);
    }

    /// A cancelled run pops nothing, so a stop leaves the queue behind. What is still queued when
    /// it exits was meant to run (a tool stop keeps the queue; a user Stop already dropped the
    /// earlier messages, so the rest were sent after it): start it now. Bot sessions keep their own
    /// wake-up handling, and archived / deleted sessions and shutdown start nothing.
    /// It waits for the stop's runtime teardown to finish first, and leaves the queue to a tool
    /// stop still in progress (which starts it itself).
    fn run_queue_left_by_stop(self: &Arc<Self>, session_id: &str) {
        if self.shutdown.is_cancelled()
            || matches!(self.store.get_bot_by_session_id(session_id), Ok(Some(_)))
            || !matches!(self.store.get_session(session_id), Ok(Some(s)) if s.archived_at.is_none())
        {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let state = self.clone();
        let sid = session_id.to_string();
        let teardown = self.teardown_lock(session_id);
        handle.spawn(async move {
            drop(teardown.lock().await);
            let tool_stop_running = state
                .tool_stops
                .lock()
                .expect("tool_stops mutex poisoned")
                .contains_key(&sid);
            if state.shutdown.is_cancelled() || tool_stop_running {
                return;
            }
            if state.dispatch_pending_messages(&sid) {
                tracing::info!(
                    session_id = %sid,
                    "stopped turn exited; running the messages queued behind it"
                );
            }
        });
    }

    /// `msgs` were popped for a turn that was cancelled before it ran. A user's Stop drops and
    /// reports them; any other stop puts them back at the front of the queue, so nothing is lost.
    /// Archive / delete and a bot pause drop the queue anyway, and a bot's wake-ups were already
    /// settled by the caller (their inbox events are redelivered).
    fn keep_unrun_messages(&self, session_id: &str, msgs: Vec<Message>, unattended: bool) {
        if msgs.is_empty() {
            return;
        }
        let archived_or_deleted = self
            .unreported_cancels
            .lock()
            .expect("unreported_cancels mutex poisoned")
            .contains(session_id);
        let bot_wake =
            unattended && matches!(self.store.get_bot_by_session_id(session_id), Ok(Some(_)));
        if archived_or_deleted || bot_wake || self.is_pause_cancelled(session_id) {
            return;
        }
        let user_stop = self
            .user_stops
            .lock()
            .expect("user_stops mutex poisoned")
            .contains(session_id);
        if user_stop {
            let previews: Vec<String> = msgs.iter().map(queued_message_preview).collect();
            self.report_discarded_messages(session_id, &previews);
        } else if let Err(err) = self
            .store
            .requeue_pending_messages_front(session_id, &msgs, unattended)
        {
            tracing::warn!(
                session_id = %session_id,
                error = %err,
                "failed to put a stopped turn's unrun messages back in the queue"
            );
        }
    }

    /// The newest error recorded for the session's current turn, if any.
    fn last_turn_error(&self, session_id: &str) -> Option<String> {
        self.store
            .load_trailing_notices(session_id)
            .ok()?
            .into_iter()
            .rev()
            // A user Stop's "queued messages discarded" notice is not a turn failure.
            .find(|(text, is_error)| *is_error && !text.starts_with(STOP_DISCARD_NOTICE_PREFIX))
            .map(|(text, _)| text)
    }

    /// Queues a finished / interrupted / failed turn in the space's maintainer bot's inbox, skipping
    /// bot, subagent, and root-space sessions, archive / delete cancels, and turns cut off by
    /// server shutdown. The caller delivers it with [`Self::deliver_bot_inbox_event`].
    fn record_session_turn_outcome(
        &self,
        session_id: &str,
        outcome: SessionTurnOutcome,
    ) -> Option<horsie_core::InboxMessage> {
        if self.shutdown.is_cancelled() {
            return None;
        }
        if matches!(outcome, SessionTurnOutcome::Finished) && self.claude_code.is_parked(session_id)
        {
            return None;
        }
        if self
            .unreported_cancels
            .lock()
            .expect("unreported_cancels mutex poisoned")
            .remove(session_id)
        {
            return None;
        }
        let sess = self.store.get_session(session_id).ok().flatten()?;
        if sess.archived_at.is_some() {
            return None;
        }
        self.notifications
            .dispatch_session_turn_outcome(&sess, &outcome);
        enqueue_session_turn_outcome_with_forwarded(&self.store, &sess, &outcome).delivery_target()
    }

    /// Dispatches desktop/iOS notifications for all non-archived sessions (root bot, space
    /// maintainers, and coding sessions) and queues an `Urgent` `session_waiting_for_input`
    /// bot inbox event for space coding sessions.
    fn record_session_waiting_for_input(
        &self,
        session_id: &str,
        kind: WaitingForInputKind,
    ) -> Option<horsie_core::InboxMessage> {
        if self.shutdown.is_cancelled() {
            return None;
        }
        match self.store.get_session(session_id) {
            Ok(Some(sess)) => {
                if sess.archived_at.is_some() {
                    return None;
                }
                self.notifications.dispatch_waiting_for_input(&sess, &kind);
                enqueue_session_waiting_for_input_with_forwarded(&self.store, &sess, &kind)
                    .delivery_target()
            }
            _ if horsie_core::is_builtin_root_session_id(session_id) => {
                self.notifications.dispatch_waiting_for_input_target(
                    horsie_core::ROOT_SPACE_ID,
                    session_id,
                    horsie_core::ROOT_SPACE_NAME,
                    &kind,
                );
                None
            }
            _ => None,
        }
    }

    /// Forwards an `ask_user` question (`AgentEvent::QuestionAsked`) into Comms Group Chat
    /// (`comms_feed_items` + `ServerEvent::CommsFeedItemCreated`) for any non-archived session
    /// belonging to a space or the built-in Horsie root bot. Non-fatal on persistence error.
    fn record_question_comms_feed_item(&self, request: &horsie_core::QuestionRequest) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let (space_id, recipient_session_title) = match self.store.get_session(&request.session_id)
        {
            Ok(Some(sess)) => {
                if sess.archived_at.is_some() {
                    return;
                }
                let is_maintainer = self
                    .store
                    .resolve_session_identity(&sess.id)
                    .ok()
                    .flatten()
                    .is_some_and(|id| id.is_maintainer());
                let title = if is_maintainer {
                    None
                } else {
                    Some(sess.title)
                };
                (sess.space_id, title)
            }
            _ if horsie_core::is_builtin_root_session_id(&request.session_id) => {
                (horsie_core::ROOT_SPACE_ID.to_string(), None)
            }
            _ => return,
        };
        let (space_name, sender_icon) =
            crate::horsie_message_user_tool::resolve_space_comms_sender(&self.store, &space_id);
        let record = horsie_extensions::CommsFeedItemRecord {
            id: horsie_core::new_id(),
            source_kind: QUESTION_SOURCE_KIND.to_string(),
            created_at: Utc::now().to_rfc3339(),
            sender_type: "bot".to_string(),
            sender_name: space_name.clone(),
            sender_icon,
            sender_space_id: Some(space_id),
            sender_space_name: Some(space_name),
            recipient_alias: "@You".to_string(),
            recipient_space_id: None,
            recipient_space_name: None,
            recipient_session_id: Some(request.session_id.clone()),
            recipient_session_title,
            subject: Some("Question".to_string()),
            body: format_question_comms_body(
                &request.prompt,
                &request.options,
                &request.session_id,
            ),
            kind: None,
            thread_id: None,
            hop_count: None,
            attachments: Vec::new(),
            routed_by: None,
        };
        if let Err(err) = self.store.insert_comms_feed_item(&record) {
            tracing::warn!(
                session_id = %request.session_id,
                question_id = %request.id,
                error = %err,
                "failed to persist question comms feed item"
            );
            return;
        }
        self.emit_comms_feed_item_created(&record);
    }

    /// Resolves `(space_id, bot_id, session_title)` for any non-archived session (root bot,
    /// space maintainer, or coding session). Returns `None` for archived or unknown sessions.
    fn resolve_user_inbox_session_context(
        &self,
        session_id: &str,
    ) -> Option<(String, Option<String>, String)> {
        let is_root_bot = horsie_core::is_builtin_root_session_id(session_id);
        match self.store.get_session(session_id) {
            Ok(Some(sess)) => {
                if sess.archived_at.is_some() {
                    return None;
                }
                let bot_id = self
                    .store
                    .get_bot_by_session_id(session_id)
                    .ok()
                    .flatten()
                    .map(|b| b.id)
                    .or_else(|| {
                        if is_root_bot {
                            self.store
                                .get_space_bot(horsie_core::ROOT_SPACE_ID)
                                .ok()
                                .flatten()
                                .map(|b| b.id)
                        } else {
                            None
                        }
                    });
                Some((sess.space_id, bot_id, sess.title))
            }
            _ if is_root_bot => {
                let bot_id = self
                    .store
                    .get_space_bot(horsie_core::ROOT_SPACE_ID)
                    .ok()
                    .flatten()
                    .map(|b| b.id);
                Some((
                    horsie_core::ROOT_SPACE_ID.to_string(),
                    bot_id,
                    horsie_core::ROOT_SPACE_NAME.to_string(),
                ))
            }
            _ => None,
        }
    }

    /// Surfaces a pending tool approval (`AgentEvent::ApprovalRequested`) for ANY non-archived
    /// session (root bot, space maintainers, and coding sessions) into User Inbox ("For Me")
    /// with a `horsie://session/<id>` link and live hydrated `pending_approval` + `expires_at`.
    fn record_approval_user_inbox_item(&self, request: &horsie_core::ApprovalRequest) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let Some((space_id, bot_id, session_title)) =
            self.resolve_user_inbox_session_context(&request.session_id)
        else {
            return;
        };
        let title = format_approval_user_inbox_title(&request.tool_name, &session_title);
        let summary = format_approval_user_inbox_summary(request);
        let prompt = format!("Allow {}?", truncate_chars(&request.tool_name, 48));
        match self.store.upsert_user_inbox_item_with_content(
            horsie_extensions::UpsertUserInboxItem {
                space_id,
                bot_id,
                session_id: Some(request.session_id.clone()),
                title,
                summary,
                kind: horsie_extensions::UserInboxKind::Approval,
                urgency: horsie_extensions::UserInboxUrgency::Urgent,
                link: Some(format!("horsie://session/{}", request.session_id)),
                dedup_key: Some(format!("approval:{}", request.id)),
            },
            Some(horsie_extensions::UserInboxContent {
                item_type: horsie_extensions::UserInboxItemType::Question,
                questions: vec![horsie_extensions::approval_user_inbox_question(&prompt)],
                system: true,
            }),
        ) {
            Ok(item) => {
                self.emit_user_inbox_updated(Some(item.id), Some(item.space_id));
            }
            Err(err) => {
                tracing::warn!(
                    session_id = %request.session_id,
                    approval_id = %request.id,
                    error = %err,
                    "failed to upsert approval user inbox item"
                );
            }
        }
    }

    /// Surfaces a pending `ask_user` question (`AgentEvent::QuestionAsked`) for ANY non-archived
    /// session (root bot, space maintainers, and coding sessions) into User Inbox ("For Me")
    /// with a `horsie://session/<id>` link and live hydrated `pending_question`.
    fn record_question_user_inbox_item(&self, request: &horsie_core::QuestionRequest) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let Some((space_id, bot_id, session_title)) =
            self.resolve_user_inbox_session_context(&request.session_id)
        else {
            return;
        };
        let title = format_question_user_inbox_title(&request.prompt, &session_title);
        let summary = format_question_user_inbox_summary(request);
        let prompt = match request.prompt.trim() {
            "" => "Answer".to_string(),
            p => p.to_string(),
        };
        let question = horsie_extensions::UserInboxQuestion {
            id: horsie_extensions::ASK_USER_QUESTION_ID.to_string(),
            prompt,
            options: request
                .options
                .iter()
                .map(|o| horsie_extensions::UserInboxOption {
                    id: o.id.clone(),
                    label: o.label.clone(),
                    description: o.description.clone(),
                })
                .collect(),
            multi: request.allow_multiple,
            // A question without options can only be answered in free text.
            allow_other: request.allow_freeform || request.options.is_empty(),
            default: Vec::new(),
        };
        let upsert = horsie_extensions::UpsertUserInboxItem {
            space_id,
            bot_id,
            session_id: Some(request.session_id.clone()),
            title,
            summary,
            kind: horsie_extensions::UserInboxKind::Decision,
            urgency: horsie_extensions::UserInboxUrgency::High,
            link: Some(format!("horsie://session/{}", request.session_id)),
            dedup_key: Some(format!("question:{}", request.id)),
        };
        let content = horsie_extensions::UserInboxContent {
            item_type: horsie_extensions::UserInboxItemType::Question,
            questions: vec![question],
            system: true,
        };
        // Fall back to a legacy item if the agent's options don't fit the structured shape
        // (e.g. duplicate option ids), so the prompt is still surfaced.
        let result = self
            .store
            .upsert_user_inbox_item_with_content(upsert.clone(), Some(content))
            .or_else(|err| match err {
                horsie_extensions::UserInboxError::Invalid(_) => {
                    self.store.upsert_user_inbox_item(upsert)
                }
                other => Err(other),
            });
        match result {
            Ok(item) => {
                self.emit_user_inbox_updated(Some(item.id), Some(item.space_id));
            }
            Err(err) => {
                tracing::warn!(
                    session_id = %request.session_id,
                    question_id = %request.id,
                    error = %err,
                    "failed to upsert question user inbox item"
                );
            }
        }
    }

    /// Auto-dismisses the User Inbox item associated with a resolved approval without waking
    /// the space maintainer or emitting a Comms feed item. Records `"Timed out"` when the
    /// decision indicates a timeout.
    fn dismiss_approval_user_inbox_item(
        &self,
        approval_id: &str,
        decision: &horsie_core::ApprovalDecision,
    ) {
        let dedup_key = format!("approval:{approval_id}");
        let note = match decision {
            // Exact match on `ApprovalBroker`'s timeout reason (same rule as
            // `approval_decision_user_inbox_answer`), so a user's deny reason that merely
            // mentions a timeout isn't labelled "Timed out".
            horsie_core::ApprovalDecision::Deny(reason)
                if reason.trim().eq_ignore_ascii_case("Timed out") =>
            {
                "Timed out"
            }
            _ => "Approval resolved",
        };
        let answers = approval_decision_user_inbox_answer(decision)
            .into_iter()
            .collect::<Vec<_>>();
        match self
            .store
            .close_transient_user_inbox_item_with_answers(&dedup_key, &answers, Some(note))
        {
            Ok(items) => {
                for item in items {
                    self.emit_user_inbox_updated(Some(item.id), Some(item.space_id));
                }
            }
            Err(err) => {
                tracing::warn!(
                    approval_id = %approval_id,
                    error = %err,
                    "failed to auto-dismiss approval user inbox item"
                );
            }
        }
    }

    /// Auto-dismisses the User Inbox item associated with an answered `ask_user` question
    /// (recording the structured answer) without waking the space maintainer or emitting
    /// extra Comms noise.
    fn dismiss_question_user_inbox_item(&self, answer: &horsie_core::QuestionAnswer) {
        let dedup_key = format!("question:{}", answer.question_id);
        let answers = question_answer_user_inbox_answer(answer)
            .into_iter()
            .collect::<Vec<_>>();
        match self.store.close_transient_user_inbox_item_with_answers(
            &dedup_key,
            &answers,
            Some("Question answered"),
        ) {
            Ok(items) => {
                for item in items {
                    self.emit_user_inbox_updated(Some(item.id), Some(item.space_id));
                }
            }
            Err(err) => {
                tracing::warn!(
                    question_id = %answer.question_id,
                    error = %err,
                    "failed to auto-dismiss question user inbox item"
                );
            }
        }
    }

    /// Cancels any pending in-memory `QuestionBroker` / `ApprovalBroker` entries for
    /// `session_id` (releasing `session_gates` cleanly) and auto-dismisses any still-open
    /// transient `approval:*` or `question:*` User Inbox items belonging to `session_id`
    /// without waking the space maintainer or emitting Comms noise.
    fn cancel_session_interactive_prompts(&self, session_id: &str, note: &str) {
        self.agent.question_broker.cancel_session(session_id);
        self.agent.approval_broker.cancel_session(session_id);
        self.dismiss_transient_user_inbox_items_for_session(session_id, note);
    }

    /// Auto-dismisses any still-open transient `approval:*` or `question:*` User Inbox items
    /// belonging to `session_id` (e.g. when a turn ends or is interrupted without emitting
    /// `ApprovalResolved`/`QuestionAnswered`) without waking the space maintainer or emitting
    /// Comms noise. Returns the dismissed records so callers can inspect their `dedup_key`s.
    fn dismiss_transient_user_inbox_items_for_session(
        &self,
        session_id: &str,
        note: &str,
    ) -> Vec<horsie_extensions::UserInboxItemRecord> {
        match self
            .store
            .dismiss_open_transient_user_inbox_items_for_session(session_id, Some(note))
        {
            Ok(items) => {
                for item in &items {
                    self.emit_user_inbox_updated(Some(item.id.clone()), Some(item.space_id.clone()));
                }
                items
            }
            Err(err) => {
                tracing::warn!(
                    session_id = %session_id,
                    error = %err,
                    "failed to auto-dismiss transient user inbox items for session"
                );
                Vec::new()
            }
        }
    }

    /// Evaluates whether a non-hard-stop confirmation-gated tool call may be auto-approved
    /// under `root_bot_autonomy == "full"`.
    ///
    /// Strictly enforces root-bot isolation (`BUILTIN_HORSIE_SESSION_ID` or `LEGACY_TI_SESSION_ID`,
    /// never a subagent, never a space maintainer, never a coding session), reads live
    /// `root_bot_autonomy` directly from `SessionStore`, emits a structured `tracing::info!`
    /// audit log, and persists + broadcasts a low-noise Comms audit note.
    pub(crate) fn evaluate_root_autonomy_bypass(
        &self,
        session_id: &str,
        call: &horsie_core::ToolCall,
        _reason: &str,
        unattended: bool,
    ) -> Option<horsie_core::ConfirmationBypassDecision> {
        let is_root_admin = self
            .store
            .resolve_session_identity(session_id)
            .ok()
            .flatten()
            .is_some_and(|id| id.is_root_admin());
        if !is_root_admin {
            return None;
        }
        let autonomy = match self.store.get_root_bot_autonomy() {
            Ok(mode) => mode,
            Err(err) => {
                tracing::warn!(
                    session_id = %session_id,
                    tool = %call.name,
                    error = %err,
                    "failed to read root_bot_autonomy from store; failing closed to confirm"
                );
                return None;
            }
        };
        if autonomy != horsie_extensions::RootBotAutonomy::Full {
            return None;
        }

        let brief = format_root_autonomy_audit_brief(call);
        tracing::info!(
            event = "root_autonomy_bypass",
            session_id = %session_id,
            tool = %call.name,
            unattended = unattended,
            brief = %brief,
            "auto-approved root bot mutation under root_bot_autonomy=full"
        );

        if !self.shutdown.is_cancelled() {
            let (_space_name, sender_icon) =
                crate::horsie_message_user_tool::resolve_space_comms_sender(
                    &self.store,
                    horsie_core::ROOT_SPACE_ID,
                );
            let record = horsie_extensions::CommsFeedItemRecord {
                id: horsie_core::new_id(),
                source_kind: ROOT_AUTONOMY_AUDIT_SOURCE_KIND.to_string(),
                created_at: Utc::now().to_rfc3339(),
                sender_type: "bot".to_string(),
                sender_name: "Horsie".to_string(),
                sender_icon,
                sender_space_id: Some(horsie_core::ROOT_SPACE_ID.to_string()),
                sender_space_name: Some(horsie_core::ROOT_SPACE_NAME.to_string()),
                recipient_alias: "@You".to_string(),
                recipient_space_id: None,
                recipient_space_name: None,
                recipient_session_id: Some(session_id.to_string()),
                recipient_session_title: None,
                subject: Some("Auto-approved action".to_string()),
                body: format!("Auto-approved `{}`: {}", call.name, brief),
                kind: None,
                thread_id: None,
                hop_count: None,
                attachments: Vec::new(),
                routed_by: None,
            };
            match self.store.insert_comms_feed_item(&record) {
                Ok(()) => self.emit_comms_feed_item_created(&record),
                Err(err) => {
                    tracing::warn!(
                        session_id = %session_id,
                        tool = %call.name,
                        error = %err,
                        "failed to persist root_autonomy_audit comms feed item"
                    );
                }
            }
        }

        Some(horsie_core::ConfirmationBypassDecision {
            reason: format!("Auto-approved under root_bot_autonomy=full ({brief})"),
        })
    }

    /// Mirrors a user's `ask_user` answer (or decline) into Comms Group Chat strictly for
    /// maintainer bot sessions and the built-in Horsie root bot (never regular coding sessions).
    pub(crate) fn record_question_answer_comms_feed_item(
        &self,
        request: &horsie_core::QuestionRequest,
        answer: &horsie_core::QuestionAnswer,
    ) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let Some(identity) = self
            .store
            .resolve_session_identity(&request.session_id)
            .ok()
            .flatten()
        else {
            return;
        };
        if !identity.is_maintainer() {
            return;
        }
        let space_id = match self.store.get_session(&request.session_id) {
            Ok(Some(sess)) => {
                if sess.archived_at.is_some() {
                    return;
                }
                sess.space_id
            }
            _ if identity.is_root_admin() => horsie_core::ROOT_SPACE_ID.to_string(),
            _ => return,
        };
        let (space_name, _sender_icon) =
            crate::horsie_message_user_tool::resolve_space_comms_sender(&self.store, &space_id);
        let record = horsie_extensions::CommsFeedItemRecord {
            id: horsie_core::new_id(),
            source_kind: "user_to_maintainer".to_string(),
            created_at: Utc::now().to_rfc3339(),
            sender_type: "user".to_string(),
            sender_name: "You".to_string(),
            sender_icon: None,
            sender_space_id: None,
            sender_space_name: None,
            recipient_alias: format!("@{space_name}"),
            recipient_space_id: Some(space_id),
            recipient_space_name: Some(space_name),
            recipient_session_id: Some(request.session_id.clone()),
            recipient_session_title: None,
            subject: Some("Answer".to_string()),
            body: format_question_answer_comms_body(request, answer),
            kind: None,
            thread_id: None,
            hop_count: None,
            attachments: Vec::new(),
            routed_by: None,
        };
        if let Err(err) = self.store.insert_comms_feed_item(&record) {
            tracing::warn!(
                session_id = %request.session_id,
                question_id = %request.id,
                error = %err,
                "failed to persist question answer comms feed item"
            );
            return;
        }
        self.emit_comms_feed_item_created(&record);
    }

    /// Publishes a freshly enqueued inbox event to SSE clients and wakes its bot right away if
    /// the bot's inbox settings call for an immediate wake-up.
    pub fn deliver_bot_inbox_event(self: &Arc<Self>, msg: Option<horsie_core::InboxMessage>) {
        let Some(msg) = msg else {
            return;
        };
        let space_id = self
            .store
            .get_bot(&msg.bot_id)
            .ok()
            .flatten()
            .map(|b| b.space_id)
            .unwrap_or_default();
        self.notifications.dispatch_urgent_inbox(&space_id, &msg);
        // The event may also have been forwarded to the Ti bot (`oversight::forward_space_event`).
        if space_id != horsie_core::ROOT_SPACE_ID {
            if let Ok(Some(ti)) = self.store.get_space_bot(horsie_core::ROOT_SPACE_ID) {
                self.emit_bot_inbox_updated(ti.space_id, ti.id);
            }
        }
        self.emit_bot_inbox_updated(space_id, msg.bot_id);
        self.process_bot_inbox_wakeups(Utc::now());
    }

    fn spawn_agent_event_bridge(self: &Arc<Self>) {
        let state = self.clone();
        let mut rx = self.runtimes.subscribe();
        let event_tx = self.event_tx.clone();
        let store = self.store.clone();
        let last_activity_at = self.last_activity_at.clone();
        let shutdown = self.shutdown.clone();

        tokio::spawn(async move {
            // Track question/approval IDs observed in FIFO event order per session so that on
            // `TurnEnd` / `Interrupted` we cancel ONLY stale broker entries emitted BEFORE that
            // turn boundary, never racing with a back-to-back next turn that already registered
            // a fresh prompt in the broker.
            let mut active_questions: HashMap<String, HashSet<String>> = HashMap::new();
            let mut active_approvals: HashMap<String, HashSet<String>> = HashMap::new();

            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    res = rx.recv() => {
                        match res {
                            Ok(ev) => {
                                let sid = agent_event_session_id(&ev);
                                if let Ok(mut map) = last_activity_at.lock() {
                                    map.insert(sid.to_string(), Utc::now());
                                }
                                let space_id = store
                                    .get_session(sid)
                                    .ok()
                                    .flatten()
                                    .map(|s| s.space_id);
                                let api_ev = to_api_server_event(&ev, space_id);
                                let _ = event_tx.send(api_ev);
                                if let AgentEvent::QuestionAsked { ref request } = ev {
                                    active_questions
                                        .entry(request.session_id.clone())
                                        .or_default()
                                        .insert(request.id.clone());
                                    state.record_question_comms_feed_item(request);
                                    state.record_question_user_inbox_item(request);
                                }
                                if let AgentEvent::QuestionAnswered {
                                    ref session_id,
                                    ref answer,
                                } = ev
                                {
                                    if let Some(set) = active_questions.get_mut(session_id) {
                                        set.remove(&answer.question_id);
                                        if set.is_empty() {
                                            active_questions.remove(session_id);
                                        }
                                    }
                                    state.dismiss_question_user_inbox_item(answer);
                                }
                                if let AgentEvent::ApprovalRequested { ref request } = ev {
                                    active_approvals
                                        .entry(request.session_id.clone())
                                        .or_default()
                                        .insert(request.id.clone());
                                    state.record_approval_user_inbox_item(request);
                                }
                                if let AgentEvent::ApprovalResolved {
                                    ref session_id,
                                    ref approval_id,
                                    ref decision,
                                    ..
                                } = ev
                                {
                                    if let Some(set) = active_approvals.get_mut(session_id) {
                                        set.remove(approval_id);
                                        if set.is_empty() {
                                            active_approvals.remove(session_id);
                                        }
                                    }
                                    state.dismiss_approval_user_inbox_item(approval_id, decision);
                                }
                                if let AgentEvent::TurnEnd { ref session_id, .. }
                                | AgentEvent::Interrupted { ref session_id } = ev
                                {
                                    if let Some(q_ids) = active_questions.remove(session_id) {
                                        for qid in q_ids {
                                            state.agent.question_broker.cancel_by_id(&qid);
                                        }
                                    }
                                    if let Some(a_ids) = active_approvals.remove(session_id) {
                                        for aid in a_ids {
                                            state.agent.approval_broker.cancel_by_id(&aid);
                                        }
                                    }
                                    let dismissed = state
                                        .dismiss_transient_user_inbox_items_for_session(
                                            session_id,
                                            "Session turn ended",
                                        );
                                    for item in dismissed {
                                        if let Some(key) = item.dedup_key.as_deref() {
                                            if let Some(aid) = key.strip_prefix("approval:") {
                                                state.agent.approval_broker.cancel_by_id(aid);
                                            } else if let Some(qid) = key.strip_prefix("question:") {
                                                state.agent.question_broker.cancel_by_id(qid);
                                            }
                                        }
                                    }
                                }
                                if let Some(kind) = waiting_for_input_kind(&ev) {
                                    let msg = state.record_session_waiting_for_input(sid, kind);
                                    state.deliver_bot_inbox_event(msg);
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                                tracing::warn!(skipped, "SSE agent event bridge lagged");
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });
    }

    fn spawn_background_loops(self: &Arc<Self>) {
        let state = self.clone();
        let shutdown = self.shutdown.clone();

        // Apply working hours first, so a bot that starts outside them is paused before (and
        // not woken by) `app_started`.
        self.reconcile_wake_deliveries();
        let mut last_working_hours: HashMap<String, Option<bool>> = HashMap::new();
        self.evaluate_bot_working_hours(&mut last_working_hours);
        self.log_bot_startup_overview();

        // Report turns the previous process cut off, then `app_started`, which only wakes the Horsie
        // root bot and spaces with interrupted work.
        let interrupted_spaces = self.report_turns_interrupted_by_restart();
        self.emit_app_started_events(&interrupted_spaces);
        self.process_bot_inbox_wakeups(Utc::now());

        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            let mut tick_count: u64 = 0;

            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = ticker.tick() => {
                        tick_count = tick_count.wrapping_add(1);
                        let now = Utc::now();

                        // 1. Claim due scheduled tasks (deferred while draining so they are not dropped)
                        state.process_due_schedules(now);

                        // 2. Every 5 seconds: bot working hours & bot inbox wake-ups
                        if tick_count == 1 || tick_count % 5 == 0 {
                            state.evaluate_bot_working_hours(&mut last_working_hours);
                            state.process_bot_inbox_wakeups(now);
                        }

                        // 3. Every 60 seconds: idle bot auto-compaction
                        if tick_count % 60 == 0 {
                            state.compact_idle_bots(now);
                        }
                    }
                }
            }
        });
    }

    /// Takes the in-flight turn markers left by the previous process (startup only, before any
    /// turn runs) and queues an urgent `session_interrupted` for each cut-off coding session in
    /// its space maintainer's inbox (skipping subagent and archived sessions). A maintainer's own
    /// cut-off turn gets no event, but its space still counts. Returns the spaces with work cut
    /// off by the restart, whose `app_started` should wake the maintainer.
    pub fn report_turns_interrupted_by_restart(&self) -> HashSet<String> {
        let turns = match self.store.take_in_flight_turns() {
            Ok(turns) => turns,
            Err(err) => {
                tracing::warn!(error = %err, "failed to read in-flight turns at startup");
                return HashSet::new();
            }
        };
        let restarted_at = Utc::now();
        let mut spaces = HashSet::new();
        for (session_id, turn_started_at) in turns {
            let Ok(Some(sess)) = self.store.get_session(&session_id) else {
                continue;
            };
            if sess.archived_at.is_some() {
                continue;
            }
            if let Ok(Some(bot)) = self.store.get_bot_by_session_id(&sess.id) {
                tracing::info!(
                    bot_id = %bot.id,
                    space_id = %bot.space_id,
                    "maintainer turn cut off by the restart"
                );
                spaces.insert(bot.space_id);
                continue;
            }
            let queued = enqueue_session_interrupted_by_restart(
                &self.store,
                &sess,
                turn_started_at,
                restarted_at,
            );
            if let Some(msg) = &queued.forwarded {
                if let Ok(Some(ti)) = self.store.get_bot(&msg.bot_id) {
                    self.emit_bot_inbox_updated(ti.space_id, ti.id);
                }
            }
            if let Some(msg) = queued.maintainer {
                tracing::info!(
                    session_id = %sess.id,
                    space_id = %sess.space_id,
                    bot_id = %msg.bot_id,
                    "session_interrupted enqueued for a turn cut off by the restart"
                );
                self.emit_bot_inbox_updated(sess.space_id.clone(), msg.bot_id);
                spaces.insert(sess.space_id);
            }
        }
        spaces
    }

    /// Enqueues an `app_started` inbox event for every unpaused space maintainer bot (the Horsie
    /// root bot included), respecting `muted_event_types`. It is `Urgent` only for the root bot and spaces in
    /// `wake_spaces`; idle spaces get it at `Low`, so a restart doesn't wake them
    /// ([`crate::bot_inbox_tool::app_started_severity`]). Emits `BotInboxUpdated` and returns the
    /// `(space_id, bot_id)` pairs that received the event.
    pub fn emit_app_started_events(&self, wake_spaces: &HashSet<String>) -> Vec<(String, String)> {
        let mut delivered = Vec::new();
        for msg in
            enqueue_app_started_events(&self.store, &AppStartedMetadata::current(), wake_spaces)
        {
            let Ok(Some(bot)) = self.store.get_bot(&msg.bot_id) else {
                continue;
            };
            tracing::info!(
                space_id = %bot.space_id,
                bot_id = %bot.id,
                severity = ?msg.severity,
                "app_started enqueued"
            );
            self.emit_bot_inbox_updated(bot.space_id.clone(), bot.id.clone());
            delivered.push((bot.space_id, bot.id));
        }
        delivered
    }

    /// Claims and dispatches due scheduled tasks. Returns immediately without claiming when the
    /// server is draining so due schedules are deferred rather than permanently consumed.
    pub fn process_due_schedules(self: &Arc<Self>, now: DateTime<Utc>) {
        if self.is_draining() {
            return;
        }
        match self.store.claim_due_schedules(now) {
            Ok(due_tasks) => {
                for task in due_tasks {
                    self.handle_due_schedule(task);
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to claim due schedules");
            }
        }
    }

    fn handle_due_schedule(self: &Arc<Self>, task: ScheduledTask) {
        if self.is_draining() {
            tracing::info!(
                schedule_id = %task.id,
                session_id = %task.session_id,
                "schedule skipped: server is draining for restart"
            );
            return;
        }
        tracing::info!(
            schedule_id = %task.id,
            session_id = %task.session_id,
            label = task.label.as_deref().unwrap_or(""),
            run_count = task.run_count,
            next_run_at = %task.next_run_at.map(|t| t.to_rfc3339()).unwrap_or_else(|| "none (done)".into()),
            "schedule fired"
        );
        if let Ok(Some(bot)) = self.store.get_bot_by_session_id(&task.session_id) {
            if bot.paused {
                tracing::info!(schedule_id = %task.id, bot_id = %bot.id, "schedule skipped: the bot is paused");
                return;
            }
            let title = task
                .label
                .clone()
                .unwrap_or_else(|| "Scheduled task".to_string());
            let _ = self.store.enqueue_bot_inbox_message(
                &bot.id,
                "schedule",
                "schedule_fired",
                task.severity,
                &title,
                &task.prompt,
                &serde_json::json!({ "schedule_id": task.id }).to_string(),
            );
            self.emit_bot_inbox_updated(bot.space_id.clone(), bot.id.clone());
            return;
        }

        let prompt = format!(
            "[Scheduled task{}] {}",
            task.label
                .as_deref()
                .map(|l| format!(" \"{l}\""))
                .unwrap_or_default(),
            task.prompt
        );
        let _ = self.send_or_queue_content_message_with_origin(
            &task.session_id,
            vec![ContentBlock::Text { text: prompt }],
            None,
            true,
            None,
            Some(horsie_core::MESSAGE_ORIGIN_SYSTEM_INBOX),
        );
    }

    fn evaluate_bot_working_hours(&self, last_states: &mut HashMap<String, Option<bool>>) {
        let Ok(bots) = self.store.list_all_bots() else {
            return;
        };
        let local_now = Local::now();
        for bot in bots {
            let in_hours = is_in_working_hours(&bot.working_hours, local_now);
            let entry = last_states.entry(bot.id.clone()).or_insert(None);
            match evaluate_working_hours_transition(&bot.working_hours, bot.paused, in_hours, entry)
            {
                WorkingHoursTransition::Pause => {
                    tracing::info!(bot_id = %bot.id, reason = "outside working hours", "pausing bot");
                    if self.store.set_bot_paused(&bot.id, true, Utc::now()).is_ok() {
                        if let Ok(Some(updated)) = self.store.get_bot(&bot.id) {
                            self.emit_bot_updated(&updated);
                        }
                    }
                }
                WorkingHoursTransition::Resume => {
                    tracing::info!(bot_id = %bot.id, reason = "working hours started", "resuming paused bot");
                    if self.store.set_bot_paused(&bot.id, false, Utc::now()).is_ok() {
                        if let Ok(Some(updated)) = self.store.get_bot(&bot.id) {
                            self.emit_bot_updated(&updated);
                        }
                    }
                }
                WorkingHoursTransition::NoChange => {}
            }
        }
    }

    pub fn process_bot_inbox_wakeups(self: &Arc<Self>, now: DateTime<Utc>) {
        if self.is_draining() {
            return;
        }
        let Ok(bots) = self.store.list_bots_with_unnotified_inbox() else {
            return;
        };
        for bot in bots {
            if bot.paused {
                self.note_wake_held(&bot.id, "the bot is paused".to_string());
                continue;
            }
            // One pending retry per bot: while it backs off, new events wait and then go out
            // together with the ones being retried, in one prompt.
            if let Ok(Some((failures, retry_at))) = self.store.get_bot_wake_backoff(&bot.id) {
                if retry_at > now {
                    self.note_wake_held(
                        &bot.id,
                        format!(
                            "backing off after {failures} failed wake-up turn(s) until {}",
                            retry_at.to_rfc3339()
                        ),
                    );
                    continue;
                }
            }
            let Ok(unnotified) = self.store.list_unnotified_bot_inbox_messages(&bot.id) else {
                continue;
            };
            if unnotified.is_empty() {
                continue;
            }
            let Ok(inbox_settings) = self.store.get_bot_inbox_settings(&bot.id) else {
                continue;
            };

            let unmuted: Vec<_> = unnotified
                .iter()
                .filter(|m| !inbox_settings.is_event_muted(&m.event_type))
                .collect();
            if unmuted.is_empty() {
                continue;
            }

            // Low events ride along in a digest but never start one.
            let triggers: Vec<_> = unmuted
                .iter()
                .filter(|m| inbox_settings.can_trigger_wakeup(&m.event_type, m.severity))
                .collect();
            if triggers.is_empty() {
                continue;
            }

            let has_immediate = triggers
                .iter()
                .any(|m| crate::oversight::wakes_immediately(&inbox_settings, m));
            let oldest = triggers.iter().map(|m| m.created_at).min().unwrap_or(now);
            let digest_due = inbox_settings.is_digest_due(oldest, now);

            if !has_immediate && !digest_due {
                continue;
            }

            let (_, included) = format_coalesced_wakeup(&unmuted, !has_immediate, false);
            // The included events, plus muted ones (they never show, and ride along as before).
            let ids: Vec<String> = unnotified
                .iter()
                .filter(|m| {
                    included.contains(&m.id) || inbox_settings.is_event_muted(&m.event_type)
                })
                .map(|m| m.id.clone())
                .collect();
            let events = unmuted
                .iter()
                .map(|m| m.event_type.as_str())
                .collect::<Vec<_>>()
                .join(",");
            let prompt_id = uuid::Uuid::new_v4().to_string();

            let _guard = self.wake_lock.lock().expect("wake_lock mutex poisoned");
            // A pause may have landed since the bot was listed (pausing resets in-flight
            // wake-ups under this lock): don't start one now.
            if matches!(self.store.get_bot(&bot.id), Ok(Some(b)) if b.paused) {
                continue;
            }
            // Recorded before sending, so a crash in between is undone at startup.
            let earlier = match self
                .store
                .begin_bot_inbox_delivery(&bot.id, &ids, &prompt_id, now)
            {
                Ok(n) => n,
                Err(err) => {
                    tracing::warn!(bot_id = %bot.id, error = %err, "failed to record a wake-up");
                    continue;
                }
            };
            if !has_immediate {
                let _ = self
                    .store
                    .update_bot_inbox_settings(&bot.id, None, None, None, Some(now));
            }
            let (prompt, _) = format_coalesced_wakeup(&unmuted, !has_immediate, earlier > 0);
            match self.send_or_queue_content_message_with_origin(
                &bot.session_id,
                vec![ContentBlock::Text { text: prompt }],
                None,
                true,
                Some(prompt_id.clone()),
                Some(horsie_core::MESSAGE_ORIGIN_SYSTEM_INBOX),
            ) {
                Ok((_, queued, _, _)) => {
                    self.wake_hold_logged
                        .lock()
                        .expect("wake_hold_logged mutex poisoned")
                        .remove(&bot.id);
                    tracing::info!(
                        bot_id = %bot.id,
                        events = %events,
                        digest = !has_immediate,
                        queued,
                        redelivery = earlier > 0,
                        "bot woken"
                    );
                }
                Err(err) => {
                    let retry_at = self.record_wake_failure(&bot.id, now);
                    let _ = self
                        .store
                        .finish_bot_inbox_delivery(&bot.id, &[prompt_id], false);
                    tracing::warn!(
                        bot_id = %bot.id,
                        events = %events,
                        error = %err,
                        retry_at = %retry_at.to_rfc3339(),
                        "bot wake-up could not be sent; will retry"
                    );
                }
            }
            drop(_guard);
            self.emit_bot_inbox_updated(bot.space_id.clone(), bot.id.clone());
        }
    }

    /// Logs why a bot's pending wake-up is held, once per change of reason (this runs every 5 s).
    fn note_wake_held(&self, bot_id: &str, reason: String) {
        let mut logged = self
            .wake_hold_logged
            .lock()
            .expect("wake_hold_logged mutex poisoned");
        if logged.get(bot_id) != Some(&reason) {
            tracing::info!(bot_id = %bot_id, reason = %reason, "bot wake-up held");
            logged.insert(bot_id.to_string(), reason);
        }
    }

    /// Records one more failed wake-up turn of `bot_id` (persisted) and returns when the next
    /// wake-up may go out.
    fn record_wake_failure(&self, bot_id: &str, now: DateTime<Utc>) -> DateTime<Utc> {
        let base = Duration::from_millis(self.wake_retry_base_ms.load(Ordering::Relaxed));
        let current = self.store.get_bot_wake_backoff(bot_id).ok().flatten();
        // Failures while a backoff is still running (e.g. several queued wake-ups failing in a
        // row) are the same outage: one step, not one per prompt.
        if let Some((_, retry_at)) = current.filter(|(_, at)| *at > now) {
            return retry_at;
        }
        let failures = current.map_or(0, |(f, _)| f) + 1;
        let retry_at =
            now + chrono::Duration::from_std(wake_retry_delay(base, failures)).unwrap_or_default();
        if let Err(err) = self.store.set_bot_wake_backoff(bot_id, failures, retry_at) {
            tracing::warn!(bot_id = %bot_id, error = %err, "failed to save the wake-up backoff");
        }
        retry_at
    }

    /// Overrides the base delay before a failed bot wake-up is retried ([`WAKE_RETRY_BASE`]).
    pub fn set_wake_retry_base(&self, base: Duration) {
        self.wake_retry_base_ms
            .store(base.as_millis() as u64, Ordering::Relaxed);
    }

    /// How a turn's outcome settles the wake-ups it consumed: a user's Stop counts them as
    /// handled; a shutdown cut-off or an API pause interrupt delivers them again.
    fn wake_settle_for(&self, session_id: &str, outcome: &SessionTurnOutcome) -> WakeSettle {
        match outcome {
            SessionTurnOutcome::Finished => WakeSettle::Delivered { finished: true },
            SessionTurnOutcome::Failed(error) => WakeSettle::Failed(error.clone()),
            SessionTurnOutcome::Interrupted
                if self.shutdown.is_cancelled() || self.is_pause_cancelled(session_id) =>
            {
                WakeSettle::Requeue
            }
            SessionTurnOutcome::Interrupted => WakeSettle::Delivered { finished: false },
        }
    }

    fn is_pause_cancelled(&self, session_id: &str) -> bool {
        self.pause_cancels
            .lock()
            .expect("pause_cancels mutex poisoned")
            .contains(session_id)
    }

    /// Settles a bot's wake-ups once one of its turns ended (or a popped message didn't run).
    /// Every in-flight wake-up prompt that is no longer queued was consumed by this turn,
    /// whether it started the turn or was steered into it. Returns any delegation-outcome
    /// messages queued for the Ti bot so the caller can deliver them once this run is idle.
    ///
    /// Wake-up delivery is **at-least-once**: if the process is killed after the runtime persists
    /// a turn's messages but before this method commits `finish_bot_inbox_delivery`, startup
    /// reconciliation resets the in-flight rows and redelivers them with a redelivery note.
    fn settle_session_wakes(&self, session_id: &str, settle: WakeSettle) -> Vec<horsie_core::InboxMessage> {
        self.settle_session_wakes_with_human_flag(session_id, settle).0
    }

    fn settle_session_wakes_with_human_flag(
        &self,
        session_id: &str,
        settle: WakeSettle,
    ) -> (Vec<horsie_core::InboxMessage>, bool) {
        self.settle_session_wakes_at(session_id, settle, Utc::now())
    }

    /// [`Self::settle_session_wakes_with_human_flag`] at `now` (tests pass their own clock).
    fn settle_session_wakes_at(
        &self,
        session_id: &str,
        settle: WakeSettle,
        now: DateTime<Utc>,
    ) -> (Vec<horsie_core::InboxMessage>, bool) {
        let Ok(Some(bot)) = self.store.get_bot_by_session_id(session_id) else {
            return (Vec::new(), false);
        };
        let _guard = self.wake_lock.lock().expect("wake_lock mutex poisoned");
        let in_flight = self
            .store
            .in_flight_bot_inbox_prompts(&bot.id)
            .unwrap_or_default();
        let queued = self.store.pending_message_ids(session_id).unwrap_or_default();
        let consumed: Vec<String> = in_flight
            .into_iter()
            .filter(|id| !queued.contains(id))
            .collect();
        let consumed_events = if consumed.is_empty() {
            Vec::new()
        } else {
            self.store
                .bot_inbox_messages_in_prompts(&bot.id, &consumed)
                .unwrap_or_default()
        };
        let mut reported = Vec::new();
        let mut human_triggered = false;
        match settle {
            WakeSettle::Delivered { finished } => {
                // Commit delivery settlement first so a crash during backoff clearing or
                // delegation reporting cannot redeliver already-handled wake-ups.
                if !consumed.is_empty() {
                    let _ = self.store.finish_bot_inbox_delivery(&bot.id, &consumed, true);
                    tracing::info!(
                        bot_id = %bot.id,
                        prompts = consumed.len(),
                        "bot wake-up handled (turn finished or stopped by the user)"
                    );
                }
                // A finished turn shows the runtime works again; a Stop doesn't touch it.
                if finished {
                    let _ = self.store.clear_bot_wake_backoff(&bot.id);
                    self.dismiss_wake_failing_alert(&bot);
                    human_triggered = consumed_events.iter().any(is_human_initiated_wake_event);
                }
                reported = self.report_delegations(
                    &bot,
                    &consumed_events,
                    DelegationTurnOutcome::Finished {
                        stopped_by_user: !finished,
                    },
                );
            }
            WakeSettle::Failed(error) => {
                if consumed.is_empty() {
                    return (Vec::new(), false);
                }
                // Back off first, so a wake-up tick can't resend before the backoff is in place.
                let first_failure = self
                    .store
                    .get_bot_wake_backoff(&bot.id)
                    .ok()
                    .flatten()
                    .is_none();
                let retry_at = self.record_wake_failure(&bot.id, now);
                // Once per outage: the task is retried with the rest of the events.
                if first_failure {
                    reported = self.report_delegations(
                        &bot,
                        &consumed_events,
                        DelegationTurnOutcome::Failed {
                            error: error.clone(),
                            retry_at,
                        },
                    );
                }
                let requeued = self
                    .store
                    .finish_bot_inbox_delivery(&bot.id, &consumed, false)
                    .unwrap_or(0);
                // Wake-ups queued behind the failing turn would otherwise run right after it,
                // skipping the backoff: put them back so they join the one post-backoff wake-up.
                let held_back = self
                    .store
                    .requeue_queued_bot_inbox_deliveries(&bot.id, session_id)
                    .unwrap_or(0);
                let failures = self
                    .store
                    .get_bot_wake_backoff(&bot.id)
                    .ok()
                    .flatten()
                    .map_or(1, |(f, _)| f);
                tracing::warn!(
                    bot_id = %bot.id,
                    error = %error,
                    failures,
                    requeued,
                    held_back,
                    retry_at = %retry_at.to_rfc3339(),
                    "bot wake-up turn failed; its events will be delivered again after the backoff"
                );
                let base = Duration::from_millis(self.wake_retry_base_ms.load(Ordering::Relaxed));
                if wake_failing_for(base, failures) >= WAKE_FAILING_ALERT_AFTER {
                    self.alert_wake_failing(&bot, failures, retry_at, &error);
                }
            }
            WakeSettle::Requeue => {
                if consumed.is_empty() {
                    return (Vec::new(), false);
                }
                let requeued = self
                    .store
                    .finish_bot_inbox_delivery(&bot.id, &consumed, false)
                    .unwrap_or(0);
                tracing::info!(
                    bot_id = %bot.id,
                    requeued,
                    shutdown = self.shutdown.is_cancelled(),
                    paused_cancel = self.is_pause_cancelled(session_id),
                    "bot wake-up didn't run or was cut off by shutdown/pause; its events will be delivered again"
                );
            }
        }
        (reported, human_triggered)
    }

    /// Tells the Ti bot how a maintainer's turn on its delegated tasks ended.
    fn report_delegations(
        &self,
        bot: &BotMeta,
        consumed: &[horsie_core::InboxMessage],
        outcome: DelegationTurnOutcome,
    ) -> Vec<horsie_core::InboxMessage> {
        let msgs = report_delegations(&self.store, bot, consumed, &outcome);
        for msg in &msgs {
            tracing::info!(
                bot_id = %bot.id,
                event = %msg.event_type,
                "delegated task outcome sent to the Ti bot"
            );
        }
        msgs
    }

    fn wake_failing_dedup_key(bot: &BotMeta) -> String {
        format!("{}{}", horsie_extensions::BOT_WAKE_FAILING_DEDUP_PREFIX, bot.id)
    }

    fn wake_failing_alert_open(&self, bot: &BotMeta) -> bool {
        let key = Self::wake_failing_dedup_key(bot);
        self.store
            .list_user_inbox_items(
                Some(horsie_extensions::UserInboxStatus::Open),
                Some(&bot.space_id),
                None,
                Some(10_000),
            )
            .is_ok_and(|items| items.iter().any(|i| i.dedup_key.as_deref() == Some(key.as_str())))
    }

    /// A bot's wake-up turns have been failing for over [`WAKE_FAILING_ALERT_AFTER`]: one User
    /// Inbox item per bot, updated in place on each further failure. Once the user dismisses or
    /// resolves it, it stays closed for the rest of this failure streak (flag on the backoff
    /// row, which a finished turn clears).
    fn alert_wake_failing(
        &self,
        bot: &BotMeta,
        failures: u32,
        retry_at: DateTime<Utc>,
        error: &str,
    ) {
        if self.store.bot_wake_alerted(&bot.id).unwrap_or(false) && !self.wake_failing_alert_open(bot) {
            return;
        }
        let pending = self
            .store
            .list_unnotified_bot_inbox_messages(&bot.id)
            .map_or(0, |v| v.len());
        let last_error: String = error.trim().chars().take(300).collect();
        let summary = format!(
            "{name}'s last {failures} wake-up turns failed (over an hour). Its {pending} pending inbox event(s) are kept and go out together once a turn succeeds; next automatic try at {retry}.\nLast error: {last_error}\nNext step: open {name}'s session to see the error, fix it (for example a usage limit, login or network problem), then send {name} a message.",
            name = bot.name,
            retry = retry_at.format("%Y-%m-%d %H:%M UTC"),
        );
        match self
            .store
            .upsert_user_inbox_item(horsie_extensions::UpsertUserInboxItem {
                space_id: bot.space_id.clone(),
                bot_id: Some(bot.id.clone()),
                session_id: Some(bot.session_id.clone()),
                title: format!("{} keeps failing to run", bot.name),
                summary,
                kind: horsie_extensions::UserInboxKind::Action,
                urgency: horsie_extensions::UserInboxUrgency::High,
                link: Some(format!("horsie://session/{}", bot.session_id)),
                dedup_key: Some(Self::wake_failing_dedup_key(bot)),
            }) {
            Ok(item) => {
                let _ = self.store.mark_bot_wake_alerted(&bot.id);
                self.emit_user_inbox_updated(Some(item.id), Some(item.space_id));
            }
            Err(err) => tracing::warn!(
                bot_id = %bot.id,
                error = %err,
                "failed to add the failing-bot alert to the User Inbox"
            ),
        }
    }

    /// A turn finished: the failing-bot alert, if any, is moot.
    fn dismiss_wake_failing_alert(&self, bot: &BotMeta) {
        if let Ok(items) = self
            .store
            .dismiss_user_inbox_by_dedup_key(&Self::wake_failing_dedup_key(bot), Some("The bot ran again."))
        {
            for item in items {
                self.emit_user_inbox_updated(Some(item.id), Some(item.space_id));
            }
        }
    }

    /// A user removed a queued wake-up prompt: like Stop, its events count as handled.
    pub fn discard_wake_prompt(&self, session_id: &str, prompt_id: &str) {
        let Ok(Some(bot)) = self.store.get_bot_by_session_id(session_id) else {
            return;
        };
        let _guard = self.wake_lock.lock().expect("wake_lock mutex poisoned");
        let in_flight = self.store.in_flight_bot_inbox_prompts(&bot.id).unwrap_or_default();
        if in_flight.iter().any(|p| p == prompt_id) {
            let _ = self
                .store
                .finish_bot_inbox_delivery(&bot.id, &[prompt_id.to_string()], true);
            tracing::info!(bot_id = %bot.id, "queued bot wake-up removed by the user; its events count as handled");
        }
    }

    /// Undoes wake-ups that were in flight when the server last stopped (crash, kill or quit):
    /// their events go back to undelivered and their queued prompts are dropped, so each event
    /// goes out in a fresh wake-up. The backoff state is kept.
    ///
    /// Delivery is **at-least-once**: if the previous process crashed between a turn persisting
    /// its final messages and [`Self::settle_session_wakes`] committing, those events are still
    /// marked in flight and will be redelivered with a redelivery note.
    fn reconcile_wake_deliveries(&self) {
        match self.store.reset_in_flight_bot_inbox_deliveries(None) {
            Ok(per_bot) => {
                for (bot_id, requeued) in per_bot {
                    tracing::info!(
                        bot_id = %bot_id,
                        requeued,
                        "wake-up in flight at the last stop; its events will be delivered again"
                    );
                }
            }
            Err(err) => tracing::warn!(error = %err, "failed to reconcile in-flight wake-ups"),
        }
    }

    /// Pausing a bot via API drops its queued messages and interrupts any active turn.
    ///
    /// Lock ordering: `wake_lock` → `active_runs` → `pause_cancels` (and `wake_lock` → `store.db`).
    /// - If the bot's session is currently running, only queued (`pending_messages`) wake-up
    ///   prompts are requeued up front; the running turn's wake-up prompt stays in flight so that
    ///   if the turn finishes cleanly before the interrupt takes effect, its own settle marks
    ///   those events handled instead of re-delivering them on resume. `active_runs` is then
    ///   re-locked across `pause_cancels.insert` + `tok.cancel()` so a run that exited in the
    ///   meantime cannot leave a stale `pause_cancels` entry or miss the cancellation.
    /// - If the session is not running (including if it exited while requeuing), every in-flight
    ///   wake-up delivery is reset to undelivered without inserting into `pause_cancels`.
    pub fn pause_bot_wakes_and_interrupt(&self, bot_id: &str, session_id: &str) -> bool {
        let _guard = self.wake_lock.lock().expect("wake_lock mutex poisoned");
        if self
            .active_runs
            .lock()
            .expect("active_runs mutex poisoned")
            .contains_key(session_id)
        {
            match self
                .store
                .requeue_queued_bot_inbox_deliveries(bot_id, session_id)
            {
                Ok(requeued) if requeued > 0 => {
                    tracing::info!(
                        bot_id = %bot_id,
                        requeued,
                        "bot paused; queued wake-up events will be delivered on resume"
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(
                        bot_id = %bot_id,
                        error = %err,
                        "failed to requeue queued wake-up deliveries"
                    );
                }
            }
        }
        // Hold `active_runs` across `pause_cancels.insert` + `tok.cancel()` so a run that exited
        // while requeuing can never leave a stale `pause_cancels` entry (or miss the cancel).
        let cancelled_running = {
            let runs = self.active_runs.lock().expect("active_runs mutex poisoned");
            if let Some(tok) = runs.get(session_id).cloned() {
                self.pause_cancels
                    .lock()
                    .expect("pause_cancels mutex poisoned")
                    .insert(session_id.to_string());
                tok.cancel();
                true
            } else {
                false
            }
        };
        let interrupted = if cancelled_running {
            self.cancel_session_interactive_prompts(session_id, "Session cancelled");
            let runtimes = self.runtimes.clone();
            let sid = session_id.to_string();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    runtimes.cancel_session_resources(&sid).await;
                });
            }
            true
        } else {
            if let Ok(per_bot) = self.store.reset_in_flight_bot_inbox_deliveries(Some(bot_id)) {
                for (bot_id, requeued) in per_bot {
                    tracing::info!(
                        bot_id = %bot_id,
                        requeued,
                        "bot paused; its in-flight wake-up will be delivered on resume"
                    );
                }
            }
            self.interrupt_session(session_id)
        };
        let _ = self.store.clear_pending_messages(session_id);
        interrupted
    }

    /// Pausing a bot drops its queued messages and interrupts its turn: its in-flight wake-ups
    /// go back to undelivered, for when it's resumed.
    pub fn reset_bot_wake_deliveries(&self, bot_id: &str) {
        let _guard = self.wake_lock.lock().expect("wake_lock mutex poisoned");
        if let Ok(per_bot) = self.store.reset_in_flight_bot_inbox_deliveries(Some(bot_id)) {
            for (bot_id, requeued) in per_bot {
                tracing::info!(bot_id = %bot_id, requeued, "bot paused; its in-flight wake-up will be delivered on resume");
            }
        }
    }

    /// Drops a bot's queued wake-up prompts and puts their events back to undelivered under
    /// `wake_lock`, without interrupting the running turn (used by `ti_bots pause`).
    pub fn requeue_queued_wakes(&self, bot_id: &str, session_id: &str) -> usize {
        let _guard = self.wake_lock.lock().expect("wake_lock mutex poisoned");
        match self
            .store
            .requeue_queued_bot_inbox_deliveries(bot_id, session_id)
        {
            Ok(requeued) => {
                if requeued > 0 {
                    tracing::info!(
                        bot_id = %bot_id,
                        requeued,
                        "bot paused; queued wake-up events will be delivered on resume"
                    );
                }
                requeued
            }
            Err(err) => {
                tracing::warn!(
                    bot_id = %bot_id,
                    error = %err,
                    "failed to requeue queued wake-up deliveries"
                );
                0
            }
        }
    }

    /// One INFO line per bot at startup: paused state, working hours, queued work and schedules,
    /// so a bot that stays quiet after a restart can be explained from the log.
    fn log_bot_startup_overview(&self) {
        let Ok(bots) = self.store.list_all_bots() else {
            return;
        };
        for bot in bots {
            let unnotified = self
                .store
                .list_unnotified_bot_inbox_messages(&bot.id)
                .map(|v| v.len())
                .unwrap_or(0);
            let schedules = self
                .store
                .list_schedules(&bot.session_id, true)
                .unwrap_or_default()
                .iter()
                .map(|t| {
                    let state = if t.enabled {
                        "on"
                    } else if t.paused_by_bot {
                        "bot-paused"
                    } else {
                        "off"
                    };
                    format!(
                        "{}({state}, next {})",
                        t.id,
                        t.next_run_at
                            .map(|d| d.to_rfc3339())
                            .unwrap_or_else(|| "-".into())
                    )
                })
                .collect::<Vec<_>>()
                .join(" ");
            tracing::info!(
                bot_id = %bot.id,
                paused = bot.paused,
                working_hours = bot.working_hours.enabled,
                unnotified_inbox = unnotified,
                schedules = %schedules,
                "bot state at startup"
            );
        }
    }

    fn compact_idle_bots(&self, now: DateTime<Utc>) {
        let Ok(bots) = self.store.list_all_bots() else {
            return;
        };
        for bot in bots {
            if bot.paused || self.is_session_running(&bot.session_id) {
                continue;
            }
            let Ok(Some(sess)) = self.store.get_session(&bot.session_id) else {
                continue;
            };
            let Ok(messages) = self.store.load_active_context(&bot.session_id) else {
                continue;
            };
            if messages.len() <= BOT_AUTOCOMPACT_KEEP_RECENT
                || messages.len() < bot.auto_compact_threshold
            {
                continue;
            }
            let last_activity = messages
                .last()
                .map(|m| m.created_at.max(sess.updated_at))
                .unwrap_or(sess.updated_at);
            if (now - last_activity).num_seconds() < BOT_IDLE_AUTOCOMPACT_SECS {
                continue;
            }
            if let Ok((compacted, feed_item)) = self.store.compact_session_history_with_feed_item(
                &bot.session_id,
                BOT_AUTOCOMPACT_KEEP_RECENT,
                None,
            ) {
                if compacted > 0 {
                    if let Some(record) = feed_item {
                        self.emit_comms_feed_item_created(&record);
                    }
                    tracing::info!(
                        bot_id = %bot.id,
                        compacted,
                        "auto-compacted idle bot session"
                    );
                }
            }
        }
    }

    /// Performs clean runtime shutdown: cancels background loops, active turns, pending brokers,
    /// and stops all MCP servers.
    pub async fn graceful_shutdown(&self) {
        self.shutdown.cancel();
        let active_tokens: Vec<CancellationToken> = {
            let mut runs = self.active_runs.lock().expect("active_runs mutex poisoned");
            runs.drain().map(|(_, tok)| tok).collect()
        };
        for tok in active_tokens {
            tok.cancel();
        }
        // Give cancelled run loops a moment to record their outcome. Not needed for correctness:
        // in-flight wake-ups are reconciled at the next start.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && self.live_run_loops.load(Ordering::SeqCst) > 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.runtimes.shutdown_all().await;
        self.agent.question_broker.cancel_all();
        self.agent.approval_broker.cancel_all();
        self.mcp_manager.stop_all().await;
    }

    pub fn api_thinking_level_for_session(&self, session_id: &str) -> horsie_api::common::ThinkingLevel {
        let level = self
            .session_thinking_levels
            .lock()
            .expect("session_thinking_levels mutex poisoned")
            .get(session_id)
            .copied()
            .unwrap_or_else(|| self.settings.read(|s| s.thinking_level));
        to_api_thinking_level(level)
    }
}

/// Persists "this session has a turn running" for the duration of one turn, so a turn cut off by
/// a crash or restart is reported as `session_interrupted` on the next start
/// ([`ServerState::report_turns_interrupted_by_restart`]).
///
/// [`Self::finish`] clears the marker; [`Self::keep`] leaves it for the next start. Dropping it
/// without either (an early return or `continue`) clears it too, unless server shutdown has
/// started or the thread is panicking: a turn still pending when shutdown gives up waiting is
/// dropped together with the tokio runtime, and must still be reported on the next start.
struct InFlightTurnMarker {
    store: Arc<SessionStore>,
    session_id: String,
    shutdown: CancellationToken,
    armed: bool,
}

impl InFlightTurnMarker {
    fn mark(store: &Arc<SessionStore>, session_id: &str, shutdown: &CancellationToken) -> Self {
        let armed = match store.mark_turn_in_flight(session_id, Utc::now()) {
            Ok(armed) => armed,
            Err(err) => {
                tracing::warn!(
                    session_id = %session_id,
                    error = %err,
                    "failed to set in-flight turn marker; a restart won't report this turn"
                );
                false
            }
        };
        Self {
            store: store.clone(),
            session_id: session_id.to_string(),
            shutdown: shutdown.clone(),
            armed,
        }
    }

    /// Leaves the marker in place: the turn was cut off by server shutdown.
    fn keep(mut self) {
        self.armed = false;
    }

    /// Clears the marker: the turn ended on its own (finished, failed, or stopped by the user).
    fn finish(mut self) {
        self.clear();
    }

    /// Deletes the marker without ever panicking (a poisoned sqlite mutex panics in the store),
    /// so a guard dropped during unwinding can't abort the process.
    fn clear(&mut self) {
        if !std::mem::take(&mut self.armed) || std::thread::panicking() {
            return;
        }
        let store = &self.store;
        let session_id = &self.session_id;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store.clear_turn_in_flight(session_id)
        })) {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => tracing::warn!(
                session_id = %session_id,
                error = %err,
                "failed to clear in-flight turn marker"
            ),
            Err(_) => tracing::warn!(
                session_id = %session_id,
                "failed to clear in-flight turn marker: session store panicked"
            ),
        }
    }
}

impl Drop for InFlightTurnMarker {
    fn drop(&mut self) {
        // Shutdown started: the turn didn't end on its own, so keep the marker for the next start.
        if self.shutdown.is_cancelled() {
            self.armed = false;
        }
        self.clear();
    }
}

/// Checks whether an interactive user turn (`!unattended`) ended without a substantive assistant
/// reply (either literal `"No response requested."` or a truly empty turn with no text and no
/// tool/non-text assistant activity).
enum RunTransition {
    Message(Message, bool),
    Resume,
    Finish,
}

const QUEUED_PREVIEW_CHARS: usize = 80;

/// How every "queued messages dropped by a user Stop" notice starts.
const STOP_DISCARD_NOTICE_PREFIX: &str = "Stop discarded ";

/// A queued message a user's Stop dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscardedMessage {
    pub id: String,
    /// One short line (see [`queued_message_preview`]).
    pub preview: String,
}

/// A queued message as one short line: its visible text with whitespace collapsed, at most
/// [`QUEUED_PREVIEW_CHARS`] characters, or `[attachment]` when it has no text.
fn queued_message_preview(msg: &Message) -> String {
    let text = horsie_extensions::extract_visible_text(msg);
    let preview = crate::comms_router::truncate_snippet(&text, QUEUED_PREVIEW_CHARS);
    if preview.is_empty() {
        "[attachment]".to_string()
    } else {
        preview
    }
}

/// Transcript notice for queued messages a user Stop dropped.
fn discarded_messages_notice(previews: &[String]) -> String {
    let quoted = previews
        .iter()
        .map(|p| format!("\"{p}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let noun = if previews.len() == 1 {
        "queued message"
    } else {
        "queued messages"
    };
    format!(
        "{STOP_DISCARD_NOTICE_PREFIX}{} {noun} without running: {quoted}",
        previews.len()
    )
}

fn silent_user_turn_notice(turn_messages: &[Message]) -> Option<(&'static str, &'static str)> {
    let mut last_non_empty_assistant_text: Option<String> = None;
    let mut has_non_text_activity = false;
    for msg in turn_messages {
        if msg.role == Role::Tool {
            has_non_text_activity = true;
            continue;
        }
        if msg.role != Role::Assistant {
            continue;
        }
        let mut text = String::new();
        for b in &msg.content {
            match b {
                ContentBlock::Text { text: t } => text.push_str(t),
                ContentBlock::ToolCall(_)
                | ContentBlock::ToolResult(_)
                | ContentBlock::Question(_)
                | ContentBlock::Image(_)
                | ContentBlock::File(_) => {
                    has_non_text_activity = true;
                }
                ContentBlock::Thinking { .. } | ContentBlock::QuestionAnswer(_) => {}
            }
        }
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            last_non_empty_assistant_text = Some(trimmed.to_string());
        }
    }

    match last_non_empty_assistant_text {
        None if has_non_text_activity => None,
        None => Some((
            "empty_assistant_reply",
            "The assistant finished without sending a text reply to your message. Your message was received — please retry or re-send if you expected an answer.",
        )),
        Some(text) => {
            let normalized = text.trim().trim_end_matches('.');
            if normalized.eq_ignore_ascii_case("no response requested") {
                Some((
                    "no_response_requested",
                    "The assistant replied \"No response requested.\" to your message. Your message was received — please retry or re-send if you expected an answer.",
                ))
            } else {
                None
            }
        }
    }
}

fn agent_event_session_id(ev: &AgentEvent) -> &str {
    match ev {
        AgentEvent::TurnStart { session_id }
        | AgentEvent::MessageAdded { session_id, .. }
        | AgentEvent::ThinkingDelta { session_id, .. }
        | AgentEvent::TextDelta { session_id, .. }
        | AgentEvent::ToolCallStarted { session_id, .. }
        | AgentEvent::ToolCallFinished { session_id, .. }
        | AgentEvent::SubagentStarted { session_id, .. }
        | AgentEvent::SubagentFinished { session_id, .. }
        | AgentEvent::QuestionAnswered { session_id, .. }
        | AgentEvent::ApprovalResolved { session_id, .. }
        | AgentEvent::ToolPolicyEvaluated { session_id, .. }
        | AgentEvent::Interrupted { session_id }
        | AgentEvent::TurnEnd { session_id, .. }
        | AgentEvent::Error { session_id, .. } => session_id.as_str(),
        AgentEvent::QuestionAsked { request } => request.session_id.as_str(),
        AgentEvent::ApprovalRequested { request } => request.session_id.as_str(),
    }
}

pub const QUESTION_SOURCE_KIND: &str = "question";
const MAX_COMMS_QUESTION_OPTIONS: usize = 6;

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// Structured inbox answer for an approval decision (`None` for timeouts and other
/// system denials, which carry no user choice).
pub(crate) fn approval_decision_user_inbox_answer(
    decision: &horsie_core::ApprovalDecision,
) -> Option<horsie_extensions::UserInboxAnswerInput> {
    let (option, other_text) = match decision {
        horsie_core::ApprovalDecision::AllowOnce => {
            (horsie_extensions::APPROVAL_OPTION_ALLOW_ONCE, None)
        }
        horsie_core::ApprovalDecision::AllowForSession => {
            (horsie_extensions::APPROVAL_OPTION_ALLOW_SESSION, None)
        }
        horsie_core::ApprovalDecision::Deny(reason) => {
            // `ApprovalBroker`'s own denials (timeout, withdrawn prompt) carry no user choice.
            let reason = reason.trim();
            if reason.eq_ignore_ascii_case("Timed out") || reason.eq_ignore_ascii_case("Cancelled") {
                return None;
            }
            // Known client defaults (web/desktop Deny buttons) aren't user text; anything else
            // is the user's reason and is recorded.
            const DEFAULT_DENY_REASONS: &[&str] =
                &["User denied", "Denied by user", "User denied tool execution"];
            let other_text = (!reason.is_empty()
                && !DEFAULT_DENY_REASONS
                    .iter()
                    .any(|d| reason.eq_ignore_ascii_case(d)))
            .then(|| reason.to_string());
            (horsie_extensions::APPROVAL_OPTION_DENY, other_text)
        }
    };
    Some(horsie_extensions::UserInboxAnswerInput {
        question_id: horsie_extensions::APPROVAL_QUESTION_ID.to_string(),
        option_ids: vec![option.to_string()],
        other_text,
    })
}

/// Structured inbox answer for an `ask_user` answer (`None` when declined).
pub(crate) fn question_answer_user_inbox_answer(
    answer: &horsie_core::QuestionAnswer,
) -> Option<horsie_extensions::UserInboxAnswerInput> {
    if answer.declined {
        return None;
    }
    let other_text = answer
        .freeform_text
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    if answer.selected_options.is_empty() && other_text.is_none() {
        return None;
    }
    Some(horsie_extensions::UserInboxAnswerInput {
        question_id: horsie_extensions::ASK_USER_QUESTION_ID.to_string(),
        option_ids: answer.selected_options.clone(),
        other_text,
    })
}

fn format_approval_user_inbox_title(tool_name: &str, session_title: &str) -> String {
    let short_tool = truncate_chars(tool_name, 48);
    let trimmed_session = session_title.trim();
    if trimmed_session.is_empty() {
        format!("Approval needed: {short_tool}")
    } else {
        let short_session = truncate_chars(trimmed_session, 48);
        format!("Approval needed: {short_tool} · {short_session}")
    }
}

fn format_approval_user_inbox_summary(request: &horsie_core::ApprovalRequest) -> String {
    let brief = format_approval_brief(&request.tool_name, &request.arguments);
    let reason = request.reason.trim();
    let has_brief = !brief.trim().is_empty() && brief != request.tool_name;
    let combined = match (has_brief, !reason.is_empty()) {
        (true, true) => format!("{brief} — {reason}"),
        (true, false) => brief,
        (false, true) => reason.to_string(),
        (false, false) => brief,
    };
    truncate_chars(&combined, 240)
}

fn format_question_user_inbox_title(prompt: &str, session_title: &str) -> String {
    let trimmed_prompt = prompt.trim();
    if !trimmed_prompt.is_empty() {
        format!("Question: {}", truncate_chars(trimmed_prompt, 72))
    } else {
        let trimmed_session = session_title.trim();
        if trimmed_session.is_empty() {
            "Question".to_string()
        } else {
            format!("Question · {}", truncate_chars(trimmed_session, 48))
        }
    }
}

fn format_question_user_inbox_summary(request: &horsie_core::QuestionRequest) -> String {
    let labels: Vec<&str> = request
        .options
        .iter()
        .map(|o| o.label.trim())
        .filter(|l| !l.is_empty())
        .collect();
    if !labels.is_empty() {
        truncate_chars(&labels.join(" · "), 240)
    } else {
        truncate_chars(&request.prompt, 240)
    }
}

fn format_question_comms_body(
    prompt: &str,
    options: &[horsie_core::QuestionOption],
    session_id: &str,
) -> String {
    let mut parts = Vec::new();
    let trimmed_prompt = prompt.trim();
    if !trimmed_prompt.is_empty() {
        parts.push(trimmed_prompt.to_string());
    }
    let labels: Vec<&str> = options
        .iter()
        .map(|o| o.label.trim())
        .filter(|l| !l.is_empty())
        .collect();
    if !labels.is_empty() {
        let mut bullets: Vec<String> = labels
            .iter()
            .take(MAX_COMMS_QUESTION_OPTIONS)
            .map(|l| format!("- {l}"))
            .collect();
        if labels.len() > MAX_COMMS_QUESTION_OPTIONS {
            bullets.push(format!(
                "- …and {} more",
                labels.len() - MAX_COMMS_QUESTION_OPTIONS
            ));
        }
        parts.push(bullets.join("\n"));
    }
    parts.push(format!(
        "[Answer in session](horsie://session/{session_id})"
    ));
    parts.join("\n\n")
}

fn format_question_answer_comms_body(
    request: &horsie_core::QuestionRequest,
    answer: &horsie_core::QuestionAnswer,
) -> String {
    let mut parts = Vec::new();
    let trimmed_prompt = request.prompt.trim();
    if !trimmed_prompt.is_empty() {
        parts.push(format!("> {trimmed_prompt}"));
    }
    if answer.declined {
        parts.push("Declined".to_string());
        return parts.join("\n\n");
    }
    let mut answer_parts = Vec::new();
    if !answer.selected_options.is_empty() {
        let labels: Vec<String> = answer
            .selected_options
            .iter()
            .map(|id| {
                request
                    .options
                    .iter()
                    .find(|o| o.id == *id)
                    .map(|o| o.label.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .unwrap_or_else(|| id.clone())
            })
            .collect();
        answer_parts.push(labels.join(", "));
    }
    if let Some(ref freeform) = answer.freeform_text {
        let trimmed = freeform.trim();
        if !trimmed.is_empty() {
            answer_parts.push(trimmed.to_string());
        }
    }
    if answer_parts.is_empty() {
        parts.push("Answered".to_string());
    } else {
        parts.push(answer_parts.join("\n\n"));
    }
    parts.join("\n\n")
}

fn is_human_initiated_wake_event(event: &horsie_core::InboxMessage) -> bool {
    event.event_type == "user_inbox_resolved"
}

fn turn_called_horsie_message_user(turn_messages: &[Message]) -> bool {
    let tool_name = crate::horsie_message_user_tool::HORSIE_MESSAGE_USER_TOOL_NAME;
    let suffix_dunder = format!("__{tool_name}");
    let suffix_colon = format!(":{tool_name}");
    turn_messages.iter().any(|m| {
        m.role == Role::Assistant
            && m.content.iter().any(|block| {
                if let ContentBlock::ToolCall(tc) = block {
                    tc.name == tool_name
                        || tc.name.ends_with(&suffix_dunder)
                        || tc.name.ends_with(&suffix_colon)
                } else {
                    false
                }
            })
    })
}

fn waiting_for_input_kind(ev: &AgentEvent) -> Option<WaitingForInputKind> {
    match ev {
        AgentEvent::ApprovalRequested { request } => Some(WaitingForInputKind::Approval {
            request_id: request.id.clone(),
            tool_name: request.tool_name.clone(),
            reason: request.reason.clone(),
            brief: format_approval_brief(&request.tool_name, &request.arguments),
        }),
        AgentEvent::QuestionAsked { request } => Some(WaitingForInputKind::Question {
            request_id: request.id.clone(),
            prompt: request.prompt.clone(),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod wake_tests {
    use super::*;
    use horsie_core::{InboxMessage, InboxSeverity};

    #[test]
    fn retry_delay_doubles_and_caps_at_thirty_minutes() {
        let secs: Vec<u64> = (1..=9)
            .map(|f| wake_retry_delay(WAKE_RETRY_BASE, f).as_secs())
            .collect();
        assert_eq!(secs, vec![30, 60, 120, 240, 480, 960, 1800, 1800, 1800]);
        assert_eq!(wake_retry_delay(WAKE_RETRY_BASE, 1000), WAKE_RETRY_MAX);
        // The failing-bot alert goes out with the 8th failed turn, ~1 h after the first.
        assert!(wake_failing_for(WAKE_RETRY_BASE, 7) < WAKE_FAILING_ALERT_AFTER);
        assert!(wake_failing_for(WAKE_RETRY_BASE, 8) >= WAKE_FAILING_ALERT_AFTER);
    }

    /// Under a usage limit that lasts hours, every wake-up turn fails at once: the bot gets a
    /// bounded number of attempts (one per backoff step, not one per event).
    #[test]
    fn usage_limit_for_hours_gives_bounded_retries() {
        let limit = Duration::from_secs(5 * 3600);
        let (mut t, mut failures, mut attempts) = (Duration::ZERO, 0u32, 0u32);
        while t < limit {
            attempts += 1;
            failures += 1;
            t += wake_retry_delay(WAKE_RETRY_BASE, failures);
        }
        // 0.5+1+2+4+8+16 min, then every 30 min: 15 attempts in 5 hours.
        assert_eq!(attempts, 15);
    }

    fn msg(event_type: &str, title: &str, secs: i64) -> InboxMessage {
        InboxMessage {
            id: format!("{event_type}-{secs}"),
            bot_id: "b".into(),
            source: "schedule".into(),
            event_type: event_type.into(),
            severity: InboxSeverity::Urgent,
            title: title.into(),
            body: "Do the thing.".into(),
            metadata_json: "{}".into(),
            created_at: DateTime::from_timestamp(1_800_000_000 + secs, 0).unwrap(),
            notified_at: None,
            acked_at: None,
        }
    }

    #[test]
    fn wake_prompt_collapses_repeated_schedules_and_caps_entries() {
        let mut all: Vec<InboxMessage> =
            (0..60).map(|i| msg("schedule_fired", "check-in", i * 300)).collect();
        all.extend((0..30).map(|i| msg("session_failed", &format!("s{i}"), 20_000 + i)));
        let refs: Vec<&InboxMessage> = all.iter().collect();
        let (prompt, included) = format_coalesced_wakeup(&refs, false, true);
        // 31 entries (1 collapsed schedule + 30 failures): the 20 newest are included.
        assert!(prompt.starts_with("[Bot Inbox Urgent Wake-Up: 20 notifications]\n\n"));
        assert!(prompt.contains(REDELIVERY_NOTE));
        assert!(prompt.contains("20. [URGENT][session_failed] s29"));
        assert!(!prompt.contains("21. ["));
        // The other 11 entries (the 60-fire schedule and 10 failures) wait for a later wake-up.
        assert!(prompt.contains("(70 older notifications will follow"), "{prompt}");
        assert_eq!(prompt.matches("Do the thing.").count(), 20);
        assert_eq!(included.len(), 20);
        assert!(included.contains(&"session_failed-20029".to_string()));
        assert!(!included.contains(&"session_failed-20009".to_string()));

        let few: Vec<InboxMessage> =
            (0..3).map(|i| msg("schedule_fired", "check-in", i * 300)).collect();
        let refs: Vec<&InboxMessage> = few.iter().collect();
        let (prompt, included) = format_coalesced_wakeup(&refs, false, false);
        assert!(prompt.contains("1. [URGENT][schedule_fired] check-in (id: schedule_fired-600"));
        assert!(prompt.contains("Fired 3 times since"));
        assert!(!prompt.contains("2. ["));
        assert!(!prompt.contains(REDELIVERY_NOTE));
        assert_eq!(included.len(), 3, "a collapsed entry delivers every event it stands for");
    }

    #[test]
    fn wake_header_is_neutral_without_urgent_events() {
        let mut a = msg("space_message", "hi", 0);
        a.severity = InboxSeverity::Info;
        let (prompt, _) = format_coalesced_wakeup(&[&a], false, false);
        assert!(prompt.starts_with("[Bot Inbox Wake-Up: 1 notification]"), "{prompt}");
        let b = msg("session_failed", "boom", 10);
        let (prompt, _) = format_coalesced_wakeup(&[&a, &b], false, false);
        assert!(prompt.starts_with("[Bot Inbox Urgent Wake-Up: 2 notifications]"), "{prompt}");
    }

    #[test]
    fn unlabeled_schedules_stay_apart() {
        let mut a = msg("schedule_fired", "Scheduled task", 0);
        a.body = "rotate logs".into();
        let mut b = msg("schedule_fired", "Scheduled task", 300);
        b.body = "check CI".into();
        let (prompt, _) = format_coalesced_wakeup(&[&a, &b], false, false);
        assert!(prompt.contains("rotate logs") && prompt.contains("check CI"), "{prompt}");
        // With schedule ids, the id decides.
        a.metadata_json = r#"{"schedule_id":"s1"}"#.into();
        b.metadata_json = r#"{"schedule_id":"s1"}"#.into();
        let (prompt, _) = format_coalesced_wakeup(&[&a, &b], false, false);
        assert!(prompt.contains("Fired 2 times"), "{prompt}");
    }

    // #HorsieDev/235: a user Stop's "queued messages discarded" notice is not a turn error.
    #[tokio::test]
    async fn last_turn_error_skips_the_stop_discard_notice() {
        let dir = std::env::temp_dir().join(format!(
            "ti-last-turn-error-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let state = ServerState::initialize(dir.clone(), |_| Vec::new()).expect("init");
        let space = state.store.create_space("Errors").unwrap();
        let sess = state
            .store
            .create_session_in_space(&space.id, Some("S".into()), "demo", "demo-1")
            .unwrap();

        state
            .store
            .record_error(&sess.id, "provider exploded")
            .unwrap();
        let notice = discarded_messages_notice(&["queued".to_string()]);
        assert!(notice.starts_with(STOP_DISCARD_NOTICE_PREFIX));
        state.store.record_error(&sess.id, &notice).unwrap();
        assert_eq!(
            state.last_turn_error(&sess.id).as_deref(),
            Some("provider exploded")
        );

        let other = state
            .store
            .create_session_in_space(&space.id, Some("T".into()), "demo", "demo-1")
            .unwrap();
        state.store.record_error(&other.id, &notice).unwrap();
        assert_eq!(state.last_turn_error(&other.id), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn silent_user_turn_notice_allows_tool_only_turns_and_flags_truly_silent_ones() {
        let user = Message::user_text("run the check");
        let tool_call = Message::new(
            Role::Assistant,
            vec![ContentBlock::ToolCall(horsie_core::ToolCall {
                id: "call_1".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": "true"}),
                provider_meta: std::collections::BTreeMap::new(),
            })],
        );
        let tool_result = Message::tool_result(horsie_core::ToolResult::text("call_1", "bash", "ok"));

        // Tool-only turn (no text blocks) must NOT false-positive as empty_assistant_reply.
        assert_eq!(
            silent_user_turn_notice(&[user.clone(), tool_call.clone(), tool_result.clone()]),
            None
        );

        // Truly empty turn (no text and no tool/non-text activity) IS flagged.
        let thinking_only = Message::new(
            Role::Assistant,
            vec![ContentBlock::Thinking {
                text: "hmm".into(),
                signature: None,
            }],
        );
        assert_eq!(
            silent_user_turn_notice(&[user.clone(), thinking_only]).map(|(r, _)| r),
            Some("empty_assistant_reply")
        );

        // Explicit "No response requested." is still flagged even after tool activity.
        let no_resp = Message::new(
            Role::Assistant,
            vec![ContentBlock::Text {
                text: "No response requested.".into(),
            }],
        );
        assert_eq!(
            silent_user_turn_notice(&[user.clone(), tool_call, tool_result, no_resp])
                .map(|(r, _)| r),
            Some("no_response_requested")
        );

        // Normal text reply is not flagged.
        let normal = Message::new(
            Role::Assistant,
            vec![ContentBlock::Text {
                text: "Done!".into(),
            }],
        );
        assert_eq!(silent_user_turn_notice(&[user, normal]), None);
    }

    /// Regression test for #TiAgent/40: a message queued after the unlocked pop returns `None`
    /// and before `resume_or_finish_run` takes `active_runs` must be picked up immediately under
    /// the lock instead of stranded when the run exits.
    #[tokio::test]
    async fn resume_or_finish_run_picks_up_message_queued_after_empty_pop() {
        let dir = std::env::temp_dir().join(format!(
            "ti-pending-race-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let handle = crate::start_server(crate::ServerConfig::local_ephemeral(
            dir.clone(),
            Some("pending-race-token".into()),
        ))
        .await
        .expect("start server");
        let state = handle.state.clone();
        let space = state.store.create_space("Race").unwrap();
        let sess = state
            .store
            .create_session_in_space(&space.id, Some("Race session".into()), "test", "test-model")
            .unwrap();

        let cancel = CancellationToken::new();
        state
            .active_runs
            .lock()
            .unwrap()
            .insert(sess.id.clone(), cancel.clone());
        state
            .active_run_unattended
            .lock()
            .unwrap()
            .insert(sess.id.clone(), false);

        // Simulate `next_session_messages`'s unlocked pop returning `None`.
        assert!(
            state
                .store
                .pop_next_pending_message_with_mode(&sess.id)
                .unwrap()
                .is_none()
        );

        // Race window: an unattended wake-up arrives first, then an interactive user message,
        // and a parked-CLI resume request is also pending. Both sends see the session in
        // `active_runs` and enqueue into `pending_messages`.
        let (_, queued_wake) = state
            .send_or_queue_content_message_with_id(
                &sess.id,
                vec![ContentBlock::Text {
                    text: "unattended wake".into(),
                }],
                None,
                true,
                Some("wake-1".into()),
            )
            .unwrap();
        assert!(queued_wake);
        let (_, queued_user) = state
            .send_or_queue_content_message_with_id(
                &sess.id,
                vec![ContentBlock::Text {
                    text: "interactive user".into(),
                }],
                None,
                false,
                Some("user-1".into()),
            )
            .unwrap();
        assert!(queued_user);
        state
            .resume_requests
            .lock()
            .unwrap()
            .insert(sess.id.clone());

        // Interactive user message runs first (#TiAgent/23 priority), keeping the run active and
        // leaving `resume_requests` intact.
        match state.resume_or_finish_run(&sess.id, &cancel) {
            RunTransition::Message(msg, unattended) => {
                assert_eq!(msg.id, "user-1");
                assert!(!unattended);
            }
            RunTransition::Resume => panic!("expected interactive message, got Resume"),
            RunTransition::Finish => panic!("expected interactive message, got Finish"),
        }
        assert!(state.is_session_running(&sess.id));

        // Unattended wake-up runs next with `unattended == true`.
        match state.resume_or_finish_run(&sess.id, &cancel) {
            RunTransition::Message(msg, unattended) => {
                assert_eq!(msg.id, "wake-1");
                assert!(unattended);
            }
            RunTransition::Resume => panic!("expected unattended wake message, got Resume"),
            RunTransition::Finish => panic!("expected unattended wake message, got Finish"),
        }
        assert!(state.is_session_running(&sess.id));

        // Parked-CLI resume request was not lost while pending messages drained.
        assert!(matches!(
            state.resume_or_finish_run(&sess.id, &cancel),
            RunTransition::Resume
        ));
        assert!(state.is_session_running(&sess.id));

        // With nothing left, the run finishes and is removed from `active_runs`.
        assert!(matches!(
            state.resume_or_finish_run(&sess.id, &cancel),
            RunTransition::Finish
        ));
        assert!(!state.is_session_running(&sess.id));

        // Wait-safe shutdown and cleanup.
        let _ = handle.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Creates a test bot whose `issue_assigned` events never start a wake-up by themselves.
    /// These tests build wake deliveries by hand on a live server. The server's wake loop runs
    /// right at startup and then every 5 s. Without the mute, it could claim an un-notified
    /// urgent event itself and run a real turn. That turn would settle the delivery and drop the
    /// session from `active_runs` without the test knowing (#HorsieDev/208). Muting changes
    /// nothing else: deliveries, requeues and settles treat muted events like any other.
    fn create_quiet_bot(state: &ServerState, space: &str, name: &str) -> BotMeta {
        let space = state.store.create_space(space).unwrap();
        let bot = state
            .store
            .create_bot(
                &space.id,
                name,
                "bot",
                "You are a test bot.",
                None,
                horsie_core::ThinkingLevel::Off,
            )
            .unwrap();
        let mut muted = state
            .store
            .get_bot_inbox_settings(&bot.id)
            .unwrap()
            .muted_event_types;
        muted.push("issue_assigned".into());
        state
            .store
            .update_bot_inbox_settings(&bot.id, None, None, Some(muted), None)
            .unwrap();
        bot
    }

    /// Regression test for #TiAgent/36: `ti_bots pause` routes its wake requeue through
    /// `ServerState::requeue_queued_wakes` under `wake_lock` (and executes the pending-message
    /// removal + un-notify atomically in one `write_tx`), so racing with `settle_session_wakes`
    /// never loses or double-delivers a queued wake-up event.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ti_bots_pause_waits_for_wake_lock_and_requeues_atomically() {
        let dir = std::env::temp_dir().join(format!(
            "ti-pause-wake-lock-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let handle = crate::start_server(crate::ServerConfig::local_ephemeral(
            dir.clone(),
            Some("pause-wake-lock-token".into()),
        ))
        .await
        .expect("start server");
        let state = handle.state.clone();
        let bot = create_quiet_bot(&state, "PauseRace", "PauseBot");

        let event = state
            .store
            .enqueue_bot_inbox_message(
                &bot.id,
                "test",
                "issue_assigned",
                InboxSeverity::Urgent,
                "Queued wake event",
                "handle me once after resume",
                "{}",
            )
            .unwrap()
            .expect("event enqueued");

        let prompt_id = "wake-queued-1".to_string();
        let mut wake_msg = Message::user_text("wake prompt");
        wake_msg.id = prompt_id.clone();
        state
            .store
            .enqueue_pending_message_with_mode(&bot.session_id, &wake_msg, true)
            .unwrap();
        let earlier = state
            .store
            .begin_bot_inbox_delivery(&bot.id, &[event.id.clone()], &prompt_id, Utc::now())
            .unwrap();
        assert_eq!(earlier, 0);

        let (changes_tx, _) = broadcast::channel(16);
        let admin = TiAdminContext::new(state.store.clone(), state.settings.clone(), changes_tx);
        state.bind_admin_context(&admin);
        let tools = horsie_core::ToolRegistry::new();
        let host = horsie_core::ExtensionHost::new(tools.clone(), state.providers.clone());
        host.register_extension(Arc::new(TiAdminExtension::new(admin)))
            .unwrap();
        let ti_bots = tools.get("horsie_bots").expect("ti_bots tool registered");
        let (events_tx, _) = broadcast::channel(8);
        let tctx = horsie_core::ToolContext {
            session_id: "root".into(),
            working_dir: dir.clone(),
            cancel: CancellationToken::new(),
            question_broker: horsie_core::QuestionBroker::new(),
            events: events_tx,
            subagent_executor: None,
        };

        // Hold `wake_lock` to simulate an active `settle_session_wakes` on a finishing turn.
        let pause_tool = ti_bots.clone();
        let pause_bot_id = bot.id.clone();
        let pause_tctx = tctx.clone();
        let pause_task = {
            let guard = state.wake_lock.lock().expect("wake_lock mutex poisoned");
            let task = tokio::spawn(async move {
                pause_tool
                    .execute(
                        &horsie_core::ToolCall {
                            id: "pause-1".into(),
                            name: "horsie_bots".into(),
                            arguments: serde_json::json!({
                                "action": "pause",
                                "bot_id": pause_bot_id,
                            }),
                            provider_meta: Default::default(),
                        },
                        &pause_tctx,
                    )
                    .await
            });
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert!(
                !task.is_finished(),
                "ti_bots pause must block until wake_lock is released"
            );
            assert!(
                state
                    .store
                    .pending_message_ids(&bot.session_id)
                    .unwrap()
                    .contains(&prompt_id),
                "queued wake prompt must not be removed while wake_lock is held"
            );
            assert!(
                state
                    .store
                    .list_unnotified_bot_inbox_messages(&bot.id)
                    .unwrap()
                    .is_empty(),
                "inbox event must not be un-notified while wake_lock is held"
            );
            drop(guard);
            task
        };

        let pause_res = pause_task.await.unwrap().unwrap();
        assert!(!pause_res.is_error, "{}", pause_res.text_summary());
        assert!(state.store.get_bot(&bot.id).unwrap().unwrap().paused);
        assert!(
            state
                .store
                .pending_message_ids(&bot.session_id)
                .unwrap()
                .is_empty(),
            "queued wake prompt must be dropped by pause"
        );
        assert!(
            state
                .store
                .in_flight_bot_inbox_prompts(&bot.id)
                .unwrap()
                .is_empty(),
            "no in-flight delivery row should remain after pause"
        );
        let unnotified = state
            .store
            .list_unnotified_bot_inbox_messages(&bot.id)
            .unwrap();
        assert_eq!(unnotified.len(), 1);
        assert_eq!(unnotified[0].id, event.id);

        // A turn settling after pause must not consume or lose the requeued event.
        state.settle_session_wakes(&bot.session_id, WakeSettle::Delivered { finished: true });
        let still_unnotified = state
            .store
            .list_unnotified_bot_inbox_messages(&bot.id)
            .unwrap();
        assert_eq!(still_unnotified.len(), 1);
        assert_eq!(still_unnotified[0].id, event.id);

        // Resume and deliver cleanly once.
        let resume_res = ti_bots
            .execute(
                &horsie_core::ToolCall {
                    id: "resume-1".into(),
                    name: "horsie_bots".into(),
                    arguments: serde_json::json!({
                        "action": "resume",
                        "bot_id": bot.id,
                    }),
                    provider_meta: Default::default(),
                },
                &tctx,
            )
            .await
            .unwrap();
        assert!(!resume_res.is_error, "{}", resume_res.text_summary());

        let resume_prompt = "wake-after-resume".to_string();
        state
            .store
            .begin_bot_inbox_delivery(&bot.id, &[event.id.clone()], &resume_prompt, Utc::now())
            .unwrap();
        state.settle_session_wakes(&bot.session_id, WakeSettle::Delivered { finished: true });

        assert!(
            state
                .store
                .list_unnotified_bot_inbox_messages(&bot.id)
                .unwrap()
                .is_empty(),
            "event should be settled after single post-resume delivery"
        );
        assert!(
            state
                .store
                .in_flight_bot_inbox_prompts(&bot.id)
                .unwrap()
                .is_empty(),
            "in-flight delivery row should be cleared after settle"
        );

        let _ = handle.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression test for #TiAgent/38: when `pause_bot` runs while a bot's session is active,
    /// queued wake prompts are requeued up front, while the running turn's prompt stays in flight.
    /// If the running turn finishes cleanly before the interrupt takes effect, its own settle
    /// marks those events handled so they are NOT re-delivered on resume.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pause_bot_keeps_running_wake_in_flight_so_finishing_turn_is_not_redelivered() {
        let dir = std::env::temp_dir().join(format!(
            "ti-pause-finish-race-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let handle = crate::start_server(crate::ServerConfig::local_ephemeral(
            dir.clone(),
            Some("pause-finish-race-token".into()),
        ))
        .await
        .expect("start server");
        let state = handle.state.clone();
        let bot = create_quiet_bot(&state, "PauseFinishRace", "PauseFinishBot");

        let running_event = state
            .store
            .enqueue_bot_inbox_message(
                &bot.id,
                "test",
                "issue_assigned",
                InboxSeverity::Urgent,
                "Running wake event",
                "already running",
                "{}",
            )
            .unwrap()
            .expect("running event enqueued");
        let queued_event = state
            .store
            .enqueue_bot_inbox_message(
                &bot.id,
                "test",
                "issue_assigned",
                InboxSeverity::Urgent,
                "Queued wake event",
                "still queued",
                "{}",
            )
            .unwrap()
            .expect("queued event enqueued");

        let running_prompt_id = "wake-running-1".to_string();
        let queued_prompt_id = "wake-queued-2".to_string();
        state
            .store
            .begin_bot_inbox_delivery(
                &bot.id,
                &[running_event.id.clone()],
                &running_prompt_id,
                Utc::now(),
            )
            .unwrap();
        let mut queued_msg = Message::user_text("queued wake prompt");
        queued_msg.id = queued_prompt_id.clone();
        state
            .store
            .enqueue_pending_message_with_mode(&bot.session_id, &queued_msg, true)
            .unwrap();
        state
            .store
            .begin_bot_inbox_delivery(
                &bot.id,
                &[queued_event.id.clone()],
                &queued_prompt_id,
                Utc::now(),
            )
            .unwrap();

        // Simulate an active running turn for this bot's session.
        let run_cancel = CancellationToken::new();
        state
            .active_runs
            .lock()
            .expect("active_runs mutex poisoned")
            .insert(bot.session_id.clone(), run_cancel.clone());

        let _ = crate::routes::bots::pause_bot(
            axum::extract::State(state.clone()),
            axum::extract::Path(bot.id.clone()),
        )
        .await
        .expect("pause_bot succeeds");

        assert!(state.store.get_bot(&bot.id).unwrap().unwrap().paused);
        assert!(run_cancel.is_cancelled(), "pause_bot must cancel the active turn");
        assert!(
            state
                .store
                .pending_message_ids(&bot.session_id)
                .unwrap()
                .is_empty(),
            "queued wake prompt must be cleared on pause"
        );
        // Only the queued event is un-notified immediately; the running prompt stays in flight.
        let unnotified_after_pause = state
            .store
            .list_unnotified_bot_inbox_messages(&bot.id)
            .unwrap();
        assert_eq!(unnotified_after_pause.len(), 1);
        assert_eq!(unnotified_after_pause[0].id, queued_event.id);
        assert_eq!(
            state.store.in_flight_bot_inbox_prompts(&bot.id).unwrap(),
            vec![running_prompt_id]
        );

        // The running turn finishes cleanly before the interrupt takes effect.
        let settle = state.wake_settle_for(&bot.session_id, &SessionTurnOutcome::Finished);
        state.settle_session_wakes(&bot.session_id, settle);
        // Clean up active run state as `run_session_loop` does on exit.
        state
            .active_runs
            .lock()
            .expect("active_runs mutex poisoned")
            .remove(&bot.session_id);
        state
            .pause_cancels
            .lock()
            .expect("pause_cancels mutex poisoned")
            .remove(&bot.session_id);

        assert!(
            state
                .store
                .in_flight_bot_inbox_prompts(&bot.id)
                .unwrap()
                .is_empty(),
            "running prompt should be cleared after clean finish"
        );

        // Resume: only the queued event is un-notified; the finished event is NOT re-delivered.
        let _ = crate::routes::bots::resume_bot(
            axum::extract::State(state.clone()),
            axum::extract::Path(bot.id.clone()),
        )
        .await
        .expect("resume_bot succeeds");

        let unnotified_after_resume = state
            .store
            .list_unnotified_bot_inbox_messages(&bot.id)
            .unwrap();
        assert_eq!(unnotified_after_resume.len(), 1);
        assert_eq!(unnotified_after_resume[0].id, queued_event.id);

        let _ = handle.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression test for #TiAgent/38:
    /// - When a running wake turn IS actually interrupted by `pause_bot`, `wake_settle_for`
    ///   returns `WakeSettle::Requeue` so its event is delivered once after resume.
    /// - Once the paused run exits, a later user Stop still counts as handled.
    /// - When the session is NOT running, `pause_bot` immediately resets all in-flight wakes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pause_bot_requeues_interrupted_running_wake_and_resets_when_idle() {
        let dir = std::env::temp_dir().join(format!(
            "ti-pause-interrupt-race-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let handle = crate::start_server(crate::ServerConfig::local_ephemeral(
            dir.clone(),
            Some("pause-interrupt-race-token".into()),
        ))
        .await
        .expect("start server");
        let state = handle.state.clone();
        let bot = create_quiet_bot(&state, "PauseInterruptRace", "PauseInterruptBot");

        // Part A: running turn actually interrupted by pause_bot.
        let interrupted_event = state
            .store
            .enqueue_bot_inbox_message(
                &bot.id,
                "test",
                "issue_assigned",
                InboxSeverity::Urgent,
                "Interrupted wake event",
                "should be requeued on pause interrupt",
                "{}",
            )
            .unwrap()
            .expect("interrupted event enqueued");
        let prompt_id = "wake-interrupted-1".to_string();
        state
            .store
            .begin_bot_inbox_delivery(
                &bot.id,
                &[interrupted_event.id.clone()],
                &prompt_id,
                Utc::now(),
            )
            .unwrap();
        let run_cancel = CancellationToken::new();
        state
            .active_runs
            .lock()
            .expect("active_runs mutex poisoned")
            .insert(bot.session_id.clone(), run_cancel.clone());

        let _ = crate::routes::bots::pause_bot(
            axum::extract::State(state.clone()),
            axum::extract::Path(bot.id.clone()),
        )
        .await
        .expect("pause_bot succeeds");
        assert!(run_cancel.is_cancelled());
        assert_eq!(
            state.store.in_flight_bot_inbox_prompts(&bot.id).unwrap(),
            vec![prompt_id]
        );
        assert!(state.is_pause_cancelled(&bot.session_id));

        let settle = state.wake_settle_for(&bot.session_id, &SessionTurnOutcome::Interrupted);
        assert!(
            matches!(settle, WakeSettle::Requeue),
            "pause-induced interrupt must requeue wake deliveries"
        );
        state.settle_session_wakes(&bot.session_id, settle);
        state
            .active_runs
            .lock()
            .expect("active_runs mutex poisoned")
            .remove(&bot.session_id);
        state
            .pause_cancels
            .lock()
            .expect("pause_cancels mutex poisoned")
            .remove(&bot.session_id);

        let unnotified = state
            .store
            .list_unnotified_bot_inbox_messages(&bot.id)
            .unwrap();
        assert_eq!(unnotified.len(), 1);
        assert_eq!(unnotified[0].id, interrupted_event.id);
        assert!(
            state
                .store
                .in_flight_bot_inbox_prompts(&bot.id)
                .unwrap()
                .is_empty()
        );

        // Resume and deliver once. A subsequent non-pause interrupt (user Stop) counts as handled.
        let _ = crate::routes::bots::resume_bot(
            axum::extract::State(state.clone()),
            axum::extract::Path(bot.id.clone()),
        )
        .await
        .expect("resume_bot succeeds");
        let resume_prompt = "wake-after-resume-1".to_string();
        state
            .store
            .begin_bot_inbox_delivery(
                &bot.id,
                &[interrupted_event.id.clone()],
                &resume_prompt,
                Utc::now(),
            )
            .unwrap();
        let stop_settle = state.wake_settle_for(&bot.session_id, &SessionTurnOutcome::Interrupted);
        assert!(matches!(
            stop_settle,
            WakeSettle::Delivered { finished: false }
        ));
        state.settle_session_wakes(&bot.session_id, stop_settle);
        assert!(
            state
                .store
                .list_unnotified_bot_inbox_messages(&bot.id)
                .unwrap()
                .is_empty()
        );

        // Part B: session is NOT running when pause_bot is called -> immediate reset.
        let idle_event = state
            .store
            .enqueue_bot_inbox_message(
                &bot.id,
                "test",
                "issue_assigned",
                InboxSeverity::Urgent,
                "Idle in-flight wake event",
                "reset immediately when not running",
                "{}",
            )
            .unwrap()
            .expect("idle event enqueued");
        state
            .store
            .begin_bot_inbox_delivery(&bot.id, &[idle_event.id.clone()], "wake-idle-1", Utc::now())
            .unwrap();

        let _ = crate::routes::bots::pause_bot(
            axum::extract::State(state.clone()),
            axum::extract::Path(bot.id.clone()),
        )
        .await
        .expect("pause_bot succeeds");
        assert!(
            !state.is_pause_cancelled(&bot.session_id),
            "idle pause must not set pause_cancels"
        );
        assert!(
            state
                .store
                .in_flight_bot_inbox_prompts(&bot.id)
                .unwrap()
                .is_empty()
        );
        let unnotified_idle = state
            .store
            .list_unnotified_bot_inbox_messages(&bot.id)
            .unwrap();
        assert_eq!(unnotified_idle.len(), 1);
        assert_eq!(unnotified_idle[0].id, idle_event.id);

        let _ = handle.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression test for #TiAgent/38 review: `pause_cancels` is cleared atomically under
    /// `active_runs` when a run exits via `resume_or_finish_run`, and is never set when pausing
    /// an idle session.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pause_cancels_cleared_on_run_finish_and_never_set_when_idle() {
        let dir = std::env::temp_dir().join(format!(
            "ti-pause-cancels-cleanup-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let handle = crate::start_server(crate::ServerConfig::local_ephemeral(
            dir.clone(),
            Some("pause-cancels-cleanup-token".into()),
        ))
        .await
        .expect("start server");
        let state = handle.state.clone();
        let space = state.store.create_space("PauseCancelsCleanup").unwrap();
        let bot = state
            .store
            .create_bot(
                &space.id,
                "PauseCleanupBot",
                "bot",
                "You are a test bot.",
                None,
                horsie_core::ThinkingLevel::Off,
            )
            .unwrap();

        // Pausing an idle session must never leave `pause_cancels` set.
        assert!(!state.pause_bot_wakes_and_interrupt(&bot.id, &bot.session_id));
        assert!(!state.is_pause_cancelled(&bot.session_id));

        // Pausing a running session sets `pause_cancels` and cancels its token; exiting via
        // `resume_or_finish_run` clears both `active_runs` and `pause_cancels` under the lock.
        let run_cancel = CancellationToken::new();
        state
            .active_runs
            .lock()
            .expect("active_runs mutex poisoned")
            .insert(bot.session_id.clone(), run_cancel.clone());
        assert!(state.pause_bot_wakes_and_interrupt(&bot.id, &bot.session_id));
        assert!(run_cancel.is_cancelled());
        assert!(state.is_pause_cancelled(&bot.session_id));

        assert!(matches!(
            state.resume_or_finish_run(&bot.session_id, &run_cancel),
            RunTransition::Finish
        ));
        assert!(!state.is_session_running(&bot.session_id));
        assert!(
            !state.is_pause_cancelled(&bot.session_id),
            "resume_or_finish_run must clear pause_cancels while removing active_runs"
        );

        let _ = handle.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #HorsieDev/194 review: a turn still pending when shutdown stops waiting is dropped with the
    /// tokio runtime. Its marker must survive so the next start reports `session_interrupted`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn in_flight_marker_dropped_during_shutdown_is_kept_and_reported() {
        let dir = std::env::temp_dir().join(format!(
            "horsie-in-flight-shutdown-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let handle = crate::start_server(crate::ServerConfig::local_ephemeral(
            dir.clone(),
            Some("in-flight-shutdown-token".into()),
        ))
        .await
        .expect("start server");
        let state = handle.state.clone();
        let space = state.store.create_space("InFlightShutdown").unwrap();
        let bot = state
            .store
            .create_bot(
                &space.id,
                "InFlightBot",
                "bot",
                "You are a test bot.",
                None,
                horsie_core::ThinkingLevel::Off,
            )
            .unwrap();
        let session = state
            .store
            .create_session_in_space(&space.id, Some("Work".to_string()), "p", "m")
            .unwrap();
        let in_flight = || state.store.in_flight_turns().unwrap();

        // Not shutting down: dropping or finishing the guard clears the marker.
        let running = CancellationToken::new();
        drop(InFlightTurnMarker::mark(&state.store, &session.id, &running));
        assert!(in_flight().is_empty());
        InFlightTurnMarker::mark(&state.store, &session.id, &running).finish();
        assert!(in_flight().is_empty());

        // Shutting down: dropping the guard keeps the marker, but a finished turn still clears it.
        let shutting_down = CancellationToken::new();
        shutting_down.cancel();
        InFlightTurnMarker::mark(&state.store, &session.id, &shutting_down).finish();
        assert!(in_flight().is_empty());
        drop(InFlightTurnMarker::mark(&state.store, &session.id, &shutting_down));
        let kept = in_flight();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].0, session.id);

        // The next start reports it as `session_interrupted` and wakes the space.
        let wake_spaces = state.report_turns_interrupted_by_restart();
        assert!(wake_spaces.contains(&space.id));
        assert!(in_flight().is_empty());
        let inbox = state
            .store
            .list_bot_inbox_messages(&bot.id, true, 10)
            .unwrap();
        assert!(
            inbox.iter().any(|m| m.event_type == "session_interrupted"
                && m.severity == InboxSeverity::Urgent),
            "expected an urgent session_interrupted, got {inbox:?}"
        );

        let _ = handle.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_question_answer_covers_options_freeform_and_decline() {
        let req = horsie_core::QuestionRequest {
            id: "q-1".to_string(),
            session_id: "bot-space-bot-1".to_string(),
            tool_call_id: "tc-1".to_string(),
            prompt: "Deploy now?".to_string(),
            options: vec![
                horsie_core::QuestionOption {
                    id: "yes".to_string(),
                    label: "Yes, deploy".to_string(),
                    description: None,
                },
                horsie_core::QuestionOption {
                    id: "later".to_string(),
                    label: "Wait".to_string(),
                    description: None,
                },
            ],
            allow_multiple: false,
            allow_freeform: true,
        };
        let ans = horsie_core::QuestionAnswer {
            question_id: "q-1".to_string(),
            selected_options: vec!["yes".to_string()],
            freeform_text: Some("Run smoke test after".to_string()),
            declined: false,
        };
        assert_eq!(
            format_question_answer_comms_body(&req, &ans),
            "> Deploy now?\n\nYes, deploy\n\nRun smoke test after"
        );

        let declined = horsie_core::QuestionAnswer {
            question_id: "q-1".to_string(),
            selected_options: vec![],
            freeform_text: None,
            declined: true,
        };
        assert_eq!(
            format_question_answer_comms_body(&req, &declined),
            "> Deploy now?\n\nDeclined"
        );
    }

    #[test]
    fn human_initiated_wake_filter_excludes_system_events() {
        let make = |event_type: &str| InboxMessage {
            id: horsie_core::new_id(),
            bot_id: "bot-1".to_string(),
            source: "user".to_string(),
            event_type: event_type.to_string(),
            severity: InboxSeverity::Urgent,
            title: "t".to_string(),
            body: "b".to_string(),
            metadata_json: "{}".to_string(),
            created_at: Utc::now(),
            notified_at: None,
            acked_at: None,
        };
        assert!(is_human_initiated_wake_event(&make("user_inbox_resolved")));
        for excluded in [
            "session_finished",
            "session_failed",
            "session_interrupted",
            "schedule_fired",
            "app_started",
            "delegated_task",
            "space_message",
        ] {
            assert!(
                !is_human_initiated_wake_event(&make(excluded)),
                "{excluded} must not trigger comms mirroring"
            );
        }
    }

    #[test]
    fn detects_horsie_message_user_tool_calls() {
        let direct = Message::assistant(vec![ContentBlock::ToolCall(horsie_core::ToolCall {
            id: "tc-1".to_string(),
            name: "horsie_message_user".to_string(),
            arguments: serde_json::json!({"body": "hi"}),
            provider_meta: Default::default(),
        })]);
        let mcp = Message::assistant(vec![ContentBlock::ToolCall(horsie_core::ToolCall {
            id: "tc-2".to_string(),
            name: "mcp__horsie__horsie_message_user".to_string(),
            arguments: serde_json::json!({"body": "hi"}),
            provider_meta: Default::default(),
        })]);
        let other = Message::assistant(vec![ContentBlock::Text {
            text: "Normal reply".to_string(),
        }]);
        assert!(turn_called_horsie_message_user(&[direct]));
        assert!(turn_called_horsie_message_user(&[mcp]));
        assert!(!turn_called_horsie_message_user(&[other]));
    }

    // Wake-up backoff (#HorsieDev/233). These use a server with no background loops, so only the
    // test's clock drives wake-ups, and a maintainer whose session counts as running, so
    // wake-ups queue (and the test "runs" them by taking them) instead of starting real turns.

    fn backoff_state(dir: &std::path::Path) -> Arc<ServerState> {
        ServerState::initialize(dir.to_path_buf(), |_| Vec::new()).expect("init server")
    }

    fn backoff_fixture(tag: &str) -> (Arc<ServerState>, BotMeta, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "ti-wake-backoff-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let state = backoff_state(&dir);
        let space = state.store.create_space(&format!("Backoff {tag}")).unwrap();
        let bot = state
            .store
            .ensure_space_bot(&space.id, horsie_core::ThinkingLevel::Off)
            .unwrap();
        mark_running(&state, &bot);
        (state, bot, dir)
    }

    fn mark_running(state: &ServerState, bot: &BotMeta) {
        state
            .active_runs
            .lock()
            .unwrap()
            .insert(bot.session_id.clone(), CancellationToken::new());
    }

    fn enqueue_failed_session(state: &ServerState, bot: &BotMeta, title: &str) -> String {
        state
            .store
            .enqueue_bot_inbox_message(
                &bot.id,
                "session_event",
                "session_failed",
                InboxSeverity::Urgent,
                title,
                "It failed.",
                "{}",
            )
            .unwrap()
            .expect("enqueued")
            .id
    }

    /// The bot's "turn" starts: it takes the queued wake-up prompts. Returns their text.
    fn take_queued(state: &ServerState, bot: &BotMeta) -> Vec<String> {
        let mut out = Vec::new();
        while let Some((m, _)) = state
            .store
            .pop_next_pending_message_with_mode(&bot.session_id)
            .unwrap()
        {
            out.push(
                m.content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        out
    }

    /// The backoff is stored to the second, so clocks that step through it start on one.
    fn now_whole_second() -> DateTime<Utc> {
        use chrono::Timelike;
        Utc::now().with_nanosecond(0).unwrap()
    }

    fn backoff_until(state: &ServerState, bot: &BotMeta) -> DateTime<Utc> {
        state.store.get_bot_wake_backoff(&bot.id).unwrap().unwrap().1
    }

    fn open_failing_alerts(
        state: &ServerState,
        bot: &BotMeta,
    ) -> Vec<horsie_extensions::UserInboxItemRecord> {
        state
            .store
            .list_user_inbox_items(
                Some(horsie_extensions::UserInboxStatus::Open),
                Some(&bot.space_id),
                None,
                None,
            )
            .unwrap()
            .into_iter()
            .filter(|i| i.dedup_key.as_deref() == Some(ServerState::wake_failing_dedup_key(bot).as_str()))
            .collect()
    }

    /// A long outage: every failed turn, whatever its error, backs off on one schedule (30 s
    /// doubling to 30 min); every retry carries all the events; none is ever dropped; one alert
    /// appears after ~1 h and is updated in place; the first finished turn settles everything.
    #[tokio::test]
    async fn long_outage_backs_off_keeps_every_event_and_recovers() {
        let (state, bot, dir) = backoff_fixture("outage");
        let events: Vec<String> = (0..15)
            .map(|i| enqueue_failed_session(&state, &bot, &format!("Event {i}")))
            .collect();
        let errors = [
            "You've hit your 5-hour limit · resets 4:40pm (America/Vancouver)",
            "API Error: 529 Overloaded",
            "Connection error.",
            "Claude Code exited unexpectedly (exit code 1).",
        ];
        let mut t = now_whole_second();
        let mut delays = Vec::new();
        for attempt in 1..=12u32 {
            state.process_bot_inbox_wakeups(t);
            let prompts = take_queued(&state, &bot);
            assert_eq!(prompts.len(), 1, "attempt {attempt}");
            for id in &events {
                assert_eq!(prompts[0].matches(id.as_str()).count(), 1, "{id} in attempt {attempt}");
            }
            let error = errors[attempt as usize % errors.len()];
            state.settle_session_wakes_at(&bot.session_id, WakeSettle::Failed(error.into()), t);
            let retry_at = backoff_until(&state, &bot);
            delays.push((retry_at - t).num_seconds());
            // Nothing goes out before the backoff ends.
            state.process_bot_inbox_wakeups(retry_at - chrono::Duration::seconds(1));
            assert!(take_queued(&state, &bot).is_empty(), "held after attempt {attempt}");
            assert_eq!(
                state.store.list_unnotified_bot_inbox_messages(&bot.id).unwrap().len(),
                15,
                "all events kept after attempt {attempt}"
            );
            // The alert appears at the 8th failure; once the user dismisses it (after the 9th),
            // it isn't re-created for the rest of this streak.
            let alerts = open_failing_alerts(&state, &bot);
            assert_eq!(
                alerts.len(),
                usize::from((8..=9).contains(&attempt)),
                "alerts after attempt {attempt}"
            );
            if let Some(alert) = alerts.first() {
                assert!(alert.summary.contains(&format!("last {attempt} wake-up turns")));
                assert!(alert.summary.contains(error), "{}", alert.summary);
            }
            if attempt == 9 {
                state
                    .store
                    .dismiss_user_inbox_by_dedup_key(&ServerState::wake_failing_dedup_key(&bot), None)
                    .unwrap();
            }
            t = retry_at;
        }
        assert_eq!(
            delays,
            vec![30, 60, 120, 240, 480, 960, 1800, 1800, 1800, 1800, 1800, 1800]
        );

        // Recovery: the next turn finishes. Every event is handled, the backoff and the alert
        // are cleared.
        state.process_bot_inbox_wakeups(t);
        assert_eq!(take_queued(&state, &bot).len(), 1);
        state.settle_session_wakes_at(&bot.session_id, WakeSettle::Delivered { finished: true }, t);
        assert!(state.store.get_bot_wake_backoff(&bot.id).unwrap().is_none());
        assert!(state.store.list_unnotified_bot_inbox_messages(&bot.id).unwrap().is_empty());
        assert!(state.store.in_flight_bot_inbox_prompts(&bot.id).unwrap().is_empty());
        assert!(open_failing_alerts(&state, &bot).is_empty());
        // A later failure starts over at the first step.
        enqueue_failed_session(&state, &bot, "Later");
        state.process_bot_inbox_wakeups(t);
        assert_eq!(take_queued(&state, &bot).len(), 1);
        state.settle_session_wakes_at(&bot.session_id, WakeSettle::Failed("boom".into()), t);
        assert_eq!((backoff_until(&state, &bot) - t).num_seconds(), 30);
        // This new streak may alert again (at its 8th failure).
        for attempt in 2..=8u32 {
            t = backoff_until(&state, &bot);
            state.process_bot_inbox_wakeups(t);
            assert_eq!(take_queued(&state, &bot).len(), 1);
            state.settle_session_wakes_at(&bot.session_id, WakeSettle::Failed("boom".into()), t);
            assert_eq!(
                open_failing_alerts(&state, &bot).len(),
                usize::from(attempt == 8),
                "new streak, attempt {attempt}"
            );
        }

        state.graceful_shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Deleting a maintainer (with its space) removes its open "keeps failing" alert.
    /// (`delete_bot`, for legacy root-space bots, dismisses it in the same transaction.)
    #[tokio::test]
    async fn deleting_a_maintainer_removes_its_failing_alert() {
        let (state, bot, dir) = backoff_fixture("delete");
        enqueue_failed_session(&state, &bot, "A");
        let mut t = now_whole_second();
        for _ in 0..8 {
            state.process_bot_inbox_wakeups(t);
            assert_eq!(take_queued(&state, &bot).len(), 1);
            state.settle_session_wakes_at(&bot.session_id, WakeSettle::Failed("boom".into()), t);
            t = backoff_until(&state, &bot);
        }
        assert_eq!(open_failing_alerts(&state, &bot).len(), 1);
        state.active_runs.lock().unwrap().remove(&bot.session_id);
        state.store.delete_space(&bot.space_id).unwrap();
        assert!(
            state
                .store
                .list_user_inbox_items(None, None, None, Some(10_000))
                .unwrap()
                .iter()
                .all(|i| i.dedup_key.as_deref()
                    != Some(ServerState::wake_failing_dedup_key(&bot).as_str()))
        );

        state.graceful_shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A wake-up queued behind the failing turn doesn't run right after it: it's put back and,
    /// with events arriving during the backoff, goes out in ONE wake-up, each event listed once.
    #[tokio::test]
    async fn queued_and_new_events_coalesce_into_one_wake_after_the_backoff() {
        let (state, bot, dir) = backoff_fixture("coalesce");
        let t0 = now_whole_second();
        let a = enqueue_failed_session(&state, &bot, "A");
        state.process_bot_inbox_wakeups(t0);
        assert_eq!(take_queued(&state, &bot).len(), 1); // A's turn is running.
        let b = enqueue_failed_session(&state, &bot, "B");
        state.process_bot_inbox_wakeups(t0);
        assert_eq!(
            state.store.pending_message_ids(&bot.session_id).unwrap().len(),
            1,
            "B's wake-up queued behind the running turn"
        );
        state.settle_session_wakes_at(&bot.session_id, WakeSettle::Failed("boom".into()), t0);
        assert!(
            state.store.pending_message_ids(&bot.session_id).unwrap().is_empty(),
            "B's queued wake-up waits for the backoff"
        );
        let retry_at = backoff_until(&state, &bot);
        let c = enqueue_failed_session(&state, &bot, "C");
        for t in [t0, t0 + chrono::Duration::seconds(10), retry_at - chrono::Duration::seconds(1)] {
            state.process_bot_inbox_wakeups(t);
            assert!(take_queued(&state, &bot).is_empty(), "no wake-up at {t}");
        }
        state.process_bot_inbox_wakeups(retry_at);
        state.process_bot_inbox_wakeups(retry_at + chrono::Duration::seconds(5));
        let prompts = take_queued(&state, &bot);
        assert_eq!(prompts.len(), 1, "{prompts:?}");
        for id in [&a, &b, &c] {
            assert_eq!(prompts[0].matches(id.as_str()).count(), 1, "{id} once");
        }
        assert!(prompts[0].contains("Delivered again"));

        state.graceful_shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Communication events wake a busy maintainer right away even with an `urgent` threshold
    /// and a long digest, or none (pull-only), under a neutral header (#HorsieDev/260). Loop-guard
    /// alerts and other non-urgent events still wait, and a mute still holds.
    #[tokio::test]
    async fn communication_events_wake_immediately_under_a_neutral_header() {
        let (state, bot, dir) = backoff_fixture("comms");
        let t = now_whole_second();
        let enqueue = |event_type: &str, severity: InboxSeverity| {
            state
                .store
                .enqueue_bot_inbox_message(&bot.id, "test", event_type, severity, event_type, "", "{}")
                .unwrap()
                .expect("enqueued");
        };
        for digest_secs in [3600u64, 0] {
            state
                .store
                .update_bot_inbox_settings(&bot.id, Some(InboxSeverity::Urgent), Some(digest_secs), Some(Vec::new()), None)
                .unwrap();
            for (event_type, severity) in [
                ("space_message_loop_blocked", InboxSeverity::Warning),
                ("issue_moved", InboxSeverity::Info),
            ] {
                enqueue(event_type, severity);
                state.process_bot_inbox_wakeups(t);
                assert!(
                    take_queued(&state, &bot).is_empty(),
                    "{event_type} must wait (digest {digest_secs}s)"
                );
            }
            for event_type in [
                "space_message",
                "delegated_task",
                "delegation_finished",
                "delegation_failed",
                "escalation",
                "maintainer_report",
                "user_inbox_resolved",
            ] {
                enqueue(event_type, InboxSeverity::Info);
                state.process_bot_inbox_wakeups(t);
                let prompts = take_queued(&state, &bot);
                assert_eq!(prompts.len(), 1, "{event_type} (digest {digest_secs}s): {prompts:?}");
                assert!(prompts[0].starts_with("[Bot Inbox Wake-Up: "), "{}", prompts[0]);
                assert!(prompts[0].contains(&format!("[INFO][{event_type}]")), "{}", prompts[0]);
                state.settle_session_wakes_at(&bot.session_id, WakeSettle::Delivered { finished: true }, t);
            }
        }

        state
            .store
            .update_bot_inbox_settings(&bot.id, None, None, Some(vec!["space_message".into()]), None)
            .unwrap();
        enqueue("space_message", InboxSeverity::Info);
        state.process_bot_inbox_wakeups(t);
        assert!(take_queued(&state, &bot).is_empty(), "a muted space_message must not wake");

        state.graceful_shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A new server on the same data dir in the middle of a backoff keeps holding until it ends.
    #[tokio::test]
    async fn restart_mid_backoff_keeps_holding_until_it_ends() {
        let (state, bot, dir) = backoff_fixture("restart");
        let t0 = now_whole_second();
        let a = enqueue_failed_session(&state, &bot, "A");
        for _ in 0..3 {
            let t = state
                .store
                .get_bot_wake_backoff(&bot.id)
                .unwrap()
                .map_or(t0, |(_, at)| at);
            state.process_bot_inbox_wakeups(t);
            assert_eq!(take_queued(&state, &bot).len(), 1);
            state.settle_session_wakes_at(&bot.session_id, WakeSettle::Failed("boom".into()), t);
        }
        let retry_at = backoff_until(&state, &bot);
        let failed_at = retry_at - chrono::Duration::seconds(120);
        state.graceful_shutdown().await;
        drop(state);

        let state = backoff_state(&dir);
        mark_running(&state, &bot);
        assert_eq!(backoff_until(&state, &bot), retry_at);
        for t in [failed_at + chrono::Duration::seconds(1), retry_at - chrono::Duration::seconds(1)] {
            state.process_bot_inbox_wakeups(t);
            assert!(take_queued(&state, &bot).is_empty(), "no wake-up at {t}");
        }
        state.process_bot_inbox_wakeups(retry_at);
        let prompts = take_queued(&state, &bot);
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains(&a));
        // The step count survived too: the next failure waits 4 min.
        state.settle_session_wakes_at(&bot.session_id, WakeSettle::Failed("boom".into()), retry_at);
        assert_eq!((backoff_until(&state, &bot) - retry_at).num_seconds(), 240);

        state.graceful_shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A wake-up requeued by a user Stop (a queued prompt dropped, or a popped one that never
    /// ran) is not a failed turn: no backoff, and the next real failure is the first step.
    #[tokio::test]
    async fn stop_requeue_is_not_a_failed_turn() {
        let (state, bot, dir) = backoff_fixture("stop");
        let event = enqueue_failed_session(&state, &bot, "Stopped");
        let t = now_whole_second();
        for round in 0..6 {
            state.process_bot_inbox_wakeups(t);
            if round % 2 == 0 {
                // Stop while the wake-up is still queued behind the running turn.
                assert_eq!(state.requeue_queued_wakes(&bot.id, &bot.session_id), 1);
            } else {
                // Stop after the prompt was popped but before its turn ran.
                assert_eq!(take_queued(&state, &bot).len(), 1);
                state.settle_session_wakes_at(&bot.session_id, WakeSettle::Requeue, t);
            }
            assert!(take_queued(&state, &bot).is_empty());
            assert!(
                state.store.get_bot_wake_backoff(&bot.id).unwrap().is_none(),
                "no backoff after stop {round}"
            );
            assert_eq!(
                state.store.list_unnotified_bot_inbox_messages(&bot.id).unwrap().len(),
                1,
                "requeued after stop {round}"
            );
        }
        state.process_bot_inbox_wakeups(t);
        let prompts = take_queued(&state, &bot);
        assert!(prompts.len() == 1 && prompts[0].contains(&event));
        state.settle_session_wakes_at(&bot.session_id, WakeSettle::Failed("boom".into()), t);
        assert_eq!((backoff_until(&state, &bot) - t).num_seconds(), 30);

        state.graceful_shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Picks the Comms reply for a maintainer turn: the last assistant message with visible text or
/// attachments supplies the id and body, and the attachments of *every* assistant step in the
/// turn are carried along (deduplicated by id, in order). A multi-tool turn that produced an
/// image in an early step and wrote its summary in a later one would otherwise lose the image.
fn maintainer_reply_for_comms(
    turn_messages: &[Message],
) -> Option<(&Message, String, Vec<horsie_extensions::CommsAttachmentRecord>)> {
    let mut attachments: Vec<horsie_extensions::CommsAttachmentRecord> = Vec::new();
    let mut seen = HashSet::new();
    let mut reply: Option<(&Message, String)> = None;
    for m in turn_messages.iter().filter(|m| m.role == Role::Assistant) {
        let text = horsie_extensions::extract_visible_text(m);
        let atts = horsie_extensions::extract_comms_attachments(m);
        let has_atts = !atts.is_empty();
        for att in atts {
            if seen.insert(att.id.clone()) {
                attachments.push(att);
            }
        }
        if !horsie_extensions::is_silent_assistant_reply(&text) || has_atts {
            reply = Some((m, text));
        }
    }
    let (msg, body) = reply?;
    Some((msg, body, attachments))
}

#[cfg(test)]
mod maintainer_reply_comms_tests {
    use super::*;
    use horsie_core::{ImageAttachment, ToolCall};

    fn image(id: &str) -> ContentBlock {
        ContentBlock::Image(ImageAttachment {
            id: id.into(),
            media_type: "image/png".into(),
            data_base64: "aGk=".into(),
            filename: Some(format!("{id}.png")),
            source_path: None,
        })
    }

    fn text(t: &str) -> ContentBlock {
        ContentBlock::Text { text: t.into() }
    }

    // A-8: a multi-tool turn keeps attachments produced by earlier assistant steps.
    #[test]
    fn multi_step_turn_keeps_attachments_from_earlier_steps() {
        let step1 = Message::new(
            Role::Assistant,
            vec![
                image("chart-1"),
                ContentBlock::ToolCall(ToolCall {
                    id: "t1".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({}),
                    provider_meta: Default::default(),
                }),
            ],
        );
        let tool = Message::new(Role::Tool, vec![image("tool-only")]);
        let step2 = Message::new(Role::Assistant, vec![image("chart-2"), image("chart-1")]);
        let summary = Message::new(Role::Assistant, vec![text("Here are both charts.")]);
        let turn = vec![step1, tool, step2, summary.clone()];

        let (msg, body, atts) = maintainer_reply_for_comms(&turn).expect("reply");
        assert_eq!(msg.id, summary.id);
        assert_eq!(body, "Here are both charts.");
        let ids: Vec<_> = atts.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["chart-1", "chart-2"], "deduped, ordered, tool results excluded");
    }

    #[test]
    fn silent_turn_without_attachments_has_no_reply() {
        let turn = vec![Message::new(Role::Assistant, vec![text("")])];
        assert!(maintainer_reply_for_comms(&turn).is_none());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pi_mid_turn_user_message_invokes_notify_steer_and_reports_steered() {
        use horsie_core::AgentRuntime;
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ti-runtime-pi-steer-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let steer_log = dir.join("steer.jsonl");
        let mock_bin = dir.join("mock-pi-runtime-steer.sh");
        let script = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"get_state"'*)
      printf '%s\n' '{{"id":"ti-get-state","type":"response","command":"get_state","success":true,"data":{{"sessionFile":"/tmp/pi-rt-steer.jsonl","sessionId":"pi-rt-steer-1"}}}}'
      ;;
    *'"type":"prompt"'*)
      printf '%s\n' '{{"id":"ti-prompt-1","type":"response","command":"prompt","success":true,"data":{{"disposition":"started"}}}}'
      printf '%s\n' '{{"type":"agent_start"}}'
      printf '%s\n' '{{"type":"turn_start"}}'
      printf '%s\n' '{{"type":"message_start","message":{{"role":"assistant","content":[],"stopReason":"pending"}}}}'
      printf '%s\n' '{{"type":"tool_execution_start","toolCallId":"call_rt_1","toolName":"bash","args":{{"command":"sleep 5"}}}}'
      printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"toolCall","id":"call_rt_1","name":"bash","arguments":{{"command":"sleep 5"}}}}],"stopReason":"toolUse"}}}}'
      while IFS= read -r steer_line; do
        case "$steer_line" in
          *'"type":"prompt"'*'"streamingBehavior":"steer"'*|*'"streamingBehavior":"steer"'*'"type":"prompt"'*)
            printf '%s\n' "$steer_line" >> "{steer_log}"
            printf '%s\n' '{{"id":"ti-steer-2","type":"response","command":"prompt","success":true,"data":{{"disposition":"queued"}}}}'
            printf '%s\n' '{{"type":"tool_execution_end","toolCallId":"call_rt_1","toolName":"bash","result":{{"content":[{{"type":"text","text":"done"}}]}},"isError":false}}'
            printf '%s\n' '{{"type":"message_start","message":{{"role":"assistant","content":[],"stopReason":"pending"}}}}'
            printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Steered!"}}],"stopReason":"stop"}}}}'
            printf '%s\n' '{{"type":"agent_end","messages":[],"willRetry":false}}'
            printf '%s\n' '{{"type":"agent_settled","aborted":false}}'
            break
            ;;
        esac
      done
      ;;
  esac
done
"#,
            steer_log = steer_log.display()
        );
        std::fs::write(&mock_bin, script).unwrap();
        std::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let handle = crate::start_server(crate::ServerConfig::local_ephemeral(
            dir.clone(),
            Some("pi-steer-token".into()),
        ))
        .await
        .expect("start server");
        let state = handle.state.clone();

        // Point Pi external agent config at our mock script and disable the MCP ready wait
        // (mock script doesn't connect to the MCP bridge).
        state.pi.set_mcp_ready_timeout(Duration::from_millis(50));
        state
            .settings
            .update(|s| {
                s.external_agents.pi.enabled = true;
                s.external_agents.pi.binary_path = mock_bin.to_string_lossy().to_string();
            })
            .expect("update pi settings");

        let space = state.store.create_space("PiSteerSpace").unwrap();
        let sess = state
            .store
            .create_session_with_target(
                &space.id,
                Some("Pi Steer Test".to_string()),
                AgentTarget::Pi { model: None },
            )
            .expect("create pi session");

        let mut events = state.pi.event_sender().subscribe();

        // Start turn 1.
        let (_id1, queued1, delivery1) = state
            .send_or_queue_content_message_with_delivery(
                &sess.id,
                vec![ContentBlock::Text {
                    text: "Run slow tool".to_string(),
                }],
                None,
                false,
                None,
            )
            .expect("dispatch initial message");
        assert!(!queued1);
        assert_eq!(delivery1, MessageDeliveryMode::Started);

        // Wait until the mock Pi tool call is in flight.
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(AgentEvent::ToolCallStarted { session_id, call }) = events.recv().await
                    && session_id == sess.id
                    && call.id == "call_rt_1"
                {
                    break;
                }
            }
        })
        .await
        .expect("timed out waiting for ToolCallStarted");

        // Send a second user message while the tool is still executing.
        let (_id2, queued2, delivery2) = state
            .send_or_queue_content_message_with_delivery(
                &sess.id,
                vec![ContentBlock::Text {
                    text: "Instant steer via ServerState".to_string(),
                }],
                None,
                false,
                None,
            )
            .expect("dispatch mid-turn steer message");
        assert!(queued2);
        assert_eq!(delivery2, MessageDeliveryMode::Steered);

        // Turn must complete promptly (mock Pi only emits tool_execution_end after receiving
        // the instant RPC `steer` command).
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(AgentEvent::TurnEnd {
                    session_id,
                    stop_reason,
                }) = events.recv().await
                    && session_id == sess.id
                {
                    assert_eq!(stop_reason, StopReason::EndTurn);
                    break;
                }
            }
        })
        .await
        .expect("timed out waiting for TurnEnd after mid-turn steer");

        let steer_raw = std::fs::read_to_string(&steer_log).expect("steer log written");
        let steer_json: serde_json::Value =
            serde_json::from_str(steer_raw.trim()).expect("valid steer json");
        assert_eq!(steer_json["type"], "prompt");
        assert_eq!(steer_json["streamingBehavior"], "steer");
        assert_eq!(steer_json["message"], "Instant steer via ServerState");

        let _ = handle.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
