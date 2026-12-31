use crate::ti_tools::TiStateChange;
use horsie_core::{
    AgentTarget, ClassifierConfig, DEFAULT_MAX_SUBAGENTS_PER_SESSION, ExternalAgentsConfig,
    ModelProvider, PermissionMode, ProviderRegistry, SpaceMeta, ThinkingLevel, TitleModelConfig,
};
use horsie_providers::{
    AnthropicConfig, AnthropicProvider, DemoProvider, OpenAiCompatibleProvider, OpenAiConfig,
    VertexConfig, VertexProvider,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use horsie_extensions::{ROOT_BOT_AUTONOMY_KEY, RootBotAutonomy, SERVER_SETTINGS_KEY, SessionStore};
use tokio::sync::broadcast;

pub const DEFAULT_ARCHIVE_RETENTION_DAYS: u32 = 30;

/// Nothing named a target and neither the space nor the settings has a usable default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoDefaultTarget;

impl std::fmt::Display for NoDefaultTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("No default model: set one in Settings or for this space.")
    }
}

impl std::error::Error for NoDefaultTarget {}

fn default_theme() -> String {
    "dark".to_string()
}

fn default_archive_retention_days() -> u32 {
    DEFAULT_ARCHIVE_RETENTION_DAYS
}

fn default_max_subagents_per_session() -> usize {
    DEFAULT_MAX_SUBAGENTS_PER_SESSION
}

/// Server-wide settings persisted in SQLite (`server_settings` table); desktop-only preferences
/// live in the app's own local file (`app-settings.json`).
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
    /// Added Anthropic-compatible endpoints (`anthropic-custom-N`).
    #[serde(default)]
    pub custom_anthropic: Vec<AnthropicConfig>,
    /// The next `N` for an added provider of either kind. Only grows, so a deleted provider's
    /// id is never handed to a new one (bots and sessions keep pointing at the old id).
    #[serde(default)]
    pub next_custom_provider_id: u64,
    #[serde(default)]
    pub notifications: crate::notifications::NotificationsConfig,
    /// Shared base instructions Markdown injected into every Space Maintainer bot.
    #[serde(default)]
    pub fleet_maintainer_instructions_md: String,
    /// Revocable autonomy mode for the built-in Horsie root bot (`confirm` | `full`).
    #[serde(default)]
    pub root_bot_autonomy: RootBotAutonomy,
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
            custom_anthropic: Vec::new(),
            next_custom_provider_id: 0,
            notifications: crate::notifications::NotificationsConfig::default(),
            fleet_maintainer_instructions_md: String::new(),
            root_bot_autonomy: RootBotAutonomy::Confirm,
        }
    }
}

const BUILTIN_PROVIDER_IDS: [&str; 4] = ["openai", "anthropic", "vertex", "demo"];

/// `N` of an `openai-custom-N` / `anthropic-custom-N` id.
fn custom_id_number(id: &str) -> Option<u64> {
    id.strip_prefix("openai-custom-")
        .or_else(|| id.strip_prefix("anthropic-custom-"))
        .and_then(|n| n.parse().ok())
}

impl ServerSettings {
    fn custom_ids(&self) -> impl Iterator<Item = &str> {
        self.custom_openai
            .iter()
            .map(|c| c.id.as_str())
            .chain(self.custom_anthropic.iter().map(|c| c.id.as_str()))
    }

    /// A fresh `{prefix}-N` id for an added provider. `N` comes from the shared counter, which
    /// starts past every existing id and never goes back.
    pub fn allocate_custom_id(&mut self, prefix: &str) -> (String, u64) {
        let floor = self
            .custom_ids()
            .filter_map(custom_id_number)
            .max()
            .map_or(2, |n| n.saturating_add(1));
        let mut n = self.next_custom_provider_id.max(floor).max(2);
        loop {
            let id = format!("{prefix}-{n}");
            if !BUILTIN_PROVIDER_IDS.contains(&id.as_str()) && !self.custom_ids().any(|c| c == id)
            {
                self.next_custom_provider_id = n.saturating_add(1);
                return (id, n);
            }
            n = n.saturating_add(1);
        }
    }

    /// Gives added providers with a blank, builtin or duplicate id (hand-edited settings) a
    /// fresh id, so each shows up once. Returns whether anything changed.
    pub fn repair_custom_ids(&mut self) -> bool {
        // Ids are stored trimmed, so `" x "` and `"x"` are one provider.
        let mut trimmed = false;
        for id in self
            .custom_openai
            .iter_mut()
            .map(|c| &mut c.id)
            .chain(self.custom_anthropic.iter_mut().map(|c| &mut c.id))
        {
            if id.trim() != id.as_str() {
                *id = id.trim().to_string();
                trimmed = true;
            }
        }
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut bad_openai = Vec::new();
        for (i, c) in self.custom_openai.iter().enumerate() {
            let id = c.id.trim();
            if id.is_empty() || BUILTIN_PROVIDER_IDS.contains(&id) || !seen.insert(id.to_string()) {
                bad_openai.push(i);
            }
        }
        let mut bad_anthropic = Vec::new();
        for (i, c) in self.custom_anthropic.iter().enumerate() {
            let id = c.id.trim();
            if id.is_empty() || BUILTIN_PROVIDER_IDS.contains(&id) || !seen.insert(id.to_string()) {
                bad_anthropic.push(i);
            }
        }
        for i in &bad_openai {
            self.custom_openai[*i].id = String::new();
        }
        for i in &bad_anthropic {
            self.custom_anthropic[*i].id = String::new();
        }
        for i in &bad_openai {
            let (id, _) = self.allocate_custom_id("openai-custom");
            tracing::warn!(provider_id = %id, "repaired an added provider without a usable id");
            self.custom_openai[*i].id = id;
        }
        for i in &bad_anthropic {
            let (id, _) = self.allocate_custom_id("anthropic-custom");
            tracing::warn!(provider_id = %id, "repaired an added provider without a usable id");
            self.custom_anthropic[*i].id = id;
        }
        trimmed || !(bad_openai.is_empty() && bad_anthropic.is_empty())
    }

    pub fn load(store: &SessionStore) -> Self {
        let mut settings = match store.get_server_setting(SERVER_SETTINGS_KEY) {
            Ok(Some(raw)) => match serde_json::from_str::<Self>(&raw) {
                Ok(parsed) => parsed,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "failed to parse server_settings row from SQLite; falling back to defaults"
                    );
                    Self::default()
                }
            },
            Ok(None) => Self::default(),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "failed to read server_settings from SQLite; falling back to defaults"
                );
                Self::default()
            }
        };
        if let Ok(fleet_md) = store.get_fleet_maintainer_instructions() {
            if !fleet_md.is_empty() || settings.fleet_maintainer_instructions_md.is_empty() {
                settings.fleet_maintainer_instructions_md = fleet_md;
            }
        }
        if let Ok(Some(_)) = store.get_server_setting(ROOT_BOT_AUTONOMY_KEY) {
            if let Ok(mode) = store.get_root_bot_autonomy() {
                settings.root_bot_autonomy = mode;
            }
        }
        settings
    }

    pub fn save(&self, store: &SessionStore) -> std::io::Result<()> {
        store
            .set_fleet_maintainer_instructions(&self.fleet_maintainer_instructions_md)
            .map_err(std::io::Error::other)?;
        store
            .set_root_bot_autonomy(self.root_bot_autonomy)
            .map_err(std::io::Error::other)?;
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        store
            .set_server_setting(SERVER_SETTINGS_KEY, &json)
            .map_err(std::io::Error::other)
    }
}

/// The one owner of a server's settings: every read comes from memory and every mutation
/// persists to SQLite, refreshes the live providers, and announces `SettingsUpdated`.
pub struct SettingsService {
    store: Arc<SessionStore>,
    current: RwLock<ServerSettings>,
    // Serializes read-modify-persist so concurrent writers never drop each other's change.
    writer: Mutex<()>,
    registry: Arc<ProviderRegistry>,
    vertex: Arc<VertexProvider>,
    openai: Arc<OpenAiCompatibleProvider>,
    anthropic: Arc<AnthropicProvider>,
    custom: Mutex<BTreeMap<String, Arc<OpenAiCompatibleProvider>>>,
    custom_anthropic: Mutex<BTreeMap<String, Arc<AnthropicProvider>>>,
    changes: broadcast::Sender<TiStateChange>,
}

impl SettingsService {
    /// Loads server settings from SQLite (`store`) and registers the configured providers into
    /// `registry`.
    pub fn load(
        store: Arc<SessionStore>,
        registry: Arc<ProviderRegistry>,
        changes: broadcast::Sender<TiStateChange>,
    ) -> Arc<Self> {
        let mut settings = ServerSettings::load(&store);
        // Ids are what bots and sessions point at, so a repaired id is saved right away.
        if settings.repair_custom_ids() {
            if let Err(err) = settings.save(&store) {
                tracing::warn!(error = %err, "failed to save repaired provider ids");
            }
        }
        registry.register(Arc::new(DemoProvider::new()));
        let service = Arc::new(Self {
            store,
            vertex: Arc::new(VertexProvider::new(settings.vertex.clone())),
            openai: Arc::new(OpenAiCompatibleProvider::new(settings.openai.clone())),
            anthropic: Arc::new(AnthropicProvider::new(settings.anthropic.clone())),
            current: RwLock::new(settings.clone()),
            writer: Mutex::new(()),
            registry,
            custom: Mutex::new(BTreeMap::new()),
            custom_anthropic: Mutex::new(BTreeMap::new()),
            changes,
        });
        service.sync_providers(&settings);
        service
    }

    pub fn data_dir(&self) -> &Path {
        self.store.data_dir()
    }

    pub fn get(&self) -> ServerSettings {
        self.current.read().expect("settings lock poisoned").clone()
    }

    pub fn read<R>(&self, f: impl FnOnce(&ServerSettings) -> R) -> R {
        f(&self.current.read().expect("settings lock poisoned"))
    }

    /// Applies `f`, persists to SQLite, refreshes providers, and emits `SettingsUpdated`.
    pub fn update(&self, f: impl FnOnce(&mut ServerSettings)) -> std::io::Result<ServerSettings> {
        let _writer = self.writer.lock().expect("settings writer poisoned");
        let mut next = self.get();
        f(&mut next);
        next.save(&self.store)?;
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

    /// Target for a new session, or a bot run, that names none: the space's default, then the
    /// global default. A default on a disabled external runtime is skipped.
    pub fn default_target(&self, space: Option<&SpaceMeta>) -> Result<AgentTarget, NoDefaultTarget> {
        let usable = |t: &AgentTarget, ext: &ExternalAgentsConfig| match t {
            AgentTarget::Native { .. } => true,
            AgentTarget::ClaudeCode { .. } => ext.claude_code.enabled,
            AgentTarget::Pi { .. } => ext.pi.enabled,
            AgentTarget::Agy { .. } => ext.agy.enabled,
        };
        self.read(|s| {
            space
                .and_then(|sp| sp.default_target.clone())
                .into_iter()
                .chain(s.default_target.clone())
                .find(|t| usable(t, &s.external_agents))
        })
        .ok_or(NoDefaultTarget)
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
        let anthropic_ids: std::collections::BTreeSet<&str> = s
            .custom_anthropic
            .iter()
            .filter(|c| is_usable_custom_id(&c.id, &c.base_url))
            .map(|c| c.id.as_str())
            .collect();
        custom.retain(|id, _| {
            let keep = wanted.contains_key(id.as_str());
            // An id that moved to the other kind is re-registered below.
            if !keep && !anthropic_ids.contains(id.as_str()) {
                self.registry.unregister(id);
            }
            keep
        });
        for (id, cfg) in &wanted {
            match custom.get(*id) {
                // The provider's display name is fixed at construction, so a rename rebuilds it.
                Some(p) if p.current_config().name == cfg.name => p.set_config((*cfg).clone()),
                _ => {
                    let p = Arc::new(OpenAiCompatibleProvider::new((*cfg).clone()));
                    self.registry.register(p.clone());
                    custom.insert(id.to_string(), p);
                }
            }
        }

        // Ids are unique across kinds; an OpenAI-compatible entry wins a (hand-made) clash.
        let mut custom_an = self
            .custom_anthropic
            .lock()
            .expect("custom anthropic providers poisoned");
        let wanted_an: BTreeMap<&str, &AnthropicConfig> = s
            .custom_anthropic
            .iter()
            .filter(|c| is_usable_custom_id(&c.id, &c.base_url) && !wanted.contains_key(c.id.as_str()))
            .map(|c| (c.id.as_str(), c))
            .collect();
        custom_an.retain(|id, _| {
            let keep = wanted_an.contains_key(id.as_str());
            if !keep && !wanted.contains_key(id.as_str()) {
                self.registry.unregister(id);
            }
            keep
        });
        for (id, cfg) in wanted_an {
            match custom_an.get(id) {
                Some(p) if p.current_config().name == cfg.name => p.set_config(cfg.clone()),
                _ => {
                    let p = Arc::new(AnthropicProvider::new(cfg.clone()));
                    self.registry.register(p.clone());
                    custom_an.insert(id.to_string(), p);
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
    is_usable_custom_id(&c.id, &c.base_url)
}

fn is_usable_custom_id(id: &str, base_url: &str) -> bool {
    let id = id.trim();
    !id.is_empty()
        && !matches!(id, "openai" | "anthropic" | "vertex" | "demo")
        && !base_url.trim().is_empty()
}
