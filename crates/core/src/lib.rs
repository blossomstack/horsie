pub mod agent;
pub mod approval;
pub mod attachment;
pub mod classifier;
pub mod deep_link;
pub mod error;
pub mod event;
pub mod extension;
pub mod git_bash;
pub mod metrics;
pub mod native_path;
pub mod paths;
pub mod policy;
pub mod provider;
pub mod prompt;
pub mod question;
pub mod runtime;
pub mod subagent;
pub mod title;
pub mod tool;
pub mod types;
#[doc(hidden)]
pub mod windows_path_spellings;

pub use agent::{
    Agent, AgentRunConfig, ConfirmationBypassDecision, ConfirmationBypassResolver,
    DEFAULT_MAX_STEPS, DEFAULT_SYSTEM_PROMPT, PendingMessagesDrainer, PolicyDenials,
    SpacePolicyResolver,
};
pub use approval::ApprovalBroker;
pub use attachment::{
    AttachmentOwner, AttachmentRef, RasterImageMime, is_raster_image_mime,
    sanitize_attachment_filename,
};
pub use classifier::{ClassifierResult, evaluate_with_classifier};
pub use deep_link::{
    HORSIE_LINK_SCHEME, HorsieLink, IssueRef, LEGACY_TI_LINK_SCHEME, TI_LINK_SCHEME, TiLink,
    TiLinkError,
};
pub use error::{AgentError, Result};
pub use event::AgentEvent;
pub use extension::{Extension, ExtensionContext, ExtensionHost, Hook, HookAction};
pub use metrics::{
    ActivityEvent, ActivityKind, MetricsQuery, MetricsStore, MetricsSummary, MetricsTimeRange,
    ModelUsageBreakdown, SourceUsageBreakdown, SpaceUsageBreakdown, UsageEvent,
    format_duration_secs,
};
pub use paths::{
    CliOverrides, DATA_DIR_ENV, DB_FILENAME, DEFAULT_WINDOW_TITLE, INSTANCE_LOCK_FILENAME,
    InstanceConfig, InstanceLock, InstancePidGuard, LEGACY_DATA_DIR_ENV, SHOW_REQUEST_FILENAME,
    TRAY_COMMAND_REQUEST_FILENAME, request_show, take_show_request, take_tray_command_request, LEGACY_DB_FILENAME, LEGACY_WINDOW_TITLE_ENV,
    PID_FILENAME, SHUTDOWN_REQUEST_FILENAME, WINDOW_TITLE_ENV, clear_graceful_shutdown_request,
    data_dir, expand_and_normalize_path, has_graceful_shutdown_request, parse_cli_overrides,
    pid_file_path, read_pid_file, remove_pid_file, resolve_data_dir, resolve_data_dir_with,
    resolve_db_path, resolve_instance_config, resolve_instance_config_with, resolve_window_title,
    resolve_window_title_with, set_data_dir, shutdown_request_path, write_pid_file,
};
pub use policy::{
    AccessMode, MCP_TOOL_PREFIX, PathRef, PathScope, RuleOutcome, SpacePolicyContext, WordExpr,
    evaluate_deterministic, evaluate_deterministic_with_context, is_mcp_tool_name,
};
pub use provider::{
    ModelCapabilities, ModelEventStream, ModelInfo, ModelProvider, ModelRequest, ModelStreamEvent,
    ProviderRegistry,
};
pub use question::{QuestionBroker, UNATTENDED_QUESTION_REFUSAL};
pub use runtime::{
    AgentRuntime, NativeAgentRuntime, RuntimeCapabilities, RuntimeInfo, RuntimeProbeInfo,
    RuntimeRegistry,
};
pub use subagent::{
    DEFAULT_MAX_SUBAGENTS_PER_SESSION, DEFAULT_SUBAGENT_MAX_STEPS, DEFAULT_SUBAGENT_SYSTEM_PROMPT,
    SUBAGENT_TOOL_NAME, SubagentExecutor, SubagentOutcome, SubagentProfile,
    SubagentProfileResolver, SubagentRecord, SubagentRequest, SubagentSpawned, SubagentStatus,
    SubagentTracker,
};
pub use title::{TitleKind, generate_title, sanitize_generated_title};
pub use tool::{SessionToolProvider, Tool, ToolContext, ToolDefinition, ToolRegistry, ToolRisk};
pub use types::{
    AGY_STANDARD_MODELS, AgentTarget, ApprovalDecision, ApprovalRequest, BUILTIN_HORSIE_BOT_ID,
    BUILTIN_HORSIE_SESSION_ID, BUILTIN_TI_BOT_ID, BUILTIN_TI_SESSION_ID, BotInboxSettings,
    BotMeta, BotWorkingHours, CallerScope, ClassifierConfig, ContentBlock, ExternalAgentConfig,
    ExternalAgentsConfig, FileAttachment, ImageAttachment, InboxMessage, InboxSeverity,
    IssueComment, IssueFilter, IssueLabel, IssueMeta, IssueSessionLink, IssueStatus,
    LEGACY_ROOT_SPACE_ID, LEGACY_ROOT_SPACE_NAME, LEGACY_TI_BOT_ID, LEGACY_TI_SESSION_ID,
    LabelMatch, MAX_ISSUE_LABEL_NAME_CHARS, MAX_SPACE_TAGS, MAX_SPACE_TAG_CHARS,
    MESSAGE_ORIGIN_BOT_DELEGATED, MESSAGE_ORIGIN_COMPACTION, MESSAGE_ORIGIN_HUMAN,
    MESSAGE_ORIGIN_SYSTEM_INBOX, Message, MessageId, ParentSessionRole, PermissionMode,
    PluginProfileOwner, PolicyDecisionSource, PolicyVerdict, QuestionAnswer, QuestionOption,
    QuestionRequest, ROOT_SPACE_ID, ROOT_SPACE_NAME, RUNTIME_AGY, RUNTIME_CLAUDE_CODE,
    RUNTIME_NATIVE, RUNTIME_PI, Role, SessionEntry, SessionId, SessionIdentity, SessionMeta,
    SessionRole, SpaceMeta, StopReason, ThinkingLevel, TitleModelConfig, ToolCall, ToolCallId,
    ToolResult, Usage, WorkingHoursTransition, canonical_session_id, canonical_space_id,
    default_issue_label_color, evaluate_working_hours_transition, guess_media_type,
    is_builtin_root_bot_id, is_builtin_root_session_id, is_image_path, is_in_working_hours,
    is_in_working_hours_at, is_root_space_id, new_id, normalize_issue_label_color,
    normalize_issue_label_name, normalize_space_tags, parse_hhmm,
};
