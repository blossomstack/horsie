//! Signs the local Antigravity CLI (`agy`) in from desktop or mobile by driving
//! `agy login --no-browser`, checking status with `agy login --status`, and signing out with
//! `agy logout`. Ti never reads or stores agy's credentials directly.

use chrono::{DateTime, Utc};
use regex::Regex;
use std::fmt;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use horsie_core::new_id;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};

static AGY_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https://[^\s]+").expect("agy url regex"));
static SECRETISH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"ya29\.\S+|4/[0-9A-Za-z_\-]{12,}|[A-Za-z0-9_\-#]{28,}").expect("secretish regex"));

/// Default timeout for `agy login --status`.
pub const AGY_AUTH_STATUS_TIMEOUT: Duration = Duration::from_secs(5);
/// Default timeout for `agy logout`.
pub const AGY_LOGOUT_TIMEOUT: Duration = Duration::from_secs(10);

/// Checks whether `agy` currently has a valid saved sign-in (`agy login --status`).
pub async fn check_agy_auth_status(binary: &Path) -> bool {
    let mut cmd = Command::new(binary);
    cmd.args(["login", "--status"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    matches!(
        tokio::time::timeout(AGY_AUTH_STATUS_TIMEOUT, child.wait()).await,
        Ok(Ok(status)) if status.success()
    )
}

/// Signs out of `agy` by running `agy logout`.
pub async fn logout_agy(binary: &Path) -> Result<(), AgySignInError> {
    let mut cmd = Command::new(binary);
    cmd.arg("logout")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = cmd
        .spawn()
        .map_err(|e| AgySignInError::Spawn(e.to_string()))?;
    let output = tokio::time::timeout(AGY_LOGOUT_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| AgySignInError::TimedOut("`agy logout` timed out".into()))?
        .map_err(|e| AgySignInError::Failed(e.to_string()))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = extract_error_line(&stderr)
            .or_else(|| extract_error_line(&stdout))
            .unwrap_or_else(|| format!("exited with status {}", output.status));
        Err(AgySignInError::Failed(detail))
    }
}

/// Extracts the Google OAuth URL printed by `agy login --no-browser` once the line is complete.
pub fn find_agy_sign_in_url(text: &str) -> Option<String> {
    for line in text.lines() {
        // Only match complete lines (so a partial read never truncates the query string).
        if !text.contains(&format!("{line}\n")) && !text.contains(&format!("{line}\r\n")) {
            continue;
        }
        if let Some(m) = AGY_URL_RE.find(line) {
            return Some(m.as_str().trim_end_matches([')', ',', '.']).to_string());
        }
    }
    None
}

/// Extracts the most useful error line from `agy login` output, with token/code-like strings redacted.
pub fn extract_error_line(text: &str) -> Option<String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let picked = lines
        .iter()
        .rev()
        .find(|l| l.starts_with("Error:") || l.to_ascii_lowercase().contains("error"))
        .or_else(|| lines.last())?;
    Some(sanitize(picked))
}

fn sanitize(line: &str) -> String {
    let redacted = SECRETISH_RE.replace_all(line, "[redacted]");
    redacted.chars().take(240).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgySignInError {
    NotFound,
    Expired,
    InvalidCode(String),
    Spawn(String),
    Failed(String),
    TimedOut(String),
}

impl fmt::Display for AgySignInError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(
                f,
                "no Antigravity sign-in is in progress with that id; start again"
            ),
            Self::Expired => write!(f, "this Antigravity sign-in expired; start again"),
            Self::InvalidCode(m) => write!(f, "invalid code: {m}"),
            Self::Spawn(m) => write!(f, "could not run `agy login`: {m}"),
            Self::Failed(m) => write!(f, "`agy login` failed: {m}"),
            Self::TimedOut(m) => write!(f, "`agy login` timed out: {m}"),
        }
    }
}

impl std::error::Error for AgySignInError {}

#[derive(Debug, Clone, Copy)]
pub struct AgySignInTimings {
    pub ttl: Duration,
    pub url_wait: Duration,
    pub finish_wait: Duration,
    pub poll: Duration,
}

impl Default for AgySignInTimings {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(10 * 60),
            url_wait: Duration::from_secs(20),
            finish_wait: Duration::from_secs(30),
            poll: Duration::from_millis(50),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgySignInStarted {
    pub id: String,
    pub url: String,
    pub expires_at: DateTime<Utc>,
}

struct Attempt {
    id: String,
    expires_at: DateTime<Utc>,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout_buf: Arc<Mutex<String>>,
    stderr_buf: Arc<Mutex<String>>,
    expiry: Option<tokio::task::AbortHandle>,
}

impl Attempt {
    fn stdout_text(&self) -> String {
        self.stdout_buf
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    fn stderr_text(&self) -> String {
        self.stderr_buf
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    async fn kill(mut self) {
        if let Some(h) = self.expiry.take() {
            h.abort();
        }
        drop(self.stdin.take());
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

#[derive(Default)]
struct Slot {
    attempt: Option<Attempt>,
    last_expired_id: Option<String>,
}

/// Manages one `agy login --no-browser` sign-in attempt at a time; a new start replaces the old one.
#[derive(Clone)]
pub struct AgySignIn {
    timings: AgySignInTimings,
    slot: Arc<Mutex<Slot>>,
    starting: Arc<tokio::sync::Mutex<()>>,
}

impl Default for AgySignIn {
    fn default() -> Self {
        Self::new()
    }
}

impl AgySignIn {
    pub fn new() -> Self {
        Self::with_timings(AgySignInTimings::default())
    }

    pub fn with_timings(timings: AgySignInTimings) -> Self {
        Self {
            timings,
            slot: Arc::new(Mutex::new(Slot::default())),
            starting: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub fn active_sign_in_id(&self) -> Option<String> {
        self.lock().attempt.as_ref().map(|a| a.id.clone())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.slot.lock().expect("agy sign-in slot lock poisoned")
    }

    pub async fn start(&self, binary: &Path) -> Result<AgySignInStarted, AgySignInError> {
        let _one_start = self.starting.lock().await;
        let previous = self.lock().attempt.take();
        if let Some(prev) = previous {
            prev.kill().await;
        }

        let mut attempt = spawn_agy_login(binary)?;
        let deadline = tokio::time::Instant::now() + self.timings.url_wait;
        let url = loop {
            if let Some(found) = find_agy_sign_in_url(&attempt.stdout_text())
                .or_else(|| find_agy_sign_in_url(&attempt.stderr_text()))
            {
                break found;
            }
            match attempt.child.try_wait() {
                Ok(Some(status)) => {
                    tokio::time::sleep(self.timings.poll).await;
                    if let Some(found) = find_agy_sign_in_url(&attempt.stdout_text())
                        .or_else(|| find_agy_sign_in_url(&attempt.stderr_text()))
                    {
                        break found;
                    }
                    let detail = extract_error_line(&attempt.stderr_text())
                        .or_else(|| extract_error_line(&attempt.stdout_text()))
                        .unwrap_or_else(|| format!("exited with status {status}"));
                    attempt.kill().await;
                    return Err(AgySignInError::Failed(format!(
                        "{detail} before showing a sign-in link; is Antigravity CLI installed and up to date?"
                    )));
                }
                Ok(None) => {}
                Err(e) => {
                    attempt.kill().await;
                    return Err(AgySignInError::Failed(format!("could not poll child: {e}")));
                }
            }
            if tokio::time::Instant::now() >= deadline {
                attempt.kill().await;
                return Err(AgySignInError::TimedOut(
                    "no sign-in link was shown; is Antigravity CLI installed and up to date?"
                        .into(),
                ));
            }
            tokio::time::sleep(self.timings.poll).await;
        };

        let id = attempt.id.clone();
        let ttl =
            chrono::Duration::from_std(self.timings.ttl).unwrap_or(chrono::Duration::minutes(10));
        let expires_at = Utc::now() + ttl;
        attempt.expires_at = expires_at;
        attempt.expiry = Some(self.spawn_expiry(id.clone()));
        self.lock().attempt = Some(attempt);
        Ok(AgySignInStarted {
            id,
            url,
            expires_at,
        })
    }

    /// Submits the authorization code (or full callback URL) to `agy login --no-browser` and waits
    /// for it to finish exchanging and saving the credentials.
    pub async fn submit_code(&self, id: &str, code: &str) -> Result<(), AgySignInError> {
        let code = code.trim();
        if code.is_empty() {
            return Err(AgySignInError::InvalidCode("the code is empty".into()));
        }
        if code.chars().any(char::is_control) {
            return Err(AgySignInError::InvalidCode(
                "the code contains control characters".into(),
            ));
        }

        let mut attempt = {
            let mut slot = self.lock();
            match slot.attempt.as_ref() {
                Some(a) if a.id == id => {}
                _ if slot.last_expired_id.as_deref() == Some(id) => {
                    return Err(AgySignInError::Expired);
                }
                _ => return Err(AgySignInError::NotFound),
            }
            slot.attempt.take().expect("checked above")
        };
        if let Some(h) = attempt.expiry.take() {
            h.abort();
        }
        if attempt.expires_at <= Utc::now() {
            self.lock().last_expired_id = Some(attempt.id.clone());
            attempt.kill().await;
            return Err(AgySignInError::Expired);
        }

        if let Some(mut stdin) = attempt.stdin.take() {
            let write_res = async {
                stdin.write_all(code.as_bytes()).await?;
                stdin.write_all(b"\n").await?;
                stdin.flush().await
            }
            .await;
            drop(stdin);
            if let Err(e) = write_res {
                attempt.kill().await;
                return Err(AgySignInError::Failed(format!(
                    "could not send the code: {e}"
                )));
            }
        }

        let wait_res = tokio::time::timeout(self.timings.finish_wait, attempt.child.wait()).await;
        match wait_res {
            Ok(Ok(status)) if status.success() => Ok(()),
            Ok(Ok(status)) => {
                // Give pipe reader tasks a moment to drain the final stderr line.
                tokio::time::sleep(self.timings.poll).await;
                let detail = extract_error_line(&attempt.stderr_text())
                    .or_else(|| extract_error_line(&attempt.stdout_text()))
                    .unwrap_or_else(|| format!("exited with status {status}"));
                Err(AgySignInError::Failed(detail))
            }
            Ok(Err(e)) => {
                attempt.kill().await;
                Err(AgySignInError::Failed(format!(
                    "failed waiting for `agy login`: {e}"
                )))
            }
            Err(_) => {
                attempt.kill().await;
                Err(AgySignInError::TimedOut(
                    "Antigravity sign-in did not complete in time".into(),
                ))
            }
        }
    }

    pub async fn cancel(&self, id: &str) -> Result<(), AgySignInError> {
        let taken = {
            let mut slot = self.lock();
            if slot.attempt.as_ref().is_some_and(|a| a.id == id) {
                slot.attempt.take()
            } else if slot.last_expired_id.as_deref() == Some(id) {
                return Err(AgySignInError::Expired);
            } else {
                return Err(AgySignInError::NotFound);
            }
        };
        if let Some(attempt) = taken {
            attempt.kill().await;
        }
        Ok(())
    }

    pub async fn cancel_active(&self) {
        let taken = self.lock().attempt.take();
        if let Some(attempt) = taken {
            attempt.kill().await;
        }
    }

    fn spawn_expiry(&self, id: String) -> tokio::task::AbortHandle {
        let slot = self.slot.clone();
        let ttl = self.timings.ttl;
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            let taken = {
                let mut slot = slot.lock().expect("agy sign-in slot lock poisoned");
                if slot.attempt.as_ref().is_some_and(|a| a.id == id) {
                    slot.last_expired_id = Some(id);
                    slot.attempt.take().map(|mut a| {
                        a.expiry = None;
                        a
                    })
                } else {
                    None
                }
            };
            if let Some(attempt) = taken {
                attempt.kill().await;
            }
        })
        .abort_handle()
    }
}

fn spawn_agy_login(binary: &Path) -> Result<Attempt, AgySignInError> {
    let mut cmd = Command::new(binary);
    cmd.args(["login", "--no-browser"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("BROWSER", "true")
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| AgySignInError::Spawn(e.to_string()))?;
    let stdin = child.stdin.take();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AgySignInError::Spawn("failed to capture stdout".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| AgySignInError::Spawn("failed to capture stderr".into()))?;

    let stdout_buf = Arc::new(Mutex::new(String::new()));
    let stderr_buf = Arc::new(Mutex::new(String::new()));
    spawn_pipe_reader(stdout, stdout_buf.clone());
    spawn_pipe_reader(stderr, stderr_buf.clone());

    Ok(Attempt {
        id: new_id(),
        expires_at: Utc::now(),
        child,
        stdin,
        stdout_buf,
        stderr_buf,
        expiry: None,
    })
}

fn spawn_pipe_reader<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    buf: Arc<Mutex<String>>,
) {
    tokio::spawn(async move {
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let s = String::from_utf8_lossy(&chunk[..n]);
                    if let Ok(mut g) = buf.lock() {
                        if g.len() < 64 * 1024 {
                            g.push_str(&s);
                        }
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_google_oauth_url_only_on_complete_line() {
        let partial = "Open this URL in a browser to sign in with Google:\n\n  https://accounts.google.com/o/oauth2/auth?state=abc";
        assert_eq!(find_agy_sign_in_url(partial), None);

        let complete = format!(
            "{partial}\n\nPaste the authorization code (or full callback URL) and press Enter:\n"
        );
        assert_eq!(
            find_agy_sign_in_url(&complete).as_deref(),
            Some("https://accounts.google.com/o/oauth2/auth?state=abc")
        );
    }

    #[test]
    fn error_line_redacts_tokens_and_codes() {
        let raw = "E1226 unified_oauth.go:276] failed\nError: invalid_grant for code 4/0AbCdEfGhIjKlMnOpQrStUvWxYz and token ya29.a0AfH6SMBxVerySecretTokenValue\n";
        let err = extract_error_line(raw).unwrap();
        assert!(err.starts_with("Error: invalid_grant"), "{err}");
        assert!(!err.contains("4/0AbCd"));
        assert!(!err.contains("ya29."));
    }
}
