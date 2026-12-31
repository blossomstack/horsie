//! Signs the local Claude Code CLI in from a remote client by driving `claude setup-token` in a
//! pseudo-terminal, and stores the long-lived token it prints for [`crate::ClaudeCodeRuntime`].

use chrono::{DateTime, Utc};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use regex::Regex;
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use horsie_core::new_id;

pub const CLAUDE_CODE_TOKEN_FILENAME: &str = "claude-code.token";
pub const CLAUDE_CODE_OAUTH_TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";

// Wide enough that neither the sign-in URL nor the token ever wraps.
const SCREEN_COLS: u16 = 2000;
const SCREEN_ROWS: u16 = 100;

static URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https://\S+/oauth/authorize\?\S+").expect("url regex"));
static TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"sk-ant-oat\w*-[\w-]{20,}").expect("token regex"));
static ERROR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)oauth error[^\n]*").expect("error regex"));
static SECRETISH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"sk-ant-\S*|[A-Za-z0-9_\-#]{24,}").expect("secretish regex"));

// ---------------------------------------------------------------------------
// Token file
// ---------------------------------------------------------------------------

pub fn token_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CLAUDE_CODE_TOKEN_FILENAME)
}

pub fn load_token(data_dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(token_path(data_dir)).ok()?;
    let token = raw.trim();
    (!token.is_empty()).then(|| token.to_string())
}

/// Writes the token (0600 on Unix; on Windows it inherits the data dir's ACL), replacing any
/// previous one atomically.
pub fn save_token(data_dir: &Path, token: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let tmp = data_dir.join(format!(".{CLAUDE_CODE_TOKEN_FILENAME}.tmp"));
    // A leftover temp file would keep its old mode through `truncate`.
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    // Windows: no mode bits; the file inherits the data dir's (per-user profile) ACL.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&tmp)?;
    file.write_all(token.trim().as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    #[cfg(unix)]
    std::fs::set_permissions(
        &tmp,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )?;
    std::fs::rename(&tmp, token_path(data_dir))
}

/// Returns whether a token was removed.
pub fn delete_token(data_dir: &Path) -> std::io::Result<bool> {
    match std::fs::remove_file(token_path(data_dir)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeCodeTokenStatus {
    pub configured: bool,
    pub saved_at: Option<DateTime<Utc>>,
}

pub fn token_status(data_dir: &Path) -> ClaudeCodeTokenStatus {
    if load_token(data_dir).is_none() {
        return ClaudeCodeTokenStatus {
            configured: false,
            saved_at: None,
        };
    }
    let saved_at = std::fs::metadata(token_path(data_dir))
        .and_then(|m| m.modified())
        .ok()
        .map(DateTime::<Utc>::from);
    ClaudeCodeTokenStatus {
        configured: true,
        saved_at,
    }
}

// ---------------------------------------------------------------------------
// Screen parsing
// ---------------------------------------------------------------------------

pub fn new_screen() -> vt100::Parser {
    let nz = |n: u16| std::num::NonZeroU16::new(n).expect("non-zero screen size");
    vt100::Parser::new(nz(SCREEN_ROWS), nz(SCREEN_COLS), 0)
}

/// What a terminal shows. Ink redraws by skipping cells that already hold the right character,
/// so the raw stream with escape codes stripped loses letters; only the rendered screen is whole.
pub fn screen_text(screen: &vt100::Parser) -> String {
    screen.screen().contents()
}

pub fn find_sign_in_url(text: &str) -> Option<String> {
    URL_RE.find(text).map(|m| m.as_str().to_string())
}

pub fn find_token(text: &str) -> Option<String> {
    TOKEN_RE.find(text).map(|m| m.as_str().to_string())
}

/// The OAuth error line, with anything token- or code-like redacted.
pub fn find_error(text: &str) -> Option<String> {
    let line = ERROR_RE.find(text)?.as_str().trim();
    Some(sanitize(line))
}

fn sanitize(line: &str) -> String {
    let redacted = SECRETISH_RE.replace_all(line, "[redacted]");
    redacted.chars().take(200).collect()
}

// ---------------------------------------------------------------------------
// Sign-in flow
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInError {
    /// No attempt with that id is in progress.
    NotFound,
    Expired,
    InvalidCode(String),
    /// `setup-token` could not be started.
    Spawn(String),
    /// `setup-token` ended or showed an error; the reason is sanitized.
    Failed(String),
    TimedOut(String),
    Storage(String),
}

impl fmt::Display for SignInError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(
                f,
                "no Claude Code sign-in is in progress with that id; start again"
            ),
            Self::Expired => write!(f, "this Claude Code sign-in expired; start again"),
            Self::InvalidCode(m) => write!(f, "invalid code: {m}"),
            Self::Spawn(m) => write!(f, "could not run `claude setup-token`: {m}"),
            Self::Failed(m) => write!(f, "`claude setup-token` failed: {m}"),
            Self::TimedOut(m) => write!(f, "`claude setup-token` timed out: {m}"),
            Self::Storage(m) => write!(f, "could not store the Claude Code token: {m}"),
        }
    }
}

impl std::error::Error for SignInError {}

#[derive(Debug, Clone, Copy)]
pub struct SignInTimings {
    /// How long an attempt waits for its code before it is abandoned.
    pub ttl: Duration,
    pub url_wait: Duration,
    pub token_wait: Duration,
    /// Gap between the code and Enter: in one write, Ink reads them as a paste and drops the Enter.
    pub paste_gap: Duration,
    pub poll: Duration,
}

impl Default for SignInTimings {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(10 * 60),
            url_wait: Duration::from_secs(20),
            token_wait: Duration::from_secs(30),
            paste_gap: Duration::from_millis(500),
            poll: Duration::from_millis(100),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SignInStarted {
    pub id: String,
    pub url: String,
    pub expires_at: DateTime<Utc>,
}

struct Attempt {
    id: String,
    expires_at: DateTime<Utc>,
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    _master: Box<dyn MasterPty + Send>,
    screen: Arc<Mutex<vt100::Parser>>,
    config_dir: PathBuf,
    expiry: Option<tokio::task::AbortHandle>,
}

impl Attempt {
    fn text(&self) -> String {
        screen_text(&self.screen.lock().expect("screen lock poisoned"))
    }

    fn exit_reason(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(format!("exited with status {}", status.exit_code())),
            Ok(None) => None,
            Err(e) => Some(format!("could not be polled: {e}")),
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        if let Some(h) = self.expiry.take() {
            h.abort();
        }
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.config_dir);
    }
}

#[derive(Default)]
struct Slot {
    attempt: Option<Attempt>,
    last_expired_id: Option<String>,
}

/// One `claude setup-token` sign-in at a time; a new start replaces the old one.
/// One `claude setup-token` sign-in at a time; a new start replaces the old one.
#[derive(Clone)]
pub struct ClaudeCodeSignIn {
    data_dir: PathBuf,
    timings: SignInTimings,
    slot: Arc<Mutex<Slot>>,
    starting: Arc<tokio::sync::Mutex<()>>,
}

impl ClaudeCodeSignIn {
    pub fn new(data_dir: PathBuf) -> Self {
        Self::with_timings(data_dir, SignInTimings::default())
    }

    pub fn with_timings(data_dir: PathBuf, timings: SignInTimings) -> Self {
        Self {
            data_dir,
            timings,
            slot: Arc::new(Mutex::new(Slot::default())),
            starting: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn active_sign_in_id(&self) -> Option<String> {
        self.lock().attempt.as_ref().map(|a| a.id.clone())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.slot.lock().expect("sign-in slot lock poisoned")
    }

    pub async fn start(&self, binary: &Path) -> Result<SignInStarted, SignInError> {
        let _one_start = self.starting.lock().await;
        let previous = self.lock().attempt.take();
        discard(previous).await;

        let mut attempt = spawn_setup_token(binary)?;
        let outcome = poll(
            &mut attempt,
            self.timings,
            self.timings.url_wait,
            find_sign_in_url,
        )
        .await;
        let url = match outcome {
            Poll::Found(url) => url,
            Poll::Exited(reason) => {
                discard(Some(attempt)).await;
                return Err(SignInError::Failed(format!(
                    "{reason} before showing a sign-in link; is Claude Code installed and up to date?"
                )));
            }
            Poll::TimedOut => {
                discard(Some(attempt)).await;
                return Err(SignInError::TimedOut(
                    "no sign-in link was shown; is Claude Code installed and up to date?".into(),
                ));
            }
        };

        let id = attempt.id.clone();
        let ttl =
            chrono::Duration::from_std(self.timings.ttl).unwrap_or(chrono::Duration::minutes(10));
        let expires_at = Utc::now() + ttl;
        attempt.expires_at = expires_at;
        attempt.expiry = Some(self.spawn_expiry(id.clone()));
        self.lock().attempt = Some(attempt);
        Ok(SignInStarted {
            id,
            url,
            expires_at,
        })
    }

    /// Types the code into `setup-token` and saves the token it prints. The attempt ends either way.
    pub async fn submit_code(
        &self,
        id: &str,
        code: &str,
    ) -> Result<ClaudeCodeTokenStatus, SignInError> {
        let code = code.trim();
        if code.is_empty() {
            return Err(SignInError::InvalidCode("the code is empty".into()));
        }
        if code.chars().any(char::is_control) {
            return Err(SignInError::InvalidCode(
                "the code contains control characters".into(),
            ));
        }

        let mut attempt = {
            let mut slot = self.lock();
            match slot.attempt.as_ref() {
                Some(a) if a.id == id => {}
                _ if slot.last_expired_id.as_deref() == Some(id) => {
                    return Err(SignInError::Expired);
                }
                _ => return Err(SignInError::NotFound),
            }
            slot.attempt.take().expect("checked above")
        };
        if let Some(h) = attempt.expiry.take() {
            h.abort();
        }
        if attempt.expires_at <= Utc::now() {
            self.lock().last_expired_id = Some(attempt.id.clone());
            discard(Some(attempt)).await;
            return Err(SignInError::Expired);
        }

        let typed = write_all(&mut attempt.writer, code.as_bytes());
        tokio::time::sleep(self.timings.paste_gap).await;
        let typed = typed.and_then(|_| write_all(&mut attempt.writer, b"\r"));
        if let Err(e) = typed {
            discard(Some(attempt)).await;
            return Err(SignInError::Failed(format!("could not type the code: {e}")));
        }

        let outcome = poll(
            &mut attempt,
            self.timings,
            self.timings.token_wait,
            |text| {
                find_token(text)
                    .map(AfterCode::Token)
                    .or_else(|| find_error(text).map(AfterCode::Error))
            },
        )
        .await;
        discard(Some(attempt)).await;

        match outcome {
            Poll::Found(AfterCode::Token(token)) => {
                save_token(&self.data_dir, &token)
                    .map_err(|e| SignInError::Storage(e.to_string()))?;
                Ok(token_status(&self.data_dir))
            }
            Poll::Found(AfterCode::Error(reason)) => Err(SignInError::Failed(reason)),
            Poll::Exited(reason) => Err(SignInError::Failed(format!(
                "{reason} without printing a token; start again to get a new link"
            ))),
            Poll::TimedOut => Err(SignInError::TimedOut(
                "no token was shown after the code".into(),
            )),
        }
    }

    pub async fn cancel(&self, id: &str) -> Result<(), SignInError> {
        let taken = {
            let mut slot = self.lock();
            if slot.attempt.as_ref().is_some_and(|a| a.id == id) {
                slot.attempt.take()
            } else if slot.last_expired_id.as_deref() == Some(id) {
                return Err(SignInError::Expired);
            } else {
                return Err(SignInError::NotFound);
            }
        };
        discard(taken).await;
        Ok(())
    }

    fn spawn_expiry(&self, id: String) -> tokio::task::AbortHandle {
        let slot = self.slot.clone();
        let ttl = self.timings.ttl;
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            let taken = {
                let mut slot = slot.lock().expect("sign-in slot lock poisoned");
                if slot.attempt.as_ref().is_some_and(|a| a.id == id) {
                    slot.last_expired_id = Some(id);
                    slot.attempt.take().map(|mut a| {
                        // Aborting our own handle from Drop would cancel this task mid-cleanup.
                        a.expiry = None;
                        a
                    })
                } else {
                    None
                }
            };
            discard(taken).await;
        })
        .abort_handle()
    }
}

#[derive(Clone, PartialEq)]
enum AfterCode {
    Token(String),
    Error(String),
}

enum Poll<T> {
    Found(T),
    Exited(String),
    TimedOut,
}

/// Polls the rendered screen until `find` matches on two polls in a row (so a half-drawn frame
/// is never taken), the process exits, or `wait` runs out.
async fn poll<T: Clone + PartialEq>(
    attempt: &mut Attempt,
    timings: SignInTimings,
    wait: Duration,
    find: impl Fn(&str) -> Option<T>,
) -> Poll<T> {
    let deadline = tokio::time::Instant::now() + wait;
    let mut last: Option<T> = None;
    loop {
        let exited = attempt.exit_reason();
        if exited.is_some() {
            // Let the reader thread drain what was written just before the exit.
            tokio::time::sleep(timings.poll).await;
        }
        let found = find(&attempt.text());
        if found.is_some() && found == last {
            return Poll::Found(found.expect("checked above"));
        }
        if let Some(reason) = exited {
            return match found {
                Some(v) => Poll::Found(v),
                None => Poll::Exited(reason),
            };
        }
        if tokio::time::Instant::now() >= deadline {
            return Poll::TimedOut;
        }
        last = found;
        tokio::time::sleep(timings.poll).await;
    }
}

fn write_all(writer: &mut Box<dyn Write + Send>, bytes: &[u8]) -> std::io::Result<()> {
    writer.write_all(bytes)?;
    writer.flush()
}

/// Killing and reaping the child can block briefly (SIGHUP grace period).
async fn discard(attempt: Option<Attempt>) {
    if let Some(a) = attempt {
        let _ = tokio::task::spawn_blocking(move || drop(a)).await;
    }
}

fn spawn_setup_token(binary: &Path) -> Result<Attempt, SignInError> {
    let spawn_err = |e: &dyn fmt::Display| SignInError::Spawn(e.to_string());

    // A throwaway config dir keeps the user's own Claude Code login untouched.
    let config_dir = std::env::temp_dir().join(format!("ti-claude-sign-in-{}", new_id()));
    {
        #[allow(unused_mut)] // only Unix sets a mode
        let mut builder = std::fs::DirBuilder::new();
        // Windows: no mode bits; the temp dir is already per-user.
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&config_dir).map_err(|e| spawn_err(&e))?;
    }
    let cleanup = |e: SignInError| {
        let _ = std::fs::remove_dir_all(&config_dir);
        e
    };

    // Without a terminal, `setup-token` prints nothing.
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: SCREEN_ROWS,
            cols: SCREEN_COLS,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| cleanup(spawn_err(&e)))?;

    let mut cmd = CommandBuilder::new(binary);
    cmd.arg("setup-token");
    cmd.cwd(&config_dir);
    cmd.env_remove(CLAUDE_CODE_OAUTH_TOKEN_ENV);
    cmd.env("CLAUDE_CONFIG_DIR", &config_dir);
    // A browser opening on the server would sign in the wrong place.
    cmd.env("BROWSER", "true");
    if cmd
        .get_env("TERM")
        .is_none_or(|t| t.is_empty() || t == "dumb")
    {
        cmd.env("TERM", "xterm-256color");
    }

    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| cleanup(spawn_err(&e)))?;
    // The parent's slave handle would keep the reader from ever seeing EOF.
    drop(pair.slave);

    let master = pair.master;
    let setup = master
        .try_clone_reader()
        .and_then(|r| Ok((r, master.take_writer()?)));
    let (reader, writer) = match setup {
        Ok(rw) => rw,
        Err(e) => {
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
            return Err(cleanup(spawn_err(&e)));
        }
    };

    let screen = Arc::new(Mutex::new(new_screen()));
    spawn_screen_reader(reader, screen.clone());

    Ok(Attempt {
        id: new_id(),
        expires_at: Utc::now(),
        child,
        writer,
        _master: master,
        screen,
        config_dir,
        expiry: None,
    })
}

/// Feeds the PTY output into the emulator. Never logs it: the stream carries the token.
fn spawn_screen_reader(mut reader: Box<dyn Read + Send>, screen: Arc<Mutex<vt100::Parser>>) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => match screen.lock() {
                    Ok(mut s) => s.process(&buf[..n]),
                    Err(_) => break,
                },
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://claude.ai/oauth/authorize?code=true&client_id=9d1c250a-e61b-44d9-88ed-5944d1962f5e&response_type=code&redirect_uri=https%3A%2F%2Fconsole.anthropic.com%2Foauth%2Fcode%2Fcallback&scope=user%3Ainference&code_challenge=Qm9vdHN0cmFwLWNvZGUtY2hhbGxlbmdlLXZhbHVlLTQz&code_challenge_method=S256&state=c3RhdGUtdmFsdWUtZm9yLXRlc3RzLW9ubHktNDMtY2hh";

    fn token() -> String {
        let body: String = (0..95)
            .map(|i| b"AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_"[i * 7 % 38] as char)
            .collect();
        format!("sk-ant-oat01-{body}")
    }

    fn blur(s: &str) -> String {
        s.chars()
            .enumerate()
            .map(|(i, c)| if i % 3 == 2 { '.' } else { c })
            .collect()
    }

    /// Redraws `target` over a row that holds `previous`, moving over cells that already match,
    /// the way Ink does.
    fn skip_draw(previous: &str, target: &str) -> String {
        let prev: Vec<char> = previous.chars().collect();
        let mut out = String::from("\r");
        let mut run = 0;
        for (i, c) in target.chars().enumerate() {
            if prev.get(i) == Some(&c) {
                run += 1;
                continue;
            }
            if run > 0 {
                out.push_str(&format!("\x1b[{run}C"));
                run = 0;
            }
            out.push(c);
        }
        out
    }

    fn strip_escapes(raw: &str) -> String {
        Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]|\r")
            .unwrap()
            .replace_all(raw, "")
            .into_owned()
    }

    fn render(raw: &str) -> String {
        let mut screen = new_screen();
        screen.process(raw.as_bytes());
        screen_text(&screen)
    }

    #[test]
    fn url_is_read_from_the_rendered_screen_despite_skipped_cells() {
        let raw = format!(
            "\x1b[?25l\x1b[2J\x1b[H\u{2731} Starting...\r\n\x1b[H\x1b[2K\
             Browser didn't open? Use the url below to sign in (c to copy)\r\n\r\n{}{}\r\n\r\n\
             Paste code here if prompted > ",
            blur(URL),
            skip_draw(&blur(URL), URL),
        );
        assert_ne!(find_sign_in_url(&strip_escapes(&raw)).as_deref(), Some(URL));
        assert_eq!(find_sign_in_url(&render(&raw)).as_deref(), Some(URL));
    }

    #[test]
    fn token_is_read_from_the_rendered_screen_despite_skipped_cells() {
        let token = token();
        assert_eq!(token.len(), 108);
        let first = format!("sk-ant-{}", blur(&token[7..]));
        let raw = format!(
            "\u{2713} Long-lived authentication token created successfully!\r\n\r\n\
             Your OAuth token (valid for 1 year):\r\n\r\n{first}{}\r\n\r\n\
             Store this token securely. You won't be able to see it again.\r\n",
            skip_draw(&first, &token),
        );
        // The raw stream reads `sk-ant-` followed by the redrawn tail: the known corruption.
        assert_ne!(
            find_token(&strip_escapes(&raw)).as_deref(),
            Some(token.as_str())
        );
        assert_eq!(find_token(&render(&raw)).as_deref(), Some(token.as_str()));
    }

    #[test]
    fn nothing_is_found_on_a_screen_without_url_or_token() {
        let text = render("Paste code here if prompted > abc\r\n");
        assert_eq!(find_sign_in_url(&text), None);
        assert_eq!(find_token(&text), None);
        assert_eq!(find_error(&text), None);
    }

    #[test]
    fn error_reason_redacts_tokens_and_codes() {
        let code = "Zm9vYmFyYmF6cXV1eA-long-authorization-code#c3RhdGUtdmFsdWU";
        let text = render(&format!(
            "Paste code here if prompted > {code}\r\nOAuth error: rejected {code} for {}\r\n",
            token()
        ));
        let reason = find_error(&text).expect("error line");
        assert!(
            reason.starts_with("OAuth error: rejected [redacted]"),
            "{reason}"
        );
        assert!(!reason.contains("sk-ant"));
        assert!(!reason.contains("authorization-code"));
    }

    #[test]
    fn token_file_is_private_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("ti-cc-token-{}", new_id()));
        assert_eq!(
            token_status(&dir),
            ClaudeCodeTokenStatus {
                configured: false,
                saved_at: None
            }
        );

        let token = token();
        save_token(&dir, &token).unwrap();
        // Mode bits are Unix-only (#HorsieDev/211); the round trip below runs everywhere.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(token_path(&dir))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(load_token(&dir).as_deref(), Some(token.as_str()));
        let status = token_status(&dir);
        assert!(status.configured);
        assert!(status.saved_at.is_some());

        save_token(&dir, "sk-ant-oat01-replacement-token-value-xxxxxxxx").unwrap();
        assert_eq!(
            load_token(&dir).as_deref(),
            Some("sk-ant-oat01-replacement-token-value-xxxxxxxx")
        );

        assert!(delete_token(&dir).unwrap());
        assert!(!delete_token(&dir).unwrap());
        assert!(!token_status(&dir).configured);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
