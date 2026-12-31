//! Server-side notification rules, payload formatting, and pluggable delivery channels
//! (Webhook, ntfy, APNs direct) (#HorsieDev/26).

use crate::bot_inbox_tool::{SessionTurnOutcome, WaitingForInputKind};
use crate::settings::SettingsService;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as B64_STANDARD, URL_SAFE_NO_PAD as B64_URL};
use chrono::Utc;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use horsie_core::{InboxMessage, InboxSeverity, ROOT_SPACE_ID, SessionMeta};
use horsie_extensions::{NotificationDeviceRecord, SessionStore};
use tokio::sync::Semaphore;

/// Maximum time allowed for a single channel HTTP request.
pub const CHANNEL_TIMEOUT: Duration = Duration::from_secs(10);

/// Upper bound on concurrent background notification dispatch tasks.
const MAX_IN_FLIGHT_DISPATCHES: usize = 32;

/// Maximum body characters kept in compact push payloads.
const MAX_PAYLOAD_BODY_CHARS: usize = 500;

/// Maximum title characters kept in compact push payloads.
const MAX_PAYLOAD_TITLE_CHARS: usize = 160;

fn default_true() -> bool {
    true
}

fn default_min_severity() -> InboxSeverity {
    InboxSeverity::Info
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationHeader {
    pub name: String,
    pub value: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    #[serde(default)]
    pub headers: Vec<NotificationHeader>,
}

impl fmt::Debug for WebhookChannelConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookChannelConfig")
            .field("enabled", &self.enabled)
            .field("url", &self.url)
            .field("secret_set", &self.secret.as_deref().is_some_and(|s| !s.is_empty()))
            .field("headers_count", &self.headers.len())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NtfyChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub server_url: String,
    #[serde(default)]
    pub topic: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

impl fmt::Debug for NtfyChannelConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NtfyChannelConfig")
            .field("enabled", &self.enabled)
            .field("server_url", &self.server_url)
            .field("topic", &self.topic)
            .field("token_set", &self.token.as_deref().is_some_and(|s| !s.is_empty()))
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApnsChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub key_id: String,
    #[serde(default)]
    pub team_id: String,
    #[serde(default)]
    pub bundle_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_env_var: Option<String>,
    #[serde(default)]
    pub sandbox: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceNotificationOverride {
    pub space_id: String,
    #[serde(default)]
    pub muted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_severity: Option<InboxSeverity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationEventRules {
    #[serde(default = "default_true")]
    pub session_failed: bool,
    #[serde(default = "default_true")]
    pub session_waiting_for_input: bool,
    #[serde(default = "default_true")]
    pub session_finished: bool,
    #[serde(default = "default_true")]
    pub session_finished_delegated_only: bool,
    #[serde(default)]
    pub session_interrupted: bool,
    #[serde(default = "default_true")]
    pub urgent_inbox: bool,
}

impl Default for NotificationEventRules {
    fn default() -> Self {
        Self {
            session_failed: true,
            session_waiting_for_input: true,
            session_finished: true,
            session_finished_delegated_only: true,
            session_interrupted: false,
            urgent_inbox: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_min_severity")]
    pub min_severity: InboxSeverity,
    #[serde(default)]
    pub rules: NotificationEventRules,
    #[serde(default)]
    pub space_overrides: Vec<SpaceNotificationOverride>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook: Option<WebhookChannelConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ntfy: Option<NtfyChannelConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apns: Option<ApnsChannelConfig>,
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_severity: default_min_severity(),
            rules: NotificationEventRules::default(),
            space_overrides: Vec::new(),
            webhook: None,
            ntfy: None,
            apns: None,
        }
    }
}

impl NotificationsConfig {
    /// Returns true if at least one delivery channel is enabled and minimally configured.
    pub fn has_enabled_channel(&self) -> bool {
        let webhook_ok = self
            .webhook
            .as_ref()
            .is_some_and(|w| w.enabled && !w.url.trim().is_empty());
        let ntfy_ok = self
            .ntfy
            .as_ref()
            .is_some_and(|n| n.enabled && !n.server_url.trim().is_empty() && !n.topic.trim().is_empty());
        let apns_ok = self
            .apns
            .as_ref()
            .is_some_and(|a| a.enabled && !a.key_id.trim().is_empty() && !a.team_id.trim().is_empty());
        webhook_ok || ntfy_ok || apns_ok
    }
}

/// Logical event kind evaluated against [`NotificationEventRules`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationEventKind {
    SessionFailed,
    SessionWaitingForInput,
    SessionFinished { is_delegated: bool },
    SessionInterrupted,
    UrgentInbox,
    BotMessageUser,
    Test,
}

impl NotificationEventKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::SessionFailed => "session_failed",
            Self::SessionWaitingForInput => "session_waiting_for_input",
            Self::SessionFinished { .. } => "session_finished",
            Self::SessionInterrupted => "session_interrupted",
            Self::UrgentInbox => "urgent_inbox",
            Self::BotMessageUser => "bot_message_user",
            Self::Test => "test",
        }
    }
}

/// Compact, E2E-encryptable notification payload delivered to channels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationPayload {
    pub event_type: String,
    pub severity: String,
    pub space_id: Option<String>,
    pub space_name: Option<String>,
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub title: String,
    pub body: String,
    pub timestamp: String,
}

/// Internal event ready for rule evaluation and delivery.
#[derive(Debug, Clone)]
pub struct NotificationEvent {
    pub kind: NotificationEventKind,
    pub severity: InboxSeverity,
    pub space_id: Option<String>,
    pub space_name: Option<String>,
    pub session_id: Option<String>,
    pub request_id: Option<String>,
    pub title: String,
    pub body: String,
}

impl NotificationEvent {
    pub fn to_payload(&self) -> NotificationPayload {
        NotificationPayload {
            event_type: self.kind.as_str().to_string(),
            severity: self.severity.as_str().to_string(),
            space_id: self.space_id.clone(),
            space_name: self.space_name.clone(),
            session_id: self.session_id.clone(),
            request_id: self.request_id.clone(),
            title: truncate_chars(&self.title, MAX_PAYLOAD_TITLE_CHARS),
            body: truncate_chars(&self.body, MAX_PAYLOAD_BODY_CHARS),
            timestamp: Utc::now().to_rfc3339(),
        }
    }
}

/// Per-channel delivery outcome (used by `POST /api/v1/notifications/test`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelDeliveryOutcome {
    pub channel: String,
    pub ok: bool,
    pub error: Option<String>,
}

/// Evaluates the shared event/severity/per-space rules independent of channel config.
pub fn evaluate_event_rules(config: &NotificationsConfig, event: &NotificationEvent) -> bool {
    if matches!(event.kind, NotificationEventKind::Test) {
        return true;
    }

    let mut effective_min_severity = config.min_severity;
    if let Some(ref sid) = event.space_id {
        if let Some(ov) = config.space_overrides.iter().find(|o| o.space_id == *sid) {
            if ov.muted {
                return false;
            }
            if let Some(min_sev) = ov.min_severity {
                effective_min_severity = min_sev;
            }
        }
    }

    if event.severity < effective_min_severity {
        return false;
    }

    match event.kind {
        NotificationEventKind::SessionFailed => config.rules.session_failed,
        NotificationEventKind::SessionWaitingForInput => config.rules.session_waiting_for_input,
        NotificationEventKind::SessionFinished { is_delegated } => {
            config.rules.session_finished
                && (!config.rules.session_finished_delegated_only || is_delegated)
        }
        NotificationEventKind::SessionInterrupted => config.rules.session_interrupted,
        NotificationEventKind::UrgentInbox => config.rules.urgent_inbox,
        NotificationEventKind::BotMessageUser => true,
        NotificationEventKind::Test => true,
    }
}

/// Evaluates whether `event` should be dispatched to remote channels under `config`.
pub fn should_notify(config: &NotificationsConfig, event: &NotificationEvent) -> bool {
    if matches!(event.kind, NotificationEventKind::Test) {
        return config.has_enabled_channel();
    }
    if !config.enabled || !config.has_enabled_channel() {
        return false;
    }
    evaluate_event_rules(config, event)
}

/// Evaluates whether `event` should be dispatched to a local in-process channel (such as
/// desktop macOS notifications) using the exact same server rules and per-space overrides.
pub fn should_notify_local(
    config: &NotificationsConfig,
    event: &NotificationEvent,
    local_channel_enabled: bool,
) -> bool {
    if !local_channel_enabled {
        return false;
    }
    evaluate_event_rules(config, event)
}

/// Redacts a device token for safe display in `GET /api/v1/notifications/devices`.
pub fn redact_device_token(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() <= 8 {
        return "****".to_string();
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}...{suffix}")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn sanitize_header_value(s: &str) -> String {
    s.chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

/// Local in-process notification sink (e.g. macOS desktop `UNUserNotificationCenter`).
#[derive(Clone)]
struct LocalNotificationHook {
    name: String,
    is_enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    deliver: Arc<dyn Fn(NotificationPayload, InboxSeverity) -> Result<(), String> + Send + Sync>,
}

/// Asynchronous, bounded notification dispatcher owned by `ServerState`.
pub struct NotificationDispatcher {
    settings: Arc<SettingsService>,
    store: Arc<SessionStore>,
    client: reqwest::Client,
    in_flight: Arc<Semaphore>,
    local_hook: std::sync::RwLock<Option<LocalNotificationHook>>,
}

impl NotificationDispatcher {
    pub fn new(settings: Arc<SettingsService>, store: Arc<SessionStore>) -> Arc<Self> {
        let client = reqwest::Client::builder()
            .timeout(CHANNEL_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Arc::new(Self {
            settings,
            store,
            client,
            in_flight: Arc::new(Semaphore::new(MAX_IN_FLIGHT_DISPATCHES)),
            local_hook: std::sync::RwLock::new(None),
        })
    }

    /// Registers a local in-process delivery hook (e.g. desktop native notifications) that
    /// receives events passing the server's notification rules.
    pub fn set_local_hook(
        &self,
        name: impl Into<String>,
        is_enabled: Arc<dyn Fn() -> bool + Send + Sync>,
        deliver: Arc<dyn Fn(NotificationPayload, InboxSeverity) -> Result<(), String> + Send + Sync>,
    ) {
        if let Ok(mut guard) = self.local_hook.write() {
            *guard = Some(LocalNotificationHook {
                name: name.into(),
                is_enabled,
                deliver,
            });
        }
    }

    /// Unregisters any local in-process delivery hook.
    pub fn clear_local_hook(&self) {
        if let Ok(mut guard) = self.local_hook.write() {
            *guard = None;
        }
    }

    fn active_local_hook(&self) -> Option<LocalNotificationHook> {
        self.local_hook
            .read()
            .ok()
            .and_then(|g| g.clone())
            .filter(|h| (h.is_enabled)())
    }

    fn space_name(&self, space_id: &str) -> Option<String> {
        self.store
            .get_space(space_id)
            .ok()
            .flatten()
            .map(|s| s.name)
    }

    fn should_skip_session(&self, session: &SessionMeta) -> bool {
        session.space_id == ROOT_SPACE_ID
            || session.archived_at.is_some()
            || session.parent_session_id.is_some()
            || self
                .store
                .get_bot_by_session_id(&session.id)
                .ok()
                .flatten()
                .is_some()
    }

    /// Dispatches a session turn outcome notification asynchronously if rules match.
    pub fn dispatch_session_turn_outcome(
        self: &Arc<Self>,
        session: &SessionMeta,
        outcome: &SessionTurnOutcome,
    ) {
        if self.should_skip_session(session) {
            return;
        }

        let (kind, severity, title, body) = match outcome {
            SessionTurnOutcome::Failed(err) => (
                NotificationEventKind::SessionFailed,
                InboxSeverity::Urgent,
                format!("Session failed: {}", session.title),
                err.clone(),
            ),
            SessionTurnOutcome::Finished => {
                let is_delegated = self
                    .store
                    .session_has_issue_links(&session.id)
                    .unwrap_or(false);
                (
                    NotificationEventKind::SessionFinished { is_delegated },
                    InboxSeverity::Info,
                    format!("Session finished: {}", session.title),
                    format!("Session '{}' completed its turn.", session.title),
                )
            }
            SessionTurnOutcome::Interrupted => (
                NotificationEventKind::SessionInterrupted,
                InboxSeverity::Info,
                format!("Session interrupted: {}", session.title),
                format!("Session '{}' was interrupted.", session.title),
            ),
        };

        let event = NotificationEvent {
            kind,
            severity,
            space_id: Some(session.space_id.clone()),
            space_name: self.space_name(&session.space_id),
            session_id: Some(session.id.clone()),
            request_id: None,
            title,
            body,
        };
        self.dispatch(event);
    }

    /// Dispatches a `session_waiting_for_input` notification asynchronously if rules match.
    /// Fires for all non-archived top-level sessions (root bot, space maintainers, and coding
    /// sessions) because approvals and `ask_user` questions always require human attention.
    pub fn dispatch_waiting_for_input(
        self: &Arc<Self>,
        session: &SessionMeta,
        kind: &WaitingForInputKind,
    ) {
        if session.archived_at.is_some() || session.parent_session_id.is_some() {
            return;
        }
        self.dispatch_waiting_for_input_target(&session.space_id, &session.id, &session.title, kind);
    }

    /// Dispatches a `session_waiting_for_input` notification for an explicit `(space_id, session_id, title)`
    /// target (used e.g. for the built-in root bot session when no `sessions` row exists yet).
    pub fn dispatch_waiting_for_input_target(
        self: &Arc<Self>,
        space_id: &str,
        session_id: &str,
        session_title: &str,
        kind: &WaitingForInputKind,
    ) {
        let (request_id, title, body) = match kind {
            WaitingForInputKind::Approval {
                request_id,
                tool_name,
                reason,
                brief,
            } => {
                let trimmed = brief.trim();
                let body = if trimmed.is_empty() || trimmed == tool_name {
                    format!("Waiting for approval: `{tool_name}` ({reason})")
                } else {
                    format!("Waiting for approval: `{tool_name}` ({reason})\n{trimmed}")
                };
                (
                    request_id.clone(),
                    format!("Approval needed: {session_title}"),
                    body,
                )
            }
            WaitingForInputKind::Question { request_id, prompt } => (
                request_id.clone(),
                format!("Question waiting: {session_title}"),
                prompt.clone(),
            ),
        };

        let event = NotificationEvent {
            kind: NotificationEventKind::SessionWaitingForInput,
            severity: InboxSeverity::Urgent,
            space_id: Some(space_id.to_string()),
            space_name: self.space_name(space_id),
            session_id: Some(session_id.to_string()),
            request_id: Some(request_id),
            title,
            body,
        };
        self.dispatch(event);
    }

    /// Dispatches an `urgent_inbox` notification asynchronously if rules match.
    pub fn dispatch_urgent_inbox(self: &Arc<Self>, space_id: &str, msg: &InboxMessage) {
        if msg.severity < InboxSeverity::Urgent {
            return;
        }
        // Avoid double-notifying events already dispatched directly from session hooks.
        if matches!(
            msg.event_type.as_str(),
            "session_failed" | "session_waiting_for_input"
        ) {
            return;
        }

        let space_opt = if space_id.trim().is_empty() {
            None
        } else {
            Some(space_id.to_string())
        };
        let space_name = space_opt.as_deref().and_then(|sid| self.space_name(sid));
        let event = NotificationEvent {
            kind: NotificationEventKind::UrgentInbox,
            severity: msg.severity,
            space_id: space_opt,
            space_name,
            session_id: None,
            request_id: None,
            title: msg.title.clone(),
            body: msg.body.clone(),
        };
        self.dispatch(event);
    }

    /// Dispatches a direct bot-to-user message notification asynchronously when severity is
    /// `warning` or `urgent` (respecting server notification rules, per-space overrides, and
    /// configured local/remote channels).
    pub fn dispatch_bot_message_user(
        self: &Arc<Self>,
        item: &horsie_extensions::CommsFeedItemRecord,
        severity: InboxSeverity,
    ) {
        if severity < InboxSeverity::Warning {
            return;
        }
        let title = match item
            .subject
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(subj) => format!("{}: {subj}", item.sender_name),
            None => format!("Message from {}", item.sender_name),
        };
        let event = NotificationEvent {
            kind: NotificationEventKind::BotMessageUser,
            severity,
            space_id: item.sender_space_id.clone(),
            space_name: item
                .sender_space_name
                .clone()
                .or_else(|| Some(item.sender_name.clone())),
            session_id: item.recipient_session_id.clone(),
            request_id: None,
            title,
            body: item.body.clone(),
        };
        self.dispatch(event);
    }

    /// Evaluates rules and spawns a bounded, non-blocking background delivery task.
    pub fn dispatch(self: &Arc<Self>, event: NotificationEvent) {
        let config = self.settings.read(|s| s.notifications.clone());
        let send_remote = should_notify(&config, &event);
        let local_hook = self.active_local_hook();
        let send_local = should_notify_local(&config, &event, local_hook.is_some());
        if !send_remote && !send_local {
            return;
        }

        let Ok(permit) = self.in_flight.clone().try_acquire_owned() else {
            tracing::warn!(
                event_type = event.kind.as_str(),
                "notification dispatcher saturated; dropping notification"
            );
            return;
        };

        let payload = event.to_payload();
        let severity = event.severity;
        let client = self.client.clone();
        let store = self.store.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if send_local {
                if let Some(hook) = local_hook {
                    if let Err(err) = (hook.deliver)(payload.clone(), severity) {
                        tracing::warn!(
                            channel = %hook.name,
                            event_type = %payload.event_type,
                            error = %err,
                            "local notification channel delivery failed"
                        );
                    }
                }
            }
            if send_remote {
                let results = deliver_to_channels(&client, &store, &config, &payload, severity).await;
                for res in results {
                    if !res.ok {
                        tracing::warn!(
                            channel = %res.channel,
                            event_type = %payload.event_type,
                            error = %res.error.as_deref().unwrap_or("unknown error"),
                            "notification channel delivery failed"
                        );
                    }
                }
            }
        });
    }

    /// Sends a test notification to all enabled channels and returns per-channel results.
    pub async fn send_test(
        &self,
        title: Option<String>,
        body: Option<String>,
    ) -> Vec<ChannelDeliveryOutcome> {
        let config = self.settings.read(|s| s.notifications.clone());
        let event = NotificationEvent {
            kind: NotificationEventKind::Test,
            severity: InboxSeverity::Info,
            space_id: None,
            space_name: None,
            session_id: None,
            request_id: None,
            title: title
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| "Horsie Test Notification".to_string()),
            body: body
                .filter(|b| !b.trim().is_empty())
                .unwrap_or_else(|| "This is a test notification from Horsie.".to_string()),
        };
        let payload = event.to_payload();
        let mut outcomes =
            deliver_to_channels(&self.client, &self.store, &config, &payload, event.severity).await;
        if let Some(hook) = self.active_local_hook() {
            let res = (hook.deliver)(payload, event.severity);
            outcomes.push(match res {
                Ok(()) => ChannelDeliveryOutcome {
                    channel: hook.name,
                    ok: true,
                    error: None,
                },
                Err(err) => ChannelDeliveryOutcome {
                    channel: hook.name,
                    ok: false,
                    error: Some(err),
                },
            });
        }
        outcomes
    }
}

async fn deliver_to_channels(
    client: &reqwest::Client,
    store: &SessionStore,
    config: &NotificationsConfig,
    payload: &NotificationPayload,
    severity: InboxSeverity,
) -> Vec<ChannelDeliveryOutcome> {
    let mut futs = Vec::new();

    if let Some(ref webhook) = config.webhook {
        if webhook.enabled {
            let client = client.clone();
            let webhook = webhook.clone();
            let payload = payload.clone();
            futs.push(tokio::spawn(async move {
                let res = tokio::time::timeout(
                    CHANNEL_TIMEOUT,
                    send_webhook(&client, &webhook, &payload),
                )
                .await;
                outcome_from_timeout("webhook", res)
            }));
        }
    }

    if let Some(ref ntfy) = config.ntfy {
        if ntfy.enabled {
            let client = client.clone();
            let ntfy = ntfy.clone();
            let payload = payload.clone();
            futs.push(tokio::spawn(async move {
                let res = tokio::time::timeout(
                    CHANNEL_TIMEOUT,
                    send_ntfy(&client, &ntfy, &payload, severity),
                )
                .await;
                outcome_from_timeout("ntfy", res)
            }));
        }
    }

    if let Some(ref apns) = config.apns {
        if apns.enabled {
            let client = client.clone();
            let apns = apns.clone();
            let payload = payload.clone();
            let devices = store.list_notification_devices().unwrap_or_default();
            futs.push(tokio::spawn(async move {
                let res = tokio::time::timeout(
                    CHANNEL_TIMEOUT,
                    send_apns(&client, &apns, &devices, &payload, severity, None),
                )
                .await;
                outcome_from_timeout("apns", res)
            }));
        }
    }

    let mut outcomes = Vec::with_capacity(futs.len());
    for handle in futs {
        match handle.await {
            Ok(outcome) => outcomes.push(outcome),
            Err(join_err) => outcomes.push(ChannelDeliveryOutcome {
                channel: "unknown".to_string(),
                ok: false,
                error: Some(format!("delivery task panicked: {join_err}")),
            }),
        }
    }
    outcomes
}

fn outcome_from_timeout(
    channel: &str,
    res: Result<Result<(), String>, tokio::time::error::Elapsed>,
) -> ChannelDeliveryOutcome {
    match res {
        Ok(Ok(())) => ChannelDeliveryOutcome {
            channel: channel.to_string(),
            ok: true,
            error: None,
        },
        Ok(Err(err)) => ChannelDeliveryOutcome {
            channel: channel.to_string(),
            ok: false,
            error: Some(err),
        },
        Err(_) => ChannelDeliveryOutcome {
            channel: channel.to_string(),
            ok: false,
            error: Some(format!("timed out after {}s", CHANNEL_TIMEOUT.as_secs())),
        },
    }
}

async fn send_webhook(
    client: &reqwest::Client,
    cfg: &WebhookChannelConfig,
    payload: &NotificationPayload,
) -> Result<(), String> {
    let url = cfg.url.trim();
    if url.is_empty() {
        return Err("webhook url is empty".to_string());
    }

    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

    let mut has_auth_header = false;
    for h in &cfg.headers {
        let name = HeaderName::from_bytes(h.name.trim().as_bytes())
            .map_err(|_| format!("invalid custom header name '{}'", h.name))?;
        if name == AUTHORIZATION {
            has_auth_header = true;
        }
        let val = HeaderValue::from_str(&sanitize_header_value(&h.value))
            .map_err(|_| format!("invalid custom header value for '{}'", h.name))?;
        headers.insert(name, val);
    }

    if !has_auth_header {
        if let Some(secret) = cfg.secret.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let val = HeaderValue::from_str(&format!("Bearer {secret}"))
                .map_err(|_| "webhook secret contains invalid header characters".to_string())?;
            headers.insert(AUTHORIZATION, val);
        }
    }

    let resp = client
        .post(url)
        .headers(headers)
        .json(payload)
        .send()
        .await
        .map_err(|e| format!("webhook request failed: {}", e.without_url()))?;

    if !resp.status().is_success() {
        return Err(format!("webhook returned HTTP {}", resp.status().as_u16()));
    }
    Ok(())
}

async fn send_ntfy(
    client: &reqwest::Client,
    cfg: &NtfyChannelConfig,
    payload: &NotificationPayload,
    severity: InboxSeverity,
) -> Result<(), String> {
    let base = cfg.server_url.trim().trim_end_matches('/');
    let topic = cfg.topic.trim().trim_start_matches('/');
    if base.is_empty() || topic.is_empty() {
        return Err("ntfy server_url and topic are required".to_string());
    }
    let url = format!("{base}/{topic}");

    let priority = match severity {
        InboxSeverity::Urgent => "5",
        InboxSeverity::Warning => "4",
        InboxSeverity::Info => "3",
        InboxSeverity::Low => "2",
    };

    let mut headers = HeaderMap::new();
    if let Ok(title_val) = HeaderValue::from_str(&sanitize_header_value(&payload.title)) {
        headers.insert(HeaderName::from_static("title"), title_val);
    }
    headers.insert(
        HeaderName::from_static("priority"),
        HeaderValue::from_static(priority),
    );
    if let Ok(tags_val) = HeaderValue::from_str(&sanitize_header_value(&payload.event_type)) {
        headers.insert(HeaderName::from_static("tags"), tags_val);
    }
    if let Some(token) = cfg.token.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let val = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| "ntfy token contains invalid header characters".to_string())?;
        headers.insert(AUTHORIZATION, val);
    }

    let body = if payload.body.is_empty() {
        payload.title.clone()
    } else {
        payload.body.clone()
    };

    let resp = client
        .post(&url)
        .headers(headers)
        .body(body)
        .send()
        .await
        .map_err(|e| format!("ntfy request failed: {}", e.without_url()))?;

    if !resp.status().is_success() {
        return Err(format!("ntfy returned HTTP {}", resp.status().as_u16()));
    }
    Ok(())
}

fn load_apns_private_key_pem(cfg: &ApnsChannelConfig) -> Result<String, String> {
    if let Some(path) = cfg.key_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read APNs key_path '{path}': {e}"));
    }
    if let Some(env_var) = cfg
        .key_env_var
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return std::env::var(env_var)
            .map_err(|_| format!("APNs key env var '{env_var}' is not set"));
    }
    Err("APNs key_path or key_env_var is not configured".to_string())
}

fn parse_pkcs8_pem(pem: &str) -> Result<Vec<u8>, String> {
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("-----"))
        .collect();
    if body.is_empty() {
        return Err("APNs private key PEM is empty".to_string());
    }
    B64_STANDARD
        .decode(body.as_bytes())
        .map_err(|_| "failed to base64-decode APNs private key PEM".to_string())
}

/// Signs an APNs ES256 provider authentication JWT using a PKCS#8 P-256 `.p8` key.
pub fn sign_apns_jwt(
    key_id: &str,
    team_id: &str,
    pem: &str,
    iat_secs: u64,
) -> Result<String, String> {
    if key_id.trim().is_empty() || team_id.trim().is_empty() {
        return Err("APNs key_id and team_id are required".to_string());
    }
    let der = parse_pkcs8_pem(pem)?;
    let rng = SystemRandom::new();
    let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &der, &rng)
        .map_err(|_| "invalid APNs PKCS#8 ES256 private key".to_string())?;

    let header_json = serde_json::json!({
        "alg": "ES256",
        "kid": key_id.trim(),
    })
    .to_string();
    let claims_json = serde_json::json!({
        "iss": team_id.trim(),
        "iat": iat_secs,
    })
    .to_string();

    let signing_input = format!(
        "{}.{}",
        B64_URL.encode(header_json.as_bytes()),
        B64_URL.encode(claims_json.as_bytes())
    );
    let sig = key_pair
        .sign(&rng, signing_input.as_bytes())
        .map_err(|_| "failed to sign APNs ES256 JWT".to_string())?;
    Ok(format!("{signing_input}.{}", B64_URL.encode(sig.as_ref())))
}

/// How long a signed APNs provider token is reused. Apple accepts a token for up to 60
/// minutes and rejects refreshing it more often than every 20 minutes
/// (`TooManyProviderTokenUpdates`), so signing a new one per push is both wasteful and liable
/// to be throttled; 50 minutes stays safely inside both limits.
pub const APNS_JWT_TTL_SECS: u64 = 50 * 60;

/// Process-wide cache of the current APNs provider token.
pub struct ApnsJwtCache {
    entry: std::sync::Mutex<Option<CachedApnsJwt>>,
}

struct CachedApnsJwt {
    /// Key id, team id and SHA-256 of the key PEM: a changed key or team never reuses a token.
    identity: (String, String, Vec<u8>),
    iat_secs: u64,
    token: String,
}

impl Default for ApnsJwtCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ApnsJwtCache {
    pub const fn new() -> Self {
        Self {
            entry: std::sync::Mutex::new(None),
        }
    }

    /// Returns the cached token for this key if it was signed less than [`APNS_JWT_TTL_SECS`]
    /// ago, otherwise signs (and caches) a new one with `iat = now_secs`.
    pub fn get_or_sign(
        &self,
        key_id: &str,
        team_id: &str,
        pem: &str,
        now_secs: u64,
    ) -> Result<String, String> {
        let identity = (
            key_id.trim().to_string(),
            team_id.trim().to_string(),
            ring::digest::digest(&ring::digest::SHA256, pem.as_bytes())
                .as_ref()
                .to_vec(),
        );
        let mut entry = self.entry.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = entry.as_ref()
            && cached.identity == identity
            && now_secs >= cached.iat_secs
            && now_secs - cached.iat_secs < APNS_JWT_TTL_SECS
        {
            return Ok(cached.token.clone());
        }
        let token = sign_apns_jwt(key_id, team_id, pem, now_secs)?;
        *entry = Some(CachedApnsJwt {
            identity,
            iat_secs: now_secs,
            token: token.clone(),
        });
        Ok(token)
    }

    /// Drops the cached token (e.g. APNs rejected it), so the next push signs a fresh one.
    pub fn invalidate(&self) {
        *self.entry.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

static APNS_JWT_CACHE: ApnsJwtCache = ApnsJwtCache::new();

async fn send_apns(
    client: &reqwest::Client,
    cfg: &ApnsChannelConfig,
    devices: &[NotificationDeviceRecord],
    payload: &NotificationPayload,
    severity: InboxSeverity,
    host_override: Option<&str>,
) -> Result<(), String> {
    if devices.is_empty() {
        return Err("no registered devices for APNs".to_string());
    }

    let pem = load_apns_private_key_pem(cfg)?;
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let jwt = APNS_JWT_CACHE.get_or_sign(&cfg.key_id, &cfg.team_id, &pem, now_secs)?;

    let host = host_override.unwrap_or(if cfg.sandbox {
        "https://api.sandbox.push.apple.com"
    } else {
        "https://api.push.apple.com"
    });
    let apns_priority = match severity {
        InboxSeverity::Urgent | InboxSeverity::Warning => "10",
        InboxSeverity::Info | InboxSeverity::Low => "5",
    };

    let body = serde_json::json!({
        "aps": {
            "alert": {
                "title": payload.title,
                "body": payload.body,
            },
            "sound": "default",
        },
        "ti": payload,
    });

    let mut failures = Vec::new();
    for dev in devices {
        let topic = if cfg.bundle_id.trim().is_empty() {
            dev.app_id.as_str()
        } else {
            cfg.bundle_id.trim()
        };
        let url = format!("{}/3/device/{}", host.trim_end_matches('/'), dev.token);
        let resp = client
            .post(&url)
            .header(AUTHORIZATION, format!("bearer {jwt}"))
            .header("apns-topic", topic)
            .header("apns-push-type", "alert")
            .header("apns-priority", apns_priority)
            .json(&body)
            .send()
            .await;

        match resp {
            Ok(r) if r.status().is_success() => {}
            Ok(r) => {
                // 403 covers `ExpiredProviderToken` / `InvalidProviderToken`: sign anew next time.
                if r.status() == reqwest::StatusCode::FORBIDDEN {
                    APNS_JWT_CACHE.invalidate();
                }
                failures.push(format!(
                    "device {} returned HTTP {}",
                    redact_device_token(&dev.token),
                    r.status().as_u16()
                ));
            }
            Err(e) => failures.push(format!(
                "device {} request failed: {}",
                redact_device_token(&dev.token),
                e.without_url()
            )),
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{ECDSA_P256_SHA256_FIXED, KeyPair, UnparsedPublicKey};

    fn config_with_webhook() -> NotificationsConfig {
        NotificationsConfig {
            enabled: true,
            webhook: Some(WebhookChannelConfig {
                enabled: true,
                url: "http://127.0.0.1:9999/hook".to_string(),
                secret: None,
                headers: vec![],
            }),
            ..Default::default()
        }
    }

    fn make_event(
        kind: NotificationEventKind,
        severity: InboxSeverity,
        space_id: Option<&str>,
    ) -> NotificationEvent {
        NotificationEvent {
            kind,
            severity,
            space_id: space_id.map(str::to_string),
            space_name: Some("Alpha".to_string()),
            session_id: Some("sess-1".to_string()),
            request_id: None,
            title: "Title".to_string(),
            body: "Body".to_string(),
        }
    }

    #[test]
    fn rule_evaluation_defaults_mute_and_severity() {
        // Default config is disabled.
        let default_cfg = NotificationsConfig::default();
        assert!(!should_notify(
            &default_cfg,
            &make_event(
                NotificationEventKind::SessionFailed,
                InboxSeverity::Urgent,
                Some("sp-1"),
            )
        ));

        // Enabled with webhook: failures, waiting, urgent_inbox, and delegated finishes fire;
        // non-delegated finishes and interrupts do not.
        let mut cfg = config_with_webhook();
        assert!(should_notify(
            &cfg,
            &make_event(
                NotificationEventKind::SessionFailed,
                InboxSeverity::Urgent,
                Some("sp-1"),
            )
        ));
        assert!(should_notify(
            &cfg,
            &make_event(
                NotificationEventKind::SessionWaitingForInput,
                InboxSeverity::Urgent,
                Some("sp-1"),
            )
        ));
        assert!(should_notify(
            &cfg,
            &make_event(
                NotificationEventKind::SessionFinished { is_delegated: true },
                InboxSeverity::Info,
                Some("sp-1"),
            )
        ));
        assert!(!should_notify(
            &cfg,
            &make_event(
                NotificationEventKind::SessionFinished {
                    is_delegated: false
                },
                InboxSeverity::Info,
                Some("sp-1"),
            )
        ));
        assert!(!should_notify(
            &cfg,
            &make_event(
                NotificationEventKind::SessionInterrupted,
                InboxSeverity::Info,
                Some("sp-1"),
            )
        ));
        assert!(should_notify(
            &cfg,
            &make_event(
                NotificationEventKind::UrgentInbox,
                InboxSeverity::Urgent,
                Some("sp-1"),
            )
        ));

        // Per-space mute suppresses even urgent events.
        cfg.space_overrides.push(SpaceNotificationOverride {
            space_id: "sp-muted".to_string(),
            muted: true,
            min_severity: None,
        });
        assert!(!should_notify(
            &cfg,
            &make_event(
                NotificationEventKind::SessionFailed,
                InboxSeverity::Urgent,
                Some("sp-muted"),
            )
        ));

        // Per-space severity override raises threshold for that space only.
        cfg.space_overrides.push(SpaceNotificationOverride {
            space_id: "sp-strict".to_string(),
            muted: false,
            min_severity: Some(InboxSeverity::Urgent),
        });
        assert!(!should_notify(
            &cfg,
            &make_event(
                NotificationEventKind::SessionFinished { is_delegated: true },
                InboxSeverity::Info,
                Some("sp-strict"),
            )
        ));
        assert!(should_notify(
            &cfg,
            &make_event(
                NotificationEventKind::SessionFailed,
                InboxSeverity::Urgent,
                Some("sp-strict"),
            )
        ));

        // Global severity threshold applies to spaces without an override.
        cfg.min_severity = InboxSeverity::Warning;
        assert!(!should_notify(
            &cfg,
            &make_event(
                NotificationEventKind::SessionFinished { is_delegated: true },
                InboxSeverity::Info,
                Some("sp-1"),
            )
        ));
    }

    #[test]
    fn apns_jwt_cache_reuses_token_within_ttl_and_resigns_after() {
        let rng = SystemRandom::new();
        let new_pem = || {
            let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
                .expect("generate p256 pkcs8");
            format!(
                "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
                B64_STANDARD.encode(pkcs8.as_ref())
            )
        };
        let pem = new_pem();
        let cache = ApnsJwtCache::new();
        let t0 = 1_700_000_000;

        let first = cache.get_or_sign("KEY1", "TEAM1", &pem, t0).unwrap();
        // ES256 signatures are randomized, so an equal token proves it was reused, not re-signed.
        let again = cache
            .get_or_sign("KEY1", "TEAM1", &pem, t0 + APNS_JWT_TTL_SECS - 1)
            .unwrap();
        assert_eq!(first, again, "token must be reused within the TTL");

        let expired = cache
            .get_or_sign("KEY1", "TEAM1", &pem, t0 + APNS_JWT_TTL_SECS)
            .unwrap();
        assert_ne!(first, expired, "token must be re-signed once the TTL elapses");
        let claims: serde_json::Value = serde_json::from_slice(
            &B64_URL
                .decode(expired.split('.').nth(1).unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(claims["iat"], t0 + APNS_JWT_TTL_SECS);

        // A different key id, team, or key never gets another identity's token.
        let now = t0 + APNS_JWT_TTL_SECS + 1;
        let cached = cache.get_or_sign("KEY1", "TEAM1", &pem, now).unwrap();
        assert_eq!(cached, expired);
        assert_ne!(cache.get_or_sign("KEY2", "TEAM1", &pem, now).unwrap(), cached);
        let other_key = cache.get_or_sign("KEY2", "TEAM1", &new_pem(), now).unwrap();
        assert_ne!(
            cache.get_or_sign("KEY2", "TEAM1", &pem, now).unwrap(),
            other_key
        );

        // A clock that went backwards, or an explicit invalidation, re-signs.
        let fresh = cache.get_or_sign("KEY2", "TEAM1", &pem, now).unwrap();
        assert_ne!(cache.get_or_sign("KEY2", "TEAM1", &pem, now - 10).unwrap(), fresh);
        let current = cache.get_or_sign("KEY2", "TEAM1", &pem, now - 10).unwrap();
        cache.invalidate();
        assert_ne!(cache.get_or_sign("KEY2", "TEAM1", &pem, now - 10).unwrap(), current);
    }

    #[test]
    fn redact_device_token_masks_middle() {
        assert_eq!(redact_device_token("short"), "****");
        assert_eq!(redact_device_token("12345678"), "****");
        assert_eq!(redact_device_token("abcdef1234567890"), "abcd...7890");
    }

    #[test]
    fn apns_es256_jwt_signing_and_verification() {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .expect("generate p256 pkcs8");
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            B64_STANDARD.encode(pkcs8.as_ref())
        );

        let jwt = sign_apns_jwt("KEY1234567", "TEAM123456", &pem, 1_700_000_000)
            .expect("sign apns jwt");
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);

        let header: serde_json::Value =
            serde_json::from_slice(&B64_URL.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["alg"], "ES256");
        assert_eq!(header["kid"], "KEY1234567");

        let claims: serde_json::Value =
            serde_json::from_slice(&B64_URL.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims["iss"], "TEAM123456");
        assert_eq!(claims["iat"], 1_700_000_000);

        let key_pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
                .unwrap();
        let pub_key = UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, key_pair.public_key().as_ref());
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let sig_bytes = B64_URL.decode(parts[2]).unwrap();
        pub_key
            .verify(signing_input.as_bytes(), &sig_bytes)
            .expect("ES256 JWT signature must verify");
    }

    #[test]
    fn apns_missing_key_fails_cleanly() {
        let cfg = ApnsChannelConfig {
            enabled: true,
            key_id: "K1".to_string(),
            team_id: "T1".to_string(),
            bundle_id: "com.example.ti".to_string(),
            key_path: Some("/nonexistent/path/AuthKey_K1.p8".to_string()),
            key_env_var: None,
            sandbox: true,
        };
        let err = load_apns_private_key_pem(&cfg).unwrap_err();
        assert!(err.contains("failed to read APNs key_path"));
    }

    #[test]
    fn local_channel_reuses_server_rules_without_remote_channels() {
        let mut cfg = NotificationsConfig::default();
        // Default config has no remote channels and enabled == false,
        // yet local channel evaluates the exact same server rules.
        assert!(!should_notify_local(
            &cfg,
            &make_event(
                NotificationEventKind::SessionFailed,
                InboxSeverity::Urgent,
                Some("sp-1"),
            ),
            false,
        ));
        assert!(should_notify_local(
            &cfg,
            &make_event(
                NotificationEventKind::SessionFailed,
                InboxSeverity::Urgent,
                Some("sp-1"),
            ),
            true,
        ));
        assert!(!should_notify_local(
            &cfg,
            &make_event(
                NotificationEventKind::SessionFinished {
                    is_delegated: false,
                },
                InboxSeverity::Info,
                Some("sp-1"),
            ),
            true,
        ));
        assert!(should_notify_local(
            &cfg,
            &make_event(
                NotificationEventKind::SessionFinished { is_delegated: true },
                InboxSeverity::Info,
                Some("sp-1"),
            ),
            true,
        ));

        // Space mute suppresses local channel too.
        cfg.space_overrides.push(SpaceNotificationOverride {
            space_id: "sp-muted".to_string(),
            muted: true,
            min_severity: None,
        });
        assert!(!should_notify_local(
            &cfg,
            &make_event(
                NotificationEventKind::SessionFailed,
                InboxSeverity::Urgent,
                Some("sp-muted"),
            ),
            true,
        ));

        // Disabling a rule suppresses local channel too.
        cfg.rules.session_waiting_for_input = false;
        assert!(!should_notify_local(
            &cfg,
            &make_event(
                NotificationEventKind::SessionWaitingForInput,
                InboxSeverity::Urgent,
                Some("sp-1"),
            ),
            true,
        ));
    }
}
