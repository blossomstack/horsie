//! A Claude Code CLI with background tasks stays alive past its turn: user messages go to that
//! same process, and when a task finishes the server runs a new turn for what the CLI does.

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use ti_api::{common, settings};
use ti_core::ThinkingLevel;
use ti_server::{ServerConfig, ServerHandle, start_server};
use uuid::Uuid;

const TOKEN: &str = "cc-background-test-token";

/// Speaks the session-state protocol of Claude Code 2.1.325+. After the first turn one
/// background task runs; each stdin message gets a reply; after `RELEASE` shows up in the
/// scratch dir the task finishes and the CLI starts a notification turn on its own.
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
        let bin = bin_dir.join("claude");
        std::fs::write(&bin, FAKE_CLI).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let current: settings::Settings =
            serde_json::from_value(self.get("settings").await).unwrap();
        let mut agents = current.external_agents.expect("external agents config");
        agents.claude_code.enabled = true;
        agents.claude_code.binary_path = bin.to_string_lossy().into_owned();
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

/// Bodies of the manager's `session_finished` inbox events about `session_id`.
fn finished_reports(api: &Api, bot_id: &str, session_id: &str) -> Vec<String> {
    api.handle
        .state
        .store
        .list_bot_inbox_messages(bot_id, false, 100)
        .unwrap()
        .into_iter()
        .filter(|m| m.event_type == "session_finished")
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
async fn wake_up_turn_reports_a_second_session_finished_to_the_manager() {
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
        .expect("manager bot");
    let session_id = api.new_claude_code_session_in(space_id).await;

    api.say(&session_id, "start").await;
    api.wait_idle_with_last(&session_id, NOTE).await;
    let reports = finished_reports(&api, &bot.id, &session_id);
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(
        reports[0].contains("background task still running"),
        "{}",
        reports[0]
    );

    std::fs::write(bin.0.join("RELEASE"), "").unwrap();
    api.wait_idle_with_last(&session_id, "done").await;
    let reports = finished_reports(&api, &bot.id, &session_id);
    assert_eq!(reports.len(), 2, "{reports:?}");
    assert!(
        reports.iter().any(|b| b.contains("Summary: done")),
        "{reports:?}"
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
