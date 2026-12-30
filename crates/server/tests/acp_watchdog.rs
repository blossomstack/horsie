//! Integration tests for #HorsieDev/133:
//! 1. ACP idle-hang watchdog kills & evicts a wedged `agy acp` worker, clears `running`,
//!    emits TurnEnd / `session_failed`, and drains queued `pending_messages` onto a fresh worker.
//! 2. Consecutive idle-hang guard prevents infinite retry loops when prompts repeatedly wedge.
//! 3. `horsie_bots(action: "reset_worker")` kills/evicts a wedged bot worker, recovers `running`,
//!    optionally drains `pending_messages`, and preserves root-bot-only visibility/gate rules.
//! 4. `space_sessions(action: "stop")` evicts/kills a wedged ACP worker when `session/cancel`
//!    times out.

#![cfg(unix)]

use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use horsie_core::{
    AgentTarget, BotMeta, ContentBlock, InboxSeverity, Message, QuestionBroker, Role, SessionMeta,
    ThinkingLevel, ToolCall, ToolContext,
};
use horsie_extensions::session_store::{BUILTIN_TI_BOT_ID, BUILTIN_TI_SESSION_ID};
use horsie_server::runtime::ServerState;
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

fn write_fake_agy(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("fake-agy.sh");
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

async fn start_with_agy(data: &TempDir, agy_binary: &Path) -> ServerHandle {
    std::fs::write(
        data.0.join("settings.json"),
        json!({
            "external_agents": {
                "agy": { "enabled": true, "binary_path": agy_binary.to_string_lossy() },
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

fn agy_session(state: &ServerState, space_id: &str, title: &str) -> SessionMeta {
    let sess = state
        .store
        .create_session_with_target(
            space_id,
            Some(title.to_string()),
            AgentTarget::agy(Some("gemini-4-neon-medium".to_string())),
        )
        .expect("create agy session");
    state.store.get_session(&sess.id).unwrap().unwrap()
}

fn pid_is_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

async fn wait_for_pids(pids_file: &Path, expected_count: usize) -> Vec<u32> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(raw) = std::fs::read_to_string(pids_file) {
                let pids: Vec<u32> = raw
                    .lines()
                    .filter_map(|l| l.trim().parse::<u32>().ok())
                    .collect();
                if pids.len() >= expected_count {
                    return pids;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected at least {expected_count} PIDs in {}", pids_file.display()))
}

async fn wait_until_idle(state: &ServerState, session_id: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while state.is_session_running(session_id) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("session {session_id} stayed running"));
}

fn tool_ctx(session_id: &str, working_dir: &Path) -> ToolContext {
    let (events, _) = broadcast::channel(64);
    ToolContext {
        session_id: session_id.to_string(),
        working_dir: working_dir.to_path_buf(),
        cancel: CancellationToken::new(),
        question_broker: QuestionBroker::new(),
        events,
        subagent_executor: None,
    }
}

#[tokio::test]
async fn acp_idle_hang_watchdog_recovers_and_drains_pending_messages_on_fresh_worker() {
    let data = TempDir::new("ti-srv-acp-wd");
    let fake_agy = write_fake_agy(
        &data.0,
        r#"#!/bin/sh
DIR="$(dirname "$0")"
echo "$$" >> "$DIR/pids.log"
COUNT_FILE="$DIR/spawns.count"
N=0
if [ -f "$COUNT_FILE" ]; then N=$(cat "$COUNT_FILE"); fi
N=$((N + 1))
echo "$N" > "$COUNT_FILE"
id_of() { printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":1}}" ;;
    *'"method":"session/resume"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/new"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessionId\":\"agy-srv-wd-1\"}}" ;;
    *'"method":"session/set_'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/prompt"'*)
      if [ "$N" -eq 1 ]; then
        echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-srv-wd-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"wedged-1"}}}}'
        # Hang forever without replying to session/prompt
      else
        echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-srv-wd-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"recovered-on-fresh-worker"}}}}'
        echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"stopReason\":\"end_turn\"}}"
      fi ;;
  esac
done
"#,
    );

    let srv = start_with_agy(&data, &fake_agy).await;
    let state = srv.state.clone();
    state.agy.set_idle_hang_timeout(Duration::from_millis(250));

    let (space_id, maintainer) = space_with_maintainer(&state, "WatchdogSpace");
    let sess = agy_session(&state, &space_id, "Wedged ACP session");

    // Start turn 1 (interactive: unattended = false).
    state
        .send_or_queue_content_message_with_id(
            &sess.id,
            vec![ContentBlock::Text {
                text: "turn 1 will wedge".into(),
            }],
            None,
            false,
            None,
        )
        .expect("start turn 1");

    // Wait for worker 1 to boot and start running.
    let pids_file = data.0.join("pids.log");
    let pids1 = wait_for_pids(&pids_file, 1).await;
    assert!(state.is_session_running(&sess.id));

    // Enqueue a queued pending message (unattended = true so it stays in pending_messages rather
    // than being steered into the wedged worker).
    let (_, queued) = state
        .send_or_queue_content_message_with_id(
            &sess.id,
            vec![ContentBlock::Text {
                text: "queued follow-up".into(),
            }],
            None,
            true,
            None,
        )
        .expect("queue follow-up");
    assert!(queued, "second message should be queued while turn 1 is running");

    // Wait for watchdog to kill worker 1, spawn worker 2 to drain the queued message, and go idle.
    let pids2 = wait_for_pids(&pids_file, 2).await;
    wait_until_idle(&state, &sess.id).await;

    assert_ne!(pids1[0], pids2[1], "queued message must run on a fresh worker PID");
    assert!(
        !pid_is_alive(pids1[0]),
        "wedged worker PID {} must be killed and reaped",
        pids1[0]
    );
    assert!(
        state.store.list_pending_messages(&sess.id).unwrap().is_empty(),
        "pending_messages must be drained"
    );

    let history = state.store.load_active_context(&sess.id).unwrap();
    assert!(
        history.iter().any(|m| {
            m.role == Role::Assistant
                && m.content.iter().any(|b| {
                    matches!(b, ContentBlock::Text { text } if text.contains("recovered-on-fresh-worker"))
                })
        }),
        "expected recovered reply from fresh worker in history: {history:?}"
    );

    // Maintainer bot inbox should have recorded the `session_failed` lifecycle event for turn 1.
    let inbox = state
        .store
        .list_bot_inbox_messages(&maintainer.id, true, 50)
        .unwrap();
    assert!(
        inbox.iter().any(|m| m.event_type == "session_failed"),
        "expected session_failed inbox event for wedged turn: {inbox:?}"
    );

    let _ = srv.shutdown().await;
}

#[tokio::test]
async fn acp_idle_hang_consecutive_guard_prevents_infinite_retry_loop() {
    let data = TempDir::new("ti-srv-acp-guard");
    let fake_agy = write_fake_agy(
        &data.0,
        r#"#!/bin/sh
DIR="$(dirname "$0")"
echo "$$" >> "$DIR/pids.log"
id_of() { printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":1}}" ;;
    *'"method":"session/resume"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/new"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessionId\":\"agy-guard-1\"}}" ;;
    *'"method":"session/set_'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/prompt"'*)
      # Always wedge on every spawn!
      : ;;
  esac
done
"#,
    );

    let srv = start_with_agy(&data, &fake_agy).await;
    let state = srv.state.clone();
    state.agy.set_idle_hang_timeout(Duration::from_millis(180));

    let (space_id, _maintainer) = space_with_maintainer(&state, "GuardSpace");
    let sess = agy_session(&state, &space_id, "Repeatedly wedging session");

    state
        .send_or_queue_content_message_with_id(
            &sess.id,
            vec![ContentBlock::Text { text: "msg 1".into() }],
            None,
            false,
            None,
        )
        .unwrap();

    let pids_file = data.0.join("pids.log");
    let _ = wait_for_pids(&pids_file, 1).await;

    // Queue 3 more messages (unattended = true so they stay queued for next_session_messages).
    for i in 2..=4 {
        state
            .store
            .enqueue_pending_message_with_mode(
                &sess.id,
                &Message::user_text(format!("msg {i}")),
                true,
            )
            .unwrap();
    }

    // Loop must stop after MAX_CONSECUTIVE_IDLE_HANGS (2) and flip running -> false.
    wait_until_idle(&state, &sess.id).await;

    let pids: Vec<u32> = std::fs::read_to_string(&pids_file)
        .unwrap()
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect();
    assert_eq!(
        pids.len(),
        2,
        "consecutive idle-hang guard must stop after 2 hangs, got {} spawns: {pids:?}",
        pids.len()
    );
    for pid in pids {
        assert!(!pid_is_alive(pid), "wedged worker PID {pid} must be dead");
    }
    let remaining = state.store.list_pending_messages(&sess.id).unwrap();
    assert_eq!(
        remaining.len(),
        2,
        "remaining queued messages (msg 3, msg 4) must be preserved, not dropped"
    );

    let _ = srv.shutdown().await;
}

#[tokio::test]
async fn horsie_bots_reset_worker_recovers_wedged_bot_and_drains_pending_and_respects_gate() {
    let data = TempDir::new("ti-srv-bot-reset");
    let fake_agy = write_fake_agy(
        &data.0,
        r#"#!/bin/sh
DIR="$(dirname "$0")"
echo "$$" >> "$DIR/pids.log"
COUNT_FILE="$DIR/spawns.count"
N=0
if [ -f "$COUNT_FILE" ]; then N=$(cat "$COUNT_FILE"); fi
N=$((N + 1))
echo "$N" > "$COUNT_FILE"
id_of() { printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":1}}" ;;
    *'"method":"session/resume"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/new"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessionId\":\"agy-bot-1\"}}" ;;
    *'"method":"session/set_'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/cancel"'*)
      # Ignore cancel on spawn #1 to prove reset_worker forcefully kills it.
      ;;
    *'"method":"session/prompt"'*)
      if [ "$N" -eq 1 ]; then
        echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-bot-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"bot-wedged"}}}}'
      else
        echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-bot-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"bot-recovered"}}}}'
        echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"stopReason\":\"end_turn\"}}"
      fi ;;
  esac
done
"#,
    );

    let srv = start_with_agy(&data, &fake_agy).await;
    let state = srv.state.clone();
    // Long watchdog timeout so only explicit reset_worker triggers recovery.
    state.agy.set_idle_hang_timeout(Duration::from_secs(600));
    state.agy.set_cancel_grace(Duration::from_secs(30));

    let (_space_id, mut bot) = space_with_maintainer(&state, "BotResetSpace");
    bot.target = Some(AgentTarget::agy(Some("gemini-4-neon-medium".into())));
    state.store.update_bot(&bot).unwrap();
    state
        .store
        .set_session_target(
            &bot.session_id,
            &AgentTarget::agy(Some("gemini-4-neon-medium".into())),
        )
        .unwrap();

    // Start wedged turn on the bot.
    state
        .send_or_queue_content_message_with_id(
            &bot.session_id,
            vec![ContentBlock::Text {
                text: "initial wedged turn".into(),
            }],
            None,
            false,
            None,
        )
        .unwrap();

    let pids_file = data.0.join("pids.log");
    let pids1 = wait_for_pids(&pids_file, 1).await;
    assert!(state.is_session_running(&bot.session_id));

    // Queue a pending message on the bot (different mode so it waits in pending_messages).
    state
        .store
        .enqueue_pending_message_with_mode(
            &bot.session_id,
            &Message::user_text("queued after wedge"),
            true,
        )
        .unwrap();

    let bots_tool = state
        .extensions
        .tools
        .get("horsie_bots")
        .expect("horsie_bots tool registered");

    // Verify reset_worker is NOT marked destructive (usable in unattended root-bot turns).
    let reset_call = ToolCall {
        id: "call-reset-1".into(),
        name: "horsie_bots".into(),
        arguments: json!({
            "action": "reset_worker",
            "bot_id": bot.id,
            "drain_pending": true,
        }),
        provider_meta: Default::default(),
    };
    assert!(
        bots_tool.confirmation_required(&reset_call).is_none(),
        "reset_worker should not require interactive confirmation"
    );

    // Verify root-bot-only gate remains strictly enforced for non-root sessions.
    let mut non_root_call = reset_call.clone();
    let mut blocked = false;
    for hook in state.extensions.hooks() {
        if let horsie_core::HookAction::Block(_) = hook
            .before_tool_call(&bot.session_id, &mut non_root_call)
            .await
            .unwrap()
        {
            blocked = true;
            break;
        }
    }
    assert!(
        blocked,
        "non-root session must be blocked from calling horsie_bots(reset_worker)"
    );

    // Verify self-reset guard: built-in root bot cannot reset its own currently executing worker.
    state
        .store
        .ensure_builtin_ti_bot(ThinkingLevel::Medium)
        .unwrap();
    let self_reset_call = ToolCall {
        id: "call-self-reset".into(),
        name: "horsie_bots".into(),
        arguments: json!({
            "action": "reset_worker",
            "bot_id": BUILTIN_TI_BOT_ID,
            "drain_pending": true,
        }),
        provider_meta: Default::default(),
    };
    let self_res = bots_tool
        .execute(&self_reset_call, &tool_ctx(BUILTIN_TI_SESSION_ID, &data.0))
        .await
        .expect("self-reset execute");
    assert!(self_res.is_error, "self-reset must return an error result");
    let self_err = match &self_res.content[0] {
        ContentBlock::Text { text } => text.as_str(),
        other => panic!("unexpected self-reset content: {other:?}"),
    };
    assert!(
        self_err.contains("Cannot reset the currently executing bot's own worker"),
        "unexpected self-reset error message: {self_err}"
    );

    // Execute reset_worker as the built-in Horsie root bot.
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        bots_tool.execute(&reset_call, &tool_ctx(BUILTIN_TI_SESSION_ID, &data.0)),
    )
    .await
    .expect("reset_worker must complete promptly")
    .expect("reset_worker execute");
    assert!(!res.is_error, "unexpected tool error: {res:?}");

    let body: Value = match &res.content[0] {
        ContentBlock::Text { text } => serde_json::from_str(text).unwrap(),
        other => panic!("unexpected result content: {other:?}"),
    };
    assert_eq!(body["ok"], true);
    assert_eq!(body["killed_pid"], json!(pids1[0]));
    assert_eq!(body["was_running"], true);
    assert_eq!(body["drained_pending"], true);
    assert!(
        !pid_is_alive(pids1[0]),
        "wedged bot worker PID {} must be killed",
        pids1[0]
    );

    // Wait for the drained pending message to complete on fresh worker 2.
    let pids2 = wait_for_pids(&pids_file, 2).await;
    wait_until_idle(&state, &bot.session_id).await;
    assert_ne!(pids1[0], pids2[1]);

    let history = state.store.load_active_context(&bot.session_id).unwrap();
    assert!(
        history.iter().any(|m| {
            m.role == Role::Assistant
                && m.content.iter().any(|b| {
                    matches!(b, ContentBlock::Text { text } if text.contains("bot-recovered"))
                })
        }),
        "expected drained turn to complete on fresh worker: {history:?}"
    );

    let _ = srv.shutdown().await;
}

#[tokio::test]
async fn space_sessions_stop_evicts_wedged_acp_worker_on_cancel_timeout() {
    let data = TempDir::new("ti-srv-space-stop");
    let fake_agy = write_fake_agy(
        &data.0,
        r#"#!/bin/sh
DIR="$(dirname "$0")"
echo "$$" >> "$DIR/pids.log"
id_of() { printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":1}}" ;;
    *'"method":"session/new"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessionId\":\"agy-stop-1\"}}" ;;
    *'"method":"session/set_'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/cancel"'*)
      # Ignore session/cancel so cancel grace expires.
      ;;
    *'"method":"session/prompt"'*)
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-stop-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"stuck"}}}}'
      ;;
  esac
done
"#,
    );

    let srv = start_with_agy(&data, &fake_agy).await;
    let state = srv.state.clone();
    state.agy.set_idle_hang_timeout(Duration::from_secs(600));
    state.agy.set_cancel_grace(Duration::from_millis(150));

    let (space_id, maintainer) = space_with_maintainer(&state, "StopSpace");
    let sess = agy_session(&state, &space_id, "Wedged coding session");

    state
        .send_or_queue_content_message_with_id(
            &sess.id,
            vec![ContentBlock::Text {
                text: "stuck coding task".into(),
            }],
            None,
            false,
            None,
        )
        .unwrap();

    let pids_file = data.0.join("pids.log");
    let pids = wait_for_pids(&pids_file, 1).await;
    assert!(state.is_session_running(&sess.id));

    let space_sessions = state
        .extensions
        .tools
        .get("space_sessions")
        .expect("space_sessions tool registered");
    let stop_call = ToolCall {
        id: "call-stop-1".into(),
        name: "space_sessions".into(),
        arguments: json!({
            "action": "stop",
            "session_id": sess.id,
        }),
        provider_meta: Default::default(),
    };
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        space_sessions.execute(&stop_call, &tool_ctx(&maintainer.session_id, &data.0)),
    )
    .await
    .expect("space_sessions stop must finish promptly")
    .expect("space_sessions stop execute");
    assert!(!res.is_error, "unexpected error: {res:?}");

    let body: Value = match &res.content[0] {
        ContentBlock::Text { text } => serde_json::from_str(text).unwrap(),
        other => panic!("unexpected result: {other:?}"),
    };
    assert_eq!(body["ok"], true);
    assert_eq!(body["was_running"], true);
    assert!(!state.is_session_running(&sess.id));
    assert!(
        !pid_is_alive(pids[0]),
        "wedged coding session worker PID {} must be killed and reaped",
        pids[0]
    );

    let _ = srv.shutdown().await;
}

#[tokio::test]
async fn horsie_bots_reset_worker_redelivers_queued_bot_inbox_wakeup_immediately() {
    let data = TempDir::new("ti-srv-bot-reset-wakeup");
    let fake_agy = write_fake_agy(
        &data.0,
        r#"#!/bin/sh
DIR="$(dirname "$0")"
echo "$$" >> "$DIR/pids.log"
COUNT_FILE="$DIR/spawns.count"
N=0
if [ -f "$COUNT_FILE" ]; then N=$(cat "$COUNT_FILE"); fi
N=$((N + 1))
echo "$N" > "$COUNT_FILE"
id_of() { printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":1}}" ;;
    *'"method":"session/resume"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/new"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessionId\":\"agy-wakeup-1\"}}" ;;
    *'"method":"session/set_'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}" ;;
    *'"method":"session/cancel"'*) ;;
    *'"method":"session/prompt"'*)
      if [ "$N" -eq 1 ]; then
        echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-wakeup-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"wedged-before-wakeup"}}}}'
      else
        echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-wakeup-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"wakeup-redelivered-ok"}}}}'
        echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"stopReason\":\"end_turn\"}}"
      fi ;;
  esac
done
"#,
    );

    let srv = start_with_agy(&data, &fake_agy).await;
    let state = srv.state.clone();
    state.agy.set_idle_hang_timeout(Duration::from_secs(600));
    state.agy.set_cancel_grace(Duration::from_secs(30));

    let (_space_id, mut bot) = space_with_maintainer(&state, "WakeupResetSpace");
    bot.target = Some(AgentTarget::agy(Some("gemini-4-neon-medium".into())));
    state.store.update_bot(&bot).unwrap();
    state
        .store
        .set_session_target(
            &bot.session_id,
            &AgentTarget::agy(Some("gemini-4-neon-medium".into())),
        )
        .unwrap();

    // Start wedged turn on the bot (interactive, so urgent unattended wake-up queues in pending_messages).
    state
        .send_or_queue_content_message_with_id(
            &bot.session_id,
            vec![ContentBlock::Text {
                text: "wedged initial turn".into(),
            }],
            None,
            false,
            None,
        )
        .unwrap();

    let pids_file = data.0.join("pids.log");
    let pids1 = wait_for_pids(&pids_file, 1).await;
    assert!(state.is_session_running(&bot.session_id));

    // Enqueue an urgent bot-inbox event and deliver it while the bot is wedged so its wake-up
    // prompt queues in `pending_messages` linked to `bot_inbox_deliveries`.
    let inbox_msg = state
        .store
        .enqueue_bot_inbox_message(
            &bot.id,
            "test",
            "session_failed",
            InboxSeverity::Urgent,
            "Wakeup after reset",
            "Verify queued bot-inbox wake-up redelivers immediately on reset_worker.",
            r#"{"source":"test"}"#,
        )
        .unwrap()
        .expect("enqueue_bot_inbox_message should return Some");
    state.deliver_bot_inbox_event(Some(inbox_msg));

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if state
                .store
                .pending_message_ids(&bot.session_id)
                .is_ok_and(|ids| !ids.is_empty())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("urgent bot-inbox wake-up should queue in pending_messages");

    // Reset the wedged bot worker with drain_pending: true.
    let bots_tool = state
        .extensions
        .tools
        .get("horsie_bots")
        .expect("horsie_bots tool registered");
    let reset_call = ToolCall {
        id: "call-reset-wakeup".into(),
        name: "horsie_bots".into(),
        arguments: json!({
            "action": "reset_worker",
            "bot_id": bot.id,
            "drain_pending": true,
        }),
        provider_meta: Default::default(),
    };
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        bots_tool.execute(&reset_call, &tool_ctx(BUILTIN_TI_SESSION_ID, &data.0)),
    )
    .await
    .expect("reset_worker must complete promptly")
    .expect("reset_worker execute");
    assert!(!res.is_error, "unexpected tool error: {res:?}");

    let body: Value = match &res.content[0] {
        ContentBlock::Text { text } => serde_json::from_str(text).unwrap(),
        other => panic!("unexpected result content: {other:?}"),
    };
    assert_eq!(body["ok"], true);
    assert_eq!(body["killed_pid"], json!(pids1[0]));
    assert_eq!(body["was_running"], true);
    assert_eq!(
        body["drained_pending"], true,
        "requeued bot-inbox wake-up must be redelivered immediately on drain_pending: true"
    );

    let pids2 = wait_for_pids(&pids_file, 2).await;
    wait_until_idle(&state, &bot.session_id).await;
    assert_ne!(pids1[0], pids2[1]);
    assert!(!pid_is_alive(pids1[0]));

    let history = state.store.load_active_context(&bot.session_id).unwrap();
    assert!(
        history.iter().any(|m| {
            m.role == Role::Assistant
                && m.content.iter().any(|b| {
                    matches!(b, ContentBlock::Text { text } if text.contains("wakeup-redelivered-ok"))
                })
        }),
        "expected redelivered wake-up turn to complete on fresh worker: {history:?}"
    );
    assert!(
        state
            .store
            .list_unnotified_bot_inbox_messages(&bot.id)
            .unwrap()
            .is_empty(),
        "bot-inbox wake-up should be marked notified/delivered"
    );

    let _ = srv.shutdown().await;
}
