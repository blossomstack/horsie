use ti_core::{
    AgentTarget, ClassifierConfig, DEFAULT_MAX_SUBAGENTS_PER_SESSION, ExternalAgentsConfig,
    PermissionMode, ProviderRegistry, ThinkingLevel, TitleModelConfig,
};
use ti_providers::{
    AnthropicConfig, AnthropicProvider, DemoProvider, OpenAiCompatibleProvider, OpenAiConfig,
    VertexConfig, VertexProvider,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const DEFAULT_ARCHIVE_RETENTION_DAYS: u32 = 30;

fn default_theme() -> String {
    "dark".to_string()
}

fn default_archive_retention_days() -> u32 {
    DEFAULT_ARCHIVE_RETENTION_DAYS
}

fn default_max_subagents_per_session() -> usize {
    DEFAULT_MAX_SUBAGENTS_PER_SESSION
}

/// Headless-compatible mirror of `<data_dir>/settings.json`.
///
/// Unknown fields (such as desktop-only `global_hotkey`) are preserved in `extra`
/// so saving from `ti-server` never clobbers `ti-app` settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerSettings {
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default)]
    pub thinking_level: ThinkingLevel,
    #[serde(default)]
    pub permission_mode: PermissionMode,
    #[serde(default)]
    pub classifier: ClassifierConfig,
    #[serde(default)]
    pub title_model: TitleModelConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_target: Option<AgentTarget>,
    #[serde(default)]
    pub external_agents: ExternalAgentsConfig,
    #[serde(default)]
    pub last_space_id: Option<String>,
    #[serde(default = "default_archive_retention_days")]
    pub archive_retention_days: u32,
    #[serde(default = "default_max_subagents_per_session")]
    pub max_subagents_per_session: usize,
    #[serde(default)]
    pub vertex: VertexConfig,
    #[serde(default)]
    pub openai: OpenAiConfig,
    #[serde(default)]
    pub custom_openai: Vec<OpenAiConfig>,
    #[serde(default)]
    pub anthropic: AnthropicConfig,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            thinking_level: ThinkingLevel::Medium,
            permission_mode: PermissionMode::Ask,
            classifier: ClassifierConfig::default(),
            title_model: TitleModelConfig::default(),
            default_target: None,
            external_agents: ExternalAgentsConfig::default(),
            last_space_id: None,
            archive_retention_days: DEFAULT_ARCHIVE_RETENTION_DAYS,
            max_subagents_per_session: DEFAULT_MAX_SUBAGENTS_PER_SESSION,
            vertex: VertexConfig::default(),
            openai: OpenAiConfig::default(),
            custom_openai: Vec::new(),
            anthropic: AnthropicConfig::default(),
            extra: BTreeMap::new(),
        }
    }
}

impl ServerSettings {
    pub fn file_path(data_dir: &Path) -> PathBuf {
        data_dir.join("settings.json")
    }

    pub fn load(data_dir: &Path) -> Self {
        let path = Self::file_path(data_dir);
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<Self>(&raw) {
                return parsed;
            }
        }
        Self::default()
    }

    pub fn save(&self, data_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(data_dir)?;
        let path = Self::file_path(data_dir);
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::other(e))?;
        std::fs::write(path, json)
    }
}

/// Built-in providers handed to the `ti_*` admin tools, which edit their configs in place.
pub struct BuiltinProviders {
    pub vertex: Arc<VertexProvider>,
    pub openai: Arc<OpenAiCompatibleProvider>,
    pub anthropic: Arc<AnthropicProvider>,
}

/// Registers configured model providers (plus the built-in `DemoProvider`) into `registry`.
pub fn register_providers_from_settings(
    registry: &ProviderRegistry,
    settings: &ServerSettings,
) -> BuiltinProviders {
    registry.register(Arc::new(DemoProvider::new()));

    let builtin = BuiltinProviders {
        vertex: Arc::new(VertexProvider::new(settings.vertex.clone())),
        openai: Arc::new(OpenAiCompatibleProvider::new(settings.openai.clone())),
        anthropic: Arc::new(AnthropicProvider::new(settings.anthropic.clone())),
    };

    if settings
        .anthropic
        .api_key
        .as_deref()
        .is_some_and(|k| !k.trim().is_empty())
    {
        registry.register(builtin.anthropic.clone());
    }
    if settings
        .openai
        .api_key
        .as_deref()
        .is_some_and(|k| !k.trim().is_empty())
        || !settings.openai.base_url.trim().is_empty()
    {
        registry.register(builtin.openai.clone());
    }
    for custom in &settings.custom_openai {
        if !custom.id.trim().is_empty() && !custom.base_url.trim().is_empty() {
            registry.register(Arc::new(OpenAiCompatibleProvider::new(custom.clone())));
        }
    }
    if !settings.vertex.project_id.trim().is_empty() {
        registry.register(builtin.vertex.clone());
    }
    builtin
}
