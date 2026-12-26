use thiserror::Error;

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("provider not found: {0}")]
    ProviderNotFound(String),

    #[error("tool not found: {0}")]
    ToolNotFound(String),

    #[error("provider error: {0}")]
    Provider(String),

    #[error("tool execution error ({tool}): {message}")]
    ToolExecution { tool: String, message: String },

    #[error("blocked by hook: {0}")]
    HookBlocked(String),

    #[error("Subagent limit reached: this session has already used {used} of {limit} allowed subagents.")]
    SubagentLimitReached { used: usize, limit: usize },

    #[error("session interrupted")]
    Interrupted,

    /// The runtime had nothing to do (e.g. an empty wake-up turn whose CLI never woke); no
    /// `TurnStart` / `TurnEnd` was emitted and no outcome should be recorded.
    #[error("no turn ran")]
    NoTurn,

    #[error("storage error: {0}")]
    Storage(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, AgentError>;
