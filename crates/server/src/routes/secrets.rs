use crate::error::ServerError;
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use std::sync::Arc;
use horsie_api::common::OkResponse;
use horsie_api::secrets::{
    SecretBackend as ApiSecretBackend, SecretPolicy as ApiSecretPolicy, SecretPolicyListResponse,
    UpsertSecretPolicyRequest,
};
use horsie_extensions::{SecretBackend, SecretPolicy, SecretPolicyUpsert};

#[derive(Debug, Deserialize)]
pub struct ListSecretPoliciesQuery {
    pub space_id: Option<String>,
}

fn to_api_backend(backend: SecretBackend) -> ApiSecretBackend {
    match backend {
        SecretBackend::Broker => ApiSecretBackend::Broker,
        SecretBackend::Local => ApiSecretBackend::Local,
    }
}

fn from_api_backend(backend: ApiSecretBackend) -> SecretBackend {
    match backend {
        ApiSecretBackend::Broker => SecretBackend::Broker,
        ApiSecretBackend::Local => SecretBackend::Local,
    }
}

fn to_api_secret_policy(policy: SecretPolicy) -> ApiSecretPolicy {
    ApiSecretPolicy::new(
        policy.alias,
        policy.description,
        policy.allowed_spaces,
        policy.allowed_hosts,
        policy.allow_stdio_env,
        to_api_backend(policy.backend),
        policy.created_at,
        policy.updated_at,
    )
}

/// `GET /api/v1/secrets/policies` (optional `?space_id=...`)
pub async fn list_secret_policies(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<ListSecretPoliciesQuery>,
) -> Result<Json<SecretPolicyListResponse>, ServerError> {
    let policies = match query
        .space_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(space_id) => state.store.list_secret_policies_for_space(space_id)?,
        None => state.store.list_secret_policies()?,
    };
    let items = policies.into_iter().map(to_api_secret_policy).collect();
    Ok(Json(SecretPolicyListResponse::new(items)))
}

/// `PUT /api/v1/secrets/policies/{alias}`
pub async fn upsert_secret_policy(
    State(state): State<Arc<ServerState>>,
    Path(alias): Path<String>,
    Json(req): Json<UpsertSecretPolicyRequest>,
) -> Result<Json<ApiSecretPolicy>, ServerError> {
    let input = SecretPolicyUpsert {
        alias,
        description: req.description.unwrap_or_default(),
        allowed_spaces: req.allowed_spaces.unwrap_or_default(),
        allowed_hosts: req.allowed_hosts.unwrap_or_default(),
        allow_stdio_env: req.allow_stdio_env.unwrap_or(false),
        backend: req
            .backend
            .map(from_api_backend)
            .unwrap_or(SecretBackend::Broker),
    };
    let saved = state.store.upsert_secret_policy(&input)?;
    Ok(Json(to_api_secret_policy(saved)))
}

/// `DELETE /api/v1/secrets/policies/{alias}`
pub async fn delete_secret_policy(
    State(state): State<Arc<ServerState>>,
    Path(alias): Path<String>,
) -> Result<Json<OkResponse>, ServerError> {
    let deleted = state.store.delete_secret_policy(&alias)?;
    if !deleted {
        return Err(ServerError::not_found(format!(
            "secret policy '{alias}' not found"
        )));
    }
    Ok(Json(OkResponse::new(true)))
}
