//! Tokenized secret handles (`{{secret:<alias>}}`), policy evaluation, pluggable
//! [`SecretResolver`] backends, and automatic [`SecretScrubber`] output redaction.
//!
//! Raw secret values are kept out of `.mcp.json`, SQLite history, logs, and LLM tool
//! outputs by detokenizing handles strictly at the outbound boundary and scrubbing
//! echoed secret material (including URL-encoded and Base64-encoded variants) before
//! responses return to the model.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::str::FromStr;
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::{Ordering, compiler_fence};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use horsie_core::AgentError;
use tokio::sync::RwLock as TokioRwLock;

use crate::session_store::{SessionStore, write_tx};

/// Prefix of a tokenized secret handle (`{{secret:<alias>}}`).
pub const SECRET_HANDLE_PREFIX: &str = "{{secret:";
/// Suffix of a tokenized secret handle (`{{secret:<alias>}}`).
pub const SECRET_HANDLE_SUFFIX: &str = "}}";

/// Minimum secret byte length eligible for automatic output scrubbing (avoids false positives).
pub const MIN_SCRUB_SECRET_BYTES: usize = 8;

/// Minimum clamped TTL (seconds) for cached broker responses.
pub const MIN_BROKER_TTL_SECS: u64 = 1;
/// Maximum clamped TTL (seconds) for cached broker responses.
pub const MAX_BROKER_TTL_SECS: u64 = 3600;
/// Default HTTP request timeout (seconds) for [`HttpBrokerResolver`].
pub const DEFAULT_BROKER_TIMEOUT_SECS: u64 = 10;

/// Environment variable specifying the secret broker base URL.
pub const BROKER_URL_ENV: &str = "HORSIE_SECRET_BROKER_URL";
/// Legacy environment variable fallback for the secret broker base URL.
pub const LEGACY_BROKER_URL_ENV: &str = "TI_SECRET_BROKER_URL";
/// Environment variable specifying the secret broker service bearer token.
pub const BROKER_TOKEN_ENV: &str = "HORSIE_SECRET_BROKER_TOKEN";
/// Legacy environment variable fallback for the secret broker service bearer token.
pub const LEGACY_BROKER_TOKEN_ENV: &str = "TI_SECRET_BROKER_TOKEN";

/// Errors produced by secret parsing, policy evaluation, storage, or resolution.
///
/// None of these variants ever embed raw secret values.
#[derive(Debug, Error)]
pub enum SecretError {
    #[error("invalid secret alias: {0}")]
    InvalidAlias(String),

    #[error("malformed secret handle: {0}")]
    MalformedHandle(String),

    #[error("invalid host or host pattern: {0}")]
    InvalidHost(String),

    #[error("invalid secret policy: {0}")]
    InvalidPolicy(String),

    #[error("secret '{0}' not found")]
    NotFound(String),

    #[error("access to secret '{alias}' denied: {reason}")]
    AccessDenied { alias: String, reason: String },

    #[error("secret broker rejected request for '{alias}' with HTTP status {status}")]
    BrokerRejected { alias: String, status: u16 },

    #[error("secret broker error: {0}")]
    BrokerError(String),

    #[error("invalid broker configuration: {0}")]
    InvalidConfig(String),

    #[error("secret storage error: {0}")]
    Storage(#[from] AgentError),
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
// Handle & Alias Validation + Template Detokenization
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

/// Extracts all unique valid `{{secret:<alias>}}` handles from `text`,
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

/// Detokenizes all `{{secret:<alias>}}` handles in `template` using `resolver_fn`.
///
/// Fails closed on any malformed handle, invalid alias, or resolution error.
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

/// Async variant of [`detokenize_template`] for use with async [`SecretResolver`] backends.
///
/// Fails closed on any malformed handle, invalid alias, or resolution error without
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
// Secret Policies & ACL / Host Evaluator
// ---------------------------------------------------------------------------

/// Backing resolution source for a secret policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SecretBackend {
    /// External HTTP secret broker (`POST /v1/resolve`).
    #[default]
    Broker,
    /// Local / standalone secret store.
    Local,
}

impl SecretBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Broker => "broker",
            Self::Local => "local",
        }
    }
}

impl FromStr for SecretBackend {
    type Err = SecretError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "broker" => Ok(Self::Broker),
            "local" => Ok(Self::Local),
            other => Err(SecretError::InvalidPolicy(format!(
                "unknown secret backend '{other}'"
            ))),
        }
    }
}

/// Metadata & access-control policy for a single secret alias stored in `secret_policies`.
///
/// Contains NO raw secret material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretPolicy {
    pub alias: String,
    pub description: String,
    /// Explicit list of permitted `space_id`s. Empty means admin/Ti-only (NEVER default-open).
    pub allowed_spaces: Vec<String>,
    /// Allowed exact hosts (`api.example.com`) or wildcard suffixes (`*.example.com`).
    pub allowed_hosts: Vec<String>,
    /// Explicit opt-in allowing injection into stdio subprocess environments (default `false`).
    pub allow_stdio_env: bool,
    pub backend: SecretBackend,
    pub created_at: String,
    pub updated_at: String,
}

/// Input payload for creating or updating a [`SecretPolicy`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretPolicyUpsert {
    pub alias: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub allowed_spaces: Vec<String>,
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    #[serde(default)]
    pub allow_stdio_env: bool,
    #[serde(default)]
    pub backend: SecretBackend,
}

/// Target destination where a resolved secret is about to be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretDestination<'a> {
    /// Outbound HTTP/HTTPS URL (e.g. an HTTP MCP server endpoint).
    HttpUrl(&'a str),
    /// Already-extracted HTTP host (still normalized and validated).
    HttpHost(&'a str),
    /// Environment variable passed to a stdio subprocess.
    StdioEnv,
}

/// Access request evaluated against a [`SecretPolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretAccessRequest<'a> {
    pub space_id: &'a str,
    /// Explicitly marks built-in Horsie root bot / admin callers. Defaults to `false`.
    /// Note: admin callers still obey `allowed_hosts` and `allow_stdio_env` guards.
    pub is_admin: bool,
    pub destination: SecretDestination<'a>,
}

/// Result of a successful [`evaluate_secret_policy`] check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvaluatedSecretAccess {
    /// Canonical lowercase destination host for HTTP destinations, or `None` for stdio env.
    pub normalized_host: Option<String>,
}

/// Validates and normalizes an `allowed_hosts` pattern (`api.example.com` or `*.example.com`).
pub fn validate_host_pattern(pattern: &str) -> Result<String, SecretError> {
    if pattern.is_empty() {
        return Err(SecretError::InvalidHost("empty host pattern".to_string()));
    }
    if pattern.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return Err(SecretError::InvalidHost(
            "host pattern contains whitespace or control characters".to_string(),
        ));
    }
    if pattern.contains('@')
        || pattern.contains('/')
        || pattern.contains('\\')
        || pattern.contains('?')
        || pattern.contains('#')
        || pattern.contains(':')
    {
        return Err(SecretError::InvalidHost(format!(
            "host pattern '{pattern}' contains disallowed characters"
        )));
    }

    let lowered = pattern.to_ascii_lowercase();
    let trimmed = lowered.strip_suffix('.').unwrap_or(&lowered);
    if trimmed.is_empty() {
        return Err(SecretError::InvalidHost("empty host pattern".to_string()));
    }

    if let Some(suffix) = trimmed.strip_prefix("*.") {
        if suffix.is_empty() || suffix.contains('*') {
            return Err(SecretError::InvalidHost(format!(
                "invalid wildcard host pattern '{pattern}'"
            )));
        }
        validate_hostname_labels(suffix, pattern)?;
        Ok(format!("*.{suffix}"))
    } else {
        if trimmed.contains('*') {
            return Err(SecretError::InvalidHost(format!(
                "wildcard must use '*.<domain>' syntax in '{pattern}'"
            )));
        }
        validate_hostname_labels(trimmed, pattern)?;
        Ok(trimmed.to_string())
    }
}

/// Extracts and normalizes the lowercase host from an HTTP/HTTPS URL.
///
/// Rejects non-HTTP(S) schemes, userinfo (`user:pass@host` or `@host`),
/// whitespace, and control characters. Strips port, IPv6 brackets, and trailing FQDN dot.
pub fn normalize_http_url_host(raw_url: &str) -> Result<String, SecretError> {
    if raw_url.is_empty()
        || raw_url
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(SecretError::InvalidHost(
            "URL is empty or contains whitespace/control characters".to_string(),
        ));
    }

    // Require explicit `http://` or `https://` prefix (case-insensitive) before parsing so
    // WHATWG schemeless-slash forms like `https:@example.com` cannot bypass the raw `@` check.
    // Compare on raw bytes so multi-byte UTF-8 characters before byte 7/8 never panic on slicing.
    let after_scheme = if raw_url
        .as_bytes()
        .get(..8)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"https://"))
    {
        &raw_url[8..]
    } else if raw_url
        .as_bytes()
        .get(..7)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"http://"))
    {
        &raw_url[7..]
    } else {
        return Err(SecretError::InvalidHost(
            "URL must start with 'http://' or 'https://'".to_string(),
        ));
    };

    // Explicitly check raw authority for '@' so even empty userinfo like `https://@example.com` is rejected.
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.contains('@') {
        return Err(SecretError::InvalidHost(
            "URL must not contain userinfo".to_string(),
        ));
    }

    let parsed = reqwest::Url::parse(raw_url)
        .map_err(|_| SecretError::InvalidHost("invalid destination URL".to_string()))?;

    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(SecretError::InvalidHost(format!(
                "unsupported destination URL scheme '{other}'"
            )));
        }
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SecretError::InvalidHost(
            "URL must not contain userinfo".to_string(),
        ));
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| SecretError::InvalidHost("URL has no host".to_string()))?;

    normalize_host_str_inner(host)
}

/// Normalizes a raw destination host (optionally with `:port` or IPv6 `[...]` brackets)
/// into a lowercase host without port, brackets, or trailing FQDN dot.
///
/// Rejects userinfo (`@`), paths (`/`), whitespace, control characters, and invalid ports.
pub fn normalize_destination_host(raw_host: &str) -> Result<String, SecretError> {
    if raw_host.is_empty()
        || raw_host
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(SecretError::InvalidHost(
            "host is empty or contains whitespace/control characters".to_string(),
        ));
    }
    if raw_host.contains('@')
        || raw_host.contains('/')
        || raw_host.contains('\\')
        || raw_host.contains('?')
        || raw_host.contains('#')
    {
        return Err(SecretError::InvalidHost(
            "host contains disallowed URL/userinfo characters".to_string(),
        ));
    }

    let host_without_port = if let Some(rest) = raw_host.strip_prefix('[') {
        let close = rest
            .find(']')
            .ok_or_else(|| SecretError::InvalidHost("unclosed IPv6 bracket".to_string()))?;
        let ipv6 = &rest[..close];
        ipv6.parse::<std::net::Ipv6Addr>().map_err(|_| {
            SecretError::InvalidHost("bracketed host must be a valid IPv6 address".to_string())
        })?;
        let after = &rest[close + 1..];
        if !after.is_empty() {
            let port_str = after.strip_prefix(':').ok_or_else(|| {
                SecretError::InvalidHost("unexpected characters after IPv6 bracket".to_string())
            })?;
            validate_port(port_str)?;
        }
        ipv6
    } else if let Some((host_part, port_part)) = raw_host.split_once(':') {
        if port_part.contains(':') {
            return Err(SecretError::InvalidHost(
                "IPv6 hosts must be enclosed in brackets".to_string(),
            ));
        }
        validate_port(port_part)?;
        host_part
    } else {
        raw_host
    };

    normalize_host_str_inner(host_without_port)
}

fn validate_port(port_str: &str) -> Result<(), SecretError> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SecretError::InvalidHost("invalid port".to_string()));
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| SecretError::InvalidHost("port out of range".to_string()))?;
    if port == 0 {
        return Err(SecretError::InvalidHost("port must be non-zero".to_string()));
    }
    Ok(())
}

fn normalize_host_str_inner(raw: &str) -> Result<String, SecretError> {
    let unbracketed = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw);

    let lowered = unbracketed.to_ascii_lowercase();
    let trimmed = lowered.strip_suffix('.').unwrap_or(&lowered);

    if trimmed.is_empty() {
        return Err(SecretError::InvalidHost("empty host".to_string()));
    }

    // Allow IPv6 literals (validated via std::net::Ipv6Addr)
    if trimmed.contains(':') {
        trimmed
            .parse::<std::net::Ipv6Addr>()
            .map_err(|_| SecretError::InvalidHost("invalid IPv6 host".to_string()))?;
        return Ok(trimmed.to_string());
    }

    validate_hostname_labels(trimmed, raw)?;
    Ok(trimmed.to_string())
}

fn validate_hostname_labels(host: &str, original: &str) -> Result<(), SecretError> {
    if host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return Err(SecretError::InvalidHost(format!(
            "malformed hostname '{original}'"
        )));
    }
    for label in host.split('.') {
        if label.is_empty()
            || !label
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
        {
            return Err(SecretError::InvalidHost(format!(
                "invalid characters in hostname '{original}'"
            )));
        }
    }
    Ok(())
}

fn host_matches_pattern(normalized_host: &str, normalized_pattern: &str) -> bool {
    if let Some(suffix) = normalized_pattern.strip_prefix("*.") {
        // Strict subdomain boundary:
        // - `api.example.com` matches `*.example.com`
        // - `a.b.example.com` matches `*.example.com`
        // - `example.com` MUST NOT match `*.example.com`
        // - `evil-example.com` MUST NOT match `*.example.com`
        normalized_host.len() > suffix.len() + 1
            && normalized_host.ends_with(suffix)
            && normalized_host.as_bytes()[normalized_host.len() - suffix.len() - 1] == b'.'
    } else {
        normalized_host == normalized_pattern
    }
}

/// Evaluates whether `request` is authorized to use `policy`.
///
/// Enforces:
/// 1. Space ACL: `request.space_id` must be in `policy.allowed_spaces`, unless `request.is_admin` is `true`.
///    Empty `allowed_spaces` is admin/Ti-only and NEVER default-open.
/// 2. Destination guard (always enforced, even for admins):
///    - For HTTP URL/host: host is normalized and must match `policy.allowed_hosts` (exact or strict `*.domain`).
///    - For stdio env: `policy.allow_stdio_env` must be `true`.
pub fn evaluate_secret_policy(
    policy: &SecretPolicy,
    request: &SecretAccessRequest<'_>,
) -> Result<EvaluatedSecretAccess, SecretError> {
    if !is_valid_secret_alias(&policy.alias) {
        return Err(SecretError::InvalidAlias(policy.alias.clone()));
    }

    // 1. Space ACL check (fail closed)
    let space_allowed = request.is_admin
        || (!request.space_id.is_empty()
            && policy.allowed_spaces.iter().any(|s| s == request.space_id));
    if !space_allowed {
        return Err(SecretError::AccessDenied {
            alias: policy.alias.clone(),
            reason: format!("space '{}' is not allowed", request.space_id),
        });
    }

    // 2. Destination check (fail closed)
    match request.destination {
        SecretDestination::StdioEnv => {
            if !policy.allow_stdio_env {
                return Err(SecretError::AccessDenied {
                    alias: policy.alias.clone(),
                    reason: "stdio environment injection is disabled for this secret".to_string(),
                });
            }
            Ok(EvaluatedSecretAccess {
                normalized_host: None,
            })
        }
        SecretDestination::HttpUrl(url) => {
            let host = normalize_http_url_host(url)?;
            ensure_host_allowed(policy, &host)?;
            Ok(EvaluatedSecretAccess {
                normalized_host: Some(host),
            })
        }
        SecretDestination::HttpHost(raw_host) => {
            let host = normalize_destination_host(raw_host)?;
            ensure_host_allowed(policy, &host)?;
            Ok(EvaluatedSecretAccess {
                normalized_host: Some(host),
            })
        }
    }
}

fn ensure_host_allowed(policy: &SecretPolicy, normalized_host: &str) -> Result<(), SecretError> {
    if policy.allowed_hosts.is_empty() {
        return Err(SecretError::AccessDenied {
            alias: policy.alias.clone(),
            reason: format!("destination host '{normalized_host}' is not allowlisted"),
        });
    }

    for raw_pattern in &policy.allowed_hosts {
        let Ok(pattern) = validate_host_pattern(raw_pattern) else {
            // Invalid stored pattern fails closed and never matches.
            continue;
        };
        if host_matches_pattern(normalized_host, &pattern) {
            return Ok(());
        }
    }

    Err(SecretError::AccessDenied {
        alias: policy.alias.clone(),
        reason: format!("destination host '{normalized_host}' is not allowlisted"),
    })
}

// ---------------------------------------------------------------------------
// SQLite CRUD on SessionStore (`secret_policies`)
// ---------------------------------------------------------------------------

fn secret_policy_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SecretPolicy> {
    let allowed_spaces_json: String = row.get(2)?;
    let allowed_hosts_json: String = row.get(3)?;
    let allow_stdio_env_int: i64 = row.get(4)?;
    let backend_str: String = row.get(5)?;

    let allowed_spaces: Vec<String> = serde_json::from_str(&allowed_spaces_json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let allowed_hosts: Vec<String> = serde_json::from_str(&allowed_hosts_json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let backend = SecretBackend::from_str(&backend_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(e))
    })?;

    Ok(SecretPolicy {
        alias: row.get(0)?,
        description: row.get(1)?,
        allowed_spaces,
        allowed_hosts,
        allow_stdio_env: allow_stdio_env_int != 0,
        backend,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

impl SessionStore {
    /// Creates or updates a secret policy in `secret_policies` inside an `IMMEDIATE` `write_tx`.
    ///
    /// Validates the alias, normalizes/validates `allowed_hosts`, and deduplicates `allowed_spaces`.
    pub fn upsert_secret_policy(
        &self,
        input: &SecretPolicyUpsert,
    ) -> Result<SecretPolicy, SecretError> {
        if !is_valid_secret_alias(&input.alias) {
            return Err(SecretError::InvalidAlias(input.alias.clone()));
        }

        let mut normalized_spaces = Vec::with_capacity(input.allowed_spaces.len());
        let mut seen_spaces = HashSet::new();
        for space in &input.allowed_spaces {
            let trimmed = space.trim();
            if trimmed.is_empty() {
                return Err(SecretError::InvalidPolicy(
                    "allowed_spaces entries must not be empty".to_string(),
                ));
            }
            if seen_spaces.insert(trimmed.to_string()) {
                normalized_spaces.push(trimmed.to_string());
            }
        }

        let mut normalized_hosts = Vec::with_capacity(input.allowed_hosts.len());
        let mut seen_hosts = HashSet::new();
        for host in &input.allowed_hosts {
            let normalized = validate_host_pattern(host)?;
            if seen_hosts.insert(normalized.clone()) {
                normalized_hosts.push(normalized);
            }
        }

        let allowed_spaces_json = serde_json::to_string(&normalized_spaces)
            .map_err(|e| AgentError::Storage(format!("serialize allowed_spaces: {e}")))?;
        let allowed_hosts_json = serde_json::to_string(&normalized_hosts)
            .map_err(|e| AgentError::Storage(format!("serialize allowed_hosts: {e}")))?;
        let allow_stdio_int: i64 = if input.allow_stdio_env { 1 } else { 0 };
        let backend_str = input.backend.as_str();
        let now = Utc::now().to_rfc3339();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin upsert secret_policy: {e}")))?;
        tx.execute(
            "INSERT INTO secret_policies (
                alias, description, allowed_spaces_json, allowed_hosts_json,
                allow_stdio_env, backend, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
             ON CONFLICT(alias) DO UPDATE SET
                description = excluded.description,
                allowed_spaces_json = excluded.allowed_spaces_json,
                allowed_hosts_json = excluded.allowed_hosts_json,
                allow_stdio_env = excluded.allow_stdio_env,
                backend = excluded.backend,
                updated_at = excluded.updated_at",
            params![
                input.alias,
                input.description,
                allowed_spaces_json,
                allowed_hosts_json,
                allow_stdio_int,
                backend_str,
                now,
            ],
        )
        .map_err(|e| AgentError::Storage(format!("upsert secret_policy: {e}")))?;

        let saved = tx
            .query_row(
                "SELECT alias, description, allowed_spaces_json, allowed_hosts_json,
                        allow_stdio_env, backend, created_at, updated_at
                 FROM secret_policies WHERE alias = ?1",
                params![input.alias],
                secret_policy_from_row,
            )
            .map_err(|e| AgentError::Storage(format!("read back secret_policy: {e}")))?;

        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit upsert secret_policy: {e}")))?;

        Ok(saved)
    }

    /// Fetches a single secret policy by `alias`, returning `None` if it does not exist.
    pub fn get_secret_policy(&self, alias: &str) -> Result<Option<SecretPolicy>, SecretError> {
        if !is_valid_secret_alias(alias) {
            return Err(SecretError::InvalidAlias(alias.to_string()));
        }
        let conn = self.lock_db();
        let row = conn
            .query_row(
                "SELECT alias, description, allowed_spaces_json, allowed_hosts_json,
                        allow_stdio_env, backend, created_at, updated_at
                 FROM secret_policies WHERE alias = ?1",
                params![alias],
                secret_policy_from_row,
            )
            .optional()
            .map_err(|e| AgentError::Storage(format!("get secret_policy: {e}")))?;
        Ok(row)
    }

    /// Lists all secret policies ordered by `alias ASC` (for admin/Ti management).
    pub fn list_secret_policies(&self) -> Result<Vec<SecretPolicy>, SecretError> {
        let conn = self.lock_db();
        let mut stmt = conn
            .prepare(
                "SELECT alias, description, allowed_spaces_json, allowed_hosts_json,
                        allow_stdio_env, backend, created_at, updated_at
                 FROM secret_policies ORDER BY alias ASC",
            )
            .map_err(|e| AgentError::Storage(format!("prepare list secret_policies: {e}")))?;
        let rows = stmt
            .query_map([], secret_policy_from_row)
            .map_err(|e| AgentError::Storage(format!("query secret_policies: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(format!("decode secret_policy: {e}")))?);
        }
        Ok(out)
    }

    /// Lists secret policies explicitly permitted for `space_id` (ordered by `alias ASC`).
    ///
    /// Policies with an empty `allowed_spaces` list are admin-only and are never returned here.
    pub fn list_secret_policies_for_space(
        &self,
        space_id: &str,
    ) -> Result<Vec<SecretPolicy>, SecretError> {
        let all = self.list_secret_policies()?;
        Ok(all
            .into_iter()
            .filter(|p| p.allowed_spaces.iter().any(|s| s == space_id))
            .collect())
    }

    /// Deletes a secret policy by `alias` inside an `IMMEDIATE` `write_tx`.
    /// Returns `true` if a row was deleted.
    pub fn delete_secret_policy(&self, alias: &str) -> Result<bool, SecretError> {
        if !is_valid_secret_alias(alias) {
            return Err(SecretError::InvalidAlias(alias.to_string()));
        }
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| AgentError::Storage(format!("begin delete secret_policy: {e}")))?;
        let deleted = tx
            .execute(
                "DELETE FROM secret_policies WHERE alias = ?1",
                params![alias],
            )
            .map_err(|e| AgentError::Storage(format!("delete secret_policy: {e}")))?;
        tx.commit()
            .map_err(|e| AgentError::Storage(format!("commit delete secret_policy: {e}")))?;
        Ok(deleted > 0)
    }
}

// ---------------------------------------------------------------------------
// Pluggable SecretResolver Trait + HttpBrokerResolver + LocalSecretStore
// ---------------------------------------------------------------------------

/// A resolved secret value paired with its optional cache TTL in seconds.
#[derive(Debug, Clone)]
pub struct ResolvedSecret {
    pub value: SecretValue,
    pub ttl_secs: Option<u64>,
}

/// Pluggable backend for resolving secret aliases into [`ResolvedSecret`] values.
#[async_trait]
pub trait SecretResolver: Send + Sync {
    async fn resolve(
        &self,
        alias: &str,
        space_id: &str,
        destination_host: Option<&str>,
    ) -> Result<ResolvedSecret, SecretError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct BrokerCacheKey {
    alias: String,
    space_id: String,
    destination_host: Option<String>,
}

struct CachedBrokerSecret {
    value: SecretValue,
    expires_at: Instant,
}

#[derive(Serialize)]
struct BrokerResolveRequest<'a> {
    alias: &'a str,
    space_id: &'a str,
    destination_host: Option<&'a str>,
}

#[derive(Deserialize)]
struct BrokerResolveResponse {
    value: String,
    #[serde(default)]
    ttl_secs: u64,
}

/// Resolves secrets via an external HTTP secret broker (`POST {broker_url}/v1/resolve`).
///
/// - Authenticates with `Authorization: Bearer <token>` (stored in [`SecretValue`]).
/// - Uses `reqwest::redirect::Policy::none()` by default so the service bearer token is
///   never forwarded across HTTP redirects.
/// - Caches resolved values in memory keyed by `(alias, space_id, destination_host)` for
///   `ttl_secs.clamp(1, 3600)` seconds and zeroizes cached values on drop.
/// - Fails closed on any non-2xx status without echoing response bodies.
pub struct HttpBrokerResolver {
    broker_url: String,
    bearer_token: SecretValue,
    client: reqwest::Client,
    cache: TokioRwLock<HashMap<BrokerCacheKey, CachedBrokerSecret>>,
}

impl fmt::Debug for HttpBrokerResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpBrokerResolver")
            .field("broker_url", &self.broker_url)
            .field("bearer_token", &"[REDACTED]")
            .finish()
    }
}

impl HttpBrokerResolver {
    /// Creates an `HttpBrokerResolver` with a hardened default `reqwest::Client`
    /// (`redirect::Policy::none()`, 10s timeout).
    pub fn new(
        broker_url: impl Into<String>,
        bearer_token: SecretValue,
    ) -> Result<Self, SecretError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(DEFAULT_BROKER_TIMEOUT_SECS))
            .build()
            .map_err(|e| SecretError::InvalidConfig(format!("build broker HTTP client: {e}")))?;
        Self::with_client(broker_url, bearer_token, client)
    }

    /// Creates an `HttpBrokerResolver` using a caller-provided `reqwest::Client`.
    ///
    /// Callers supplying a custom client SHOULD configure `reqwest::redirect::Policy::none()`
    /// so bearer credentials are never forwarded across redirects.
    pub fn with_client(
        broker_url: impl Into<String>,
        bearer_token: SecretValue,
        client: reqwest::Client,
    ) -> Result<Self, SecretError> {
        let raw_url = broker_url.into();
        let trimmed = raw_url.trim().trim_end_matches('/').to_string();
        if trimmed.is_empty() {
            return Err(SecretError::InvalidConfig(
                "broker_url must not be empty".to_string(),
            ));
        }
        let parsed = reqwest::Url::parse(&trimmed)
            .map_err(|_| SecretError::InvalidConfig("broker_url is not a valid URL".to_string()))?;
        match parsed.scheme() {
            "http" | "https" => {}
            other => {
                return Err(SecretError::InvalidConfig(format!(
                    "broker_url must use http or https scheme, got '{other}'"
                )));
            }
        }
        if bearer_token.is_empty() {
            return Err(SecretError::InvalidConfig(
                "broker bearer token must not be empty".to_string(),
            ));
        }
        Ok(Self {
            broker_url: trimmed,
            bearer_token,
            client,
            cache: TokioRwLock::new(HashMap::new()),
        })
    }

    /// Constructs an `HttpBrokerResolver` from `HORSIE_SECRET_BROKER_URL` and
    /// `HORSIE_SECRET_BROKER_TOKEN` (falling back to `TI_SECRET_BROKER_URL` and
    /// `TI_SECRET_BROKER_TOKEN`) if both are set. Returns `Ok(None)` if neither is set.
    pub fn from_env() -> Result<Option<Self>, SecretError> {
        let url = std::env::var(BROKER_URL_ENV)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var(LEGACY_BROKER_URL_ENV)
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
        let token = std::env::var(BROKER_TOKEN_ENV)
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| {
                std::env::var(LEGACY_BROKER_TOKEN_ENV)
                    .ok()
                    .filter(|v| !v.is_empty())
            });
        match (url, token) {
            (None, None) => Ok(None),
            (Some(u), Some(t)) => Ok(Some(Self::new(u, SecretValue::new(t))?)),
            (Some(_), None) => Err(SecretError::InvalidConfig(format!(
                "{BROKER_URL_ENV} is set but {BROKER_TOKEN_ENV} is missing"
            ))),
            (None, Some(_)) => Err(SecretError::InvalidConfig(format!(
                "{BROKER_TOKEN_ENV} is set but {BROKER_URL_ENV} is missing"
            ))),
        }
    }

    /// Removes all cached entries for a given `alias`.
    pub async fn invalidate_alias(&self, alias: &str) {
        let mut cache = self.cache.write().await;
        cache.retain(|k, _| k.alias != alias);
    }

    /// Clears the entire in-memory cache (zeroizing all cached [`SecretValue`]s).
    pub async fn clear_cache(&self) {
        let mut cache = self.cache.write().await;
        cache.clear();
    }
}

#[async_trait]
impl SecretResolver for HttpBrokerResolver {
    async fn resolve(
        &self,
        alias: &str,
        space_id: &str,
        destination_host: Option<&str>,
    ) -> Result<ResolvedSecret, SecretError> {
        if !is_valid_secret_alias(alias) {
            return Err(SecretError::InvalidAlias(alias.to_string()));
        }

        let cache_key = BrokerCacheKey {
            alias: alias.to_string(),
            space_id: space_id.to_string(),
            destination_host: destination_host.map(|h| h.to_string()),
        };

        // Fast path: check in-memory TTL cache.
        {
            let cache = self.cache.read().await;
            if let Some(entry) = cache.get(&cache_key) {
                let now = Instant::now();
                if now < entry.expires_at {
                    let remaining = entry.expires_at.saturating_duration_since(now).as_secs().max(1);
                    return Ok(ResolvedSecret {
                        value: entry.value.clone(),
                        ttl_secs: Some(remaining),
                    });
                }
            }
        }

        let endpoint = format!("{}/v1/resolve", self.broker_url);
        let payload = BrokerResolveRequest {
            alias,
            space_id,
            destination_host,
        };

        let response = self
            .client
            .post(&endpoint)
            .bearer_auth(self.bearer_token.expose())
            .json(&payload)
            .send()
            .await
            .map_err(|e| {
                SecretError::BrokerError(format!("broker request failed: {}", e.without_url()))
            })?;

        let status = response.status();
        if !status.is_success() {
            // Fail closed without reading or echoing response body.
            return Err(SecretError::BrokerRejected {
                alias: alias.to_string(),
                status: status.as_u16(),
            });
        }

        let body: BrokerResolveResponse = response.json().await.map_err(|_| {
            SecretError::BrokerError("failed to decode broker JSON response".to_string())
        })?;

        let secret = SecretValue::new(body.value);
        if secret.is_empty() {
            return Err(SecretError::BrokerError(
                "broker returned empty secret value".to_string(),
            ));
        }

        let ttl_secs = body.ttl_secs.clamp(MIN_BROKER_TTL_SECS, MAX_BROKER_TTL_SECS);
        let expires_at = Instant::now() + Duration::from_secs(ttl_secs);

        {
            let mut cache = self.cache.write().await;
            let now = Instant::now();
            cache.retain(|_, v| now < v.expires_at);
            cache.insert(
                cache_key,
                CachedBrokerSecret {
                    value: secret.clone(),
                    expires_at,
                },
            );
        }

        Ok(ResolvedSecret {
            value: secret,
            ttl_secs: Some(ttl_secs),
        })
    }
}

/// Standalone local/in-memory [`SecretResolver`] fallback for desktop setups without an
/// external broker and for deterministic unit tests.
#[derive(Default)]
pub struct LocalSecretStore {
    secrets: StdRwLock<HashMap<String, SecretValue>>,
}

impl fmt::Debug for LocalSecretStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.secrets.read().map(|m| m.len()).unwrap_or(0);
        f.debug_struct("LocalSecretStore")
            .field("count", &count)
            .finish()
    }
}

impl LocalSecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces a secret value for `alias`.
    pub fn set(&self, alias: &str, value: SecretValue) -> Result<(), SecretError> {
        if !is_valid_secret_alias(alias) {
            return Err(SecretError::InvalidAlias(alias.to_string()));
        }
        let mut guard = self.secrets.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(alias.to_string(), value);
        Ok(())
    }

    /// Removes a secret by `alias`, returning `true` if it was present.
    pub fn remove(&self, alias: &str) -> bool {
        let mut guard = self.secrets.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(alias).is_some()
    }

    /// Returns `true` if a secret value is stored for `alias`.
    pub fn contains(&self, alias: &str) -> bool {
        let guard = self.secrets.read().unwrap_or_else(|e| e.into_inner());
        guard.contains_key(alias)
    }

    /// Clears all stored secrets (zeroizing them on drop).
    pub fn clear(&self) {
        let mut guard = self.secrets.write().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }
}

#[async_trait]
impl SecretResolver for LocalSecretStore {
    async fn resolve(
        &self,
        alias: &str,
        _space_id: &str,
        _destination_host: Option<&str>,
    ) -> Result<ResolvedSecret, SecretError> {
        if !is_valid_secret_alias(alias) {
            return Err(SecretError::InvalidAlias(alias.to_string()));
        }
        let guard = self.secrets.read().unwrap_or_else(|e| e.into_inner());
        let value = guard
            .get(alias)
            .cloned()
            .ok_or_else(|| SecretError::NotFound(alias.to_string()))?;
        Ok(ResolvedSecret {
            value,
            ttl_secs: None,
        })
    }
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // -- Alias & Handle tests --

    #[test]
    fn alias_validation_edge_cases() {
        // Valid aliases
        assert!(is_valid_secret_alias("ab"));
        assert!(is_valid_secret_alias("a0"));
        assert!(is_valid_secret_alias("github.pat_prod-1"));
        assert!(is_valid_secret_alias(&format!("a{}", "b".repeat(63)))); // 64 chars

        // Invalid aliases
        assert!(!is_valid_secret_alias(""));
        assert!(!is_valid_secret_alias("a")); // 1 char rejected
        assert!(!is_valid_secret_alias(&format!("a{}", "b".repeat(64)))); // 65 chars rejected
        assert!(!is_valid_secret_alias("Abc")); // uppercase rejected
        assert!(!is_valid_secret_alias("apiKey")); // uppercase rejected
        assert!(!is_valid_secret_alias("0abc")); // leading digit rejected
        assert!(!is_valid_secret_alias("_abc")); // leading underscore rejected
        assert!(!is_valid_secret_alias("-abc")); // leading dash rejected
        assert!(!is_valid_secret_alias(".abc")); // leading dot rejected
        assert!(!is_valid_secret_alias("../etc/passwd")); // traversal rejected
        assert!(!is_valid_secret_alias("foo/bar")); // slash rejected
        assert!(!is_valid_secret_alias("foo\\bar")); // backslash rejected
        assert!(!is_valid_secret_alias("foo{bar}")); // braces rejected
        assert!(!is_valid_secret_alias("foo}bar")); // brace rejected
        assert!(!is_valid_secret_alias("foo bar")); // whitespace rejected
        assert!(!is_valid_secret_alias("foo\nbar")); // newline rejected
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
    fn detokenize_template_replaces_handles_and_fails_closed() {
        let resolved = detokenize_template(
            "Bearer {{secret:api_key}} / {{secret:org-token}}",
            |alias| match alias {
                "api_key" => Ok(SecretValue::new("tok_11111111")),
                "org-token" => Ok(SecretValue::new("org_22222222")),
                other => Err(SecretError::NotFound(other.to_string())),
            },
        )
        .expect("detokenization should succeed");
        assert_eq!(resolved.expose(), "Bearer tok_11111111 / org_22222222");

        // Unclosed handle fails closed
        let err = detokenize_template("Bearer {{secret:api_key", |_| {
            Ok(SecretValue::new("should_not_appear"))
        })
        .unwrap_err();
        assert!(matches!(err, SecretError::MalformedHandle(_)));
        assert!(!err.to_string().contains("should_not_appear"));

        // Invalid alias after a valid handle fails closed without leaking first resolved secret
        let err = detokenize_template("{{secret:api_key}} {{secret:BAD_ALIAS}}", |alias| {
            assert_eq!(alias, "api_key");
            Ok(SecretValue::new("super_secret_first_value"))
        })
        .unwrap_err();
        assert!(matches!(err, SecretError::InvalidAlias(_)));
        assert!(!err.to_string().contains("super_secret_first_value"));

        // Resolution error fails closed without leaking previous secret
        let err = detokenize_template("{{secret:api_key}} {{secret:missing_key}}", |alias| {
            if alias == "api_key" {
                Ok(SecretValue::new("super_secret_first_value"))
            } else {
                Err(SecretError::NotFound(alias.to_string()))
            }
        })
        .unwrap_err();
        assert!(matches!(err, SecretError::NotFound(_)));
        assert!(!err.to_string().contains("super_secret_first_value"));
    }

    // -- SecretValue redaction tests --

    #[test]
    fn secret_value_debug_and_display_never_leak() {
        let raw = "ghp_verySecretTokenValue987654321";
        let secret = SecretValue::new(raw);
        let dbg = format!("{secret:?}");
        let disp = format!("{secret}");
        assert_eq!(dbg, "[REDACTED]");
        assert_eq!(disp, "[REDACTED]");
        assert!(!dbg.contains(raw));
        assert!(!disp.contains(raw));
        assert_eq!(secret.expose(), raw);
    }

    // -- Policy ACL & host-allowlist bypass tests --

    fn sample_policy() -> SecretPolicy {
        SecretPolicy {
            alias: "api_key".to_string(),
            description: "Example API key".to_string(),
            allowed_spaces: vec!["space-a".to_string()],
            allowed_hosts: vec![
                "api.example.com".to_string(),
                "*.sub.example.org".to_string(),
            ],
            allow_stdio_env: false,
            backend: SecretBackend::Broker,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn policy_acl_enforces_space_and_admin_only_empty_spaces() {
        let policy = sample_policy();

        // Allowed space + exact host
        let ok = evaluate_secret_policy(
            &policy,
            &SecretAccessRequest {
                space_id: "space-a",
                is_admin: false,
                destination: SecretDestination::HttpUrl("https://API.EXAMPLE.COM:443/v1/items"),
            },
        )
        .expect("space-a + api.example.com should be allowed");
        assert_eq!(ok.normalized_host.as_deref(), Some("api.example.com"));

        // Wrong space denied
        let err = evaluate_secret_policy(
            &policy,
            &SecretAccessRequest {
                space_id: "space-b",
                is_admin: false,
                destination: SecretDestination::HttpUrl("https://api.example.com/v1"),
            },
        )
        .unwrap_err();
        assert!(matches!(err, SecretError::AccessDenied { .. }));

        // Empty allowed_spaces is admin-only (never default-open)
        let mut admin_only = sample_policy();
        admin_only.allowed_spaces.clear();
        let err = evaluate_secret_policy(
            &admin_only,
            &SecretAccessRequest {
                space_id: "space-a",
                is_admin: false,
                destination: SecretDestination::HttpHost("api.example.com"),
            },
        )
        .unwrap_err();
        assert!(matches!(err, SecretError::AccessDenied { .. }));

        // Admin caller allowed for admin-only policy when host matches
        assert!(evaluate_secret_policy(
            &admin_only,
            &SecretAccessRequest {
                space_id: "__ti_root__",
                is_admin: true,
                destination: SecretDestination::HttpHost("api.example.com"),
            },
        )
        .is_ok());

        // Even admin caller is blocked on disallowed host
        assert!(evaluate_secret_policy(
            &admin_only,
            &SecretAccessRequest {
                space_id: "__ti_root__",
                is_admin: true,
                destination: SecretDestination::HttpHost("evil.example.net"),
            },
        )
        .is_err());
    }

    #[test]
    fn host_allowlist_wildcard_and_bypass_guards() {
        let policy = SecretPolicy {
            allowed_hosts: vec!["*.example.com".to_string()],
            ..sample_policy()
        };

        // Valid subdomains (uppercase, port, trailing FQDN dot normalized)
        for url in [
            "https://api.example.com/v1",
            "https://API.EXAMPLE.COM:8443/v1",
            "https://deep.nested.example.com./path",
        ] {
            let res = evaluate_secret_policy(
                &policy,
                &SecretAccessRequest {
                    space_id: "space-a",
                    is_admin: false,
                    destination: SecretDestination::HttpUrl(url),
                },
            );
            assert!(res.is_ok(), "expected allowed for {url}, got {res:?}");
        }

        // Subdomain boundary bypasses MUST fail closed
        for disallowed in [
            "https://evil-example.com/v1",      // hyphen boundary bypass
            "https://notexample.com/v1",        // suffix bypass without dot
            "https://example.com/v1",           // apex must NOT match *.example.com
            "https://example.com.evil.org/v1",  // trailing domain bypass
            "https://api.example.com@evil.org", // userinfo bypass
            "https://user:pass@api.example.com/v1", // userinfo rejected
            "https://@api.example.com/v1",      // empty userinfo rejected
            "ftp://api.example.com/v1",         // non-http(s) scheme rejected
        ] {
            let res = evaluate_secret_policy(
                &policy,
                &SecretAccessRequest {
                    space_id: "space-a",
                    is_admin: false,
                    destination: SecretDestination::HttpUrl(disallowed),
                },
            );
            assert!(
                res.is_err(),
                "expected denied/invalid for {disallowed}, got {res:?}"
            );
        }

        // Raw host normalization (port stripping, uppercase, trailing dot)
        let ok = evaluate_secret_policy(
            &policy,
            &SecretAccessRequest {
                space_id: "space-a",
                is_admin: false,
                destination: SecretDestination::HttpHost("API.Example.COM.:443"),
            },
        )
        .expect("normalized raw host should match");
        assert_eq!(ok.normalized_host.as_deref(), Some("api.example.com"));

        // Raw host with userinfo or whitespace rejected
        assert!(normalize_destination_host("api.example.com@evil.org").is_err());
        assert!(normalize_destination_host("api.example.com ").is_err());
        assert!(normalize_destination_host("api.example.com\r\n").is_err());
    }

    #[test]
    fn stdio_env_requires_explicit_opt_in() {
        let mut policy = sample_policy();
        assert!(!policy.allow_stdio_env);

        let err = evaluate_secret_policy(
            &policy,
            &SecretAccessRequest {
                space_id: "space-a",
                is_admin: false,
                destination: SecretDestination::StdioEnv,
            },
        )
        .unwrap_err();
        assert!(matches!(err, SecretError::AccessDenied { .. }));

        // Even admin is blocked if allow_stdio_env is false
        assert!(evaluate_secret_policy(
            &policy,
            &SecretAccessRequest {
                space_id: "__ti_root__",
                is_admin: true,
                destination: SecretDestination::StdioEnv,
            },
        )
        .is_err());

        // Opt-in allows stdio env for authorized space
        policy.allow_stdio_env = true;
        let ok = evaluate_secret_policy(
            &policy,
            &SecretAccessRequest {
                space_id: "space-a",
                is_admin: false,
                destination: SecretDestination::StdioEnv,
            },
        )
        .expect("stdio env should succeed when allow_stdio_env is true");
        assert_eq!(ok.normalized_host, None);
    }

    // -- SQLite CRUD tests --

    #[test]
    fn sqlite_secret_policies_crud_and_space_filtering() {
        let dir = std::env::temp_dir().join(format!("ti-secrets-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = SessionStore::open(&dir).expect("open temp store");

        let created = store
            .upsert_secret_policy(&SecretPolicyUpsert {
                alias: "github.token".to_string(),
                description: "GitHub API token".to_string(),
                allowed_spaces: vec!["space-1".to_string(), "space-1".to_string()],
                allowed_hosts: vec!["API.GitHub.com.".to_string(), "*.github.com".to_string()],
                allow_stdio_env: false,
                backend: SecretBackend::Broker,
            })
            .expect("upsert should succeed");
        assert_eq!(created.alias, "github.token");
        assert_eq!(created.allowed_spaces, vec!["space-1"]);
        assert_eq!(
            created.allowed_hosts,
            vec!["api.github.com", "*.github.com"]
        );
        assert!(!created.allow_stdio_env);
        assert_eq!(created.backend, SecretBackend::Broker);

        // Admin-only policy (empty allowed_spaces)
        store
            .upsert_secret_policy(&SecretPolicyUpsert {
                alias: "admin_only".to_string(),
                description: "Admin secret".to_string(),
                allowed_spaces: vec![],
                allowed_hosts: vec!["api.example.com".to_string()],
                allow_stdio_env: false,
                backend: SecretBackend::Local,
            })
            .expect("upsert admin_only should succeed");

        // get_secret_policy
        let fetched = store
            .get_secret_policy("github.token")
            .expect("get should succeed")
            .expect("policy should exist");
        assert_eq!(fetched, created);

        // list_secret_policies returns both ordered by alias
        let all = store.list_secret_policies().expect("list all");
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].alias, "admin_only");
        assert_eq!(all[1].alias, "github.token");

        // list_secret_policies_for_space excludes admin-only policies
        let for_space_1 = store
            .list_secret_policies_for_space("space-1")
            .expect("list for space-1");
        assert_eq!(for_space_1.len(), 1);
        assert_eq!(for_space_1[0].alias, "github.token");

        let for_space_2 = store
            .list_secret_policies_for_space("space-2")
            .expect("list for space-2");
        assert!(for_space_2.is_empty());

        // Update preserves created_at and updates fields
        let updated = store
            .upsert_secret_policy(&SecretPolicyUpsert {
                alias: "github.token".to_string(),
                description: "Updated description".to_string(),
                allowed_spaces: vec!["space-1".to_string(), "space-2".to_string()],
                allowed_hosts: vec!["api.github.com".to_string()],
                allow_stdio_env: true,
                backend: SecretBackend::Local,
            })
            .expect("update should succeed");
        assert_eq!(updated.created_at, created.created_at);
        assert_eq!(updated.description, "Updated description");
        assert!(updated.allow_stdio_env);
        assert_eq!(updated.backend, SecretBackend::Local);

        // Delete
        assert!(store.delete_secret_policy("github.token").expect("delete"));
        assert!(!store.delete_secret_policy("github.token").expect("delete again"));
        assert!(store.get_secret_policy("github.token").expect("get").is_none());

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- LocalSecretStore tests --

    #[tokio::test]
    async fn local_secret_store_resolves_and_fails_closed() {
        let store = LocalSecretStore::new();
        store
            .set("my_secret", SecretValue::new("local_val_123456"))
            .expect("set valid alias");
        assert!(store.set("BAD", SecretValue::new("x")).is_err());

        let resolved = store
            .resolve("my_secret", "space-1", Some("api.example.com"))
            .await
            .expect("resolve existing");
        assert_eq!(resolved.value.expose(), "local_val_123456");

        let err = store
            .resolve("unknown_secret", "space-1", None)
            .await
            .unwrap_err();
        assert!(matches!(err, SecretError::NotFound(_)));
    }

    // -- HttpBrokerResolver integration tests against local mock HTTP server --

    async fn spawn_mock_broker<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(String, String) -> (u16, Vec<(&'static str, &'static str)>, String)
            + Send
            + Sync
            + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local mock broker");
        let addr = listener.local_addr().expect("local addr");
        let handler = Arc::new(handler);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let (head, body) = req.split_once("\r\n\r\n").unwrap_or((&req, ""));
                    let (status, extra_headers, resp_body) =
                        handler(head.to_string(), body.to_string());
                    let reason = match status {
                        200 => "OK",
                        302 => "Found",
                        403 => "Forbidden",
                        404 => "Not Found",
                        _ => "Error",
                    };
                    let mut resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp_body.len()
                    );
                    for (k, v) in extra_headers {
                        resp.push_str(&format!("{k}: {v}\r\n"));
                    }
                    resp.push_str("\r\n");
                    resp.push_str(&resp_body);
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });

        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn http_broker_resolver_contract_caching_errors_and_no_redirects() {
        let hit_count = Arc::new(AtomicUsize::new(0));
        let hit_count_srv = Arc::clone(&hit_count);

        let (base_url, server_handle) = spawn_mock_broker(move |head, body| {
            hit_count_srv.fetch_add(1, AtomicOrdering::SeqCst);

            let first_line = head.lines().next().unwrap_or("");
            assert_eq!(first_line, "POST /v1/resolve HTTP/1.1");

            let auth_ok = head
                .lines()
                .any(|l| l.eq_ignore_ascii_case("authorization: bearer test-broker-token"));
            if !auth_ok {
                return (
                    403,
                    vec![],
                    r#"{"error":"sensitive-internal-detail"}"#.to_string(),
                );
            }

            let req_json: serde_json::Value =
                serde_json::from_str(&body).expect("valid JSON body");
            let alias = req_json["alias"].as_str().unwrap_or("");
            let space_id = req_json["space_id"].as_str().unwrap_or("");
            let destination_host = req_json["destination_host"].as_str();

            match alias {
                "api_key" => {
                    assert_eq!(space_id, "space-1");
                    assert_eq!(destination_host, Some("api.example.com"));
                    (
                        200,
                        vec![],
                        r#"{"value":"brk_secret_value_12345","ttl_secs":300}"#.to_string(),
                    )
                }
                "forbidden_key" => (
                    403,
                    vec![],
                    r#"{"error":"should_never_be_echoed_403"}"#.to_string(),
                ),
                "missing_key" => (
                    404,
                    vec![],
                    r#"{"error":"should_never_be_echoed_404"}"#.to_string(),
                ),
                "redirect_key" => (
                    302,
                    vec![("Location", "http://127.0.0.1:1/steal-token")],
                    r#"{"error":"redirect"}"#.to_string(),
                ),
                _ => (404, vec![], r#"{"error":"unknown"}"#.to_string()),
            }
        })
        .await;

        let resolver = HttpBrokerResolver::new(
            base_url,
            SecretValue::new("test-broker-token"),
        )
        .expect("build HttpBrokerResolver");

        // 1. Successful resolve
        let r1 = resolver
            .resolve("api_key", "space-1", Some("api.example.com"))
            .await
            .expect("resolve api_key");
        assert_eq!(r1.value.expose(), "brk_secret_value_12345");
        assert_eq!(r1.ttl_secs, Some(300));
        assert_eq!(hit_count.load(AtomicOrdering::SeqCst), 1);

        // 2. Second identical resolve hits in-memory TTL cache (no network call)
        let r2 = resolver
            .resolve("api_key", "space-1", Some("api.example.com"))
            .await
            .expect("cached resolve api_key");
        assert_eq!(r2.value.expose(), "brk_secret_value_12345");
        assert_eq!(hit_count.load(AtomicOrdering::SeqCst), 1);

        // 3. 403 fails closed without echoing response body
        let err_403 = resolver
            .resolve("forbidden_key", "space-1", None)
            .await
            .unwrap_err();
        assert!(matches!(
            err_403,
            SecretError::BrokerRejected { status: 403, .. }
        ));
        assert!(!err_403.to_string().contains("should_never_be_echoed_403"));

        // 4. 404 fails closed without echoing response body
        let err_404 = resolver
            .resolve("missing_key", "space-1", None)
            .await
            .unwrap_err();
        assert!(matches!(
            err_404,
            SecretError::BrokerRejected { status: 404, .. }
        ));
        assert!(!err_404.to_string().contains("should_never_be_echoed_404"));

        // 5. 302 redirect is NOT followed (fails closed with status 302)
        let err_302 = resolver
            .resolve("redirect_key", "space-1", None)
            .await
            .unwrap_err();
        assert!(matches!(
            err_302,
            SecretError::BrokerRejected { status: 302, .. }
        ));

        server_handle.abort();
    }

    // -- SecretScrubber tests --

    #[test]
    fn scrubber_redacts_raw_url_encoded_and_base64_variants() {
        let scrubber = SecretScrubber::new();
        // Contains special chars (+, /, =, space, ?) so URL-encoding & standard vs URL-safe Base64 all differ.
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
        let scrubbed = scrubber.scrub_str(&input);
        assert_eq!(
            scrubbed,
            "raw=[REDACTED:stripe_key] | u1=[REDACTED:stripe_key] | u2=[REDACTED:stripe_key] | b1=[REDACTED:stripe_key] | b2=[REDACTED:stripe_key] | b3=[REDACTED:stripe_key] | b4=[REDACTED:stripe_key]"
        );
    }

    #[test]
    fn scrubber_ignores_short_secrets_and_prefers_longest_match() {
        let scrubber = SecretScrubber::new();

        // < 8 bytes ignored to avoid false positives
        scrubber.register("short_key", &SecretValue::new("1234567"));
        assert!(scrubber.is_empty());
        assert_eq!(scrubber.scrub_str("value=1234567"), "value=1234567");

        // Overlapping / substring secrets: longest match wins cleanly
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

    #[test]
    fn hardening_rejects_non_ipv6_brackets_and_schemeless_slash_urls() {
        // Bracketed non-IPv6 inputs must be rejected by normalize_destination_host.
        for bad in [
            "[example.com]",
            "[example.com]:443",
            "[127.0.0.1]",
            "[]",
            "[not-ipv6]",
            "[::1.]",
        ] {
            assert!(
                normalize_destination_host(bad).is_err(),
                "expected bracketed non-IPv6 '{bad}' to be rejected"
            );
        }
        // Valid bracketed IPv6 still succeeds.
        assert_eq!(normalize_destination_host("[::1]").unwrap(), "::1");
        assert_eq!(normalize_destination_host("[::1]:8443").unwrap(), "::1");

        // WHATWG schemeless-slash URL forms must be rejected before parsing.
        for bad_url in [
            "https:@example.com",
            "HTTPS:@example.com/v1",
            "http:@example.com",
            "https:example.com/v1",
            "http:example.com",
            "ftp://example.com",
            "a🚀://example.com",
        ] {
            assert!(
                normalize_http_url_host(bad_url).is_err(),
                "expected URL '{bad_url}' to be rejected"
            );
        }
        // Case-insensitive valid schemes still succeed.
        assert_eq!(
            normalize_http_url_host("HTTPS://API.Example.COM:443/v1").unwrap(),
            "api.example.com"
        );
        assert_eq!(
            normalize_http_url_host("HTTP://localhost:8080/mcp").unwrap(),
            "localhost"
        );
    }
}
