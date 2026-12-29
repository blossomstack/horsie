use crate::convert::to_api_provider_configs;
use crate::error::{ApiResult, ServerError};
use crate::runtime::ServerState;
use crate::settings::ServerSettings;
use axum::Json;
use axum::extract::{Path, State};
use std::sync::Arc;
use horsie_api::common::OkResponse;
use horsie_api::settings::{
    CreateCustomProviderRequest, DiscoverModelsRequest, DiscoverModelsResponse,
    ProviderAuthTestResponse, ProviderConfig, ProviderConfigListResponse, ProviderModelRequest,
    UpdateProviderConfigRequest,
};
use horsie_providers::OpenAiConfig;

fn configs(state: &ServerState) -> Vec<ProviderConfig> {
    state
        .settings
        .read(|s| to_api_provider_configs(s, &state.providers))
}

fn config(state: &ServerState, id: &str) -> ApiResult<ProviderConfig> {
    configs(state)
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| ServerError::not_found(format!("provider not found: {id}")))
}

fn models_mut<'a>(s: &'a mut ServerSettings, id: &str) -> Option<&'a mut Vec<String>> {
    match id {
        "vertex" => Some(&mut s.vertex.models),
        "openai" => Some(&mut s.openai.models),
        "anthropic" => Some(&mut s.anthropic.models),
        _ => s
            .custom_openai
            .iter_mut()
            .find(|c| c.id == id)
            .map(|c| &mut c.models),
    }
}

fn custom_mut<'a>(s: &'a mut ServerSettings, id: &str) -> Option<&'a mut OpenAiConfig> {
    match id {
        "openai" => Some(&mut s.openai),
        _ => s.custom_openai.iter_mut().find(|c| c.id == id),
    }
}

fn save_err(e: std::io::Error) -> ServerError {
    ServerError::internal(format!("failed to save settings: {e}"))
}

fn parse_key(raw: &str) -> Option<String> {
    Some(raw.trim().to_string()).filter(|k| !k.is_empty())
}

pub async fn list_provider_configs(
    State(state): State<Arc<ServerState>>,
) -> ApiResult<Json<ProviderConfigListResponse>> {
    Ok(Json(ProviderConfigListResponse::new(configs(&state))))
}

pub async fn get_provider_config(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<ProviderConfig>> {
    Ok(Json(config(&state, &id)?))
}

pub async fn update_provider_config(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(req): Json<UpdateProviderConfigRequest>,
) -> ApiResult<Json<ProviderConfig>> {
    config(&state, &id)?;
    state
        .settings
        .update(|s| {
            if id == "vertex" {
                if let Some(p) = req.project_id {
                    s.vertex.project_id = p.trim().to_string();
                }
                if let Some(loc) = req.location {
                    s.vertex.location = loc.trim().to_string();
                }
                if let Some(inc) = req.include_thoughts {
                    s.vertex.include_thoughts = inc;
                }
            } else if id == "anthropic" {
                if let Some(url) = req.base_url {
                    s.anthropic.base_url = url.trim().to_string();
                }
                if let Some(key) = req.api_key {
                    s.anthropic.api_key = parse_key(&key);
                }
            } else if let Some(c) = custom_mut(s, &id) {
                if let Some(name) = req.name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty())
                {
                    c.name = name;
                }
                if let Some(url) = req.base_url {
                    c.base_url = url.trim().to_string();
                }
                if let Some(key) = req.api_key {
                    c.api_key = parse_key(&key);
                }
            }
            if let Some(models) = req.models {
                if let Some(slot) = models_mut(s, &id) {
                    *slot = models
                        .into_iter()
                        .map(|m| m.trim().to_string())
                        .filter(|m| !m.is_empty())
                        .collect();
                }
            }
        })
        .map_err(save_err)?;
    Ok(Json(config(&state, &id)?))
}

pub async fn create_custom_provider(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<CreateCustomProviderRequest>,
) -> ApiResult<Json<ProviderConfig>> {
    let mut created = String::new();
    state
        .settings
        .update(|s| {
            let mut n = s.custom_openai.len() + 2;
            let mut id = format!("openai-custom-{n}");
            while s.custom_openai.iter().any(|c| c.id == id) {
                n += 1;
                id = format!("openai-custom-{n}");
            }
            let name = req
                .name
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| format!("OpenAI Compatible {n}"));
            s.custom_openai.push(OpenAiConfig {
                id: id.clone(),
                name,
                base_url: String::new(),
                api_key: None,
                models: Vec::new(),
            });
            created = id;
        })
        .map_err(save_err)?;
    Ok(Json(config(&state, &created)?))
}

pub async fn delete_custom_provider(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<OkResponse>> {
    if !state
        .settings
        .read(|s| s.custom_openai.iter().any(|c| c.id == id))
    {
        return Err(ServerError::bad_request(format!(
            "only added OpenAI-compatible providers can be removed: {id}"
        )));
    }
    state
        .settings
        .update(|s| s.custom_openai.retain(|c| c.id != id))
        .map_err(save_err)?;
    Ok(Json(OkResponse::new(true)))
}

fn change_model(
    state: &ServerState,
    id: &str,
    model_id: &str,
    add: bool,
) -> ApiResult<ProviderConfig> {
    config(state, id)?;
    let model_id = model_id.trim();
    if model_id.is_empty() {
        return Err(ServerError::bad_request("model_id is required"));
    }
    state
        .settings
        .update(|s| {
            if let Some(models) = models_mut(s, id) {
                if add {
                    if !models.iter().any(|m| m == model_id) {
                        models.push(model_id.to_string());
                    }
                } else {
                    models.retain(|m| m != model_id);
                }
            }
        })
        .map_err(save_err)?;
    config(state, id)
}

pub async fn add_provider_model(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(req): Json<ProviderModelRequest>,
) -> ApiResult<Json<ProviderConfig>> {
    Ok(Json(change_model(&state, &id, &req.model_id, true)?))
}

pub async fn remove_provider_model(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(req): Json<ProviderModelRequest>,
) -> ApiResult<Json<ProviderConfig>> {
    Ok(Json(change_model(&state, &id, &req.model_id, false)?))
}

pub async fn discover_provider_models(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(req): Json<DiscoverModelsRequest>,
) -> ApiResult<Json<DiscoverModelsResponse>> {
    config(&state, &id)?;
    let models = match id.as_str() {
        "vertex" => state.settings.vertex().fetch_available_models().await?,
        "anthropic" => {
            return Err(ServerError::bad_request(
                "Anthropic does not support model discovery",
            ));
        }
        _ => {
            let saved = state
                .settings
                .read(|s| match id.as_str() {
                    "openai" => Some(s.openai.clone()),
                    _ => s.custom_openai.iter().find(|c| c.id == id).cloned(),
                })
                .ok_or_else(|| ServerError::not_found(format!("provider not found: {id}")))?;
            let base_url = req.base_url.unwrap_or(saved.base_url);
            let api_key = match req.api_key {
                Some(k) => parse_key(&k),
                None => saved.api_key,
            };
            state
                .settings
                .openai()
                .fetch_models_from(&base_url, api_key.as_deref())
                .await?
        }
    };
    Ok(Json(DiscoverModelsResponse::new(models)))
}

/// Only Vertex has a separate auth step (Application Default Credentials).
pub async fn test_provider_auth(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<ProviderAuthTestResponse>> {
    if id != "vertex" {
        return Err(ServerError::bad_request(format!(
            "auth test is only available for vertex, not {id}"
        )));
    }
    let res = match state.settings.vertex().resolve_adc_token().await {
        Ok((token, quota)) => {
            let preview: String = token.chars().take(12).collect();
            let qp = quota.unwrap_or_else(|| "(none)".to_string());
            ProviderAuthTestResponse::new(
                true,
                format!("ADC OK — acquired token ({preview}…), quota project: {qp}"),
            )
        }
        Err(err) => ProviderAuthTestResponse::new(false, format!("ADC Error: {err}")),
    };
    Ok(Json(res))
}
