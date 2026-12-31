//! Antigravity (`agy`) sign-in/sign-out HTTP API tests against a fake `agy` CLI.

// Unix-only: every test here drives a fake agent CLI written as a shebang script (#HorsieDev/211).
#![cfg(unix)]

use reqwest::{Client, StatusCode};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use horsie_api::events::ServerEvent;
use horsie_api::{common, settings};
use horsie_extensions::{AgySignIn, AgySignInError, AgySignInTimings};
use horsie_server::{ServerConfig, ServerHandle, start_server};
use uuid::Uuid;

const TOKEN_HEADER: &str = "agy-sign-in-test-token";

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

struct FakeAgy {
    bin: PathBuf,
    url: String,
    expected_code: String,
    state_file: PathBuf,
    pid_file: PathBuf,
}

impl FakeAgy {
    fn install(dir: &Path) -> Self {
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let bin = bin_dir.join("agy");
        let state_file = dir.join("agy-signed-in");
        let pid_file = dir.join("agy-login.pid");
        let url = "https://accounts.google.com/o/oauth2/auth?client_id=test&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&response_type=code&state=teststate123".to_string();
        let expected_code = "4/0AbCdEfGhIjKlMnOpQrStUvWxYz123456".to_string();

        let script = format!(
            r#"#!/bin/sh
STATE_FILE="{state}"
PID_FILE="{pid}"
URL="{url}"
EXPECTED="{code}"

case "$1" in
  --version)
    echo "1.6.4"
    exit 0
    ;;
  models)
    if [ -f "$STATE_FILE" ]; then
      printf "gemini-4-neon-high\tGemini Neon (High)\ngemini-4-helium-high\tGemini Helium (High)\n"
      exit 0
    fi
    echo "Error: not signed in" >&2
    exit 1
    ;;
  logout)
    rm -f "$STATE_FILE"
    echo "Signed out."
    exit 0
    ;;
  login)
    if [ "$2" = "--status" ]; then
      if [ -f "$STATE_FILE" ]; then
        exit 0
      fi
      echo "Error: not signed in; run 'agy login' to sign in" >&2
      exit 1
    fi
    if [ "$2" = "--no-browser" ]; then
      echo "$$" > "$PID_FILE"
      echo "Open this URL in a browser to sign in with Google:"
      echo ""
      echo "  $URL"
      echo ""
      echo "Paste the authorization code (or full callback URL) and press Enter:"
      IFS= read -r input || exit 1
      if [ "$input" = "$EXPECTED" ] || [ "$input" = "https://antigravity.google/oauth-callback?code=$EXPECTED&state=teststate123" ]; then
        touch "$STATE_FILE"
        echo "Signed in successfully."
        exit 0
      fi
      echo "Error: token exchange failed: invalid_grant for $input" >&2
      exit 1
    fi
    ;;
esac
echo "unknown command: $*" >&2
exit 2
"#,
            state = state_file.display(),
            pid = pid_file.display(),
            url = url,
            code = expected_code,
        );
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        Self {
            bin,
            url,
            expected_code,
            state_file,
            pid_file,
        }
    }

    fn last_login_pid(&self) -> u32 {
        std::fs::read_to_string(&self.pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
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
    async fn start(dir: &Path, fake: &FakeAgy) -> Self {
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
        let mut agy = agents.agy.expect("agy config");
        agy.enabled = true;
        agy.binary_path = fake.bin.to_string_lossy().into_owned();
        agents.agy = Some(agy);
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

    async fn auth(&self) -> settings::AgyAuthStatus {
        let resp = self.get("external-agents/agy/auth").await;
        assert_eq!(resp.status(), StatusCode::OK);
        resp.json().await.unwrap()
    }

    async fn start_sign_in(&self) -> settings::StartAgySignInResponse {
        let resp = self.post::<()>("external-agents/agy/sign-in", None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        resp.json().await.unwrap()
    }

    async fn submit(&self, id: &str, code: &str) -> reqwest::Response {
        self.post(
            &format!("external-agents/agy/sign-in/{id}/code"),
            Some(&settings::SubmitAgySignInCodeRequest::new(code.to_string())),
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
async fn agy_sign_in_flow_probe_and_logout() {
    let dir = TempDir::new("ti-agy-sign-in");
    let fake = FakeAgy::install(&dir.path());
    let api = Api::start(&dir.path(), &fake).await;
    let mut events = api.handle.state.event_tx.subscribe();

    let status = api.auth().await;
    assert!(!status.signed_in);
    assert!(status.active_sign_in_id.is_none());

    // Wrong code fails with sanitized error (does not echo the submitted code).
    let started = api.start_sign_in().await;
    assert_eq!(started.url, fake.url);
    assert_eq!(
        api.auth().await.active_sign_in_id.as_deref(),
        Some(started.sign_in_id.as_str())
    );
    let wrong_code = "4/0WrongCodeValueThatShouldBeRedacted123456";
    let msg = expect_error(
        api.submit(&started.sign_in_id, wrong_code).await,
        StatusCode::BAD_GATEWAY,
        "sign_in_failed",
    )
    .await;
    assert!(msg.contains("invalid_grant"), "{msg}");
    assert!(!msg.contains("WrongCodeValue"), "{msg}");
    assert!(!api.auth().await.signed_in);

    // Valid callback URL succeeds and marks agy signed in.
    let started = api.start_sign_in().await;
    while events.try_recv().is_ok() {}
    let callback = format!(
        "https://antigravity.google/oauth-callback?code={}&state=teststate123",
        fake.expected_code
    );
    let resp = api.submit(&started.sign_in_id, &callback).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let status: settings::AgyAuthStatus = resp.json().await.unwrap();
    assert!(status.signed_in);
    assert!(status.active_sign_in_id.is_none());
    assert!(fake.state_file.exists());
    assert!(matches!(
        events.try_recv(),
        Ok(ServerEvent::SettingsUpdated(_))
    ));

    // Probe now discovers live models from `agy models`.
    let probe_resp: settings::ProbeExternalAgentsResponse = api
        .get("external-agents/probe")
        .await
        .json()
        .await
        .unwrap();
    let agy_probe = probe_resp
        .runtimes
        .iter()
        .find(|r| r.runtime_id == "agy")
        .expect("agy probe present");
    assert!(agy_probe.available);
    assert_eq!(agy_probe.version.as_deref(), Some("1.6.4"));
    assert_eq!(
        agy_probe.discovered_models,
        vec!["gemini-4-neon-high", "gemini-4-helium-high"]
    );

    // Sign out clears credentials.
    while events.try_recv().is_ok() {}
    let resp = api.delete("external-agents/agy/auth").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let status: settings::AgyAuthStatus = resp.json().await.unwrap();
    assert!(!status.signed_in);
    assert!(!fake.state_file.exists());
    assert!(matches!(
        events.try_recv(),
        Ok(ServerEvent::SettingsUpdated(_))
    ));
}

#[tokio::test]
async fn agy_sign_in_cancel_replace_and_expiry() {
    let dir = TempDir::new("ti-agy-sign-in-cancel");
    let fake = FakeAgy::install(&dir.path());
    let api = Api::start(&dir.path(), &fake).await;

    let first = api.start_sign_in().await;
    let first_pid = fake.last_login_pid();
    assert!(is_alive(first_pid));

    // Starting again kills the first attempt.
    let second = api.start_sign_in().await;
    let second_pid = fake.last_login_pid();
    assert_ne!(first_pid, second_pid);
    assert!(!is_alive(first_pid));
    expect_error(
        api.submit(&first.sign_in_id, &fake.expected_code).await,
        StatusCode::NOT_FOUND,
        "sign_in_not_found",
    )
    .await;

    // Cancelling kills the second attempt.
    let resp = api
        .delete(&format!("external-agents/agy/sign-in/{}", second.sign_in_id))
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(!is_alive(second_pid));
    assert!(api.auth().await.active_sign_in_id.is_none());

    // Empty code is rejected as bad_request.
    expect_error(
        api.submit("any", "   ").await,
        StatusCode::BAD_REQUEST,
        "bad_request",
    )
    .await;

    // Expiry kills the child and reports Expired.
    let flow = AgySignIn::with_timings(AgySignInTimings {
        ttl: Duration::from_millis(600),
        ..AgySignInTimings::default()
    });
    let started = flow.start(&fake.bin).await.unwrap();
    let pid = fake.last_login_pid();
    assert!(is_alive(pid));
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(!is_alive(pid));
    assert_eq!(
        flow.submit_code(&started.id, &fake.expected_code)
            .await
            .unwrap_err(),
        AgySignInError::Expired
    );
}
