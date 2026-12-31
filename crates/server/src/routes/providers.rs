use crate::convert::{from_api_auth_style, from_api_thinking_mode, to_api_provider_configs};
use crate::error::{ApiResult, ServerError};
use crate::runtime::ServerState;
use crate::settings::ServerSettings;
use axum::Json;
use axum::extract::{Path, State};
use std::sync::Arc;
use horsie_api::common::OkResponse;
use horsie_api::settings::{
    CreateCustomProviderRequest, CustomProviderKind, DiscoverModelsRequest,
    DiscoverModelsResponse, ProviderAuthTestResponse, ProviderConfig, ProviderConfigListResponse,
    ProviderModelRequest, UpdateProviderConfigRequest,
};
use horsie_providers::{AnthropicConfig, AnthropicProvider, ModelListError, OpenAiConfig};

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
            .map(|c| &mut c.models)
            .or_else(|| {
                s.custom_anthropic
                    .iter_mut()
                    .find(|c| c.id == id)
                    .map(|c| &mut c.models)
            }),
    }
}

fn custom_mut<'a>(s: &'a mut ServerSettings, id: &str) -> Option<&'a mut OpenAiConfig> {
    match id {
        "openai" => Some(&mut s.openai),
        _ => s.custom_openai.iter_mut().find(|c| c.id == id),
    }
}

fn custom_anthropic(s: &ServerSettings, id: &str) -> Option<AnthropicConfig> {
    s.custom_anthropic.iter().find(|c| c.id == id).cloned()
}

/// A provider id not used by a builtin or an added provider of either kind.
fn next_custom_id(s: &ServerSettings, prefix: &str, mut n: usize) -> (String, usize) {
    let taken = |id: &str| {
        matches!(id, "openai" | "anthropic" | "vertex" | "demo")
            || s.custom_openai.iter().any(|c| c.id == id)
            || s.custom_anthropic.iter().any(|c| c.id == id)
    };
    loop {
        let id = format!("{prefix}-{n}");
        if !taken(&id) {
            return (id, n);
        }
        n += 1;
    }
}

fn save_err(e: std::io::Error) -> ServerError {
    ServerError::internal(format!("failed to save settings: {e}"))
}

fn parse_key(raw: &str) -> Option<String> {
    Some(raw.trim().to_string()).filter(|k| !k.is_empty())
}

fn model_list_err(e: ModelListError) -> ServerError {
    match e {
        ModelListError::Unsupported(m) | ModelListError::Unauthorized(m) => {
            ServerError::bad_request(m)
        }
        ModelListError::Other(m) => ServerError::internal(m),
    }
}

/// `scheme://host[:port]`, lowercased, for comparing endpoints.
fn origin(url: &str) -> String {
    let url = url.trim().to_ascii_lowercase();
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url.as_str()));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    format!("{scheme}://{authority}")
}

/// The endpoint and key a discovery call uses. A saved key is never sent to an origin other
/// than the saved one, so a caller can't point it at a host of their choosing.
fn discovery_target(
    req_url: Option<String>,
    req_key: Option<String>,
    saved_url: String,
    saved_key: Option<String>,
) -> (String, Option<String>) {
    let key = match req_key {
        Some(k) => parse_key(&k),
        None => match &req_url {
            Some(url) if origin(url) != origin(&saved_url) => None,
            _ => saved_key,
        },
    };
    (req_url.unwrap_or(saved_url), key)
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
            } else if let Some(c) = s.custom_anthropic.iter_mut().find(|c| c.id == id) {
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
                if let Some(style) = req.auth_style {
                    c.auth_style = from_api_auth_style(&style);
                }
                if let Some(mode) = req.thinking_mode {
                    c.thinking = from_api_thinking_mode(&mode);
                }
                if let Some(caching) = req.prompt_caching {
                    c.prompt_caching = caching;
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
    let anthropic = matches!(req.kind, Some(CustomProviderKind::Anthropic));
    let name = req.name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    let mut created = String::new();
    state
        .settings
        .update(|s| {
            if anthropic {
                let (id, n) =
                    next_custom_id(s, "anthropic-custom", s.custom_anthropic.len() + 2);
                let name = name.unwrap_or_else(|| format!("Anthropic Compatible {n}"));
                s.custom_anthropic.push(AnthropicConfig::custom(id.clone(), name));
                created = id;
            } else {
                let (id, n) = next_custom_id(s, "openai-custom", s.custom_openai.len() + 2);
                let name = name.unwrap_or_else(|| format!("OpenAI Compatible {n}"));
                s.custom_openai.push(OpenAiConfig {
                    id: id.clone(),
                    name,
                    base_url: String::new(),
                    api_key: None,
                    models: Vec::new(),
                });
                created = id;
            }
        })
        .map_err(save_err)?;
    Ok(Json(config(&state, &created)?))
}

pub async fn delete_custom_provider(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<OkResponse>> {
    if !state.settings.read(|s| {
        s.custom_openai.iter().any(|c| c.id == id) || s.custom_anthropic.iter().any(|c| c.id == id)
    }) {
        return Err(ServerError::bad_request(format!(
            "only added providers can be removed: {id}"
        )));
    }
    state
        .settings
        .update(|s| {
            s.custom_openai.retain(|c| c.id != id);
            s.custom_anthropic.retain(|c| c.id != id);
        })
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
            if let Some(saved) = state.settings.read(|s| custom_anthropic(s, &id)) {
                let auth_style = req
                    .auth_style
                    .as_ref()
                    .map(from_api_auth_style)
                    .unwrap_or(saved.auth_style);
                let (base_url, api_key) =
                    discovery_target(req.base_url, req.api_key, saved.base_url, saved.api_key);
                let models = state
                    .settings
                    .anthropic()
                    .fetch_models_from(&base_url, api_key.as_deref(), auth_style)
                    .await
                    .map_err(model_list_err)?;
                return Ok(Json(DiscoverModelsResponse::new(models)));
            }
            let saved = state
                .settings
                .read(|s| match id.as_str() {
                    "openai" => Some(s.openai.clone()),
                    _ => s.custom_openai.iter().find(|c| c.id == id).cloned(),
                })
                .ok_or_else(|| ServerError::not_found(format!("provider not found: {id}")))?;
            let (base_url, api_key) =
                discovery_target(req.base_url, req.api_key, saved.base_url, saved.api_key);
            state
                .settings
                .openai()
                .fetch_models_from(&base_url, api_key.as_deref())
                .await?
        }
    };
    Ok(Json(DiscoverModelsResponse::new(models)))
}

/// Vertex checks Application Default Credentials; an Anthropic-compatible provider checks its
/// saved endpoint and key.
pub async fn test_provider_auth(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<ProviderAuthTestResponse>> {
    if let Some(saved) = state.settings.read(|s| custom_anthropic(s, &id)) {
        let res = match AnthropicProvider::new(saved).test_connection().await {
            Ok(msg) => ProviderAuthTestResponse::new(true, msg),
            Err(msg) => ProviderAuthTestResponse::new(false, msg),
        };
        return Ok(Json(res));
    }
    if id != "vertex" {
        return Err(ServerError::bad_request(format!(
            "auth test is only available for vertex and Anthropic-compatible providers, not {id}"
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_key_only_goes_to_the_saved_origin() {
        let saved = || ("https://api.moonshot.ai/anthropic".to_string(), Some("sk".to_string()));
        let target = |url: Option<&str>, key: Option<&str>| {
            let (su, sk) = saved();
            discovery_target(url.map(str::to_string), key.map(str::to_string), su, sk)
        };
        // Nothing overridden: saved endpoint and key.
        assert_eq!(target(None, None), saved());
        // Same origin, another path: the saved key still applies.
        assert_eq!(
            target(Some("https://API.moonshot.ai/v2/"), None).1.as_deref(),
            Some("sk")
        );
        // Another host: never the saved key.
        assert_eq!(target(Some("https://attacker.example/anthropic"), None).1, None);
        assert_eq!(target(Some("http://api.moonshot.ai/anthropic"), None).1, None);
        // An explicit key wins; an empty one means none.
        assert_eq!(
            target(Some("https://other.example"), Some(" k2 ")).1.as_deref(),
            Some("k2")
        );
        assert_eq!(target(None, Some("")).1, None);
    }
}
