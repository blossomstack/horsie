//! After a restart that cut off its turn, the space maintainer gets a turn for `app_started` and
//! its interval schedules fire again; a wake-up whose turn fails (e.g. a usage limit) is delivered again (#HorsieDev/29).

// Unix-only: every test here drives a fake agent CLI written as a shebang script (#HorsieDev/211).
#![cfg(unix)]

use chrono::Utc;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use horsie_core::{AgentTarget, BotMeta, ContentBlock, InboxSeverity, Role, ThinkingLevel};
use horsie_extensions::scheduler::{ScheduleKind, ScheduledTask};
use horsie_server::{ServerConfig, ServerHandle, start_server};
use uuid::Uuid;

/// A Claude Code CLI: each stdin message gets one turn. A message containing `long task` takes
/// 3 s and always succeeds. Otherwise, with `HANG` in its directory the turn never ends (a bot
/// mid-turn; it writes `HUNG` once stuck); with `LIMIT` it fails like a hit usage limit; else
/// it answers `ok`. Its pids go to `pids.log`.
const FAKE_CLI: &str = r#"#!/usr/bin/env python3
import json, os, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
with open(os.path.join(HERE, "pids.log"), "a") as f:
    f.write("%d\n" % os.getpid())

def emit(obj):
    print(json.dumps(obj), flush=True)

def state(s):
    emit({"type": "system", "subtype": "session_state_changed", "state": s})

for line in sys.stdin:
    msg = json.loads(line)["message"]
    emit({"type": "user", "isReplay": True, "message": msg})
    state("running")
    emit({"type": "system", "subtype": "init", "session_id": "fake-cc-restart"})
    if "long task" in json.dumps(msg):
        time.sleep(3)
    elif os.path.exists(os.path.join(HERE, "HANG")):
        open(os.path.join(HERE, "HUNG"), "w").close()
        while True:
            time.sleep(1)
    if os.path.exists(os.path.join(HERE, "LIMIT")) and "long task" not in json.dumps(msg):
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
        .send_or_queue_message(&bot.session_id, "work".into(), None, false)
        .unwrap();
    wait_for("the bot turn to start", 10, || {
        first.state.is_session_running(&bot.session_id) && in_flight(&first, &bot.session_id)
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
            "Horsie started",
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

/// Number of user prompts in the bot's transcript that mention `needle`, and how many of those
/// the bot answered with `ok`.
fn prompts_mentioning(handle: &ServerHandle, bot: &BotMeta, needle: &str) -> (usize, usize) {
    let t = transcript(handle, &bot.session_id);
    let mut total = 0;
    let mut answered = 0;
    for (i, (role, text)) in t.iter().enumerate() {
        if *role == Role::User && text.contains(needle) {
            total += 1;
            if t.get(i + 1)
                .is_some_and(|(r, a)| *r == Role::Assistant && a == "ok")
            {
                answered += 1;
            }
        }
    }
    (total, answered)
}

fn enqueue_urgent(store: &horsie_extensions::SessionStore, bot: &BotMeta, title: &str) -> String {
    store
        .enqueue_bot_inbox_message(
            &bot.id,
            "session_event",
            "session_failed",
            InboxSeverity::Urgent,
            title,
            "It failed.",
            "{}",
        )
        .unwrap()
        .expect("enqueued")
        .id
}

/// B1: an event that arrives while the bot is mid-turn is steered into that turn; the turn
/// then fails (usage limit), and the event is delivered again once the limit lifts.
#[tokio::test]
async fn injected_wake_whose_turn_fails_is_retried() {
    let data = TempDir::new("ti-wake-injected-data");
    let bin = TempDir::new("ti-wake-injected-bin");
    let handle = start(&data.0).await;
    handle.state.set_wake_retry_base(Duration::from_millis(200));
    use_fake_claude(&handle, &bin.0);
    let bot = space_bot(&handle);
    std::fs::write(bin.0.join("LIMIT"), "").unwrap();

    handle
        .state
        .send_or_queue_message(&bot.session_id, "long task".into(), None, false)
        .unwrap();
    wait_for("the bot turn to start", 10, || {
        handle.state.is_session_running(&bot.session_id)
    })
    .await;
    let id = enqueue_urgent(&handle.state.store, &bot, "Delegated");
    let msg = handle
        .state
        .store
        .list_bot_inbox_messages(&bot.id, true, 10)
        .unwrap()
        .into_iter()
        .find(|m| m.id == id)
        .unwrap();
    handle.state.deliver_bot_inbox_event(Some(msg));

    // Steered into the running turn, which then fails on the usage limit.
    wait_for("the injected wake-up to fail", 15, || {
        let t = transcript(&handle, &bot.session_id);
        t.iter().any(|(r, x)| *r == Role::User && x.contains(&id))
            && t.last().is_some_and(|(_, x)| x.contains("5-hour limit"))
            && !handle.state.is_session_running(&bot.session_id)
    })
    .await;
    assert_eq!(prompts_mentioning(&handle, &bot, &id), (1, 0));

    std::fs::remove_file(bin.0.join("LIMIT")).unwrap();
    wait_for("the event to be delivered again", 20, || {
        prompts_mentioning(&handle, &bot, &id).1 == 1
            && !handle.state.is_session_running(&bot.session_id)
            && handle
                .state
                .store
                .in_flight_bot_inbox_prompts(&bot.id)
                .unwrap()
                .is_empty()
    })
    .await;
    let t = transcript(&handle, &bot.session_id);
    assert!(
        t.iter().any(|(_, x)| x.contains("Delivered again")),
        "the retry says it's a redelivery"
    );
    handle.shutdown().await.expect("shutdown");
}

/// B2: `kill -9` of a server mid-delivery (a wake-up turn hanging, another wake-up queued).
/// The next server on the same data dir delivers each event exactly once.
#[tokio::test]
async fn kill_9_mid_delivery_redelivers_each_event_once_after_restart() {
    let data = TempDir::new("ti-wake-kill-data");
    let bin = TempDir::new("ti-wake-kill-bin");

    // Set up a maintainer that runs on the fake CLI and is mid-turn at shutdown, so the next
    // start's `app_started` wakes it (an idle space's doesn't).
    let setup = start(&data.0).await;
    use_fake_claude(&setup, &bin.0);
    let bot = space_bot(&setup);
    std::fs::write(bin.0.join("HANG"), "").unwrap();
    setup
        .state
        .send_or_queue_message(&bot.session_id, "work".into(), None, false)
        .unwrap();
    // Once `HUNG` exists, the CLI's pid is in `pids.log`, so it gets killed below.
    wait_for("the setup turn to hang", 10, || {
        setup.state.is_session_running(&bot.session_id)
            && in_flight(&setup, &bot.session_id)
            && bin.0.join("HUNG").exists()
    })
    .await;
    setup.shutdown().await.expect("shutdown");
    for pid in std::fs::read_to_string(bin.0.join("pids.log"))
        .unwrap_or_default()
        .lines()
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", pid])
            .status();
    }
    let _ = std::fs::remove_file(bin.0.join("pids.log"));
    // The setup turn left a `HUNG` behind; clear it so the wait below sees the child's CLI.
    let _ = std::fs::remove_file(bin.0.join("HUNG"));

    // A real `ti-server` process: its `app_started` wake-up hangs mid-turn, and an event that
    // arrives meanwhile is queued behind it.
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_horsie-server"))
        .args(["--bind", "127.0.0.1:0", "--token", "kill-test"])
        .arg("--data-dir")
        .arg(&data.0)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn ti-server");
    let store = horsie_extensions::SessionStore::open(&data.0).unwrap();
    let started_id = {
        let mut id = None;
        for _ in 0..100 {
            id = store
                .list_bot_inbox_messages(&bot.id, true, 10)
                .unwrap()
                .into_iter()
                .find(|m| m.event_type == "app_started")
                .map(|m| m.id);
            if id.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        id.expect("app_started enqueued by the child server")
    };
    wait_for("the app_started wake-up to hang in the CLI", 15, || {
        bin.0.join("HUNG").exists()
    })
    .await;
    let queued_id = enqueue_urgent(&store, &bot, "Queued");
    wait_for("the second wake-up to be queued", 15, || {
        store
            .pending_message_ids(&bot.session_id)
            .is_ok_and(|p| p.len() == 1)
    })
    .await;
    assert_eq!(store.in_flight_bot_inbox_prompts(&bot.id).unwrap().len(), 2);

    child.kill().expect("kill -9");
    child.wait().unwrap();
    for pid in std::fs::read_to_string(bin.0.join("pids.log"))
        .unwrap()
        .lines()
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", pid])
            .status();
    }
    drop(store);

    // Restart in-process with a working CLI.
    std::fs::remove_file(bin.0.join("HANG")).unwrap();
    let second = start(&data.0).await;
    wait_for("both events delivered", 20, || {
        prompts_mentioning(&second, &bot, &started_id).1 == 1
            && prompts_mentioning(&second, &bot, &queued_id).1 == 1
    })
    .await;
    // Give a duplicate time to show up: none does.
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(prompts_mentioning(&second, &bot, &started_id).1, 1);
    // The queued prompt was dropped at startup, so the event went out once, in a fresh prompt.
    assert_eq!(prompts_mentioning(&second, &bot, &queued_id), (1, 1));
    assert!(
        second
            .state
            .store
            .pending_message_ids(&bot.session_id)
            .unwrap()
            .is_empty()
    );
    assert!(
        second
            .state
            .store
            .in_flight_bot_inbox_prompts(&bot.id)
            .unwrap()
            .is_empty()
    );
    second.shutdown().await.expect("shutdown");
}

async fn post(handle: &ServerHandle, path: &str) {
    reqwest::Client::new()
        .post(format!("{}/api/v1/{path}", handle.base_url()))
        .bearer_auth("restart-wake-token")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
}

/// Starts a hung wake-up turn for one urgent event and returns the event id. `bin_dir` is the
/// fake CLI's directory (holding `HANG`).
async fn hung_wake(handle: &ServerHandle, bot: &BotMeta, bin_dir: &Path) -> String {
    let id = enqueue_urgent(&handle.state.store, bot, "Hung");
    let msg = handle
        .state
        .store
        .list_bot_inbox_messages(&bot.id, true, 10)
        .unwrap()
        .into_iter()
        .find(|m| m.id == id)
        .unwrap();
    handle.state.deliver_bot_inbox_event(Some(msg));
    // The prompt is persisted before the CLI reads it: wait for the CLI itself to report it's
    // stuck, or a caller removing `HANG` right after could let this turn finish normally.
    wait_for("the wake-up turn to hang", 10, || {
        handle.state.is_session_running(&bot.session_id)
            && prompts_mentioning(handle, bot, &id).0 == 1
            && bin_dir.join("HUNG").exists()
    })
    .await;
    id
}

/// A user's Stop on a wake-up turn counts its events as handled: no redelivery, no backoff.
#[tokio::test]
async fn stopping_a_wake_turn_does_not_redeliver_it() {
    let data = TempDir::new("ti-wake-stop-data");
    let bin = TempDir::new("ti-wake-stop-bin");
    let handle = start(&data.0).await;
    handle.state.set_wake_retry_base(Duration::from_millis(200));
    use_fake_claude(&handle, &bin.0);
    let bot = space_bot(&handle);
    std::fs::write(bin.0.join("HANG"), "").unwrap();
    let id = hung_wake(&handle, &bot, &bin.0).await;
    // A second event's wake-up queues behind the hung turn; Stop doesn't handle it.
    let queued = enqueue_urgent(&handle.state.store, &bot, "Queued");
    let msg = handle
        .state
        .store
        .list_bot_inbox_messages(&bot.id, true, 10)
        .unwrap()
        .into_iter()
        .find(|m| m.id == queued)
        .unwrap();
    handle.state.deliver_bot_inbox_event(Some(msg));
    wait_for("the second wake-up to queue", 10, || {
        handle
            .state
            .store
            .pending_message_ids(&bot.session_id)
            .is_ok_and(|p| p.len() == 1)
    })
    .await;

    std::fs::remove_file(bin.0.join("HANG")).unwrap();
    post(&handle, &format!("sessions/{}/interrupt", bot.session_id)).await;
    wait_for("the queued event to be delivered", 15, || {
        prompts_mentioning(&handle, &bot, &queued).1 == 1
    })
    .await;
    // Three wake-up ticks (and well past the ~12 s the bug took): the stopped one isn't sent
    // again.
    tokio::time::sleep(Duration::from_secs(13)).await;
    assert_eq!(
        prompts_mentioning(&handle, &bot, &id).0,
        1,
        "redelivered after Stop"
    );
    assert_eq!(prompts_mentioning(&handle, &bot, &queued).1, 1);
    let store = &handle.state.store;
    assert!(
        store
            .in_flight_bot_inbox_prompts(&bot.id)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .list_unnotified_bot_inbox_messages(&bot.id)
            .unwrap()
            .is_empty()
    );
    assert!(store.get_bot_wake_backoff(&bot.id).unwrap().is_none());
    handle.shutdown().await.expect("shutdown");
}

/// Pausing a bot mid wake-up turn is not a Stop: its events are delivered again on resume.
#[tokio::test]
async fn pausing_a_wake_turn_redelivers_it_on_resume() {
    let data = TempDir::new("ti-wake-pause-data");
    let bin = TempDir::new("ti-wake-pause-bin");
    let handle = start(&data.0).await;
    use_fake_claude(&handle, &bin.0);
    let bot = space_bot(&handle);
    std::fs::write(bin.0.join("HANG"), "").unwrap();
    let id = hung_wake(&handle, &bot, &bin.0).await;

    std::fs::remove_file(bin.0.join("HANG")).unwrap();
    post(&handle, &format!("bots/{}/pause", bot.id)).await;
    wait_for("the turn to stop", 10, || {
        !handle.state.is_session_running(&bot.session_id)
    })
    .await;
    assert_eq!(
        handle
            .state
            .store
            .list_unnotified_bot_inbox_messages(&bot.id)
            .unwrap()
            .len(),
        1,
        "the paused bot's event waits for resume"
    );
    post(&handle, &format!("bots/{}/resume", bot.id)).await;
    wait_for("the event to be delivered after resume", 15, || {
        prompts_mentioning(&handle, &bot, &id).1 == 1
    })
    .await;
    handle.shutdown().await.expect("shutdown");
}

fn last_text(handle: &ServerHandle, session_id: &str) -> String {
    transcript(handle, session_id)
        .last()
        .map(|(_, t)| t.clone())
        .unwrap_or_default()
}

fn in_flight(handle: &ServerHandle, session_id: &str) -> bool {
    handle
        .state
        .store
        .in_flight_turns()
        .unwrap()
        .iter()
        .any(|(id, _)| id == session_id)
}

fn restart_interruptions(handle: &ServerHandle, bot: &BotMeta) -> Vec<horsie_core::InboxMessage> {
    handle
        .state
        .store
        .list_bot_inbox_messages(&bot.id, true, 1000)
        .unwrap()
        .into_iter()
        .filter(|m| {
            m.event_type == "session_interrupted" && m.metadata_json.contains("server_restart")
        })
        .collect()
}

/// A coding session's turn is marked in flight while it runs; a normal end, an error, or a Stop
/// clears the marker. A turn cut off by a restart wakes its maintainer once with an urgent
/// `session_interrupted` (even with `app_started` muted), while an idle space's maintainer only
/// gets a `Low` `app_started` and stays asleep.
#[tokio::test]
async fn turn_cut_off_by_restart_wakes_its_maintainer_once() {
    let data = TempDir::new("ti-interrupted-data");
    let bin = TempDir::new("ti-interrupted-bin");
    let first = start(&data.0).await;
    use_fake_claude(&first, &bin.0);
    let store = &first.state.store;
    let busy = store.create_space("Busy").unwrap();
    let busy_bot = store
        .ensure_space_bot(&busy.id, ThinkingLevel::Medium)
        .unwrap();
    let idle = store.create_space("Idle").unwrap();
    let idle_bot = store
        .ensure_space_bot(&idle.id, ThinkingLevel::Medium)
        .unwrap();
    // Keep the busy maintainer asleep during the first run.
    let quiet = [
        "app_started",
        "session_finished",
        "session_failed",
        "session_interrupted",
    ];
    store
        .update_bot_inbox_settings(
            &busy_bot.id,
            None,
            None,
            Some(quiet.iter().map(|s| s.to_string()).collect()),
            None,
        )
        .unwrap();
    let session = store
        .create_session_with_target(
            &busy.id,
            Some("Refactor".into()),
            AgentTarget::claude_code(None),
        )
        .unwrap();
    let sid = session.id.clone();
    let send = |text: &str| {
        first
            .state
            .send_or_queue_message(&sid, text.into(), None, false)
            .unwrap();
    };

    // Normal end.
    send("hello");
    wait_for("a normal turn", 15, || {
        !first.state.is_session_running(&sid) && last_text(&first, &sid) == "ok"
    })
    .await;
    assert!(!in_flight(&first, &sid));

    // Error.
    std::fs::write(bin.0.join("LIMIT"), "").unwrap();
    send("fail");
    wait_for("a failed turn", 15, || {
        !first.state.is_session_running(&sid) && last_text(&first, &sid).contains("5-hour limit")
    })
    .await;
    assert!(!in_flight(&first, &sid));
    std::fs::remove_file(bin.0.join("LIMIT")).unwrap();

    // Stop.
    std::fs::write(bin.0.join("HANG"), "").unwrap();
    send("stop me");
    wait_for("the turn to be marked in flight", 10, || {
        first.state.is_session_running(&sid) && in_flight(&first, &sid)
    })
    .await;
    assert!(first.state.interrupt_session(&sid));
    wait_for("the stopped turn to end", 10, || {
        !first.state.is_session_running(&sid) && !in_flight(&first, &sid)
    })
    .await;

    // Shutdown mid-turn keeps the marker.
    send("long running work");
    wait_for("the last turn to start", 10, || {
        first.state.is_session_running(&sid) && in_flight(&first, &sid)
    })
    .await;
    store
        .update_bot_inbox_settings(
            &busy_bot.id,
            None,
            None,
            Some(vec!["app_started".into()]),
            None,
        )
        .unwrap();
    first.shutdown().await.expect("shutdown");
    for pid in std::fs::read_to_string(bin.0.join("pids.log"))
        .unwrap_or_default()
        .lines()
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", pid])
            .status();
    }
    assert!(
        horsie_extensions::SessionStore::open(&data.0)
            .unwrap()
            .in_flight_turns()
            .unwrap()
            .iter()
            .any(|(id, _)| *id == sid),
        "a turn cut off by shutdown stays marked"
    );

    // Restart.
    std::fs::remove_file(bin.0.join("HANG")).unwrap();
    let second = start(&data.0).await;
    assert!(
        second
            .state
            .store
            .in_flight_turns()
            .unwrap()
            .iter()
            .all(|(id, _)| *id != sid)
    );
    let reported = restart_interruptions(&second, &busy_bot);
    assert_eq!(reported.len(), 1);
    assert_eq!(reported[0].severity, InboxSeverity::Urgent);
    assert!(reported[0].body.contains(&sid));
    let idle_started: Vec<_> = second
        .state
        .store
        .list_bot_inbox_messages(&idle_bot.id, true, 100)
        .unwrap()
        .into_iter()
        .filter(|m| m.event_type == "app_started")
        .collect();
    assert_eq!(idle_started.len(), 1);
    assert_eq!(idle_started[0].severity, InboxSeverity::Low);

    wait_for(
        "the busy maintainer to wake for session_interrupted",
        15,
        || answered_wakes(&second, &busy_bot, "session_interrupted") >= 1,
    )
    .await;
    // Past a digest interval, the idle maintainer still hasn't been woken.
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(
        transcript(&second, &idle_bot.session_id)
            .iter()
            .all(|(r, t)| !(*r == Role::User && t.contains("][app_started]"))),
        "an idle space's maintainer must not be woken by a restart"
    );
    second.shutdown().await.expect("shutdown");

    // A further restart doesn't report it again.
    let third = start(&data.0).await;
    assert_eq!(restart_interruptions(&third, &busy_bot).len(), 1);
    third.shutdown().await.expect("shutdown");
}
