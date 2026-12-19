pub mod agent;
pub mod approval;
pub mod classifier;
pub mod error;
pub mod event;
pub mod extension;
pub mod paths;
pub mod policy;
pub mod provider;
pub mod question;
pub mod subagent;
pub mod title;
pub mod tool;
pub mod types;

pub use agent::{Agent, AgentRunConfig, DEFAULT_SYSTEM_PROMPT, SpacePolicyResolver};
pub use approval::ApprovalBroker;
pub use classifier::{ClassifierResult, evaluate_with_classifier};
pub use error::{AgentError, Result};
pub use event::AgentEvent;
pub use extension::{Extension, ExtensionContext, ExtensionHost, Hook, HookAction};
pub use paths::{
    CliOverrides, DATA_DIR_ENV, DEFAULT_WINDOW_TITLE, InstanceConfig, WINDOW_TITLE_ENV, data_dir,
    expand_and_normalize_path, parse_cli_overrides, resolve_data_dir, resolve_data_dir_with,
    resolve_instance_config, resolve_instance_config_with, resolve_window_title,
    resolve_window_title_with, set_data_dir,
};
pub use policy::{
    COMPUTER_CONTROL_TOOL_NAME, RuleOutcome, SpacePolicyContext, evaluate_deterministic,
    evaluate_deterministic_with_context, is_computer_control_read_only_action,
};
pub use provider::{
    ModelCapabilities, ModelEventStream, ModelInfo, ModelProvider, ModelRequest, ModelStreamEvent,
    ProviderRegistry,
};
pub use question::QuestionBroker;
pub use subagent::{
    DEFAULT_MAX_SUBAGENTS_PER_SESSION, DEFAULT_SUBAGENT_MAX_STEPS, DEFAULT_SUBAGENT_SYSTEM_PROMPT,
    SUBAGENT_TOOL_NAME, SubagentExecutor, SubagentOutcome, SubagentRequest, SubagentTracker,
};
pub use title::{TitleKind, generate_title, sanitize_generated_title};
pub use tool::{Tool, ToolContext, ToolDefinition, ToolRegistry, ToolRisk};
pub use types::{
    ApprovalDecision, ApprovalRequest, BotInboxSettings, BotMeta, ClassifierConfig, ContentBlock,
    FileAttachment, ImageAttachment, InboxMessage, InboxSeverity, IssueMeta, IssueStatus, Message,
    MessageId, PermissionMode, PolicyDecisionSource, PolicyVerdict, ProjectMeta, QuestionAnswer,
    QuestionOption, QuestionRequest, Role, SessionEntry, SessionId, SessionMeta, SpaceMeta,
    StopReason, ThinkingLevel, ToolCall, ToolCallId, ToolResult, Usage, guess_media_type,
    is_image_path, new_id,
};
