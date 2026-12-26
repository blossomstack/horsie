use crate::system_tray::GlobalHotkeyPreset;
use jarvis_core::{
    AgentTarget, ClassifierConfig, DEFAULT_MAX_SUBAGENTS_PER_SESSION, ExternalAgentsConfig,
    PermissionMode, ThinkingLevel, TitleModelConfig,
};
use jarvis_providers::{AnthropicConfig, OpenAiConfig, VertexConfig};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

fn default_theme() -> String {
    "dark".to_string()
}

pub const DEFAULT_ARCHIVE_RETENTION_DAYS: u32 = 30;

fn default_archive_retention_days() -> u32 {
    DEFAULT_ARCHIVE_RETENTION_DAYS
}

fn default_max_subagents_per_session() -> usize {
    DEFAULT_MAX_SUBAGENTS_PER_SESSION
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ServerMode {
    /// Automatically starts and connects to an in-process loopback `jarvis-server`.
    #[default]
    Local,
    /// Connects to an external/remote `jarvis-server` over HTTP/SSE.
    Remote,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerConnectionConfig {
    #[serde(default)]
    pub mode: ServerMode,
    #[serde(default)]
    pub remote_url: String,
    #[serde(default)]
    pub remote_token: Option<String>,
}

impl Default for ServerConnectionConfig {
    fn default() -> Self {
        Self {
            mode: ServerMode::Local,
            remote_url: String::new(),
            remote_token: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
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
    pub global_hotkey: GlobalHotkeyPreset,
    #[serde(default)]
    pub vertex: VertexConfig,
    #[serde(default)]
    pub openai: OpenAiConfig,
    #[serde(default)]
    pub custom_openai: Vec<OpenAiConfig>,
    #[serde(default)]
    pub anthropic: AnthropicConfig,
    #[serde(default)]
    pub server: ServerConnectionConfig,
}

impl Default for AppSettings {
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
            global_hotkey: GlobalHotkeyPreset::default(),
            vertex: VertexConfig::default(),
            openai: OpenAiConfig::default(),
            custom_openai: Vec::new(),
            anthropic: AnthropicConfig::default(),
            server: ServerConnectionConfig::default(),
        }
    }
}

impl AppSettings {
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
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        std::fs::write(path, json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_last_space_id() {
        let dir = std::env::temp_dir().join(format!(
            "jarvis-settings-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let mut settings = AppSettings::default();
        settings.last_space_id = Some("space-work".to_string());
        settings.save(&dir).expect("save settings");

        let loaded = AppSettings::load(&dir);
        assert_eq!(loaded.last_space_id.as_deref(), Some("space-work"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_last_space_id_defaults_to_none() {
        let raw = r#"{"theme":"light"}"#;
        let parsed: AppSettings = serde_json::from_str(raw).expect("parse legacy settings");
        assert_eq!(parsed.theme, "light");
        assert_eq!(parsed.last_space_id, None);
        assert_eq!(parsed.archive_retention_days, DEFAULT_ARCHIVE_RETENTION_DAYS);
        assert_eq!(
            parsed.max_subagents_per_session,
            DEFAULT_MAX_SUBAGENTS_PER_SESSION
        );
        assert_eq!(parsed.global_hotkey, GlobalHotkeyPreset::CmdShiftJ);
    }

    #[test]
    fn round_trips_archive_retention_days() {
        let dir = std::env::temp_dir().join(format!(
            "jarvis-settings-retention-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let mut settings = AppSettings::default();
        settings.archive_retention_days = 14;
        settings.max_subagents_per_session = 6;
        settings.save(&dir).expect("save settings");

        let loaded = AppSettings::load(&dir);
        assert_eq!(loaded.archive_retention_days, 14);
        assert_eq!(loaded.max_subagents_per_session, 6);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trips_custom_openai_providers() {
        let dir = std::env::temp_dir().join(format!(
            "jarvis-settings-custom-openai-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let mut settings = AppSettings::default();
        settings.custom_openai.push(OpenAiConfig {
            id: "openai-ollama".to_string(),
            name: "Ollama".to_string(),
            base_url: "http://localhost:11434/v1".to_string(),
            api_key: None,
            models: vec!["qwen2.5-coder:32b".to_string()],
        });
        settings.save(&dir).expect("save settings");

        let loaded = AppSettings::load(&dir);
        assert_eq!(loaded.custom_openai.len(), 1);
        assert_eq!(loaded.custom_openai[0].id, "openai-ollama");
        assert_eq!(loaded.custom_openai[0].name, "Ollama");
        assert_eq!(loaded.custom_openai[0].models, vec!["qwen2.5-coder:32b"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trips_server_connection_config() {
        let dir = std::env::temp_dir().join(format!(
            "jarvis-settings-server-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let mut settings = AppSettings::default();
        assert_eq!(settings.server.mode, ServerMode::Local);
        assert!(settings.server.remote_url.is_empty());
        assert_eq!(settings.server.remote_token, None);

        settings.server = ServerConnectionConfig {
            mode: ServerMode::Remote,
            remote_url: "http://100.64.0.10:7420".to_string(),
            remote_token: Some("jvs_secret_token".to_string()),
        };
        settings.save(&dir).expect("save settings");

        let loaded = AppSettings::load(&dir);
        assert_eq!(loaded.server.mode, ServerMode::Remote);
        assert_eq!(loaded.server.remote_url, "http://100.64.0.10:7420");
        assert_eq!(
            loaded.server.remote_token.as_deref(),
            Some("jvs_secret_token")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_server_connection_config_defaults_to_local() {
        let raw = r#"{"theme":"dark","archive_retention_days":15}"#;
        let parsed: AppSettings = serde_json::from_str(raw).expect("parse legacy settings");
        assert_eq!(parsed.server, ServerConnectionConfig::default());
        assert_eq!(parsed.server.mode, ServerMode::Local);
        assert_eq!(parsed.title_model, TitleModelConfig::default());
        assert_eq!(parsed.default_target, None);
        assert_eq!(parsed.external_agents, ExternalAgentsConfig::default());
        assert_eq!(parsed.external_agents.claude_code.binary_path, "claude");
        assert_eq!(parsed.external_agents.pi.binary_path, "pi");
    }

    #[test]
    fn round_trips_external_agents_title_model_and_default_target() {
        let dir = std::env::temp_dir().join(format!(
            "jarvis-settings-external-agents-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let mut settings = AppSettings::default();
        settings.title_model = TitleModelConfig {
            provider_id: Some("vertex".to_string()),
            model_id: Some("gemini-2.5-flash".to_string()),
        };
        settings.default_target = Some(AgentTarget::claude_code(Some("opus".to_string())));
        settings.external_agents.claude_code.enabled = true;
        settings.external_agents.claude_code.binary_path = "/usr/local/bin/claude".to_string();
        settings.external_agents.claude_code.default_model = Some("opus".to_string());
        settings.external_agents.claude_code.default_thinking_level = Some(ThinkingLevel::High);
        settings.external_agents.pi.enabled = true;
        settings.external_agents.pi.default_thinking_level = Some(ThinkingLevel::Low);
        settings.external_agents.pi.models = vec!["pi-pro".to_string(), "pi-fast".to_string()];
        settings.save(&dir).expect("save settings");

        let loaded = AppSettings::load(&dir);
        assert_eq!(loaded.title_model.provider_id.as_deref(), Some("vertex"));
        assert_eq!(
            loaded.title_model.model_id.as_deref(),
            Some("gemini-2.5-flash")
        );
        assert_eq!(
            loaded.default_target,
            Some(AgentTarget::claude_code(Some("opus".to_string())))
        );
        assert!(loaded.external_agents.claude_code.enabled);
        assert_eq!(
            loaded.external_agents.claude_code.binary_path,
            "/usr/local/bin/claude"
        );
        assert_eq!(
            loaded.external_agents.claude_code.default_thinking_level,
            Some(ThinkingLevel::High)
        );
        assert!(loaded.external_agents.pi.enabled);
        assert_eq!(
            loaded.external_agents.pi.default_thinking_level,
            Some(ThinkingLevel::Low)
        );
        assert_eq!(loaded.external_agents.pi.models, vec!["pi-pro", "pi-fast"]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
