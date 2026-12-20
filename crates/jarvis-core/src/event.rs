use crate::types::{
    ApprovalDecision, ApprovalRequest, Message, PolicyDecisionSource, PolicyVerdict,
    QuestionAnswer, QuestionRequest, SessionId, StopReason, ToolCall, ToolCallId, ToolResult,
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
        title: String,
        summary: String,
        stop_reason: StopReason,
        steps: usize,
        used: usize,
        limit: usize,
        is_async: bool,
    },
    QuestionAsked {
        request: QuestionRequest,
    },
    QuestionAnswered {
        session_id: SessionId,
        answer: QuestionAnswer,
    },
    ApprovalRequested {
        request: ApprovalRequest,
    },
    ApprovalResolved {
        session_id: SessionId,
        approval_id: String,
        decision: ApprovalDecision,
    },
    ToolPolicyEvaluated {
        session_id: SessionId,
        tool_call_id: ToolCallId,
        tool_name: String,
        source: PolicyDecisionSource,
        verdict: PolicyVerdict,
        reason: String,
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
