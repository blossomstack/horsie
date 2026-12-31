use serde::{Deserialize, Serialize};
use horsie_api::issues::IssueStatus;
use horsie_api::user_inbox::{UserInboxKind, UserInboxStatus, UserInboxUrgency};

/// Active top-level view rendered by `horsie-tui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewKind {
    SpacesList,
    MaintainerSession,
    RegularSession,
    SessionsList,
    IssuesList,
    IssueDetail,
    PagesList,
    PageViewer,
    Inbox,
}

/// Commands accepted identically from in-TUI shortcuts, the `:` command bar,
/// and external launchers over the Unix IPC socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum AppCommand {
    /// Open the list of all spaces.
    ShowSpaces,
    /// Switch active space (by space ID or name) and open its maintainer session.
    SwitchSpace { space: String },
    /// Open the maintainer session for the given (or active) space.
    OpenMaintainer {
        #[serde(default)]
        space: Option<String>,
    },
    /// Open the list of regular sessions in the given (or active) space.
    ShowSessions {
        #[serde(default)]
        space: Option<String>,
    },
    /// Open a specific session by ID (regular or maintainer).
    OpenSession { session_id: String },
    /// Create a new regular session in the given (or active) space and open it.
    CreateSession {
        #[serde(default)]
        space: Option<String>,
        #[serde(default)]
        title: Option<String>,
    },
    /// Open the issues list for the given (or active) space.
    ShowIssues {
        #[serde(default)]
        space: Option<String>,
    },
    /// Open the detail view for a specific issue.
    OpenIssue { issue_id: String },
    /// Move an issue to a new Kanban status.
    MoveIssueStatus {
        issue_id: String,
        status: IssueStatus,
    },
    /// Create a new issue in the given (or active) space.
    CreateIssue {
        #[serde(default)]
        space: Option<String>,
        title: String,
        #[serde(default)]
        description: Option<String>,
    },
    /// Stop/interrupt a specific session.
    StopSession { session_id: String },
    /// Archive a specific session.
    ArchiveSession { session_id: String },
    /// Open the pages list for the given (or active) space.
    ShowPages {
        #[serde(default)]
        space: Option<String>,
    },
    /// Open a specific structured page by ID.
    OpenPage { page_id: String },
    /// Submit draft responses for the given page.
    SubmitPage { page_id: String },
    /// Reopen a submitted page for editing.
    ReopenPage { page_id: String },
    /// Open the User Inbox ("For Me") view, optionally filtered to a space.
    ShowInbox {
        #[serde(default)]
        space: Option<String>,
    },
    /// Resolve a User Inbox item as "done" or "dismissed" with an optional note.
    ResolveInboxItem {
        item_id: String,
        status: String,
        #[serde(default)]
        note: Option<String>,
    },
    /// Reopen a resolved User Inbox item.
    ReopenInboxItem { item_id: String },
    /// Send a chat message to the currently open session.
    SendMessage { text: String },
    /// Interrupt the currently running turn in the active session.
    Interrupt,
    /// Force-refresh spaces and active view from `ti-server`.
    Refresh,
    /// Gracefully exit the TUI.
    Quit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpaceSnapshot {
    pub id: String,
    pub name: String,
    pub is_root: bool,
    pub workspace_dir: String,
    pub maintainer_bot_id: Option<String>,
    pub maintainer_bot_name: Option<String>,
    pub maintainer_session_id: Option<String>,
    pub maintainer_running: bool,
    pub unread_inbox_count: u64,
    pub open_issue_count: u64,
    pub session_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub id: String,
    pub space_id: String,
    pub title: String,
    pub is_running: bool,
    pub message_count: u64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssueSnapshot {
    pub id: String,
    pub space_id: String,
    pub number: i64,
    pub title: String,
    pub status: IssueStatus,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserInboxSnapshot {
    pub id: String,
    pub space_id: String,
    pub space_name: Option<String>,
    pub session_id: Option<String>,
    pub title: String,
    pub summary: String,
    pub kind: UserInboxKind,
    pub urgency: UserInboxUrgency,
    pub status: UserInboxStatus,
    pub link: Option<String>,
    pub updated_at: String,
}

/// Up-to-date state snapshot shared with external launcher apps via IPC.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub connected: bool,
    pub connection_status: String,
    pub server_url: String,
    pub active_view: ViewKind,
    pub active_space_id: Option<String>,
    pub active_space_name: Option<String>,
    pub active_session_id: Option<String>,
    pub active_session_title: Option<String>,
    pub active_session_is_maintainer: bool,
    pub active_session_running: bool,
    pub spaces: Vec<SpaceSnapshot>,
    pub sessions: Vec<SessionSnapshot>,
    pub issues: Vec<IssueSnapshot>,
    pub user_inbox_open_count: u64,
    pub user_inbox: Vec<UserInboxSnapshot>,
    pub updated_at: String,
}

/// Request sent from `horsie-ctl` or a launcher app to `horsie-tui` over Unix socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    GetState,
    Command { command: AppCommand },
}

/// Response returned by `horsie-tui` over Unix socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcResponse {
    Pong,
    State { state: StateSnapshot },
    Ack { message: String, state: StateSnapshot },
    Error { message: String },
}
