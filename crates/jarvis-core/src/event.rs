use crate::types::{
    Message, QuestionAnswer, QuestionRequest, SessionId, StopReason, ToolCall, ToolCallId,
    ToolResult,
};

#[derive(Debug, Clone)]
pub enum AgentEvent {
    TurnStart {
        session_id: SessionId,
    },
    MessageAdded {
        session_id: SessionId,
        message: Message,
    },
    ThinkingDelta {
        session_id: SessionId,
        delta: String,
    },
    TextDelta {
        session_id: SessionId,
        delta: String,
    },
    ToolCallStarted {
        session_id: SessionId,
        call: ToolCall,
    },
    ToolCallFinished {
        session_id: SessionId,
        result: ToolResult,
    },
    SubagentStarted {
        session_id: SessionId,
        subagent_id: String,
        tool_call_id: ToolCallId,
        task: String,
        used: usize,
        limit: usize,
    },
    SubagentFinished {
        session_id: SessionId,
        subagent_id: String,
        tool_call_id: ToolCallId,
        stop_reason: StopReason,
        used: usize,
        limit: usize,
    },
    QuestionAsked {
        request: QuestionRequest,
    },
    QuestionAnswered {
        session_id: SessionId,
        answer: QuestionAnswer,
    },
    Interrupted {
        session_id: SessionId,
    },
    TurnEnd {
        session_id: SessionId,
        stop_reason: StopReason,
    },
    Error {
        session_id: SessionId,
        message: String,
    },
}
