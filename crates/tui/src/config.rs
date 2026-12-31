use anyhow::{Context, Result};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const DEFAULT_SERVER_URL: &str = "http://127.0.0.1:7420";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FileConfig {
    pub server_url: Option<String>,
    pub token: Option<String>,
    pub socket_path: Option<PathBuf>,
    pub cf_access: Option<bool>,
    pub cf_access_token: Option<String>,
    pub cf_access_client_id: Option<String>,
    pub cf_access_client_secret: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TuiConfig {
    pub server_url: String,
    pub token: Option<String>,
    pub socket_path: PathBuf,
    pub cf_access: bool,
    pub cf_access_token: Option<String>,
    pub cf_access_client_id: Option<String>,
    pub cf_access_client_secret: Option<String>,
}

impl TuiConfig {
    pub fn default_config_path() -> PathBuf {
        let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
        let primary = base.join("horsie-tui").join("config.toml");
        if primary.exists() {
            return primary;
        }
        let legacy = base.join("ti-tui").join("config.toml");
        if legacy.exists() {
            return legacy;
        }
        primary
    }

    pub fn default_socket_path() -> PathBuf {
        if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR")
            && !runtime_dir.trim().is_empty()
        {
            return PathBuf::from(runtime_dir).join("horsie-tui.sock");
        }
        std::env::temp_dir().join("horsie-tui.sock")
    }

    pub fn load_file(path: &Path) -> FileConfig {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return FileConfig::default();
        };
        toml::from_str(&raw).unwrap_or_default()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn resolve(
        cli_url: Option<String>,
        cli_token: Option<String>,
        cli_socket: Option<PathBuf>,
        config_path: Option<PathBuf>,
        cli_cf_access_token: Option<String>,
        cli_cf_client_id: Option<String>,
        cli_cf_client_secret: Option<String>,
    ) -> Self {
        let path = config_path.unwrap_or_else(Self::default_config_path);
        let file = Self::load_file(&path);

        let server_url = cli_url
            .or_else(|| {
                std::env::var("HORSIE_SERVER_URL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                std::env::var("TI_SERVER_URL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or(file.server_url)
            .unwrap_or_else(|| DEFAULT_SERVER_URL.to_string());

        let token = cli_token
            .or_else(|| {
                std::env::var("HORSIE_SERVER_TOKEN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                std::env::var("TI_SERVER_TOKEN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or(file.token)
            .filter(|s| !s.trim().is_empty());

        let socket_path = cli_socket
            .or_else(|| {
                std::env::var("HORSIE_TUI_SOCKET")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from)
            })
            .or_else(|| {
                std::env::var("TI_TUI_SOCKET")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from)
            })
            .or(file.socket_path)
            .unwrap_or_else(Self::default_socket_path);

        let cf_access_token = cli_cf_access_token
            .or_else(|| {
                std::env::var("HORSIE_CF_ACCESS_TOKEN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                std::env::var("TI_CF_ACCESS_TOKEN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or(file.cf_access_token)
            .filter(|s| !s.trim().is_empty());

        let cf_access_client_id = cli_cf_client_id
            .or_else(|| {
                std::env::var("CF_ACCESS_CLIENT_ID")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or(file.cf_access_client_id)
            .filter(|s| !s.trim().is_empty());

        let cf_access_client_secret = cli_cf_client_secret
            .or_else(|| {
                std::env::var("CF_ACCESS_CLIENT_SECRET")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or(file.cf_access_client_secret)
            .filter(|s| !s.trim().is_empty());

        // Auto-enable Cloudflare Access lookup for HTTPS remotes unless explicitly disabled.
        let cf_access = file
            .cf_access
            .unwrap_or_else(|| server_url.starts_with("https://"));

        Self {
            server_url,
            token,
            socket_path,
            cf_access,
            cf_access_token,
            cf_access_client_id,
            cf_access_client_secret,
        }
    }

    /// Runs interactive `cloudflared access login <server_url>` to obtain/refresh a CF Access JWT.
    pub fn run_cloudflared_login(&self) -> Result<()> {
        let status = Command::new("cloudflared")
            .args(["access", "login", &self.server_url])
            .status()
            .context("failed to run `cloudflared access login` (is `cloudflared` installed?)")?;
        if !status.success() {
            anyhow::bail!("cloudflared access login exited with {status}");
        }
        Ok(())
    }

    /// Builds default HTTP headers for Cloudflare Access (service token or JWT `cf-access-token`).
    pub fn build_default_headers(&self) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();

        if let (Some(id), Some(secret)) = (
            self.cf_access_client_id.as_deref(),
            self.cf_access_client_secret.as_deref(),
        ) {
            headers.insert(
                HeaderName::from_static("cf-access-client-id"),
                HeaderValue::from_str(id).context("invalid CF-Access-Client-Id header")?,
            );
            headers.insert(
                HeaderName::from_static("cf-access-client-secret"),
                HeaderValue::from_str(secret).context("invalid CF-Access-Client-Secret header")?,
            );
            return Ok(headers);
        }

        let jwt = self.cf_access_token.clone().or_else(|| {
            if self.cf_access {
                fetch_cloudflared_access_token(&self.server_url)
            } else {
                None
            }
        });

        if let Some(jwt) = jwt {
            headers.insert(
                HeaderName::from_static("cf-access-token"),
                HeaderValue::from_str(jwt.trim()).context("invalid cf-access-token header")?,
            );
        }

        Ok(headers)
    }

    /// Builds a [`reqwest::Client`] with Cloudflare Access headers attached to all REST + SSE calls.
    pub fn build_http_client(&self) -> Result<reqwest::Client> {
        let headers = self.build_default_headers()?;
        let client = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .context("build reqwest client")?;
        Ok(client)
    }
}

fn fetch_cloudflared_access_token(server_url: &str) -> Option<String> {
    let output = Command::new("cloudflared")
        .args(["access", "token", &format!("-app={server_url}")])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!token.is_empty()).then_some(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_cf_access_jwt_header() {
        let cfg = TuiConfig {
            server_url: "https://ti.bloomstack.app".into(),
            token: None,
            socket_path: PathBuf::from("/tmp/ti.sock"),
            cf_access: true,
            cf_access_token: Some("jwt-abc-123".into()),
            cf_access_client_id: None,
            cf_access_client_secret: None,
        };
        let headers = cfg.build_default_headers().expect("headers");
        assert_eq!(
            headers.get("cf-access-token").and_then(|v| v.to_str().ok()),
            Some("jwt-abc-123")
        );
    }

    #[test]
    fn builds_cf_service_token_headers_with_precedence() {
        let cfg = TuiConfig {
            server_url: "https://ti.bloomstack.app".into(),
            token: None,
            socket_path: PathBuf::from("/tmp/ti.sock"),
            cf_access: true,
            cf_access_token: Some("ignored-jwt".into()),
            cf_access_client_id: Some("client-id".into()),
            cf_access_client_secret: Some("client-secret".into()),
        };
        let headers = cfg.build_default_headers().expect("headers");
        assert_eq!(
            headers
                .get("cf-access-client-id")
                .and_then(|v| v.to_str().ok()),
            Some("client-id")
        );
        assert_eq!(
            headers
                .get("cf-access-client-secret")
                .and_then(|v| v.to_str().ok()),
            Some("client-secret")
        );
        assert!(headers.get("cf-access-token").is_none());
    }
}
