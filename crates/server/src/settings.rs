use crate::ti_tools::TiStateChange;
use ti_core::{
    AgentTarget, ClassifierConfig, DEFAULT_MAX_SUBAGENTS_PER_SESSION, ExternalAgentsConfig,
    ModelProvider, PermissionMode, ProviderRegistry, SpaceMeta, ThinkingLevel, TitleModelConfig,
};
use ti_providers::{
    AnthropicConfig, AnthropicProvider, DemoProvider, OpenAiCompatibleProvider, OpenAiConfig,
    VertexConfig, VertexProvider,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::broadcast;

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

/// The server's `<data_dir>/settings.json`; desktop-only preferences live in the app's own file.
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

/// The one owner of a data dir's settings: every read comes from memory and every mutation
/// persists, refreshes the live providers, and announces `SettingsUpdated`.
pub struct SettingsService {
    data_dir: PathBuf,
    current: RwLock<ServerSettings>,
    // Serializes read-modify-persist so concurrent writers never drop each other's change.
    writer: Mutex<()>,
    registry: Arc<ProviderRegistry>,
    vertex: Arc<VertexProvider>,
    openai: Arc<OpenAiCompatibleProvider>,
    anthropic: Arc<AnthropicProvider>,
    custom: Mutex<BTreeMap<String, Arc<OpenAiCompatibleProvider>>>,
    changes: broadcast::Sender<TiStateChange>,
}

impl SettingsService {
    /// Loads `<data_dir>/settings.json` and registers the configured providers into `registry`.
    pub fn load(
        data_dir: PathBuf,
        registry: Arc<ProviderRegistry>,
        changes: broadcast::Sender<TiStateChange>,
    ) -> Arc<Self> {
        let settings = ServerSettings::load(&data_dir);
        registry.register(Arc::new(DemoProvider::new()));
        let service = Arc::new(Self {
            data_dir,
            vertex: Arc::new(VertexProvider::new(settings.vertex.clone())),
            openai: Arc::new(OpenAiCompatibleProvider::new(settings.openai.clone())),
            anthropic: Arc::new(AnthropicProvider::new(settings.anthropic.clone())),
            current: RwLock::new(settings.clone()),
            writer: Mutex::new(()),
            registry,
            custom: Mutex::new(BTreeMap::new()),
            changes,
        });
        service.sync_providers(&settings);
        service
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn get(&self) -> ServerSettings {
        self.current.read().expect("settings lock poisoned").clone()
    }

    pub fn read<R>(&self, f: impl FnOnce(&ServerSettings) -> R) -> R {
        f(&self.current.read().expect("settings lock poisoned"))
    }

    /// Applies `f`, persists, refreshes providers, and emits `SettingsUpdated`.
    pub fn update(&self, f: impl FnOnce(&mut ServerSettings)) -> std::io::Result<ServerSettings> {
        let _writer = self.writer.lock().expect("settings writer poisoned");
        let mut next = self.get();
        f(&mut next);
        next.save(&self.data_dir)?;
        *self.current.write().expect("settings lock poisoned") = next.clone();
        self.sync_providers(&next);
        let _ = self.changes.send(TiStateChange::SettingsUpdated);
        Ok(next)
    }

    pub fn vertex(&self) -> Arc<VertexProvider> {
        self.vertex.clone()
    }

    pub fn openai(&self) -> Arc<OpenAiCompatibleProvider> {
        self.openai.clone()
    }

    pub fn anthropic(&self) -> Arc<AnthropicProvider> {
        self.anthropic.clone()
    }

    /// Target for a new session or bot that names none: the space's default, then the global
    /// default, then the first native model. A default on a disabled external runtime is skipped.
    pub fn default_target(&self, space: Option<&SpaceMeta>) -> AgentTarget {
        let usable = |t: &AgentTarget, ext: &ExternalAgentsConfig| match t {
            AgentTarget::Native { .. } => true,
            AgentTarget::ClaudeCode { .. } => ext.claude_code.enabled,
            AgentTarget::Pi { .. } => ext.pi.enabled,
        };
        self.read(|s| {
            space
                .and_then(|sp| sp.default_target.clone())
                .into_iter()
                .chain(s.default_target.clone())
                .find(|t| usable(t, &s.external_agents))
        })
        .unwrap_or_else(|| {
            let (provider_id, model_id) = self.default_provider_model();
            AgentTarget::native(provider_id, model_id)
        })
    }

    /// The first model of the first registered non-demo provider (demo when nothing else is).
    pub fn default_provider_model(&self) -> (String, String) {
        let providers = self.registry.list();
        if let Some(first) = providers
            .iter()
            .find(|p| p.id() != "demo")
            .or_else(|| providers.first())
        {
            let model_id = first
                .models()
                .first()
                .map(|m| m.id.clone())
                .unwrap_or_else(|| "demo-1".to_string());
            return (first.id().to_string(), model_id);
        }
        ("demo".to_string(), "demo-1".to_string())
    }

    fn sync_providers(&self, s: &ServerSettings) {
        self.vertex.update_config(s.vertex.clone());
        self.openai.set_config(s.openai.clone());
        self.anthropic.set_config(s.anthropic.clone());
        self.toggle(self.anthropic.clone(), has_key(&s.anthropic.api_key));
        self.toggle(
            self.openai.clone(),
            has_key(&s.openai.api_key) || !s.openai.base_url.trim().is_empty(),
        );
        self.toggle(self.vertex.clone(), !s.vertex.project_id.trim().is_empty());

        let mut custom = self.custom.lock().expect("custom providers poisoned");
        let wanted: BTreeMap<&str, &OpenAiConfig> = s
            .custom_openai
            .iter()
            .filter(|c| is_usable_custom(c))
            .map(|c| (c.id.as_str(), c))
            .collect();
        custom.retain(|id, _| {
            let keep = wanted.contains_key(id.as_str());
            if !keep {
                self.registry.unregister(id);
            }
            keep
        });
        for (id, cfg) in wanted {
            match custom.get(id) {
                // The provider's display name is fixed at construction, so a rename rebuilds it.
                Some(p) if p.current_config().name == cfg.name => p.set_config(cfg.clone()),
                _ => {
                    let p = Arc::new(OpenAiCompatibleProvider::new(cfg.clone()));
                    self.registry.register(p.clone());
                    custom.insert(id.to_string(), p);
                }
            }
        }
    }

    fn toggle(&self, provider: Arc<dyn ModelProvider>, enabled: bool) {
        if enabled {
            self.registry.register(provider);
        } else {
            self.registry.unregister(provider.id());
        }
    }
}

fn has_key(key: &Option<String>) -> bool {
    key.as_deref().is_some_and(|k| !k.trim().is_empty())
}

fn is_usable_custom(c: &OpenAiConfig) -> bool {
    let id = c.id.trim();
    !id.is_empty()
        && !matches!(id, "openai" | "anthropic" | "vertex" | "demo")
        && !c.base_url.trim().is_empty()
}
