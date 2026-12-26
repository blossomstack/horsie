use crate::system_tray::GlobalHotkeyPreset;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

fn default_theme() -> String {
    "dark".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ServerMode {
    /// Automatically starts and connects to an in-process loopback `ti-server`.
    #[default]
    Local,
    /// Connects to an external/remote `ti-server` over HTTP/SSE.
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

/// Desktop-only preferences. Everything the server uses (providers, thinking level, ...) lives
/// on the server and is edited through its API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default)]
    pub global_hotkey: GlobalHotkeyPreset,
    #[serde(default)]
    pub server: ServerConnectionConfig,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            global_hotkey: GlobalHotkeyPreset::default(),
            server: ServerConnectionConfig::default(),
        }
    }
}

impl AppSettings {
    pub fn file_path(data_dir: &Path) -> PathBuf {
        data_dir.join("app-settings.json")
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
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(path, json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ti-app-settings-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn missing_fields_default() {
        let parsed: AppSettings = serde_json::from_str(r#"{"theme":"light"}"#).expect("parse");
        assert_eq!(parsed.theme, "light");
        assert_eq!(parsed.global_hotkey, GlobalHotkeyPreset::CmdShiftJ);
        assert_eq!(parsed.server, ServerConnectionConfig::default());
        assert_eq!(parsed.server.mode, ServerMode::Local);
    }

    #[test]
    fn round_trips_theme_and_server_connection() {
        let dir = temp_dir("server");
        let mut settings = AppSettings::default();
        settings.theme = "light".to_string();
        settings.server = ServerConnectionConfig {
            mode: ServerMode::Remote,
            remote_url: "http://100.64.0.10:7420".to_string(),
            remote_token: Some("ti_secret_token".to_string()),
        };
        settings.save(&dir).expect("save settings");

        let loaded = AppSettings::load(&dir);
        assert_eq!(loaded.theme, "light");
        assert_eq!(loaded.server.mode, ServerMode::Remote);
        assert_eq!(loaded.server.remote_url, "http://100.64.0.10:7420");
        assert_eq!(loaded.server.remote_token.as_deref(), Some("ti_secret_token"));
        // The server's settings.json is never touched by the app.
        assert!(!dir.join("settings.json").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
