use crate::types::{
    Message, QuestionAnswer, QuestionRequest, SessionId, StopReason, ToolCall, ToolResult,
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
