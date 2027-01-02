use crate::settings::ServerSettings;
use crate::ti_tools::SessionStatusSnapshot;
use horsie_api::{bots, common, events, issues, pages, sessions, settings, spaces, user_inbox};
use horsie_core::{
    AgentEvent, AgentTarget, ApprovalBroker, ApprovalDecision, ApprovalRequest, BotInboxSettings,
    BotMeta, BotWorkingHours, ClassifierConfig, ContentBlock, ExternalAgentConfig,
    ExternalAgentsConfig, FileAttachment, ImageAttachment, InboxMessage, InboxSeverity,
    IssueComment, IssueMeta, IssueSessionLink, IssueStatus, Message, MetricsSummary, ModelInfo,
    ModelUsageBreakdown, PermissionMode, PolicyDecisionSource, PolicyVerdict, QuestionAnswer,
    QuestionBroker, QuestionOption, QuestionRequest, Role, SessionMeta, SourceUsageBreakdown,
    SpaceMeta, SpaceUsageBreakdown, StopReason, ThinkingLevel, TitleModelConfig, ToolCall,
    ToolResult, Usage,
};
use horsie_extensions::{
    CalloutTone, ChoiceKind, ChoiceOption, DiscoveredPlugin, McpServerSnapshot, McpServerStatus,
    MetricItem, PageBlock, PageBlockResponse, PageRecord, PageSection, PageStatus, PageSummary,
    ScheduleKind, ScheduledTask, UserInboxAnswer, UserInboxAnswerInput, UserInboxItemRecord,
    UserInboxItemType, UserInboxKind, UserInboxQuestion, UserInboxStatus, UserInboxUrgency,
};

pub fn to_api_thinking_level(v: ThinkingLevel) -> common::ThinkingLevel {
    match v {
        ThinkingLevel::Off => common::ThinkingLevel::Off,
        ThinkingLevel::Low => common::ThinkingLevel::Low,
        ThinkingLevel::Medium => common::ThinkingLevel::Medium,
        ThinkingLevel::High => common::ThinkingLevel::High,
    }
}

pub fn from_api_thinking_level(v: common::ThinkingLevel) -> ThinkingLevel {
    match v {
        common::ThinkingLevel::Off => ThinkingLevel::Off,
        common::ThinkingLevel::Low => ThinkingLevel::Low,
        common::ThinkingLevel::Medium => ThinkingLevel::Medium,
        common::ThinkingLevel::High => ThinkingLevel::High,
    }
}

pub fn to_api_page_status(v: PageStatus) -> pages::PageStatus {
    match v {
        PageStatus::Open => pages::PageStatus::Open,
        PageStatus::Submitted => pages::PageStatus::Submitted,
        PageStatus::Archived => pages::PageStatus::Archived,
    }
}

pub fn to_api_user_inbox_kind(v: UserInboxKind) -> user_inbox::UserInboxKind {
    match v {
        UserInboxKind::Decision => user_inbox::UserInboxKind::Decision,
        UserInboxKind::Approval => user_inbox::UserInboxKind::Approval,
        UserInboxKind::Credentials => user_inbox::UserInboxKind::Credentials,
        UserInboxKind::Review => user_inbox::UserInboxKind::Review,
        UserInboxKind::Action => user_inbox::UserInboxKind::Action,
    }
}

pub fn to_api_user_inbox_urgency(v: UserInboxUrgency) -> user_inbox::UserInboxUrgency {
    match v {
        UserInboxUrgency::Low => user_inbox::UserInboxUrgency::Low,
        UserInboxUrgency::Normal => user_inbox::UserInboxUrgency::Normal,
        UserInboxUrgency::High => user_inbox::UserInboxUrgency::High,
        UserInboxUrgency::Urgent => user_inbox::UserInboxUrgency::Urgent,
    }
}

pub fn to_api_user_inbox_status(v: UserInboxStatus) -> user_inbox::UserInboxStatus {
    match v {
        UserInboxStatus::Open => user_inbox::UserInboxStatus::Open,
        UserInboxStatus::Done => user_inbox::UserInboxStatus::Done,
        UserInboxStatus::Dismissed => user_inbox::UserInboxStatus::Dismissed,
    }
}

/// Default approval expiration window (matches `ClaudeCodePreToolUseGate`'s 570s timeout).
pub const APPROVAL_EXPIRY_SECS: i64 = 570;

pub fn to_api_user_inbox_item_type(v: UserInboxItemType) -> user_inbox::UserInboxItemType {
    match v {
        UserInboxItemType::Fyi => user_inbox::UserInboxItemType::Fyi,
        UserInboxItemType::Question => user_inbox::UserInboxItemType::Question,
    }
}

pub fn to_api_user_inbox_question(v: &UserInboxQuestion) -> user_inbox::UserInboxQuestion {
    user_inbox::UserInboxQuestion::new(
        v.id.clone(),
        v.prompt.clone(),
        v.options
            .iter()
            .map(|o| {
                user_inbox::UserInboxQuestionOption::new(
                    o.id.clone(),
                    o.label.clone(),
                    o.description.clone(),
                )
            })
            .collect(),
        v.multi,
        v.allow_other,
        (!v.default.is_empty()).then(|| v.default.clone()),
    )
}

pub fn to_api_user_inbox_answer(v: &UserInboxAnswer) -> user_inbox::UserInboxAnswer {
    user_inbox::UserInboxAnswer::new(
        v.question_id.clone(),
        v.option_ids.clone(),
        v.option_labels.clone(),
        v.other_text.clone(),
        (!v.answered_at.is_empty()).then(|| v.answered_at.clone()),
    )
}

pub fn from_api_user_inbox_answer_input(
    v: user_inbox::UserInboxAnswerInput,
) -> UserInboxAnswerInput {
    UserInboxAnswerInput {
        question_id: v.question_id,
        option_ids: v.option_ids,
        other_text: v.other_text,
    }
}

/// Fills the additive v2 fields (`itemType`, `questions`, `answers`, `legacy`).
fn with_user_inbox_v2_fields(
    mut item: user_inbox::UserInboxItem,
    v: &UserInboxItemRecord,
) -> user_inbox::UserInboxItem {
    item.item_type = Some(to_api_user_inbox_item_type(v.item_type));
    item.questions = Some(v.questions.iter().map(to_api_user_inbox_question).collect());
    item.answers = Some(v.answers.iter().map(to_api_user_inbox_answer).collect());
    item.legacy = v.legacy.then_some(true);
    item
}

pub fn to_api_user_inbox_item(v: &UserInboxItemRecord) -> user_inbox::UserInboxItem {
    let item = user_inbox::UserInboxItem::new(
        v.id.clone(),
        v.space_id.clone(),
        v.space_name.clone(),
        v.space_icon.clone(),
        v.bot_id.clone(),
        v.session_id.clone(),
        v.title.clone(),
        v.summary.clone(),
        to_api_user_inbox_kind(v.kind),
        to_api_user_inbox_urgency(v.urgency),
        to_api_user_inbox_status(v.status),
        v.link.clone(),
        v.resolution_note.clone(),
        v.dedup_key.clone(),
        v.created_at.clone(),
        v.updated_at.clone(),
        v.resolved_at.clone(),
        v.avatar_url.clone(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    );
    with_user_inbox_v2_fields(item, v)
}

pub fn to_api_user_inbox_item_hydrated(
    v: &UserInboxItemRecord,
    approval_broker: &ApprovalBroker,
    question_broker: &QuestionBroker,
) -> user_inbox::UserInboxItem {
    let mut pending_approval = None;
    let mut pending_question = None;
    let mut expires_at = None;

    if v.status == UserInboxStatus::Open {
        if let Some(ref key) = v.dedup_key {
            if let Some(approval_id) = key.strip_prefix("approval:") {
                pending_approval = approval_broker
                    .get_pending_by_id(approval_id)
                    .as_ref()
                    .map(to_api_approval_request);
                if let Ok(created) = chrono::DateTime::parse_from_rfc3339(&v.created_at) {
                    let expiry = created.with_timezone(&chrono::Utc)
                        + chrono::Duration::seconds(APPROVAL_EXPIRY_SECS);
                    expires_at = Some(expiry.to_rfc3339());
                }
            } else if let Some(question_id) = key.strip_prefix("question:") {
                pending_question = question_broker
                    .get_pending_by_id(question_id)
                    .as_ref()
                    .map(to_api_question_request);
            }
        }
    }

    let item = user_inbox::UserInboxItem::new(
        v.id.clone(),
        v.space_id.clone(),
        v.space_name.clone(),
        v.space_icon.clone(),
        v.bot_id.clone(),
        v.session_id.clone(),
        v.title.clone(),
        v.summary.clone(),
        to_api_user_inbox_kind(v.kind),
        to_api_user_inbox_urgency(v.urgency),
        to_api_user_inbox_status(v.status),
        v.link.clone(),
        v.resolution_note.clone(),
        v.dedup_key.clone(),
        v.created_at.clone(),
        v.updated_at.clone(),
        v.resolved_at.clone(),
        v.avatar_url.clone(),
        pending_approval,
        pending_question,
        expires_at,
        None,
        None,
        None,
        None,
    );
    with_user_inbox_v2_fields(item, v)
}

pub fn to_api_callout_tone(v: CalloutTone) -> pages::CalloutTone {
    match v {
        CalloutTone::Info => pages::CalloutTone::Info,
        CalloutTone::Tip => pages::CalloutTone::Tip,
        CalloutTone::Warning => pages::CalloutTone::Warning,
    }
}

pub fn to_api_choice_kind(v: ChoiceKind) -> pages::ChoiceKind {
    match v {
        ChoiceKind::Single => pages::ChoiceKind::Single,
        ChoiceKind::Multi => pages::ChoiceKind::Multi,
        ChoiceKind::Confirm => pages::ChoiceKind::Confirm,
        ChoiceKind::Text => pages::ChoiceKind::Text,
    }
}

pub fn to_api_metric_item(v: &MetricItem) -> pages::MetricItem {
    pages::MetricItem::new(v.label.clone(), v.value.clone(), v.caption.clone())
}

pub fn to_api_choice_option(v: &ChoiceOption) -> pages::ChoiceOption {
    pages::ChoiceOption::new(
        v.id.clone(),
        v.label.clone(),
        v.description.clone(),
        v.default,
    )
}

pub fn to_api_page_block(v: &PageBlock) -> pages::PageBlock {
    match v {
        PageBlock::Markdown { id, content } => {
            pages::PageBlock::Markdown(pages::MarkdownBlock::new(id.clone(), content.clone()))
        }
        PageBlock::Callout {
            id,
            tone,
            title,
            content,
        } => pages::PageBlock::Callout(pages::CalloutBlock::new(
            id.clone(),
            to_api_callout_tone(*tone),
            title.clone(),
            content.clone(),
        )),
        PageBlock::Metrics { id, items } => pages::PageBlock::Metrics(pages::MetricsBlock::new(
            id.clone(),
            items.iter().map(to_api_metric_item).collect(),
        )),
        PageBlock::Choice {
            id,
            title,
            description,
            kind,
            options,
            allow_note,
            required,
        } => pages::PageBlock::Choice(pages::ChoiceBlock::new(
            id.clone(),
            title.clone(),
            description.clone(),
            to_api_choice_kind(*kind),
            options.iter().map(to_api_choice_option).collect(),
            *allow_note,
            *required,
        )),
        PageBlock::Image {
            id,
            asset_url,
            mime_type,
            caption,
            alt,
        } => pages::PageBlock::Image(pages::ImageBlock::new(
            id.clone(),
            asset_url.clone(),
            mime_type.clone(),
            caption.clone(),
            alt.clone(),
        )),
    }
}

pub fn to_api_page_section(v: &PageSection) -> pages::PageSection {
    pages::PageSection::new(
        v.id.clone(),
        v.title.clone(),
        v.blocks.iter().map(to_api_page_block).collect(),
    )
}

pub fn to_api_page_block_response(v: &PageBlockResponse) -> pages::PageBlockResponse {
    pages::PageBlockResponse::new(
        v.selected.clone(),
        v.confirmed,
        v.text.clone(),
        v.note.clone(),
        (!v.updated_at.is_empty()).then(|| v.updated_at.clone()),
    )
}

pub fn from_api_page_responses(
    entries: Vec<pages::PageResponseEntry>,
) -> std::collections::BTreeMap<String, PageBlockResponse> {
    entries
        .into_iter()
        .map(|entry| {
            let r = entry.response;
            (
                entry.block_id,
                PageBlockResponse {
                    selected: r.selected,
                    confirmed: r.confirmed,
                    text: r.text,
                    note: r.note,
                    updated_at: r.updated_at.unwrap_or_default(),
                },
            )
        })
        .collect()
}

pub fn to_api_page(v: &PageRecord) -> pages::Page {
    pages::Page::new(
        v.id.clone(),
        v.space_id.clone(),
        v.session_id.clone(),
        v.title.clone(),
        v.summary.clone(),
        to_api_page_status(v.status),
        v.version,
        v.sections.iter().map(to_api_page_section).collect(),
        v.responses
            .iter()
            .map(|(block_id, resp)| {
                pages::PageResponseEntry::new(block_id.clone(), to_api_page_block_response(resp))
            })
            .collect(),
        v.submitted_at.clone(),
        v.created_at.clone(),
        v.updated_at.clone(),
    )
}

pub fn to_api_page_summary(v: &PageSummary) -> pages::PageSummary {
    pages::PageSummary::new(
        v.id.clone(),
        v.space_id.clone(),
        v.session_id.clone(),
        v.title.clone(),
        v.summary.clone(),
        to_api_page_status(v.status),
        v.version,
        v.section_count as u64,
        v.choice_count as u64,
        v.answered_count as u64,
        v.submitted_at.clone(),
        v.created_at.clone(),
        v.updated_at.clone(),
    )
}

pub fn to_api_permission_mode(v: PermissionMode) -> common::PermissionMode {
    match v {
        PermissionMode::Ask => common::PermissionMode::Ask,
        PermissionMode::Auto => common::PermissionMode::Auto,
        PermissionMode::Plan => common::PermissionMode::Plan,
        PermissionMode::FullAuto => common::PermissionMode::FullAuto,
    }
}

pub fn from_api_permission_mode(v: common::PermissionMode) -> PermissionMode {
    match v {
        common::PermissionMode::Ask => PermissionMode::Ask,
        common::PermissionMode::Auto => PermissionMode::Auto,
        common::PermissionMode::Plan => PermissionMode::Plan,
        common::PermissionMode::FullAuto => PermissionMode::FullAuto,
    }
}

pub fn to_api_policy_source(v: PolicyDecisionSource) -> common::PolicyDecisionSource {
    match v {
        PolicyDecisionSource::Rule => common::PolicyDecisionSource::Rule,
        PolicyDecisionSource::Classifier => common::PolicyDecisionSource::Classifier,
        PolicyDecisionSource::User => common::PolicyDecisionSource::User,
        PolicyDecisionSource::CircuitBreaker => common::PolicyDecisionSource::CircuitBreaker,
    }
}

pub fn to_api_policy_verdict(v: PolicyVerdict) -> common::PolicyVerdict {
    match v {
        PolicyVerdict::Allow => common::PolicyVerdict::Allow,
        PolicyVerdict::AskUser => common::PolicyVerdict::AskUser,
        PolicyVerdict::Deny => common::PolicyVerdict::Deny,
    }
}

pub fn to_api_role(v: Role) -> common::Role {
    match v {
        Role::System => common::Role::System,
        Role::User => common::Role::User,
        Role::Assistant => common::Role::Assistant,
        Role::Tool => common::Role::Tool,
    }
}

pub fn to_api_stop_reason(v: &StopReason) -> common::StopReason {
    match v {
        StopReason::EndTurn => common::StopReason::EndTurn,
        StopReason::ToolUse => common::StopReason::ToolUse,
        StopReason::MaxTokens => common::StopReason::MaxTokens,
        StopReason::Interrupted => common::StopReason::Interrupted,
        StopReason::Error => common::StopReason::Error,
        StopReason::Other(s) => common::StopReason::Other(s.clone()),
    }
}

pub fn to_api_usage(v: &Usage) -> common::Usage {
    common::Usage::new(
        v.input_tokens,
        v.output_tokens,
        v.cache_read_tokens,
        v.cache_write_tokens,
    )
}

pub fn to_api_space(v: &SpaceMeta) -> spaces::Space {
    spaces::Space::new(
        v.id.clone(),
        v.name.clone(),
        v.created_at.to_rfc3339(),
        v.default_target.as_ref().map(to_api_agent_target),
        v.default_thinking_level.map(to_api_thinking_level),
        v.computer_control_enabled,
        v.computer_control_allowed_apps.clone(),
        v.workspace_dir.to_string_lossy().into_owned(),
        v.is_root().then_some(true),
        Some(v.tags.clone()),
    )
}

pub fn to_api_stats(v: &MetricsSummary) -> spaces::StatsSummary {
    spaces::StatsSummary::new(
        v.total_turns,
        v.total_input_tokens,
        v.total_output_tokens,
        v.total_cache_read_tokens,
        v.total_cache_write_tokens,
        v.total_estimated_cost_usd,
        v.sessions_created,
        v.sessions_completed,
        v.issues_created,
        v.issues_completed,
        v.avg_issue_cycle_time_secs,
        v.by_model.iter().map(to_api_model_usage).collect(),
        v.by_space.iter().map(to_api_space_usage).collect(),
        v.by_source.iter().map(to_api_source_usage).collect(),
    )
}

fn to_api_model_usage(v: &ModelUsageBreakdown) -> spaces::ModelUsageBreakdown {
    spaces::ModelUsageBreakdown::new(
        v.provider_id.clone(),
        v.model_id.clone(),
        v.turns,
        v.input_tokens,
        v.output_tokens,
        v.cache_read_tokens,
        v.cache_write_tokens,
        v.estimated_cost_usd,
    )
}

fn to_api_space_usage(v: &SpaceUsageBreakdown) -> spaces::SpaceUsageBreakdown {
    spaces::SpaceUsageBreakdown::new(
        v.space_id.clone(),
        v.turns,
        v.input_tokens,
        v.output_tokens,
        v.cache_read_tokens,
        v.cache_write_tokens,
        v.estimated_cost_usd,
        v.sessions_created,
        v.issues_completed,
    )
}

fn to_api_source_usage(v: &SourceUsageBreakdown) -> spaces::SourceUsageBreakdown {
    spaces::SourceUsageBreakdown::new(
        v.is_bot,
        v.turns,
        v.input_tokens,
        v.output_tokens,
        v.cache_read_tokens,
        v.cache_write_tokens,
        v.estimated_cost_usd,
    )
}

pub fn to_api_agent_target(v: &AgentTarget) -> common::AgentTarget {
    match v {
        AgentTarget::Native {
            provider_id,
            model_id,
        } => common::AgentTarget::Native(common::NativeAgentTarget::new(
            provider_id.clone(),
            model_id.clone(),
        )),
        AgentTarget::ClaudeCode { model } => {
            common::AgentTarget::ClaudeCode(common::ClaudeCodeAgentTarget::new(model.clone()))
        }
        AgentTarget::Pi { model } => {
            common::AgentTarget::Pi(common::PiAgentTarget::new(model.clone()))
        }
        AgentTarget::Agy { model } => {
            common::AgentTarget::Agy(common::AgyAgentTarget::new(model.clone()))
        }
    }
}

pub fn from_api_agent_target(v: &common::AgentTarget) -> AgentTarget {
    match v {
        common::AgentTarget::Native(n) => AgentTarget::Native {
            provider_id: n.provider_id.clone(),
            model_id: n.model_id.clone(),
        },
        common::AgentTarget::ClaudeCode(c) => AgentTarget::ClaudeCode {
            model: c.model.clone(),
        },
        common::AgentTarget::Pi(p) => AgentTarget::Pi {
            model: p.model.clone(),
        },
        common::AgentTarget::Agy(a) => AgentTarget::Agy {
            model: a.model.clone(),
        },
    }
}

pub fn to_api_session(v: &SessionMeta, is_running: bool) -> sessions::Session {
    sessions::Session::new(
        v.id.clone(),
        v.space_id.clone(),
        v.parent_session_id.clone(),
        v.parent_tool_call_id.clone(),
        v.title.clone(),
        v.created_at.to_rfc3339(),
        v.updated_at.to_rfc3339(),
        v.provider_id.clone(),
        v.model_id.clone(),
        to_api_agent_target(&v.target),
        v.external_session_id.clone(),
        v.message_count as u64,
        v.archived_at.map(|dt| dt.to_rfc3339()),
        is_running,
        Some(if is_running { "running" } else { "idle" }.to_string()),
        None,
        Some(v.updated_at.to_rfc3339()),
    )
}

pub fn to_api_session_with_status(
    v: &SessionMeta,
    status: &SessionStatusSnapshot,
) -> sessions::Session {
    sessions::Session::new(
        v.id.clone(),
        v.space_id.clone(),
        v.parent_session_id.clone(),
        v.parent_tool_call_id.clone(),
        v.title.clone(),
        v.created_at.to_rfc3339(),
        v.updated_at.to_rfc3339(),
        v.provider_id.clone(),
        v.model_id.clone(),
        to_api_agent_target(&v.target),
        v.external_session_id.clone(),
        v.message_count as u64,
        v.archived_at.map(|dt| dt.to_rfc3339()),
        status.is_running,
        Some(status.state.as_str().to_string()),
        status.current_turn_started_at.map(|dt| dt.to_rfc3339()),
        Some(status.last_activity_at.to_rfc3339()),
    )
}

pub fn to_api_tool_call(v: &ToolCall) -> sessions::ToolCall {
    sessions::ToolCall::new(v.id.clone(), v.name.clone(), v.arguments.clone())
}

pub fn to_api_tool_result(v: &ToolResult) -> sessions::ToolResult {
    sessions::ToolResult::new(
        v.tool_call_id.clone(),
        v.tool_name.clone(),
        v.content.iter().map(to_api_content_block).collect(),
        v.is_error,
    )
}

pub fn to_api_question_option(v: &QuestionOption) -> sessions::QuestionOption {
    sessions::QuestionOption::new(v.id.clone(), v.label.clone(), v.description.clone())
}

pub fn to_api_question_request(v: &QuestionRequest) -> sessions::QuestionRequest {
    sessions::QuestionRequest::new(
        v.id.clone(),
        v.session_id.clone(),
        v.tool_call_id.clone(),
        v.prompt.clone(),
        v.options.iter().map(to_api_question_option).collect(),
        v.allow_multiple,
        v.allow_freeform,
    )
}

pub fn to_api_question_answer(v: &QuestionAnswer) -> sessions::QuestionAnswer {
    sessions::QuestionAnswer::new(
        v.question_id.clone(),
        v.selected_options.clone(),
        v.freeform_text.clone(),
        v.declined,
    )
}

pub fn to_api_image(v: &ImageAttachment) -> sessions::ImageAttachment {
    sessions::ImageAttachment::new(
        v.id.clone(),
        v.media_type.clone(),
        v.data_base64.clone(),
        v.filename.clone(),
        v.source_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
    )
}

pub fn to_api_file(v: &FileAttachment) -> sessions::FileAttachment {
    sessions::FileAttachment::new(
        v.id.clone(),
        v.filename.clone(),
        v.media_type.clone(),
        v.size_bytes,
        v.source_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        v.text_content.clone(),
        v.data_base64.clone(),
    )
}

pub fn to_api_content_block(v: &ContentBlock) -> sessions::ContentBlock {
    match v {
        ContentBlock::Text { text } => {
            sessions::ContentBlock::Text(sessions::TextBlock::new(text.clone()))
        }
        ContentBlock::Thinking { text, signature } => {
            sessions::ContentBlock::Thinking(sessions::ThinkingBlock::new(
                text.clone(),
                signature.clone(),
            ))
        }
        ContentBlock::Image(img) => sessions::ContentBlock::Image(to_api_image(img)),
        ContentBlock::File(file) => sessions::ContentBlock::File(to_api_file(file)),
        ContentBlock::ToolCall(tc) => sessions::ContentBlock::ToolCall(to_api_tool_call(tc)),
        ContentBlock::ToolResult(tr) => sessions::ContentBlock::ToolResult(to_api_tool_result(tr)),
        ContentBlock::Question(q) => sessions::ContentBlock::Question(to_api_question_request(q)),
        ContentBlock::QuestionAnswer(a) => {
            sessions::ContentBlock::QuestionAnswer(to_api_question_answer(a))
        }
    }
}

pub fn to_api_message(v: &Message, text_only: bool) -> sessions::Message {
    let content = if text_only {
        v.content
            .iter()
            .filter(|b| matches!(b, ContentBlock::Text { .. }))
            .map(to_api_content_block)
            .collect()
    } else {
        v.content.iter().map(to_api_content_block).collect()
    };

    sessions::Message::new(
        v.id.clone(),
        to_api_role(v.role),
        content,
        v.created_at.to_rfc3339(),
        v.usage.as_ref().map(to_api_usage),
        v.stop_reason.as_ref().map(to_api_stop_reason),
    )
}

pub fn from_api_content_block(v: sessions::ContentBlock) -> ContentBlock {
    match v {
        sessions::ContentBlock::Text(b) => ContentBlock::Text { text: b.text },
        sessions::ContentBlock::Thinking(b) => ContentBlock::Thinking {
            text: b.text,
            signature: b.signature,
        },
        sessions::ContentBlock::Image(i) => ContentBlock::Image(ImageAttachment {
            id: i.id,
            media_type: i.media_type,
            data_base64: i.data_base64,
            filename: i.filename,
            source_path: i.source_path.map(std::path::PathBuf::from),
        }),
        sessions::ContentBlock::File(f) => ContentBlock::File(FileAttachment {
            id: f.id,
            filename: f.filename,
            media_type: f.media_type,
            size_bytes: f.size_bytes,
            source_path: f.source_path.map(std::path::PathBuf::from),
            text_content: f.text_content,
            data_base64: f.data_base64,
        }),
        sessions::ContentBlock::ToolCall(tc) => ContentBlock::ToolCall(ToolCall {
            id: tc.id,
            name: tc.name,
            arguments: tc.arguments,
            provider_meta: Default::default(),
        }),
        sessions::ContentBlock::ToolResult(tr) => ContentBlock::ToolResult(ToolResult {
            tool_call_id: tr.tool_call_id,
            tool_name: tr.tool_name,
            content: tr.content.into_iter().map(from_api_content_block).collect(),
            is_error: tr.is_error,
        }),
        sessions::ContentBlock::Question(q) => ContentBlock::Question(QuestionRequest {
            id: q.id,
            session_id: q.session_id,
            tool_call_id: q.tool_call_id,
            prompt: q.prompt,
            options: q
                .options
                .into_iter()
                .map(|o| QuestionOption {
                    id: o.id,
                    label: o.label,
                    description: o.description,
                })
                .collect(),
            allow_multiple: q.allow_multiple,
            allow_freeform: q.allow_freeform,
        }),
        sessions::ContentBlock::QuestionAnswer(a) => ContentBlock::QuestionAnswer(QuestionAnswer {
            question_id: a.question_id,
            selected_options: a.selected_options,
            freeform_text: a.freeform_text,
            declined: a.declined,
        }),
    }
}

pub fn to_api_approval_request(v: &ApprovalRequest) -> sessions::ApprovalRequest {
    sessions::ApprovalRequest::new(
        v.id.clone(),
        v.session_id.clone(),
        v.tool_call_id.clone(),
        v.tool_name.clone(),
        v.arguments.clone(),
        v.reason.clone(),
        to_api_policy_source(v.source),
    )
}

pub fn to_api_approval_decision(v: &ApprovalDecision) -> events::ApprovalDecision {
    match v {
        ApprovalDecision::AllowOnce => events::ApprovalDecision::AllowOnce,
        ApprovalDecision::AllowForSession => events::ApprovalDecision::AllowForSession,
        ApprovalDecision::Deny(reason) => events::ApprovalDecision::Deny(reason.clone()),
    }
}

pub fn from_api_approval_decision(v: events::ApprovalDecision) -> ApprovalDecision {
    match v {
        events::ApprovalDecision::AllowOnce => ApprovalDecision::AllowOnce,
        events::ApprovalDecision::AllowForSession => ApprovalDecision::AllowForSession,
        events::ApprovalDecision::Deny(reason) => ApprovalDecision::Deny(reason),
    }
}

pub fn to_api_server_event(ev: &AgentEvent, space_id: Option<String>) -> events::ServerEvent {
    match ev {
        AgentEvent::TurnStart { session_id } => {
            events::ServerEvent::TurnStart(events::TurnStartEvent::new(
                session_id.clone(),
                space_id,
            ))
        }
        AgentEvent::MessageAdded {
            session_id,
            message,
        } => events::ServerEvent::MessageAdded(events::MessageAddedEvent::new(
            session_id.clone(),
            space_id,
            to_api_message(message, false),
        )),
        AgentEvent::ThinkingDelta { session_id, delta } => {
            events::ServerEvent::ThinkingDelta(events::ThinkingDeltaEvent::new(
                session_id.clone(),
                space_id,
                delta.clone(),
            ))
        }
        AgentEvent::TextDelta { session_id, delta } => {
            events::ServerEvent::TextDelta(events::TextDeltaEvent::new(
                session_id.clone(),
                space_id,
                delta.clone(),
            ))
        }
        AgentEvent::ToolCallStarted { session_id, call } => {
            events::ServerEvent::ToolCallStarted(events::ToolCallStartedEvent::new(
                session_id.clone(),
                space_id,
                to_api_tool_call(call),
            ))
        }
        AgentEvent::ToolCallFinished { session_id, result } => {
            events::ServerEvent::ToolCallFinished(events::ToolCallFinishedEvent::new(
                session_id.clone(),
                space_id,
                to_api_tool_result(result),
            ))
        }
        AgentEvent::SubagentStarted {
            session_id,
            subagent_id,
            tool_call_id,
            task,
            used,
            limit,
        } => events::ServerEvent::SubagentStarted(events::SubagentStartedEvent::new(
            session_id.clone(),
            space_id,
            subagent_id.clone(),
            tool_call_id.clone(),
            task.clone(),
            *used as u64,
            *limit as u64,
        )),
        AgentEvent::SubagentFinished {
            session_id,
            subagent_id,
            tool_call_id,
            title,
            summary,
            stop_reason,
            steps,
            used,
            limit,
            is_async,
        } => events::ServerEvent::SubagentFinished(events::SubagentFinishedEvent::new(
            session_id.clone(),
            space_id,
            subagent_id.clone(),
            tool_call_id.clone(),
            title.clone(),
            summary.clone(),
            to_api_stop_reason(stop_reason),
            *steps as u64,
            *used as u64,
            *limit as u64,
            *is_async,
        )),
        AgentEvent::QuestionAsked { request } => {
            events::ServerEvent::QuestionAsked(events::QuestionAskedEvent::new(
                space_id,
                to_api_question_request(request),
            ))
        }
        AgentEvent::QuestionAnswered { session_id, answer } => {
            events::ServerEvent::QuestionAnswered(events::QuestionAnsweredEvent::new(
                session_id.clone(),
                space_id,
                to_api_question_answer(answer),
            ))
        }
        AgentEvent::ApprovalRequested { request } => {
            events::ServerEvent::ApprovalRequested(events::ApprovalRequestedEvent::new(
                space_id,
                to_api_approval_request(request),
            ))
        }
        AgentEvent::ApprovalResolved {
            session_id,
            approval_id,
            decision,
        } => events::ServerEvent::ApprovalResolved(events::ApprovalResolvedEvent::new(
            session_id.clone(),
            space_id,
            approval_id.clone(),
            to_api_approval_decision(decision),
        )),
        AgentEvent::ToolPolicyEvaluated {
            session_id,
            tool_call_id,
            tool_name,
            source,
            verdict,
            reason,
        } => events::ServerEvent::ToolPolicyEvaluated(events::ToolPolicyEvaluatedEvent::new(
            session_id.clone(),
            space_id,
            tool_call_id.clone(),
            tool_name.clone(),
            to_api_policy_source(*source),
            to_api_policy_verdict(*verdict),
            reason.clone(),
        )),
        AgentEvent::Interrupted { session_id } => {
            events::ServerEvent::Interrupted(events::InterruptedEvent::new(
                session_id.clone(),
                space_id,
            ))
        }
        AgentEvent::TurnEnd {
            session_id,
            stop_reason,
        } => events::ServerEvent::TurnEnd(events::TurnEndEvent::new(
            session_id.clone(),
            space_id,
            to_api_stop_reason(stop_reason),
        )),
        AgentEvent::Error {
            session_id,
            message,
        } => events::ServerEvent::Error(events::AgentErrorEvent::new(
            session_id.clone(),
            space_id,
            message.clone(),
        )),
    }
}

pub fn to_api_issue_status(v: IssueStatus) -> issues::IssueStatus {
    match v {
        IssueStatus::Todo => issues::IssueStatus::Todo,
        IssueStatus::InProgress => issues::IssueStatus::InProgress,
        IssueStatus::Review => issues::IssueStatus::Review,
        IssueStatus::Done => issues::IssueStatus::Done,
    }
}

pub fn from_api_issue_status(v: issues::IssueStatus) -> IssueStatus {
    match v {
        issues::IssueStatus::Todo => IssueStatus::Todo,
        issues::IssueStatus::InProgress => IssueStatus::InProgress,
        issues::IssueStatus::Review => IssueStatus::Review,
        issues::IssueStatus::Done => IssueStatus::Done,
    }
}

pub fn to_api_issue_label(v: &horsie_core::IssueLabel) -> issues::IssueLabel {
    issues::IssueLabel::new(
        v.id.clone(),
        v.space_id.clone(),
        v.name.clone(),
        v.color.clone(),
        v.description.clone(),
        v.created_at.to_rfc3339(),
    )
}

pub fn to_api_issue(v: &IssueMeta) -> issues::Issue {
    issues::Issue::new(
        v.id.clone(),
        v.space_id.clone(),
        v.number,
        v.title.clone(),
        v.description.clone(),
        to_api_issue_status(v.status),
        v.position,
        v.assigned_bot_id.clone(),
        v.image_paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        v.created_at.to_rfc3339(),
        v.updated_at.to_rfc3339(),
        Some(v.labels.iter().map(to_api_issue_label).collect()),
    )
}

pub fn to_api_issue_comment(v: &IssueComment) -> issues::IssueComment {
    issues::IssueComment::new(
        v.id.clone(),
        v.issue_id.clone(),
        v.author_type.clone(),
        v.author_id.clone(),
        v.author_name.clone(),
        v.body.clone(),
        v.created_at.to_rfc3339(),
    )
}

pub fn to_api_issue_link(v: &IssueSessionLink) -> issues::IssueSessionLink {
    issues::IssueSessionLink::new(
        v.id.clone(),
        v.issue_id.clone(),
        v.session_id.clone(),
        v.is_bot,
        v.session_title.clone(),
        v.session_archived,
        v.message_id.clone(),
        v.source_kind.clone(),
        v.snippet.clone(),
        v.created_at.to_rfc3339(),
    )
}

pub fn to_api_working_hours(v: &BotWorkingHours) -> bots::BotWorkingHours {
    bots::BotWorkingHours::new(
        v.enabled,
        v.start_at.clone(),
        v.end_at.clone(),
        v.days.iter().map(|&d| d as u32).collect(),
    )
}

pub fn from_api_working_hours(v: &bots::BotWorkingHours) -> BotWorkingHours {
    BotWorkingHours {
        enabled: v.enabled,
        start_at: v.start_at.clone(),
        end_at: v.end_at.clone(),
        days: v.days.iter().map(|&d| d as u8).collect(),
    }
}

pub fn to_api_bot(v: &BotMeta) -> bots::Bot {
    let avatar_url = v.avatar_url();
    let has_avatar = avatar_url.is_some();
    bots::Bot::new(
        v.id.clone(),
        v.space_id.clone(),
        v.session_id.clone(),
        v.name.clone(),
        v.icon.clone(),
        v.target.as_ref().map(to_api_agent_target),
        to_api_thinking_level(v.thinking_level),
        v.bot_dir.to_string_lossy().into_owned(),
        v.auto_compact_threshold as u64,
        v.paused,
        to_api_working_hours(&v.working_hours),
        v.created_at.to_rfc3339(),
        v.updated_at.to_rfc3339(),
        None,
        None,
        avatar_url,
        Some(has_avatar),
        v.avatar_version.clone(),
    )
}

pub fn to_api_bot_with_status(v: &BotMeta, status: &SessionStatusSnapshot) -> bots::Bot {
    let avatar_url = v.avatar_url();
    let has_avatar = avatar_url.is_some();
    bots::Bot::new(
        v.id.clone(),
        v.space_id.clone(),
        v.session_id.clone(),
        v.name.clone(),
        v.icon.clone(),
        v.target.as_ref().map(to_api_agent_target),
        to_api_thinking_level(v.thinking_level),
        v.bot_dir.to_string_lossy().into_owned(),
        v.auto_compact_threshold as u64,
        v.paused,
        to_api_working_hours(&v.working_hours),
        v.created_at.to_rfc3339(),
        v.updated_at.to_rfc3339(),
        Some(status.is_running),
        Some(status.state.as_str().to_string()),
        avatar_url,
        Some(has_avatar),
        v.avatar_version.clone(),
    )
}

pub fn to_api_inbox_severity(v: InboxSeverity) -> bots::InboxSeverity {
    match v {
        InboxSeverity::Low => bots::InboxSeverity::Low,
        InboxSeverity::Info => bots::InboxSeverity::Info,
        InboxSeverity::Warning => bots::InboxSeverity::Warning,
        InboxSeverity::Urgent => bots::InboxSeverity::Urgent,
    }
}

pub fn from_api_inbox_severity(v: bots::InboxSeverity) -> InboxSeverity {
    match v {
        bots::InboxSeverity::Low => InboxSeverity::Low,
        bots::InboxSeverity::Info => InboxSeverity::Info,
        bots::InboxSeverity::Warning => InboxSeverity::Warning,
        bots::InboxSeverity::Urgent => InboxSeverity::Urgent,
    }
}

pub fn to_api_inbox_message(v: &InboxMessage) -> bots::InboxMessage {
    bots::InboxMessage::new(
        v.id.clone(),
        v.bot_id.clone(),
        v.source.clone(),
        v.event_type.clone(),
        to_api_inbox_severity(v.severity),
        v.title.clone(),
        v.body.clone(),
        v.metadata_json.clone(),
        v.created_at.to_rfc3339(),
        v.notified_at.map(|dt| dt.to_rfc3339()),
        v.acked_at.map(|dt| dt.to_rfc3339()),
    )
}

pub fn to_api_bot_inbox_settings(v: &BotInboxSettings) -> bots::BotInboxSettings {
    bots::BotInboxSettings::new(
        v.bot_id.clone(),
        to_api_inbox_severity(v.immediate_min_severity),
        v.digest_interval_secs,
        v.muted_event_types.clone(),
        v.last_digest_at.map(|dt| dt.to_rfc3339()),
    )
}

pub fn to_api_schedule(v: &ScheduledTask) -> bots::ScheduledTask {
    let kind = match &v.kind {
        ScheduleKind::Once => bots::ScheduleKind::Once,
        ScheduleKind::Interval { interval_secs } => {
            bots::ScheduleKind::Interval(bots::IntervalSchedule::new(*interval_secs))
        }
        ScheduleKind::Cron { expr, timezone } => {
            bots::ScheduleKind::Cron(bots::CronSchedule::new(expr.clone(), timezone.clone()))
        }
    };
    bots::ScheduledTask::new(
        v.id.clone(),
        v.session_id.clone(),
        v.label.clone(),
        v.prompt.clone(),
        kind,
        v.next_run_at.map(|dt| dt.to_rfc3339()),
        v.last_run_at.map(|dt| dt.to_rfc3339()),
        v.run_count,
        v.max_runs,
        v.enabled,
        v.paused_by_bot,
        to_api_inbox_severity(v.severity),
        v.created_at.to_rfc3339(),
    )
}

pub fn to_api_classifier_config(v: &ClassifierConfig) -> settings::ClassifierConfig {
    settings::ClassifierConfig::new(
        v.provider_id.clone(),
        v.model_id.clone(),
        v.timeout_secs,
    )
}

pub fn from_api_classifier_config(v: &settings::ClassifierConfig) -> ClassifierConfig {
    ClassifierConfig {
        provider_id: v.provider_id.clone(),
        model_id: v.model_id.clone(),
        timeout_secs: v.timeout_secs,
    }
}

pub fn to_api_title_model_config(v: &TitleModelConfig) -> settings::TitleModelConfig {
    settings::TitleModelConfig::new(v.provider_id.clone(), v.model_id.clone())
}

pub fn from_api_title_model_config(v: &settings::TitleModelConfig) -> TitleModelConfig {
    TitleModelConfig {
        provider_id: v.provider_id.clone(),
        model_id: v.model_id.clone(),
    }
}

pub fn to_api_external_agent_config(v: &ExternalAgentConfig) -> settings::ExternalAgentConfig {
    settings::ExternalAgentConfig::new(
        v.enabled,
        v.binary_path.clone(),
        v.default_model.clone(),
        v.default_thinking_level.map(to_api_thinking_level),
        v.models.clone(),
        v.extra_args.clone(),
        v.background_task_timeout_secs,
    )
}

pub fn from_api_external_agent_config(v: &settings::ExternalAgentConfig) -> ExternalAgentConfig {
    ExternalAgentConfig {
        enabled: v.enabled,
        binary_path: v.binary_path.clone(),
        default_model: v.default_model.clone(),
        default_thinking_level: v.default_thinking_level.clone().map(from_api_thinking_level),
        models: v.models.clone(),
        extra_args: v.extra_args.clone(),
        background_task_timeout_secs: v.background_task_timeout_secs,
    }
}

pub fn to_api_external_agents_config(v: &ExternalAgentsConfig) -> settings::ExternalAgentsConfig {
    settings::ExternalAgentsConfig::new(
        to_api_external_agent_config(&v.claude_code),
        to_api_external_agent_config(&v.pi),
        Some(to_api_external_agent_config(&v.agy)),
    )
}

pub fn to_api_runtime_probe_info(v: &horsie_core::RuntimeProbeInfo) -> settings::RuntimeProbeInfo {
    settings::RuntimeProbeInfo::new(
        v.runtime_id.clone(),
        v.available,
        v.resolved_binary_path.clone(),
        v.version.clone(),
        v.discovered_models.clone(),
        v.default_model.clone(),
        v.error.clone(),
    )
}

/// `current` supplies runtimes omitted by older clients so they are preserved on save.
pub fn from_api_external_agents_config(
    v: &settings::ExternalAgentsConfig,
    current: &ExternalAgentsConfig,
) -> ExternalAgentsConfig {
    ExternalAgentsConfig {
        claude_code: from_api_external_agent_config(&v.claude_code),
        pi: from_api_external_agent_config(&v.pi),
        agy: v
            .agy
            .as_ref()
            .map(from_api_external_agent_config)
            .unwrap_or_else(|| current.agy.clone()),
    }
}

pub fn to_api_notifications_config(
    v: &crate::notifications::NotificationsConfig,
) -> horsie_api::notifications::NotificationsConfig {
    let rules = horsie_api::notifications::NotificationEventRules::new(
        v.rules.session_failed,
        v.rules.session_waiting_for_input,
        v.rules.session_finished,
        v.rules.session_finished_delegated_only,
        v.rules.session_interrupted,
        v.rules.urgent_inbox,
    );
    let space_overrides = v
        .space_overrides
        .iter()
        .map(|o| {
            horsie_api::notifications::SpaceNotificationOverride::new(
                o.space_id.clone(),
                o.muted,
                o.min_severity.map(to_api_inbox_severity),
            )
        })
        .collect();
    let webhook = v.webhook.as_ref().map(|w| {
        horsie_api::notifications::WebhookChannelConfig::new(
            w.enabled,
            w.url.clone(),
            None,
            Some(w.secret.as_deref().is_some_and(|s| !s.is_empty())),
            w.headers
                .iter()
                .map(|h| {
                    horsie_api::notifications::NotificationHeader::new(h.name.clone(), h.value.clone())
                })
                .collect(),
        )
    });
    let ntfy = v.ntfy.as_ref().map(|n| {
        horsie_api::notifications::NtfyChannelConfig::new(
            n.enabled,
            n.server_url.clone(),
            n.topic.clone(),
            None,
            Some(n.token.as_deref().is_some_and(|t| !t.is_empty())),
        )
    });
    let apns = v.apns.as_ref().map(|a| {
        horsie_api::notifications::ApnsChannelConfig::new(
            a.enabled,
            a.key_id.clone(),
            a.team_id.clone(),
            a.bundle_id.clone(),
            a.key_path.clone(),
            a.key_env_var.clone(),
            a.sandbox,
        )
    });
    horsie_api::notifications::NotificationsConfig::new(
        v.enabled,
        to_api_inbox_severity(v.min_severity),
        rules,
        space_overrides,
        webhook,
        ntfy,
        apns,
    )
}

fn merge_write_only_secret(incoming: &Option<String>, existing: &Option<String>) -> Option<String> {
    match incoming {
        Some(s) if s.trim().is_empty() => None,
        Some(s) => Some(s.clone()),
        None => existing.clone(),
    }
}

pub fn from_api_notifications_config(
    v: &horsie_api::notifications::NotificationsConfig,
    existing: &crate::notifications::NotificationsConfig,
) -> crate::notifications::NotificationsConfig {
    let existing_webhook_secret = existing.webhook.as_ref().and_then(|w| w.secret.clone());
    let existing_ntfy_token = existing.ntfy.as_ref().and_then(|n| n.token.clone());

    crate::notifications::NotificationsConfig {
        enabled: v.enabled,
        min_severity: from_api_inbox_severity(v.min_severity.clone()),
        rules: crate::notifications::NotificationEventRules {
            session_failed: v.rules.session_failed,
            session_waiting_for_input: v.rules.session_waiting_for_input,
            session_finished: v.rules.session_finished,
            session_finished_delegated_only: v.rules.session_finished_delegated_only,
            session_interrupted: v.rules.session_interrupted,
            urgent_inbox: v.rules.urgent_inbox,
        },
        space_overrides: v
            .space_overrides
            .iter()
            .map(|o| crate::notifications::SpaceNotificationOverride {
                space_id: o.space_id.clone(),
                muted: o.muted,
                min_severity: o.min_severity.clone().map(from_api_inbox_severity),
            })
            .collect(),
        webhook: v.webhook.as_ref().map(|w| crate::notifications::WebhookChannelConfig {
            enabled: w.enabled,
            url: w.url.clone(),
            secret: merge_write_only_secret(&w.secret, &existing_webhook_secret),
            headers: w
                .headers
                .iter()
                .map(|h| crate::notifications::NotificationHeader {
                    name: h.name.clone(),
                    value: h.value.clone(),
                })
                .collect(),
        }),
        ntfy: v.ntfy.as_ref().map(|n| crate::notifications::NtfyChannelConfig {
            enabled: n.enabled,
            server_url: n.server_url.clone(),
            topic: n.topic.clone(),
            token: merge_write_only_secret(&n.token, &existing_ntfy_token),
        }),
        apns: v.apns.as_ref().map(|a| crate::notifications::ApnsChannelConfig {
            enabled: a.enabled,
            key_id: a.key_id.clone(),
            team_id: a.team_id.clone(),
            bundle_id: a.bundle_id.clone(),
            key_path: a.key_path.clone(),
            key_env_var: a.key_env_var.clone(),
            sandbox: a.sandbox,
        }),
    }
}

pub fn to_api_settings(v: &ServerSettings) -> settings::Settings {
    settings::Settings::new(
        v.theme.clone(),
        to_api_thinking_level(v.thinking_level),
        to_api_permission_mode(v.permission_mode),
        to_api_classifier_config(&v.classifier),
        Some(to_api_title_model_config(&v.title_model)),
        v.default_target.as_ref().map(to_api_agent_target),
        Some(to_api_external_agents_config(&v.external_agents)),
        v.last_space_id.clone(),
        v.archive_retention_days,
        v.max_subagents_per_session as u64,
        Some(to_api_notifications_config(&v.notifications)),
        Some(v.fleet_maintainer_instructions_md.clone()),
        Some(v.root_bot_autonomy.as_str().to_string()),
    )
}

pub fn to_api_model_info(v: &ModelInfo) -> settings::ModelInfo {
    settings::ModelInfo::new(
        v.id.clone(),
        v.name.clone(),
        v.context_window.unwrap_or(0) as u64,
        v.capabilities.tool_use,
        v.capabilities.thinking,
    )
}

pub fn to_api_plugin_info(v: &DiscoveredPlugin) -> settings::PluginInfo {
    settings::PluginInfo::new(
        v.id.clone(),
        v.is_direct,
        v.is_custom,
        v.name.clone(),
        v.version.clone(),
        v.description.clone(),
        v.author.clone(),
        v.root_dir.to_string_lossy().into_owned(),
        v.enabled,
        v.skill_count as u64,
        v.subagent_count as u64,
        v.hook_count as u64,
        v.mcp_server_count as u64,
        v.skill_names.clone(),
        v.subagent_names.clone(),
        v.hook_events.clone(),
        v.mcp_server_names.clone(),
    )
}

pub fn to_api_mcp_snapshot(v: &McpServerSnapshot) -> settings::McpServerSnapshot {
    let status = match &v.status {
        McpServerStatus::Connected => settings::McpServerStatus::Connected,
        McpServerStatus::Stopped => settings::McpServerStatus::Stopped,
        McpServerStatus::Error(err) => settings::McpServerStatus::Error(err.clone()),
    };
    settings::McpServerSnapshot::new(
        v.scope_id.clone(),
        v.name.clone(),
        v.plugin_id.clone(),
        v.transport_kind.to_string(),
        v.transport_detail.clone(),
        v.enabled,
        status,
        v.tool_count as u64,
        v.tool_names.clone(),
        v.secret_issue.as_ref().map(|i| settings::McpSecretIssue {
            space_id: i.space_id.clone(),
            name: i.name.clone(),
            code: i.code.clone(),
        }),
    )
}

/// Every configurable provider, builtins first; `registry` decides `active`.
pub fn to_api_provider_configs(
    v: &ServerSettings,
    registry: &horsie_core::ProviderRegistry,
) -> Vec<settings::ProviderConfig> {
    let key_set = |k: &Option<String>| k.as_deref().is_some_and(|k| !k.trim().is_empty());
    // API keys never leave the server: only `api_key_set` is reported.
    let plain = |id: &str, name: &str, kind, base_url: &str, key: &Option<String>, models: &[String]| {
        settings::ProviderConfig::new(
            id.to_string(),
            name.to_string(),
            kind,
            base_url.to_string(),
            key_set(key),
            models.to_vec(),
            registry.get(id).is_ok(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
    };
    let mut out = vec![
        settings::ProviderConfig::new(
            "vertex".to_string(),
            "Google Vertex AI".to_string(),
            settings::ProviderKind::Vertex,
            String::new(),
            false,
            v.vertex.models.clone(),
            registry.get("vertex").is_ok(),
            Some(v.vertex.project_id.clone()),
            Some(v.vertex.location.clone()),
            Some(v.vertex.include_thoughts),
            Some(horsie_providers::detect_adc_status()),
            None,
            None,
            None,
        ),
        plain(
            "openai",
            &v.openai.name,
            settings::ProviderKind::OpenAi,
            &v.openai.base_url,
            &v.openai.api_key,
            &v.openai.models,
        ),
    ];
    for c in &v.custom_openai {
        out.push(plain(
            &c.id,
            &c.name,
            settings::ProviderKind::CustomOpenAi,
            &c.base_url,
            &c.api_key,
            &c.models,
        ));
    }
    out.push(plain(
        "anthropic",
        "Anthropic",
        settings::ProviderKind::Anthropic,
        &v.anthropic.base_url,
        &v.anthropic.api_key,
        &v.anthropic.models,
    ));
    for c in &v.custom_anthropic {
        let mut cfg = plain(
            &c.id,
            &c.name,
            settings::ProviderKind::CustomAnthropic,
            &c.base_url,
            &c.api_key,
            &c.models,
        );
        // On a (hand-made) id clash the OpenAI-compatible entry is the registered one.
        cfg.active &= !v.custom_openai.iter().any(|o| o.id == c.id);
        cfg.auth_style = Some(to_api_auth_style(c.auth_style));
        cfg.thinking_mode = Some(to_api_thinking_mode(c.thinking));
        cfg.prompt_caching = Some(c.prompt_caching);
        out.push(cfg);
    }
    out
}

pub fn to_api_auth_style(v: horsie_providers::AnthropicAuthStyle) -> settings::AnthropicAuthStyle {
    match v {
        horsie_providers::AnthropicAuthStyle::ApiKey => settings::AnthropicAuthStyle::ApiKey,
        horsie_providers::AnthropicAuthStyle::Bearer => settings::AnthropicAuthStyle::Bearer,
    }
}

pub fn from_api_auth_style(v: &settings::AnthropicAuthStyle) -> horsie_providers::AnthropicAuthStyle {
    match v {
        settings::AnthropicAuthStyle::ApiKey => horsie_providers::AnthropicAuthStyle::ApiKey,
        settings::AnthropicAuthStyle::Bearer => horsie_providers::AnthropicAuthStyle::Bearer,
    }
}

pub fn to_api_thinking_mode(v: horsie_providers::AnthropicThinking) -> settings::AnthropicThinkingMode {
    match v {
        horsie_providers::AnthropicThinking::Adaptive => settings::AnthropicThinkingMode::Adaptive,
        horsie_providers::AnthropicThinking::Budget => settings::AnthropicThinkingMode::Budget,
        horsie_providers::AnthropicThinking::Off => settings::AnthropicThinkingMode::Off,
    }
}

pub fn from_api_thinking_mode(v: &settings::AnthropicThinkingMode) -> horsie_providers::AnthropicThinking {
    match v {
        settings::AnthropicThinkingMode::Adaptive => horsie_providers::AnthropicThinking::Adaptive,
        settings::AnthropicThinkingMode::Budget => horsie_providers::AnthropicThinking::Budget,
        settings::AnthropicThinkingMode::Off => horsie_providers::AnthropicThinking::Off,
    }
}

pub fn to_api_inter_space_message_kind(
    kind: horsie_extensions::InterSpaceMessageKind,
) -> horsie_api::comms::InterSpaceMessageKind {
    match kind {
        horsie_extensions::InterSpaceMessageKind::Request => horsie_api::comms::InterSpaceMessageKind::Request,
        horsie_extensions::InterSpaceMessageKind::Reply => horsie_api::comms::InterSpaceMessageKind::Reply,
        horsie_extensions::InterSpaceMessageKind::Info => horsie_api::comms::InterSpaceMessageKind::Info,
        horsie_extensions::InterSpaceMessageKind::Delegation => {
            horsie_api::comms::InterSpaceMessageKind::Delegation
        }
        horsie_extensions::InterSpaceMessageKind::Escalation => {
            horsie_api::comms::InterSpaceMessageKind::Escalation
        }
        horsie_extensions::InterSpaceMessageKind::Report => horsie_api::comms::InterSpaceMessageKind::Report,
    }
}

pub fn to_api_inter_space_message(
    record: &horsie_extensions::InterSpaceMessageRecord,
    spaces: &std::collections::HashMap<String, (String, String)>,
) -> horsie_api::comms::InterSpaceMessage {
    let (from_name, from_icon) = spaces
        .get(&record.from_space_id)
        .map(|(n, i)| (n.clone(), i.clone()))
        .unwrap_or_else(|| (record.from_space_id.clone(), String::new()));
    let (to_name, to_icon) = spaces
        .get(&record.to_space_id)
        .map(|(n, i)| (n.clone(), i.clone()))
        .unwrap_or_else(|| (record.to_space_id.clone(), String::new()));

    horsie_api::comms::InterSpaceMessage::new(
        record.id.clone(),
        record.thread_id.clone(),
        record.from_space_id.clone(),
        from_name,
        from_icon,
        record.from_bot_id.clone(),
        record.to_space_id.clone(),
        to_name,
        to_icon,
        record.to_bot_id.clone(),
        to_api_inter_space_message_kind(record.kind),
        record.subject.clone(),
        record.body.clone(),
        record.hop_count,
        record.created_at.clone(),
    )
}

pub fn to_api_comms_attachment(
    record: &horsie_extensions::CommsAttachmentRecord,
) -> horsie_api::comms::CommsAttachment {
    horsie_api::comms::CommsAttachment::new(
        record.id.clone(),
        record.filename.clone(),
        record.mime_type.clone(),
        record.size_bytes,
        record.url.clone(),
        record.is_image,
    )
}

pub fn to_api_comms_feed_item(
    record: &horsie_extensions::CommsFeedItemRecord,
) -> horsie_api::comms::CommsFeedItem {
    to_api_comms_feed_item_with_avatar(record, None)
}

pub fn to_api_comms_feed_item_with_avatar(
    record: &horsie_extensions::CommsFeedItemRecord,
    sender_avatar_url: Option<String>,
) -> horsie_api::comms::CommsFeedItem {
    let attachments = (!record.attachments.is_empty())
        .then(|| record.attachments.iter().map(to_api_comms_attachment).collect());
    horsie_api::comms::CommsFeedItem::new(
        record.id.clone(),
        record.source_kind.clone(),
        record.created_at.clone(),
        record.sender_type.clone(),
        record.sender_name.clone(),
        record.sender_icon.clone(),
        record.sender_space_id.clone(),
        record.sender_space_name.clone(),
        record.recipient_alias.clone(),
        record.recipient_space_id.clone(),
        record.recipient_space_name.clone(),
        record.recipient_session_id.clone(),
        record.recipient_session_title.clone(),
        record.subject.clone(),
        record.body.clone(),
        record.kind.clone(),
        record.thread_id.clone(),
        record.hop_count,
        attachments,
        sender_avatar_url,
        record.routed_by.clone(),
    )
}
