//! `claude setup-token` sign-in, driven against a fake `claude` that behaves like the real one.

// Unix-only: every test here drives a fake agent CLI written as a shebang script (#HorsieDev/211).
#![cfg(unix)]

use reqwest::{Client, StatusCode};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use horsie_api::events::ServerEvent;
use horsie_api::{common, sessions, settings, spaces};
use horsie_extensions::{ClaudeCodeSignIn, SignInError, SignInTimings};
use horsie_server::{ServerConfig, ServerHandle, start_server};
use uuid::Uuid;

const TOKEN_HEADER: &str = "cc-sign-in-test-token";

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> PathBuf {
        self.0.clone()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn chars(len: usize, seed: usize) -> String {
    const ALPHABET: &[u8] = b"AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_qRsTuVwXyZ";
    (0..len)
        .map(|i| ALPHABET[(i * 7 + seed * 13) % ALPHABET.len()] as char)
        .collect()
}

/// Realistic shapes: real tokens are `sk-ant-oat01-` + 95 chars and codes run ~130 chars.
struct Fake {
    bin: PathBuf,
    url: String,
    code: String,
    token: String,
    setup_env_file: PathBuf,
    turn_env_file: PathBuf,
}

impl Fake {
    fn install(dir: &Path) -> Self {
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let bin = bin_dir.join("claude");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_claude.py"),
            &bin,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let fake = Self {
            url: format!(
                "https://claude.ai/oauth/authorize?code=true&client_id=9d1c250a-e61b-44d9-88ed-5944d1962f5e&response_type=code&redirect_uri=https%3A%2F%2Fconsole.anthropic.com%2Foauth%2Fcode%2Fcallback&scope=user%3Ainference&code_challenge={}&code_challenge_method=S256&state={}",
                chars(43, 1),
                chars(43, 2)
            ),
            code: format!("{}#{}", chars(86, 3), chars(43, 4)),
            token: format!("sk-ant-oat01-{}", chars(95, 5)),
            setup_env_file: dir.join("setup-env.json"),
            turn_env_file: dir.join("turn-env.json"),
            bin,
        };
        let cfg = serde_json::json!({
            "url": fake.url,
            "expected_code": fake.code,
            "token": fake.token,
            "setup_env_file": fake.setup_env_file,
            "turn_env_file": fake.turn_env_file,
        });
        std::fs::write(bin_dir.join("fake-claude.json"), cfg.to_string()).unwrap();
        fake
    }

    fn setup_env(&self) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(&self.setup_env_file).unwrap()).unwrap()
    }

    fn setup_pid(&self) -> u32 {
        self.setup_env()["pid"].as_u64().unwrap() as u32
    }
}

fn is_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

struct Api {
    handle: ServerHandle,
    http: Client,
}

impl Api {
    async fn start(dir: &Path, fake: &Fake) -> Self {
        let handle = start_server(ServerConfig::local_ephemeral(
            dir.to_path_buf(),
            Some(TOKEN_HEADER.to_string()),
        ))
        .await
        .expect("start server");
        let api = Self {
            handle,
            http: Client::new(),
        };

        let current: settings::Settings = api.get("settings").await.json().await.unwrap();
        let mut agents = current.external_agents.expect("external agents config");
        agents.claude_code.enabled = true;
        agents.claude_code.binary_path = fake.bin.to_string_lossy().into_owned();
        let resp = api
            .http
            .patch(api.url("settings"))
            .bearer_auth(TOKEN_HEADER)
            .json(&serde_json::json!({ "externalAgents": agents }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        api
    }

    fn url(&self, path: &str) -> String {
        format!("{}/api/v1/{path}", self.handle.base_url())
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        self.http
            .get(self.url(path))
            .bearer_auth(TOKEN_HEADER)
            .send()
            .await
            .unwrap()
    }

    async fn post<B: serde::Serialize>(&self, path: &str, body: Option<&B>) -> reqwest::Response {
        let mut req = self.http.post(self.url(path)).bearer_auth(TOKEN_HEADER);
        if let Some(b) = body {
            req = req.json(b);
        }
        req.send().await.unwrap()
    }

    async fn delete(&self, path: &str) -> reqwest::Response {
        self.http
            .delete(self.url(path))
            .bearer_auth(TOKEN_HEADER)
            .send()
            .await
            .unwrap()
    }

    async fn auth(&self) -> settings::ClaudeCodeAuthStatus {
        let resp = self.get("external-agents/claude-code/auth").await;
        assert_eq!(resp.status(), StatusCode::OK);
        resp.json().await.unwrap()
    }

    async fn start_sign_in(&self) -> settings::StartClaudeCodeSignInResponse {
        let resp = self
            .post::<()>("external-agents/claude-code/sign-in", None)
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        resp.json().await.unwrap()
    }

    async fn submit(&self, id: &str, code: &str) -> reqwest::Response {
        self.post(
            &format!("external-agents/claude-code/sign-in/{id}/code"),
            Some(&settings::SubmitClaudeCodeSignInCodeRequest::new(
                code.to_string(),
            )),
        )
        .await
    }
}

async fn expect_error(resp: reqwest::Response, status: StatusCode, code: &str) -> String {
    assert_eq!(resp.status(), status);
    let err: common::ApiError = resp.json().await.unwrap();
    assert_eq!(err.code, code, "{}", err.message);
    err.message
}

#[tokio::test]
async fn sign_in_stores_token_and_claude_code_turns_use_it() {
    let dir = TempDir::new("ti-cc-sign-in");
    let fake = Fake::install(&dir.path());
    let api = Api::start(&dir.path(), &fake).await;
    let mut events = api.handle.state.event_tx.subscribe();

    let status = api.auth().await;
    assert!(!status.token_configured);
    assert!(status.saved_at.is_none());

    // A wrong code ends the attempt with a sanitized reason.
    let started = api.start_sign_in().await;
    assert_eq!(started.url, fake.url);
    let wrong = format!("{}#{}", chars(86, 7), chars(43, 8));
    let msg = expect_error(
        api.submit(&started.sign_in_id, &wrong).await,
        StatusCode::BAD_GATEWAY,
        "sign_in_failed",
    )
    .await;
    assert!(msg.contains("OAuth error"), "{msg}");
    assert!(!msg.contains(&wrong[..40]), "{msg}");
    assert!(!is_alive(fake.setup_pid()));
    assert!(!api.auth().await.token_configured);

    let started = api.start_sign_in().await;
    assert_eq!(started.url, fake.url);
    assert_eq!(
        api.auth().await.active_sign_in_id.as_deref(),
        Some(started.sign_in_id.as_str())
    );
    let setup_env = fake.setup_env();
    assert_eq!(setup_env["browser"], "true");
    let config_dir = PathBuf::from(setup_env["config_dir"].as_str().unwrap());
    assert!(config_dir.is_dir());

    while events.try_recv().is_ok() {}
    let resp = api.submit(&started.sign_in_id, &fake.code).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.text().await.unwrap();
    assert!(
        !body.contains(&fake.token),
        "status must never carry the token"
    );
    let status: settings::ClaudeCodeAuthStatus = serde_json::from_str(&body).unwrap();
    assert!(status.token_configured);
    assert!(status.saved_at.is_some());
    assert!(status.active_sign_in_id.is_none());
    assert!(matches!(
        events.try_recv(),
        Ok(ServerEvent::SettingsUpdated(_))
    ));
    assert!(!is_alive(fake.setup_pid()));
    assert!(!config_dir.exists());

    let token_file = dir.path().join("claude-code.token");
    assert_eq!(
        std::fs::read_to_string(&token_file).unwrap().trim(),
        fake.token
    );
    let mode = std::fs::metadata(&token_file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let settings_body = api.get("settings").await.text().await.unwrap();
    assert!(!settings_body.contains(&fake.token));

    // The next Claude Code turn gets the token without a restart.
    let spaces: spaces::SpaceListResponse = api.get("spaces").await.json().await.unwrap();
    let sess: sessions::Session = api
        .post(
            "sessions",
            Some(&sessions::CreateSessionRequest::new(
                spaces.spaces[0].id.clone(),
                Some("CC sign-in".to_string()),
                Some(common::AgentTarget::ClaudeCode(
                    common::ClaudeCodeAgentTarget::new(None),
                )),
            )),
        )
        .await
        .json()
        .await
        .unwrap();
    let resp = api
        .post(
            &format!("sessions/{}/messages", sess.id),
            Some(&sessions::SendMessageRequest::new(
                "hi".to_string(),
                None,
                None,
                None,
            )),
        )
        .await;
    assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    let turn_env = wait_for_file(&fake.turn_env_file).await;
    assert_eq!(turn_env["oauth_token"], fake.token.as_str());

    // Sign out.
    while events.try_recv().is_ok() {}
    let resp = api.delete("external-agents/claude-code/auth").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let status: settings::ClaudeCodeAuthStatus = resp.json().await.unwrap();
    assert!(!status.token_configured);
    assert!(status.saved_at.is_none());
    assert!(!token_file.exists());
    assert!(matches!(
        events.try_recv(),
        Ok(ServerEvent::SettingsUpdated(_))
    ));
    assert!(!api.auth().await.token_configured);
}

async fn wait_for_file(path: &Path) -> serde_json::Value {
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

#[tokio::test]
async fn cancel_and_restart_kill_the_setup_token_process() {
    let dir = TempDir::new("ti-cc-sign-in-cancel");
    let fake = Fake::install(&dir.path());
    let api = Api::start(&dir.path(), &fake).await;

    let first = api.start_sign_in().await;
    let first_pid = fake.setup_pid();
    assert!(is_alive(first_pid));

    // Starting again replaces the first attempt.
    let second = api.start_sign_in().await;
    let second_pid = fake.setup_pid();
    assert_ne!(first_pid, second_pid);
    assert!(!is_alive(first_pid));
    expect_error(
        api.submit(&first.sign_in_id, &fake.code).await,
        StatusCode::NOT_FOUND,
        "sign_in_not_found",
    )
    .await;

    let resp = api
        .delete(&format!(
            "external-agents/claude-code/sign-in/{}",
            second.sign_in_id
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(!is_alive(second_pid));
    assert!(api.auth().await.active_sign_in_id.is_none());

    expect_error(
        api.delete(&format!(
            "external-agents/claude-code/sign-in/{}",
            second.sign_in_id
        ))
        .await,
        StatusCode::NOT_FOUND,
        "sign_in_not_found",
    )
    .await;
    expect_error(
        api.submit(&second.sign_in_id, &fake.code).await,
        StatusCode::NOT_FOUND,
        "sign_in_not_found",
    )
    .await;
    expect_error(
        api.submit("whatever", "").await,
        StatusCode::BAD_REQUEST,
        "bad_request",
    )
    .await;
    assert!(!dir.path().join("claude-code.token").exists());
}

#[tokio::test]
async fn expired_sign_in_is_killed_and_reported() {
    let dir = TempDir::new("ti-cc-sign-in-expiry");
    let fake = Fake::install(&dir.path());
    let flow = ClaudeCodeSignIn::with_timings(
        dir.path(),
        SignInTimings {
            ttl: Duration::from_millis(800),
            ..SignInTimings::default()
        },
    );

    let started = flow.start(&fake.bin).await.expect("start");
    assert_eq!(started.url, fake.url);
    let pid = fake.setup_pid();
    assert!(is_alive(pid));

    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!is_alive(pid));
    assert!(flow.active_sign_in_id().is_none());
    assert_eq!(
        flow.submit_code(&started.id, &fake.code).await.unwrap_err(),
        SignInError::Expired
    );
    assert_eq!(
        flow.cancel(&started.id).await.unwrap_err(),
        SignInError::Expired
    );
}

#[tokio::test]
async fn setup_token_that_exits_without_a_link_is_an_error() {
    let dir = TempDir::new("ti-cc-sign-in-nolink");
    let bin = dir.path().join("claude");
    std::fs::write(
        &bin,
        "#!/bin/sh\necho 'error: unknown command setup-token' >&2\nexit 3\n",
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let flow = ClaudeCodeSignIn::new(dir.path());
    let err = flow.start(&bin).await.unwrap_err();
    assert!(
        matches!(&err, SignInError::Failed(m) if m.contains("status 3")),
        "{err}"
    );
    assert!(flow.active_sign_in_id().is_none());
}
