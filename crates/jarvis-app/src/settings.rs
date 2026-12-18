use crate::system_tray::GlobalHotkeyPreset;
use jarvis_core::{
    ClassifierConfig, DEFAULT_MAX_SUBAGENTS_PER_SESSION, PermissionMode, ThinkingLevel,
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
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            thinking_level: ThinkingLevel::Medium,
            permission_mode: PermissionMode::Auto,
            classifier: ClassifierConfig::default(),
            last_space_id: None,
            archive_retention_days: DEFAULT_ARCHIVE_RETENTION_DAYS,
            max_subagents_per_session: DEFAULT_MAX_SUBAGENTS_PER_SESSION,
            global_hotkey: GlobalHotkeyPreset::default(),
            vertex: VertexConfig::default(),
            openai: OpenAiConfig::default(),
            custom_openai: Vec::new(),
            anthropic: AnthropicConfig::default(),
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
}
