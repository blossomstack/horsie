use crate::system_tray::GlobalHotkeyPreset;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

pub const DEFAULT_REMOTE_LISTEN_ADDR: &str = "0.0.0.0:7421";

fn default_theme() -> String {
    "dark".to_string()
}

fn default_true() -> bool {
    true
}

/// Resolves an explicit CLI `--bind <addr>` / `--bind=<addr>` or `HORSIE_BIND` / `TI_BIND`
/// override so headless smoke tests and `--bind` invocations always bind a TCP listener.
pub fn resolve_bind_override() -> Option<String> {
    let env_horsie = std::env::var("HORSIE_BIND").ok();
    let env_ti = std::env::var("TI_BIND").ok();
    resolve_bind_override_with(
        std::env::args().skip(1),
        env_horsie.as_deref(),
        env_ti.as_deref(),
    )
}

pub fn resolve_bind_override_with<I, S>(
    args: I,
    horsie_bind_env: Option<&str>,
    ti_bind_env: Option<&str>,
) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut cli_bind: Option<String> = None;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let s = arg.as_ref();
        if s == "--bind" {
            if let Some(val) = iter.next() {
                cli_bind = Some(val.as_ref().to_string());
            }
        } else if let Some(val) = s.strip_prefix("--bind=") {
            cli_bind = Some(val.to_string());
        }
    }
    cli_bind
        .or_else(|| horsie_bind_env.map(str::to_string))
        .or_else(|| ti_bind_env.map(str::to_string))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ServerMode {
    /// Runs the embedded `horsie-server` in-process with zero TCP ports bound by default.
    #[default]
    Local,
    /// Connects to an external/remote `horsie-server` over HTTP/SSE.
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
    /// Whether the optional Phone / Remote HTTP TCP listener is enabled in Local mode.
    ///
    /// - `None` on fresh install (no `local_listen_addr`): resolves to `false` (zero TCP ports).
    /// - `None` on upgrade (persisted non-empty `local_listen_addr`): resolves to `true` so
    ///   existing LAN/iOS setups continue working seamlessly.
    /// - `Some(false)`: keeps zero-TCP mode while remembering `local_listen_addr` for later.
    #[serde(default)]
    pub remote_access_enabled: Option<bool>,
    /// Fixed address for Local mode's optional remote TCP listener (e.g. "0.0.0.0:7421").
    #[serde(default)]
    pub local_listen_addr: Option<String>,
    /// Bearer token for the optional remote TCP listener; generated once and kept until regenerated.
    #[serde(default)]
    pub local_token: Option<String>,
}

impl Default for ServerConnectionConfig {
    fn default() -> Self {
        Self {
            mode: ServerMode::Local,
            remote_url: String::new(),
            remote_token: None,
            remote_access_enabled: None,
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

    /// Returns whether the optional Phone / Remote TCP listener should be enabled in Local mode.
    ///
    /// Fresh installs (`remote_access_enabled: None` and no persisted `local_listen_addr`) default
    /// to `false` (zero TCP ports bound). Upgraded installs with a persisted `local_listen_addr`
    /// and `remote_access_enabled: None` default to `true` to preserve existing setups.
    pub fn is_remote_access_enabled(&self) -> bool {
        match self.remote_access_enabled {
            Some(enabled) => enabled,
            None => self.local_listen_addr().is_some(),
        }
    }

    /// Returns the bind address string to display/use when remote access is enabled.
    pub fn remote_listen_addr_or_default(&self) -> &str {
        self.local_listen_addr()
            .unwrap_or(DEFAULT_REMOTE_LISTEN_ADDR)
    }

    /// Parses the TCP bind address that should be started on boot, if any.
    ///
    /// An explicit `--bind` / `HORSIE_BIND` / `TI_BIND` override always wins.
    pub fn startup_remote_bind_addr(
        &self,
        bind_override: Option<&str>,
    ) -> anyhow::Result<Option<SocketAddr>> {
        if let Some(raw) = bind_override.map(str::trim).filter(|a| !a.is_empty()) {
            let addr: SocketAddr = raw.parse().map_err(|_| {
                anyhow::anyhow!(
                    "invalid --bind address '{raw}' (expected host:port, e.g. 127.0.0.1:7421)"
                )
            })?;
            return Ok(Some(addr));
        }

        if !self.is_remote_access_enabled() {
            return Ok(None);
        }

        let raw = self.remote_listen_addr_or_default();
        let addr: SocketAddr = raw.parse().map_err(|_| {
            anyhow::anyhow!(
                "invalid listen address '{raw}' (expected host:port, e.g. {DEFAULT_REMOTE_LISTEN_ADDR})"
            )
        })?;
        Ok(Some(addr))
    }

    /// Generates `local_token` if remote access is enabled and needs one; returns true when it changed.
    pub fn ensure_local_token(&mut self) -> bool {
        let missing = self
            .local_token
            .as_deref()
            .is_none_or(|t| t.trim().is_empty());
        if self.is_remote_access_enabled() && missing {
            self.local_token = Some(generate_local_token());
            return true;
        }
        false
    }
}

/// Display-only sort mode for a single Kanban lane (`Todo`, `In Progress`, `Review`, `Done`).
///
/// Sorting only affects how issues are ordered in the UI and never mutates persisted issue
/// `position` / priority order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum KanbanLaneSort {
    #[default]
    Priority,
    UpdatedDesc,
    CreatedDesc,
    CreatedAsc,
    NumberDesc,
    NumberAsc,
}

impl KanbanLaneSort {
    pub const ALL: [Self; 6] = [
        Self::Priority,
        Self::UpdatedDesc,
        Self::CreatedDesc,
        Self::CreatedAsc,
        Self::NumberDesc,
        Self::NumberAsc,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Priority => "Priority (Manual)",
            Self::UpdatedDesc => "Recently Updated",
            Self::CreatedDesc => "Newest First",
            Self::CreatedAsc => "Oldest First",
            Self::NumberDesc => "Issue # (High → Low)",
            Self::NumberAsc => "Issue # (Low → High)",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Priority => "Priority",
            Self::UpdatedDesc => "Updated",
            Self::CreatedDesc => "Newest",
            Self::CreatedAsc => "Oldest",
            Self::NumberDesc => "# High",
            Self::NumberAsc => "# Low",
        }
    }

    pub fn is_default(self) -> bool {
        self == Self::Priority
    }

    /// Within-lane manual reordering is only enabled when viewing a lane in its persisted
    /// `Priority` order, so date/number sorting can never overwrite manual priority positions.
    pub fn allows_manual_reorder(self) -> bool {
        self == Self::Priority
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
    pub sidebar_collapsed: bool,
    #[serde(default)]
    pub server: ServerConnectionConfig,
    /// Per-lane display sort mode keyed by status (`"todo"`, `"in_progress"`, `"review"`, `"done"`).
    #[serde(default)]
    pub kanban_lane_sorts: HashMap<String, KanbanLaneSort>,
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
    #[serde(default)]
    pub skipped_update_version: Option<String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            global_hotkey: GlobalHotkeyPreset::default(),
            desktop_notifications_enabled: true,
            onboarding_completed: false,
            sidebar_collapsed: false,
            server: ServerConnectionConfig::default(),
            kanban_lane_sorts: HashMap::new(),
            auto_check_updates: true,
            skipped_update_version: None,
        }
    }
}

pub fn resolve_kanban_lane_sort(
    sorts: &HashMap<String, KanbanLaneSort>,
    status_key: &str,
) -> KanbanLaneSort {
    sorts.get(status_key).copied().unwrap_or_default()
}

impl AppSettings {
    pub fn set_kanban_lane_sort(&mut self, status_key: &str, sort: KanbanLaneSort) {
        self.kanban_lane_sorts.insert(status_key.to_string(), sort);
    }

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
        assert!(!parsed.sidebar_collapsed);
        assert_eq!(parsed.server, ServerConnectionConfig::default());
        assert_eq!(parsed.server.mode, ServerMode::Local);
        assert!(parsed.auto_check_updates);
        assert_eq!(parsed.skipped_update_version, None);
    }

    #[test]
    fn round_trips_update_preferences() {
        let dir = temp_dir("updates");
        let mut settings = AppSettings::default();
        assert!(settings.auto_check_updates);
        assert_eq!(settings.skipped_update_version, None);

        settings.auto_check_updates = false;
        settings.skipped_update_version = Some("0.2.0".to_string());
        settings.save(&dir).expect("save settings");

        let loaded = AppSettings::load(&dir);
        assert!(!loaded.auto_check_updates);
        assert_eq!(loaded.skipped_update_version.as_deref(), Some("0.2.0"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trips_theme_and_server_connection() {
        let dir = temp_dir("server");
        let mut settings = AppSettings::default();
        settings.theme = "light".to_string();
        settings.sidebar_collapsed = true;
        settings.server = ServerConnectionConfig {
            mode: ServerMode::Remote,
            remote_url: "http://100.64.0.10:7420".to_string(),
            remote_token: Some("ti_secret_token".to_string()),
            ..Default::default()
        };
        settings.save(&dir).expect("save settings");

        let loaded = AppSettings::load(&dir);
        assert_eq!(loaded.theme, "light");
        assert!(loaded.sidebar_collapsed);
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
    ) -> anyhow::Result<horsie_server::EmbeddedServerHandle> {
        let state = horsie_server::runtime::ServerState::initialize(data_dir.to_path_buf(), |_| {
            Vec::new()
        })?;
        let token = config
            .local_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        horsie_server::start_embedded_server_with_state(state, data_dir, token, false)
    }

    fn free_loopback_addr() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("addr").to_string()
    }

    async fn health_ok(base_url: &str, token: Option<&str>) -> bool {
        let client =
            horsie_client::TiClient::new(base_url, token.map(str::to_string)).expect("client");
        client.health().await.is_ok()
    }

    #[test]
    fn fresh_install_defaults_to_zero_tcp() {
        let mut config = ServerConnectionConfig::default();
        assert!(!config.is_remote_access_enabled());
        assert!(!config.ensure_local_token());
        assert_eq!(config.local_token, None);
        assert_eq!(
            config.startup_remote_bind_addr(None).expect("resolve"),
            None
        );
    }

    #[test]
    fn existing_persisted_bind_addr_upgrades_with_remote_access_enabled() {
        let parsed: AppSettings = serde_json::from_str(
            r#"{
                "server": {
                    "mode": "local",
                    "local_listen_addr": "0.0.0.0:7421",
                    "local_token": "legacy-token-123"
                }
            }"#,
        )
        .expect("parse legacy settings");

        assert_eq!(parsed.server.remote_access_enabled, None);
        assert!(parsed.server.is_remote_access_enabled());
        assert_eq!(
            parsed.server.local_listen_addr(),
            Some("0.0.0.0:7421")
        );
        assert_eq!(
            parsed.server.local_token.as_deref(),
            Some("legacy-token-123")
        );
        assert_eq!(
            parsed.server.startup_remote_bind_addr(None).expect("resolve"),
            Some("0.0.0.0:7421".parse().unwrap())
        );
    }

    #[test]
    fn explicit_remote_access_false_stays_zero_tcp_while_remembering_addr() {
        let config = ServerConnectionConfig {
            mode: ServerMode::Local,
            remote_access_enabled: Some(false),
            local_listen_addr: Some("0.0.0.0:7421".to_string()),
            local_token: Some("kept-token".to_string()),
            ..Default::default()
        };
        assert!(!config.is_remote_access_enabled());
        assert_eq!(config.local_listen_addr(), Some("0.0.0.0:7421"));
        assert_eq!(
            config.startup_remote_bind_addr(None).expect("resolve"),
            None
        );
    }

    #[test]
    fn cli_bind_override_forces_tcp_listener_startup() {
        let config = ServerConnectionConfig {
            mode: ServerMode::Local,
            remote_access_enabled: Some(false),
            local_listen_addr: None,
            ..Default::default()
        };

        let from_flag = resolve_bind_override_with(["--bind", "127.0.0.1:7499"], None, None);
        assert_eq!(from_flag.as_deref(), Some("127.0.0.1:7499"));
        assert_eq!(
            config
                .startup_remote_bind_addr(from_flag.as_deref())
                .expect("resolve"),
            Some("127.0.0.1:7499".parse().unwrap())
        );

        let from_eq = resolve_bind_override_with(["--bind=127.0.0.1:7498"], None, None);
        assert_eq!(from_eq.as_deref(), Some("127.0.0.1:7498"));

        let from_horsie_env =
            resolve_bind_override_with(Vec::<&str>::new(), Some("127.0.0.1:7497"), Some("127.0.0.1:7496"));
        assert_eq!(from_horsie_env.as_deref(), Some("127.0.0.1:7497"));

        let from_ti_env =
            resolve_bind_override_with(Vec::<&str>::new(), None, Some("127.0.0.1:7496"));
        assert_eq!(from_ti_env.as_deref(), Some("127.0.0.1:7496"));
    }

    #[tokio::test]
    async fn fixed_address_requires_the_persisted_token_across_restarts() {
        let dir = temp_dir("local-listen");
        let addr = free_loopback_addr();
        let mut settings = AppSettings::default();
        settings.server.local_listen_addr = Some(addr.clone());
        assert!(settings.server.is_remote_access_enabled());
        assert!(settings.server.ensure_local_token());
        let token = settings.server.local_token.clone().expect("token generated");
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        settings.save(&dir).expect("save settings");

        let handle = start_embedded(&settings.server, &dir).await.expect("start");
        let bind_addr = settings
            .server
            .startup_remote_bind_addr(None)
            .expect("resolve")
            .expect("addr");
        let bound = handle
            .start_remote_listener(bind_addr)
            .await
            .expect("start listener");
        assert_eq!(bound.to_string(), addr);
        let url = handle.remote_base_url().await.expect("url");
        assert!(health_ok(&url, Some(&token)).await);
        assert!(!health_ok(&url, Some("wrong-token")).await);
        assert!(!health_ok(&url, None).await);
        // In-process client always works regardless of remote listener state.
        assert!(handle.client().health().await.is_ok());
        assert!(handle.stop_remote_listener().await);
        assert!(handle.client().health().await.is_ok());
        handle.shutdown().await.expect("shutdown");

        // A restart reloads the same token and binds the same address.
        let mut reloaded = AppSettings::load(&dir).server;
        assert!(!reloaded.ensure_local_token());
        assert_eq!(reloaded.local_token.as_deref(), Some(token.as_str()));
        let handle = start_embedded(&reloaded, &dir).await.expect("restart");
        let bound = handle
            .start_remote_listener(bind_addr)
            .await
            .expect("restart listener");
        assert_eq!(bound.to_string(), addr);
        let url = handle.remote_base_url().await.expect("url");
        assert!(health_ok(&url, Some(&token)).await);
        handle.shutdown().await.expect("shutdown");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kanban_lane_sort_serde_and_labels() {
        let cases = [
            (KanbanLaneSort::Priority, "\"priority\"", "Priority (Manual)"),
            (KanbanLaneSort::UpdatedDesc, "\"updated_desc\"", "Recently Updated"),
            (KanbanLaneSort::CreatedDesc, "\"created_desc\"", "Newest First"),
            (KanbanLaneSort::CreatedAsc, "\"created_asc\"", "Oldest First"),
            (KanbanLaneSort::NumberDesc, "\"number_desc\"", "Issue # (High → Low)"),
            (KanbanLaneSort::NumberAsc, "\"number_asc\"", "Issue # (Low → High)"),
        ];
        assert_eq!(KanbanLaneSort::ALL.len(), cases.len());
        assert_eq!(KanbanLaneSort::default(), KanbanLaneSort::Priority);

        for (variant, expected_json, expected_label) in cases {
            let json = serde_json::to_string(&variant).expect("serialize");
            assert_eq!(json, expected_json);
            let parsed: KanbanLaneSort = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(parsed, variant);
            assert_eq!(variant.label(), expected_label);
            assert_eq!(variant.allows_manual_reorder(), variant == KanbanLaneSort::Priority);
        }
    }

    #[test]
    fn kanban_lane_sorts_backward_compat_and_round_trip() {
        // Legacy app-settings.json without `kanban_lane_sorts` deserializes cleanly
        // and defaults every lane to `Priority`.
        let legacy: AppSettings = serde_json::from_str(
            r#"{"theme":"dark","sidebar_collapsed":false}"#,
        )
        .expect("parse legacy settings");
        assert!(legacy.kanban_lane_sorts.is_empty());
        assert_eq!(
            resolve_kanban_lane_sort(&legacy.kanban_lane_sorts, "todo"),
            KanbanLaneSort::Priority
        );
        assert_eq!(
            resolve_kanban_lane_sort(&legacy.kanban_lane_sorts, "in_progress"),
            KanbanLaneSort::Priority
        );
        assert_eq!(
            resolve_kanban_lane_sort(&legacy.kanban_lane_sorts, "review"),
            KanbanLaneSort::Priority
        );
        assert_eq!(
            resolve_kanban_lane_sort(&legacy.kanban_lane_sorts, "done"),
            KanbanLaneSort::Priority
        );

        // Save and reload per-lane sorts independently per lane.
        let dir = temp_dir("kanban-lane-sorts");
        let mut settings = AppSettings::default();
        settings.set_kanban_lane_sort("todo", KanbanLaneSort::Priority);
        settings.set_kanban_lane_sort("in_progress", KanbanLaneSort::UpdatedDesc);
        settings.set_kanban_lane_sort("review", KanbanLaneSort::NumberDesc);
        settings.set_kanban_lane_sort("done", KanbanLaneSort::CreatedAsc);
        settings.save(&dir).expect("save settings");

        let loaded = AppSettings::load(&dir);
        assert_eq!(
            resolve_kanban_lane_sort(&loaded.kanban_lane_sorts, "todo"),
            KanbanLaneSort::Priority
        );
        assert_eq!(
            resolve_kanban_lane_sort(&loaded.kanban_lane_sorts, "in_progress"),
            KanbanLaneSort::UpdatedDesc
        );
        assert_eq!(
            resolve_kanban_lane_sort(&loaded.kanban_lane_sorts, "review"),
            KanbanLaneSort::NumberDesc
        );
        assert_eq!(
            resolve_kanban_lane_sort(&loaded.kanban_lane_sorts, "done"),
            KanbanLaneSort::CreatedAsc
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
