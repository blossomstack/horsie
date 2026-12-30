use crate::system_tray::GlobalHotkeyPreset;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use horsie_server::ServerConfig;

fn default_theme() -> String {
    "dark".to_string()
}

fn default_true() -> bool {
    true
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
    /// Fixed address for Local mode's embedded server (e.g. "127.0.0.1:7420") so other devices
    /// can reach it; `None` = a private random loopback port with a per-launch token.
    #[serde(default)]
    pub local_listen_addr: Option<String>,
    /// Bearer token for the fixed address; generated once and kept until regenerated.
    #[serde(default)]
    pub local_token: Option<String>,
}

impl Default for ServerConnectionConfig {
    fn default() -> Self {
        Self {
            mode: ServerMode::Local,
            remote_url: String::new(),
            remote_token: None,
            local_listen_addr: None,
            local_token: None,
        }
    }
}

/// 32 random bytes, hex-encoded.
pub fn generate_local_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("OS random source unavailable");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl ServerConnectionConfig {
    pub fn local_listen_addr(&self) -> Option<&str> {
        self.local_listen_addr
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
    }

    /// Generates `local_token` if a fixed address needs one; returns true when it changed.
    pub fn ensure_local_token(&mut self) -> bool {
        let missing = self
            .local_token
            .as_deref()
            .is_none_or(|t| t.trim().is_empty());
        if self.local_listen_addr().is_some() && missing {
            self.local_token = Some(generate_local_token());
            return true;
        }
        false
    }

    /// How Local mode's embedded server binds and authenticates.
    pub fn embedded_server_config(&self, data_dir: &Path) -> anyhow::Result<ServerConfig> {
        let Some(addr) = self.local_listen_addr() else {
            let token = format!("ti_local_{}", uuid::Uuid::new_v4().simple());
            return Ok(ServerConfig::local_ephemeral(data_dir.to_path_buf(), Some(token)));
        };
        let bind_addr: SocketAddr = addr
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid listen address '{addr}' (expected host:port, e.g. 127.0.0.1:7420)"))?;
        // A fixed address always requires the token, loopback or not.
        let token = self
            .local_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| anyhow::anyhow!("listen address {bind_addr} has no token"))?;
        Ok(ServerConfig {
            bind_addr,
            data_dir: data_dir.to_path_buf(),
            token: Some(token.to_string()),
            disable_auth: false,
        })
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
    #[serde(default = "default_true")]
    pub desktop_notifications_enabled: bool,
    #[serde(default)]
    pub onboarding_completed: bool,
    #[serde(default)]
    pub server: ServerConnectionConfig,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            global_hotkey: GlobalHotkeyPreset::default(),
            desktop_notifications_enabled: true,
            onboarding_completed: false,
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
        assert!(parsed.desktop_notifications_enabled);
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
            ..Default::default()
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

    async fn start_embedded(
        config: &ServerConnectionConfig,
        data_dir: &Path,
    ) -> anyhow::Result<horsie_server::ServerHandle> {
        let srv_cfg = config.embedded_server_config(data_dir)?;
        let state = horsie_server::runtime::ServerState::initialize(data_dir.to_path_buf(), |_| {
            Vec::new()
        })?;
        horsie_server::start_server_with_state(srv_cfg, state).await
    }

    fn free_loopback_addr() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("addr").to_string()
    }

    async fn health_ok(base_url: &str, token: Option<&str>) -> bool {
        let client = horsie_client::TiClient::new(base_url, token.map(str::to_string)).expect("client");
        client.health().await.is_ok()
    }

    #[tokio::test]
    async fn fixed_address_requires_the_persisted_token_across_restarts() {
        let dir = temp_dir("local-listen");
        let addr = free_loopback_addr();
        let mut settings = AppSettings::default();
        settings.server.local_listen_addr = Some(addr.clone());
        assert!(settings.server.ensure_local_token());
        let token = settings.server.local_token.clone().expect("token generated");
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        settings.save(&dir).expect("save settings");

        let handle = start_embedded(&settings.server, &dir).await.expect("start");
        assert_eq!(handle.local_addr.to_string(), addr);
        let url = handle.base_url();
        assert!(health_ok(&url, Some(&token)).await);
        assert!(!health_ok(&url, Some("wrong-token")).await);
        assert!(!health_ok(&url, None).await);
        handle.shutdown().await.expect("shutdown");

        // A restart reloads the same token and binds the same address.
        let mut reloaded = AppSettings::load(&dir).server;
        assert!(!reloaded.ensure_local_token());
        assert_eq!(reloaded.local_token.as_deref(), Some(token.as_str()));
        let handle = start_embedded(&reloaded, &dir).await.expect("restart");
        assert_eq!(handle.local_addr.to_string(), addr);
        assert!(health_ok(&handle.base_url(), Some(&token)).await);
        handle.shutdown().await.expect("shutdown");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unset_address_keeps_ephemeral_loopback_with_a_fresh_token() {
        let dir = temp_dir("local-ephemeral");
        let mut config = ServerConnectionConfig::default();
        assert!(!config.ensure_local_token());
        assert_eq!(config.local_token, None);
        let first = config.embedded_server_config(&dir).expect("config");
        let second = config.embedded_server_config(&dir).expect("config");
        assert!(first.bind_addr.ip().is_loopback());
        assert_eq!(first.bind_addr.port(), 0);
        assert!(first.token.is_some());
        assert_ne!(first.token, second.token);
    }

    #[test]
    fn fixed_address_without_a_token_is_refused() {
        let dir = temp_dir("local-no-token");
        let config = ServerConnectionConfig {
            local_listen_addr: Some("0.0.0.0:7420".to_string()),
            ..Default::default()
        };
        assert!(config.embedded_server_config(&dir).is_err());
    }
}
