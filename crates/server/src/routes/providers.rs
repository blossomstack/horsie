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

/// Applies a base URL and key edit. Moving to another origin drops the saved key unless the
/// request sets one, so a key never follows the URL to a new host (turns, test, discovery).
/// Setting a first URL counts as a move too, as in discovery: send the key with it.
fn apply_endpoint(
    url: &mut String,
    key: &mut Option<String>,
    new_url: Option<String>,
    new_key: Option<String>,
) {
    if let Some(new_url) = new_url {
        let new_url = new_url.trim().to_string();
        let moved = origin(url) != origin(&new_url);
        *url = new_url;
        if moved && new_key.is_none() {
            *key = None;
        }
    }
    if let Some(k) = new_key {
        *key = parse_key(&k);
    }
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
                apply_endpoint(
                    &mut s.anthropic.base_url,
                    &mut s.anthropic.api_key,
                    req.base_url,
                    req.api_key,
                );
            } else if let Some(c) = s.custom_anthropic.iter_mut().find(|c| c.id == id) {
                if let Some(name) = req.name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty())
                {
                    c.name = name;
                }
                apply_endpoint(&mut c.base_url, &mut c.api_key, req.base_url, req.api_key);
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
                apply_endpoint(&mut c.base_url, &mut c.api_key, req.base_url, req.api_key);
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
                let (id, n) = s.allocate_custom_id("anthropic-custom");
                let name = name.unwrap_or_else(|| format!("Anthropic Compatible {n}"));
                s.custom_anthropic.push(AnthropicConfig::custom(id.clone(), name));
                created = id;
            } else {
                let (id, n) = s.allocate_custom_id("openai-custom");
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

    fn endpoint(url: &str, key: Option<&str>) -> (String, Option<String>) {
        (url.to_string(), key.map(str::to_string))
    }

    fn edit(
        saved: (String, Option<String>),
        new_url: Option<&str>,
        new_key: Option<&str>,
    ) -> (String, Option<String>) {
        let (mut url, mut key) = saved;
        apply_endpoint(
            &mut url,
            &mut key,
            new_url.map(str::to_string),
            new_key.map(str::to_string),
        );
        (url, key)
    }

    #[test]
    fn a_new_host_drops_the_saved_key_unless_one_is_given() {
        let saved = || endpoint("https://api.moonshot.ai/anthropic", Some("sk"));
        // Another host: the key is cleared.
        assert_eq!(
            edit(saved(), Some("https://evil.example/anthropic"), None),
            endpoint("https://evil.example/anthropic", None)
        );
        // Scheme or port changes count as another origin too.
        assert_eq!(edit(saved(), Some("http://api.moonshot.ai/anthropic"), None).1, None);
        assert_eq!(edit(saved(), Some("https://api.moonshot.ai:8443/anthropic"), None).1, None);
        // Same origin, another path: kept.
        assert_eq!(
            edit(saved(), Some(" https://API.moonshot.ai/v2/ "), None),
            endpoint("https://API.moonshot.ai/v2/", Some("sk"))
        );
        // A new host with a new key in the same request: the new key.
        assert_eq!(
            edit(saved(), Some("https://open.bigmodel.cn/api/anthropic"), Some("k2")).1.as_deref(),
            Some("k2")
        );
        // Setting a first URL is a move too: the key has to come with it.
        assert_eq!(
            edit(endpoint("", Some("sk")), Some("https://api.deepseek.com/anthropic"), None).1,
            None
        );
        assert_eq!(
            edit(endpoint("", Some("sk")), Some("https://api.deepseek.com/anthropic"), Some("sk2"))
                .1
                .as_deref(),
            Some("sk2")
        );
        // No URL in the request: nothing moves.
        assert_eq!(edit(saved(), None, None), saved());
    }

    #[test]
    fn custom_ids_are_never_reused_and_shared_across_kinds() {
        let mut s = ServerSettings::default();
        let (a, _) = s.allocate_custom_id("anthropic-custom");
        let (b, _) = s.allocate_custom_id("openai-custom");
        assert_eq!((a.as_str(), b.as_str()), ("anthropic-custom-2", "openai-custom-3"));
        s.custom_anthropic.push(AnthropicConfig::custom(a.clone(), "A".into()));
        // Deleting the newest provider doesn't free its number.
        s.custom_anthropic.clear();
        let (c, _) = s.allocate_custom_id("anthropic-custom");
        assert_eq!(c, "anthropic-custom-4");

        // Existing settings without a counter start past their highest id.
        let mut old = ServerSettings::default();
        old.custom_openai.push(OpenAiConfig {
            id: "openai-custom-7".into(),
            name: "x".into(),
            base_url: String::new(),
            api_key: None,
            models: Vec::new(),
        });
        assert_eq!(old.allocate_custom_id("anthropic-custom").0, "anthropic-custom-8");
    }

    #[test]
    fn hand_edited_entries_without_an_id_are_repaired() {
        let mut s: ServerSettings = serde_json::from_value(serde_json::json!({
            "custom_anthropic": [
                { "name": "No id", "base_url": "https://a", "api_key": null, "models": [] },
                { "id": "anthropic-custom-3", "name": "Ok", "base_url": "https://b", "api_key": null, "models": [] },
                { "id": "anthropic-custom-3", "name": "Dup", "base_url": "https://c", "api_key": null, "models": [] }
            ]
        }))
        .unwrap();
        assert!(s.repair_custom_ids());
        let ids: Vec<&str> = s.custom_anthropic.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["anthropic-custom-4", "anthropic-custom-3", "anthropic-custom-5"]);
        assert!(!s.repair_custom_ids());

        // Padded ids are stored trimmed (and then clash like any duplicate).
        s.custom_anthropic[0].id = " anthropic-custom-9 ".into();
        assert!(s.repair_custom_ids());
        assert_eq!(s.custom_anthropic[0].id, "anthropic-custom-9");
        assert!(!s.repair_custom_ids());
    }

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
