//! Regression tests for #HorsieDev/57: deleting or archiving a running session (or deleting its
//! space) must cancel its active turn, fire its cancellation token, tear down runtime resources /
//! child processes, and avoid emitting stale inbox lifecycle events.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use horsie_core::{
    AgentTarget, BotMeta, ContentBlock, InboxMessage, QuestionBroker, SessionMeta, ThinkingLevel,
    ToolCall, ToolContext,
};
use horsie_server::runtime::ServerState;
use horsie_server::ti_tools::TiStateChange;
use horsie_server::{ServerConfig, ServerHandle, start_server};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const TOKEN: &str = "test-token";

/// A stand-in `claude` CLI that records its PID, emits the init event, and blocks in `exec sleep`
/// until killed by cancellation.
fn write_hanging_claude(dir: &Path, pid_file: &Path) -> PathBuf {
    let path = dir.join("hanging-claude.sh");
    let script = format!(
        "#!/bin/sh\necho $$ > \"{}\"\nread -r _line\necho '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"fake-cc-hang\"}}'\nexec sleep 60\n",
        pid_file.display()
    );
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

async fn start(data: &TempDir, claude_binary: &Path) -> ServerHandle {
    std::fs::write(
        data.0.join("settings.json"),
        json!({
            "external_agents": {
                "claude_code": { "enabled": true, "binary_path": claude_binary.to_string_lossy() },
            }
        })
        .to_string(),
    )
    .unwrap();
    start_server(ServerConfig::local_ephemeral(
        data.0.clone(),
        Some(TOKEN.to_string()),
    ))
    .await
    .expect("start server")
}

fn space_with_maintainer(state: &ServerState, name: &str) -> (String, BotMeta) {
    let space = state.store.create_space(name).expect("create space");
    let bot = state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("create bot");
    (space.id, bot)
}

fn claude_session(state: &ServerState, space_id: &str, title: &str) -> SessionMeta {
    let sess = state
        .store
        .create_session_in_space(space_id, Some(title.to_string()), "demo", "demo-1")
        .expect("create session");
    state
        .store
        .set_session_target(
            &sess.id,
            &AgentTarget::ClaudeCode {
                model: Some("sonnet".to_string()),
            },
        )
        .expect("set target");
    state.store.get_session(&sess.id).unwrap().unwrap()
}

fn start_turn(state: &Arc<ServerState>, session_id: &str, text: &str) {
    state
        .send_or_queue_content_message_with_id(
            session_id,
            vec![ContentBlock::Text {
                text: text.to_string(),
            }],
            None,
            true,
            None,
        )
        .expect("start turn");
}

async fn wait_for_pid(pid_file: &Path) -> u32 {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(raw) = std::fs::read_to_string(pid_file) {
                if let Ok(pid) = raw.trim().parse::<u32>() {
                    return pid;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("child process should write its PID")
}

#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(unix)]
async fn assert_pid_exits(pid: u32) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while pid_is_alive(pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("child process PID {pid} is still alive after cancellation"));
}

fn session_lifecycle_events(state: &ServerState, bot: &BotMeta) -> Vec<InboxMessage> {
    state
        .store
        .list_bot_inbox_messages(&bot.id, false, 100)
        .unwrap()
        .into_iter()
        .filter(|m| {
            ["session_finished", "session_failed", "session_interrupted"]
                .contains(&m.event_type.as_str())
        })
        .collect()
}

fn active_cancel_token(state: &ServerState, session_id: &str) -> CancellationToken {
    state
        .active_runs
        .lock()
        .expect("active_runs")
        .get(session_id)
        .cloned()
        .expect("expected active run token")
}

#[cfg(unix)] // Unix-only: runs commands via /bin/sh and Unix process groups; Windows shell support is #HorsieDev/211 phase 2
#[tokio::test]
async fn http_delete_cancels_running_session_and_kills_child() {
    let data = TempDir::new("ti-del-http");
    let pid_file = data.0.join("child.pid");
    let claude = write_hanging_claude(&data.0, &pid_file);
    let srv = start(&data, &claude).await;
    let state = srv.state.clone();

    let (space_id, bot) = space_with_maintainer(&state, "DelHttp");
    let sess = claude_session(&state, &space_id, "Running session");

    start_turn(&state, &sess.id, "do long work");
    let pid = wait_for_pid(&pid_file).await;
    assert!(state.is_session_running(&sess.id));
    let cancel_tok = active_cancel_token(&state, &sess.id);

    let client = reqwest::Client::new();
    let resp = client
        .delete(format!("{}/api/v1/sessions/{}", srv.base_url(), sess.id))
        .bearer_auth(TOKEN)
        .send()
        .await
        .expect("DELETE /sessions/{id}");
    assert!(resp.status().is_success(), "status: {}", resp.status());

    assert!(
        cancel_tok.is_cancelled(),
        "deletion must cancel the active turn token"
    );
    assert!(
        !state.is_session_running(&sess.id),
        "session must no longer be running when delete completes"
    );
    #[cfg(unix)]
    assert_pid_exits(pid).await;
    assert!(
        state.store.get_session(&sess.id).unwrap().is_none(),
        "session must be deleted from store"
    );
    assert!(
        session_lifecycle_events(&state, &bot).is_empty(),
        "deleted session must not emit stale lifecycle inbox events"
    );

    let _ = srv.shutdown().await;
}

#[cfg(unix)] // Unix-only: runs commands via /bin/sh and Unix process groups; Windows shell support is #HorsieDev/211 phase 2
#[tokio::test]
async fn http_archive_cancels_running_session_and_kills_child() {
    let data = TempDir::new("ti-arch-http");
    let pid_file = data.0.join("child.pid");
    let claude = write_hanging_claude(&data.0, &pid_file);
    let srv = start(&data, &claude).await;
    let state = srv.state.clone();

    let (space_id, bot) = space_with_maintainer(&state, "ArchHttp");
    let sess = claude_session(&state, &space_id, "Running session");

    start_turn(&state, &sess.id, "do long work");
    let pid = wait_for_pid(&pid_file).await;
    assert!(state.is_session_running(&sess.id));
    let cancel_tok = active_cancel_token(&state, &sess.id);

    let client = reqwest::Client::new();
    let resp = client
        .post(format!(
            "{}/api/v1/sessions/{}/archive",
            srv.base_url(),
            sess.id
        ))
        .bearer_auth(TOKEN)
        .send()
        .await
        .expect("POST /sessions/{id}/archive");
    assert!(resp.status().is_success(), "status: {}", resp.status());

    assert!(
        cancel_tok.is_cancelled(),
        "archiving must cancel the active turn token"
    );
    assert!(
        !state.is_session_running(&sess.id),
        "session must no longer be running when archive completes"
    );
    #[cfg(unix)]
    assert_pid_exits(pid).await;
    let archived = state
        .store
        .get_session(&sess.id)
        .unwrap()
        .expect("archived session remains in store");
    assert!(archived.archived_at.is_some());
    assert!(
        session_lifecycle_events(&state, &bot).is_empty(),
        "archived session must not emit stale lifecycle inbox events"
    );

    let _ = srv.shutdown().await;
}

#[cfg(unix)] // Unix-only: runs commands via /bin/sh and Unix process groups; Windows shell support is #HorsieDev/211 phase 2
#[tokio::test]
async fn space_sessions_delete_and_archive_cancel_running_turns_and_kill_children() {
    let data = TempDir::new("ti-del-tool");
    let pid_file_del = data.0.join("child-del.pid");
    let claude_del = write_hanging_claude(&data.0, &pid_file_del);
    let srv = start(&data, &claude_del).await;
    let state = srv.state.clone();

    let (space_id, bot) = space_with_maintainer(&state, "DelTool");
    let sess_del = claude_session(&state, &space_id, "To delete via tool");

    start_turn(&state, &sess_del.id, "do long work");
    let pid_del = wait_for_pid(&pid_file_del).await;
    assert!(state.is_session_running(&sess_del.id));
    let cancel_tok_del = active_cancel_token(&state, &sess_del.id);

    let tool = state
        .extensions
        .tools
        .get("space_sessions")
        .expect("space_sessions tool");
    let (ev_tx, _) = broadcast::channel(8);
    let ctx = ToolContext {
        session_id: bot.session_id.clone(),
        working_dir: data.0.clone(),
        cancel: CancellationToken::new(),
        events: ev_tx,
        question_broker: QuestionBroker::new(),
        subagent_executor: None,
    };

    let res = tool
        .execute(
            &ToolCall {
                id: "call-del".to_string(),
                name: "space_sessions".to_string(),
                arguments: json!({
                    "action": "delete",
                    "session_id": sess_del.id,
                }),
                provider_meta: Default::default(),
            },
            &ctx,
        )
        .await
        .expect("space_sessions delete");
    assert!(!res.is_error, "space_sessions delete failed: {:?}", res);
    let text = res
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["ok"], true);

    assert!(
        cancel_tok_del.is_cancelled(),
        "space_sessions delete must cancel the active turn token"
    );
    assert!(
        !state.is_session_running(&sess_del.id),
        "session must not be running after space_sessions delete returns"
    );
    #[cfg(unix)]
    assert_pid_exits(pid_del).await;
    assert!(state.store.get_session(&sess_del.id).unwrap().is_none());

    // Now test `space_sessions archive` on a running session as well.
    let _ = std::fs::remove_file(&pid_file_del);
    let sess_arch = claude_session(&state, &space_id, "To archive via tool");
    start_turn(&state, &sess_arch.id, "do long work");
    let pid_arch = wait_for_pid(&pid_file_del).await;
    assert!(state.is_session_running(&sess_arch.id));
    let cancel_tok_arch = active_cancel_token(&state, &sess_arch.id);

    let res = tool
        .execute(
            &ToolCall {
                id: "call-arch".to_string(),
                name: "space_sessions".to_string(),
                arguments: json!({
                    "action": "archive",
                    "session_id": sess_arch.id,
                }),
                provider_meta: Default::default(),
            },
            &ctx,
        )
        .await
        .expect("space_sessions archive");
    assert!(!res.is_error, "space_sessions archive failed: {:?}", res);

    assert!(
        cancel_tok_arch.is_cancelled(),
        "space_sessions archive must cancel the active turn token"
    );
    assert!(
        !state.is_session_running(&sess_arch.id),
        "session must not be running after space_sessions archive returns"
    );
    #[cfg(unix)]
    assert_pid_exits(pid_arch).await;
    assert!(
        state
            .store
            .get_session(&sess_arch.id)
            .unwrap()
            .unwrap()
            .archived_at
            .is_some()
    );
    assert!(
        session_lifecycle_events(&state, &bot).is_empty(),
        "tool-cancelled sessions must not emit stale lifecycle inbox events"
    );

    let _ = srv.shutdown().await;
}

#[cfg(unix)] // Unix-only: runs commands via /bin/sh and Unix process groups; Windows shell support is #HorsieDev/211 phase 2
#[tokio::test]
async fn http_delete_space_cancels_all_running_sessions_in_space() {
    let data = TempDir::new("ti-del-space");
    let pid_file = data.0.join("child-space.pid");
    let claude = write_hanging_claude(&data.0, &pid_file);
    let srv = start(&data, &claude).await;
    let state = srv.state.clone();

    // Ensure at least two user spaces exist so deleting the second is allowed.
    let _keep = state.store.create_space("KeepSpace").expect("keep space");
    let (space_id, _bot) = space_with_maintainer(&state, "DropSpace");
    let sess = claude_session(&state, &space_id, "Running in doomed space");

    start_turn(&state, &sess.id, "do long work");
    let pid = wait_for_pid(&pid_file).await;
    assert!(state.is_session_running(&sess.id));
    let cancel_tok = active_cancel_token(&state, &sess.id);

    let client = reqwest::Client::new();
    let resp = client
        .delete(format!("{}/api/v1/spaces/{}", srv.base_url(), space_id))
        .bearer_auth(TOKEN)
        .send()
        .await
        .expect("DELETE /spaces/{id}");
    assert!(resp.status().is_success(), "status: {}", resp.status());

    assert!(
        cancel_tok.is_cancelled(),
        "space deletion must cancel running sessions in that space"
    );
    assert!(
        !state.is_session_running(&sess.id),
        "session must not be running after space delete completes"
    );
    #[cfg(unix)]
    assert_pid_exits(pid).await;
    assert!(state.store.get_space(&space_id).unwrap().is_none());
    assert!(state.store.get_session(&sess.id).unwrap().is_none());

    let _ = srv.shutdown().await;
}

#[cfg(unix)] // Unix-only: runs commands via /bin/sh and Unix process groups; Windows shell support is #HorsieDev/211 phase 2
#[tokio::test]
async fn ti_state_bridge_cancels_even_when_drive_sessions_is_false() {
    let data = TempDir::new("ti-bridge-cancel");
    let pid_file = data.0.join("child-bridge.pid");
    let claude = write_hanging_claude(&data.0, &pid_file);
    let srv = start(&data, &claude).await;
    let state = srv.state.clone();

    // Attach an additional bridge configured like desktop embedded mode (`drive_sessions = false`).
    let (tx, rx) = broadcast::channel(16);
    state.spawn_ti_state_bridge(rx, false);

    let (space_id, _bot) = space_with_maintainer(&state, "BridgeSpace");
    let sess = claude_session(&state, &space_id, "Running under desktop mode");

    start_turn(&state, &sess.id, "do long work");
    let pid = wait_for_pid(&pid_file).await;
    assert!(state.is_session_running(&sess.id));
    let cancel_tok = active_cancel_token(&state, &sess.id);

    tx.send(TiStateChange::CancelSession {
        session_id: sess.id.clone(),
    })
    .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        while !cancel_tok.is_cancelled() || state.is_session_running(&sess.id) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("CancelSession event should cancel running session even with drive_sessions=false");

    #[cfg(unix)]
    assert_pid_exits(pid).await;

    let _ = srv.shutdown().await;
}
