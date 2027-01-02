//! Tokenized secret handles (`{{secret:<name>}}`), origin binding, error codes, and automatic
//! [`SecretScrubber`] output redaction.
//!
//! Raw secret values are kept out of `.mcp.json`, SQLite history, logs, and LLM tool outputs by
//! detokenizing handles strictly at the outbound MCP boundary (see [`crate::mcp_secrets`]) and
//! scrubbing echoed secret material (including URL-encoded and Base64-encoded variants) before
//! responses return to the model.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::{Ordering, compiler_fence};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use horsie_core::AgentError;
use thiserror::Error;

/// Prefix of a tokenized secret handle (`{{secret:<name>}}`).
pub const SECRET_HANDLE_PREFIX: &str = "{{secret:";
/// Suffix of a tokenized secret handle (`{{secret:<name>}}`).
pub const SECRET_HANDLE_SUFFIX: &str = "}}";

/// Minimum secret byte length eligible for automatic output scrubbing (avoids false positives).
/// Values shorter than this are rejected when they are set, so every stored value is scrubbed.
pub const MIN_SCRUB_SECRET_BYTES: usize = 8;

/// Stable, secret-free failure codes surfaced in MCP status, the Settings page, and the
/// `horsie_secrets` tool. None of them carry secret material, command output, or stderr.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SecretErrorCode {
    /// The secret has no value or command yet.
    NotSet,
    /// The secret has no bound origin yet.
    HostUnset,
    /// The MCP server URL's origin differs from the secret's bound origin.
    HostMismatch,
    /// The destination is plain `http:` on a non-loopback host and the secret doesn't allow it.
    PlainHttpNotAllowed,
    /// Stdio env injection is not enabled for this secret.
    StdioNotAllowed,
    /// A handle appears in a config field that is never detokenized (`url`, `args`, `command`).
    UnsupportedField,
    /// The session runtime can't fill secrets (e.g. agy is its own MCP client).
    UnsupportedRuntime,
    /// The OS keyring could not be used.
    KeyringUnavailable,
    /// Reading or writing Horsie's own store failed.
    StoreError,
    CommandNotFound,
    CommandSpawnFailed,
    CommandTimeout,
    CommandExit(i32),
    CommandKilled,
    CommandOutputEmpty,
    /// Shorter than [`MIN_SCRUB_SECRET_BYTES`]: it couldn't be redacted from output.
    CommandOutputTooShort,
    CommandOutputTooLarge,
    CommandOutputInvalidUtf8,
    /// A command `env` reference points at a missing, unset, or non-value secret.
    CommandEnvRefInvalid,
    /// The resolved value can't be used as an HTTP header value (e.g. contains CR/LF).
    ValueInvalidHeader,
    /// The upstream MCP server rejected the credential with this HTTP status (401/403).
    Upstream(u16),
}

impl SecretErrorCode {
    /// Machine-readable code, e.g. `not_set`, `command_exit_2`, `upstream_401`.
    pub fn as_code(&self) -> String {
        match self {
            Self::NotSet => "not_set".into(),
            Self::HostUnset => "host_unset".into(),
            Self::HostMismatch => "host_mismatch".into(),
            Self::PlainHttpNotAllowed => "plain_http_not_allowed".into(),
            Self::StdioNotAllowed => "stdio_not_allowed".into(),
            Self::UnsupportedField => "secret_handle_unsupported_field".into(),
            Self::UnsupportedRuntime => "unsupported_runtime".into(),
            Self::KeyringUnavailable => "keyring_unavailable".into(),
            Self::StoreError => "store_error".into(),
            Self::CommandNotFound => "command_not_found".into(),
            Self::CommandSpawnFailed => "command_spawn_failed".into(),
            Self::CommandTimeout => "command_timeout".into(),
            Self::CommandExit(code) => format!("command_exit_{code}"),
            Self::CommandKilled => "command_killed".into(),
            Self::CommandOutputEmpty => "command_output_empty".into(),
            Self::CommandOutputTooShort => "command_output_too_short".into(),
            Self::CommandOutputTooLarge => "command_output_too_large".into(),
            Self::CommandOutputInvalidUtf8 => "command_output_invalid_utf8".into(),
            Self::CommandEnvRefInvalid => "command_env_ref_invalid".into(),
            Self::ValueInvalidHeader => "value_invalid_header".into(),
            Self::Upstream(status) => format!("upstream_{status}"),
        }
    }

    /// Parses a code produced by [`Self::as_code`].
    pub fn parse(code: &str) -> Option<Self> {
        Some(match code {
            "not_set" => Self::NotSet,
            "host_unset" => Self::HostUnset,
            "host_mismatch" => Self::HostMismatch,
            "plain_http_not_allowed" => Self::PlainHttpNotAllowed,
            "stdio_not_allowed" => Self::StdioNotAllowed,
            "secret_handle_unsupported_field" => Self::UnsupportedField,
            "unsupported_runtime" => Self::UnsupportedRuntime,
            "keyring_unavailable" => Self::KeyringUnavailable,
            "store_error" => Self::StoreError,
            "command_not_found" => Self::CommandNotFound,
            "command_spawn_failed" => Self::CommandSpawnFailed,
            "command_timeout" => Self::CommandTimeout,
            "command_killed" => Self::CommandKilled,
            "command_output_empty" => Self::CommandOutputEmpty,
            "command_output_too_short" => Self::CommandOutputTooShort,
            "command_output_too_large" => Self::CommandOutputTooLarge,
            "command_output_invalid_utf8" => Self::CommandOutputInvalidUtf8,
            "command_env_ref_invalid" => Self::CommandEnvRefInvalid,
            "value_invalid_header" => Self::ValueInvalidHeader,
            other => {
                if let Some(n) = other.strip_prefix("command_exit_") {
                    Self::CommandExit(n.parse().ok()?)
                } else if let Some(n) = other.strip_prefix("upstream_") {
                    Self::Upstream(n.parse().ok()?)
                } else {
                    return None;
                }
            }
        })
    }

    /// Short human-readable description (never contains secret material).
    pub fn describe(&self) -> String {
        match self {
            Self::NotSet => "not set".into(),
            Self::HostUnset => "has no bound origin yet".into(),
            Self::HostMismatch => "is bound to a different origin than this server".into(),
            Self::PlainHttpNotAllowed => "can't be sent over plain HTTP to this host".into(),
            Self::StdioNotAllowed => "is not allowed in stdio server env".into(),
            Self::UnsupportedField => {
                "handles are only supported in HTTP headers and stdio env".into()
            }
            Self::UnsupportedRuntime => "handles are unsupported in this runtime".into(),
            Self::KeyringUnavailable => "the OS keyring is unavailable".into(),
            Self::StoreError => "could not be read from the secret store".into(),
            Self::CommandNotFound => "command not found".into(),
            Self::CommandSpawnFailed => "command could not be started".into(),
            Self::CommandTimeout => "command timed out".into(),
            Self::CommandExit(code) => format!("command exited with status {code}"),
            Self::CommandKilled => "command was killed by a signal".into(),
            Self::CommandOutputEmpty => "command printed nothing".into(),
            Self::CommandOutputTooShort => {
                "command output is shorter than 8 characters (it couldn't be redacted)".into()
            }
            Self::CommandOutputTooLarge => "command output is too large".into(),
            Self::CommandOutputInvalidUtf8 => "command output is not valid UTF-8".into(),
            Self::CommandEnvRefInvalid => {
                "command env references a secret that is missing, unset, or not a value".into()
            }
            Self::ValueInvalidHeader => "value is not a valid HTTP header value".into(),
            Self::Upstream(status) => format!("was rejected by the server (HTTP {status})"),
        }
    }
}

impl fmt::Display for SecretErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_code())
    }
}

/// Errors produced by secret parsing, storage, or resolution.
///
/// None of these variants ever embed raw secret values, command output, or stderr.
#[derive(Debug, Error)]
pub enum SecretError {
    #[error("invalid secret name: {0}")]
    InvalidAlias(String),

    #[error("malformed secret handle: {0}")]
    MalformedHandle(String),

    #[error("invalid origin: {0}")]
    InvalidOrigin(String),

    #[error("invalid secret input: {0}")]
    Invalid(String),

    #[error("{0} not found")]
    NotFound(String),

    #[error("secret `{name}` {}", code.describe())]
    Resolve { name: String, code: SecretErrorCode },

    #[error("secret storage error: {0}")]
    Storage(#[from] AgentError),
}

impl SecretError {
    pub fn resolve(name: impl Into<String>, code: SecretErrorCode) -> Self {
        Self::Resolve {
            name: name.into(),
            code,
        }
    }

    /// The `(name, code)` pair for resolution failures.
    pub fn resolve_parts(&self) -> Option<(&str, &SecretErrorCode)> {
        match self {
            Self::Resolve { name, code } => Some((name.as_str(), code)),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// SecretValue (redacted Debug/Display + zeroize-on-Drop)
// ---------------------------------------------------------------------------

/// Wrapper for sensitive secret material that redacts `Debug`/`Display` and
/// zeroes its backing memory on `Drop`.
///
/// Intentionally does not implement `Serialize` to prevent accidental persistence
/// in JSON payloads, `.mcp.json`, or SQLite rows.
pub struct SecretValue {
    inner: String,
}

impl SecretValue {
    /// Creates a new `SecretValue` taking ownership of `value`.
    pub fn new(value: impl Into<String>) -> Self {
        Self {
            inner: value.into(),
        }
    }

    /// Exposes the underlying secret string slice.
    ///
    /// Callers should only invoke this at the outbound network/process boundary.
    pub fn expose(&self) -> &str {
        &self.inner
    }

    /// Returns the byte length of the secret value.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns `true` if the secret value is empty.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Appends a string slice to the underlying buffer (used internally during detokenization).
    fn push_str(&mut self, s: &str) {
        self.inner.push_str(s);
    }
}

impl Clone for SecretValue {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl PartialEq for SecretValue {
    fn eq(&self, other: &Self) -> bool {
        let a = self.inner.as_bytes();
        let b = other.inner.as_bytes();
        if a.len() != b.len() {
            return false;
        }
        let mut diff = 0u8;
        for (&x, &y) in a.iter().zip(b.iter()) {
            diff |= x ^ y;
        }
        diff == 0
    }
}

impl Eq for SecretValue {}

impl Drop for SecretValue {
    fn drop(&mut self) {
        // SAFETY: We overwrite every initialized byte of the backing Vec<u8>
        // with zeros (valid UTF-8) using volatile writes so the compiler cannot
        // elide the scrub before deallocation.
        unsafe {
            let bytes = self.inner.as_bytes_mut();
            for byte in bytes.iter_mut() {
                std::ptr::write_volatile(byte, 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
        self.inner.clear();
    }
}

// ---------------------------------------------------------------------------
// Handle & Name Validation + Template Detokenization
// ---------------------------------------------------------------------------

/// Returns `true` iff `alias` strictly matches `^[a-z][a-z0-9._-]{1,63}$`
/// (starts with lowercase ASCII letter, total length 2..=64, only `[a-z0-9._-]`).
pub fn is_valid_secret_alias(alias: &str) -> bool {
    let bytes = alias.as_bytes();
    if bytes.len() < 2 || bytes.len() > 64 {
        return false;
    }
    if !matches!(bytes[0], b'a'..=b'z') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
}

/// Extracts all unique valid `{{secret:<name>}}` handles from `text`,
/// preserving their order of first appearance.
pub fn extract_secret_handles(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    let mut rest = text;

    while let Some(start) = rest.find(SECRET_HANDLE_PREFIX) {
        let after_prefix = &rest[start + SECRET_HANDLE_PREFIX.len()..];
        let Some(end) = after_prefix.find(SECRET_HANDLE_SUFFIX) else {
            break;
        };
        let candidate = &after_prefix[..end];
        if is_valid_secret_alias(candidate) && seen.insert(candidate.to_string()) {
            result.push(candidate.to_string());
        }
        rest = &after_prefix[end + SECRET_HANDLE_SUFFIX.len()..];
    }

    result
}

/// Returns `Some(name)` if `value` is exactly one `{{secret:<name>}}` handle (no other text).
pub fn parse_exact_secret_handle(value: &str) -> Option<String> {
    let name = value
        .strip_prefix(SECRET_HANDLE_PREFIX)?
        .strip_suffix(SECRET_HANDLE_SUFFIX)?;
    is_valid_secret_alias(name).then(|| name.to_string())
}

/// Detokenizes all `{{secret:<name>}}` handles in `template` using `resolver_fn`.
///
/// Fails closed on any malformed handle, invalid name, or resolution error.
/// Intermediate output is stored in a [`SecretValue`] so partial secrets are zeroed
/// on error and never leaked in error messages.
pub fn detokenize_template<F>(template: &str, mut resolver_fn: F) -> Result<SecretValue, SecretError>
where
    F: FnMut(&str) -> Result<SecretValue, SecretError>,
{
    let mut out = SecretValue::new(String::with_capacity(template.len()));
    let mut rest = template;

    while let Some(start) = rest.find(SECRET_HANDLE_PREFIX) {
        out.push_str(&rest[..start]);
        let after_prefix = &rest[start + SECRET_HANDLE_PREFIX.len()..];
        let Some(end) = after_prefix.find(SECRET_HANDLE_SUFFIX) else {
            return Err(SecretError::MalformedHandle(
                "unclosed '{{secret:' handle".to_string(),
            ));
        };
        let alias = &after_prefix[..end];
        if !is_valid_secret_alias(alias) {
            return Err(SecretError::InvalidAlias(sanitize_alias_for_error(alias)));
        }
        let resolved = resolver_fn(alias)?;
        out.push_str(resolved.expose());
        rest = &after_prefix[end + SECRET_HANDLE_SUFFIX.len()..];
    }

    out.push_str(rest);
    Ok(out)
}

/// Async variant of [`detokenize_template`].
///
/// Fails closed on any malformed handle, invalid name, or resolution error without
/// leaking partial secrets.
pub async fn detokenize_template_async<F, Fut>(
    template: &str,
    mut resolver_fn: F,
) -> Result<SecretValue, SecretError>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<SecretValue, SecretError>>,
{
    let mut out = SecretValue::new(String::with_capacity(template.len()));
    let mut rest = template;

    while let Some(start) = rest.find(SECRET_HANDLE_PREFIX) {
        out.push_str(&rest[..start]);
        let after_prefix = &rest[start + SECRET_HANDLE_PREFIX.len()..];
        let Some(end) = after_prefix.find(SECRET_HANDLE_SUFFIX) else {
            return Err(SecretError::MalformedHandle(
                "unclosed '{{secret:' handle".to_string(),
            ));
        };
        let alias = &after_prefix[..end];
        if !is_valid_secret_alias(alias) {
            return Err(SecretError::InvalidAlias(sanitize_alias_for_error(alias)));
        }
        let resolved = resolver_fn(alias.to_string()).await?;
        out.push_str(resolved.expose());
        rest = &after_prefix[end + SECRET_HANDLE_SUFFIX.len()..];
    }

    out.push_str(rest);
    Ok(out)
}

fn sanitize_alias_for_error(alias: &str) -> String {
    const MAX_LEN: usize = 80;
    let truncated: String = alias.chars().take(MAX_LEN).collect();
    if alias.chars().count() > MAX_LEN {
        format!("{truncated}...")
    } else {
        truncated
    }
}

// ---------------------------------------------------------------------------
// Origin binding (scheme + host + port)
// ---------------------------------------------------------------------------

/// A normalized origin a secret is bound to: lowercase scheme, host, and explicit port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretOrigin {
    pub scheme: String,
    /// Lowercase host without brackets (IPv6 literals are bare, e.g. `::1`).
    pub host: String,
    pub port: u16,
}

impl SecretOrigin {
    /// Canonical string form, e.g. `https://api.example.com:443` or `http://[::1]:8080`.
    pub fn canonical(&self) -> String {
        if self.host.contains(':') {
            format!("{}://[{}]:{}", self.scheme, self.host, self.port)
        } else {
            format!("{}://{}:{}", self.scheme, self.host, self.port)
        }
    }

    /// `true` for `localhost` and loopback IP literals.
    pub fn is_loopback(&self) -> bool {
        if self.host == "localhost" || self.host.ends_with(".localhost") {
            return true;
        }
        self.host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    }

    pub fn is_plain_http(&self) -> bool {
        self.scheme == "http"
    }
}

impl fmt::Display for SecretOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical())
    }
}

/// Parses the origin of an `http://` / `https://` URL (or a bare origin such as
/// `https://api.example.com`). Rejects other schemes, userinfo (even empty, e.g.
/// `https://@host`), WHATWG schemeless-slash forms, whitespace, and control characters.
/// Path, query, and fragment are ignored.
pub fn parse_secret_origin(raw: &str) -> Result<SecretOrigin, SecretError> {
    let raw = raw.trim();
    if raw.is_empty() || raw.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return Err(SecretError::InvalidOrigin(
            "URL is empty or contains whitespace/control characters".to_string(),
        ));
    }
    // Require an explicit `http://` / `https://` prefix before parsing so schemeless-slash forms
    // like `https:@example.com` can't bypass the raw `@` check. Compare raw bytes so multi-byte
    // UTF-8 never panics on slicing.
    let after_scheme = if raw
        .as_bytes()
        .get(..8)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"https://"))
    {
        &raw[8..]
    } else if raw
        .as_bytes()
        .get(..7)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"http://"))
    {
        &raw[7..]
    } else {
        return Err(SecretError::InvalidOrigin(
            "URL must start with 'http://' or 'https://'".to_string(),
        ));
    };
    let authority_end = after_scheme.find(['/', '?', '#']).unwrap_or(after_scheme.len());
    if after_scheme[..authority_end].contains('@') {
        return Err(SecretError::InvalidOrigin(
            "URL must not contain userinfo".to_string(),
        ));
    }

    let parsed = reqwest::Url::parse(raw)
        .map_err(|_| SecretError::InvalidOrigin("invalid URL".to_string()))?;
    let scheme = parsed.scheme().to_string();
    if scheme != "http" && scheme != "https" {
        return Err(SecretError::InvalidOrigin(format!(
            "unsupported scheme '{scheme}'"
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SecretError::InvalidOrigin(
            "URL must not contain userinfo".to_string(),
        ));
    }
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| SecretError::InvalidOrigin("URL has no port".to_string()))?;
    let raw_host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| SecretError::InvalidOrigin("URL has no host".to_string()))?;
    let host = if let Some(v6) = raw_host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        v6.parse::<std::net::Ipv6Addr>()
            .map_err(|_| SecretError::InvalidOrigin("invalid IPv6 host".to_string()))?
            .to_string()
    } else if let Ok(v4) = raw_host.parse::<std::net::Ipv4Addr>() {
        v4.to_string()
    } else {
        let lowered = raw_host.to_ascii_lowercase();
        let trimmed = lowered.strip_suffix('.').unwrap_or(&lowered).to_string();
        validate_hostname_labels(&trimmed)?;
        trimmed
    };
    Ok(SecretOrigin { scheme, host, port })
}

fn validate_hostname_labels(host: &str) -> Result<(), SecretError> {
    if host.is_empty() || host.starts_with('.') || host.contains("..") {
        return Err(SecretError::InvalidOrigin("malformed hostname".to_string()));
    }
    for label in host.split('.') {
        if label.is_empty()
            || !label
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
        {
            return Err(SecretError::InvalidOrigin(
                "invalid characters in hostname".to_string(),
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Automatic Output Scrubbing (SecretScrubber)
// ---------------------------------------------------------------------------

struct ScrubNeedle {
    needle: SecretValue,
    alias: String,
}

#[derive(Default)]
struct ScrubberState {
    /// Active `(alias, SecretValue)` entries.
    entries: HashMap<String, SecretValue>,
    /// Precomputed needles sorted by descending byte length (longest-match-first).
    needles: Vec<ScrubNeedle>,
}

/// Automatically scrubs active secret values (and their URL-encoded / Base64-encoded
/// variants) from tool outputs, error strings, and JSON payloads, replacing matches
/// with `[REDACTED:<alias>]`.
///
/// Thread-safe via internal `RwLock` so a single `Arc<SecretScrubber>` can be shared
/// across concurrent tool/MCP calls within a session.
#[derive(Default)]
pub struct SecretScrubber {
    state: StdRwLock<ScrubberState>,
}

impl fmt::Debug for SecretScrubber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.state.read().map(|s| s.entries.len()).unwrap_or(0);
        f.debug_struct("SecretScrubber")
            .field("active_secrets", &count)
            .finish()
    }
}

impl SecretScrubber {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an active `(alias, value)` secret for scrubbing.
    ///
    /// Values shorter than [`MIN_SCRUB_SECRET_BYTES`] (8 bytes) are ignored to prevent
    /// false-positive redactions of common words or short numbers.
    pub fn register(&self, alias: impl Into<String>, value: &SecretValue) {
        if value.len() < MIN_SCRUB_SECRET_BYTES {
            return;
        }
        let alias = alias.into();
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        guard.entries.insert(alias, value.clone());
        rebuild_needles(&mut guard);
    }

    /// Removes a previously registered secret alias and rebuilds needles.
    pub fn unregister(&self, alias: &str) {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        if guard.entries.remove(alias).is_some() {
            rebuild_needles(&mut guard);
        }
    }

    /// Clears all tracked secrets and needles (zeroizing all material on drop).
    pub fn clear(&self) {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        guard.entries.clear();
        guard.needles.clear();
    }

    /// Returns the number of currently tracked secrets.
    pub fn len(&self) -> usize {
        self.state.read().unwrap_or_else(|e| e.into_inner()).entries.len()
    }

    /// Returns `true` if no secrets are currently tracked.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Scrubs all tracked secret needles from `input`, replacing matches with
    /// `[REDACTED:<alias>]` using deterministic longest-match-first semantics.
    pub fn scrub_str(&self, input: &str) -> String {
        if input.is_empty() {
            return String::new();
        }
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        if guard.needles.is_empty() {
            return input.to_string();
        }

        let mut claimed = vec![false; input.len()];
        let mut replacements: Vec<(usize, usize, &str)> = Vec::new();

        for item in &guard.needles {
            let needle = item.needle.expose();
            if needle.len() > input.len() {
                continue;
            }
            for (start, matched) in input.match_indices(needle) {
                let end = start + matched.len();
                if !claimed[start..end].iter().any(|&c| c) {
                    for slot in &mut claimed[start..end] {
                        *slot = true;
                    }
                    replacements.push((start, end, item.alias.as_str()));
                }
            }
        }

        if replacements.is_empty() {
            return input.to_string();
        }

        replacements.sort_unstable_by_key(|&(start, _, _)| start);

        let mut out = String::with_capacity(input.len());
        let mut cursor = 0usize;
        for (start, end, alias) in replacements {
            if cursor < start {
                out.push_str(&input[cursor..start]);
            }
            out.push_str("[REDACTED:");
            out.push_str(alias);
            out.push(']');
            cursor = end;
        }
        if cursor < input.len() {
            out.push_str(&input[cursor..]);
        }
        out
    }

    /// Recursively scrubs all string values (and object keys) inside a `serde_json::Value`.
    pub fn scrub_json_value(&self, val: &mut serde_json::Value) {
        match val {
            serde_json::Value::String(s) => {
                let scrubbed = self.scrub_str(s);
                if scrubbed != *s {
                    *s = scrubbed;
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    self.scrub_json_value(item);
                }
            }
            serde_json::Value::Object(map) => {
                let keys_need_scrub = map.keys().any(|k| self.scrub_str(k) != *k);
                if keys_need_scrub {
                    let old_map = std::mem::take(map);
                    for (k, mut v) in old_map {
                        let new_k = self.scrub_str(&k);
                        self.scrub_json_value(&mut v);
                        map.insert(new_k, v);
                    }
                } else {
                    for v in map.values_mut() {
                        self.scrub_json_value(v);
                    }
                }
            }
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            }
        }
    }
}

fn rebuild_needles(state: &mut ScrubberState) {
    let mut needles = Vec::new();

    for (alias, secret) in &state.entries {
        let raw = secret.expose();
        if raw.len() < MIN_SCRUB_SECRET_BYTES {
            continue;
        }

        let mut seen_for_alias = HashSet::new();
        let mut push_variant = |variant: String| {
            if variant.len() >= MIN_SCRUB_SECRET_BYTES && seen_for_alias.insert(variant.clone()) {
                needles.push(ScrubNeedle {
                    needle: SecretValue::new(variant),
                    alias: alias.clone(),
                });
            }
        };

        // 1. Raw plaintext
        push_variant(raw.to_string());

        // 2. URL-encoded (%XX uppercase and %xx lowercase, plus form '+' for space)
        let url_upper = percent_encode_rfc3986(raw.as_bytes(), true, false);
        let url_lower = percent_encode_rfc3986(raw.as_bytes(), false, false);
        push_variant(url_upper);
        push_variant(url_lower);
        if raw.contains(' ') {
            push_variant(percent_encode_rfc3986(raw.as_bytes(), true, true));
            push_variant(percent_encode_rfc3986(raw.as_bytes(), false, true));
        }

        // 3. Standard Base64 (padded and unpadded)
        push_variant(STANDARD.encode(raw.as_bytes()));
        push_variant(STANDARD_NO_PAD.encode(raw.as_bytes()));

        // 4. URL-safe Base64 (padded and unpadded)
        push_variant(URL_SAFE.encode(raw.as_bytes()));
        push_variant(URL_SAFE_NO_PAD.encode(raw.as_bytes()));
    }

    // Longest-match-first, with deterministic tie-breaking.
    needles.sort_by(|a, b| {
        b.needle
            .len()
            .cmp(&a.needle.len())
            .then_with(|| a.alias.cmp(&b.alias))
            .then_with(|| a.needle.expose().cmp(b.needle.expose()))
    });

    state.needles = needles;
}

fn percent_encode_rfc3986(bytes: &[u8], uppercase: bool, space_as_plus: bool) -> String {
    const UPPER: &[u8; 16] = b"0123456789ABCDEF";
    const LOWER: &[u8; 16] = b"0123456789abcdef";
    let hex = if uppercase { UPPER } else { LOWER };

    let mut out = String::with_capacity(bytes.len() * 3);
    for &b in bytes {
        let is_unreserved = matches!(
            b,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~'
        );
        if is_unreserved {
            out.push(b as char);
        } else if space_as_plus && b == b' ' {
            out.push('+');
        } else {
            out.push('%');
            out.push(hex[(b >> 4) as usize] as char);
            out.push(hex[(b & 0x0f) as usize] as char);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_validation_edge_cases() {
        assert!(is_valid_secret_alias("ab"));
        assert!(is_valid_secret_alias("a0"));
        assert!(is_valid_secret_alias("github.pat_prod-1"));
        assert!(is_valid_secret_alias(&format!("a{}", "b".repeat(63))));

        for bad in [
            "",
            "a",
            "Abc",
            "apiKey",
            "0abc",
            "_abc",
            "-abc",
            ".abc",
            "../etc/passwd",
            "foo/bar",
            "foo\\bar",
            "foo{bar}",
            "foo}bar",
            "foo bar",
            "foo\nbar",
        ] {
            assert!(!is_valid_secret_alias(bad), "{bad:?} must be rejected");
        }
        assert!(!is_valid_secret_alias(&format!("a{}", "b".repeat(64))));
    }

    #[test]
    fn extract_handles_returns_unique_in_order() {
        let text = "Authorization: Bearer {{secret:api_key}} and {{secret:db.pass}} again {{secret:api_key}} invalid {{secret:BAD}}";
        assert_eq!(
            extract_secret_handles(text),
            vec!["api_key".to_string(), "db.pass".to_string()]
        );
    }

    #[test]
    fn exact_handle_parsing() {
        assert_eq!(parse_exact_secret_handle("{{secret:op.token}}").as_deref(), Some("op.token"));
        assert_eq!(parse_exact_secret_handle("x{{secret:op.token}}"), None);
        assert_eq!(parse_exact_secret_handle("{{secret:op.token}} "), None);
        assert_eq!(parse_exact_secret_handle("{{secret:BAD}}"), None);
        assert_eq!(parse_exact_secret_handle("literal"), None);
    }

    #[test]
    fn detokenize_template_replaces_handles_and_fails_closed() {
        let resolved = detokenize_template(
            "Bearer {{secret:api_key}} / {{secret:org-token}}",
            |alias| match alias {
                "api_key" => Ok(SecretValue::new("tok_11111111")),
                "org-token" => Ok(SecretValue::new("org_22222222")),
                other => Err(SecretError::resolve(other, SecretErrorCode::NotSet)),
            },
        )
        .expect("detokenization should succeed");
        assert_eq!(resolved.expose(), "Bearer tok_11111111 / org_22222222");

        let err = detokenize_template("Bearer {{secret:api_key", |_| {
            Ok(SecretValue::new("should_not_appear"))
        })
        .unwrap_err();
        assert!(matches!(err, SecretError::MalformedHandle(_)));
        assert!(!err.to_string().contains("should_not_appear"));

        let err = detokenize_template("{{secret:api_key}} {{secret:BAD_ALIAS}}", |_| {
            Ok(SecretValue::new("super_secret_first_value"))
        })
        .unwrap_err();
        assert!(matches!(err, SecretError::InvalidAlias(_)));
        assert!(!err.to_string().contains("super_secret_first_value"));

        let err = detokenize_template("{{secret:api_key}} {{secret:missing_key}}", |alias| {
            if alias == "api_key" {
                Ok(SecretValue::new("super_secret_first_value"))
            } else {
                Err(SecretError::resolve(alias, SecretErrorCode::NotSet))
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "secret `missing_key` not set");
        assert!(!err.to_string().contains("super_secret_first_value"));
    }

    #[test]
    fn secret_value_debug_and_display_never_leak() {
        let raw = "ghp_verySecretTokenValue987654321";
        let secret = SecretValue::new(raw);
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(format!("{secret}"), "[REDACTED]");
        assert_eq!(secret.expose(), raw);
    }

    #[test]
    fn error_codes_round_trip() {
        for code in [
            SecretErrorCode::NotSet,
            SecretErrorCode::HostUnset,
            SecretErrorCode::HostMismatch,
            SecretErrorCode::PlainHttpNotAllowed,
            SecretErrorCode::StdioNotAllowed,
            SecretErrorCode::UnsupportedField,
            SecretErrorCode::UnsupportedRuntime,
            SecretErrorCode::KeyringUnavailable,
            SecretErrorCode::StoreError,
            SecretErrorCode::CommandNotFound,
            SecretErrorCode::CommandSpawnFailed,
            SecretErrorCode::CommandTimeout,
            SecretErrorCode::CommandExit(3),
            SecretErrorCode::CommandKilled,
            SecretErrorCode::CommandOutputEmpty,
            SecretErrorCode::CommandOutputTooShort,
            SecretErrorCode::CommandOutputTooLarge,
            SecretErrorCode::CommandOutputInvalidUtf8,
            SecretErrorCode::CommandEnvRefInvalid,
            SecretErrorCode::ValueInvalidHeader,
            SecretErrorCode::Upstream(401),
        ] {
            assert_eq!(SecretErrorCode::parse(&code.as_code()), Some(code));
        }
        assert_eq!(SecretErrorCode::parse("nope"), None);
    }

    #[test]
    fn origin_parsing_binds_scheme_host_and_port() {
        let o = parse_secret_origin("HTTPS://API.Example.COM/v1/mcp?x=1").unwrap();
        assert_eq!(o.canonical(), "https://api.example.com:443");
        assert!(!o.is_loopback());
        let o = parse_secret_origin("http://localhost:8080/mcp").unwrap();
        assert_eq!(o.canonical(), "http://localhost:8080");
        assert!(o.is_loopback() && o.is_plain_http());
        let o = parse_secret_origin("http://[::1]:9000").unwrap();
        assert_eq!(o.canonical(), "http://[::1]:9000");
        assert!(o.is_loopback());
        let o = parse_secret_origin("https://broker.lan.tthh.ca").unwrap();
        assert_eq!(o.canonical(), "https://broker.lan.tthh.ca:443");
        // Different port => different origin.
        assert_ne!(
            parse_secret_origin("https://api.example.com:8443").unwrap(),
            parse_secret_origin("https://api.example.com").unwrap()
        );

        for bad in [
            "",
            "ftp://example.com",
            "https:@example.com",
            "HTTPS:@example.com/v1",
            "http:example.com",
            "https://user:pw@example.com",
            "https://@example.com",
            "https://exa mple.com",
            "example.com",
            "a🚀://example.com",
        ] {
            assert!(parse_secret_origin(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn scrubber_redacts_raw_url_encoded_and_base64_variants() {
        let scrubber = SecretScrubber::new();
        let raw = "sk_live+a/b=c?d e";
        scrubber.register("stripe_key", &SecretValue::new(raw));

        let url_upper = percent_encode_rfc3986(raw.as_bytes(), true, false);
        let url_lower = percent_encode_rfc3986(raw.as_bytes(), false, false);
        let b64_std = STANDARD.encode(raw.as_bytes());
        let b64_std_nopad = STANDARD_NO_PAD.encode(raw.as_bytes());
        let b64_url = URL_SAFE.encode(raw.as_bytes());
        let b64_url_nopad = URL_SAFE_NO_PAD.encode(raw.as_bytes());

        let input = format!(
            "raw={raw} | u1={url_upper} | u2={url_lower} | b1={b64_std} | b2={b64_std_nopad} | b3={b64_url} | b4={b64_url_nopad}"
        );
        assert_eq!(
            scrubber.scrub_str(&input),
            "raw=[REDACTED:stripe_key] | u1=[REDACTED:stripe_key] | u2=[REDACTED:stripe_key] | b1=[REDACTED:stripe_key] | b2=[REDACTED:stripe_key] | b3=[REDACTED:stripe_key] | b4=[REDACTED:stripe_key]"
        );
    }

    #[test]
    fn scrubber_ignores_short_secrets_and_prefers_longest_match() {
        let scrubber = SecretScrubber::new();
        scrubber.register("short_key", &SecretValue::new("1234567"));
        assert!(scrubber.is_empty());
        assert_eq!(scrubber.scrub_str("value=1234567"), "value=1234567");

        scrubber.register("base_tok", &SecretValue::new("secret_token"));
        scrubber.register("full_tok", &SecretValue::new("secret_token_extended"));
        assert_eq!(
            scrubber.scrub_str("a=secret_token_extended b=secret_token"),
            "a=[REDACTED:full_tok] b=[REDACTED:base_tok]"
        );
    }

    #[test]
    fn scrubber_scrubs_nested_json_values_and_keys() {
        let scrubber = SecretScrubber::new();
        let secret = "ghp_nestedJsonSecret9988";
        scrubber.register("gh_token", &SecretValue::new(secret));
        let b64 = STANDARD.encode(secret.as_bytes());

        let mut payload = serde_json::json!({
            "ok": true,
            "count": 42,
            "nested": {
                "header": format!("Bearer {secret}"),
                "items": [b64, "safe-text"],
                secret: "key-was-secret"
            }
        });
        scrubber.scrub_json_value(&mut payload);

        assert_eq!(payload["ok"], serde_json::json!(true));
        assert_eq!(payload["count"], serde_json::json!(42));
        assert_eq!(payload["nested"]["header"], "Bearer [REDACTED:gh_token]");
        assert_eq!(payload["nested"]["items"][0], "[REDACTED:gh_token]");
        assert_eq!(payload["nested"]["items"][1], "safe-text");
        assert_eq!(payload["nested"]["[REDACTED:gh_token]"], "key-was-secret");
        assert!(payload["nested"].get(secret).is_none());
    }
}
