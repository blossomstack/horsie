//! `/api/v1/mcp-secrets` (#HorsieDev/262): the user's write path for MCP secrets.
//!
//! Every route requires the server bearer token / session cookie (the user credential; agents
//! aren't given it). Values are write-only: no route returns a value, a command's env values,
//! command output, or stderr.

use crate::error::ServerError;
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::{Path, Query, State};
use horsie_api::common::OkResponse;
use horsie_api::secrets::{
    McpSecret as ApiMcpSecret, McpSecretAuditEntry, McpSecretAuditResponse, McpSecretListResponse,
    McpSecretReference, SetMcpSecretCommandRequest, SetMcpSecretValueRequest, TestMcpSecretResponse,
    UpsertMcpSecretRequest,
};
use horsie_extensions::{
    CommandInput, McpManager, McpSecret, SecretActor, SecretManager, SecretMetaPatch,
    SecretSourceKind, SecretValue,
};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

#[derive(Debug, Deserialize)]
pub struct ListMcpSecretsQuery {
    pub space_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AuditQuery {
    pub space_id: Option<String>,
    pub name: Option<String>,
    pub limit: Option<usize>,
}

fn secrets(state: &ServerState) -> Result<Arc<SecretManager>, ServerError> {
    state
        .mcp_manager
        .secrets()
        .ok_or_else(|| ServerError::internal("MCP secrets are not available"))
}

/// Converts a secret to its API form (metadata only), including the servers referencing it.
pub fn to_api_mcp_secret(mcp: &McpManager, s: McpSecret) -> ApiMcpSecret {
    let refs = mcp.servers_referencing_secret(&s.space_id, &s.name);
    to_api_mcp_secret_with_refs(s, refs)
}

fn to_api_mcp_secret_with_refs(
    s: McpSecret,
    refs: Vec<(String, String, Option<String>)>,
) -> ApiMcpSecret {
    let referenced_by = refs
        .into_iter()
        .map(|(scope_id, server_name, url)| McpSecretReference {
            scope_id,
            server_name,
            url,
        })
        .collect();
    let state = s.state().to_string();
    let (argv, env_keys, env_refs, timeout, ttl) = match &s.command {
        Some(c) if s.source_kind == SecretSourceKind::Command => (
            Some(c.argv.clone()),
            Some(c.env.keys().cloned().collect()),
            // Env values are `{{secret:<name>}}` references: return the names only.
            Some(
                c.env
                    .iter()
                    .filter_map(|(k, v)| {
                        horsie_extensions::parse_exact_secret_handle(v).map(|n| (k.clone(), n))
                    })
                    .collect::<HashMap<String, String>>(),
            ),
            Some(c.timeout_secs),
            Some(c.ttl_secs),
        ),
        _ => (None, None, None, None, None),
    };
    ApiMcpSecret {
        space_id: s.space_id,
        name: s.name,
        description: s.description,
        origin: s.origin,
        allow_plain_http: s.allow_plain_http,
        allow_stdio_env: s.allow_stdio_env,
        source_kind: s.source_kind.as_str().to_string(),
        value_store: s.value_store.map(|k| k.as_str().to_string()),
        command_argv: argv,
        command_env_keys: env_keys,
        command_env_refs: env_refs,
        source_set_at: s.source_set_at,
        command_timeout_secs: timeout,
        command_ttl_secs: ttl,
        error_code: if state == "error" { s.last_error_code } else { None },
        state,
        last_resolved_at: s.last_resolved_at,
        referenced_by,
        created_at: s.created_at,
        updated_at: s.updated_at,
        updated_by: s.updated_by,
    }
}

/// Reconnects the MCP servers that use a secret, in the background (commands may take seconds).
fn spawn_reconnect(state: &Arc<ServerState>, space_id: &str, name: &str) {
    let mcp = state.mcp_manager.clone();
    let (space_id, name) = (space_id.to_string(), name.to_string());
    tokio::spawn(async move {
        let _ = mcp.reconnect_secret_users(&space_id, &name).await;
    });
}

fn non_empty(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

/// `GET /api/v1/mcp-secrets` (optional `?space_id=...`)
pub async fn list_mcp_secrets(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<ListMcpSecretsQuery>,
) -> Result<Json<McpSecretListResponse>, ServerError> {
    let mgr = secrets(&state)?;
    // Discover each space's MCP configs once, not once per secret.
    let mut refs_by_space: HashMap<String, BTreeMap<String, Vec<(String, String, Option<String>)>>> =
        HashMap::new();
    let items = mgr
        .list(non_empty(query.space_id.as_deref()))?
        .into_iter()
        .map(|s| {
            let refs = refs_by_space
                .entry(s.space_id.clone())
                .or_insert_with(|| state.mcp_manager.secret_references_for_space(&s.space_id))
                .remove(&s.name)
                .unwrap_or_default();
            to_api_mcp_secret_with_refs(s, refs)
        })
        .collect();
    Ok(Json(McpSecretListResponse {
        secrets: items,
        value_store: mgr.value_store_kind().as_str().to_string(),
    }))
}

/// `PUT /api/v1/mcp-secrets/{space_id}/{name}`: create or update metadata.
pub async fn upsert_mcp_secret(
    State(state): State<Arc<ServerState>>,
    Path((space_id, name)): Path<(String, String)>,
    Json(req): Json<UpsertMcpSecretRequest>,
) -> Result<Json<ApiMcpSecret>, ServerError> {
    let mgr = secrets(&state)?;
    let patch = SecretMetaPatch {
        description: req.description,
        origin: req.origin.map(|o| Some(o).filter(|o| !o.trim().is_empty())),
        allow_plain_http: req.allow_plain_http,
        allow_stdio_env: req.allow_stdio_env,
    };
    let saved = mgr.upsert(&space_id, &name, patch, &SecretActor::user())?;
    spawn_reconnect(&state, &space_id, &name);
    Ok(Json(to_api_mcp_secret(&state.mcp_manager, saved)))
}

/// `PUT /api/v1/mcp-secrets/{space_id}/{name}/value`: set a literal value (user only).
pub async fn set_mcp_secret_value(
    State(state): State<Arc<ServerState>>,
    Path((space_id, name)): Path<(String, String)>,
    Json(req): Json<SetMcpSecretValueRequest>,
) -> Result<Json<ApiMcpSecret>, ServerError> {
    let mgr = secrets(&state)?;
    let value = SecretValue::new(req.value);
    let saved = tokio::task::spawn_blocking({
        let mgr = mgr.clone();
        let (space_id, name) = (space_id.clone(), name.clone());
        move || mgr.set_value(&space_id, &name, value, &SecretActor::user())
    })
    .await
    .map_err(|_| ServerError::internal("secret write task failed"))??;
    spawn_reconnect(&state, &space_id, &name);
    Ok(Json(to_api_mcp_secret(&state.mcp_manager, saved)))
}

/// `PUT /api/v1/mcp-secrets/{space_id}/{name}/command`: set a command source.
pub async fn set_mcp_secret_command(
    State(state): State<Arc<ServerState>>,
    Path((space_id, name)): Path<(String, String)>,
    Json(req): Json<SetMcpSecretCommandRequest>,
) -> Result<Json<ApiMcpSecret>, ServerError> {
    let mgr = secrets(&state)?;
    let input = CommandInput {
        argv: req.argv,
        env: req.env.into_iter().collect(),
        timeout_secs: req.timeout_secs,
        ttl_secs: req.ttl_secs,
    };
    let saved = tokio::task::spawn_blocking({
        let mgr = mgr.clone();
        let (space_id, name) = (space_id.clone(), name.clone());
        move || mgr.set_command(&space_id, &name, input, &SecretActor::user())
    })
    .await
    .map_err(|_| ServerError::internal("secret write task failed"))??;
    spawn_reconnect(&state, &space_id, &name);
    Ok(Json(to_api_mcp_secret(&state.mcp_manager, saved)))
}

/// `POST /api/v1/mcp-secrets/{space_id}/{name}/test`: runs/loads the source once and reports
/// only `ok` or an error code (never the value or command output).
pub async fn test_mcp_secret(
    State(state): State<Arc<ServerState>>,
    Path((space_id, name)): Path<(String, String)>,
) -> Result<Json<TestMcpSecretResponse>, ServerError> {
    let mgr = secrets(&state)?;
    if mgr.get(&space_id, &name)?.is_none() {
        return Err(ServerError::not_found("secret not found"));
    }
    let result = mgr.test(&space_id, &name).await;
    Ok(Json(TestMcpSecretResponse {
        ok: result.is_ok(),
        error_code: result.err().map(|c| c.as_code()),
    }))
}

/// `DELETE /api/v1/mcp-secrets/{space_id}/{name}/source`: clears the value or command.
pub async fn clear_mcp_secret(
    State(state): State<Arc<ServerState>>,
    Path((space_id, name)): Path<(String, String)>,
) -> Result<Json<ApiMcpSecret>, ServerError> {
    let mgr = secrets(&state)?;
    let saved = tokio::task::spawn_blocking({
        let mgr = mgr.clone();
        let (space_id, name) = (space_id.clone(), name.clone());
        move || mgr.clear(&space_id, &name, &SecretActor::user())
    })
    .await
    .map_err(|_| ServerError::internal("secret write task failed"))??;
    spawn_reconnect(&state, &space_id, &name);
    Ok(Json(to_api_mcp_secret(&state.mcp_manager, saved)))
}

/// `DELETE /api/v1/mcp-secrets/{space_id}/{name}`
pub async fn delete_mcp_secret(
    State(state): State<Arc<ServerState>>,
    Path((space_id, name)): Path<(String, String)>,
) -> Result<Json<OkResponse>, ServerError> {
    let mgr = secrets(&state)?;
    let deleted = tokio::task::spawn_blocking({
        let mgr = mgr.clone();
        let (space_id, name) = (space_id.clone(), name.clone());
        move || mgr.delete(&space_id, &name, &SecretActor::user())
    })
    .await
    .map_err(|_| ServerError::internal("secret write task failed"))??;
    if !deleted {
        return Err(ServerError::not_found("secret not found"));
    }
    spawn_reconnect(&state, &space_id, &name);
    Ok(Json(OkResponse::new(true)))
}

/// `GET /api/v1/mcp-secrets/audit` (optional `?space_id=&name=&limit=`)
pub async fn list_mcp_secret_audit(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<AuditQuery>,
) -> Result<Json<McpSecretAuditResponse>, ServerError> {
    let mgr = secrets(&state)?;
    let entries = mgr
        .audit(
            non_empty(query.space_id.as_deref()),
            non_empty(query.name.as_deref()),
            query.limit.unwrap_or(100),
        )?
        .into_iter()
        .map(|e| McpSecretAuditEntry {
            id: e.id,
            ts: e.ts,
            space_id: e.space_id,
            name: e.name,
            action: e.action,
            actor_kind: e.actor_kind,
            actor_id: e.actor_id,
            changed_fields: e.changed_fields,
            source_kind: e.source_kind,
        })
        .collect();
    Ok(Json(McpSecretAuditResponse { entries }))
}
