//! Typed Fluorite HTTP/SSE client for `ti-server`.

pub mod error;
pub mod sse;
pub mod transport;

pub use error::{ClientError, ClientResult};
pub use horsie_api;
pub use sse::{ConnectionState, EventSubscription, StreamItem};
pub use transport::{
    ClientTransport, IN_PROCESS_BASE_URL, InProcessTransport, TransportByteStream,
    TransportRequest, TransportResponse, TransportStreamResponse,
};

use horsie_api::bots::{
    AckInboxRequest, AckInboxResponse, AgentMdResponse, Bot, BotInboxSettings, BotListResponse,
    CreateBotRequest, CreateScheduleRequest, InboxMessage, InboxMessageListResponse,
    ScheduleListResponse, ScheduledTask, UpdateAgentMdRequest, UpdateBotInboxSettingsRequest,
    UpdateBotRequest,
};
use horsie_api::common::{HealthResponse, MemoryFilesResponse, OkResponse};
use horsie_api::comms::{
    CommsAttachment, CommsFeedItem, CommsFeedResponse, InterSpaceMessage,
    InterSpaceMessageListResponse, SendCommsMessageRequest, SendCommsMessageResponse,
    UploadCommsAttachmentResponse,
};
use horsie_api::events::{
    BrokerSubmitResponse, SubmitApprovalDecisionRequest, SubmitQuestionAnswerRequest,
};
use horsie_api::issues::{
    CreateIssueCommentRequest, CreateIssueLabelRequest, CreateIssueLinkRequest, CreateIssueRequest,
    Issue, IssueComment, IssueCommentListResponse, IssueDetail, IssueLabel,
    IssueLabelListResponse, IssueLinkListResponse, IssueListResponse, IssueSessionLink,
    MoveIssueRequest, ReorderIssueRequest, SetIssueLabelsRequest, SpaceBoardResponse,
    UpdateIssueLabelRequest, UpdateIssueRequest,
};
use horsie_api::pages::{
    Page, PageListResponse, PageResponseEntry, PageSummary, SavePageResponsesRequest,
    SubmitPageRequest, SubmitPageResponse,
};
use horsie_api::secrets::{
    McpSecret, McpSecretAuditResponse, McpSecretListResponse, SetMcpSecretCommandRequest,
    SetMcpSecretValueRequest, TestMcpSecretResponse, UpsertMcpSecretRequest,
};
use horsie_api::user_inbox::{
    AcknowledgeUserInboxItemRequest, AnswerUserInboxItemRequest, ResolveUserInboxItemRequest,
    UserInboxItem, UserInboxListResponse,
};
use horsie_api::sessions::{
    CompactSessionRequest, CompactSessionResponse, CreateSessionRequest, ForkSessionRequest,
    InterruptSessionResponse, MessageListResponse, SendMessageRequest, SendMessageResponse,
    Session, SessionListResponse, SessionUsageSummary, SessionViewResponse, UpdateSessionRequest,
    UploadAttachmentResponse,
};
use horsie_api::settings::{
    AgyAuthStatus, ClaudeCodeAuthStatus, CreateCustomProviderRequest, CustomProviderKind,
    DiscoverModelsRequest,
    DiscoverModelsResponse, InstallPluginRequest, InstallPluginResponse, McpServerListResponse,
    McpServerSnapshot, PluginInfo, PluginListResponse, ProbeExternalAgentsResponse,
    ProviderAuthTestResponse, ProviderConfig, ProviderConfigListResponse, ProviderInfo,
    ProviderListResponse, ProviderModelRequest, RuntimeProbeInfo, SetPluginEnabledRequest,
    Settings, StartAgySignInResponse, StartClaudeCodeSignInResponse, SubmitAgySignInCodeRequest,
    SubmitClaudeCodeSignInCodeRequest, UpdateProviderConfigRequest, UpdateSettingsRequest,
};
use horsie_api::spaces::{
    CreateSpaceRequest, Space, SpaceListResponse, SpacePermissions, SpaceViewResponse,
    StatsSummary, UpdateSpacePermissionsRequest, UpdateSpaceRequest,
};
use reqwest::{Client, Method, Url};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Typed HTTP/SSE client for communicating with a local or remote `ti-server`.
#[derive(Debug, Clone)]
pub struct TiClient {
    transport: ClientTransport,
}

impl TiClient {
    /// Creates a new client targeting `base_url` (e.g. `http://127.0.0.1:7420`).
    pub fn new(base_url: impl AsRef<str>, token: Option<String>) -> ClientResult<Self> {
        let http = Client::builder().build()?;
        Self::with_http_client(base_url, token, http)
    }

    /// Creates a new client with a caller-supplied [`reqwest::Client`].
    pub fn with_http_client(
        base_url: impl AsRef<str>,
        token: Option<String>,
        http: Client,
    ) -> ClientResult<Self> {
        let raw = base_url.as_ref().trim().trim_end_matches('/');
        if raw.is_empty() {
            return Err(ClientError::InvalidUrl("server URL cannot be empty".into()));
        }
        let parsed = Url::parse(raw)
            .map_err(|e| ClientError::InvalidUrl(format!("{raw}: {e}")))?;
        match parsed.scheme() {
            "http" | "https" => {}
            other => {
                return Err(ClientError::InvalidUrl(format!(
                    "unsupported scheme '{other}' (expected http or https)"
                )));
            }
        }
        let normalized_token = Self::normalize_token(token);
        Ok(Self {
            transport: ClientTransport::Http {
                client: http,
                base_url: parsed,
                token: normalized_token,
            },
        })
    }

    /// Creates a zero-TCP in-process client backed by [`InProcessTransport`].
    pub fn in_process(transport: Arc<dyn InProcessTransport>, token: Option<String>) -> Self {
        Self {
            transport: ClientTransport::InProcess {
                transport,
                token: Self::normalize_token(token),
            },
        }
    }

    /// Creates a client directly from an explicit [`ClientTransport`].
    pub fn from_transport(transport: ClientTransport) -> Self {
        Self { transport }
    }

    fn normalize_token(token: Option<String>) -> Option<String> {
        token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
    }

    pub fn base_url(&self) -> &str {
        self.transport.base_url()
    }

    pub fn token(&self) -> Option<&str> {
        self.transport.token()
    }

    pub fn is_in_process(&self) -> bool {
        self.transport.is_in_process()
    }

    pub fn transport(&self) -> &ClientTransport {
        &self.transport
    }

    async fn execute(
        &self,
        method: Method,
        segments: &[&str],
        query: &[(&str, &str)],
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> ClientResult<TransportResponse> {
        match &self.transport {
            ClientTransport::Http {
                client,
                base_url,
                token,
            } => {
                let url = ClientTransport::build_http_url(base_url, segments, query)?;
                let mut builder = client.request(method, url);
                if let Some(tok) = token {
                    builder = builder.bearer_auth(tok);
                }
                for (name, value) in headers {
                    builder = builder.header(name, value);
                }
                if !body.is_empty() {
                    builder = builder.body(body);
                }
                let resp = builder.send().await?;
                if !resp.status().is_success() {
                    return Err(ClientError::from_response(resp).await);
                }
                let status = resp.status().as_u16();
                let resp_headers = resp
                    .headers()
                    .iter()
                    .filter_map(|(k, v)| {
                        v.to_str()
                            .ok()
                            .map(|vs| (k.as_str().to_string(), vs.to_string()))
                    })
                    .collect();
                let resp_bytes = resp.bytes().await?.to_vec();
                Ok(TransportResponse {
                    status,
                    headers: resp_headers,
                    body: resp_bytes,
                })
            }
            ClientTransport::InProcess { transport, token } => {
                let path_and_query = ClientTransport::build_path_and_query(segments, query)?;
                let mut req_headers = headers;
                if let Some(tok) = token {
                    req_headers.push(("authorization".to_string(), format!("Bearer {tok}")));
                }
                let req = TransportRequest {
                    method: method.as_str().to_string(),
                    path_and_query,
                    headers: req_headers,
                    body,
                };
                let resp = transport
                    .send(req)
                    .await
                    .map_err(ClientError::Transport)?;
                if !resp.is_success() {
                    let body_text = String::from_utf8_lossy(&resp.body);
                    return Err(ClientError::from_status_and_body(resp.status, &body_text));
                }
                Ok(resp)
            }
        }
    }

    async fn execute_json<Resp: DeserializeOwned>(
        &self,
        method: Method,
        segments: &[&str],
        query: &[(&str, &str)],
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> ClientResult<Resp> {
        let resp = self.execute(method, segments, query, headers, body).await?;
        let text = String::from_utf8(resp.body)
            .map_err(|e| ClientError::Decode(format!("invalid UTF-8 response: {e}")))?;
        serde_json::from_str(&text)
            .map_err(|e| ClientError::Decode(format!("{e}: {text}")))
    }

    fn encode_json_body<Req: Serialize>(body: &Req) -> ClientResult<(Vec<(String, String)>, Vec<u8>)> {
        let bytes = serde_json::to_vec(body)
            .map_err(|e| ClientError::Decode(format!("failed to encode request body: {e}")))?;
        Ok((
            vec![("content-type".to_string(), "application/json".to_string())],
            bytes,
        ))
    }

    fn extract_mime(resp: &TransportResponse) -> String {
        resp.header("content-type")
            .and_then(|s| s.split(';').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("application/octet-stream")
            .to_string()
    }

    async fn get_json<Resp: DeserializeOwned>(
        &self,
        segments: &[&str],
        query: &[(&str, &str)],
    ) -> ClientResult<Resp> {
        self.execute_json(Method::GET, segments, query, Vec::new(), Vec::new())
            .await
    }

    async fn post_json<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        segments: &[&str],
        body: &Req,
    ) -> ClientResult<Resp> {
        let (headers, bytes) = Self::encode_json_body(body)?;
        self.execute_json(Method::POST, segments, &[], headers, bytes)
            .await
    }

    async fn post_empty<Resp: DeserializeOwned>(&self, segments: &[&str]) -> ClientResult<Resp> {
        self.execute_json(Method::POST, segments, &[], Vec::new(), Vec::new())
            .await
    }

    async fn patch_json<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        segments: &[&str],
        body: &Req,
    ) -> ClientResult<Resp> {
        let (headers, bytes) = Self::encode_json_body(body)?;
        self.execute_json(Method::PATCH, segments, &[], headers, bytes)
            .await
    }

    async fn put_json<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        segments: &[&str],
        body: &Req,
    ) -> ClientResult<Resp> {
        let (headers, bytes) = Self::encode_json_body(body)?;
        self.execute_json(Method::PUT, segments, &[], headers, bytes)
            .await
    }

    async fn delete_json<Resp: DeserializeOwned>(&self, segments: &[&str]) -> ClientResult<Resp> {
        self.execute_json(Method::DELETE, segments, &[], Vec::new(), Vec::new())
            .await
    }

    // -------------------------------------------------------------------------
    // 1. Health & Server Info
    // -------------------------------------------------------------------------

    pub async fn health(&self) -> ClientResult<HealthResponse> {
        self.get_json(&["health"], &[]).await
    }

    // -------------------------------------------------------------------------
    // 2. Spaces & Stats
    // -------------------------------------------------------------------------

    pub async fn list_spaces(&self) -> ClientResult<Vec<Space>> {
        let resp: SpaceListResponse = self.get_json(&["spaces"], &[]).await?;
        Ok(resp.spaces)
    }

    pub async fn get_space(&self, space_id: &str) -> ClientResult<Space> {
        self.get_json(&["spaces", space_id], &[]).await
    }

    pub async fn get_space_view(
        &self,
        space_id: &str,
        include_archived: bool,
    ) -> ClientResult<SpaceViewResponse> {
        let mut query = Vec::new();
        if include_archived {
            query.push(("include_archived", "true"));
        }
        self.get_json(&["spaces", space_id, "view"], &query).await
    }

    pub async fn get_space_memory(&self, space_id: &str) -> ClientResult<MemoryFilesResponse> {
        self.get_json(&["spaces", space_id, "memory"], &[]).await
    }

    pub async fn create_space(&self, req: &CreateSpaceRequest) -> ClientResult<Space> {
        self.post_json(&["spaces"], req).await
    }

    pub async fn update_space(
        &self,
        space_id: &str,
        req: &UpdateSpaceRequest,
    ) -> ClientResult<Space> {
        self.patch_json(&["spaces", space_id], req).await
    }

    pub async fn delete_space(&self, space_id: &str) -> ClientResult<OkResponse> {
        self.delete_json(&["spaces", space_id]).await
    }

    pub async fn get_space_permissions(&self, space_id: &str) -> ClientResult<SpacePermissions> {
        self.get_json(&["spaces", space_id, "permissions"], &[])
            .await
    }

    pub async fn update_space_permissions(
        &self,
        space_id: &str,
        req: &UpdateSpacePermissionsRequest,
    ) -> ClientResult<SpacePermissions> {
        self.put_json(&["spaces", space_id, "permissions"], req)
            .await
    }

    pub async fn get_global_stats(
        &self,
        range: Option<&str>,
        space_id: Option<&str>,
    ) -> ClientResult<StatsSummary> {
        let mut query = Vec::new();
        if let Some(r) = range {
            query.push(("range", r));
        }
        if let Some(sid) = space_id {
            query.push(("space_id", sid));
        }
        self.get_json(&["stats"], &query).await
    }

    pub async fn get_space_stats(
        &self,
        space_id: &str,
        range: Option<&str>,
    ) -> ClientResult<StatsSummary> {
        let mut query = Vec::new();
        if let Some(r) = range {
            query.push(("range", r));
        }
        self.get_json(&["spaces", space_id, "stats"], &query).await
    }

    // -------------------------------------------------------------------------
    // 3. Sessions & Messages
    // -------------------------------------------------------------------------

    pub async fn list_sessions(
        &self,
        space_id: Option<&str>,
        include_archived: bool,
    ) -> ClientResult<Vec<Session>> {
        let mut query = Vec::new();
        if let Some(sid) = space_id {
            query.push(("space_id", sid));
        }
        if include_archived {
            query.push(("include_archived", "true"));
        }
        let resp: SessionListResponse = self.get_json(&["sessions"], &query).await?;
        Ok(resp.sessions)
    }

    pub async fn get_session(&self, session_id: &str) -> ClientResult<Session> {
        self.get_json(&["sessions", session_id], &[]).await
    }

    pub async fn create_session(&self, req: &CreateSessionRequest) -> ClientResult<Session> {
        self.post_json(&["sessions"], req).await
    }

    pub async fn update_session(
        &self,
        session_id: &str,
        req: &UpdateSessionRequest,
    ) -> ClientResult<Session> {
        self.patch_json(&["sessions", session_id], req).await
    }

    pub async fn archive_session(&self, session_id: &str) -> ClientResult<OkResponse> {
        self.post_empty(&["sessions", session_id, "archive"]).await
    }

    pub async fn delete_session(&self, session_id: &str) -> ClientResult<OkResponse> {
        self.delete_json(&["sessions", session_id]).await
    }

    pub async fn fork_session(
        &self,
        session_id: &str,
        req: &ForkSessionRequest,
    ) -> ClientResult<Session> {
        self.post_json(&["sessions", session_id, "fork"], req).await
    }

    pub async fn list_messages(
        &self,
        session_id: &str,
        text_only: bool,
        limit: Option<usize>,
    ) -> ClientResult<MessageListResponse> {
        let limit_str = limit.map(|l| l.to_string());
        let mut query = Vec::new();
        if text_only {
            query.push(("text_only", "true"));
        }
        if let Some(ref l) = limit_str {
            query.push(("limit", l.as_str()));
        }
        self.get_json(&["sessions", session_id, "messages"], &query)
            .await
    }

    pub async fn send_message(
        &self,
        session_id: &str,
        req: &SendMessageRequest,
    ) -> ClientResult<SendMessageResponse> {
        self.post_json(&["sessions", session_id, "messages"], req)
            .await
    }

    /// Uploads a raw file or image attachment for a session (`POST /api/v1/sessions/{id}/attachments`).
    pub async fn upload_attachment(
        &self,
        session_id: &str,
        filename: &str,
        media_type: &str,
        bytes: Vec<u8>,
    ) -> ClientResult<UploadAttachmentResponse> {
        let headers = vec![
            ("content-type".to_string(), media_type.to_string()),
            ("x-filename".to_string(), filename.to_string()),
        ];
        self.execute_json(
            Method::POST,
            &["sessions", session_id, "attachments"],
            &[],
            headers,
            bytes,
        )
        .await
    }

    /// A user Stop: interrupts the turn and drops the session's queued messages, reporting them in
    /// `discarded_messages`.
    pub async fn interrupt_session(
        &self,
        session_id: &str,
    ) -> ClientResult<InterruptSessionResponse> {
        self.post_empty(&["sessions", session_id, "interrupt"])
            .await
    }

    pub async fn get_session_usage(&self, session_id: &str) -> ClientResult<SessionUsageSummary> {
        self.get_json(&["sessions", session_id, "usage"], &[]).await
    }

    pub async fn get_session_view(
        &self,
        session_id: &str,
        limit: Option<usize>,
        before_id: Option<&str>,
        text_only: bool,
    ) -> ClientResult<SessionViewResponse> {
        let limit_str = limit.map(|l| l.to_string());
        let mut query = Vec::new();
        if text_only {
            query.push(("text_only", "true"));
        }
        if let Some(ref l) = limit_str {
            query.push(("limit", l.as_str()));
        }
        if let Some(bid) = before_id {
            query.push(("before_id", bid));
        }
        self.get_json(&["sessions", session_id, "view"], &query)
            .await
    }

    pub async fn get_subagent_view(
        &self,
        tool_call_id: &str,
        limit: Option<usize>,
    ) -> ClientResult<SessionViewResponse> {
        let limit_str = limit.map(|l| l.to_string());
        let mut query = Vec::new();
        if let Some(ref l) = limit_str {
            query.push(("limit", l.as_str()));
        }
        self.get_json(&["subagents", tool_call_id, "view"], &query)
            .await
    }

    pub async fn compact_session(
        &self,
        session_id: &str,
        keep_recent: u64,
    ) -> ClientResult<CompactSessionResponse> {
        let req = CompactSessionRequest::new(keep_recent);
        self.post_json(&["sessions", session_id, "compact"], &req)
            .await
    }

    pub async fn remove_pending_message(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> ClientResult<OkResponse> {
        self.delete_json(&["sessions", session_id, "pending", message_id])
            .await
    }

    // -------------------------------------------------------------------------
    // 4. Real-Time SSE Event Stream & 5. Interactive Brokers
    // -------------------------------------------------------------------------

    /// Subscribes to the server's `/api/v1/events` SSE stream with automatic reconnection.
    ///
    /// Must be called within a Tokio runtime context.
    pub fn subscribe_events(
        &self,
        space_id: Option<&str>,
        session_id: Option<&str>,
    ) -> ClientResult<EventSubscription> {
        let mut query = Vec::new();
        if let Some(sid) = space_id {
            query.push(("space_id", sid));
        }
        if let Some(sess) = session_id {
            query.push(("session_id", sess));
        }
        let target = match &self.transport {
            ClientTransport::Http { base_url, .. } => {
                sse::SseTarget::Http(ClientTransport::build_http_url(base_url, &["events"], &query)?)
            }
            ClientTransport::InProcess { .. } => {
                sse::SseTarget::InProcess(ClientTransport::build_path_and_query(&["events"], &query)?)
            }
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();

        let transport = self.transport.clone();
        let task_cancel = cancel.clone();
        tokio::spawn(async move {
            sse::run_sse_loop(transport, target, tx, task_cancel).await;
        });

        Ok(EventSubscription::new(rx, cancel))
    }

    pub async fn submit_question_answer(
        &self,
        request_id: &str,
        req: &SubmitQuestionAnswerRequest,
    ) -> ClientResult<BrokerSubmitResponse> {
        self.post_json(&["questions", request_id, "answer"], req)
            .await
    }

    pub async fn submit_approval_decision(
        &self,
        request_id: &str,
        req: &SubmitApprovalDecisionRequest,
    ) -> ClientResult<BrokerSubmitResponse> {
        self.post_json(&["approvals", request_id, "decision"], req)
            .await
    }

    // -------------------------------------------------------------------------
    // 6. Kanban Issues
    // -------------------------------------------------------------------------

    pub async fn list_space_issues(
        &self,
        space_id: &str,
        status: Option<&str>,
    ) -> ClientResult<Vec<Issue>> {
        self.list_space_issues_filtered(space_id, status, None, None, None)
            .await
    }

    pub async fn list_space_issues_filtered(
        &self,
        space_id: &str,
        status: Option<&str>,
        labels: Option<&str>,
        label_match: Option<&str>,
        q: Option<&str>,
    ) -> ClientResult<Vec<Issue>> {
        let mut query = Vec::new();
        if let Some(st) = status {
            query.push(("status", st));
        }
        if let Some(lbls) = labels {
            query.push(("labels", lbls));
        }
        if let Some(lm) = label_match {
            query.push(("label_match", lm));
        }
        if let Some(search) = q {
            query.push(("q", search));
        }
        let resp: IssueListResponse = self
            .get_json(&["spaces", space_id, "issues"], &query)
            .await?;
        Ok(resp.issues)
    }

    pub async fn list_space_labels(&self, space_id: &str) -> ClientResult<Vec<IssueLabel>> {
        let resp: IssueLabelListResponse = self
            .get_json(&["spaces", space_id, "labels"], &[])
            .await?;
        Ok(resp.labels)
    }

    pub async fn create_space_label(
        &self,
        space_id: &str,
        req: &CreateIssueLabelRequest,
    ) -> ClientResult<IssueLabel> {
        self.post_json(&["spaces", space_id, "labels"], req).await
    }

    pub async fn update_issue_label(
        &self,
        label_id: &str,
        req: &UpdateIssueLabelRequest,
    ) -> ClientResult<IssueLabel> {
        self.patch_json(&["labels", label_id], req).await
    }

    pub async fn delete_issue_label(&self, label_id: &str) -> ClientResult<OkResponse> {
        self.delete_json(&["labels", label_id]).await
    }

    pub async fn set_issue_labels(
        &self,
        issue_id: &str,
        req: &SetIssueLabelsRequest,
    ) -> ClientResult<Issue> {
        self.put_json(&["issues", issue_id, "labels"], req).await
    }

    pub async fn get_space_board(&self, space_id: &str) -> ClientResult<SpaceBoardResponse> {
        self.get_json(&["spaces", space_id, "board"], &[]).await
    }

    pub async fn get_issue_by_number(
        &self,
        space_id: &str,
        number: i64,
    ) -> ClientResult<IssueDetail> {
        let num = number.to_string();
        self.get_json(&["spaces", space_id, "issues", "by-number", &num], &[])
            .await
    }

    pub async fn create_space_issue(
        &self,
        space_id: &str,
        req: &CreateIssueRequest,
    ) -> ClientResult<Issue> {
        self.post_json(&["spaces", space_id, "issues"], req).await
    }

    pub async fn get_issue(&self, issue_id: &str) -> ClientResult<IssueDetail> {
        self.get_json(&["issues", issue_id], &[]).await
    }

    pub async fn update_issue(
        &self,
        issue_id: &str,
        req: &UpdateIssueRequest,
    ) -> ClientResult<Issue> {
        self.patch_json(&["issues", issue_id], req).await
    }

    pub async fn move_issue(
        &self,
        issue_id: &str,
        req: &MoveIssueRequest,
    ) -> ClientResult<Issue> {
        self.post_json(&["issues", issue_id, "move"], req).await
    }

    pub async fn reorder_issue(
        &self,
        issue_id: &str,
        req: &ReorderIssueRequest,
    ) -> ClientResult<Issue> {
        self.post_json(&["issues", issue_id, "reorder"], req).await
    }

    pub async fn delete_issue(&self, issue_id: &str) -> ClientResult<OkResponse> {
        self.delete_json(&["issues", issue_id]).await
    }

    pub async fn list_issue_comments(&self, issue_id: &str) -> ClientResult<Vec<IssueComment>> {
        let resp: IssueCommentListResponse =
            self.get_json(&["issues", issue_id, "comments"], &[]).await?;
        Ok(resp.comments)
    }

    pub async fn add_issue_comment(
        &self,
        issue_id: &str,
        req: &CreateIssueCommentRequest,
    ) -> ClientResult<IssueComment> {
        self.post_json(&["issues", issue_id, "comments"], req).await
    }

    pub async fn list_issue_links(&self, issue_id: &str) -> ClientResult<Vec<IssueSessionLink>> {
        let resp: IssueLinkListResponse =
            self.get_json(&["issues", issue_id, "links"], &[]).await?;
        Ok(resp.links)
    }

    pub async fn add_issue_link(
        &self,
        issue_id: &str,
        req: &CreateIssueLinkRequest,
    ) -> ClientResult<OkResponse> {
        self.post_json(&["issues", issue_id, "links"], req).await
    }

    // -------------------------------------------------------------------------
    // 6b. Structured Pages
    // -------------------------------------------------------------------------

    pub async fn list_pages(
        &self,
        space_id: &str,
        session_id: Option<&str>,
        status: Option<&str>,
    ) -> ClientResult<Vec<PageSummary>> {
        let mut query = Vec::new();
        if let Some(sid) = session_id {
            query.push(("session_id", sid));
        }
        if let Some(st) = status {
            query.push(("status", st));
        }
        let resp: PageListResponse = self
            .get_json(&["spaces", space_id, "pages"], &query)
            .await?;
        Ok(resp.pages)
    }

    pub async fn get_page(&self, page_id: &str) -> ClientResult<Page> {
        self.get_json(&["pages", page_id], &[]).await
    }

    pub async fn save_page_responses(
        &self,
        page_id: &str,
        responses: Vec<PageResponseEntry>,
    ) -> ClientResult<Page> {
        let req = SavePageResponsesRequest::new(responses);
        self.put_json(&["pages", page_id, "responses"], &req).await
    }

    pub async fn submit_page(
        &self,
        page_id: &str,
        responses: Option<Vec<PageResponseEntry>>,
        notify_session: Option<bool>,
    ) -> ClientResult<SubmitPageResponse> {
        let req = SubmitPageRequest::new(responses, notify_session);
        self.post_json(&["pages", page_id, "submit"], &req).await
    }

    pub async fn reopen_page(&self, page_id: &str) -> ClientResult<Page> {
        self.post_empty(&["pages", page_id, "reopen"]).await
    }

    pub async fn archive_page(&self, page_id: &str) -> ClientResult<Page> {
        self.post_empty(&["pages", page_id, "archive"]).await
    }

    pub async fn delete_page(&self, page_id: &str) -> ClientResult<OkResponse> {
        self.delete_json(&["pages", page_id]).await
    }

    /// Downloads a hosted page image asset (`GET /api/v1/pages/{page_id}/assets/{asset_id}`),
    /// returning `(bytes, mime)`.
    pub async fn download_page_asset(
        &self,
        page_id: &str,
        asset_id: &str,
    ) -> ClientResult<(Vec<u8>, String)> {
        let resp = self
            .execute(
                Method::GET,
                &["pages", page_id, "assets", asset_id],
                &[],
                Vec::new(),
                Vec::new(),
            )
            .await?;
        let mime = Self::extract_mime(&resp);
        Ok((resp.body, mime))
    }

    // -------------------------------------------------------------------------
    // 6d. User Inbox ("For Me")
    // -------------------------------------------------------------------------

    pub async fn list_user_inbox(
        &self,
        status: Option<&str>,
        space_id: Option<&str>,
    ) -> ClientResult<UserInboxListResponse> {
        let mut query = Vec::new();
        if let Some(st) = status {
            query.push(("status", st));
        }
        if let Some(sid) = space_id {
            query.push(("space_id", sid));
        }
        self.get_json(&["user-inbox"], &query).await
    }

    pub async fn resolve_user_inbox_item(
        &self,
        id: &str,
        status: &str,
        note: Option<&str>,
    ) -> ClientResult<UserInboxItem> {
        let req = ResolveUserInboxItemRequest::new(status.to_string(), note.map(str::to_string));
        self.post_json(&["user-inbox", id, "resolve"], &req).await
    }

    pub async fn reopen_user_inbox_item(&self, id: &str) -> ClientResult<UserInboxItem> {
        self.post_empty(&["user-inbox", id, "reopen"]).await
    }

    /// Saves answers to one or more questions (partial answers are kept; the item is `Done`
    /// once every question is answered). A 409 means the system prompt is no longer pending.
    pub async fn answer_user_inbox_item(
        &self,
        id: &str,
        req: &AnswerUserInboxItemRequest,
    ) -> ClientResult<UserInboxItem> {
        self.post_json(&["user-inbox", id, "answer"], req).await
    }

    /// "Got it" for `Fyi` items.
    pub async fn acknowledge_user_inbox_item(
        &self,
        id: &str,
        note: Option<&str>,
    ) -> ClientResult<UserInboxItem> {
        let req = AcknowledgeUserInboxItemRequest::new(note.map(str::to_string));
        self.post_json(&["user-inbox", id, "acknowledge"], &req).await
    }

    // -------------------------------------------------------------------------
    // 7. Space Maintainer Bots, Inbox & Schedules
    // -------------------------------------------------------------------------

    pub async fn list_bots(&self, space_id: Option<&str>) -> ClientResult<Vec<Bot>> {
        let mut query = Vec::new();
        if let Some(sid) = space_id {
            query.push(("space_id", sid));
        }
        let resp: BotListResponse = self.get_json(&["bots"], &query).await?;
        Ok(resp.bots)
    }

    pub async fn get_bot(&self, bot_id: &str) -> ClientResult<Bot> {
        self.get_json(&["bots", bot_id], &[]).await
    }

    pub async fn create_bot(&self, req: &CreateBotRequest) -> ClientResult<Bot> {
        self.post_json(&["bots"], req).await
    }

    pub async fn update_bot(&self, bot_id: &str, req: &UpdateBotRequest) -> ClientResult<Bot> {
        self.patch_json(&["bots", bot_id], req).await
    }

    pub async fn delete_bot(&self, bot_id: &str) -> ClientResult<OkResponse> {
        self.delete_json(&["bots", bot_id]).await
    }

    pub async fn pause_bot(&self, bot_id: &str) -> ClientResult<Bot> {
        self.post_empty(&["bots", bot_id, "pause"]).await
    }

    pub async fn resume_bot(&self, bot_id: &str) -> ClientResult<Bot> {
        self.post_empty(&["bots", bot_id, "resume"]).await
    }

    pub async fn get_bot_agent_md(&self, bot_id: &str) -> ClientResult<AgentMdResponse> {
        self.get_json(&["bots", bot_id, "agent-md"], &[]).await
    }

    pub async fn update_bot_agent_md(
        &self,
        bot_id: &str,
        content: String,
    ) -> ClientResult<AgentMdResponse> {
        let req = UpdateAgentMdRequest::new(content);
        self.put_json(&["bots", bot_id, "agent-md"], &req).await
    }

    pub async fn get_bot_memory(&self, bot_id: &str) -> ClientResult<MemoryFilesResponse> {
        self.get_json(&["bots", bot_id, "memory"], &[]).await
    }

    pub async fn list_bot_inbox(
        &self,
        bot_id: &str,
        unread_only: bool,
        limit: Option<usize>,
    ) -> ClientResult<Vec<InboxMessage>> {
        let limit_str = limit.map(|l| l.to_string());
        let mut query = Vec::new();
        if unread_only {
            query.push(("unread_only", "true"));
        }
        if let Some(ref l) = limit_str {
            query.push(("limit", l.as_str()));
        }
        let resp: InboxMessageListResponse =
            self.get_json(&["bots", bot_id, "inbox"], &query).await?;
        Ok(resp.messages)
    }

    pub async fn ack_bot_inbox(
        &self,
        bot_id: &str,
        req: &AckInboxRequest,
    ) -> ClientResult<AckInboxResponse> {
        self.post_json(&["bots", bot_id, "inbox", "ack"], req).await
    }

    pub async fn get_bot_inbox_settings(&self, bot_id: &str) -> ClientResult<BotInboxSettings> {
        self.get_json(&["bots", bot_id, "inbox", "settings"], &[])
            .await
    }

    pub async fn update_bot_inbox_settings(
        &self,
        bot_id: &str,
        req: &UpdateBotInboxSettingsRequest,
    ) -> ClientResult<BotInboxSettings> {
        self.put_json(&["bots", bot_id, "inbox", "settings"], req)
            .await
    }

    pub async fn list_bot_schedules(
        &self,
        bot_id: &str,
        include_disabled: bool,
    ) -> ClientResult<Vec<ScheduledTask>> {
        let mut query = Vec::new();
        if include_disabled {
            query.push(("include_disabled", "true"));
        }
        let resp: ScheduleListResponse =
            self.get_json(&["bots", bot_id, "schedules"], &query).await?;
        Ok(resp.schedules)
    }

    pub async fn create_bot_schedule(
        &self,
        bot_id: &str,
        req: &CreateScheduleRequest,
    ) -> ClientResult<ScheduledTask> {
        self.post_json(&["bots", bot_id, "schedules"], req).await
    }

    pub async fn delete_bot_schedule(
        &self,
        bot_id: &str,
        schedule_id: &str,
    ) -> ClientResult<OkResponse> {
        self.delete_json(&["bots", bot_id, "schedules", schedule_id])
            .await
    }

    pub async fn pause_bot_schedule(
        &self,
        bot_id: &str,
        schedule_id: &str,
    ) -> ClientResult<ScheduledTask> {
        self.post_empty(&["bots", bot_id, "schedules", schedule_id, "pause"])
            .await
    }

    pub async fn resume_bot_schedule(
        &self,
        bot_id: &str,
        schedule_id: &str,
    ) -> ClientResult<ScheduledTask> {
        self.post_empty(&["bots", bot_id, "schedules", schedule_id, "resume"])
            .await
    }

    // -------------------------------------------------------------------------
    // 8. Settings, Providers, Models, Plugins & MCP
    // -------------------------------------------------------------------------

    pub async fn get_settings(&self) -> ClientResult<Settings> {
        self.get_json(&["settings"], &[]).await
    }

    pub async fn update_settings(&self, req: &UpdateSettingsRequest) -> ClientResult<Settings> {
        self.patch_json(&["settings"], req).await
    }

    pub async fn list_providers(&self) -> ClientResult<Vec<ProviderInfo>> {
        let resp: ProviderListResponse = self.get_json(&["providers"], &[]).await?;
        Ok(resp.providers)
    }

    /// Provider configs with API keys masked (only whether one is set).
    pub async fn list_provider_configs(&self) -> ClientResult<Vec<ProviderConfig>> {
        let resp: ProviderConfigListResponse = self.get_json(&["provider-configs"], &[]).await?;
        Ok(resp.providers)
    }

    pub async fn get_provider_config(&self, provider_id: &str) -> ClientResult<ProviderConfig> {
        self.get_json(&["provider-configs", provider_id], &[]).await
    }

    pub async fn update_provider_config(
        &self,
        provider_id: &str,
        req: &UpdateProviderConfigRequest,
    ) -> ClientResult<ProviderConfig> {
        self.patch_json(&["provider-configs", provider_id], req).await
    }

    /// Adds another OpenAI-compatible (`kind` unset) or Anthropic-compatible endpoint.
    pub async fn create_custom_provider(
        &self,
        name: Option<String>,
        kind: Option<CustomProviderKind>,
    ) -> ClientResult<ProviderConfig> {
        self.post_json(&["provider-configs"], &CreateCustomProviderRequest::new(name, kind))
            .await
    }

    pub async fn delete_custom_provider(&self, provider_id: &str) -> ClientResult<OkResponse> {
        self.delete_json(&["provider-configs", provider_id]).await
    }

    pub async fn add_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> ClientResult<ProviderConfig> {
        let req = ProviderModelRequest::new(model_id.to_string());
        self.post_json(&["provider-configs", provider_id, "models"], &req)
            .await
    }

    pub async fn remove_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> ClientResult<ProviderConfig> {
        let req = ProviderModelRequest::new(model_id.to_string());
        self.post_json(&["provider-configs", provider_id, "models", "remove"], &req)
            .await
    }

    /// Lists the endpoint's models; `None` fields use the saved config.
    pub async fn discover_provider_models(
        &self,
        provider_id: &str,
        base_url: Option<String>,
        api_key: Option<String>,
    ) -> ClientResult<Vec<String>> {
        let req = DiscoverModelsRequest::new(base_url, api_key, None);
        let resp: DiscoverModelsResponse = self
            .post_json(&["provider-configs", provider_id, "discover-models"], &req)
            .await?;
        Ok(resp.models)
    }

    pub async fn test_provider_auth(&self, provider_id: &str) -> ClientResult<ProviderAuthTestResponse> {
        self.post_empty(&["provider-configs", provider_id, "test-auth"])
            .await
    }

    pub async fn probe_external_agents(&self) -> ClientResult<Vec<RuntimeProbeInfo>> {
        let resp: ProbeExternalAgentsResponse =
            self.get_json(&["external-agents", "probe"], &[]).await?;
        Ok(resp.runtimes)
    }

    pub async fn get_claude_code_auth(&self) -> ClientResult<ClaudeCodeAuthStatus> {
        self.get_json(&["external-agents", "claude-code", "auth"], &[])
            .await
    }

    pub async fn sign_out_claude_code(&self) -> ClientResult<ClaudeCodeAuthStatus> {
        self.delete_json(&["external-agents", "claude-code", "auth"])
            .await
    }

    /// Starts `claude setup-token` on the server; open the returned URL and submit the code it shows.
    pub async fn start_claude_code_sign_in(&self) -> ClientResult<StartClaudeCodeSignInResponse> {
        self.post_empty(&["external-agents", "claude-code", "sign-in"])
            .await
    }

    pub async fn submit_claude_code_sign_in_code(
        &self,
        sign_in_id: &str,
        code: String,
    ) -> ClientResult<ClaudeCodeAuthStatus> {
        let req = SubmitClaudeCodeSignInCodeRequest::new(code);
        self.post_json(
            &["external-agents", "claude-code", "sign-in", sign_in_id, "code"],
            &req,
        )
        .await
    }

    pub async fn cancel_claude_code_sign_in(&self, sign_in_id: &str) -> ClientResult<OkResponse> {
        self.delete_json(&["external-agents", "claude-code", "sign-in", sign_in_id])
            .await
    }

    pub async fn get_agy_auth(&self) -> ClientResult<AgyAuthStatus> {
        self.get_json(&["external-agents", "agy", "auth"], &[])
            .await
    }

    pub async fn sign_out_agy(&self) -> ClientResult<AgyAuthStatus> {
        self.delete_json(&["external-agents", "agy", "auth"]).await
    }

    /// Starts `agy login --no-browser` on the server; open the returned URL and submit the code or callback URL.
    pub async fn start_agy_sign_in(&self) -> ClientResult<StartAgySignInResponse> {
        self.post_empty(&["external-agents", "agy", "sign-in"])
            .await
    }

    pub async fn submit_agy_sign_in_code(
        &self,
        sign_in_id: &str,
        code: String,
    ) -> ClientResult<AgyAuthStatus> {
        let req = SubmitAgySignInCodeRequest::new(code);
        self.post_json(
            &["external-agents", "agy", "sign-in", sign_in_id, "code"],
            &req,
        )
        .await
    }

    pub async fn cancel_agy_sign_in(&self, sign_in_id: &str) -> ClientResult<OkResponse> {
        self.delete_json(&["external-agents", "agy", "sign-in", sign_in_id])
            .await
    }

    pub async fn list_space_plugins(&self, space_id: &str) -> ClientResult<Vec<PluginInfo>> {
        let resp: PluginListResponse = self
            .get_json(&["spaces", space_id, "plugins"], &[])
            .await?;
        Ok(resp.plugins)
    }

    pub async fn set_space_plugin_enabled(
        &self,
        space_id: &str,
        plugin_id: &str,
        enabled: bool,
    ) -> ClientResult<Vec<PluginInfo>> {
        let req = SetPluginEnabledRequest::new(enabled);
        let resp: PluginListResponse = self
            .put_json(&["spaces", space_id, "plugins", plugin_id], &req)
            .await?;
        Ok(resp.plugins)
    }

    pub async fn install_space_plugin(
        &self,
        space_id: &str,
        source: String,
    ) -> ClientResult<InstallPluginResponse> {
        let req = InstallPluginRequest::new(source);
        self.post_json(&["spaces", space_id, "plugins", "install"], &req)
            .await
    }

    pub async fn list_space_mcp(&self, space_id: &str) -> ClientResult<Vec<McpServerSnapshot>> {
        let resp: McpServerListResponse = self.get_json(&["spaces", space_id, "mcp"], &[]).await?;
        Ok(resp.servers)
    }

    pub async fn reload_space_mcp(&self, space_id: &str) -> ClientResult<Vec<McpServerSnapshot>> {
        let resp: McpServerListResponse = self
            .post_empty(&["spaces", space_id, "mcp", "reload"])
            .await?;
        Ok(resp.servers)
    }

    pub async fn list_bot_plugins(&self, bot_id: &str) -> ClientResult<Vec<PluginInfo>> {
        let resp: PluginListResponse = self.get_json(&["bots", bot_id, "plugins"], &[]).await?;
        Ok(resp.plugins)
    }

    pub async fn set_bot_plugin_enabled(
        &self,
        bot_id: &str,
        plugin_id: &str,
        enabled: bool,
    ) -> ClientResult<Vec<PluginInfo>> {
        let req = SetPluginEnabledRequest::new(enabled);
        let resp: PluginListResponse = self
            .put_json(&["bots", bot_id, "plugins", plugin_id], &req)
            .await?;
        Ok(resp.plugins)
    }

    pub async fn install_bot_plugin(
        &self,
        bot_id: &str,
        source: String,
    ) -> ClientResult<InstallPluginResponse> {
        let req = InstallPluginRequest::new(source);
        self.post_json(&["bots", bot_id, "plugins", "install"], &req)
            .await
    }

    pub async fn list_bot_mcp(&self, bot_id: &str) -> ClientResult<Vec<McpServerSnapshot>> {
        let resp: McpServerListResponse = self.get_json(&["bots", bot_id, "mcp"], &[]).await?;
        Ok(resp.servers)
    }

    pub async fn reload_bot_mcp(&self, bot_id: &str) -> ClientResult<Vec<McpServerSnapshot>> {
        let resp: McpServerListResponse = self
            .post_empty(&["bots", bot_id, "mcp", "reload"])
            .await?;
        Ok(resp.servers)
    }

    pub async fn list_comms_messages(
        &self,
        space_id: Option<&str>,
        thread_id: Option<&str>,
        limit: Option<usize>,
    ) -> ClientResult<Vec<InterSpaceMessage>> {
        let mut query: Vec<(&str, String)> = Vec::new();
        if let Some(s) = space_id.map(str::trim).filter(|s| !s.is_empty()) {
            query.push(("space_id", s.to_string()));
        }
        if let Some(t) = thread_id.map(str::trim).filter(|s| !s.is_empty()) {
            query.push(("thread_id", t.to_string()));
        }
        if let Some(l) = limit {
            query.push(("limit", l.to_string()));
        }
        let borrowed: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let resp: InterSpaceMessageListResponse =
            self.get_json(&["comms", "messages"], &borrowed).await?;
        Ok(resp.messages)
    }

    pub async fn get_comms_feed(
        &self,
        space_id: Option<&str>,
        thread_id: Option<&str>,
        limit: Option<usize>,
    ) -> ClientResult<Vec<CommsFeedItem>> {
        let mut query: Vec<(&str, String)> = Vec::new();
        if let Some(s) = space_id.map(str::trim).filter(|s| !s.is_empty()) {
            query.push(("space_id", s.to_string()));
        }
        if let Some(t) = thread_id.map(str::trim).filter(|t| !t.is_empty()) {
            query.push(("thread_id", t.to_string()));
        }
        if let Some(l) = limit {
            query.push(("limit", l.to_string()));
        }
        let borrowed: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let resp: CommsFeedResponse = self.get_json(&["comms", "feed"], &borrowed).await?;
        Ok(resp.items)
    }

    pub async fn send_comms_message(
        &self,
        req: &SendCommsMessageRequest,
    ) -> ClientResult<SendCommsMessageResponse> {
        self.post_json(&["comms", "send"], req).await
    }

    /// Uploads a raw file or image attachment for Comms group chat (`POST /api/v1/comms/attachments`).
    pub async fn upload_comms_attachment(
        &self,
        filename: &str,
        media_type: &str,
        bytes: Vec<u8>,
    ) -> ClientResult<CommsAttachment> {
        let headers = vec![
            ("content-type".to_string(), media_type.to_string()),
            ("x-filename".to_string(), filename.to_string()),
        ];
        let resp: UploadCommsAttachmentResponse = self
            .execute_json(Method::POST, &["comms", "attachments"], &[], headers, bytes)
            .await?;
        Ok(resp.attachment)
    }

    /// Downloads a Comms attachment payload (`GET /api/v1/comms/attachments/{id}`).
    pub async fn download_comms_attachment(&self, id: &str) -> ClientResult<Vec<u8>> {
        let resp = self
            .execute(
                Method::GET,
                &["comms", "attachments", id],
                &[],
                Vec::new(),
                Vec::new(),
            )
            .await?;
        Ok(resp.body)
    }

    /// Downloads a bot's custom avatar image (`GET /api/v1/bots/{bot_id}/avatar`), returning `(bytes, mime)`.
    pub async fn download_bot_avatar(
        &self,
        bot_id: &str,
        version: Option<&str>,
    ) -> ClientResult<(Vec<u8>, String)> {
        let mut query = Vec::new();
        if let Some(v) = version.map(str::trim).filter(|s| !s.is_empty()) {
            query.push(("v", v));
        }
        let resp = self
            .execute(
                Method::GET,
                &["bots", bot_id, "avatar"],
                &query,
                Vec::new(),
                Vec::new(),
            )
            .await?;
        let mime = Self::extract_mime(&resp);
        Ok((resp.body, mime))
    }

    /// Uploads or replaces a bot's custom avatar image (`PUT /api/v1/bots/{bot_id}/avatar`).
    pub async fn upload_bot_avatar(
        &self,
        bot_id: &str,
        media_type: &str,
        bytes: Vec<u8>,
    ) -> ClientResult<Bot> {
        let headers = vec![("content-type".to_string(), media_type.to_string())];
        self.execute_json(
            Method::PUT,
            &["bots", bot_id, "avatar"],
            &[],
            headers,
            bytes,
        )
        .await
    }

    /// Clears a bot's custom avatar image (`DELETE /api/v1/bots/{bot_id}/avatar`).
    pub async fn delete_bot_avatar(&self, bot_id: &str) -> ClientResult<Bot> {
        self.delete_json(&["bots", bot_id, "avatar"]).await
    }

    // -------------------------------------------------------------------------
    // 10. MCP secrets (#HorsieDev/262). Values are write-only: no endpoint returns them.
    // -------------------------------------------------------------------------

    pub async fn list_mcp_secrets(&self, space_id: Option<&str>) -> ClientResult<McpSecretListResponse> {
        let mut query = Vec::new();
        if let Some(sid) = space_id {
            query.push(("space_id", sid));
        }
        self.get_json(&["mcp-secrets"], &query).await
    }

    pub async fn upsert_mcp_secret(
        &self,
        space_id: &str,
        name: &str,
        req: &UpsertMcpSecretRequest,
    ) -> ClientResult<McpSecret> {
        self.put_json(&["mcp-secrets", space_id, name], req).await
    }

    pub async fn set_mcp_secret_value(
        &self,
        space_id: &str,
        name: &str,
        req: &SetMcpSecretValueRequest,
    ) -> ClientResult<McpSecret> {
        self.put_json(&["mcp-secrets", space_id, name, "value"], req).await
    }

    pub async fn set_mcp_secret_command(
        &self,
        space_id: &str,
        name: &str,
        req: &SetMcpSecretCommandRequest,
    ) -> ClientResult<McpSecret> {
        self.put_json(&["mcp-secrets", space_id, name, "command"], req).await
    }

    pub async fn test_mcp_secret(&self, space_id: &str, name: &str) -> ClientResult<TestMcpSecretResponse> {
        self.post_empty(&["mcp-secrets", space_id, name, "test"]).await
    }

    pub async fn clear_mcp_secret(&self, space_id: &str, name: &str) -> ClientResult<McpSecret> {
        self.delete_json(&["mcp-secrets", space_id, name, "source"]).await
    }

    pub async fn delete_mcp_secret(&self, space_id: &str, name: &str) -> ClientResult<OkResponse> {
        self.delete_json(&["mcp-secrets", space_id, name]).await
    }

    pub async fn list_mcp_secret_audit(
        &self,
        space_id: Option<&str>,
        name: Option<&str>,
        limit: Option<usize>,
    ) -> ClientResult<McpSecretAuditResponse> {
        let limit = limit.map(|l| l.to_string());
        let mut query = Vec::new();
        if let Some(sid) = space_id {
            query.push(("space_id", sid));
        }
        if let Some(n) = name {
            query.push(("name", n));
        }
        if let Some(l) = limit.as_deref() {
            query.push(("limit", l));
        }
        self.get_json(&["mcp-secrets", "audit"], &query).await
    }
}
