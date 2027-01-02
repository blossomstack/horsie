//! A Claude Code CLI with background tasks stays alive past its turn: user messages go to that
//! same process, and when a task finishes the server runs a new turn for what the CLI does.

// Unix-only: every test here drives a fake agent CLI written as a shebang script (#HorsieDev/211).
#![cfg(unix)]

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use horsie_api::{common, settings};
use horsie_core::ThinkingLevel;
use horsie_server::{ServerConfig, ServerHandle, start_server};
use uuid::Uuid;

const TOKEN: &str = "cc-background-test-token";

/// Speaks the session-state protocol of Claude Code 2.1.325+. After the first turn one
/// background task runs; each stdin message gets a reply; after `RELEASE` shows up in the
/// scratch dir the task finishes and the CLI starts a notification turn on its own. `EXIT`
/// makes it exit with the code inside instead.
const FAKE_CLI: &str = r#"#!/usr/bin/env python3
import json, os, select, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))

def emit(obj):
    print(json.dumps(obj), flush=True)

def state(s):
    emit({"type": "system", "subtype": "session_state_changed", "state": s})

def tasks(n):
    emit({"type": "system", "subtype": "background_tasks_changed",
          "tasks": [{"task_id": "t%d" % i} for i in range(n)]})

def say(text):
    emit({"type": "assistant", "message": {"id": "m%d" % time.time_ns(),
          "content": [{"type": "text", "text": text}]}})
    emit({"type": "result", "subtype": "success", "session_id": "fake-cc-bg",
          "stop_reason": "end_turn", "is_error": False, "result": text})

def read_user():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    msg = json.loads(line)["message"]
    emit({"type": "user", "isReplay": True, "message": msg})
    return msg["content"]

with open(os.path.join(HERE, "pids.log"), "a") as f:
    f.write("%d\n" % os.getpid())

read_user()
state("running")
emit({"type": "system", "subtype": "init", "session_id": "fake-cc-bg"})
tasks(1)
say("STARTED")
state("idle")
while not os.path.exists(os.path.join(HERE, "RELEASE")):
    if os.path.exists(os.path.join(HERE, "EXIT")):
        sys.exit(int(open(os.path.join(HERE, "EXIT")).read()))
    if select.select([sys.stdin], [], [], 0.1)[0]:
        text = read_user()
        state("running")
        say("got: " + text)
        state("idle")
emit({"type": "system", "subtype": "task_notification", "task_id": "t0", "status": "completed"})
tasks(0)
state("running")
say("done")
state("idle")
for _ in sys.stdin:
    pass
"#;

const NOTE: &str = "_1 background task still running. This session continues when it is done._";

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

struct Api {
    handle: ServerHandle,
    http: Client,
}

impl Api {
    async fn start(data_dir: &Path) -> Self {
        let handle = start_server(ServerConfig::local_ephemeral(
            data_dir.to_path_buf(),
            Some(TOKEN.to_string()),
        ))
        .await
        .expect("start server");
        Self {
            handle,
            http: Client::new(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/api/v1/{path}", self.handle.base_url())
    }

    async fn get(&self, path: &str) -> Value {
        let resp = self
            .http
            .get(self.url(path))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "GET {path}");
        resp.json().await.unwrap()
    }

    async fn send(&self, method: reqwest::Method, path: &str, body: Value) -> Value {
        let resp = self
            .http
            .request(method.clone(), self.url(path))
            .bearer_auth(TOKEN)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        assert!(status.is_success(), "{method} {path}: {status} {text}");
        serde_json::from_str(&text).unwrap()
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        self.send(reqwest::Method::POST, path, body).await
    }

    async fn use_fake_claude(&self, bin_dir: &Path) {
        self.use_fake_claude_with_timeout(bin_dir, None).await;
    }

    async fn use_fake_claude_with_timeout(&self, bin_dir: &Path, timeout_secs: Option<u64>) {
        let bin = bin_dir.join("claude");
        std::fs::write(&bin, FAKE_CLI).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let current: settings::Settings =
            serde_json::from_value(self.get("settings").await).unwrap();
        let mut agents = current.external_agents.expect("external agents config");
        agents.claude_code.enabled = true;
        agents.claude_code.binary_path = bin.to_string_lossy().into_owned();
        agents.claude_code.background_task_timeout_secs = timeout_secs;
        self.send(
            reqwest::Method::PATCH,
            "settings",
            json!({ "externalAgents": agents }),
        )
        .await;
    }

    async fn new_claude_code_session(&self) -> String {
        let space = self.post("spaces", json!({ "name": "Work" })).await;
        self.new_claude_code_session_in(space["id"].as_str().unwrap())
            .await
    }

    async fn new_claude_code_session_in(&self, space_id: &str) -> String {
        let target = serde_json::to_value(common::AgentTarget::ClaudeCode(
            common::ClaudeCodeAgentTarget::new(None),
        ))
        .unwrap();
        let session = self
            .post(
                "sessions",
                json!({ "spaceId": space_id, "title": "CC", "target": target }),
            )
            .await;
        session["id"].as_str().unwrap().to_string()
    }

    async fn say(&self, session_id: &str, text: &str) {
        self.post(
            &format!("sessions/{session_id}/messages"),
            json!({ "text": text }),
        )
        .await;
    }

    async fn texts(&self, session_id: &str) -> Vec<String> {
        let resp = self.get(&format!("sessions/{session_id}/messages")).await;
        resp["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                m["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|b| b["value"]["text"].as_str())
                    .collect::<String>()
            })
            .collect()
    }

    async fn is_running(&self, session_id: &str) -> bool {
        self.get(&format!("sessions/{session_id}")).await["isRunning"]
            .as_bool()
            .unwrap()
    }

    /// Waits until the session is idle with `last` as its newest message.
    async fn wait_idle_with_last(&self, session_id: &str, last: &str) -> Vec<String> {
        let mut texts = Vec::new();
        for _ in 0..100 {
            texts = self.texts(session_id).await;
            if texts.last().map(String::as_str) == Some(last) && !self.is_running(session_id).await
            {
                return texts;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("never idle with {last:?} last: {texts:?}");
    }
}

/// Bodies of the maintainer's `session_finished` inbox events about `session_id`.
fn finished_reports(api: &Api, bot_id: &str, session_id: &str) -> Vec<String> {
    reports(api, bot_id, session_id, "session_finished")
}

/// Bodies of the maintainer's `event_type` inbox events about `session_id`.
fn reports(api: &Api, bot_id: &str, session_id: &str, event_type: &str) -> Vec<String> {
    api.handle
        .state
        .store
        .list_bot_inbox_messages(bot_id, false, 100)
        .unwrap()
        .into_iter()
        .filter(|m| m.event_type == event_type)
        .filter(|m| {
            serde_json::from_str::<Value>(&m.metadata_json).unwrap()["session_id"] == session_id
        })
        .map(|m| m.body)
        .collect()
}

fn pids(bin_dir: &Path) -> Vec<String> {
    std::fs::read_to_string(bin_dir.join("pids.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn process_alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[tokio::test]
async fn background_task_keeps_the_cli_and_its_finish_runs_a_new_turn() {
    let data = TempDir::new("ti-cc-bg-data");
    let bin = TempDir::new("ti-cc-bg-bin");
    let api = Api::start(&data.0).await;
    api.use_fake_claude(&bin.0).await;
    let session_id = api.new_claude_code_session().await;

    api.say(&session_id, "start").await;
    api.wait_idle_with_last(&session_id, NOTE).await;

    // The session is idle, but a message goes to the same, still running CLI.
    api.say(&session_id, "status?").await;
    api.wait_idle_with_last(&session_id, NOTE).await;

    std::fs::write(bin.0.join("RELEASE"), "").unwrap();
    let texts = api.wait_idle_with_last(&session_id, "done").await;
    assert_eq!(
        texts,
        [
            "start",
            "STARTED",
            NOTE,
            "status?",
            "got: status?",
            NOTE,
            "done"
        ]
    );
    assert_eq!(pids(&bin.0).len(), 1, "one CLI process for every turn");

    api.handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn background_task_suppresses_session_finished_until_idle() {
    let data = TempDir::new("ti-cc-bg-inbox-data");
    let bin = TempDir::new("ti-cc-bg-inbox-bin");
    let api = Api::start(&data.0).await;
    api.use_fake_claude(&bin.0).await;
    let space = api.post("spaces", json!({ "name": "Work" })).await;
    let space_id = space["id"].as_str().unwrap();
    let bot = api
        .handle
        .state
        .store
        .ensure_space_bot(space_id, ThinkingLevel::Medium)
        .expect("maintainer bot");
    let session_id = api.new_claude_code_session_in(space_id).await;

    api.say(&session_id, "start").await;
    api.wait_idle_with_last(&session_id, NOTE).await;
    assert_eq!(
        api.get(&format!("sessions/{session_id}")).await["state"],
        "waiting_on_background_tasks"
    );
    assert!(
        finished_reports(&api, &bot.id, &session_id).is_empty(),
        "no session_finished while waiting on background tasks"
    );
    assert!(
        api.handle
            .state
            .store
            .in_flight_turns()
            .unwrap()
            .iter()
            .any(|(sid, _)| sid == &session_id),
        "parked session stays marked in-flight for restart recovery"
    );

    // Another turn ending while the background task is still running also emits no session_finished.
    api.say(&session_id, "status?").await;
    api.wait_idle_with_last(&session_id, NOTE).await;
    assert!(
        finished_reports(&api, &bot.id, &session_id).is_empty(),
        "repeated turns while waiting on background tasks must not emit session_finished"
    );

    std::fs::write(bin.0.join("RELEASE"), "").unwrap();
    api.wait_idle_with_last(&session_id, "done").await;
    let reports = finished_reports(&api, &bot.id, &session_id);
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(
        reports[0].contains("Summary: done"),
        "{reports:?}"
    );
    assert!(
        api.handle
            .state
            .store
            .in_flight_turns()
            .unwrap()
            .iter()
            .all(|(sid, _)| sid != &session_id),
        "in-flight marker clears once the session is truly idle"
    );

    api.handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn archiving_a_session_kills_its_kept_alive_cli() {
    let data = TempDir::new("ti-cc-bg-archive-data");
    let bin = TempDir::new("ti-cc-bg-archive-bin");
    let api = Api::start(&data.0).await;
    api.use_fake_claude(&bin.0).await;
    let session_id = api.new_claude_code_session().await;

    api.say(&session_id, "start").await;
    api.wait_idle_with_last(&session_id, NOTE).await;
    let pid = pids(&bin.0).pop().expect("CLI started");
    assert!(process_alive(&pid));

    api.post(&format!("sessions/{session_id}/archive"), json!({}))
        .await;
    for _ in 0..50 {
        if !process_alive(&pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!process_alive(&pid), "archive kills the kept-alive CLI");

    api.handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn server_shutdown_kills_kept_alive_cli() {
    let data = TempDir::new("ti-cc-bg-shutdown-data");
    let bin = TempDir::new("ti-cc-bg-shutdown-bin");
    let api = Api::start(&data.0).await;
    api.use_fake_claude(&bin.0).await;
    let session_id = api.new_claude_code_session().await;

    api.say(&session_id, "start").await;
    api.wait_idle_with_last(&session_id, NOTE).await;
    let pid = pids(&bin.0).pop().expect("CLI started");
    assert!(process_alive(&pid));

    api.handle.shutdown().await.expect("shutdown");
    assert!(!process_alive(&pid), "shutdown kills the kept-alive CLI");
}

/// A space with a maintainer bot and a Claude Code session whose CLI is parked on a background task.
async fn parked_session(api: &Api, bin_dir: &Path) -> (String, String, String) {
    let space = api.post("spaces", json!({ "name": "Work" })).await;
    let space_id = space["id"].as_str().unwrap().to_string();
    let bot = api
        .handle
        .state
        .store
        .ensure_space_bot(&space_id, ThinkingLevel::Medium)
        .expect("maintainer bot");
    let session_id = api.new_claude_code_session_in(&space_id).await;
    api.say(&session_id, "start").await;
    api.wait_idle_with_last(&session_id, NOTE).await;
    let pid = pids(bin_dir).pop().expect("CLI started");
    assert!(process_alive(&pid));
    (session_id, bot.id, pid)
}

async fn wait_dead(pid: &str) {
    for _ in 0..100 {
        if !process_alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{pid} still alive");
}

async fn wait_reports(api: &Api, bot_id: &str, session_id: &str, event_type: &str) -> Vec<String> {
    for _ in 0..100 {
        let found = reports(api, bot_id, session_id, event_type);
        if !found.is_empty() {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no {event_type} report");
}

#[tokio::test]
async fn stale_wake_up_request_runs_no_turn_and_reports_nothing() {
    let data = TempDir::new("ti-cc-bg-stale-data");
    let bin = TempDir::new("ti-cc-bg-stale-bin");
    let api = Api::start(&data.0).await;
    api.use_fake_claude(&bin.0).await;
    let (session_id, bot_id, pid) = parked_session(&api, &bin.0).await;
    let texts = api.texts(&session_id).await;

    // A wake-up request for a CLI that is still waiting on its task.
    api.handle.state.resume_external_turn(&session_id);
    for _ in 0..50 {
        if !api.is_running(&session_id).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !api.is_running(&session_id).await,
        "the empty run ends at once"
    );
    assert_eq!(api.texts(&session_id).await, texts);
    assert!(finished_reports(&api, &bot_id, &session_id).is_empty());
    assert!(process_alive(&pid), "the CLI stays parked");
    assert!(
        api.handle
            .state
            .store
            .in_flight_turns()
            .unwrap()
            .iter()
            .any(|(sid, _)| sid == &session_id),
        "stale wake-up preserves the in-flight marker while the CLI stays parked"
    );

    // Its task still finishes into a real turn.
    std::fs::write(bin.0.join("RELEASE"), "").unwrap();
    api.wait_idle_with_last(&session_id, "done").await;
    assert_eq!(finished_reports(&api, &bot_id, &session_id).len(), 1);
    assert!(
        api.handle
            .state
            .store
            .in_flight_turns()
            .unwrap()
            .iter()
            .all(|(sid, _)| sid != &session_id)
    );

    api.handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn changing_the_target_drops_the_kept_alive_cli() {
    let data = TempDir::new("ti-cc-bg-target-data");
    let bin = TempDir::new("ti-cc-bg-target-bin");
    let api = Api::start(&data.0).await;
    api.use_fake_claude(&bin.0).await;
    let (session_id, _bot_id, pid) = parked_session(&api, &bin.0).await;

    let model = serde_json::to_value(common::AgentTarget::ClaudeCode(
        common::ClaudeCodeAgentTarget::new(Some("opus".to_string())),
    ))
    .unwrap();
    api.send(
        reqwest::Method::PATCH,
        &format!("sessions/{session_id}"),
        json!({ "target": model }),
    )
    .await;
    wait_dead(&pid).await;
    assert!(
        api.handle
            .state
            .store
            .in_flight_turns()
            .unwrap()
            .iter()
            .all(|(sid, _)| sid != &session_id),
        "changing the target clears the in-flight marker"
    );

    api.handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn wake_up_after_the_target_changed_runs_no_other_runtime() {
    let data = TempDir::new("ti-cc-bg-native-data");
    let bin = TempDir::new("ti-cc-bg-native-bin");
    let api = Api::start(&data.0).await;
    api.use_fake_claude(&bin.0).await;
    let (session_id, bot_id, pid) = parked_session(&api, &bin.0).await;
    let texts = api.texts(&session_id).await;

    // Changed without the session route (e.g. by a tool), so the CLI is still parked.
    api.handle
        .state
        .store
        .set_session_target(&session_id, &horsie_core::AgentTarget::native("demo", "demo-1"))
        .unwrap();
    std::fs::write(bin.0.join("RELEASE"), "").unwrap();
    wait_dead(&pid).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!api.is_running(&session_id).await);
    assert_eq!(api.texts(&session_id).await, texts, "no Native turn ran");
    assert!(finished_reports(&api, &bot_id, &session_id).is_empty());
    assert!(
        api.handle
            .state
            .store
            .in_flight_turns()
            .unwrap()
            .iter()
            .all(|(sid, _)| sid != &session_id)
    );

    api.handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn kept_alive_cli_stopping_on_its_own_is_reported_to_the_maintainer() {
    // Idle cap reached.
    {
        let data = TempDir::new("ti-cc-bg-cap-data");
        let bin = TempDir::new("ti-cc-bg-cap-bin");
        let api = Api::start(&data.0).await;
        api.use_fake_claude_with_timeout(&bin.0, Some(1)).await;
        let (session_id, bot_id, pid) = parked_session(&api, &bin.0).await;
        let failed = wait_reports(&api, &bot_id, &session_id, "session_failed").await;
        assert!(failed[0].contains("stopped after idling"), "{failed:?}");
        assert!(finished_reports(&api, &bot_id, &session_id).is_empty());
        wait_dead(&pid).await;
        assert!(
            api.handle
                .state
                .store
                .in_flight_turns()
                .unwrap()
                .iter()
                .all(|(sid, _)| sid != &session_id),
            "timeout clears the in-flight marker"
        );
        api.handle.shutdown().await.expect("shutdown");
    }
    // Exits with an error, or cleanly.
    for (code, event_type) in [("2", "session_failed"), ("0", "session_interrupted")] {
        let data = TempDir::new("ti-cc-bg-exit-data");
        let bin = TempDir::new("ti-cc-bg-exit-bin");
        let api = Api::start(&data.0).await;
        api.use_fake_claude(&bin.0).await;
        let (session_id, bot_id, _pid) = parked_session(&api, &bin.0).await;
        std::fs::write(bin.0.join("EXIT"), code).unwrap();
        let found = wait_reports(&api, &bot_id, &session_id, event_type).await;
        assert_eq!(found.len(), 1, "exit {code}: {found:?}");
        assert!(finished_reports(&api, &bot_id, &session_id).is_empty());
        if code == "2" {
            assert!(found[0].contains("exit code 2"), "{found:?}");
        }
        assert!(
            api.handle
                .state
                .store
                .in_flight_turns()
                .unwrap()
                .iter()
                .all(|(sid, _)| sid != &session_id),
            "exit {code} clears the in-flight marker"
        );
        api.handle.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn cancel_while_waiting_on_background_tasks_clears_in_flight_and_reports_interrupted() {
    // 1. User Stop (POST /sessions/{id}/interrupt) while parked.
    {
        let data = TempDir::new("ti-cc-bg-user-stop-data");
        let bin = TempDir::new("ti-cc-bg-user-stop-bin");
        let api = Api::start(&data.0).await;
        api.use_fake_claude(&bin.0).await;
        let (session_id, bot_id, pid) = parked_session(&api, &bin.0).await;

        let resp = api
            .post(&format!("sessions/{session_id}/interrupt"), json!({}))
            .await;
        assert_eq!(resp["ok"], true, "{resp:?}");
        wait_dead(&pid).await;
        assert_eq!(api.get(&format!("sessions/{session_id}")).await["state"], "idle");
        assert!(finished_reports(&api, &bot_id, &session_id).is_empty());
        let interrupted = wait_reports(&api, &bot_id, &session_id, "session_interrupted").await;
        assert_eq!(interrupted.len(), 1, "{interrupted:?}");
        assert!(
            api.handle
                .state
                .store
                .in_flight_turns()
                .unwrap()
                .iter()
                .all(|(sid, _)| sid != &session_id),
            "user stop clears the in-flight marker"
        );
        api.handle.shutdown().await.expect("shutdown");
    }

    // 2. Tool stop (`stop_session`) while parked.
    {
        let data = TempDir::new("ti-cc-bg-tool-stop-data");
        let bin = TempDir::new("ti-cc-bg-tool-stop-bin");
        let api = Api::start(&data.0).await;
        api.use_fake_claude(&bin.0).await;
        let (session_id, bot_id, pid) = parked_session(&api, &bin.0).await;

        let outcome = api.handle.state.stop_session(&session_id).await;
        assert!(outcome.was_running);
        wait_dead(&pid).await;
        assert_eq!(api.get(&format!("sessions/{session_id}")).await["state"], "idle");
        assert!(finished_reports(&api, &bot_id, &session_id).is_empty());
        let interrupted = wait_reports(&api, &bot_id, &session_id, "session_interrupted").await;
        assert_eq!(interrupted.len(), 1, "{interrupted:?}");
        assert!(
            api.handle
                .state
                .store
                .in_flight_turns()
                .unwrap()
                .iter()
                .all(|(sid, _)| sid != &session_id),
            "tool stop clears the in-flight marker"
        );
        api.handle.shutdown().await.expect("shutdown");
    }

    // 3. Archive while parked: unreported, clears in-flight marker.
    {
        let data = TempDir::new("ti-cc-bg-archive-stop-data");
        let bin = TempDir::new("ti-cc-bg-archive-stop-bin");
        let api = Api::start(&data.0).await;
        api.use_fake_claude(&bin.0).await;
        let (session_id, bot_id, pid) = parked_session(&api, &bin.0).await;

        api.post(&format!("sessions/{session_id}/archive"), json!({}))
            .await;
        wait_dead(&pid).await;
        assert!(finished_reports(&api, &bot_id, &session_id).is_empty());
        assert!(reports(&api, &bot_id, &session_id, "session_interrupted").is_empty());
        assert!(
            api.handle
                .state
                .store
                .in_flight_turns()
                .unwrap()
                .iter()
                .all(|(sid, _)| sid != &session_id),
            "archive clears the in-flight marker"
        );
        api.handle.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn server_restart_while_waiting_on_background_tasks_emits_session_interrupted() {
    let data = TempDir::new("ti-cc-bg-restart-data");
    let bin = TempDir::new("ti-cc-bg-restart-bin");

    let (session_id, bot_id, pid) = {
        let api = Api::start(&data.0).await;
        api.use_fake_claude(&bin.0).await;
        let (session_id, bot_id, pid) = parked_session(&api, &bin.0).await;
        assert!(finished_reports(&api, &bot_id, &session_id).is_empty());
        assert!(
            api.handle
                .state
                .store
                .in_flight_turns()
                .unwrap()
                .iter()
                .any(|(sid, _)| sid == &session_id),
            "parked session is persisted in session_turns_in_flight before shutdown"
        );
        api.handle.shutdown().await.expect("first shutdown");
        (session_id, bot_id, pid)
    };
    assert!(!process_alive(&pid), "shutdown kills the kept-alive CLI");

    // Restart Horsie against the same data_dir: the lost background-task session must be
    // reported as an urgent `session_interrupted` with `reason: server_restart`.
    let api = Api::start(&data.0).await;
    let interrupted: Vec<_> = api
        .handle
        .state
        .store
        .list_bot_inbox_messages(&bot_id, false, 100)
        .unwrap()
        .into_iter()
        .filter(|m| m.event_type == "session_interrupted")
        .filter(|m| {
            serde_json::from_str::<Value>(&m.metadata_json).unwrap()["session_id"] == session_id
        })
        .collect();
    assert_eq!(interrupted.len(), 1, "{interrupted:?}");
    assert_eq!(interrupted[0].severity, horsie_core::InboxSeverity::Urgent);
    assert_eq!(
        serde_json::from_str::<Value>(&interrupted[0].metadata_json).unwrap()["reason"],
        "server_restart"
    );
    assert!(
        api.handle
            .state
            .store
            .in_flight_turns()
            .unwrap()
            .is_empty(),
        "restart recovery consumes the in-flight marker"
    );

    api.handle.shutdown().await.expect("second shutdown");
}

#[tokio::test]
async fn double_stop_while_waiting_on_background_tasks_emits_single_interrupted() {
    let data = TempDir::new("ti-cc-bg-double-stop-data");
    let bin = TempDir::new("ti-cc-bg-double-stop-bin");
    let api = Api::start(&data.0).await;
    api.use_fake_claude(&bin.0).await;
    let (session_id, bot_id, pid) = parked_session(&api, &bin.0).await;

    // Two synchronous Stops back-to-back before the spawned teardown task can run: the first
    // claims the parked CLI atomically (flipping `is_parked` to false immediately) and the
    // second is a no-op, so only a single `session_interrupted` event is emitted.
    let (first, _) = api.handle.state.user_interrupt_session(&session_id);
    assert!(first, "first stop claims the parked CLI");
    assert!(
        !api.handle.state.claude_code.is_parked(&session_id),
        "is_parked flips to false synchronously before teardown finishes"
    );
    let (second, _) = api.handle.state.user_interrupt_session(&session_id);
    assert!(!second, "second stop sees no parked CLI left to claim");

    wait_dead(&pid).await;
    assert_eq!(api.get(&format!("sessions/{session_id}")).await["state"], "idle");
    assert!(finished_reports(&api, &bot_id, &session_id).is_empty());
    let interrupted = wait_reports(&api, &bot_id, &session_id, "session_interrupted").await;
    assert_eq!(interrupted.len(), 1, "expected exactly one session_interrupted: {interrupted:?}");
    assert!(
        api.handle
            .state
            .store
            .in_flight_turns()
            .unwrap()
            .iter()
            .all(|(sid, _)| sid != &session_id),
        "double stop clears the in-flight marker"
    );

    api.handle.shutdown().await.expect("shutdown");
}
