//! After a restart the space maintainer gets a turn for `app_started` and its interval schedules
//! fire again; a wake-up whose turn fails (e.g. a usage limit) is delivered again (#TiAgent/29).

use chrono::Utc;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use ti_core::{AgentTarget, BotMeta, ContentBlock, InboxSeverity, Role, ThinkingLevel};
use ti_extensions::scheduler::{ScheduleKind, ScheduledTask};
use ti_server::{ServerConfig, ServerHandle, start_server};
use uuid::Uuid;

/// A Claude Code CLI: each stdin message gets one turn. With `HANG` in its directory the turn
/// never ends (a bot mid-turn); with `LIMIT` it fails like a hit usage limit; otherwise it
/// answers `ok`.
const FAKE_CLI: &str = r#"#!/usr/bin/env python3
import json, os, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))

def emit(obj):
    print(json.dumps(obj), flush=True)

def state(s):
    emit({"type": "system", "subtype": "session_state_changed", "state": s})

for line in sys.stdin:
    msg = json.loads(line)["message"]
    emit({"type": "user", "isReplay": True, "message": msg})
    state("running")
    emit({"type": "system", "subtype": "init", "session_id": "fake-cc-restart"})
    if os.path.exists(os.path.join(HERE, "HANG")):
        while True:
            time.sleep(1)
    if os.path.exists(os.path.join(HERE, "LIMIT")):
        text = "You've hit your 5-hour limit"
        emit({"type": "assistant", "message": {"id": "m%d" % time.time_ns(),
              "content": [{"type": "text", "text": text}]}})
        emit({"type": "result", "subtype": "success", "session_id": "fake-cc-restart",
              "is_error": True, "result": text})
    else:
        emit({"type": "assistant", "message": {"id": "m%d" % time.time_ns(),
              "content": [{"type": "text", "text": "ok"}]}})
        emit({"type": "result", "subtype": "success", "session_id": "fake-cc-restart",
              "stop_reason": "end_turn", "is_error": False, "result": "ok"})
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
        Some("restart-wake-token".to_string()),
    ))
    .await
    .expect("start server")
}

/// Points every bot at a fake Claude Code CLI in `bin_dir` (persisted in the data dir).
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

/// `(role, text)` of every message in a session.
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

/// Number of wake-up prompts carrying `event_type` that the bot answered with `ok`.
fn answered_wakes(handle: &ServerHandle, bot: &BotMeta, event_type: &str) -> usize {
    let t = transcript(handle, &bot.session_id);
    t.windows(2)
        .filter(|w| {
            w[0].0 == Role::User
                && w[0].1.contains(&format!("][{event_type}]"))
                && w[1].0 == Role::Assistant
                && w[1].1 == "ok"
        })
        .count()
}

async fn wait_for(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    while tokio::time::Instant::now() < deadline {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out after {secs}s waiting for {what}");
}

fn schedule_fired_count(handle: &ServerHandle, bot: &BotMeta) -> usize {
    handle
        .state
        .store
        .list_bot_inbox_messages(&bot.id, true, 1000)
        .unwrap()
        .iter()
        .filter(|m| m.event_type == "schedule_fired")
        .count()
}

#[tokio::test]
async fn restart_mid_turn_wakes_the_maintainer_and_schedules_fire_again() {
    let data = TempDir::new("ti-restart-wake-data");
    let bin = TempDir::new("ti-restart-wake-bin");

    // First run: the maintainer is mid-turn when the server stops; its schedule fired already.
    let first = start(&data.0).await;
    use_fake_claude(&first, &bin.0);
    let bot = space_bot(&first);
    std::fs::write(bin.0.join("HANG"), "").unwrap();
    first
        .state
        .send_or_queue_message(&bot.session_id, "long task".into(), None, false)
        .unwrap();
    wait_for("the bot turn to start", 10, || {
        first.state.is_session_running(&bot.session_id)
    })
    .await;
    let now = Utc::now();
    first
        .state
        .store
        .create_schedule(&ScheduledTask {
            id: "sched_restart".into(),
            session_id: bot.session_id.clone(),
            label: Some("check-in".into()),
            prompt: "Check in.".into(),
            kind: ScheduleKind::Interval { interval_secs: 5 },
            next_run_at: Some(now),
            last_run_at: None,
            run_count: 0,
            max_runs: None,
            enabled: true,
            paused_by_bot: false,
            severity: InboxSeverity::Urgent,
            created_at: now,
        })
        .unwrap();
    wait_for("the schedule to fire before the restart", 5, || {
        schedule_fired_count(&first, &bot) == 1
    })
    .await;
    first.shutdown().await.expect("shutdown");

    // Second run: the CLI works again.
    std::fs::remove_file(bin.0.join("HANG")).unwrap();
    let second = start(&data.0).await;
    assert!(!second.state.store.get_bot(&bot.id).unwrap().unwrap().paused);

    wait_for("a turn for app_started", 15, || {
        answered_wakes(&second, &bot, "app_started") == 1
    })
    .await;
    let restarted_at = Utc::now();
    // Within one interval (5 s, plus tick and turn slack) the schedule fires and wakes the bot.
    wait_for("the schedule to fire after the restart", 12, || {
        second
            .state
            .store
            .list_bot_inbox_messages(&bot.id, true, 1000)
            .unwrap()
            .iter()
            .any(|m| m.event_type == "schedule_fired" && m.created_at >= restarted_at)
    })
    .await;
    wait_for("a turn for the schedule", 15, || {
        answered_wakes(&second, &bot, "schedule_fired") >= 1
    })
    .await;

    second.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn failed_wake_up_turn_is_delivered_again() {
    let data = TempDir::new("ti-wake-retry-data");
    let bin = TempDir::new("ti-wake-retry-bin");
    let handle = start(&data.0).await;
    handle.state.set_wake_retry_base(Duration::from_millis(200));
    use_fake_claude(&handle, &bin.0);
    let bot = space_bot(&handle);
    std::fs::write(bin.0.join("LIMIT"), "").unwrap();

    let msg = handle
        .state
        .store
        .enqueue_bot_inbox_message(
            &bot.id,
            "system",
            "app_started",
            InboxSeverity::Urgent,
            "Ti Agent started",
            "Resume pending work.",
            "{}",
        )
        .unwrap()
        .expect("enqueued");
    handle.state.deliver_bot_inbox_event(Some(msg.clone()));

    let wake_prompts = |h: &ServerHandle| {
        transcript(h, &bot.session_id)
            .iter()
            .filter(|(r, t)| *r == Role::User && t.contains("][app_started]"))
            .count()
    };
    // The usage-limited turns fail, and the same event is delivered again.
    wait_for("a second wake-up attempt", 15, || {
        wake_prompts(&handle) >= 2
    })
    .await;
    assert_eq!(answered_wakes(&handle, &bot, "app_started"), 0);

    // Once the limit lifts, the next attempt gets through and the event stays notified.
    std::fs::remove_file(bin.0.join("LIMIT")).unwrap();
    wait_for("a successful wake-up turn", 20, || {
        answered_wakes(&handle, &bot, "app_started") == 1
    })
    .await;
    let attempts = wake_prompts(&handle);
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(
        wake_prompts(&handle),
        attempts,
        "no more retries after success"
    );
    let stored = handle
        .state
        .store
        .list_bot_inbox_messages(&bot.id, true, 10)
        .unwrap()
        .into_iter()
        .find(|m| m.id == msg.id)
        .unwrap();
    assert!(stored.notified_at.is_some());

    handle.shutdown().await.expect("shutdown");
}
