//! Regression tests for #HorsieDev/23: real user messages arriving alongside/during Bot Inbox
//! wake-ups must never be merged into a wake-up turn/envelope, and a real user turn ending with
//! `"No response requested."` or an empty reply must be flagged clearly.

// Unix-only: every test here drives a fake agent CLI written as a shebang script (#HorsieDev/211).
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use horsie_server::ti_tools::MessageDeliveryMode;
use horsie_core::{AgentTarget, BotMeta, ContentBlock, InboxSeverity, Role, ThinkingLevel};
use horsie_server::{ServerConfig, ServerHandle, start_server};
use uuid::Uuid;

/// Fake Claude Code CLI that logs every stdin `user` message it receives (one JSON line per
/// stdin message in `received.jsonl`).
/// - While `HOLD_FILE` exists in its directory, the CLI stays mid-turn after emitting a tool
///   result (giving mid-turn steering a chance to fire) until `HOLD_FILE` is removed.
/// - If `SILENT_REPLY` exists in its directory, it replies `"No response requested."`.
/// - Otherwise it replies `"reply:<content>"`.
const FAKE_CLI: &str = r#"#!/usr/bin/env python3
import json, os, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
LOG = os.path.join(HERE, "received.jsonl")
HOLD = os.path.join(HERE, "HOLD")
SILENT = os.path.join(HERE, "SILENT")
STARTED = os.path.join(HERE, "STARTED")

def emit(obj):
    print(json.dumps(obj), flush=True)

def state(s):
    emit({"type": "system", "subtype": "session_state_changed", "state": s})

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    payload = json.loads(line)
    msg = payload["message"]
    content = msg.get("content", "")
    with open(LOG, "a") as f:
        f.write(json.dumps({"pid": os.getpid(), "content": content}) + "\n")
    emit({"type": "user", "isReplay": True, "message": msg})
    state("running")
    emit({"type": "system", "subtype": "init", "session_id": "fake-cc-lost-msgs"})
    with open(STARTED, "a") as f:
        f.write("1\n")
    if os.path.exists(HOLD):
        # Wait until the test releases the hold, then emit a tool_result boundary so any
        # mid-turn steering hook in Ti gets a chance to run before the turn finishes.
        while os.path.exists(HOLD):
            time.sleep(0.05)
        emit({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": "done"}
        ]}})
        time.sleep(0.05)
    if os.path.exists(SILENT):
        reply = "No response requested."
    else:
        reply = f"reply:{content}"
    emit({"type": "assistant", "message": {"id": "m%d" % time.time_ns(),
          "content": [{"type": "text", "text": reply}]}})
    emit({"type": "result", "subtype": "success", "session_id": "fake-cc-lost-msgs",
          "stop_reason": "end_turn", "is_error": False, "result": reply})
    state("idle")
"#;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn start(data_dir: &Path) -> ServerHandle {
    start_server(ServerConfig::local_ephemeral(
        data_dir.to_path_buf(),
        Some("lost-msgs-token".to_string()),
    ))
    .await
    .expect("start server")
}

fn use_fake_claude(handle: &ServerHandle, bin_dir: &Path) {
    let bin = bin_dir.join("claude");
    std::fs::write(&bin, FAKE_CLI).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    handle
        .state
        .settings
        .update(|s| {
            let agents = &mut s.external_agents;
            agents.claude_code.enabled = true;
            agents.claude_code.binary_path = bin.to_string_lossy().into_owned();
            s.default_target = Some(AgentTarget::claude_code(None));
        })
        .unwrap();
}

fn space_bot(handle: &ServerHandle) -> BotMeta {
    let space = handle.state.store.create_space("Work").unwrap();
    handle
        .state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .unwrap()
}

fn enqueue_urgent(handle: &ServerHandle, bot: &BotMeta, title: &str) -> horsie_core::InboxMessage {
    handle
        .state
        .store
        .enqueue_bot_inbox_message(
            &bot.id,
            &bot.space_id,
            "session_failed",
            InboxSeverity::Urgent,
            title,
            &format!("Body for {title}"),
            "{}",
        )
        .unwrap()
        .expect("enqueued")
}

fn received_stdin_prompts(bin_dir: &Path) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(bin_dir.join("received.jsonl")) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| v.get("content").and_then(|c| c.as_str()).map(str::to_string))
        .collect()
}

fn transcript(handle: &ServerHandle, session_id: &str) -> Vec<(Role, String)> {
    handle
        .state
        .store
        .load_messages(session_id)
        .unwrap()
        .into_iter()
        .map(|m| {
            let text = m
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>();
            (m.role, text)
        })
        .collect()
}

async fn wait_for(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    while tokio::time::Instant::now() < deadline {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out after {secs}s waiting for {what}");
}

#[tokio::test]
async fn user_message_arriving_mid_wakeup_runs_as_distinct_turn_before_queued_wakeups() {
    let data = TempDir::new("ti-lost-msgs-mid-wake-data");
    let bin = TempDir::new("ti-lost-msgs-mid-wake-bin");
    let handle = start(&data.0).await;
    use_fake_claude(&handle, &bin.0);
    let bot = space_bot(&handle);

    // Hold the first wake-up mid-turn so we can queue another wake-up AND a real user message.
    std::fs::write(bin.0.join("HOLD"), "").unwrap();

    let wake1 = enqueue_urgent(&handle, &bot, "Wakeup-1");
    handle.state.deliver_bot_inbox_event(Some(wake1));

    wait_for("first wake-up to enter CLI", 10, || {
        bin.0.join("STARTED").exists()
    })
    .await;

    // Queue a second wake-up behind the running wake-up.
    let wake2 = enqueue_urgent(&handle, &bot, "Wakeup-2");
    handle.state.deliver_bot_inbox_event(Some(wake2));
    wait_for("second wake-up to queue", 10, || {
        handle
            .state
            .store
            .pending_message_ids(&bot.session_id)
            .is_ok_and(|ids| ids.len() == 1)
    })
    .await;

    // Now send a real user message while the first wake-up is running and the second is queued.
    let (_msg_id, queued, delivery) = handle
        .state
        .send_or_queue_content_message_with_delivery(
            &bot.session_id,
            vec![ContentBlock::Text {
                text: "Please increase the concurrency limit".to_string(),
            }],
            None,
            false,
            None,
        )
        .unwrap();
    assert!(queued);
    assert_eq!(
        delivery,
        MessageDeliveryMode::Queued,
        "a real user message arriving during an unattended wake-up must be queued for its own turn, not steered into the wake-up"
    );

    // Release the hold and wait for all 3 turns to complete.
    std::fs::remove_file(bin.0.join("HOLD")).unwrap();
    wait_for("all three turns to finish", 15, || {
        received_stdin_prompts(&bin.0).len() == 3 && !handle.state.is_session_running(&bot.session_id)
    })
    .await;

    let prompts = received_stdin_prompts(&bin.0);
    assert_eq!(prompts.len(), 3, "expected 3 distinct CLI prompts: {prompts:?}");

    // Turn 1: only Wakeup-1 (must NOT contain the user message).
    assert!(prompts[0].contains("Wakeup-1"));
    assert!(
        !prompts[0].contains("Please increase the concurrency limit"),
        "user message leaked into wake-up turn 1: {}",
        prompts[0]
    );

    // Turn 2: prioritized real user message, completely free of any Bot Inbox envelope!
    assert_eq!(
        prompts[1], "Please increase the concurrency limit",
        "real user message must run as its own clean turn before queued wake-ups"
    );

    // Turn 3: Wakeup-2 in its own separate wake-up turn.
    assert!(prompts[2].contains("Wakeup-2"));
    assert!(!prompts[2].contains("Please increase the concurrency limit"));

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn wakeup_arriving_mid_user_turn_does_not_inject_into_user_turn() {
    let data = TempDir::new("ti-lost-msgs-mid-user-data");
    let bin = TempDir::new("ti-lost-msgs-mid-user-bin");
    let handle = start(&data.0).await;
    use_fake_claude(&handle, &bin.0);
    let bot = space_bot(&handle);

    std::fs::write(bin.0.join("HOLD"), "").unwrap();

    handle
        .state
        .send_or_queue_message(
            &bot.session_id,
            "Handle the attachments request".to_string(),
            None,
            false,
        )
        .unwrap();

    wait_for("user turn to enter CLI", 10, || {
        bin.0.join("STARTED").exists()
    })
    .await;

    // An urgent wake-up arrives while the user turn is active.
    let wake = enqueue_urgent(&handle, &bot, "MidUserWake");
    handle.state.deliver_bot_inbox_event(Some(wake));
    wait_for("wake-up to queue behind user turn", 10, || {
        handle
            .state
            .store
            .pending_message_ids(&bot.session_id)
            .is_ok_and(|ids| ids.len() == 1)
    })
    .await;

    std::fs::remove_file(bin.0.join("HOLD")).unwrap();
    wait_for("both turns to finish", 15, || {
        received_stdin_prompts(&bin.0).len() == 2 && !handle.state.is_session_running(&bot.session_id)
    })
    .await;

    let prompts = received_stdin_prompts(&bin.0);
    assert_eq!(prompts.len(), 2, "expected 2 distinct prompts: {prompts:?}");
    assert_eq!(prompts[0], "Handle the attachments request");
    assert!(prompts[1].contains("MidUserWake"));
    assert!(!prompts[1].contains("Handle the attachments request"));

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn no_response_requested_flags_real_user_turn_but_not_unattended_wakeup() {
    let data = TempDir::new("ti-lost-msgs-silent-data");
    let bin = TempDir::new("ti-lost-msgs-silent-bin");
    let handle = start(&data.0).await;
    use_fake_claude(&handle, &bin.0);
    let bot = space_bot(&handle);

    std::fs::write(bin.0.join("SILENT"), "").unwrap();

    // 1. An unattended wake-up replying "No response requested." is fine (no error notice).
    let wake = enqueue_urgent(&handle, &bot, "NoOpWake");
    handle.state.deliver_bot_inbox_event(Some(wake));
    wait_for("wake-up turn to finish", 10, || {
        let t = transcript(&handle, &bot.session_id);
        t.iter()
            .any(|(r, x)| *r == Role::Assistant && x == "No response requested.")
            && !handle.state.is_session_running(&bot.session_id)
    })
    .await;
    let notices_after_wake = handle
        .state
        .store
        .load_trailing_notices(&bot.session_id)
        .unwrap();
    assert!(
        notices_after_wake.is_empty(),
        "unattended wake-up should not record a silent-reply notice: {notices_after_wake:?}"
    );

    // 2. A real user message receiving "No response requested." MUST record a clear notice.
    handle
        .state
        .send_or_queue_message(
            &bot.session_id,
            "Are you there?".to_string(),
            None,
            false,
        )
        .unwrap();
    wait_for("user turn to finish", 10, || {
        let t = transcript(&handle, &bot.session_id);
        t.iter().any(|(r, x)| *r == Role::User && x == "Are you there?")
            && !handle.state.is_session_running(&bot.session_id)
    })
    .await;
    let notices_after_user = handle
        .state
        .store
        .load_trailing_notices(&bot.session_id)
        .unwrap();
    assert!(
        notices_after_user
            .iter()
            .any(|(msg, is_err)| *is_err && msg.contains("No response requested.")),
        "expected silent-reply warning notice after real user turn, got: {notices_after_user:?}"
    );

    handle.shutdown().await.expect("shutdown");
}
