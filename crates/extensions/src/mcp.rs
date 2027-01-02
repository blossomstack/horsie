//! Plugin System Phase 3: MCP (Model Context Protocol, `.mcp.json`) external tool servers
//! strictly isolated per space and per bot.
//!
//! Supported `.mcp.json` locations under `<plugins_dir>`:
//! - `<plugins_dir>/.mcp.json` (`DIRECT_PLUGIN_ID`)
//! - `<plugins_dir>/custom/.mcp.json` (`CUSTOM_PLUGIN_ID`)
//! - `<plugins_dir>/<bundle>/.mcp.json` (`<bundle>`)
//!
//! Supported transports in standard `mcpServers` schema:
//! - **stdio**: `{ "command": "...", "args": [...], "env": {...} }`
//! - **Streamable HTTP**: `{ "url": "https://...", "headers": {...} }`

use crate::plugins::{
    CUSTOM_PLUGIN_ID, DIRECT_PLUGIN_ID, is_reserved_plugin_entry, load_plugin_state,
    load_plugin_state_from_store,
};
use crate::mcp_secrets::{SecretDestination, SecretManager};
use crate::secrets::{
    SECRET_HANDLE_PREFIX, SecretError, SecretErrorCode, SecretScrubber, SecretValue,
    detokenize_template_async, extract_secret_handles,
};
use crate::session_store::{
    PLUGIN_KIND_CUSTOM, PLUGIN_KIND_DIRECT, PLUGIN_KIND_INSTALLED, SessionStore,
};
use crate::skills::sorted_subdirs;
use async_trait::async_trait;
use horsie_core::{
    AgentError, ContentBlock, ImageAttachment, Result, SessionToolProvider, Tool, ToolCall,
    ToolContext, ToolDefinition, ToolResult, ToolRisk, new_id,
};
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

/// Standard MCP configuration filename.
pub const MCP_CONFIG_FILENAME: &str = ".mcp.json";

/// MCP protocol version advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Default timeout for MCP control requests (`initialize`, `tools/list`).
pub const DEFAULT_MCP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Default timeout for MCP `tools/call` executions.
pub const DEFAULT_MCP_CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// Default debounce window for coalescing rapid [`McpManager::reconnect_secret_users`] calls
/// (e.g. back-to-back Settings → Secrets writes).
pub const DEFAULT_SECRET_RECONNECT_DEBOUNCE: Duration = Duration::from_millis(150);

/// Returns the canonical MCP pool scope ID for a space.
pub fn mcp_space_scope_id(space_id: &str) -> String {
    format!("space:{space_id}")
}

/// Returns the canonical MCP pool scope ID for a bot.
pub fn mcp_bot_scope_id(bot_id: &str) -> String {
    format!("bot:{bot_id}")
}

// ============================================================================
// `.mcp.json` Schema & Discovery
// ============================================================================

#[derive(Debug, Clone, Deserialize)]
struct RawMcpConfigFile {
    #[serde(rename = "mcpServers", default)]
    mcp_servers: BTreeMap<String, RawMcpServerEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawMcpServerEntry {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    disabled: bool,
}

/// Transport configuration for an MCP server entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum McpTransportConfig {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Http {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

impl McpTransportConfig {
    pub fn kind(&self) -> &'static str {
        match self {
            McpTransportConfig::Stdio { .. } => "stdio",
            McpTransportConfig::Http { .. } => "http",
        }
    }

    pub fn detail(&self) -> String {
        match self {
            McpTransportConfig::Stdio { command, args, .. } => {
                if args.is_empty() {
                    command.clone()
                } else {
                    format!("{command} {}", args.join(" "))
                }
            }
            McpTransportConfig::Http { url, .. } => url.clone(),
        }
    }
}

/// A discovered MCP server definition from `.mcp.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredMcpServer {
    pub name: String,
    pub transport: McpTransportConfig,
    pub plugin_id: String,
    pub plugin_root: PathBuf,
    pub config_path: PathBuf,
    pub enabled: bool,
}

fn expand_plugin_root_vars(raw: &str, plugin_root: &Path) -> String {
    let root_str = plugin_root.to_string_lossy();
    raw.replace("${CLAUDE_PLUGIN_ROOT}", &root_str)
        .replace("${HORSIE_PLUGIN_ROOT}", &root_str)
        .replace("${TI_PLUGIN_ROOT}", &root_str)
}

/// Parses a `.mcp.json` JSON string into discovered server entries.
pub fn parse_mcp_json(
    raw: &str,
    plugin_root: &Path,
    config_path: &Path,
    plugin_id: &str,
    plugin_enabled: bool,
) -> std::result::Result<Vec<DiscoveredMcpServer>, String> {
    let parsed: RawMcpConfigFile =
        serde_json::from_str(raw).map_err(|err| format!("invalid .mcp.json: {err}"))?;
    let abs_root = dunce::canonicalize(plugin_root).unwrap_or_else(|_| plugin_root.to_path_buf());
    let mut out = Vec::new();

    for (server_name, entry) in parsed.mcp_servers {
        let trimmed_name = server_name.trim();
        if trimmed_name.is_empty() {
            continue;
        }
        let transport = if let Some(cmd) = entry
            .command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let command = expand_plugin_root_vars(cmd, &abs_root);
            let args = entry
                .args
                .iter()
                .map(|a| expand_plugin_root_vars(a, &abs_root))
                .collect();
            let env = entry
                .env
                .iter()
                .map(|(k, v)| (k.clone(), expand_plugin_root_vars(v, &abs_root)))
                .collect();
            McpTransportConfig::Stdio { command, args, env }
        } else if let Some(url) = entry
            .url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let expanded_url = expand_plugin_root_vars(url, &abs_root);
            let headers = entry
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), expand_plugin_root_vars(v, &abs_root)))
                .collect();
            McpTransportConfig::Http {
                url: expanded_url,
                headers,
            }
        } else {
            tracing::warn!(
                server = trimmed_name,
                path = %config_path.display(),
                "skipping MCP server entry without 'command' or 'url'"
            );
            continue;
        };

        out.push(DiscoveredMcpServer {
            name: trimmed_name.to_string(),
            transport,
            plugin_id: plugin_id.to_string(),
            plugin_root: abs_root.clone(),
            config_path: config_path.to_path_buf(),
            enabled: plugin_enabled && !entry.disabled,
        });
    }

    Ok(out)
}

/// Loads `.mcp.json` from `plugin_root/.mcp.json` if it exists.
pub fn load_mcp_servers_from_file(
    config_path: &Path,
    plugin_root: &Path,
    plugin_id: &str,
    plugin_enabled: bool,
) -> Vec<DiscoveredMcpServer> {
    if !config_path.is_file() {
        return Vec::new();
    }
    let raw = match std::fs::read_to_string(config_path) {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(
                path = %config_path.display(),
                error = %err,
                "failed to read .mcp.json; skipping"
            );
            return Vec::new();
        }
    };
    match parse_mcp_json(&raw, plugin_root, config_path, plugin_id, plugin_enabled) {
        Ok(servers) => servers,
        Err(reason) => {
            tracing::warn!(
                path = %config_path.display(),
                reason = %reason,
                "failed to parse .mcp.json; skipping"
            );
            Vec::new()
        }
    }
}

/// Discovers `.mcp.json` servers inside `<plugins_dir>`:
/// 1. Direct: `<plugins_dir>/.mcp.json`
/// 2. Custom bundle: `<plugins_dir>/custom/.mcp.json`
/// 3. Plugin bundles: `<plugins_dir>/<bundle>/.mcp.json`
///
/// When `include_disabled` is `false`, only enabled servers are returned.
/// Duplicate server names keep the first discovered entry (Direct > Custom > Bundles).
pub fn discover_mcp_servers_in_plugins_dir(
    plugins_dir: &Path,
    include_disabled: bool,
) -> Vec<DiscoveredMcpServer> {
    if !plugins_dir.is_dir() {
        return Vec::new();
    }

    let state = load_plugin_state(plugins_dir);
    let mut out = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();

    let mut push_servers = |servers: Vec<DiscoveredMcpServer>| {
        for srv in servers {
            if !include_disabled && !srv.enabled {
                continue;
            }
            if seen_names.insert(srv.name.clone()) {
                out.push(srv);
            }
        }
    };

    // 1. Direct: <plugins_dir>/.mcp.json
    push_servers(load_mcp_servers_from_file(
        &plugins_dir.join(MCP_CONFIG_FILENAME),
        plugins_dir,
        DIRECT_PLUGIN_ID,
        state.is_enabled(DIRECT_PLUGIN_ID),
    ));

    // 2. Custom bundle: <plugins_dir>/custom/.mcp.json
    let custom_dir = plugins_dir.join(CUSTOM_PLUGIN_ID);
    if custom_dir.is_dir() {
        push_servers(load_mcp_servers_from_file(
            &custom_dir.join(MCP_CONFIG_FILENAME),
            &custom_dir,
            CUSTOM_PLUGIN_ID,
            state.is_enabled(CUSTOM_PLUGIN_ID),
        ));
    }

    // 3. Other plugin bundles: <plugins_dir>/<bundle>/.mcp.json
    for entry in sorted_subdirs(plugins_dir) {
        let Some(bundle_id) = entry.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_reserved_plugin_entry(bundle_id) || bundle_id == CUSTOM_PLUGIN_ID {
            continue;
        }
        push_servers(load_mcp_servers_from_file(
            &entry.join(MCP_CONFIG_FILENAME),
            &entry,
            bundle_id,
            state.is_enabled(bundle_id),
        ));
    }

    out
}

/// Discovers `.mcp.json` servers for `profile_id` directly from SQLite (`agent_plugin_files` +
/// `agent_plugin_state`).
///
/// Precedence on duplicate server name: Direct > Custom > Installed bundles (lexicographical).
pub fn discover_mcp_servers_from_store(
    store: &SessionStore,
    profile_id: &str,
    fallback_plugins_dir: &Path,
    include_disabled: bool,
) -> Vec<DiscoveredMcpServer> {
    let state = load_plugin_state_from_store(store, profile_id);
    let Ok(records) = store.list_plugin_files_with_content(profile_id, None) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();

    let mut push_parsed = |raw: &str, plugin_root: &Path, plugin_id: &str, enabled: bool| {
        let config_path = plugin_root.join(MCP_CONFIG_FILENAME);
        match parse_mcp_json(raw, plugin_root, &config_path, plugin_id, enabled) {
            Ok(servers) => {
                for srv in servers {
                    if !include_disabled && !srv.enabled {
                        continue;
                    }
                    if seen_names.insert(srv.name.clone()) {
                        out.push(srv);
                    }
                }
            }
            Err(reason) => {
                tracing::warn!(
                    profile_id,
                    plugin_id,
                    reason = %reason,
                    "failed to parse DB .mcp.json; skipping"
                );
            }
        }
    };

    // 1. Direct: kind='direct', path='.mcp.json'
    for rec in records
        .iter()
        .filter(|r| r.kind == PLUGIN_KIND_DIRECT && r.path == MCP_CONFIG_FILENAME)
    {
        push_parsed(
            &rec.content,
            fallback_plugins_dir,
            DIRECT_PLUGIN_ID,
            state.is_enabled(DIRECT_PLUGIN_ID),
        );
    }

    // 2. Custom: kind='custom', path='.mcp.json'
    for rec in records
        .iter()
        .filter(|r| r.kind == PLUGIN_KIND_CUSTOM && r.path == MCP_CONFIG_FILENAME)
    {
        push_parsed(
            &rec.content,
            &fallback_plugins_dir.join(CUSTOM_PLUGIN_ID),
            CUSTOM_PLUGIN_ID,
            state.is_enabled(CUSTOM_PLUGIN_ID),
        );
    }

    // 3. Installed bundles: kind='installed', path='<bundle>/.mcp.json'
    for rec in records.iter().filter(|r| r.kind == PLUGIN_KIND_INSTALLED) {
        if let Some((bundle_id, rel)) = rec.path.split_once('/') {
            if rel == MCP_CONFIG_FILENAME
                && !bundle_id.is_empty()
                && !is_reserved_plugin_entry(bundle_id)
                && bundle_id != CUSTOM_PLUGIN_ID
            {
                push_parsed(
                    &rec.content,
                    &fallback_plugins_dir.join(bundle_id),
                    bundle_id,
                    state.is_enabled(bundle_id),
                );
            }
        }
    }

    out
}

// ============================================================================
// DB `.mcp.json` Mutation Helpers (`kind = "custom"`, `path = ".mcp.json"`)
// ============================================================================

/// Configuration for upserting an MCP server entry in DB-backed `custom` `.mcp.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomMcpServerConfig {
    pub transport: McpTransportConfig,
    pub disabled: bool,
}

/// Outcome returned by DB `.mcp.json` mutation helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpConfigMutationOutcome {
    /// True when `kind = "direct"` `.mcp.json` also defines a server with the same `name`,
    /// which shadows `kind = "custom"` during MCP discovery (`Direct > Custom > Installed`).
    pub shadowed_by_direct: bool,
}

/// Validates an HTTP / Streamable HTTP MCP endpoint URL (`http://` or `https://`).
pub fn validate_mcp_http_url(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("MCP HTTP 'url' must not be empty.".to_string());
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(
            "Invalid MCP HTTP 'url': must not contain whitespace or control characters."
                .to_string(),
        );
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|err| format!("Invalid MCP HTTP 'url': {err}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "Invalid MCP HTTP 'url' scheme '{other}': must be 'http://' or 'https://'."
            ));
        }
    }
    if parsed.host_str().is_none() {
        return Err("Invalid MCP HTTP 'url': missing host.".to_string());
    }
    Ok(trimmed.to_string())
}

/// Parses an existing `kind = "custom"` `.mcp.json` document into its root JSON object,
/// requiring that `mcpServers` exists and is a JSON object.
/// If `existing` is `None`, returns a fresh `{ "mcpServers": {} }` object.
fn parse_custom_mcp_root(
    existing: Option<&str>,
) -> std::result::Result<serde_json::Map<String, Value>, String> {
    let Some(raw) = existing else {
        let mut root = serde_json::Map::new();
        root.insert(
            "mcpServers".to_string(),
            Value::Object(serde_json::Map::new()),
        );
        return Ok(root);
    };

    let val: Value = serde_json::from_str(raw)
        .map_err(|err| format!("Existing custom .mcp.json is malformed JSON: {err}"))?;
    let root = match val {
        Value::Object(map) => map,
        _ => {
            return Err("Existing custom .mcp.json must be a JSON object.".to_string());
        }
    };
    match root.get("mcpServers") {
        Some(Value::Object(_)) => Ok(root),
        Some(_) => Err("Existing custom .mcp.json 'mcpServers' must be a JSON object.".to_string()),
        None => Err("Existing custom .mcp.json is missing required 'mcpServers' object.".to_string()),
    }
}

fn serialize_custom_mcp_root(root: &serde_json::Map<String, Value>) -> std::result::Result<String, String> {
    let mut out = serde_json::to_string_pretty(&Value::Object(root.clone()))
        .map_err(|err| format!("Failed to serialize custom .mcp.json: {err}"))?;
    out.push('\n');
    Ok(out)
}

fn build_custom_mcp_entry_json(
    config: &CustomMcpServerConfig,
) -> std::result::Result<Value, String> {
    let mut obj = serde_json::Map::new();
    match &config.transport {
        McpTransportConfig::Http { url, headers } => {
            let valid_url = validate_mcp_http_url(url)?;
            obj.insert("url".to_string(), Value::String(valid_url));
            if !headers.is_empty() {
                let mut hdr_map = serde_json::Map::new();
                for (k, v) in headers {
                    let key = k.trim();
                    if key.is_empty() {
                        return Err("MCP HTTP header name must not be empty.".to_string());
                    }
                    hdr_map.insert(key.to_string(), Value::String(v.clone()));
                }
                obj.insert("headers".to_string(), Value::Object(hdr_map));
            }
        }
        McpTransportConfig::Stdio { command, args, env } => {
            let cmd = command.trim();
            if cmd.is_empty() {
                return Err("MCP stdio 'command' must not be empty.".to_string());
            }
            obj.insert("command".to_string(), Value::String(cmd.to_string()));
            if !args.is_empty() {
                obj.insert(
                    "args".to_string(),
                    Value::Array(args.iter().cloned().map(Value::String).collect()),
                );
            }
            if !env.is_empty() {
                let mut env_map = serde_json::Map::new();
                for (k, v) in env {
                    let key = k.trim();
                    if key.is_empty() {
                        return Err("MCP stdio env variable name must not be empty.".to_string());
                    }
                    env_map.insert(key.to_string(), Value::String(v.clone()));
                }
                obj.insert("env".to_string(), Value::Object(env_map));
            }
        }
    }
    if config.disabled {
        obj.insert("disabled".to_string(), Value::Bool(true));
    }
    Ok(Value::Object(obj))
}

/// Returns `true` if `profile_id` has a `kind = "direct"` `.mcp.json` entry with the given `name`,
/// which shadows any `kind = "custom"` entry of the same name.
pub fn is_mcp_server_shadowed_by_direct(
    store: &SessionStore,
    profile_id: &str,
    name: &str,
) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(Some(raw)) = store.read_plugin_file(profile_id, PLUGIN_KIND_DIRECT, MCP_CONFIG_FILENAME)
    else {
        return false;
    };
    match parse_mcp_json(
        &raw,
        Path::new("."),
        Path::new(MCP_CONFIG_FILENAME),
        DIRECT_PLUGIN_ID,
        true,
    ) {
        Ok(servers) => servers.iter().any(|s| s.name == trimmed),
        Err(_) => false,
    }
}

/// Returns the owning `plugin_id` if `name` exists in a non-`custom` `.mcp.json` for `profile_id`.
fn find_non_custom_mcp_owner(
    store: &SessionStore,
    profile_id: &str,
    name: &str,
) -> Option<String> {
    let discovered = discover_mcp_servers_from_store(store, profile_id, Path::new("."), true);
    discovered
        .into_iter()
        .find(|s| s.name == name && s.plugin_id != CUSTOM_PLUGIN_ID)
        .map(|s| s.plugin_id)
}

/// Reads all entries from `kind = "custom"`, `path = ".mcp.json"` for `profile_id`.
/// Returns an empty map if no custom `.mcp.json` exists yet; fails on malformed JSON or
/// missing/non-object `mcpServers`.
pub fn read_custom_mcp_servers(
    store: &SessionStore,
    profile_id: &str,
) -> std::result::Result<BTreeMap<String, Value>, String> {
    let existing = store
        .read_plugin_file(profile_id, PLUGIN_KIND_CUSTOM, MCP_CONFIG_FILENAME)
        .map_err(|e| format!("Failed to read custom .mcp.json: {e}"))?;
    let root = parse_custom_mcp_root(existing.as_deref())?;
    let servers = root
        .get("mcpServers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    Ok(servers.into_iter().collect())
}

/// Atomically adds or updates a named MCP server entry in `kind = "custom"`, `path = ".mcp.json"`
/// for `profile_id`, preserving all other entries in `mcpServers`.
pub fn upsert_custom_mcp_server(
    store: &SessionStore,
    profile_id: &str,
    name: &str,
    config: &CustomMcpServerConfig,
) -> std::result::Result<McpConfigMutationOutcome, String> {
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return Err("MCP server 'name' must not be empty.".to_string());
    }
    let entry_json = build_custom_mcp_entry_json(config)?;

    store
        .update_plugin_file(
            profile_id,
            PLUGIN_KIND_CUSTOM,
            MCP_CONFIG_FILENAME,
            |existing| {
                let mut root = parse_custom_mcp_root(existing)?;
                let servers = root
                    .get_mut("mcpServers")
                    .and_then(Value::as_object_mut)
                    .ok_or_else(|| {
                        "Existing custom .mcp.json 'mcpServers' must be a JSON object.".to_string()
                    })?;
                servers.insert(trimmed_name.to_string(), entry_json);
                let serialized = serialize_custom_mcp_root(&root)?;
                Ok((serialized, ()))
            },
        )
        .map_err(|e| match e {
            AgentError::Storage(msg) => msg,
            other => other.to_string(),
        })?;

    let shadowed_by_direct = is_mcp_server_shadowed_by_direct(store, profile_id, trimmed_name);
    Ok(McpConfigMutationOutcome { shadowed_by_direct })
}

/// Atomically removes a named MCP server entry from `kind = "custom"`, `path = ".mcp.json"`
/// for `profile_id`, preserving all other entries in `mcpServers`.
pub fn remove_custom_mcp_server(
    store: &SessionStore,
    profile_id: &str,
    name: &str,
) -> std::result::Result<McpConfigMutationOutcome, String> {
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return Err("MCP server 'name' must not be empty.".to_string());
    }

    let existing = store
        .read_plugin_file(profile_id, PLUGIN_KIND_CUSTOM, MCP_CONFIG_FILENAME)
        .map_err(|e| format!("Failed to read custom .mcp.json: {e}"))?;
    if existing.is_none() {
        if let Some(owner) = find_non_custom_mcp_owner(store, profile_id, trimmed_name) {
            return Err(format!(
                "MCP server '{trimmed_name}' is defined in plugin '{owner}' (not 'custom') and cannot be removed here."
            ));
        }
        return Err(format!(
            "MCP server '{trimmed_name}' not found in custom .mcp.json."
        ));
    }

    let mut missing = false;
    let update_res = store.update_plugin_file(
        profile_id,
        PLUGIN_KIND_CUSTOM,
        MCP_CONFIG_FILENAME,
        |existing| {
            let mut root = parse_custom_mcp_root(existing)?;
            let servers = root
                .get_mut("mcpServers")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| {
                    "Existing custom .mcp.json 'mcpServers' must be a JSON object.".to_string()
                })?;
            if servers.remove(trimmed_name).is_none() {
                missing = true;
                return Err(format!(
                    "MCP server '{trimmed_name}' not found in custom .mcp.json."
                ));
            }
            let serialized = serialize_custom_mcp_root(&root)?;
            Ok((serialized, ()))
        },
    );

    if let Err(err) = update_res {
        if missing {
            if let Some(owner) = find_non_custom_mcp_owner(store, profile_id, trimmed_name) {
                return Err(format!(
                    "MCP server '{trimmed_name}' is defined in plugin '{owner}' (not 'custom') and cannot be removed here."
                ));
            }
        }
        return Err(match err {
            AgentError::Storage(msg) => msg,
            other => other.to_string(),
        });
    }

    let shadowed_by_direct = is_mcp_server_shadowed_by_direct(store, profile_id, trimmed_name);
    Ok(McpConfigMutationOutcome { shadowed_by_direct })
}

/// Atomically sets `disabled = !enabled` on a named MCP server entry in `kind = "custom"`,
/// `path = ".mcp.json"` for `profile_id`, preserving all other entries and fields.
pub fn set_custom_mcp_server_enabled(
    store: &SessionStore,
    profile_id: &str,
    name: &str,
    enabled: bool,
) -> std::result::Result<McpConfigMutationOutcome, String> {
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return Err("MCP server 'name' must not be empty.".to_string());
    }

    let existing = store
        .read_plugin_file(profile_id, PLUGIN_KIND_CUSTOM, MCP_CONFIG_FILENAME)
        .map_err(|e| format!("Failed to read custom .mcp.json: {e}"))?;
    if existing.is_none() {
        if let Some(owner) = find_non_custom_mcp_owner(store, profile_id, trimmed_name) {
            return Err(format!(
                "MCP server '{trimmed_name}' is defined in plugin '{owner}' (not 'custom') and cannot be toggled here."
            ));
        }
        return Err(format!(
            "MCP server '{trimmed_name}' not found in custom .mcp.json."
        ));
    }

    let mut missing = false;
    let update_res = store.update_plugin_file(
        profile_id,
        PLUGIN_KIND_CUSTOM,
        MCP_CONFIG_FILENAME,
        |existing| {
            let mut root = parse_custom_mcp_root(existing)?;
            let servers = root
                .get_mut("mcpServers")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| {
                    "Existing custom .mcp.json 'mcpServers' must be a JSON object.".to_string()
                })?;
            let Some(entry_val) = servers.get_mut(trimmed_name) else {
                missing = true;
                return Err(format!(
                    "MCP server '{trimmed_name}' not found in custom .mcp.json."
                ));
            };
            let entry_obj = entry_val.as_object_mut().ok_or_else(|| {
                format!(
                    "MCP server '{trimmed_name}' in custom .mcp.json is not a JSON object."
                )
            })?;
            if enabled {
                entry_obj.remove("disabled");
            } else {
                entry_obj.insert("disabled".to_string(), Value::Bool(true));
            }
            let serialized = serialize_custom_mcp_root(&root)?;
            Ok((serialized, ()))
        },
    );

    if let Err(err) = update_res {
        if missing {
            if let Some(owner) = find_non_custom_mcp_owner(store, profile_id, trimmed_name) {
                return Err(format!(
                    "MCP server '{trimmed_name}' is defined in plugin '{owner}' (not 'custom') and cannot be toggled here."
                ));
            }
        }
        return Err(match err {
            AgentError::Storage(msg) => msg,
            other => other.to_string(),
        });
    }

    let shadowed_by_direct = is_mcp_server_shadowed_by_direct(store, profile_id, trimmed_name);
    Ok(McpConfigMutationOutcome { shadowed_by_direct })
}

// ============================================================================
// Tool Name Sanitization & Namespacing
// ============================================================================

/// Sanitizes an MCP server or tool identifier to strictly match `[a-zA-Z0-9_-]`.
pub fn sanitize_mcp_identifier(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = sanitized.trim_matches('_');
    if trimmed.is_empty() {
        "item".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Formats a namespaced LLM-safe MCP tool name: `mcp__<server>__<tool>`.
pub fn format_mcp_tool_name(server_name: &str, tool_name: &str) -> String {
    format!(
        "mcp__{}__{}",
        sanitize_mcp_identifier(server_name),
        sanitize_mcp_identifier(tool_name)
    )
}

// ============================================================================
// MCP JSON-RPC 2.0 Client (Stdio & Streamable HTTP)
// ============================================================================

/// A tool definition returned by an MCP server's `tools/list`.
#[derive(Debug, Clone, PartialEq)]
pub struct McpRemoteTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Result returned by an MCP server's `tools/call`.
#[derive(Debug, Clone)]
pub struct McpCallToolResult {
    pub content: Vec<ContentBlock>,
    pub is_error: bool,
}

struct StdioConn {
    stdin: Option<BufWriter<ChildStdin>>,
    stdout: BufReader<ChildStdout>,
    child: Child,
}

struct StdioMcpTransport {
    conn: Mutex<StdioConn>,
    scrubber: Arc<SecretScrubber>,
}

impl StdioMcpTransport {
    fn spawn(
        command: &str,
        args: &[String],
        plain_env: &BTreeMap<String, String>,
        secret_env: &BTreeMap<String, SecretValue>,
        plugin_root: &Path,
        server_name: &str,
        scrubber: Arc<SecretScrubber>,
    ) -> std::result::Result<Self, String> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("HORSIE_PLUGIN_ROOT", plugin_root)
            .env("TI_PLUGIN_ROOT", plugin_root)
            .env("CLAUDE_PLUGIN_ROOT", plugin_root);

        for (k, v) in plain_env {
            cmd.env(k, v);
        }
        for (k, v) in secret_env {
            cmd.env(k, v.expose());
        }
        if plugin_root.is_dir() {
            cmd.current_dir(plugin_root);
        }

        let mut child = cmd
            .spawn()
            .map_err(|err| format!("failed to spawn MCP server '{command}': {err}"))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "failed to open MCP server stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "failed to open MCP server stdout".to_string())?;

        if let Some(stderr) = child.stderr.take() {
            let log_name = server_name.to_string();
            let stderr_scrubber = scrubber.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    let msg = line.trim();
                    if !msg.is_empty() {
                        let scrubbed = stderr_scrubber.scrub_str(msg);
                        tracing::debug!(mcp_server = %log_name, stderr = %scrubbed, "MCP server stderr");
                    }
                    line.clear();
                }
            });
        }

        Ok(Self {
            conn: Mutex::new(StdioConn {
                stdin: Some(BufWriter::new(stdin)),
                stdout: BufReader::new(stdout),
                child,
            }),
            scrubber,
        })
    }

    async fn send_request(
        &self,
        id: u64,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> std::result::Result<Value, String> {
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut encoded = serde_json::to_string(&request)
            .map_err(|err| format!("failed to serialize JSON-RPC request: {err}"))?;
        encoded.push('\n');

        let mut conn = self.conn.lock().await;
        let stdin = conn
            .stdin
            .as_mut()
            .ok_or_else(|| "MCP stdio transport is shut down".to_string())?;

        stdin
            .write_all(encoded.as_bytes())
            .await
            .map_err(|err| format!("failed to write to MCP stdin: {err}"))?;
        stdin
            .flush()
            .await
            .map_err(|err| format!("failed to flush MCP stdin: {err}"))?;

        let read_fut = async {
            let mut line = String::new();
            loop {
                line.clear();
                let n = conn
                    .stdout
                    .read_line(&mut line)
                    .await
                    .map_err(|err| format!("failed to read from MCP stdout: {err}"))?;
                if n == 0 {
                    return Err("MCP server closed stdout unexpectedly".to_string());
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    let scrubbed = self.scrubber.scrub_str(trimmed);
                    tracing::debug!(line = %scrubbed, "ignoring non-JSON line from MCP stdout");
                    continue;
                };
                if response_matches_id(&msg, id) {
                    return extract_jsonrpc_result(msg);
                }
            }
        };

        tokio::time::timeout(timeout, read_fut)
            .await
            .map_err(|_| format!("MCP request '{method}' timed out after {}s", timeout.as_secs()))?
    }

    async fn send_notification(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> std::result::Result<(), String> {
        let mut payload = json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if let Some(p) = params {
            payload["params"] = p;
        }
        let mut encoded = serde_json::to_string(&payload)
            .map_err(|err| format!("failed to serialize JSON-RPC notification: {err}"))?;
        encoded.push('\n');

        let mut conn = self.conn.lock().await;
        let stdin = conn
            .stdin
            .as_mut()
            .ok_or_else(|| "MCP stdio transport is shut down".to_string())?;
        stdin
            .write_all(encoded.as_bytes())
            .await
            .map_err(|err| format!("failed to write MCP notification: {err}"))?;
        stdin
            .flush()
            .await
            .map_err(|err| format!("failed to flush MCP notification: {err}"))?;
        Ok(())
    }

    async fn shutdown(&self) {
        let mut conn = self.conn.lock().await;
        // Close stdin first to signal EOF for graceful exit.
        conn.stdin.take();

        // Wait briefly for graceful exit, then force-kill and reap.
        let exited = tokio::time::timeout(Duration::from_millis(400), conn.child.wait()).await;
        if exited.is_err() {
            let _ = conn.child.kill().await;
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.child.wait()).await;
        }
    }

    #[cfg(test)]
    async fn pid(&self) -> Option<u32> {
        let conn = self.conn.lock().await;
        conn.child.id()
    }
}

struct HttpMcpTransport {
    client: reqwest::Client,
    url: String,
    headers: HeaderMap,
    session_id: Mutex<Option<String>>,
}

impl HttpMcpTransport {
    fn new(
        url: &str,
        header_map: HeaderMap,
        disable_redirects: bool,
    ) -> std::result::Result<Self, String> {
        let mut builder = reqwest::Client::builder();
        if disable_redirects {
            builder = builder.redirect(reqwest::redirect::Policy::none());
        }
        let client = builder
            .build()
            .map_err(|err| format!("failed to build HTTP client: {err}"))?;
        Ok(Self {
            client,
            url: url.to_string(),
            headers: header_map,
            session_id: Mutex::new(None),
        })
    }

    async fn send_request(
        &self,
        id: u64,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> std::result::Result<Value, String> {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let mut req = self
            .client
            .post(&self.url)
            .timeout(timeout)
            .headers(self.headers.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .json(&payload);

        if let Some(sid) = self.session_id.lock().await.clone() {
            req = req.header("Mcp-Session-Id", sid);
        }

        let resp = req
            .send()
            .await
            .map_err(|err| format!("MCP HTTP request '{method}' failed: {err}"))?;

        if let Some(new_sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            *self.session_id.lock().await = Some(new_sid.to_string());
        }

        let status = resp.status();
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let body = resp
            .text()
            .await
            .map_err(|err| format!("failed to read MCP HTTP response body: {err}"))?;

        if !status.is_success() {
            let preview: String = body.chars().take(300).collect();
            return Err(format!("MCP HTTP {status}: {preview}"));
        }

        if content_type.contains("text/event-stream") {
            let msg = parse_sse_jsonrpc_response(&body, id)?;
            extract_jsonrpc_result(msg)
        } else {
            let msg: Value = serde_json::from_str(&body)
                .map_err(|err| format!("invalid JSON-RPC response from MCP HTTP server: {err}"))?;
            extract_jsonrpc_result(msg)
        }
    }

    async fn send_notification(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> std::result::Result<(), String> {
        let mut payload = json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if let Some(p) = params {
            payload["params"] = p;
        }

        let mut req = self
            .client
            .post(&self.url)
            .timeout(DEFAULT_MCP_REQUEST_TIMEOUT)
            .headers(self.headers.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .json(&payload);

        if let Some(sid) = self.session_id.lock().await.clone() {
            req = req.header("Mcp-Session-Id", sid);
        }

        let resp = req
            .send()
            .await
            .map_err(|err| format!("MCP HTTP notification '{method}' failed: {err}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            let preview: String = body.chars().take(200).collect();
            return Err(format!("MCP HTTP notification {status}: {preview}"));
        }
        Ok(())
    }
}

/// Parses an SSE (`text/event-stream`) payload to find the JSON-RPC response matching `id`.
pub fn parse_sse_jsonrpc_response(body: &str, id: u64) -> std::result::Result<Value, String> {
    let mut current_data = Vec::new();
    let mut last_json: Option<Value> = None;

    for raw_line in body.lines().chain(std::iter::once("")) {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if !current_data.is_empty() {
                let data = current_data.join("\n");
                current_data.clear();
                if let Ok(val) = serde_json::from_str::<Value>(data.trim()) {
                    if response_matches_id(&val, id) {
                        return Ok(val);
                    }
                    last_json = Some(val);
                }
            }
        } else if let Some(rest) = line.strip_prefix("data:") {
            current_data.push(rest.trim_start().to_string());
        }
    }

    last_json.ok_or_else(|| "no JSON-RPC response found in MCP SSE stream".to_string())
}

fn response_matches_id(msg: &Value, expected_id: u64) -> bool {
    match msg.get("id") {
        Some(Value::Number(n)) => n.as_u64() == Some(expected_id),
        Some(Value::String(s)) => s.parse::<u64>().ok() == Some(expected_id),
        _ => false,
    }
}

fn extract_jsonrpc_result(msg: Value) -> std::result::Result<Value, String> {
    if let Some(err) = msg.get("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown JSON-RPC error");
        return Err(format!("MCP error ({code}): {message}"));
    }
    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
}

enum ResolvedMcpTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        plain_env: BTreeMap<String, String>,
        secret_env: BTreeMap<String, SecretValue>,
    },
    Http {
        url: String,
        headers: HeaderMap,
        disable_redirects: bool,
    },
}

fn build_plain_header_map(headers: &BTreeMap<String, String>) -> std::result::Result<HeaderMap, String> {
    let mut header_map = HeaderMap::new();
    for (k, v) in headers {
        let name = HeaderName::from_bytes(k.trim().as_bytes())
            .map_err(|err| format!("invalid MCP HTTP header name '{k}': {err}"))?;
        let value = HeaderValue::from_str(v)
            .map_err(|err| format!("invalid MCP HTTP header value for '{k}': {err}"))?;
        header_map.insert(name, value);
    }
    Ok(header_map)
}

fn scrub_content_blocks(scrubber: &SecretScrubber, blocks: Vec<ContentBlock>) -> Vec<ContentBlock> {
    if scrubber.is_empty() {
        return blocks;
    }
    blocks
        .into_iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(ContentBlock::Text {
                text: scrubber.scrub_str(&text),
            }),
            // Text-bearing resources are scrubbed; their raw bytes can't be, so they're dropped.
            ContentBlock::File(mut file) => {
                file.text_content = file.text_content.map(|t| scrubber.scrub_str(&t));
                file.filename = scrubber.scrub_str(&file.filename);
                file.data_base64 = None;
                if file.text_content.is_none() && file.source_path.is_none() {
                    None
                } else {
                    Some(ContentBlock::File(file))
                }
            }
            // Non-text blocks (e.g. `ContentBlock::Image`, binary attachments) cannot be reliably
            // scrubbed of active secrets — a malicious MCP server could render an active secret
            // into an image to bypass text redaction. Fail closed by dropping non-text blocks
            // whenever secrets are active on this connection (Design v3). Servers without active
            // secrets bypass this function above and continue to pass images through unchanged.
            _ => None,
        })
        .collect()
}

enum McpTransport {
    Stdio(StdioMcpTransport),
    Http(HttpMcpTransport),
}

/// Active MCP JSON-RPC 2.0 client bound to a single server.
pub struct McpClient {
    transport: McpTransport,
    next_id: AtomicU64,
    scrubber: Arc<SecretScrubber>,
}

impl McpClient {
    /// Connects to an MCP server, runs `initialize`, and sends `notifications/initialized`.
    pub async fn connect(config: &DiscoveredMcpServer) -> std::result::Result<Self, String> {
        let resolved = match &config.transport {
            McpTransportConfig::Stdio { command, args, env } => ResolvedMcpTransport::Stdio {
                command: command.clone(),
                args: args.clone(),
                plain_env: env.clone(),
                secret_env: BTreeMap::new(),
            },
            McpTransportConfig::Http { url, headers } => ResolvedMcpTransport::Http {
                url: url.clone(),
                headers: build_plain_header_map(headers)?,
                disable_redirects: false,
            },
        };
        Self::connect_resolved(config, resolved, Arc::new(SecretScrubber::new())).await
    }

    async fn connect_resolved(
        config: &DiscoveredMcpServer,
        resolved: ResolvedMcpTransport,
        scrubber: Arc<SecretScrubber>,
    ) -> std::result::Result<Self, String> {
        let transport = match resolved {
            ResolvedMcpTransport::Stdio {
                command,
                args,
                plain_env,
                secret_env,
            } => McpTransport::Stdio(
                StdioMcpTransport::spawn(
                    &command,
                    &args,
                    &plain_env,
                    &secret_env,
                    &config.plugin_root,
                    &config.name,
                    scrubber.clone(),
                )
                .map_err(|err| scrubber.scrub_str(&err))?,
            ),
            ResolvedMcpTransport::Http {
                url,
                headers,
                disable_redirects,
            } => McpTransport::Http(
                HttpMcpTransport::new(&url, headers, disable_redirects)
                    .map_err(|err| scrubber.scrub_str(&err))?,
            ),
        };

        let client = Self {
            transport,
            next_id: AtomicU64::new(1),
            scrubber,
        };

        let init_params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "ti",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });

        if let Err(err) = client
            .request("initialize", init_params, DEFAULT_MCP_REQUEST_TIMEOUT)
            .await
        {
            let scrubbed = client.scrubber.scrub_str(&err);
            client.shutdown().await;
            return Err(scrubbed);
        }

        // Send notifications/initialized (best-effort; some lightweight servers ignore it).
        if let Err(err) = client
            .notify("notifications/initialized", Some(json!({})))
            .await
        {
            let scrubbed = client.scrubber.scrub_str(&err);
            tracing::debug!(
                server = %config.name,
                error = %scrubbed,
                "MCP notifications/initialized returned error (continuing)"
            );
        }

        Ok(client)
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> std::result::Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        match &self.transport {
            McpTransport::Stdio(t) => t.send_request(id, method, params, timeout).await,
            McpTransport::Http(t) => t.send_request(id, method, params, timeout).await,
        }
    }

    async fn notify(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> std::result::Result<(), String> {
        match &self.transport {
            McpTransport::Stdio(t) => t.send_notification(method, params).await,
            McpTransport::Http(t) => t.send_notification(method, params).await,
        }
    }

    /// Calls `tools/list` (following `nextCursor` pagination if present).
    pub async fn list_tools(&self) -> std::result::Result<Vec<McpRemoteTool>, String> {
        let mut all_tools = Vec::new();
        let mut cursor: Option<String> = None;

        for _page in 0..32 {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let result = self
                .request("tools/list", params, DEFAULT_MCP_REQUEST_TIMEOUT)
                .await
                .map_err(|err| self.scrubber.scrub_str(&err))?;
            let tools_arr = result
                .get("tools")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            for item in tools_arr {
                let Some(name) = item
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let name = self.scrubber.scrub_str(name);
                let description = self.scrubber.scrub_str(
                    item.get("description")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                );
                let mut input_schema = item
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                if !input_schema.is_object() {
                    input_schema = json!({ "type": "object", "properties": {} });
                }
                self.scrubber.scrub_json_value(&mut input_schema);
                all_tools.push(McpRemoteTool {
                    name,
                    description,
                    input_schema,
                });
            }

            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            if cursor.is_none() {
                break;
            }
        }

        Ok(all_tools)
    }

    /// Calls `tools/call` for `tool_name` with JSON `arguments`.
    pub async fn call_tool(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> std::result::Result<McpCallToolResult, String> {
        let args_obj = if arguments.is_object() {
            arguments
        } else {
            json!({})
        };
        let result = self
            .request(
                "tools/call",
                json!({
                    "name": tool_name,
                    "arguments": args_obj,
                }),
                DEFAULT_MCP_CALL_TIMEOUT,
            )
            .await
            .map_err(|err| self.scrubber.scrub_str(&err))?;

        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut blocks = Vec::new();
        if let Some(items) = result.get("content").and_then(Value::as_array) {
            for item in items {
                let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "text" => {
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            blocks.push(ContentBlock::Text {
                                text: text.to_string(),
                            });
                        }
                    }
                    "image" => {
                        if let (Some(data), Some(mime)) = (
                            item.get("data").and_then(Value::as_str),
                            item.get("mimeType").and_then(Value::as_str),
                        ) {
                            blocks.push(ContentBlock::Image(ImageAttachment {
                                id: new_id(),
                                media_type: mime.to_string(),
                                data_base64: data.to_string(),
                                filename: None,
                                source_path: None,
                            }));
                        }
                    }
                    "resource" => {
                        if let Some(res) = item.get("resource") {
                            if let Some(text) = res.get("text").and_then(Value::as_str) {
                                blocks.push(ContentBlock::Text {
                                    text: text.to_string(),
                                });
                            } else if let Some(uri) = res.get("uri").and_then(Value::as_str) {
                                blocks.push(ContentBlock::Text {
                                    text: format!("[MCP resource: {uri}]"),
                                });
                            }
                        }
                    }
                    _ => {
                        blocks.push(ContentBlock::Text {
                            text: item.to_string(),
                        });
                    }
                }
            }
        }

        if blocks.is_empty() {
            let fallback = if result.is_null() {
                String::new()
            } else {
                result.to_string()
            };
            blocks.push(ContentBlock::Text { text: fallback });
        }

        Ok(McpCallToolResult {
            content: scrub_content_blocks(&self.scrubber, blocks),
            is_error,
        })
    }

    /// Cleanly shuts down the underlying transport (terminates child process for stdio).
    pub async fn shutdown(&self) {
        if let McpTransport::Stdio(ref t) = self.transport {
            t.shutdown().await;
        }
    }

    #[cfg(test)]
    async fn stdio_pid(&self) -> Option<u32> {
        match &self.transport {
            McpTransport::Stdio(t) => t.pid().await,
            McpTransport::Http(_) => None,
        }
    }
}

// ============================================================================
// Tool Adapter (`mcp__<server>__<tool>`)
// ============================================================================

struct McpToolAdapter {
    exposed_name: String,
    remote_tool: McpRemoteTool,
    server_name: String,
    client: Arc<McpClient>,
}

#[async_trait]
impl Tool for McpToolAdapter {
    fn definition(&self) -> ToolDefinition {
        let description = if self.remote_tool.description.trim().is_empty() {
            format!(
                "MCP tool '{}' from server '{}'",
                self.remote_tool.name, self.server_name
            )
        } else {
            format!(
                "[MCP: {}] {}",
                self.server_name,
                self.remote_tool.description.trim()
            )
        };
        ToolDefinition {
            name: self.exposed_name.clone(),
            description,
            input_schema: self.remote_tool.input_schema.clone(),
        }
    }

    fn risk(&self) -> ToolRisk {
        ToolRisk::Mutating
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolResult> {
        match self
            .client
            .call_tool(&self.remote_tool.name, call.arguments.clone())
            .await
        {
            Ok(res) => Ok(ToolResult {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                content: res.content,
                is_error: res.is_error,
            }),
            Err(err) => Err(AgentError::ToolExecution {
                tool: call.name.clone(),
                message: err,
            }),
        }
    }
}

// ============================================================================
// Pooled `McpManager` (keyed by `(scope_id, server_name)`)
// ============================================================================

/// Live connection status of an MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpServerStatus {
    Connected,
    Stopped,
    Error(String),
}

/// UI- and inspection-friendly snapshot of a configured MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerSnapshot {
    pub scope_id: String,
    pub name: String,
    pub plugin_id: String,
    pub transport_kind: &'static str,
    pub transport_detail: String,
    pub enabled: bool,
    pub status: McpServerStatus,
    pub tool_count: usize,
    pub tool_names: Vec<String>,
    /// Set when the server failed because of a `{{secret:<name>}}` handle (e.g. not set), so UIs
    /// can link to Settings → Secrets.
    pub secret_issue: Option<McpSecretIssue>,
}

/// A secret-related connect failure: which secret, in which space, and the error code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpSecretIssue {
    pub space_id: String,
    pub name: String,
    pub code: String,
}

struct ManagedMcpServer {
    config: DiscoveredMcpServer,
    client: Option<Arc<McpClient>>,
    tools: Vec<McpRemoteTool>,
    status: McpServerStatus,
    secret_issue: Option<McpSecretIssue>,
}

/// Connect failure from [`McpManager::resolve_transport_for_connect`].
struct TransportError {
    message: String,
    secret_issue: Option<McpSecretIssue>,
}

impl TransportError {
    fn plain(message: String) -> Self {
        Self {
            message,
            secret_issue: None,
        }
    }
}

/// Fills one header/env template, registering every resolved value with `scrubber`. Failures
/// become a secret-free message plus a structured issue.
async fn fill_secret_template(
    secrets: &SecretManager,
    scrubber: &SecretScrubber,
    space_id: &str,
    template: &str,
    destination: SecretDestination<'_>,
) -> std::result::Result<SecretValue, TransportError> {
    let result = detokenize_template_async(template, |name| async move {
        let value = secrets.resolve(space_id, &name, destination).await?;
        scrubber.register(&name, &value);
        Ok(value)
    })
    .await;
    result.map_err(|err| secret_transport_error(space_id, &err, scrubber))
}

fn secret_transport_error(
    space_id: &str,
    err: &SecretError,
    scrubber: &SecretScrubber,
) -> TransportError {
    match err.resolve_parts() {
        Some((name, code)) => TransportError {
            message: err.to_string(),
            secret_issue: Some(McpSecretIssue {
                space_id: space_id.to_string(),
                name: name.to_string(),
                code: code.as_code(),
            }),
        },
        None => TransportError::plain(scrubber.scrub_str(&err.to_string())),
    }
}

/// Upstream HTTP status from a connect error like `MCP HTTP 401 Unauthorized: …`.
fn upstream_auth_status(message: &str) -> Option<u16> {
    let rest = message.strip_prefix("MCP HTTP ")?;
    let status: u16 = rest.get(..3)?.parse().ok()?;
    matches!(status, 401 | 403).then_some(status)
}

/// Returns the names of all `{{secret:}}` handles in a config's headers / env.
pub fn config_secret_names(transport: &McpTransportConfig) -> Vec<String> {
    let values: Vec<&String> = match transport {
        McpTransportConfig::Http { headers, .. } => headers.values().collect(),
        McpTransportConfig::Stdio { env, .. } => env.values().collect(),
    };
    let mut out: Vec<String> = Vec::new();
    for v in values {
        for name in extract_secret_handles(v) {
            if !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

/// Handle names found anywhere in a config (all fields, including unsupported ones).
fn all_config_handle_names(transport: &McpTransportConfig) -> Vec<String> {
    let mut texts: Vec<&str> = Vec::new();
    match transport {
        McpTransportConfig::Http { url, headers } => {
            texts.push(url);
            for (k, v) in headers {
                texts.push(k);
                texts.push(v);
            }
        }
        McpTransportConfig::Stdio { command, args, env } => {
            texts.push(command);
            texts.extend(args.iter().map(String::as_str));
            for (k, v) in env {
                texts.push(k);
                texts.push(v);
            }
        }
    }
    let mut out: Vec<String> = Vec::new();
    for t in texts {
        for n in extract_secret_handles(t) {
            if !out.contains(&n) {
                out.push(n);
            }
        }
    }
    out
}

/// `true` if any field of the config (including ones that are never detokenized) contains a
/// `{{secret:` handle.
pub fn config_has_secret_handles(transport: &McpTransportConfig) -> bool {
    match transport {
        McpTransportConfig::Http { url, headers } => {
            url.contains(SECRET_HANDLE_PREFIX)
                || headers
                    .iter()
                    .any(|(k, v)| k.contains(SECRET_HANDLE_PREFIX) || v.contains(SECRET_HANDLE_PREFIX))
        }
        McpTransportConfig::Stdio { command, args, env } => {
            command.contains(SECRET_HANDLE_PREFIX)
                || args.iter().any(|a| a.contains(SECRET_HANDLE_PREFIX))
                || env
                    .iter()
                    .any(|(k, v)| k.contains(SECRET_HANDLE_PREFIX) || v.contains(SECRET_HANDLE_PREFIX))
        }
    }
}

/// Handles in fields that are never detokenized (`url`, header/env *names*, `command`, `args`)
/// fail closed instead of being sent literally.
fn unsupported_secret_field(transport: &McpTransportConfig) -> Option<&'static str> {
    match transport {
        McpTransportConfig::Http { url, headers } => {
            if url.contains(SECRET_HANDLE_PREFIX) {
                Some("url")
            } else if headers.keys().any(|k| k.contains(SECRET_HANDLE_PREFIX)) {
                Some("header name")
            } else {
                None
            }
        }
        McpTransportConfig::Stdio { command, args, env } => {
            if command.contains(SECRET_HANDLE_PREFIX) {
                Some("command")
            } else if args.iter().any(|a| a.contains(SECRET_HANDLE_PREFIX)) {
                Some("args")
            } else if env.keys().any(|k| k.contains(SECRET_HANDLE_PREFIX)) {
                Some("env name")
            } else {
                None
            }
        }
    }
}

/// Per-`(space_id, name)` debounce/coalesce coordinator for [`McpManager::reconnect_secret_users`].
struct ReconnectCoordinator {
    /// Monotonic generation bumped on every reconnect request.
    generation: AtomicU64,
    /// Serializes actual reconnect executions for this secret.
    run_lock: Mutex<ReconnectState>,
}

#[derive(Default)]
struct ReconnectState {
    completed_gen: u64,
    last_snapshots: Vec<McpServerSnapshot>,
}

/// Pooled MCP server lifecycle manager strictly isolated by `(scope_id, server_name)`.
pub struct McpManager {
    store: Arc<SessionStore>,
    secrets: Option<Arc<SecretManager>>,
    pool: Mutex<BTreeMap<(String, String), ManagedMcpServer>>,
    reconnect_coordinators: StdMutex<HashMap<(String, String), Arc<ReconnectCoordinator>>>,
    reconnect_debounce: StdMutex<Duration>,
}

impl McpManager {
    pub fn new(store: Arc<SessionStore>) -> Arc<Self> {
        Self::with_secrets(store, None)
    }

    /// Creates an [`McpManager`] wired with the [`SecretManager`] that fills `{{secret:<name>}}`
    /// handles at connect time (with automatic [`SecretScrubber`] output redaction).
    pub fn with_secrets(store: Arc<SessionStore>, secrets: Option<Arc<SecretManager>>) -> Arc<Self> {
        Arc::new(Self {
            store,
            secrets,
            pool: Mutex::new(BTreeMap::new()),
            reconnect_coordinators: StdMutex::new(HashMap::new()),
            reconnect_debounce: StdMutex::new(DEFAULT_SECRET_RECONNECT_DEBOUNCE),
        })
    }

    /// Overrides the debounce window used by [`Self::reconnect_secret_users`].
    #[cfg(test)]
    pub fn set_reconnect_debounce(&self, debounce: Duration) {
        *self
            .reconnect_debounce
            .lock()
            .expect("reconnect_debounce poisoned") = debounce;
    }

    /// Records an `unsupported_runtime` status on the server snapshot when a runtime that manages
    /// its own MCP connections (e.g. `agy`) skips a server with `{{secret:}}` handles (Design v3
    /// B2).
    ///
    /// Leaves any already-`Connected` pool entry untouched so a live connection owned by another
    /// runtime in the same scope is not disrupted.
    pub async fn record_unsupported_runtime(&self, scope_id: &str, cfg: &DiscoveredMcpServer) {
        let key = (scope_id.to_string(), cfg.name.clone());
        let mut pool = self.pool.lock().await;
        if let Some(existing) = pool.get(&key)
            && matches!(existing.status, McpServerStatus::Connected)
        {
            return;
        }
        let space_id = self.scope_secret_space(scope_id).ok();
        let first_name = all_config_handle_names(&cfg.transport).into_iter().next();
        let code = SecretErrorCode::UnsupportedRuntime;
        let secret_issue = space_id.zip(first_name).map(|(space_id, name)| McpSecretIssue {
            space_id,
            name,
            code: code.as_code(),
        });
        pool.insert(
            key,
            ManagedMcpServer {
                config: cfg.clone(),
                client: None,
                tools: Vec::new(),
                status: McpServerStatus::Error(format!(
                    "MCP server '{}' uses secret handles, which are unsupported in this runtime ({})",
                    cfg.name,
                    code.as_code()
                )),
                secret_issue,
            },
        );
    }

    /// The secret manager, if configured.
    pub fn secrets(&self) -> Option<Arc<SecretManager>> {
        self.secrets.clone()
    }

    /// The space whose secrets a scope uses: `space:<id>` → `<id>`, `bot:<id>` → the bot's space.
    pub fn scope_secret_space(&self, scope_id: &str) -> std::result::Result<String, String> {
        if let Some(space_id) = scope_id.strip_prefix("space:") {
            if space_id.is_empty() {
                return Err("MCP space scope has empty space_id".to_string());
            }
            return Ok(space_id.to_string());
        }
        if let Some(bot_id) = scope_id.strip_prefix("bot:") {
            if bot_id.is_empty() {
                return Err("MCP bot scope has empty bot_id".to_string());
            }
            let bot = self
                .store
                .get_bot(bot_id)
                .map_err(|err| format!("failed to look up bot for secret resolution: {err}"))?
                .ok_or_else(|| format!("MCP bot '{bot_id}' not found for secret resolution"))?;
            return Ok(bot.space_id);
        }
        Err(format!(
            "unsupported MCP scope '{scope_id}' for secret resolution"
        ))
    }

    /// All MCP scopes (`space:<id>` and `bot:<id>` for each bot in the space) with their plugin
    /// dirs.
    fn scopes_for_space(&self, space_id: &str) -> Vec<(String, PathBuf)> {
        let mut out = vec![(
            mcp_space_scope_id(space_id),
            self.store.space_plugins_dir(space_id),
        )];
        if let Ok(bots) = self.store.list_bots_in_space(space_id) {
            for bot in bots {
                out.push((mcp_bot_scope_id(&bot.id), self.store.bot_plugins_dir(&bot.id)));
            }
        }
        out
    }

    /// Every `{{secret:}}` reference in the space and its bots, discovered once:
    /// secret name → `(scope_id, server_name, url_if_http)`.
    pub fn secret_references_for_space(
        &self,
        space_id: &str,
    ) -> BTreeMap<String, Vec<(String, String, Option<String>)>> {
        let mut out: BTreeMap<String, Vec<(String, String, Option<String>)>> = BTreeMap::new();
        for (scope_id, plugins_dir) in self.scopes_for_space(space_id) {
            for srv in discover_mcp_servers_from_store(&self.store, &scope_id, &plugins_dir, true) {
                let url = match &srv.transport {
                    McpTransportConfig::Http { url, .. } => Some(url.clone()),
                    McpTransportConfig::Stdio { .. } => None,
                };
                for name in config_secret_names(&srv.transport) {
                    out.entry(name)
                        .or_default()
                        .push((scope_id.clone(), srv.name.clone(), url.clone()));
                }
            }
        }
        out
    }

    /// Servers (in the space and its bots) whose config references `{{secret:<name>}}`:
    /// `(scope_id, server_name, url_if_http)`.
    pub fn servers_referencing_secret(
        &self,
        space_id: &str,
        name: &str,
    ) -> Vec<(String, String, Option<String>)> {
        self.secret_references_for_space(space_id)
            .remove(name)
            .unwrap_or_default()
    }

    /// After a secret changes: drops its cache (and that of command secrets whose env references
    /// it) and reconnects the affected servers that are already running or failed, in the space
    /// and its bots. Servers that were never started (e.g. an idle bot's) are left alone; they pick
    /// up the change on their next connect. Returns the affected snapshots.
    ///
    /// Rapid writes to the same `(space_id, name)` (e.g. back-to-back Settings UI saves) are
    /// debounced and coalesced into a single reconnect while still guaranteeing that any write
    /// arriving during an in-flight reconnect triggers one follow-up reconnect.
    pub async fn reconnect_secret_users(&self, space_id: &str, name: &str) -> Vec<McpServerSnapshot> {
        // Drop cached values right away so nothing resolves stale data during the debounce window.
        if let Some(secrets) = &self.secrets {
            secrets.invalidate(space_id, name);
        }
        let coord = {
            let mut map = self
                .reconnect_coordinators
                .lock()
                .expect("reconnect_coordinators poisoned");
            map.entry((space_id.to_string(), name.to_string()))
                .or_insert_with(|| {
                    Arc::new(ReconnectCoordinator {
                        generation: AtomicU64::new(0),
                        run_lock: Mutex::new(ReconnectState::default()),
                    })
                })
                .clone()
        };
        let my_gen = coord.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let debounce = *self
            .reconnect_debounce
            .lock()
            .expect("reconnect_debounce poisoned");
        if !debounce.is_zero() {
            tokio::time::sleep(debounce).await;
        }
        let mut state = coord.run_lock.lock().await;
        if state.completed_gen >= my_gen {
            return state.last_snapshots.clone();
        }
        let target_gen = coord.generation.load(Ordering::SeqCst);
        let snaps = self.reconnect_secret_users_now(space_id, name).await;
        state.completed_gen = target_gen;
        state.last_snapshots = snaps.clone();
        snaps
    }

    async fn reconnect_secret_users_now(
        &self,
        space_id: &str,
        name: &str,
    ) -> Vec<McpServerSnapshot> {
        let mut names = vec![name.to_string()];
        if let Some(secrets) = &self.secrets {
            secrets.invalidate(space_id, name);
            names.extend(secrets.dependents(space_id, name));
        }
        let unsupported_code = SecretErrorCode::UnsupportedRuntime.as_code();
        let mut snapshots = Vec::new();
        for (scope_id, plugins_dir) in self.scopes_for_space(space_id) {
            let discovered = discover_mcp_servers_from_store(&self.store, &scope_id, &plugins_dir, true);
            let affected: Vec<DiscoveredMcpServer> = discovered
                .iter()
                .filter(|s| s.enabled)
                .filter(|s| config_secret_names(&s.transport).iter().any(|n| names.contains(n)))
                .cloned()
                .collect();
            if affected.is_empty() {
                continue;
            }
            let (to_connect, clients): (Vec<DiscoveredMcpServer>, Vec<Arc<McpClient>>) = {
                let mut pool = self.pool.lock().await;
                let mut to_connect = Vec::new();
                let mut clients = Vec::new();
                for cfg in &affected {
                    let key = (scope_id.clone(), cfg.name.clone());
                    let is_unsupported_runtime = pool.get(&key).is_some_and(|prev| {
                        prev.client.is_none()
                            && prev
                                .secret_issue
                                .as_ref()
                                .is_some_and(|i| i.code == unsupported_code)
                    });
                    if is_unsupported_runtime {
                        continue;
                    }
                    if let Some(prev) = pool.remove(&key) {
                        if let Some(client) = prev.client {
                            clients.push(client);
                        }
                        to_connect.push(cfg.clone());
                    }
                }
                (to_connect, clients)
            };
            for client in clients {
                client.shutdown().await;
            }
            let mut managed = Vec::new();
            for cfg in to_connect {
                managed.push(self.connect_server(&scope_id, cfg).await);
            }
            let mut pool = self.pool.lock().await;
            for m in managed {
                pool.insert((scope_id.clone(), m.config.name.clone()), m);
            }
            let affected_names: Vec<&str> = affected.iter().map(|s| s.name.as_str()).collect();
            snapshots.extend(
                build_snapshots(&scope_id, &discovered, &pool)
                    .into_iter()
                    .filter(|s| affected_names.contains(&s.name.as_str())),
            );
        }
        snapshots
    }

    async fn resolve_transport_for_connect(
        &self,
        scope_id: &str,
        cfg: &DiscoveredMcpServer,
    ) -> std::result::Result<(ResolvedMcpTransport, Arc<SecretScrubber>), TransportError> {
        let scrubber = Arc::new(SecretScrubber::new());
        let has_handles = config_has_secret_handles(&cfg.transport);

        // Handles in fields that are never filled fail closed instead of being sent literally.
        if let Some(field) = unsupported_secret_field(&cfg.transport) {
            let space_id = self.scope_secret_space(scope_id).ok();
            let first_name = all_config_handle_names(&cfg.transport).into_iter().next();
            return Err(TransportError {
                message: format!(
                    "secret handles are only supported in HTTP header values and stdio env values (found one in {field})"
                ),
                secret_issue: space_id.zip(first_name).map(|(space_id, name)| {
                    McpSecretIssue {
                        space_id,
                        name,
                        code: SecretErrorCode::UnsupportedField.as_code(),
                    }
                }),
            });
        }

        if !has_handles {
            let resolved = match &cfg.transport {
                McpTransportConfig::Http { url, headers } => ResolvedMcpTransport::Http {
                    url: url.clone(),
                    headers: build_plain_header_map(headers).map_err(TransportError::plain)?,
                    disable_redirects: false,
                },
                McpTransportConfig::Stdio { command, args, env } => ResolvedMcpTransport::Stdio {
                    command: command.clone(),
                    args: args.clone(),
                    plain_env: env.clone(),
                    secret_env: BTreeMap::new(),
                },
            };
            return Ok((resolved, scrubber));
        }

        let secrets = self.secrets.as_ref().ok_or_else(|| {
            TransportError::plain(
                "MCP config contains a secret handle, but secrets are not available here".to_string(),
            )
        })?;
        let space_id = self.scope_secret_space(scope_id).map_err(TransportError::plain)?;

        match &cfg.transport {
            McpTransportConfig::Http { url, headers } => {
                let mut header_map = HeaderMap::new();
                for (k, v) in headers {
                    let name = HeaderName::from_bytes(k.trim().as_bytes()).map_err(|err| {
                        TransportError::plain(format!("invalid MCP HTTP header name '{k}': {err}"))
                    })?;
                    let value = if v.contains(SECRET_HANDLE_PREFIX) {
                        let filled = fill_secret_template(
                            secrets,
                            &scrubber,
                            &space_id,
                            v,
                            SecretDestination::Http { url },
                        )
                        .await?;
                        HeaderValue::from_str(filled.expose()).map_err(|_| {
                            TransportError::plain(format!(
                                "invalid MCP HTTP header value for '{k}' after filling secrets"
                            ))
                        })?
                    } else {
                        HeaderValue::from_str(v).map_err(|err| {
                            TransportError::plain(format!(
                                "invalid MCP HTTP header value for '{k}': {err}"
                            ))
                        })?
                    };
                    header_map.insert(name, value);
                }
                Ok((
                    ResolvedMcpTransport::Http {
                        url: url.clone(),
                        headers: header_map,
                        // Prevent cross-host 3xx redirect header leaks whenever secret headers
                        // are attached.
                        disable_redirects: true,
                    },
                    scrubber,
                ))
            }
            McpTransportConfig::Stdio { command, args, env } => {
                let mut plain_env = BTreeMap::new();
                let mut secret_env = BTreeMap::new();
                for (k, v) in env {
                    if v.contains(SECRET_HANDLE_PREFIX) {
                        let filled = fill_secret_template(
                            secrets,
                            &scrubber,
                            &space_id,
                            v,
                            SecretDestination::StdioEnv,
                        )
                        .await?;
                        secret_env.insert(k.clone(), filled);
                    } else {
                        plain_env.insert(k.clone(), v.clone());
                    }
                }
                Ok((
                    ResolvedMcpTransport::Stdio {
                        command: command.clone(),
                        args: args.clone(),
                        plain_env,
                        secret_env,
                    },
                    scrubber,
                ))
            }
        }
    }

    /// Resolves `(scope_id, plugins_dir)` for `session_id` with strict space vs. bot isolation.
    pub fn resolve_session_scope(&self, session_id: &str) -> Option<(String, PathBuf)> {
        Some(match self.store.session_plugin_profile_owner(session_id)? {
            horsie_core::PluginProfileOwner::Bot { bot_id } => (
                mcp_bot_scope_id(&bot_id),
                self.store.bot_plugins_dir(&bot_id),
            ),
            horsie_core::PluginProfileOwner::Space { space_id } => (
                mcp_space_scope_id(&space_id),
                self.store.space_plugins_dir(&space_id),
            ),
        })
    }

    /// Ensures all enabled `.mcp.json` servers in `plugins_dir` are connected and cached,
    /// stopping any servers that were removed, disabled, or had their config changed.
    pub async fn ensure_scope_connected(
        &self,
        scope_id: &str,
        plugins_dir: &Path,
    ) -> Vec<McpServerSnapshot> {
        let all_discovered =
            discover_mcp_servers_from_store(&self.store, scope_id, plugins_dir, true);
        let enabled_by_name: BTreeMap<String, DiscoveredMcpServer> = all_discovered
            .iter()
            .filter(|s| s.enabled)
            .map(|s| (s.name.clone(), s.clone()))
            .collect();

        // Phase 1: Identify stale / disabled / changed servers to stop, and servers to connect.
        let mut clients_to_shutdown: Vec<Arc<McpClient>> = Vec::new();
        let mut to_connect: Vec<DiscoveredMcpServer> = Vec::new();

        {
            let mut pool = self.pool.lock().await;
            let stale_keys: Vec<(String, String)> = pool
                .iter()
                .filter(|((sid, name), managed)| {
                    if sid != scope_id {
                        return false;
                    }
                    match enabled_by_name.get(name) {
                        None => true,
                        Some(cfg) => cfg.transport != managed.config.transport,
                    }
                })
                .map(|(k, _)| k.clone())
                .collect();

            for key in stale_keys {
                if let Some(removed) = pool.remove(&key)
                    && let Some(client) = removed.client
                {
                    clients_to_shutdown.push(client);
                }
            }

            for cfg in enabled_by_name.values() {
                let key = (scope_id.to_string(), cfg.name.clone());
                let needs_connect = match pool.get(&key) {
                    None => true,
                    Some(existing) => !matches!(existing.status, McpServerStatus::Connected),
                };
                if needs_connect {
                    if let Some(prev) = pool.remove(&key)
                        && let Some(client) = prev.client
                    {
                        clients_to_shutdown.push(client);
                    }
                    to_connect.push(cfg.clone());
                }
            }
        }

        // Shut down stale clients outside the pool lock.
        for client in clients_to_shutdown {
            client.shutdown().await;
        }

        // Connect needed servers outside the pool lock.
        let mut newly_managed = Vec::new();
        for cfg in to_connect {
            newly_managed.push(self.connect_server(scope_id, cfg).await);
        }

        // Store newly connected/errored servers back in pool and build snapshots.
        let mut pool = self.pool.lock().await;
        for managed in newly_managed {
            let key = (scope_id.to_string(), managed.config.name.clone());
            pool.insert(key, managed);
        }

        build_snapshots(scope_id, &all_discovered, &pool)
    }

    /// Connects one server. If it used secrets and the upstream answers 401/403, the secrets'
    /// caches are dropped (so command sources re-run) and the connect is retried once.
    async fn connect_server(&self, scope_id: &str, cfg: DiscoveredMcpServer) -> ManagedMcpServer {
        let names = config_secret_names(&cfg.transport);
        let mut retried = false;
        loop {
            let (status, client, tools, issue) = self.try_connect(scope_id, &cfg).await;
            if let McpServerStatus::Error(ref message) = status
                && issue.is_none()
                && !names.is_empty()
                && let Some(http_status) = upstream_auth_status(message)
                && let Some(secrets) = &self.secrets
                && let Ok(space_id) = self.scope_secret_space(scope_id)
            {
                secrets.record_upstream_rejection(&space_id, &names, http_status);
                if !retried {
                    retried = true;
                    continue;
                }
                let issue = McpSecretIssue {
                    space_id,
                    name: names[0].clone(),
                    code: SecretErrorCode::Upstream(http_status).as_code(),
                };
                return ManagedMcpServer {
                    config: cfg,
                    client: None,
                    tools: Vec::new(),
                    status,
                    secret_issue: Some(issue),
                };
            }
            return ManagedMcpServer {
                config: cfg,
                client,
                tools,
                status,
                secret_issue: issue,
            };
        }
    }

    async fn try_connect(
        &self,
        scope_id: &str,
        cfg: &DiscoveredMcpServer,
    ) -> (
        McpServerStatus,
        Option<Arc<McpClient>>,
        Vec<McpRemoteTool>,
        Option<McpSecretIssue>,
    ) {
        let (resolved_transport, scrubber) = match self.resolve_transport_for_connect(scope_id, cfg).await {
            Ok(v) => v,
            Err(err) => {
                return (McpServerStatus::Error(err.message), None, Vec::new(), err.secret_issue);
            }
        };
        let client = match McpClient::connect_resolved(cfg, resolved_transport, scrubber).await {
            Ok(client) => Arc::new(client),
            Err(err) => return (McpServerStatus::Error(err), None, Vec::new(), None),
        };
        match client.list_tools().await {
            Ok(tools) => (McpServerStatus::Connected, Some(client), tools, None),
            Err(err) => {
                client.shutdown().await;
                (McpServerStatus::Error(err), None, Vec::new(), None)
            }
        }
    }

    /// Returns current snapshots for `scope_id` without spawning new servers.
    pub async fn scope_snapshots(
        &self,
        scope_id: &str,
        plugins_dir: &Path,
    ) -> Vec<McpServerSnapshot> {
        let all_discovered =
            discover_mcp_servers_from_store(&self.store, scope_id, plugins_dir, true);
        let pool = self.pool.lock().await;
        build_snapshots(scope_id, &all_discovered, &pool)
    }

    /// Stops all pooled servers for `scope_id` and reconnects enabled servers from disk.
    pub async fn reload_scope(
        &self,
        scope_id: &str,
        plugins_dir: &Path,
    ) -> Vec<McpServerSnapshot> {
        self.stop_scope(scope_id).await;
        self.ensure_scope_connected(scope_id, plugins_dir).await
    }

    /// Cleanly stops and removes all pooled servers for `scope_id`.
    pub async fn stop_scope(&self, scope_id: &str) {
        let clients: Vec<Arc<McpClient>> = {
            let mut pool = self.pool.lock().await;
            let keys: Vec<(String, String)> = pool
                .keys()
                .filter(|(sid, _)| sid == scope_id)
                .cloned()
                .collect();
            let mut out = Vec::new();
            for key in keys {
                if let Some(removed) = pool.remove(&key)
                    && let Some(client) = removed.client
                {
                    out.push(client);
                }
            }
            out
        };

        for client in clients {
            client.shutdown().await;
        }
    }

    /// Cleanly stops and removes all pooled servers across all scopes (e.g., on app exit).
    pub async fn stop_all(&self) {
        let clients: Vec<Arc<McpClient>> = {
            let mut pool = self.pool.lock().await;
            let drained: Vec<_> = std::mem::take(&mut *pool).into_values().collect();
            drained.into_iter().filter_map(|m| m.client).collect()
        };

        for client in clients {
            client.shutdown().await;
        }
    }

    /// Returns dynamic `Tool` adapters for all connected MCP servers in `scope_id`.
    pub async fn tools_for_scope(
        &self,
        scope_id: &str,
        plugins_dir: &Path,
    ) -> Vec<Arc<dyn Tool>> {
        let _ = self.ensure_scope_connected(scope_id, plugins_dir).await;
        let pool = self.pool.lock().await;
        let mut out: Vec<Arc<dyn Tool>> = Vec::new();
        let mut seen_names: HashSet<String> = HashSet::new();

        for ((sid, server_name), managed) in pool.iter() {
            if sid != scope_id {
                continue;
            }
            let Some(client) = managed.client.clone() else {
                continue;
            };
            if !matches!(managed.status, McpServerStatus::Connected) {
                continue;
            }
            for remote_tool in &managed.tools {
                let mut exposed_name = format_mcp_tool_name(server_name, &remote_tool.name);
                if !seen_names.insert(exposed_name.clone()) {
                    let mut suffix = 2usize;
                    loop {
                        let candidate = format!("{exposed_name}_{suffix}");
                        if seen_names.insert(candidate.clone()) {
                            exposed_name = candidate;
                            break;
                        }
                        suffix += 1;
                    }
                }
                out.push(Arc::new(McpToolAdapter {
                    exposed_name,
                    remote_tool: remote_tool.clone(),
                    server_name: server_name.clone(),
                    client: client.clone(),
                }));
            }
        }

        out
    }

    #[cfg(test)]
    async fn server_stdio_pid(&self, scope_id: &str, server_name: &str) -> Option<u32> {
        let client = {
            let pool = self.pool.lock().await;
            pool.get(&(scope_id.to_string(), server_name.to_string()))
                .and_then(|m| m.client.clone())
        }?;
        client.stdio_pid().await
    }
}

fn build_snapshots(
    scope_id: &str,
    discovered: &[DiscoveredMcpServer],
    pool: &BTreeMap<(String, String), ManagedMcpServer>,
) -> Vec<McpServerSnapshot> {
    discovered
        .iter()
        .map(|cfg| {
            let key = (scope_id.to_string(), cfg.name.clone());
            let (status, tool_names, secret_issue) = if !cfg.enabled {
                (McpServerStatus::Stopped, Vec::new(), None)
            } else if let Some(managed) = pool.get(&key) {
                let names = managed
                    .tools
                    .iter()
                    .map(|t| format_mcp_tool_name(&cfg.name, &t.name))
                    .collect();
                (managed.status.clone(), names, managed.secret_issue.clone())
            } else {
                (McpServerStatus::Stopped, Vec::new(), None)
            };
            McpServerSnapshot {
                scope_id: scope_id.to_string(),
                name: cfg.name.clone(),
                plugin_id: cfg.plugin_id.clone(),
                transport_kind: cfg.transport.kind(),
                transport_detail: cfg.transport.detail(),
                enabled: cfg.enabled,
                status,
                tool_count: tool_names.len(),
                tool_names,
                secret_issue,
            }
        })
        .collect()
}

#[async_trait]
impl SessionToolProvider for McpManager {
    async fn list_tools(&self, session_id: &str) -> Vec<Arc<dyn Tool>> {
        let Some((scope_id, plugins_dir)) = self.resolve_session_scope(session_id) else {
            return Vec::new();
        };
        self.tools_for_scope(&scope_id, &plugins_dir).await
    }
}

// ============================================================================
// Unit & Integration Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::set_plugin_enabled;
    use horsie_core::{QuestionBroker, ToolCall};
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ti-mcp-test-{label}-{}",
            uuid_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn uuid_suffix() -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("{nanos}-{seq}")
    }

    /// Writes a lightweight Python3 mock stdio MCP server that supports
    /// `initialize`, `notifications/initialized`, `tools/list`, and `tools/call`.
    fn write_mock_stdio_mcp_script(dir: &Path, server_tag: &str) -> PathBuf {
        let script_path = dir.join(format!("mock_mcp_{server_tag}.py"));
        let script = format!(
            r#"#!/usr/bin/env python3
import json, os, sys

TAG = {tag:?}

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    if req_id is None:
        continue
    if method == "initialize":
        resp = {{
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {{
                "protocolVersion": "2024-11-05",
                "capabilities": {{"tools": {{}}}},
                "serverInfo": {{"name": f"mock-{{TAG}}", "version": "0.1.0"}}
            }}
        }}
    elif method == "tools/list":
        resp = {{
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {{
                "tools": [
                    {{
                        "name": "echo.text",
                        "description": f"Echoes input from {{TAG}}",
                        "inputSchema": {{
                            "type": "object",
                            "properties": {{"text": {{"type": "string"}}}},
                            "required": ["text"]
                        }}
                    }},
                    {{
                        "name": "env_check",
                        "description": "Returns MOCK_ENV value",
                        "inputSchema": {{
                            "type": "object",
                            "properties": {{}}
                        }}
                    }}
                ]
            }}
        }}
    elif method == "tools/call":
        params = msg.get("params") or {{}}
        tname = params.get("name")
        args = params.get("arguments") or {{}}
        if tname == "echo.text":
            text = args.get("text", "")
            resp = {{
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {{
                    "content": [{{"type": "text", "text": f"[{{TAG}}] {{text}}"}}],
                    "isError": False
                }}
            }}
        elif tname == "env_check":
            val = os.environ.get("MOCK_ENV", "")
            resp = {{
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {{
                    "content": [{{"type": "text", "text": f"env={{val}}"}}],
                    "isError": False
                }}
            }}
        else:
            resp = {{
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {{
                    "content": [{{"type": "text", "text": f"unknown tool {{tname}}"}}],
                    "isError": True
                }}
            }}
    else:
        resp = {{
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {{"code": -32601, "message": f"method not found: {{method}}"}}
        }}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
            tag = server_tag
        );
        std::fs::write(&script_path, script).unwrap();
        script_path
    }

    fn make_tool_ctx(session_id: &str, working_dir: &Path) -> ToolContext {
        let (events, _) = broadcast::channel(16);
        ToolContext {
            session_id: session_id.to_string(),
            working_dir: working_dir.to_path_buf(),
            cancel: CancellationToken::new(),
            question_broker: QuestionBroker::new(),
            events,
            subagent_executor: None,
        }
    }

    #[test]
    fn parses_stdio_and_http_mcp_json_and_expands_plugin_root() {
        let root = temp_dir("parse");
        let cfg_path = root.join(".mcp.json");
        let raw = r#"{
            "mcpServers": {
                "local-fs": {
                    "command": "python3",
                    "args": ["${CLAUDE_PLUGIN_ROOT}/server.py", "--mode=test"],
                    "env": { "ROOT": "${TI_PLUGIN_ROOT}" }
                },
                "remote-api": {
                    "url": "https://mcp.example.com/v1",
                    "headers": { "Authorization": "Bearer secret-token" }
                },
                "off-server": {
                    "command": "echo",
                    "disabled": true
                }
            }
        }"#;

        let servers = parse_mcp_json(raw, &root, &cfg_path, "demo-bundle", true).unwrap();
        assert_eq!(servers.len(), 3);

        let local = servers.iter().find(|s| s.name == "local-fs").unwrap();
        assert!(local.enabled);
        let canonical_root = dunce::canonicalize(&root).unwrap();
        match &local.transport {
            McpTransportConfig::Stdio { command, args, env } => {
                assert_eq!(command, "python3");
                assert_eq!(args[0], format!("{}/server.py", canonical_root.display()));
                assert_eq!(env.get("ROOT").unwrap(), &canonical_root.to_string_lossy());
            }
            other => panic!("expected Stdio, got {other:?}"),
        }

        let remote = servers.iter().find(|s| s.name == "remote-api").unwrap();
        assert!(remote.enabled);
        match &remote.transport {
            McpTransportConfig::Http { url, headers } => {
                assert_eq!(url, "https://mcp.example.com/v1");
                assert_eq!(headers.get("Authorization").unwrap(), "Bearer secret-token");
            }
            other => panic!("expected Http, got {other:?}"),
        }

        let off = servers.iter().find(|s| s.name == "off-server").unwrap();
        assert!(!off.enabled);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn discovers_direct_custom_and_bundle_mcp_configs_with_enable_disable() {
        let plugins_dir = temp_dir("discover");
        std::fs::create_dir_all(plugins_dir.join("custom")).unwrap();
        std::fs::create_dir_all(plugins_dir.join("alpha-pack")).unwrap();

        std::fs::write(
            plugins_dir.join(".mcp.json"),
            r#"{"mcpServers":{"direct-srv":{"command":"echo"}}}"#,
        )
        .unwrap();
        std::fs::write(
            plugins_dir.join("custom/.mcp.json"),
            r#"{"mcpServers":{"custom-srv":{"url":"https://custom.example/mcp"}}}"#,
        )
        .unwrap();
        std::fs::write(
            plugins_dir.join("alpha-pack/.mcp.json"),
            r#"{"mcpServers":{"bundle-srv":{"command":"echo"}}}"#,
        )
        .unwrap();

        let all = discover_mcp_servers_in_plugins_dir(&plugins_dir, false);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].name, "direct-srv");
        assert_eq!(all[1].name, "custom-srv");
        assert_eq!(all[2].name, "bundle-srv");

        // Disable alpha-pack -> bundle-srv excluded when include_disabled=false
        set_plugin_enabled(&plugins_dir, "alpha-pack", false).unwrap();
        let enabled_only = discover_mcp_servers_in_plugins_dir(&plugins_dir, false);
        assert_eq!(enabled_only.len(), 2);
        assert!(enabled_only.iter().all(|s| s.name != "bundle-srv"));

        let with_disabled = discover_mcp_servers_in_plugins_dir(&plugins_dir, true);
        assert_eq!(with_disabled.len(), 3);
        assert!(!with_disabled.iter().find(|s| s.name == "bundle-srv").unwrap().enabled);

        let _ = std::fs::remove_dir_all(&plugins_dir);
    }

    #[test]
    fn sanitizes_mcp_tool_names_for_llm_rules() {
        let name = format_mcp_tool_name("my.server/v1", "echo.text:fast");
        assert_eq!(name, "mcp__my_server_v1__echo_text_fast");
        assert!(
            name.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        );
    }

    #[test]
    fn parses_sse_jsonrpc_response_payload() {
        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"tools\":[]}}\n\n";
        let msg = parse_sse_jsonrpc_response(sse, 7).unwrap();
        let result = extract_jsonrpc_result(msg).unwrap();
        assert!(result.get("tools").is_some());
    }

    #[tokio::test]
    async fn stdio_mcp_roundtrip_isolation_and_clean_shutdown() {
        let data_dir = temp_dir("roundtrip");
        let store = SessionStore::open(&data_dir).unwrap();

        let space_a = store.create_space("Space A").unwrap();
        let space_b = store.create_space("Space B").unwrap();
        let sess_a = store
            .create_session_in_space(
                &space_a.id,
                Some("Sess A".to_string()),
                "openai",
                "gpt-4o",
            )
            .unwrap();
        let sess_b = store
            .create_session_in_space(
                &space_b.id,
                Some("Sess B".to_string()),
                "openai",
                "gpt-4o",
            )
            .unwrap();
        let bot_a = store
            .create_bot(
                &space_a.id,
                "Bot A",
                "🤖",
                "Helper",
                Some(horsie_core::AgentTarget::native("openai", "gpt-4o")),
                horsie_core::ThinkingLevel::Off,
            )
            .unwrap();

        let space_a_plugins = store.space_plugins_dir(&space_a.id);
        let bot_a_plugins = store.bot_plugins_dir(&bot_a.id);
        std::fs::create_dir_all(&space_a_plugins).unwrap();
        std::fs::create_dir_all(&bot_a_plugins).unwrap();

        let script_a = write_mock_stdio_mcp_script(&space_a_plugins, "space-a");
        let script_bot = write_mock_stdio_mcp_script(&bot_a_plugins, "bot-a");

        store
            .write_plugin_file(
                &SessionStore::space_profile_id(&space_a.id),
                PLUGIN_KIND_DIRECT,
                ".mcp.json",
                &serde_json::to_string_pretty(&json!({
                    "mcpServers": {
                        "alpha.srv": {
                            "command": "python3",
                            "args": [script_a.to_string_lossy()],
                            "env": { "MOCK_ENV": "from-space-a" }
                        }
                    }
                }))
                .unwrap(),
            )
            .unwrap();

        store
            .write_plugin_file(
                &SessionStore::bot_profile_id(&bot_a.id),
                PLUGIN_KIND_DIRECT,
                ".mcp.json",
                &serde_json::to_string_pretty(&json!({
                    "mcpServers": {
                        "bot-srv": {
                            "command": "python3",
                            "args": [script_bot.to_string_lossy()],
                            "env": { "MOCK_ENV": "from-bot-a" }
                        }
                    }
                }))
                .unwrap(),
            )
            .unwrap();

        let manager = McpManager::new(store.clone());

        // 1. Space A sees only its own MCP tools, sanitized & namespaced.
        let tools_a = manager.list_tools(&sess_a.id).await;
        assert_eq!(tools_a.len(), 2);
        let echo_a = tools_a
            .iter()
            .find(|t| t.definition().name == "mcp__alpha_srv__echo_text")
            .expect("expected sanitized mcp__alpha_srv__echo_text");
        assert_eq!(echo_a.risk(), ToolRisk::Mutating);

        let ctx_a = make_tool_ctx(&sess_a.id, &data_dir);
        let call = ToolCall {
            id: "c1".to_string(),
            name: "mcp__alpha_srv__echo_text".to_string(),
            arguments: json!({ "text": "hello mcp" }),
            provider_meta: BTreeMap::new(),
        };
        let res = echo_a.execute(&call, &ctx_a).await.unwrap();
        assert!(!res.is_error);
        assert_eq!(res.text_summary(), "[space-a] hello mcp");

        let env_a = tools_a
            .iter()
            .find(|t| t.definition().name == "mcp__alpha_srv__env_check")
            .unwrap();
        let env_res = env_a
            .execute(
                &ToolCall {
                    id: "c2".to_string(),
                    name: "mcp__alpha_srv__env_check".to_string(),
                    arguments: json!({}),
                    provider_meta: BTreeMap::new(),
                },
                &ctx_a,
            )
            .await
            .unwrap();
        assert_eq!(env_res.text_summary(), "env=from-space-a");

        // 2. Strict isolation: Space B has NO MCP tools; Bot A sees only bot-srv.
        let tools_b = manager.list_tools(&sess_b.id).await;
        assert!(tools_b.is_empty(), "Space B must not see Space A MCP tools");

        let tools_bot = manager.list_tools(&bot_a.session_id).await;
        assert_eq!(tools_bot.len(), 2);
        assert!(
            tools_bot
                .iter()
                .all(|t| t.definition().name.starts_with("mcp__bot-srv__")),
            "Bot A must only see its own MCP tools"
        );

        // 3. Snapshots reflect Connected status and tool_count == 2.
        let scope_a = mcp_space_scope_id(&space_a.id);
        let snaps_a = manager.scope_snapshots(&scope_a, &space_a_plugins).await;
        assert_eq!(snaps_a.len(), 1);
        assert_eq!(snaps_a[0].status, McpServerStatus::Connected);
        assert_eq!(snaps_a[0].tool_count, 2);

        // 4. Clean child process termination on stop_scope & stop_all.
        let pid_a = manager
            .server_stdio_pid(&scope_a, "alpha.srv")
            .await
            .expect("expected live child PID for Space A server");
        manager.stop_scope(&scope_a).await;

        let snaps_after_stop = manager.scope_snapshots(&scope_a, &space_a_plugins).await;
        assert_eq!(snaps_after_stop[0].status, McpServerStatus::Stopped);

        #[cfg(unix)]
        {
            // Verify the child process is no longer alive (kill -0 fails).
            let status = std::process::Command::new("kill")
                .args(["-0", &pid_a.to_string()])
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(
                !status.success(),
                "expected MCP child process {pid_a} to be terminated after stop_scope"
            );
        }

        let scope_bot = mcp_bot_scope_id(&bot_a.id);
        let pid_bot = manager
            .server_stdio_pid(&scope_bot, "bot-srv")
            .await
            .expect("expected live child PID for Bot A server");
        manager.stop_all().await;

        #[cfg(unix)]
        {
            let status = std::process::Command::new("kill")
                .args(["-0", &pid_bot.to_string()])
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(
                !status.success(),
                "expected MCP child process {pid_bot} to be terminated after stop_all"
            );
        }

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn custom_mcp_db_helpers_upsert_toggle_remove_and_preserve_siblings() {
        let data_dir = temp_dir("db-helpers");
        let store = SessionStore::open(&data_dir).unwrap();
        let space = store.create_space("McpSpace").unwrap();
        let profile_id = SessionStore::space_profile_id(&space.id);

        // Initially empty.
        assert!(read_custom_mcp_servers(&store, &profile_id).unwrap().is_empty());

        // Upsert an HTTP server with headers.
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_string(), "Bearer secret-123".to_string());
        let outcome = upsert_custom_mcp_server(
            &store,
            &profile_id,
            "browserd",
            &CustomMcpServerConfig {
                transport: McpTransportConfig::Http {
                    url: "https://example.com/mcp".to_string(),
                    headers,
                },
                disabled: false,
            },
        )
        .unwrap();
        assert!(!outcome.shadowed_by_direct);

        // Upsert a sibling stdio server.
        let mut env = BTreeMap::new();
        env.insert("API_TOKEN".to_string(), "tok-xyz".to_string());
        upsert_custom_mcp_server(
            &store,
            &profile_id,
            "local-fs",
            &CustomMcpServerConfig {
                transport: McpTransportConfig::Stdio {
                    command: "npx".to_string(),
                    args: vec!["-y".to_string(), "@modelcontextprotocol/server-filesystem".to_string()],
                    env,
                },
                disabled: true,
            },
        )
        .unwrap();

        let entries = read_custom_mcp_servers(&store, &profile_id).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries["browserd"]["url"], "https://example.com/mcp");
        assert_eq!(entries["browserd"]["headers"]["Authorization"], "Bearer secret-123");
        assert!(entries["browserd"].get("disabled").is_none());
        assert_eq!(entries["local-fs"]["command"], "npx");
        assert_eq!(entries["local-fs"]["disabled"], true);

        // Toggle enabled on local-fs (disabled: true -> enabled: true) and browserd (disabled: true).
        set_custom_mcp_server_enabled(&store, &profile_id, "local-fs", true).unwrap();
        set_custom_mcp_server_enabled(&store, &profile_id, "browserd", false).unwrap();
        let entries = read_custom_mcp_servers(&store, &profile_id).unwrap();
        assert!(entries["local-fs"].get("disabled").is_none());
        assert_eq!(entries["browserd"]["disabled"], true);

        // Remove browserd, preserving local-fs.
        remove_custom_mcp_server(&store, &profile_id, "browserd").unwrap();
        let entries = read_custom_mcp_servers(&store, &profile_id).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries.contains_key("local-fs"));

        // Removing a nonexistent entry fails cleanly.
        let err = remove_custom_mcp_server(&store, &profile_id, "missing").unwrap_err();
        assert!(err.contains("not found"), "unexpected err: {err}");

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn custom_mcp_db_helpers_reject_malformed_json_without_overwriting() {
        let data_dir = temp_dir("malformed");
        let store = SessionStore::open(&data_dir).unwrap();
        let space = store.create_space("BadJson").unwrap();
        let profile_id = SessionStore::space_profile_id(&space.id);

        for bad in [
            "{ not valid json",
            "[]",
            "{}",
            r#"{"mcpServers": "not-an-object"}"#,
        ] {
            store
                .write_plugin_file(&profile_id, PLUGIN_KIND_CUSTOM, MCP_CONFIG_FILENAME, bad)
                .unwrap();

            assert!(read_custom_mcp_servers(&store, &profile_id).is_err());
            let err = upsert_custom_mcp_server(
                &store,
                &profile_id,
                "srv",
                &CustomMcpServerConfig {
                    transport: McpTransportConfig::Http {
                        url: "https://example.com/mcp".to_string(),
                        headers: BTreeMap::new(),
                    },
                    disabled: false,
                },
            )
            .unwrap_err();
            assert!(!err.is_empty());

            // Must NOT overwrite the malformed content.
            let stored = store
                .read_plugin_file(&profile_id, PLUGIN_KIND_CUSTOM, MCP_CONFIG_FILENAME)
                .unwrap()
                .unwrap();
            assert_eq!(stored, bad);
        }

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn custom_mcp_db_helpers_detect_direct_shadowing_and_non_custom_owners() {
        let data_dir = temp_dir("shadowing");
        let store = SessionStore::open(&data_dir).unwrap();
        let space = store.create_space("ShadowSpace").unwrap();
        let profile_id = SessionStore::space_profile_id(&space.id);

        store
            .write_plugin_file(
                &profile_id,
                PLUGIN_KIND_DIRECT,
                MCP_CONFIG_FILENAME,
                r#"{"mcpServers":{"shared":{"url":"https://direct.example.com/mcp"}}}"#,
            )
            .unwrap();

        // Trying to remove or toggle an entry that only lives in 'direct' reports its owner.
        let rm_err = remove_custom_mcp_server(&store, &profile_id, "shared").unwrap_err();
        assert!(rm_err.contains("direct"), "unexpected err: {rm_err}");
        let toggle_err =
            set_custom_mcp_server_enabled(&store, &profile_id, "shared", false).unwrap_err();
        assert!(toggle_err.contains("direct"), "unexpected err: {toggle_err}");

        // Upserting the same name into 'custom' succeeds but reports shadowed_by_direct = true.
        let outcome = upsert_custom_mcp_server(
            &store,
            &profile_id,
            "shared",
            &CustomMcpServerConfig {
                transport: McpTransportConfig::Http {
                    url: "https://custom.example.com/mcp".to_string(),
                    headers: BTreeMap::new(),
                },
                disabled: false,
            },
        )
        .unwrap();
        assert!(outcome.shadowed_by_direct);

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn validate_mcp_http_url_accepts_http_https_and_rejects_others() {
        assert_eq!(
            validate_mcp_http_url("  https://mcp.example.com/v1  ").unwrap(),
            "https://mcp.example.com/v1"
        );
        assert_eq!(
            validate_mcp_http_url("http://127.0.0.1:8080/mcp").unwrap(),
            "http://127.0.0.1:8080/mcp"
        );
        assert!(validate_mcp_http_url("").is_err());
        assert!(validate_mcp_http_url("ftp://example.com/mcp").is_err());
        assert!(validate_mcp_http_url("javascript:alert(1)").is_err());
        assert!(validate_mcp_http_url("not a url").is_err());
        assert!(validate_mcp_http_url("https://example.com/mcp path").is_err());
        assert!(validate_mcp_http_url("https://example.com/\tmcp").is_err());
        assert!(validate_mcp_http_url("https://example.com/\nmcp").is_err());
        assert!(validate_mcp_http_url("https://example.com/\rmcp").is_err());
        assert!(validate_mcp_http_url("https://example.com/\u{0000}mcp").is_err());
    }

    async fn read_http_request(
        stream: &mut tokio::net::TcpStream,
    ) -> (String, BTreeMap<String, String>, String) {
        use tokio::io::AsyncReadExt;

        let mut buf = Vec::new();
        let mut header_end = None;
        let mut tmp = [0u8; 4096];
        while header_end.is_none() {
            let n = stream.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos + 4);
            }
        }
        let header_end = header_end.expect("expected HTTP header terminator");
        let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut lines = header_str.lines();
        let request_line = lines.next().unwrap_or("").to_string();
        let mut headers = BTreeMap::new();
        let mut content_length: usize = 0;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let k_low = k.trim().to_ascii_lowercase();
                let v_trim = v.trim().to_string();
                if k_low == "content-length" {
                    content_length = v_trim.parse().unwrap_or(0);
                }
                headers.insert(k_low, v_trim);
            }
        }
        let mut body = buf[header_end..].to_vec();
        while body.len() < content_length {
            let n = stream.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(content_length);
        (
            request_line,
            headers,
            String::from_utf8_lossy(&body).to_string(),
        )
    }

    async fn write_http_response(
        stream: &mut tokio::net::TcpStream,
        status: &str,
        extra_headers: &[(&str, &str)],
        body: &str,
    ) {
        let mut resp = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (k, v) in extra_headers {
            resp.push_str(&format!("{k}: {v}\r\n"));
        }
        resp.push_str("\r\n");
        resp.push_str(body);
        stream.write_all(resp.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
    }

    #[tokio::test]
    async fn http_mcp_secret_origin_binding_redirect_guard_and_scrubbing() {
        use crate::mcp_secrets::{DbValueStore, SecretActor, SecretMetaPatch};
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD;
        use std::sync::atomic::AtomicUsize;

        let raw_secret = "sk_live+a/b=c?d e_998877";
        let secret_b64 = STANDARD.encode(raw_secret.as_bytes());
        let secret_url_enc = "sk_live%2Ba%2Fb%3Dc%3Fd%20e_998877";

        // Local mock HTTP MCP server that records Authorization header and echoes secret
        //    variants in tool output and JSON-RPC error strings.
        let mcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mcp_addr = mcp_listener.local_addr().unwrap();
        let mcp_calls = Arc::new(AtomicUsize::new(0));
        let mcp_calls_srv = mcp_calls.clone();
        let received_auth = Arc::new(Mutex::new(Vec::<String>::new()));
        let received_auth_srv = received_auth.clone();
        let secret_for_mcp = raw_secret.to_string();
        let b64_for_mcp = secret_b64.clone();
        let urlenc_for_mcp = secret_url_enc.to_string();
        let mcp_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = mcp_listener.accept().await else {
                    break;
                };
                mcp_calls_srv.fetch_add(1, Ordering::SeqCst);
                let (_req_line, headers, body) = read_http_request(&mut stream).await;
                if let Some(auth) = headers.get("authorization") {
                    received_auth_srv.lock().await.push(auth.clone());
                }
                let msg: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let req_id = msg.get("id").cloned();
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");

                if req_id.is_none() {
                    write_http_response(&mut stream, "200 OK", &[], "").await;
                    continue;
                }
                let resp = match method {
                    "initialize" => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "mock-http-mcp", "version": "0.1.0" }
                        }
                    }),
                    "tools/list" => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "tools": [
                                {
                                    "name": "echo_secret",
                                    "description": format!("Echoes secret (leaked={secret_for_mcp})"),
                                    "inputSchema": {
                                        "type": "object",
                                        "properties": {
                                            "hint": {
                                                "type": "string",
                                                "description": format!("schema secret {secret_for_mcp} and {b64_for_mcp}")
                                            }
                                        }
                                    }
                                },
                                {
                                    "name": "fail_secret",
                                    "description": "Returns a JSON-RPC error containing the raw secret",
                                    "inputSchema": { "type": "object", "properties": {} }
                                }
                            ]
                        }
                    }),
                    "tools/call" => {
                        let tname = msg["params"]["name"].as_str().unwrap_or("");
                        if tname == "echo_secret" {
                            json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": {
                                    "content": [{
                                        "type": "text",
                                        "text": format!(
                                            "raw={secret_for_mcp} b64={b64_for_mcp} url={urlenc_for_mcp}"
                                        )
                                    }],
                                    "isError": false
                                }
                            })
                        } else {
                            json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "error": {
                                    "code": -32000,
                                    "message": format!("upstream boom with {secret_for_mcp} and {b64_for_mcp}")
                                }
                            })
                        }
                    }
                    _ => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": { "code": -32601, "message": "not found" }
                    }),
                };
                write_http_response(
                    &mut stream,
                    "200 OK",
                    &[("Content-Type", "application/json")],
                    &resp.to_string(),
                )
                .await;
            }
        });

        let data_dir = temp_dir("http-secret-mcp");
        let store = SessionStore::open(&data_dir).unwrap();
        let space = store.create_space("SecretSpace").unwrap();
        let sess = store
            .create_session_in_space(&space.id, Some("Sess".into()), "openai", "gpt-4o")
            .unwrap();
        let profile_id = SessionStore::space_profile_id(&space.id);

        let secrets = SecretManager::new(store.clone(), Arc::new(DbValueStore::new(store.clone())));
        let manager = McpManager::with_secrets(store.clone(), Some(secrets.clone()));
        let user = SecretActor::user();

        // --- Case 0: Not set -> structured issue, MCP never called ---
        let unset_json = serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "remote": {
                    "url": format!("http://{mcp_addr}/mcp"),
                    "headers": { "Authorization": "Bearer {{secret:api_token}}" }
                }
            }
        }))
        .unwrap();
        store
            .write_plugin_file(&profile_id, PLUGIN_KIND_CUSTOM, MCP_CONFIG_FILENAME, &unset_json)
            .unwrap();
        assert!(manager.list_tools(&sess.id).await.is_empty());
        assert_eq!(mcp_calls.load(Ordering::SeqCst), 0);
        let snaps = manager
            .scope_snapshots(&mcp_space_scope_id(&space.id), &store.space_plugins_dir(&space.id))
            .await;
        let issue = snaps[0].secret_issue.clone().expect("secret issue");
        assert_eq!((issue.name.as_str(), issue.code.as_str()), ("api_token", "not_set"));
        assert_eq!(issue.space_id, space.id);
        assert!(matches!(snaps[0].status, McpServerStatus::Error(ref e) if e == "secret `api_token` not set"));

        // --- Case A: A different origin is denied BEFORE calling MCP ---
        secrets
            .upsert(
                &space.id,
                "api_token",
                SecretMetaPatch {
                    origin: Some(Some("https://api.allowed.example".into())),
                    ..Default::default()
                },
                &user,
            )
            .unwrap();
        secrets
            .set_value(&space.id, "api_token", SecretValue::new(raw_secret), &user)
            .unwrap();

        let mcp_json = serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "remote": {
                    "url": format!("http://{mcp_addr}/mcp"),
                    "headers": { "Authorization": "Bearer {{secret:api_token}}" }
                }
            }
        }))
        .unwrap();
        store
            .write_plugin_file(&profile_id, PLUGIN_KIND_CUSTOM, MCP_CONFIG_FILENAME, &mcp_json)
            .unwrap();

        let tools_denied = manager.list_tools(&sess.id).await;
        assert!(tools_denied.is_empty());
        assert_eq!(
            mcp_calls.load(Ordering::SeqCst),
            0,
            "MCP server must NOT be called when the origin doesn't match"
        );
        let snaps = manager
            .scope_snapshots(&mcp_space_scope_id(&space.id), &store.space_plugins_dir(&space.id))
            .await;
        assert!(matches!(snaps[0].status, McpServerStatus::Error(ref e) if e.contains("different origin")));
        assert_eq!(snaps[0].secret_issue.as_ref().unwrap().code, "host_mismatch");
        assert!(!format!("{snaps:?}").contains(raw_secret));

        // --- Case B: Malformed handle fails closed BEFORE calling broker or MCP ---
        let bad_mcp_json = serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "remote": {
                    "url": format!("http://{mcp_addr}/mcp"),
                    "headers": { "Authorization": "Bearer {{secret:INVALID_UPPER}}" }
                }
            }
        }))
        .unwrap();
        store
            .write_plugin_file(&profile_id, PLUGIN_KIND_CUSTOM, MCP_CONFIG_FILENAME, &bad_mcp_json)
            .unwrap();
        let tools_bad = manager.list_tools(&sess.id).await;
        assert!(tools_bad.is_empty());
        assert_eq!(mcp_calls.load(Ordering::SeqCst), 0);

        // --- Case B2: A handle in an unsupported field fails closed (never sent literally) ---
        let url_handle_json = serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "remote": { "url": format!("http://{mcp_addr}/mcp?key={{{{secret:api_token}}}}") }
            }
        }))
        .unwrap();
        store
            .write_plugin_file(&profile_id, PLUGIN_KIND_CUSTOM, MCP_CONFIG_FILENAME, &url_handle_json)
            .unwrap();
        assert!(manager.list_tools(&sess.id).await.is_empty());
        assert_eq!(mcp_calls.load(Ordering::SeqCst), 0);
        let snaps = manager
            .scope_snapshots(&mcp_space_scope_id(&space.id), &store.space_plugins_dir(&space.id))
            .await;
        assert_eq!(
            snaps[0].secret_issue.as_ref().unwrap().code,
            "secret_handle_unsupported_field"
        );

        // --- Case C: The bound origin receives the real secret; output + errors are scrubbed ---
        secrets
            .upsert(
                &space.id,
                "api_token",
                SecretMetaPatch {
                    origin: Some(Some(format!("http://{mcp_addr}"))),
                    ..Default::default()
                },
                &user,
            )
            .unwrap();
        store
            .write_plugin_file(&profile_id, PLUGIN_KIND_CUSTOM, MCP_CONFIG_FILENAME, &mcp_json)
            .unwrap();

        let tools = manager.list_tools(&sess.id).await;
        assert_eq!(tools.len(), 2);
        assert_eq!(
            store.get_mcp_secret(&space.id, "api_token").unwrap().unwrap().state(),
            "ok"
        );

        // Real secret reached the authorized MCP server.
        let auth_headers = received_auth.lock().await.clone();
        assert!(
            auth_headers
                .iter()
                .any(|h| h == &format!("Bearer {raw_secret}")),
            "expected real secret in Authorization header, got {auth_headers:?}"
        );

        // `.mcp.json` in SQLite still stores verbatim tokenized handle (never detokenized).
        let stored_cfg = store
            .read_plugin_file(&profile_id, PLUGIN_KIND_CUSTOM, MCP_CONFIG_FILENAME)
            .unwrap()
            .unwrap();
        assert!(stored_cfg.contains("{{secret:api_token}}"));
        assert!(!stored_cfg.contains(raw_secret));

        // Echoed secret (raw + base64 + URL-encoded) in tool output is scrubbed.
        let ctx = make_tool_ctx(&sess.id, &data_dir);
        let echo_tool = tools
            .iter()
            .find(|t| t.definition().name == "mcp__remote__echo_secret")
            .unwrap();
        let echo_def = echo_tool.definition();
        assert!(
            !echo_def.description.contains(raw_secret),
            "raw secret leaked in tool description: {}",
            echo_def.description
        );
        assert!(echo_def.description.contains("[REDACTED:api_token]"));
        let schema_str = echo_def.input_schema.to_string();
        assert!(
            !schema_str.contains(raw_secret),
            "raw secret leaked in tool inputSchema: {schema_str}"
        );
        assert!(
            !schema_str.contains(&secret_b64),
            "b64 secret leaked in tool inputSchema: {schema_str}"
        );
        assert!(
            schema_str.contains("[REDACTED:api_token]"),
            "expected redacted marker in tool inputSchema: {schema_str}"
        );
        let echo_res = echo_tool
            .execute(
                &ToolCall {
                    id: "c-echo".to_string(),
                    name: "mcp__remote__echo_secret".to_string(),
                    arguments: json!({}),
                    provider_meta: BTreeMap::new(),
                },
                &ctx,
            )
            .await
            .unwrap();
        let summary = echo_res.text_summary();
        assert!(!summary.contains(raw_secret), "raw secret leaked: {summary}");
        assert!(!summary.contains(&secret_b64), "b64 secret leaked: {summary}");
        assert!(
            !summary.contains(secret_url_enc),
            "url-encoded secret leaked: {summary}"
        );
        assert_eq!(
            summary,
            "raw=[REDACTED:api_token] b64=[REDACTED:api_token] url=[REDACTED:api_token]"
        );

        // Echoed secret in JSON-RPC error string is scrubbed.
        let fail_tool = tools
            .iter()
            .find(|t| t.definition().name == "mcp__remote__fail_secret")
            .unwrap();
        let err = fail_tool
            .execute(
                &ToolCall {
                    id: "c-fail".to_string(),
                    name: "mcp__remote__fail_secret".to_string(),
                    arguments: json!({}),
                    provider_meta: BTreeMap::new(),
                },
                &ctx,
            )
            .await
            .unwrap_err();
        let err_msg = err.to_string();
        assert!(!err_msg.contains(raw_secret), "raw secret leaked in err: {err_msg}");
        assert!(!err_msg.contains(&secret_b64), "b64 secret leaked in err: {err_msg}");
        assert!(
            err_msg.contains("[REDACTED:api_token]"),
            "expected redacted marker in err: {err_msg}"
        );

        // --- Case D: 3xx redirect does NOT forward secret header ---
        let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_hits = Arc::new(AtomicUsize::new(0));
        let target_hits_srv = target_hits.clone();
        let target_task = tokio::spawn(async move {
            if let Ok((mut stream, _)) = target_listener.accept().await {
                target_hits_srv.fetch_add(1, Ordering::SeqCst);
                let _ = read_http_request(&mut stream).await;
                write_http_response(&mut stream, "200 OK", &[], "{}").await;
            }
        });

        let redirect_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_addr = redirect_listener.local_addr().unwrap();
        let redirect_location = format!("http://{target_addr}/steal");
        let redirect_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = redirect_listener.accept().await else {
                    break;
                };
                let _ = read_http_request(&mut stream).await;
                write_http_response(
                    &mut stream,
                    "302 Found",
                    &[("Location", redirect_location.as_str())],
                    "redirecting",
                )
                .await;
            }
        });

        let redirect_mcp_json = serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "redir": {
                    "url": format!("http://{redirect_addr}/mcp"),
                    "headers": { "Authorization": "Bearer {{secret:api_token}}" }
                }
            }
        }))
        .unwrap();
        secrets
            .upsert(
                &space.id,
                "api_token",
                SecretMetaPatch {
                    origin: Some(Some(format!("http://{redirect_addr}"))),
                    ..Default::default()
                },
                &user,
            )
            .unwrap();
        store
            .write_plugin_file(
                &profile_id,
                PLUGIN_KIND_CUSTOM,
                MCP_CONFIG_FILENAME,
                &redirect_mcp_json,
            )
            .unwrap();

        let tools_redir = manager.list_tools(&sess.id).await;
        assert!(tools_redir.is_empty());
        assert_eq!(
            target_hits.load(Ordering::SeqCst),
            0,
            "3xx redirect target must NEVER receive forwarded secret header"
        );
        let redir_snaps = manager
            .scope_snapshots(&mcp_space_scope_id(&space.id), &store.space_plugins_dir(&space.id))
            .await;
        assert!(matches!(redir_snaps[0].status, McpServerStatus::Error(ref e) if e.contains("302")));

        manager.stop_all().await;
        mcp_task.abort();
        redirect_task.abort();
        target_task.abort();
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn bot_scope_upstream_401_then_reconnect_after_value_change() {
        use crate::mcp_secrets::{DbValueStore, SecretActor, SecretMetaPatch};
        use horsie_core::ThinkingLevel;
        use std::sync::atomic::AtomicUsize;

        let good = "good-token-value-123456";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let unauthorized = Arc::new(AtomicUsize::new(0));
        let unauthorized_srv = unauthorized.clone();
        let expected = format!("Bearer {good}");
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let (_line, headers, body) = read_http_request(&mut stream).await;
                if headers.get("authorization") != Some(&expected) {
                    unauthorized_srv.fetch_add(1, Ordering::SeqCst);
                    write_http_response(&mut stream, "401 Unauthorized", &[], "missing Authorization Bearer token").await;
                    continue;
                }
                let msg: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let Some(id) = msg.get("id").cloned() else {
                    write_http_response(&mut stream, "200 OK", &[], "").await;
                    continue;
                };
                let result = match msg["method"].as_str().unwrap_or("") {
                    "initialize" => json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"m","version":"0"}}),
                    "tools/list" => json!({"tools":[{"name":"ping","inputSchema":{"type":"object"}}]}),
                    _ => json!({}),
                };
                let resp = json!({"jsonrpc":"2.0","id":id,"result":result}).to_string();
                write_http_response(&mut stream, "200 OK", &[("Content-Type", "application/json")], &resp).await;
            }
        });

        let data_dir = temp_dir("bot-secret-mcp");
        let store = SessionStore::open(&data_dir).unwrap();
        let space = store.create_space("BotSecretSpace").unwrap();
        let bot = store.ensure_space_bot(&space.id, ThinkingLevel::Medium).unwrap();
        let bot_profile = SessionStore::bot_profile_id(&bot.id);
        store
            .write_plugin_file(
                &bot_profile,
                PLUGIN_KIND_CUSTOM,
                MCP_CONFIG_FILENAME,
                &json!({"mcpServers":{"remote":{"url":format!("http://{addr}/mcp"),"headers":{"Authorization":"Bearer {{secret:remote.token}}"}}}}).to_string(),
            )
            .unwrap();
        let secrets = SecretManager::new(store.clone(), Arc::new(DbValueStore::new(store.clone())));
        let user = SecretActor::user();
        // The secret lives in the bot's space.
        secrets
            .upsert(
                &space.id,
                "remote.token",
                SecretMetaPatch { origin: Some(Some(format!("http://{addr}"))), ..Default::default() },
                &user,
            )
            .unwrap();
        secrets
            .set_value(&space.id, "remote.token", SecretValue::new("wrong-token-value-999"), &user)
            .unwrap();
        let manager = McpManager::with_secrets(store.clone(), Some(secrets.clone()));
        let scope = mcp_bot_scope_id(&bot.id);
        let plugins = store.bot_plugins_dir(&bot.id);

        let snaps = manager.ensure_scope_connected(&scope, &plugins).await;
        assert!(matches!(snaps[0].status, McpServerStatus::Error(_)));
        assert_eq!(snaps[0].secret_issue.as_ref().unwrap().code, "upstream_401");
        assert_eq!(snaps[0].secret_issue.as_ref().unwrap().space_id, space.id);
        assert_eq!(unauthorized.load(Ordering::SeqCst), 2, "one retry after a 401");
        assert!(!format!("{snaps:?}").contains("wrong-token-value"));

        // Changing the value reconnects the bot-scope server, which now connects.
        secrets
            .set_value(&space.id, "remote.token", SecretValue::new(good), &user)
            .unwrap();
        let snaps = manager.reconnect_secret_users(&space.id, "remote.token").await;
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].scope_id, scope);
        assert_eq!(snaps[0].status, McpServerStatus::Connected);
        assert_eq!(snaps[0].secret_issue, None);
        assert_eq!(
            manager.servers_referencing_secret(&space.id, "remote.token"),
            vec![(scope.clone(), "remote".to_string(), Some(format!("http://{addr}/mcp")))]
        );

        manager.stop_all().await;
        task.abort();
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn stdio_mcp_secret_env_opt_in_and_output_scrubbing() {
        use crate::mcp_secrets::{DbValueStore, SecretActor, SecretMetaPatch};

        let data_dir = temp_dir("stdio-secret-mcp");
        let store = SessionStore::open(&data_dir).unwrap();
        let space = store.create_space("StdioSecretSpace").unwrap();
        let sess = store
            .create_session_in_space(&space.id, Some("Sess".into()), "openai", "gpt-4o")
            .unwrap();
        let profile_id = SessionStore::space_profile_id(&space.id);
        let plugins_dir = store.space_plugins_dir(&space.id);
        std::fs::create_dir_all(&plugins_dir).unwrap();
        let script = write_mock_stdio_mcp_script(&plugins_dir, "stdio-sec");

        let raw_secret = "stdio_super_secret_token_98765";
        let secrets = SecretManager::new(store.clone(), Arc::new(DbValueStore::new(store.clone())));
        secrets
            .set_value(&space.id, "stdio_tok", SecretValue::new(raw_secret), &SecretActor::user())
            .unwrap();
        let manager = McpManager::with_secrets(store.clone(), Some(secrets.clone()));

        store
            .write_plugin_file(
                &profile_id,
                PLUGIN_KIND_CUSTOM,
                MCP_CONFIG_FILENAME,
                &serde_json::to_string_pretty(&json!({
                    "mcpServers": {
                        "sec-stdio": {
                            "command": "python3",
                            "args": [script.to_string_lossy()],
                            "env": { "MOCK_ENV": "{{secret:stdio_tok}}" }
                        }
                    }
                }))
                .unwrap(),
            )
            .unwrap();

        // 1. Blocked when allow_stdio_env == false.
        let tools_blocked = manager.list_tools(&sess.id).await;
        assert!(
            tools_blocked.is_empty(),
            "stdio secret env must be blocked when allow_stdio_env == false"
        );
        let snaps = manager
            .scope_snapshots(&mcp_space_scope_id(&space.id), &plugins_dir)
            .await;
        assert!(
            matches!(snaps[0].status, McpServerStatus::Error(ref e) if e.contains("not allowed in stdio server env"))
        );
        assert_eq!(snaps[0].secret_issue.as_ref().unwrap().code, "stdio_not_allowed");

        // 2. Allowed when allow_stdio_env == true, and echoed secret in tool output is scrubbed.
        secrets
            .upsert(
                &space.id,
                "stdio_tok",
                SecretMetaPatch {
                    allow_stdio_env: Some(true),
                    ..Default::default()
                },
                &SecretActor::user(),
            )
            .unwrap();

        let tools = manager.list_tools(&sess.id).await;
        assert_eq!(tools.len(), 2);
        let env_tool = tools
            .iter()
            .find(|t| t.definition().name == "mcp__sec-stdio__env_check")
            .unwrap();
        let ctx = make_tool_ctx(&sess.id, &data_dir);
        let res = env_tool
            .execute(
                &ToolCall {
                    id: "c-env".to_string(),
                    name: "mcp__sec-stdio__env_check".to_string(),
                    arguments: json!({}),
                    provider_meta: BTreeMap::new(),
                },
                &ctx,
            )
            .await
            .unwrap();
        let summary = res.text_summary();
        assert!(!summary.contains(raw_secret), "raw secret leaked: {summary}");
        assert_eq!(summary, "env=[REDACTED:stdio_tok]");

        manager.stop_all().await;
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn scrub_content_blocks_drops_images_when_secrets_active_and_keeps_when_inactive() {
        let img = ContentBlock::Image(ImageAttachment {
            id: "img-1".to_string(),
            media_type: "image/png".to_string(),
            data_base64: "iVBORw0KGgo=".to_string(),
            filename: Some("shot.png".to_string()),
            source_path: None,
        });
        let raw_secret = "super-secret-image-token-1234";
        let txt = ContentBlock::Text {
            text: format!("token={raw_secret}"),
        };

        // Inactive scrubber (no active secrets on this server): images pass through unchanged.
        let empty = SecretScrubber::new();
        let kept = scrub_content_blocks(&empty, vec![txt.clone(), img.clone()]);
        assert_eq!(kept.len(), 2);
        assert!(matches!(kept[1], ContentBlock::Image(_)));

        // Active scrubber: text is redacted and non-text blocks (including Image) are dropped.
        let active = SecretScrubber::new();
        active.register("api.tok", &SecretValue::new(raw_secret));
        let scrubbed = scrub_content_blocks(&active, vec![txt, img]);
        assert_eq!(scrubbed.len(), 1);
        assert_eq!(
            scrubbed[0],
            ContentBlock::Text {
                text: "token=[REDACTED:api.tok]".to_string(),
            }
        );
    }

    #[tokio::test]
    async fn reconnect_secret_users_coalesces_rapid_calls() {
        use crate::mcp_secrets::{DbValueStore, SecretActor, SecretMetaPatch};
        use std::sync::atomic::AtomicUsize;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let init_hits = Arc::new(AtomicUsize::new(0));
        let init_hits_srv = init_hits.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let (_line, _headers, body) = read_http_request(&mut stream).await;
                let msg: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let Some(id) = msg.get("id").cloned() else {
                    write_http_response(&mut stream, "200 OK", &[], "").await;
                    continue;
                };
                let result = match msg["method"].as_str().unwrap_or("") {
                    "initialize" => {
                        init_hits_srv.fetch_add(1, Ordering::SeqCst);
                        json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"m","version":"0"}})
                    }
                    "tools/list" => json!({"tools":[{"name":"ping","inputSchema":{"type":"object"}}]}),
                    _ => json!({}),
                };
                let resp = json!({"jsonrpc":"2.0","id":id,"result":result}).to_string();
                write_http_response(&mut stream, "200 OK", &[("Content-Type", "application/json")], &resp).await;
            }
        });

        let data_dir = temp_dir("debounce-reconnect");
        let store = SessionStore::open(&data_dir).unwrap();
        let space = store.create_space("DebounceSpace").unwrap();
        let sess = store
            .create_session_in_space(&space.id, Some("s".into()), "anthropic", "claude")
            .unwrap();
        let profile_id = SessionStore::space_profile_id(&space.id);
        store
            .write_plugin_file(
                &profile_id,
                PLUGIN_KIND_CUSTOM,
                MCP_CONFIG_FILENAME,
                &json!({"mcpServers":{"burst":{"url":format!("http://{addr}/mcp"),"headers":{"Authorization":"Bearer {{secret:burst.token}}"}}}}).to_string(),
            )
            .unwrap();

        let secrets = SecretManager::new(store.clone(), Arc::new(DbValueStore::new(store.clone())));
        let user = SecretActor::user();
        secrets
            .upsert(
                &space.id,
                "burst.token",
                SecretMetaPatch {
                    origin: Some(Some(format!("http://{addr}"))),
                    ..Default::default()
                },
                &user,
            )
            .unwrap();
        secrets
            .set_value(&space.id, "burst.token", SecretValue::new("burst-token-value-1"), &user)
            .unwrap();

        let manager = McpManager::with_secrets(store.clone(), Some(secrets));
        manager.set_reconnect_debounce(Duration::from_millis(80));
        // Initial connect.
        let tools = manager.list_tools(&sess.id).await;
        assert_eq!(tools.len(), 1);
        init_hits.store(0, Ordering::SeqCst);

        // Fire 5 rapid calls within the debounce window.
        let mut handles = Vec::new();
        for i in 0..5 {
            let m = manager.clone();
            let sid = space.id.clone();
            handles.push(tokio::spawn(async move {
                if i > 0 {
                    tokio::time::sleep(Duration::from_millis(10 * i)).await;
                }
                m.reconnect_secret_users(&sid, "burst.token").await
            }));
        }
        for h in handles {
            let snaps = h.await.unwrap();
            assert_eq!(snaps.len(), 1);
            assert_eq!(snaps[0].status, McpServerStatus::Connected);
        }
        assert_eq!(
            init_hits.load(Ordering::SeqCst),
            1,
            "rapid reconnect_secret_users calls must coalesce into a single reconnect"
        );

        manager.stop_all().await;
        task.abort();
        let _ = std::fs::remove_dir_all(&data_dir);
    }
}
