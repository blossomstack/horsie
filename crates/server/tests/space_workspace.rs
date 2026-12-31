//! Every session and bot in a space runs in the space's workspace folder
//! (`<data_dir>/workspaces/<space_id>`). Raw JSON over HTTP, so the same checks run
//! against any server build.

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;
use horsie_api::{common, settings};
use horsie_server::{ServerConfig, ServerHandle, start_server};
use uuid::Uuid;

const TOKEN: &str = "space-workspace-test-token";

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
    data_dir: PathBuf,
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
            data_dir: data_dir.to_path_buf(),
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

    async fn create_space(&self, name: &str) -> String {
        let space = self.post("spaces", json!({ "name": name })).await;
        space["id"].as_str().unwrap().to_string()
    }

    fn workspace(&self, space_id: &str) -> PathBuf {
        self.data_dir.join("workspaces").join(space_id)
    }

    #[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
    /// Points the Claude Code runtime at the fake `claude`, which records each turn to `turn_file`.
    async fn use_fake_claude(&self, scratch: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bin_dir = scratch.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let bin = bin_dir.join("claude");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_claude.py"),
            &bin,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let turn_file = scratch.join("turn.json");
        std::fs::write(
            bin_dir.join("fake-claude.json"),
            json!({ "turn_env_file": turn_file }).to_string(),
        )
        .unwrap();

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
        turn_file
    }
}

fn is_short_space_id(id: &str) -> bool {
    id.len() == 8
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

fn claude_code_target() -> Value {
    serde_json::to_value(common::AgentTarget::ClaudeCode(
        common::ClaudeCodeAgentTarget::new(None),
    ))
    .unwrap()
}

async fn wait_for_json(path: &Path) -> Value {
    for _ in 0..100 {
        if let Ok(raw) = std::fs::read_to_string(path)
            && let Ok(v) = serde_json::from_str(&raw)
        {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{} was never written", path.display());
}

fn same_dir(a: &Path, b: &Path) -> bool {
    std::fs::canonicalize(a).ok() == std::fs::canonicalize(b).ok() && a.exists()
}

#[tokio::test]
async fn creating_a_space_needs_only_a_name_and_makes_its_workspace() {
    let data = TempDir::new("ti-ws-create");
    let api = Api::start(&data.0).await;

    let space = api.post("spaces", json!({ "name": "Work" })).await;
    let id = space["id"].as_str().unwrap();
    assert!(is_short_space_id(id), "{id}");
    assert_eq!(space["name"], "Work");
    let workspace = api.workspace(id);
    assert!(workspace.is_dir(), "{} missing", workspace.display());
    assert_eq!(space["workspaceDir"], workspace.to_string_lossy().as_ref());

    // The root space is listed first; the first-run space is an ordinary one: short id, own
    // workspace.
    let spaces = api.get("spaces").await;
    let root = &spaces["spaces"][0];
    assert_eq!(root["id"], "__horsie_root__");
    assert_eq!(root["isRoot"], true);
    assert_eq!(root["name"], "Horsie");
    assert!(api.workspace("__horsie_root__").is_dir());
    let first = &spaces["spaces"][1];
    assert!(first.get("isRoot").is_none());
    let first_id = first["id"].as_str().unwrap();
    assert!(is_short_space_id(first_id), "{first_id}");
    assert!(api.workspace(first_id).is_dir());

    api.handle.shutdown().await.expect("shutdown");
}

#[cfg(unix)] // Unix-only: runs commands via /bin/sh and Unix process groups; Windows shell support is #HorsieDev/211 phase 2
#[tokio::test]
async fn native_session_runs_in_the_space_workspace() {
    let data = TempDir::new("ti-ws-native");
    let api = Api::start(&data.0).await;
    // Auto mode runs the read-only `ls` without an approval prompt.
    api.send(
        reqwest::Method::PATCH,
        "settings",
        json!({ "permissionMode": serde_json::to_value(common::PermissionMode::Auto).unwrap() }),
    )
    .await;
    let space_id = api.create_space("Work").await;
    let workspace = api.workspace(&space_id);
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("only-in-the-workspace.txt"), "hi").unwrap();

    let session = api
        .post(
            "sessions",
            json!({
                "spaceId": space_id,
                "title": "Native",
                "target": { "type": "Native", "value": { "providerId": "demo", "modelId": "demo-1" } },
            }),
        )
        .await;
    let session_id = session["id"].as_str().unwrap();
    // The demo model answers "check files" with a real `ls -la` bash call.
    api.post(
        &format!("sessions/{session_id}/messages"),
        json!({ "text": "check files" }),
    )
    .await;

    let mut transcript = String::new();
    for _ in 0..100 {
        transcript = api
            .get(&format!("sessions/{session_id}/messages"))
            .await
            .to_string();
        if transcript.contains("ToolResult") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(transcript.contains("ToolResult"), "no tool result: {transcript}");
    assert!(
        transcript.contains("only-in-the-workspace.txt"),
        "`ls` did not run in {}: {transcript}",
        workspace.display()
    );

    api.handle.shutdown().await.expect("shutdown");
}

#[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
#[tokio::test]
async fn claude_code_session_spawns_in_the_space_workspace() {
    let data = TempDir::new("ti-ws-cc-session");
    let scratch = TempDir::new("ti-ws-cc-session-bin");
    let api = Api::start(&data.0).await;
    let turn_file = api.use_fake_claude(&scratch.0).await;
    let space_id = api.create_space("Work").await;

    let session = api
        .post(
            "sessions",
            json!({ "spaceId": space_id, "title": "CC", "target": claude_code_target() }),
        )
        .await;
    let session_id = session["id"].as_str().unwrap();
    api.post(
        &format!("sessions/{session_id}/messages"),
        json!({ "text": "hi" }),
    )
    .await;

    let turn = wait_for_json(&turn_file).await;
    let cwd = PathBuf::from(turn["cwd"].as_str().unwrap());
    assert!(
        same_dir(&cwd, &api.workspace(&space_id)),
        "claude ran in {}, not {}",
        cwd.display(),
        api.workspace(&space_id).display()
    );
    let argv: Vec<&str> = turn["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert_eq!(&argv[..3], ["-p", "--output-format", "stream-json"], "{argv:?}");

    api.handle.shutdown().await.expect("shutdown");
}

#[cfg(unix)] // Unix-only: fake CLI is a shebang script (#HorsieDev/211)
#[tokio::test]
async fn claude_code_bot_spawns_in_the_space_workspace() {
    let data = TempDir::new("ti-ws-cc-bot");
    let scratch = TempDir::new("ti-ws-cc-bot-bin");
    let api = Api::start(&data.0).await;
    let turn_file = api.use_fake_claude(&scratch.0).await;
    let space_id = api.create_space("Work").await;

    let bot = api
        .post(
            "bots",
            json!({ "spaceId": space_id, "name": "Helper", "target": claude_code_target() }),
        )
        .await;
    let bot_session_id = bot["sessionId"].as_str().unwrap();
    api.post(
        &format!("sessions/{bot_session_id}/messages"),
        json!({ "text": "hi" }),
    )
    .await;

    let turn = wait_for_json(&turn_file).await;
    let cwd = PathBuf::from(turn["cwd"].as_str().unwrap());
    assert!(
        same_dir(&cwd, &api.workspace(&space_id)),
        "bot's claude ran in {}, not {}",
        cwd.display(),
        api.workspace(&space_id).display()
    );

    api.handle.shutdown().await.expect("shutdown");
}
