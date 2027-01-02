//! Bridge between `horsie-client` (Fluorite HTTP/SSE API) and `horsie-app` desktop UI types.

use chrono::{DateTime, Utc};
use futures::channel::mpsc as futures_mpsc;
use horsie_api::{bots, common, events, issues, sessions, settings, spaces};
use horsie_client::{ConnectionState, TiClient, StreamItem};
use horsie_core::{
    AgentEvent, AgentTarget, ApprovalDecision, ApprovalRequest, BotInboxSettings, BotMeta,
    BotWorkingHours, ContentBlock, ExternalAgentConfig, ExternalAgentsConfig, FileAttachment,
    ImageAttachment, InboxMessage, InboxSeverity, IssueComment, IssueMeta, IssueSessionLink,
    IssueStatus, Message, MetricsSummary, ModelUsageBreakdown, PermissionMode, PolicyDecisionSource,
    PolicyVerdict, QuestionAnswer, QuestionOption, QuestionRequest, Role, SessionMeta,
    SourceUsageBreakdown, SpaceMeta, SpaceUsageBreakdown, StopReason, ThinkingLevel, TitleModelConfig,
    ToolCall, ToolResult, Usage,
};
use horsie_extensions::{
    DiscoveredPlugin, McpServerSnapshot, McpServerStatus, ScheduleKind, ScheduledTask,
};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Events delivered from the `TiClient` SSE background task to the GPUI main thread.
#[derive(Debug, Clone)]
pub enum ClientEvent {
    ConnectionState(ConnectionState),
    Agent(AgentEvent),
    StateChange(events::ServerEvent),
}

/// Starts a background SSE subscription task on `runtime` and forwards events into a
/// `futures::channel::mpsc::UnboundedReceiver` suitable for GPUI's foreground executor.
pub fn start_sse_bridge(
    runtime: &Arc<tokio::runtime::Runtime>,
    client: TiClient,
) -> (futures_mpsc::UnboundedReceiver<ClientEvent>, CancellationToken) {
    let (tx, rx) = futures_mpsc::unbounded();
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();

    runtime.spawn(async move {
        let mut sub = match client.subscribe_events(None, None) {
            Ok(s) => s,
            Err(err) => {
                let _ = tx.unbounded_send(ClientEvent::ConnectionState(
                    ConnectionState::Disconnected {
                        reason: err.to_string(),
                    },
                ));
                return;
            }
        };

        loop {
            tokio::select! {
                _ = task_cancel.cancelled() => {
                    sub.close();
                    break;
                }
                item = sub.recv() => {
                    match item {
                        Some(StreamItem::State(st)) => {
                            if tx.unbounded_send(ClientEvent::ConnectionState(st)).is_err() {
                                sub.close();
                                break;
                            }
                        }
                        Some(StreamItem::Event(ev)) => {
                            let mapped = match from_api_server_event(ev) {
                                Ok(agent_ev) => ClientEvent::Agent(agent_ev),
                                Err(state_ev) => ClientEvent::StateChange(state_ev),
                            };
                            if tx.unbounded_send(mapped).is_err() {
                                sub.close();
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
        }
    });

    (rx, cancel)
}

fn parse_dt(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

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

pub fn to_api_permission_mode(v: PermissionMode) -> common::PermissionMode {
    match v {
        PermissionMode::Ask => common::PermissionMode::Ask,
        PermissionMode::Auto => common::PermissionMode::Auto,
        PermissionMode::Plan => common::PermissionMode::Plan,
        PermissionMode::FullAuto => common::PermissionMode::FullAuto,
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

fn from_api_policy_source(v: common::PolicyDecisionSource) -> PolicyDecisionSource {
    match v {
        common::PolicyDecisionSource::Rule => PolicyDecisionSource::Rule,
        common::PolicyDecisionSource::Classifier => PolicyDecisionSource::Classifier,
        common::PolicyDecisionSource::User => PolicyDecisionSource::User,
        common::PolicyDecisionSource::CircuitBreaker => PolicyDecisionSource::CircuitBreaker,
    }
}

fn from_api_policy_verdict(v: common::PolicyVerdict) -> PolicyVerdict {
    match v {
        common::PolicyVerdict::Allow => PolicyVerdict::Allow,
        common::PolicyVerdict::AskUser => PolicyVerdict::AskUser,
        common::PolicyVerdict::Deny => PolicyVerdict::Deny,
    }
}

fn from_api_role(v: common::Role) -> Role {
    match v {
        common::Role::System => Role::System,
        common::Role::User => Role::User,
        common::Role::Assistant => Role::Assistant,
        common::Role::Tool => Role::Tool,
    }
}

fn from_api_stop_reason(v: common::StopReason) -> StopReason {
    match v {
        common::StopReason::EndTurn => StopReason::EndTurn,
        common::StopReason::ToolUse => StopReason::ToolUse,
        common::StopReason::MaxTokens => StopReason::MaxTokens,
        common::StopReason::Interrupted => StopReason::Interrupted,
        common::StopReason::Error => StopReason::Error,
        common::StopReason::Other(s) => StopReason::Other(s),
    }
}

fn from_api_usage(v: common::Usage) -> Usage {
    Usage {
        input_tokens: v.input_tokens,
        output_tokens: v.output_tokens,
        cache_read_tokens: v.cache_read_tokens,
        cache_write_tokens: v.cache_write_tokens,
    }
}

fn from_api_tool_call(v: sessions::ToolCall) -> ToolCall {
    ToolCall {
        id: v.id,
        name: v.name,
        arguments: v.arguments,
        provider_meta: Default::default(),
    }
}

fn from_api_tool_result(v: sessions::ToolResult) -> ToolResult {
    ToolResult {
        tool_call_id: v.tool_call_id,
        tool_name: v.tool_name,
        content: v.content.into_iter().map(from_api_content_block).collect(),
        is_error: v.is_error,
    }
}

fn from_api_question_option(v: sessions::QuestionOption) -> QuestionOption {
    QuestionOption {
        id: v.id,
        label: v.label,
        description: v.description,
    }
}

pub fn from_api_question_request(v: sessions::QuestionRequest) -> QuestionRequest {
    QuestionRequest {
        id: v.id,
        session_id: v.session_id,
        tool_call_id: v.tool_call_id,
        prompt: v.prompt,
        options: v.options.into_iter().map(from_api_question_option).collect(),
        allow_multiple: v.allow_multiple,
        allow_freeform: v.allow_freeform,
    }
}

pub fn from_api_approval_request(v: sessions::ApprovalRequest) -> ApprovalRequest {
    ApprovalRequest {
        id: v.id,
        session_id: v.session_id,
        tool_call_id: v.tool_call_id,
        tool_name: v.tool_name,
        arguments: v.arguments,
        reason: v.reason,
        source: from_api_policy_source(v.source),
    }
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
        ContentBlock::Image(img) => sessions::ContentBlock::Image(sessions::ImageAttachment::new(
            img.id.clone(),
            img.media_type.clone(),
            img.data_base64.clone(),
            img.filename.clone(),
            img.source_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
        )),
        ContentBlock::File(file) => sessions::ContentBlock::File(sessions::FileAttachment::new(
            file.id.clone(),
            file.filename.clone(),
            file.media_type.clone(),
            file.size_bytes,
            file.source_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            file.text_content.clone(),
            file.data_base64.clone(),
        )),
        ContentBlock::ToolCall(tc) => sessions::ContentBlock::ToolCall(sessions::ToolCall::new(
            tc.id.clone(),
            tc.name.clone(),
            tc.arguments.clone(),
        )),
        ContentBlock::ToolResult(tr) => {
            sessions::ContentBlock::ToolResult(sessions::ToolResult::new(
                tr.tool_call_id.clone(),
                tr.tool_name.clone(),
                tr.content.iter().map(to_api_content_block).collect(),
                tr.is_error,
            ))
        }
        ContentBlock::Question(q) => {
            sessions::ContentBlock::Question(sessions::QuestionRequest::new(
                q.id.clone(),
                q.session_id.clone(),
                q.tool_call_id.clone(),
                q.prompt.clone(),
                q.options
                    .iter()
                    .map(|o| {
                        sessions::QuestionOption::new(
                            o.id.clone(),
                            o.label.clone(),
                            o.description.clone(),
                        )
                    })
                    .collect(),
                q.allow_multiple,
                q.allow_freeform,
            ))
        }
        ContentBlock::QuestionAnswer(a) => {
            sessions::ContentBlock::QuestionAnswer(sessions::QuestionAnswer::new(
                a.question_id.clone(),
                a.selected_options.clone(),
                a.freeform_text.clone(),
                a.declined,
            ))
        }
    }
}

fn from_api_question_answer(v: sessions::QuestionAnswer) -> QuestionAnswer {
    QuestionAnswer {
        question_id: v.question_id,
        selected_options: v.selected_options,
        freeform_text: v.freeform_text,
        declined: v.declined,
    }
}

fn from_api_content_block(v: sessions::ContentBlock) -> ContentBlock {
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
            source_path: i.source_path.map(PathBuf::from),
        }),
        sessions::ContentBlock::File(f) => ContentBlock::File(FileAttachment {
            id: f.id,
            filename: f.filename,
            media_type: f.media_type,
            size_bytes: f.size_bytes,
            source_path: f.source_path.map(PathBuf::from),
            text_content: f.text_content,
            data_base64: f.data_base64,
        }),
        sessions::ContentBlock::ToolCall(tc) => ContentBlock::ToolCall(from_api_tool_call(tc)),
        sessions::ContentBlock::ToolResult(tr) => {
            ContentBlock::ToolResult(from_api_tool_result(tr))
        }
        sessions::ContentBlock::Question(q) => {
            ContentBlock::Question(from_api_question_request(q))
        }
        sessions::ContentBlock::QuestionAnswer(a) => {
            ContentBlock::QuestionAnswer(from_api_question_answer(a))
        }
    }
}

pub fn from_api_message(v: sessions::Message) -> Message {
    Message {
        id: v.id,
        role: from_api_role(v.role),
        content: v.content.into_iter().map(from_api_content_block).collect(),
        created_at: parse_dt(&v.created_at),
        usage: v.usage.map(from_api_usage),
        stop_reason: v.stop_reason.map(from_api_stop_reason),
        provider_meta: Default::default(),
        origin: None,
    }
}

pub fn from_api_space(v: spaces::Space) -> SpaceMeta {
    SpaceMeta {
        id: v.id,
        name: v.name,
        created_at: parse_dt(&v.created_at),
        default_target: v.default_target.map(from_api_agent_target),
        default_thinking_level: v.default_thinking_level.map(from_api_thinking_level),
        computer_control_enabled: v.computer_control_enabled,
        computer_control_allowed_apps: v.computer_control_allowed_apps,
        tags: v.tags.unwrap_or_default(),
        workspace_dir: PathBuf::from(v.workspace_dir),
    }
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

pub fn from_api_agent_target(v: common::AgentTarget) -> AgentTarget {
    match v {
        common::AgentTarget::Native(n) => AgentTarget::Native {
            provider_id: n.provider_id,
            model_id: n.model_id,
        },
        common::AgentTarget::ClaudeCode(c) => AgentTarget::ClaudeCode { model: c.model },
        common::AgentTarget::Pi(p) => AgentTarget::Pi { model: p.model },
        common::AgentTarget::Agy(a) => AgentTarget::Agy { model: a.model },
    }
}

pub fn to_api_title_model_config(v: &TitleModelConfig) -> settings::TitleModelConfig {
    settings::TitleModelConfig::new(v.provider_id.clone(), v.model_id.clone())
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

pub fn to_api_external_agents_config(v: &ExternalAgentsConfig) -> settings::ExternalAgentsConfig {
    settings::ExternalAgentsConfig::new(
        to_api_external_agent_config(&v.claude_code),
        to_api_external_agent_config(&v.pi),
        Some(to_api_external_agent_config(&v.agy)),
    )
}

pub fn from_api_runtime_probe_info(
    v: settings::RuntimeProbeInfo,
) -> horsie_core::RuntimeProbeInfo {
    horsie_core::RuntimeProbeInfo {
        runtime_id: v.runtime_id,
        available: v.available,
        resolved_binary_path: v.resolved_binary_path,
        version: v.version,
        discovered_models: v.discovered_models,
        default_model: v.default_model,
        error: v.error,
    }
}

pub fn from_api_session(v: sessions::Session) -> SessionMeta {
    SessionMeta {
        id: v.id,
        space_id: v.space_id,
        parent_session_id: v.parent_session_id,
        parent_tool_call_id: v.parent_tool_call_id,
        title: v.title,
        created_at: parse_dt(&v.created_at),
        updated_at: parse_dt(&v.updated_at),
        provider_id: v.provider_id,
        model_id: v.model_id,
        target: from_api_agent_target(v.target),
        external_session_id: v.external_session_id,
        jsonl_path: PathBuf::new(),
        message_count: v.message_count as usize,
        archived_at: v.archived_at.as_deref().map(parse_dt),
    }
}

pub fn from_api_issue_label(v: issues::IssueLabel) -> horsie_core::IssueLabel {
    horsie_core::IssueLabel {
        id: v.id,
        space_id: v.space_id,
        name: v.name,
        color: v.color,
        description: v.description,
        created_at: parse_dt(&v.created_at),
    }
}

pub fn from_api_issue(v: issues::Issue) -> IssueMeta {
    IssueMeta {
        id: v.id,
        space_id: v.space_id,
        number: v.number,
        title: v.title,
        description: v.description,
        status: from_api_issue_status(v.status),
        position: v.position,
        assigned_bot_id: v.assigned_bot_id,
        image_paths: v.image_paths.into_iter().map(PathBuf::from).collect(),
        labels: v
            .labels
            .unwrap_or_default()
            .into_iter()
            .map(from_api_issue_label)
            .collect(),
        created_at: parse_dt(&v.created_at),
        updated_at: parse_dt(&v.updated_at),
    }
}

#[allow(dead_code)]
pub fn from_api_issue_comment(v: issues::IssueComment) -> IssueComment {
    IssueComment {
        id: v.id,
        issue_id: v.issue_id,
        author_type: v.author_type,
        author_id: v.author_id,
        author_name: v.author_name,
        body: v.body,
        created_at: parse_dt(&v.created_at),
    }
}

#[allow(dead_code)]
pub fn from_api_issue_link(v: issues::IssueSessionLink) -> IssueSessionLink {
    IssueSessionLink {
        id: v.id,
        issue_id: v.issue_id,
        session_id: v.session_id,
        is_bot: v.is_bot,
        session_title: v.session_title,
        session_archived: v.session_archived,
        message_id: v.message_id,
        source_kind: v.source_kind,
        snippet: v.snippet,
        created_at: parse_dt(&v.created_at),
    }
}

pub fn from_api_bot(v: bots::Bot) -> BotMeta {
    BotMeta {
        id: v.id,
        space_id: v.space_id,
        name: v.name,
        icon: v.icon,
        session_id: v.session_id,
        bot_dir: PathBuf::from(v.bot_dir),
        target: v.target.map(from_api_agent_target),
        thinking_level: from_api_thinking_level(v.thinking_level),
        auto_compact_threshold: v.auto_compact_threshold as usize,
        paused: v.paused,
        working_hours: BotWorkingHours {
            enabled: v.working_hours.enabled,
            start_at: v.working_hours.start_at,
            end_at: v.working_hours.end_at,
            days: v.working_hours.days.into_iter().map(|d| d as u8).collect(),
        },
        created_at: parse_dt(&v.created_at),
        updated_at: parse_dt(&v.updated_at),
        avatar_version: v.avatar_version,
    }
}

pub fn to_api_working_hours(v: &BotWorkingHours) -> bots::BotWorkingHours {
    bots::BotWorkingHours::new(
        v.enabled,
        v.start_at.clone(),
        v.end_at.clone(),
        v.days.iter().map(|&d| d as u32).collect(),
    )
}

pub fn from_api_inbox_severity(v: bots::InboxSeverity) -> InboxSeverity {
    match v {
        bots::InboxSeverity::Low => InboxSeverity::Low,
        bots::InboxSeverity::Info => InboxSeverity::Info,
        bots::InboxSeverity::Warning => InboxSeverity::Warning,
        bots::InboxSeverity::Urgent => InboxSeverity::Urgent,
    }
}

#[allow(dead_code)]
pub fn to_api_inbox_severity(v: InboxSeverity) -> bots::InboxSeverity {
    match v {
        InboxSeverity::Low => bots::InboxSeverity::Low,
        InboxSeverity::Info => bots::InboxSeverity::Info,
        InboxSeverity::Warning => bots::InboxSeverity::Warning,
        InboxSeverity::Urgent => bots::InboxSeverity::Urgent,
    }
}

pub fn from_api_inbox_message(v: bots::InboxMessage) -> InboxMessage {
    InboxMessage {
        id: v.id,
        bot_id: v.bot_id,
        source: v.source,
        event_type: v.event_type,
        severity: from_api_inbox_severity(v.severity),
        title: v.title,
        body: v.body,
        metadata_json: v.metadata_json,
        created_at: parse_dt(&v.created_at),
        notified_at: v.notified_at.as_deref().map(parse_dt),
        acked_at: v.acked_at.as_deref().map(parse_dt),
    }
}

pub fn from_api_bot_inbox_settings(v: bots::BotInboxSettings) -> BotInboxSettings {
    BotInboxSettings {
        bot_id: v.bot_id,
        immediate_min_severity: from_api_inbox_severity(v.immediate_min_severity),
        digest_interval_secs: v.digest_interval_secs,
        muted_event_types: v.muted_event_types,
        last_digest_at: v.last_digest_at.as_deref().map(parse_dt),
    }
}

pub fn from_api_schedule(v: bots::ScheduledTask) -> ScheduledTask {
    let kind = match v.kind {
        bots::ScheduleKind::Once => ScheduleKind::Once,
        bots::ScheduleKind::Interval(i) => ScheduleKind::Interval {
            interval_secs: i.interval_secs,
        },
        bots::ScheduleKind::Cron(c) => ScheduleKind::Cron {
            expr: c.expr,
            timezone: c.timezone,
        },
    };
    ScheduledTask {
        id: v.id,
        session_id: v.session_id,
        label: v.label,
        prompt: v.prompt,
        kind,
        next_run_at: v.next_run_at.as_deref().map(parse_dt),
        last_run_at: v.last_run_at.as_deref().map(parse_dt),
        run_count: v.run_count,
        max_runs: v.max_runs,
        enabled: v.enabled,
        paused_by_bot: v.paused_by_bot,
        severity: from_api_inbox_severity(v.severity),
        created_at: parse_dt(&v.created_at),
    }
}

pub fn from_api_plugin_info(v: settings::PluginInfo) -> DiscoveredPlugin {
    DiscoveredPlugin {
        id: v.id,
        is_direct: v.is_direct,
        is_custom: v.is_custom,
        name: v.name,
        version: v.version,
        description: v.description,
        author: v.author,
        root_dir: PathBuf::from(v.root_dir),
        enabled: v.enabled,
        skill_count: v.skill_count as usize,
        subagent_count: v.subagent_count as usize,
        hook_count: v.hook_count as usize,
        mcp_server_count: v.mcp_server_count as usize,
        skill_names: v.skill_names,
        subagent_names: v.subagent_names,
        hook_events: v.hook_events,
        mcp_server_names: v.mcp_server_names,
    }
}

pub fn from_api_mcp_snapshot(v: settings::McpServerSnapshot) -> McpServerSnapshot {
    let transport_kind: &'static str = match v.transport_kind.as_str() {
        "stdio" => "stdio",
        "http" => "http",
        "sse" => "sse",
        _ => "stdio",
    };
    let status = match v.status {
        settings::McpServerStatus::Connected => McpServerStatus::Connected,
        settings::McpServerStatus::Stopped => McpServerStatus::Stopped,
        settings::McpServerStatus::Error(err) => McpServerStatus::Error(err),
    };
    McpServerSnapshot {
        scope_id: v.scope_id,
        name: v.name,
        plugin_id: v.plugin_id,
        transport_kind,
        transport_detail: v.transport_detail,
        enabled: v.enabled,
        status,
        tool_count: v.tool_count as usize,
        tool_names: v.tool_names,
        secret_issue: v.secret_issue.map(|i| horsie_extensions::McpSecretIssue {
            space_id: i.space_id,
            name: i.name,
            code: i.code,
        }),
    }
}

pub fn from_api_stats(v: spaces::StatsSummary) -> MetricsSummary {
    MetricsSummary {
        total_turns: v.total_turns,
        total_input_tokens: v.total_input_tokens,
        total_output_tokens: v.total_output_tokens,
        total_cache_read_tokens: v.total_cache_read_tokens,
        total_cache_write_tokens: v.total_cache_write_tokens,
        total_estimated_cost_usd: v.total_estimated_cost_usd,
        sessions_created: v.sessions_created,
        sessions_completed: v.sessions_completed,
        issues_created: v.issues_created,
        issues_completed: v.issues_completed,
        avg_issue_cycle_time_secs: v.avg_issue_cycle_time_secs,
        by_model: v
            .by_model
            .into_iter()
            .map(|m| ModelUsageBreakdown {
                provider_id: m.provider_id,
                model_id: m.model_id,
                turns: m.turns,
                input_tokens: m.input_tokens,
                output_tokens: m.output_tokens,
                cache_read_tokens: m.cache_read_tokens,
                cache_write_tokens: m.cache_write_tokens,
                estimated_cost_usd: m.estimated_cost_usd,
            })
            .collect(),
        by_space: v
            .by_space
            .into_iter()
            .map(|s| SpaceUsageBreakdown {
                space_id: s.space_id,
                turns: s.turns,
                input_tokens: s.input_tokens,
                output_tokens: s.output_tokens,
                cache_read_tokens: s.cache_read_tokens,
                cache_write_tokens: s.cache_write_tokens,
                estimated_cost_usd: s.estimated_cost_usd,
                sessions_created: s.sessions_created,
                issues_completed: s.issues_completed,
            })
            .collect(),
        by_source: v
            .by_source
            .into_iter()
            .map(|s| SourceUsageBreakdown {
                is_bot: s.is_bot,
                turns: s.turns,
                input_tokens: s.input_tokens,
                output_tokens: s.output_tokens,
                cache_read_tokens: s.cache_read_tokens,
                cache_write_tokens: s.cache_write_tokens,
                estimated_cost_usd: s.estimated_cost_usd,
            })
            .collect(),
    }
}

/// Converts a `horsie_api::events::ServerEvent` into `Ok(AgentEvent)` for turn/broker events,
/// or `Err(ServerEvent)` for state-invalidation events (`SpacesUpdated`, `IssuesUpdated`, etc.).
pub fn from_api_server_event(
    event: events::ServerEvent,
) -> Result<AgentEvent, events::ServerEvent> {
    match event {
        events::ServerEvent::TurnStart(e) => Ok(AgentEvent::TurnStart {
            session_id: e.session_id,
        }),
        events::ServerEvent::MessageAdded(e) => Ok(AgentEvent::MessageAdded {
            session_id: e.session_id,
            message: from_api_message(e.message),
        }),
        events::ServerEvent::ThinkingDelta(e) => Ok(AgentEvent::ThinkingDelta {
            session_id: e.session_id,
            delta: e.delta,
        }),
        events::ServerEvent::TextDelta(e) => Ok(AgentEvent::TextDelta {
            session_id: e.session_id,
            delta: e.delta,
        }),
        events::ServerEvent::ToolCallStarted(e) => Ok(AgentEvent::ToolCallStarted {
            session_id: e.session_id,
            call: from_api_tool_call(e.call),
        }),
        events::ServerEvent::ToolCallFinished(e) => Ok(AgentEvent::ToolCallFinished {
            session_id: e.session_id,
            result: from_api_tool_result(e.result),
        }),
        events::ServerEvent::SubagentStarted(e) => Ok(AgentEvent::SubagentStarted {
            session_id: e.session_id,
            subagent_id: e.subagent_id,
            tool_call_id: e.tool_call_id,
            task: e.task,
            used: e.used as usize,
            limit: e.limit as usize,
        }),
        events::ServerEvent::SubagentFinished(e) => Ok(AgentEvent::SubagentFinished {
            session_id: e.session_id,
            subagent_id: e.subagent_id,
            tool_call_id: e.tool_call_id,
            title: e.title,
            summary: e.summary,
            stop_reason: from_api_stop_reason(e.stop_reason),
            steps: e.steps as usize,
            used: e.used as usize,
            limit: e.limit as usize,
            is_async: e.is_async,
        }),
        events::ServerEvent::QuestionAsked(e) => Ok(AgentEvent::QuestionAsked {
            request: from_api_question_request(e.request),
        }),
        events::ServerEvent::QuestionAnswered(e) => Ok(AgentEvent::QuestionAnswered {
            session_id: e.session_id,
            answer: from_api_question_answer(e.answer),
        }),
        events::ServerEvent::ApprovalRequested(e) => Ok(AgentEvent::ApprovalRequested {
            request: ApprovalRequest {
                id: e.request.id,
                session_id: e.request.session_id,
                tool_call_id: e.request.tool_call_id,
                tool_name: e.request.tool_name,
                arguments: e.request.arguments,
                reason: e.request.reason,
                source: from_api_policy_source(e.request.source),
            },
        }),
        events::ServerEvent::ApprovalResolved(e) => Ok(AgentEvent::ApprovalResolved {
            session_id: e.session_id,
            approval_id: e.approval_id,
            decision: from_api_approval_decision(e.decision),
        }),
        events::ServerEvent::ToolPolicyEvaluated(e) => Ok(AgentEvent::ToolPolicyEvaluated {
            session_id: e.session_id,
            tool_call_id: e.tool_call_id,
            tool_name: e.tool_name,
            verdict: from_api_policy_verdict(e.verdict),
            source: from_api_policy_source(e.source),
            reason: e.reason,
        }),
        events::ServerEvent::Interrupted(e) => Ok(AgentEvent::Interrupted {
            session_id: e.session_id,
        }),
        events::ServerEvent::TurnEnd(e) => Ok(AgentEvent::TurnEnd {
            session_id: e.session_id,
            stop_reason: from_api_stop_reason(e.stop_reason),
        }),
        events::ServerEvent::Error(e) => Ok(AgentEvent::Error {
            session_id: e.session_id,
            message: e.message,
        }),
        state_change => Err(state_change),
    }
}
