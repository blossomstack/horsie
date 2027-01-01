//! Pure-Rust cross-platform desktop auto-updater backed by a Tauri-style `latest.json`
//! manifest hosted on GitHub Releases (`blossomstack/horsie`), with Ed25519 signature
//! verification and SHA-256 integrity checks.
//!
//! Security model:
//! - Release checks and downloads only talk to HTTPS URLs on trusted GitHub hosts
//!   (including every HTTP redirect hop).
//! - Primary check fetches `https://github.com/blossomstack/horsie/releases/latest/download/latest.json`
//!   with `ETag` / `If-None-Match` (no GitHub API rate limit!). If `latest.json` returns `404`
//!   (for older `v0.1.x` releases published before manifests existed), it falls back cleanly
//!   to `api.github.com/repos/blossomstack/horsie/releases/latest` for notification-only
//!   ("Download on GitHub").
//! - Downloaded archives are verified against both:
//!   1. The manifest's `sha256` hex digest (fail-closed if missing or mismatched).
//!   2. The manifest's base64 **Ed25519 signature** over the exact UTF-8 bytes of the
//!      lowercase 64-character hex SHA-256 digest (fail-closed if missing or invalid).
//! - On macOS, tarball entries are validated before extraction to reject path traversal (`..`),
//!   absolute paths, symlinks/hardlinks escaping `Horsie.app`, and special device files;
//!   extracted `Horsie.app` bundles must also pass `codesign --verify --deep --strict` and
//!   carry the expected Apple `TeamIdentifier` (defense-in-depth on top of Ed25519).
//! - Cross-platform self-update:
//!   - macOS: writable `*.app` bundle -> atomic `.app` swap + `open -n` relaunch + auto-rollback.
//!   - Linux: writable `APPIMAGE` file -> atomic `rename()` swap + relaunch + auto-rollback.
//!   - Windows: writable installed `horsie.exe` (not Cargo `target/`) -> detached PowerShell
//!     swap + relaunch + auto-rollback.
//!   - Non-writable / dev / package-manager installs fall back cleanly to "Download on GitHub".

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use flate2::read::GzDecoder;
use futures::StreamExt;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use url::Url;

pub const LATEST_MANIFEST_URL: &str =
    "https://github.com/blossomstack/horsie/releases/latest/download/latest.json";
pub const LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/blossomstack/horsie/releases/latest";
pub const RELEASES_PAGE_URL: &str = "https://github.com/blossomstack/horsie/releases/latest";

/// Base64-encoded raw 32-byte Ed25519 public key corresponding to GitHub secret
/// `HORSIE_UPDATE_SIGNING_KEY`.
pub const EMBEDDED_UPDATE_PUBKEY_B64: &str = "IQRSIf3t46ljpnXWpQtjyg78T9pknPgPiBcM9BWral0=";

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const BLOSSOMSTACK_TEAM_ID: &str = "DLXM46VAU2";

pub const TRUSTED_DOWNLOAD_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

pub const INITIAL_CHECK_DELAY_SECS: u64 = 10;
pub const CHECK_INTERVAL_SECS: u64 = 6 * 60 * 60;

/// Maximum allowed tar entry count (defense against tar bombs).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const MAX_TAR_ENTRIES: usize = 50_000;

/// Maximum allowed update download size (512 MiB).
pub const MAX_UPDATE_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;

/// Returns `false` during tests, headless smoke runs, or when explicitly disabled via env/flag.
pub fn should_run_background_checks() -> bool {
    if cfg!(test) {
        return false;
    }
    if env_truthy("HORSIE_NO_AUTO_UPDATE") || env_truthy("HORSIE_TEST_HOOKS") {
        return false;
    }
    if std::env::args().any(|arg| arg == "--smoke") {
        return false;
    }
    true
}

fn env_truthy(key: &str) -> bool {
    std::env::var(key)
        .ok()
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Returns the `latest.json` platform key for the current OS & architecture.
pub fn current_platform_key() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "darwin-aarch64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "darwin-x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "linux-aarch64"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x86_64"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "windows-aarch64"
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
    )))]
    {
        "unsupported"
    }
}

/// Strict `major.minor.patch` semantic version (stable releases only; prereleases are rejected).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl SemVer {
    /// Parses a stable `major.minor.patch` version (with optional leading `v`/`V`).
    /// Rejects prereleases (`-alpha`, `-rc.1`), build metadata (`+...`), and malformed strings.
    pub fn parse_stable(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let stripped = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        if stripped.is_empty() || stripped.contains('-') || stripped.contains('+') {
            return None;
        }
        let mut parts = stripped.split('.');
        let major_s = parts.next()?;
        let minor_s = parts.next()?;
        let patch_s = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        let parse_part = |s: &str| -> Option<u64> {
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse::<u64>().ok()
        };
        Some(Self {
            major: parse_part(major_s)?,
            minor: parse_part(minor_s)?,
            patch: parse_part(patch_s)?,
        })
    }
}

impl std::fmt::Display for SemVer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Returns `true` iff both versions are valid stable semvers and `candidate > current`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (SemVer::parse_stable(current), SemVer::parse_stable(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

/// Validates that `raw` is an `https://` URL on one of [`TRUSTED_DOWNLOAD_HOSTS`] with no userinfo.
pub fn validate_trusted_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw.trim()).with_context(|| format!("invalid URL: {raw}"))?;
    if url.scheme() != "https" {
        bail!("untrusted URL scheme '{}' (https required)", url.scheme());
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("URL must not contain embedded credentials");
    }
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("URL missing host"))?
        .to_ascii_lowercase();
    if !TRUSTED_DOWNLOAD_HOSTS.contains(&host.as_str()) {
        bail!("untrusted download host '{host}'");
    }
    Ok(url)
}

/// Tauri-style cross-platform update manifest (`latest.json`).
#[derive(Debug, Clone, Deserialize)]
pub struct UpdateManifest {
    pub version: String,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub pub_date: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub release_url: Option<String>,
    #[serde(default)]
    pub platforms: HashMap<String, PlatformAsset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PlatformAsset {
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub signature: String,
}

/// Minimal GitHub Releases API payload used as a 404 fallback for pre-manifest releases.
#[derive(Debug, Clone, Deserialize)]
pub struct GitHubRelease {
    pub tag_name: String,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// Normalized semver string without leading `v`, e.g. `"0.2.0"`.
    pub version: String,
    /// Release tag, e.g. `"v0.2.0"`.
    pub tag: String,
    /// Trusted HTTPS URL to the GitHub release page.
    pub html_url: String,
    /// Release notes markdown body (if any).
    pub release_notes: String,
    /// Asset filename inferred from the platform download URL.
    pub asset_name: Option<String>,
    /// Trusted HTTPS download URL for the current platform's asset.
    pub asset_url: Option<String>,
    /// Lowercase 64-char hex SHA-256 digest from `latest.json`.
    pub expected_sha256: Option<String>,
    /// Base64-encoded Ed25519 signature over `expected_sha256` UTF-8 bytes from `latest.json`.
    pub signature: Option<String>,
}

impl ReleaseInfo {
    /// Returns `true` when this release carries a complete signed platform asset
    /// (trusted URL + valid SHA-256 + non-empty Ed25519 signature).
    pub fn has_signed_asset(&self) -> bool {
        self.asset_url.is_some()
            && self.expected_sha256.is_some()
            && self
                .signature
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    UpToDate {
        etag: Option<String>,
    },
    NotModified,
    UpdateAvailable {
        release: ReleaseInfo,
        etag: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadPhase {
    Downloading { downloaded: u64, total: Option<u64> },
    Verifying,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelfInstallTarget {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    MacOsAppBundle(PathBuf),
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    LinuxAppImage(PathBuf),
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    WindowsExe(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    pub release: ReleaseInfo,
    pub staging_dir: PathBuf,
    /// Staged artifact ready for atomic swap (`.app` dir on macOS, `.AppImage` on Linux, `.exe` on Windows).
    pub staged_path: PathBuf,
}

fn normalize_sha256_hex(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

fn asset_filename_from_url(url: &Url) -> Option<String> {
    let seg = url.path_segments()?.next_back()?.trim();
    if seg.is_empty()
        || seg == "."
        || seg == ".."
        || seg.contains('/')
        || seg.contains('\\')
        || seg.contains('\0')
    {
        return None;
    }
    Some(seg.to_string())
}

/// Evaluates a parsed `latest.json` manifest against `current_version` for `platform_key`.
pub fn parse_manifest_check(
    current_version: &str,
    manifest: &UpdateManifest,
    platform_key: &str,
    etag: Option<String>,
) -> Result<CheckOutcome> {
    let Some(candidate_ver) = SemVer::parse_stable(&manifest.version) else {
        return Ok(CheckOutcome::UpToDate { etag });
    };
    let Some(current_ver) = SemVer::parse_stable(current_version) else {
        bail!("invalid current application version '{current_version}'");
    };
    if candidate_ver <= current_ver {
        return Ok(CheckOutcome::UpToDate { etag });
    }

    let tag = manifest
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("v{candidate_ver}"));

    let html_url = manifest
        .release_url
        .as_deref()
        .and_then(|u| validate_trusted_url(u).ok())
        .map(|u| u.to_string())
        .unwrap_or_else(|| RELEASES_PAGE_URL.to_string());

    let (asset_name, asset_url, expected_sha256, signature) =
        match manifest.platforms.get(platform_key) {
            Some(asset) => match validate_trusted_url(&asset.url) {
                Ok(url) => {
                    let filename = asset_filename_from_url(&url);
                    let sha = normalize_sha256_hex(&asset.sha256);
                    let sig = {
                        let s = asset.signature.trim();
                        (!s.is_empty()).then(|| s.to_string())
                    };
                    (filename, Some(url.to_string()), sha, sig)
                }
                Err(err) => {
                    tracing::warn!(
                        platform = platform_key,
                        error = %err,
                        "ignoring manifest platform asset with untrusted URL"
                    );
                    (None, None, None, None)
                }
            },
            None => (None, None, None, None),
        };

    Ok(CheckOutcome::UpdateAvailable {
        release: ReleaseInfo {
            version: candidate_ver.to_string(),
            tag,
            html_url,
            release_notes: manifest.notes.clone().unwrap_or_default(),
            asset_name,
            asset_url,
            expected_sha256,
            signature,
        },
        etag,
    })
}

/// Evaluates a fallback GitHub Releases API payload (notification-only, no self-install asset).
pub fn parse_github_fallback_check(
    current_version: &str,
    release: &GitHubRelease,
    etag: Option<String>,
) -> Result<CheckOutcome> {
    if release.draft || release.prerelease {
        return Ok(CheckOutcome::UpToDate { etag });
    }
    let Some(candidate_ver) = SemVer::parse_stable(&release.tag_name) else {
        return Ok(CheckOutcome::UpToDate { etag });
    };
    let Some(current_ver) = SemVer::parse_stable(current_version) else {
        bail!("invalid current application version '{current_version}'");
    };
    if candidate_ver <= current_ver {
        return Ok(CheckOutcome::UpToDate { etag });
    }

    let html_url = validate_trusted_url(&release.html_url)
        .map(|u| u.to_string())
        .unwrap_or_else(|_| RELEASES_PAGE_URL.to_string());

    Ok(CheckOutcome::UpdateAvailable {
        release: ReleaseInfo {
            version: candidate_ver.to_string(),
            tag: release.tag_name.clone(),
            html_url,
            release_notes: release.body.clone().unwrap_or_default(),
            asset_name: None,
            asset_url: None,
            expected_sha256: None,
            signature: None,
        },
        etag,
    })
}

fn build_trusted_http_client(timeout: Duration) -> Result<reqwest::Client> {
    let user_agent = format!("horsie-app/{}", current_version());
    let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many redirects");
        }
        match validate_trusted_url(attempt.url().as_str()) {
            Ok(_) => attempt.follow(),
            Err(err) => attempt.error(format!("blocked redirect to untrusted URL: {err}")),
        }
    });
    reqwest::Client::builder()
        .user_agent(user_agent)
        .timeout(timeout)
        .redirect(redirect_policy)
        .build()
        .context("failed to build HTTP client for updater")
}

/// Checks for a newer stable release using `latest.json` (with `If-None-Match` ETag caching),
/// falling back to the GitHub Releases API (notification-only) if `latest.json` returns 404.
pub async fn check_for_update(etag: Option<&str>) -> Result<CheckOutcome> {
    let client = build_trusted_http_client(Duration::from_secs(20))?;
    check_for_update_with_urls(
        &client,
        LATEST_MANIFEST_URL,
        LATEST_RELEASE_API_URL,
        current_version(),
        current_platform_key(),
        etag,
    )
    .await
}

async fn check_for_update_with_urls(
    client: &reqwest::Client,
    manifest_url: &str,
    fallback_api_url: &str,
    current_ver: &str,
    platform_key: &str,
    etag: Option<&str>,
) -> Result<CheckOutcome> {
    let mut req = client
        .get(manifest_url)
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(tag) = etag.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header(reqwest::header::IF_NONE_MATCH, tag);
    }

    let resp = req
        .send()
        .await
        .context("failed to fetch update manifest")?;
    let status = resp.status();

    if status == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(CheckOutcome::NotModified);
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        tracing::debug!(
            "latest.json returned 404; falling back to GitHub Releases API (notification-only)"
        );
        return check_github_api_fallback(client, fallback_api_url, current_ver, etag).await;
    }
    if !status.is_success() {
        bail!("update manifest returned HTTP {}", status.as_u16());
    }

    let next_etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let manifest: UpdateManifest = resp
        .json()
        .await
        .context("failed to parse latest.json manifest")?;
    parse_manifest_check(current_ver, &manifest, platform_key, next_etag)
}

async fn check_github_api_fallback(
    client: &reqwest::Client,
    api_url: &str,
    current_ver: &str,
    etag: Option<&str>,
) -> Result<CheckOutcome> {
    let mut req = client
        .get(api_url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json");
    if let Some(tag) = etag.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header(reqwest::header::IF_NONE_MATCH, tag);
    }

    let resp = req
        .send()
        .await
        .context("failed to reach GitHub Releases")?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(CheckOutcome::NotModified);
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(CheckOutcome::UpToDate { etag: None });
    }
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        bail!(
            "GitHub API rate limit reached (HTTP {}); please try again later",
            status.as_u16()
        );
    }
    if !status.is_success() {
        bail!("GitHub Releases returned HTTP {}", status.as_u16());
    }

    let next_etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let release: GitHubRelease = resp
        .json()
        .await
        .context("failed to parse GitHub release JSON")?;
    parse_github_fallback_check(current_ver, &release, next_etag)
}

/// Computes the lowercase hex SHA-256 digest of a file on disk.
pub fn compute_file_sha256(path: &Path) -> Result<String> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Verifies that `file_path`'s SHA-256 matches `expected_sha256_hex` (fail-closed)
/// and returns the verified lowercase 64-char hex digest.
pub fn verify_file_sha256(file_path: &Path, expected_sha256_hex: &str) -> Result<String> {
    let expected = normalize_sha256_hex(expected_sha256_hex)
        .ok_or_else(|| anyhow!("manifest SHA-256 checksum is missing or malformed"))?;
    let actual = compute_file_sha256(file_path)?;
    if actual != expected {
        bail!("SHA-256 mismatch: expected {expected}, got {actual}");
    }
    Ok(actual)
}

/// Returns the active base64 Ed25519 public key (honors `HORSIE_UPDATE_PUBKEY` env override
/// for testing, otherwise uses [`EMBEDDED_UPDATE_PUBKEY_B64`]).
pub fn active_update_pubkey_b64() -> String {
    std::env::var("HORSIE_UPDATE_PUBKEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| EMBEDDED_UPDATE_PUBKEY_B64.to_string())
}

/// Verifies a base64-encoded Ed25519 signature over the exact UTF-8 bytes of a lowercase
/// 64-character hex SHA-256 digest. Fails closed if the public key or signature is missing,
/// malformed, wrong length, or cryptographically invalid.
pub fn verify_ed25519_signature(
    sha256_hex: &str,
    signature_b64: &str,
    pubkey_b64: &str,
) -> Result<()> {
    let canonical_sha = normalize_sha256_hex(sha256_hex)
        .ok_or_else(|| anyhow!("cannot verify signature for malformed SHA-256 digest"))?;
    let sig_trimmed = signature_b64.trim();
    if sig_trimmed.is_empty() {
        bail!("update signature is missing");
    }
    let pubkey_bytes = base64::engine::general_purpose::STANDARD
        .decode(pubkey_b64.trim())
        .context("invalid base64 in update public key")?;
    if pubkey_bytes.len() != 32 {
        bail!(
            "invalid Ed25519 public key length {} (expected 32 bytes)",
            pubkey_bytes.len()
        );
    }
    let sig_bytes = base64::engine::general_purpose::STANDARD
        .decode(sig_trimmed)
        .context("invalid base64 in update signature")?;
    if sig_bytes.len() != 64 {
        bail!(
            "invalid Ed25519 signature length {} (expected 64 bytes)",
            sig_bytes.len()
        );
    }

    let verifier = UnparsedPublicKey::new(&ED25519, &pubkey_bytes);
    verifier
        .verify(canonical_sha.as_bytes(), &sig_bytes)
        .map_err(|_| anyhow!("Ed25519 signature verification failed"))
}

/// Validates every entry inside a `.tar.gz` archive before extraction:
/// - Rejects path traversal (`..`), absolute paths, NULs, backslashes, and entries outside `Horsie.app`.
/// - Rejects symlinks and hardlinks whose targets are absolute or escape `Horsie.app`.
/// - Rejects special device files / FIFOs / unknown tar entry types.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn validate_tar_gz_for_app(archive_path: &Path) -> Result<()> {
    let file = std::fs::File::open(archive_path)
        .with_context(|| format!("failed to open archive {}", archive_path.display()))?;
    let mut decoder = GzDecoder::new(file);
    validate_tar_stream_for_app(&mut decoder)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn validate_tar_stream_for_app<R: Read>(reader: &mut R) -> Result<()> {
    let mut header = [0u8; 512];
    let mut zero_blocks = 0u8;
    let mut entry_count = 0usize;
    let mut saw_app_entry = false;

    let mut pax_next_path: Option<String> = None;
    let mut pax_next_linkpath: Option<String> = None;
    let mut gnu_next_path: Option<String> = None;
    let mut gnu_next_linkpath: Option<String> = None;

    loop {
        if !read_exact_or_eof(reader, &mut header)? {
            break;
        }
        if header.iter().all(|&b| b == 0) {
            zero_blocks += 1;
            if zero_blocks >= 2 {
                break;
            }
            continue;
        }
        zero_blocks = 0;

        entry_count += 1;
        if entry_count > MAX_TAR_ENTRIES {
            bail!("tar archive exceeds maximum allowed entry count ({MAX_TAR_ENTRIES})");
        }

        let size = parse_tar_size(&header[124..136])?;
        let typeflag = header[156];
        let padded_size = size
            .checked_add(511)
            .ok_or_else(|| anyhow!("tar entry size overflow"))?
            & !511u64;

        match typeflag {
            b'x' => {
                let data = read_bounded_bytes(reader, size, 1024 * 1024)?;
                skip_bytes(reader, padded_size - size)?;
                parse_pax_records(&data, &mut pax_next_path, &mut pax_next_linkpath)?;
                continue;
            }
            b'g' => {
                let data = read_bounded_bytes(reader, size, 1024 * 1024)?;
                skip_bytes(reader, padded_size - size)?;
                let mut global_path = None;
                let mut global_linkpath = None;
                parse_pax_records(&data, &mut global_path, &mut global_linkpath)?;
                if global_path.is_some() || global_linkpath.is_some() {
                    bail!("disallowed PAX global header setting path or linkpath");
                }
                continue;
            }
            b'L' => {
                let data = read_bounded_bytes(reader, size, 64 * 1024)?;
                skip_bytes(reader, padded_size - size)?;
                gnu_next_path = Some(decode_cstr(&data));
                continue;
            }
            b'K' => {
                let data = read_bounded_bytes(reader, size, 64 * 1024)?;
                skip_bytes(reader, padded_size - size)?;
                gnu_next_linkpath = Some(decode_cstr(&data));
                continue;
            }
            _ => {}
        }

        let entry_path = pax_next_path
            .take()
            .or_else(|| gnu_next_path.take())
            .unwrap_or_else(|| parse_ustar_path(&header));
        let link_target = pax_next_linkpath
            .take()
            .or_else(|| gnu_next_linkpath.take())
            .unwrap_or_else(|| decode_cstr(&header[157..257]));

        match typeflag {
            b'0' | 0 | b'5' | b'1' | b'2' => {
                let normalized = validate_app_relative_path(&entry_path)?;
                if normalized.len() >= 2 && normalized[0] == "Horsie.app" {
                    saw_app_entry = true;
                }
                if typeflag == b'2' {
                    validate_link_stays_in_app(&normalized, &link_target, true)?;
                } else if typeflag == b'1' {
                    validate_link_stays_in_app(&normalized, &link_target, false)?;
                }
            }
            other => {
                bail!("disallowed tar entry type 0x{other:02x} for '{entry_path}'");
            }
        }

        skip_bytes(reader, padded_size)?;
    }

    if !saw_app_entry {
        bail!("archive does not contain a Horsie.app bundle");
    }
    Ok(())
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = reader.read(&mut buf[filled..])?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            bail!("unexpected EOF inside tar header");
        }
        filled += n;
    }
    Ok(true)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn read_bounded_bytes<R: Read>(reader: &mut R, size: u64, limit: usize) -> Result<Vec<u8>> {
    if size > limit as u64 {
        bail!("tar metadata entry too large ({size} bytes)");
    }
    let mut buf = vec![0u8; size as usize];
    reader.read_exact(&mut buf)?;
    Ok(buf)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn skip_bytes<R: Read>(reader: &mut R, mut remaining: u64) -> Result<()> {
    let mut sink = [0u8; 8192];
    while remaining > 0 {
        let to_read = remaining.min(sink.len() as u64) as usize;
        let n = reader.read(&mut sink[..to_read])?;
        if n == 0 {
            bail!("unexpected EOF while skipping tar entry data");
        }
        remaining -= n as u64;
    }
    Ok(())
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_tar_size(field: &[u8]) -> Result<u64> {
    if field.first().copied().unwrap_or(0) & 0x80 != 0 {
        let mut val: u64 = (field[0] & 0x7f) as u64;
        for &b in &field[1..] {
            val = val
                .checked_shl(8)
                .ok_or_else(|| anyhow!("tar base-256 size overflow"))?
                | (b as u64);
        }
        return Ok(val);
    }
    let s = decode_cstr(field);
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(trimmed, 8).with_context(|| format!("invalid octal tar size '{trimmed}'"))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn decode_cstr(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_ustar_path(header: &[u8; 512]) -> String {
    let name = decode_cstr(&header[0..100]);
    let prefix = decode_cstr(&header[345..500]);
    if prefix.is_empty() {
        name
    } else {
        format!("{prefix}/{name}")
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_pax_records(
    data: &[u8],
    path_out: &mut Option<String>,
    linkpath_out: &mut Option<String>,
) -> Result<()> {
    let mut rest = data;
    while !rest.is_empty() {
        let Some(space_idx) = rest.iter().position(|&b| b == b' ') else {
            bail!("malformed PAX record: missing length delimiter");
        };
        let len_str = std::str::from_utf8(&rest[..space_idx])
            .map_err(|_| anyhow!("malformed PAX record: non-UTF-8 length"))?;
        let len: usize = len_str
            .parse()
            .map_err(|_| anyhow!("malformed PAX record: invalid length '{len_str}'"))?;
        if len <= space_idx + 1 || len > rest.len() {
            bail!("malformed PAX record: out-of-bounds length {len}");
        }
        let mut record = &rest[space_idx + 1..len];
        if let Some(stripped) = record.strip_suffix(b"\n") {
            record = stripped;
        }
        if let Some(eq_idx) = record.iter().position(|&b| b == b'=') {
            let key = &record[..eq_idx];
            let val = &record[eq_idx + 1..];
            match key {
                b"path" => {
                    let s = std::str::from_utf8(val)
                        .map_err(|_| anyhow!("PAX path record is not valid UTF-8"))?;
                    *path_out = Some(s.to_string());
                }
                b"linkpath" => {
                    let s = std::str::from_utf8(val)
                        .map_err(|_| anyhow!("PAX linkpath record is not valid UTF-8"))?;
                    *linkpath_out = Some(s.to_string());
                }
                _ => {}
            }
        }
        rest = &rest[len..];
    }
    Ok(())
}

/// Validates that `raw_path` is a safe relative path rooted at `Horsie.app`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn validate_app_relative_path(raw_path: &str) -> Result<Vec<String>> {
    if raw_path.is_empty() || raw_path.contains('\0') || raw_path.contains('\\') {
        bail!("invalid tar entry path '{raw_path}'");
    }
    if raw_path.starts_with('/') {
        bail!("tar archive contains absolute path '{raw_path}'");
    }
    let mut parts = Vec::new();
    for seg in raw_path.split('/') {
        match seg {
            "" | "." => continue,
            ".." => bail!("tar archive contains path traversal '{raw_path}'"),
            other => {
                if other.contains(':') {
                    bail!("tar archive contains disallowed drive/colon segment '{raw_path}'");
                }
                parts.push(other.to_string());
            }
        }
    }
    if parts.first().map(String::as_str) != Some("Horsie.app") {
        bail!("tar archive entry '{raw_path}' is outside Horsie.app");
    }
    Ok(parts)
}

/// Validates that a symlink (relative to entry's parent) or hardlink (relative to archive root)
/// never escapes `Horsie.app`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn validate_link_stays_in_app(
    entry_parts: &[String],
    link_target: &str,
    is_symlink: bool,
) -> Result<()> {
    if link_target.is_empty() || link_target.contains('\0') || link_target.contains('\\') {
        bail!("invalid tar link target '{link_target}'");
    }
    if link_target.starts_with('/') {
        bail!("tar archive contains absolute link target '{link_target}'");
    }
    let mut resolved: Vec<String> = if is_symlink {
        entry_parts[..entry_parts.len().saturating_sub(1)].to_vec()
    } else {
        Vec::new()
    };
    for seg in link_target.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                if resolved.len() <= 1 {
                    bail!(
                        "tar archive link '{}' -> '{}' escapes Horsie.app",
                        entry_parts.join("/"),
                        link_target
                    );
                }
                resolved.pop();
            }
            other => resolved.push(other.to_string()),
        }
    }
    if resolved.first().map(String::as_str) != Some("Horsie.app") {
        bail!(
            "tar archive link '{}' -> '{}' escapes Horsie.app",
            entry_parts.join("/"),
            link_target
        );
    }
    Ok(())
}

/// Parses `TeamIdentifier=<value>` from `codesign -dvv` stderr output.
/// Returns `None` if missing, empty, `"not set"`, or containing invalid characters.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn parse_codesign_team_identifier(stderr_output: &str) -> Option<String> {
    for line in stderr_output.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("TeamIdentifier=") {
            let team = val.trim();
            if team.is_empty() || team.eq_ignore_ascii_case("not set") {
                return None;
            }
            if team.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return Some(team.to_string());
            }
            return None;
        }
    }
    None
}

fn dir_is_writable(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let probe = dir.join(format!(
        ".horsie-update-write-probe-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn path_looks_like_cargo_target(path: &Path) -> bool {
    let comps: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    comps.windows(2).any(|w| {
        w[0] == "target" && matches!(w[1].as_str(), "debug" | "release" | "deps")
    })
}

/// Detects a macOS `.app` bundle root from an executable path of the form
/// `.../SomeName.app/Contents/MacOS/<binary>`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn detect_macos_app_bundle_from_exe(exe_path: &Path) -> Option<PathBuf> {
    let macos_dir = exe_path.parent()?;
    if macos_dir.file_name().and_then(|s| s.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|s| s.to_str()) != Some("Contents") {
        return None;
    }
    let bundle_dir = contents_dir.parent()?;
    let ext = bundle_dir.extension().and_then(|s| s.to_str())?;
    if !ext.eq_ignore_ascii_case("app") {
        return None;
    }
    Some(bundle_dir.to_path_buf())
}

/// Returns `true` if `bundle_path` is a real, writable `.app` bundle directory
/// (not App Translocation, not a read-only DMG / volume).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn can_self_install_macos_bundle(bundle_path: &Path) -> bool {
    if !bundle_path.is_dir() {
        return false;
    }
    if bundle_path
        .components()
        .any(|c| matches!(c, Component::Normal(s) if s == "AppTranslocation"))
    {
        return false;
    }
    bundle_path.parent().is_some_and(dir_is_writable)
}

/// Detects a writable Linux AppImage from the `APPIMAGE` environment variable.
/// Non-AppImage installs (`.deb`, `/usr/bin/horsie`, Cargo `target/`) return `None`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn detect_linux_appimage_from_value(appimage_env: Option<&str>) -> Option<PathBuf> {
    let raw = appimage_env?.trim();
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    if !path.is_file() || path_looks_like_cargo_target(&path) {
        return None;
    }
    if !path.parent().is_some_and(dir_is_writable) {
        return None;
    }
    Some(path)
}

/// Detects a writable installed Windows `.exe` (rejects Cargo `target/` dev builds
/// and read-only locations).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn detect_windows_install_exe(exe_path: &Path) -> Option<PathBuf> {
    let ext = exe_path.extension().and_then(|s| s.to_str())?;
    if !ext.eq_ignore_ascii_case("exe") {
        return None;
    }
    if !exe_path.is_file() || path_looks_like_cargo_target(exe_path) {
        return None;
    }
    if !exe_path.parent().is_some_and(dir_is_writable) {
        return None;
    }
    Some(exe_path.to_path_buf())
}

/// Returns the writable self-install target for the currently running app, if in-place
/// self-update is supported on this platform and launch location.
pub fn current_self_install_target() -> Option<SelfInstallTarget> {
    #[cfg(target_os = "macos")]
    {
        let exe = std::env::current_exe().ok()?;
        let bundle = detect_macos_app_bundle_from_exe(&exe)?;
        can_self_install_macos_bundle(&bundle).then_some(SelfInstallTarget::MacOsAppBundle(bundle))
    }
    #[cfg(target_os = "linux")]
    {
        let env_val = std::env::var("APPIMAGE").ok();
        detect_linux_appimage_from_value(env_val.as_deref())
            .map(SelfInstallTarget::LinuxAppImage)
    }
    #[cfg(target_os = "windows")]
    {
        let exe = std::env::current_exe().ok()?;
        detect_windows_install_exe(&exe).map(SelfInstallTarget::WindowsExe)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

/// Safely single-quotes a string for POSIX `/bin/sh`.
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
pub fn shell_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Safely single-quotes a string for PowerShell (doubles internal single quotes).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn powershell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Builds a POSIX `/bin/sh` script for macOS `.app` bundle atomic swap + relaunch + rollback.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn build_macos_swap_script(
    pid: u32,
    target_app: &Path,
    staged_app: &Path,
    staging_dir: &Path,
    log_path: &Path,
    relaunch_cmd: &str,
) -> String {
    let backup_app = PathBuf::from(format!("{}.prev", target_app.display()));
    let target_q = shell_single_quote(&target_app.to_string_lossy());
    let staged_q = shell_single_quote(&staged_app.to_string_lossy());
    let backup_q = shell_single_quote(&backup_app.to_string_lossy());
    let staging_dir_q = shell_single_quote(&staging_dir.to_string_lossy());
    let log_q = shell_single_quote(&log_path.to_string_lossy());

    format!(
        r#"#!/bin/sh
set -u
PID={pid}
TARGET={target_q}
STAGED={staged_q}
BACKUP={backup_q}
STAGING_DIR={staging_dir_q}
LOG={log_q}

exec >>"$LOG" 2>&1
echo "[$(date -u '+%Y-%m-%dT%H:%M:%SZ')] horsie-updater: waiting for pid $PID to exit"

i=0
while kill -0 "$PID" 2>/dev/null; do
  i=$((i + 1))
  if [ "$i" -ge 300 ]; then
    echo "horsie-updater: timed out waiting for pid $PID; aborting"
    exit 1
  fi
  sleep 0.2
done

if [ ! -d "$STAGED" ]; then
  echo "horsie-updater: staged app missing at $STAGED; aborting"
  exit 1
fi

rm -rf "$BACKUP"

rollback() {{
  echo "horsie-updater: rolling back to previous bundle"
  rm -rf "$TARGET"
  if [ -d "$BACKUP" ]; then
    mv "$BACKUP" "$TARGET" || echo "horsie-updater: CRITICAL rollback failed"
  fi
}}

if ! mv "$TARGET" "$BACKUP"; then
  echo "horsie-updater: failed to move current app to backup; aborting"
  exit 1
fi

if ! mv "$STAGED" "$TARGET"; then
  echo "horsie-updater: failed to move staged app into place"
  rollback
  exit 1
fi

if ! {relaunch_cmd}; then
  echo "horsie-updater: failed to relaunch updated app"
  rollback
  exit 1
fi

echo "horsie-updater: update succeeded; cleaning up backup and staging dir"
rm -rf "$BACKUP" "$STAGING_DIR"
exit 0
"#
    )
}

/// Builds a POSIX `/bin/sh` script for Linux AppImage atomic swap + relaunch + rollback.
///
/// When `relaunch_cmd_override` is `None`, launches the swapped AppImage in the background
/// with `nohup` and verifies the spawned process is alive; tests may pass `Some("true")` /
/// `Some("false")` to exercise success and rollback paths deterministically.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn build_linux_appimage_swap_script(
    pid: u32,
    target_appimage: &Path,
    staged_appimage: &Path,
    staging_dir: &Path,
    log_path: &Path,
    relaunch_cmd_override: Option<&str>,
) -> String {
    let backup = PathBuf::from(format!("{}.prev", target_appimage.display()));
    let target_q = shell_single_quote(&target_appimage.to_string_lossy());
    let staged_q = shell_single_quote(&staged_appimage.to_string_lossy());
    let backup_q = shell_single_quote(&backup.to_string_lossy());
    let staging_dir_q = shell_single_quote(&staging_dir.to_string_lossy());
    let log_q = shell_single_quote(&log_path.to_string_lossy());

    let relaunch_block = match relaunch_cmd_override {
        Some(cmd) => format!(
            r#"if ! {cmd}; then
  echo "horsie-updater: failed to relaunch updated AppImage"
  rollback
  exit 1
fi"#
        ),
        None => r#"nohup "$TARGET" >/dev/null 2>&1 &
CHILD_PID=$!
sleep 0.2
if ! kill -0 "$CHILD_PID" 2>/dev/null; then
  echo "horsie-updater: failed to relaunch updated AppImage"
  rollback
  exit 1
fi"#
        .to_string(),
    };

    format!(
        r#"#!/bin/sh
set -u
PID={pid}
TARGET={target_q}
STAGED={staged_q}
BACKUP={backup_q}
STAGING_DIR={staging_dir_q}
LOG={log_q}

exec >>"$LOG" 2>&1
echo "[$(date -u '+%Y-%m-%dT%H:%M:%SZ')] horsie-updater: waiting for pid $PID to exit"

i=0
while kill -0 "$PID" 2>/dev/null; do
  i=$((i + 1))
  if [ "$i" -ge 300 ]; then
    echo "horsie-updater: timed out waiting for pid $PID; aborting"
    exit 1
  fi
  sleep 0.2
done

if [ ! -f "$STAGED" ]; then
  echo "horsie-updater: staged AppImage missing at $STAGED; aborting"
  exit 1
fi

rm -f "$BACKUP"

rollback() {{
  echo "horsie-updater: rolling back to previous AppImage"
  rm -f "$TARGET"
  if [ -f "$BACKUP" ]; then
    mv "$BACKUP" "$TARGET" || echo "horsie-updater: CRITICAL rollback failed"
  fi
}}

if ! mv "$TARGET" "$BACKUP"; then
  echo "horsie-updater: failed to move current AppImage to backup; aborting"
  exit 1
fi

if ! mv "$STAGED" "$TARGET"; then
  echo "horsie-updater: failed to move staged AppImage into place"
  rollback
  exit 1
fi

chmod 0755 "$TARGET" || true

{relaunch_block}

echo "horsie-updater: update succeeded; cleaning up backup and staging dir"
rm -f "$BACKUP"
rm -rf "$STAGING_DIR"
exit 0
"#
    )
}

/// Builds a PowerShell script for Windows `.exe` atomic swap + relaunch + rollback.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn build_windows_exe_swap_script(
    pid: u32,
    target_exe: &Path,
    staged_exe: &Path,
    staging_dir: &Path,
    log_path: &Path,
) -> String {
    let backup = PathBuf::from(format!("{}.prev", target_exe.display()));
    let target_q = powershell_single_quote(&target_exe.to_string_lossy());
    let staged_q = powershell_single_quote(&staged_exe.to_string_lossy());
    let backup_q = powershell_single_quote(&backup.to_string_lossy());
    let staging_dir_q = powershell_single_quote(&staging_dir.to_string_lossy());
    let log_q = powershell_single_quote(&log_path.to_string_lossy());

    format!(
        r#"$ErrorActionPreference = 'Stop'
$TargetPid = {pid}
$Target = {target_q}
$Staged = {staged_q}
$Backup = {backup_q}
$StagingDir = {staging_dir_q}
$Log = {log_q}

function Write-Log($msg) {{
  Add-Content -LiteralPath $Log -Value ("[" + (Get-Date).ToUniversalTime().ToString("s") + "Z] horsie-updater: " + $msg)
}}

Write-Log "waiting for pid $TargetPid to exit"
$proc = Get-Process -Id $TargetPid -ErrorAction SilentlyContinue
if ($null -ne $proc) {{
  try {{
    Wait-Process -Id $TargetPid -Timeout 60 -ErrorAction Stop
  }} catch {{
    Write-Log "timed out waiting for pid $TargetPid to exit; aborting"
    exit 1
  }}
}}

if (-not (Test-Path -LiteralPath $Staged -PathType Leaf)) {{
  Write-Log "staged binary missing at $Staged; aborting"
  exit 1
}}

if (Test-Path -LiteralPath $Backup) {{
  Remove-Item -LiteralPath $Backup -Force -ErrorAction SilentlyContinue
}}

function Invoke-Rollback {{
  Write-Log "rolling back to previous executable"
  if (Test-Path -LiteralPath $Target) {{
    Remove-Item -LiteralPath $Target -Force -ErrorAction SilentlyContinue
  }}
  if (Test-Path -LiteralPath $Backup) {{
    Move-Item -LiteralPath $Backup -Destination $Target -Force
  }}
}}

try {{
  Move-Item -LiteralPath $Target -Destination $Backup -Force
  Move-Item -LiteralPath $Staged -Destination $Target -Force
  Start-Process -FilePath $Target | Out-Null
}} catch {{
  Write-Log ("swap/relaunch failed: " + $_.Exception.Message)
  Invoke-Rollback
  exit 1
}}

Write-Log "update succeeded; cleaning up backup and staging dir"
Remove-Item -LiteralPath $Backup -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $StagingDir -Recurse -Force -ErrorAction SilentlyContinue
exit 0
"#
    )
}

#[cfg(unix)]
fn set_private_dir_permissions(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("failed to chmod 0700 {}", dir.display()))
}

#[cfg(not(unix))]
fn set_private_dir_permissions(_dir: &Path) -> Result<()> {
    Ok(())
}

#[cfg(target_os = "macos")]
fn expected_team_id_for_current_app() -> String {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bundle) = detect_macos_app_bundle_from_exe(&exe) {
            if let Ok(out) = std::process::Command::new("/usr/bin/codesign")
                .args(["-dvv"])
                .arg(&bundle)
                .output()
            {
                let stderr = String::from_utf8_lossy(&out.stderr);
                if let Some(team_id) = parse_codesign_team_identifier(&stderr) {
                    return team_id;
                }
            }
        }
    }
    BLOSSOMSTACK_TEAM_ID.to_string()
}

#[cfg(target_os = "macos")]
pub fn verify_macos_app_signature(app_path: &Path, expected_team_id: &str) -> Result<()> {
    let verify = std::process::Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(app_path)
        .output()
        .context("failed to execute codesign --verify")?;
    if !verify.status.success() {
        let stderr = String::from_utf8_lossy(&verify.stderr);
        bail!("code signature verification failed: {}", stderr.trim());
    }

    let info = std::process::Command::new("/usr/bin/codesign")
        .args(["-dvv"])
        .arg(app_path)
        .output()
        .context("failed to execute codesign -dvv")?;
    if !info.status.success() {
        let stderr = String::from_utf8_lossy(&info.stderr);
        bail!("failed to inspect code signature: {}", stderr.trim());
    }
    let stderr = String::from_utf8_lossy(&info.stderr);
    let actual_team_id = parse_codesign_team_identifier(&stderr).ok_or_else(|| {
        anyhow!(
            "downloaded app is not signed with a valid Apple TeamIdentifier (ad-hoc or unsigned)"
        )
    })?;
    if actual_team_id != expected_team_id {
        bail!(
            "downloaded app TeamIdentifier '{actual_team_id}' does not match expected '{expected_team_id}'"
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn verify_extracted_symlinks_stay_inside(app_root: &Path) -> Result<()> {
    let canonical_root = std::fs::canonicalize(app_root)
        .with_context(|| format!("failed to canonicalize {}", app_root.display()))?;
    let mut stack = vec![app_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&path)?;
                if target.is_absolute() {
                    bail!(
                        "extracted bundle contains absolute symlink {} -> {}",
                        path.display(),
                        target.display()
                    );
                }
                let resolved_parent = path
                    .parent()
                    .and_then(|p| std::fs::canonicalize(p).ok())
                    .ok_or_else(|| anyhow!("failed to resolve symlink parent {}", path.display()))?;
                let mut joined = resolved_parent;
                for comp in target.components() {
                    match comp {
                        Component::CurDir => {}
                        Component::Normal(s) => joined.push(s),
                        Component::ParentDir => {
                            joined.pop();
                        }
                        Component::RootDir | Component::Prefix(_) => {
                            bail!("symlink {} escapes bundle", path.display());
                        }
                    }
                    if !joined.starts_with(&canonical_root) {
                        bail!(
                            "extracted symlink {} -> {} escapes Horsie.app",
                            path.display(),
                            target.display()
                        );
                    }
                }
            } else if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn extract_tar_gz_safely(archive_path: &Path, extract_dir: &Path) -> Result<PathBuf> {
    validate_tar_gz_for_app(archive_path)?;
    if extract_dir.exists() {
        std::fs::remove_dir_all(extract_dir)?;
    }
    std::fs::create_dir_all(extract_dir)?;
    set_private_dir_permissions(extract_dir)?;

    let out = std::process::Command::new("/usr/bin/tar")
        .args(["-xzf"])
        .arg(archive_path)
        .args(["-C"])
        .arg(extract_dir)
        .output()
        .context("failed to execute /usr/bin/tar")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("failed to extract update archive: {}", stderr.trim());
    }

    let app_path = extract_dir.join("Horsie.app");
    let meta = std::fs::symlink_metadata(&app_path)
        .context("extracted archive did not produce Horsie.app")?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        bail!("extracted Horsie.app is not a regular directory");
    }
    verify_extracted_symlinks_stay_inside(&app_path)?;
    Ok(app_path)
}

/// Downloads, SHA-256 verifies, Ed25519 signature verifies, and stages an update artifact
/// for the current platform (macOS `.app`, Linux AppImage, Windows `.exe`).
pub async fn download_and_stage_update<F>(
    data_dir: &Path,
    release: &ReleaseInfo,
    on_phase: F,
) -> Result<StagedUpdate>
where
    F: Fn(DownloadPhase) + Send + Sync + 'static,
{
    let parsed_ver = SemVer::parse_stable(&release.tag)
        .ok_or_else(|| anyhow!("refusing to stage non-semver release tag '{}'", release.tag))?;
    let safe_tag = format!("v{parsed_ver}");

    let asset_name = release
        .asset_name
        .as_deref()
        .ok_or_else(|| anyhow!("release {} has no download asset for this platform", release.tag))?;
    let asset_url = release
        .asset_url
        .as_deref()
        .ok_or_else(|| anyhow!("release {} has no trusted download URL", release.tag))?;
    let expected_sha256 = release
        .expected_sha256
        .as_deref()
        .ok_or_else(|| anyhow!("release {} is missing SHA-256 checksum", release.tag))?
        .to_string();
    let signature_b64 = release
        .signature
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("release {} is missing Ed25519 signature", release.tag))?
        .to_string();

    validate_trusted_url(asset_url)?;
    // Fail fast if the manifest signature itself is invalid before downloading the full binary.
    let pubkey_b64 = active_update_pubkey_b64();
    verify_ed25519_signature(&expected_sha256, &signature_b64, &pubkey_b64)?;

    let updates_root = data_dir.join("updates");
    std::fs::create_dir_all(&updates_root)?;
    set_private_dir_permissions(&updates_root)?;

    let staging_dir = updates_root.join(&safe_tag);
    if staging_dir.exists() {
        std::fs::remove_dir_all(&staging_dir)?;
    }
    std::fs::create_dir_all(&staging_dir)?;
    set_private_dir_permissions(&staging_dir)?;

    let stage_result = async {
        let client = build_trusted_http_client(Duration::from_secs(600))?;
        let resp = client
            .get(asset_url)
            .send()
            .await
            .context("failed to start update download")?;
        if !resp.status().is_success() {
            bail!(
                "failed to download update archive (HTTP {})",
                resp.status().as_u16()
            );
        }
        let total = resp.content_length();
        if let Some(len) = total {
            if len > MAX_UPDATE_DOWNLOAD_BYTES {
                bail!(
                    "update archive size ({len} bytes) exceeds maximum allowed ({MAX_UPDATE_DOWNLOAD_BYTES} bytes)"
                );
            }
        }

        let part_path = staging_dir.join(format!("{asset_name}.part"));
        let download_path = staging_dir.join(asset_name);

        {
            use tokio::io::AsyncWriteExt;
            let mut out_file = tokio::fs::File::create(&part_path)
                .await
                .context("failed to create staged download file")?;
            let mut stream = resp.bytes_stream();
            let mut downloaded: u64 = 0;
            let mut last_reported: u64 = 0;
            on_phase(DownloadPhase::Downloading {
                downloaded: 0,
                total,
            });

            while let Some(chunk) = stream.next().await {
                let chunk = chunk.context("error while downloading update archive")?;
                downloaded = downloaded
                    .checked_add(chunk.len() as u64)
                    .ok_or_else(|| anyhow!("update download size overflow"))?;
                if downloaded > MAX_UPDATE_DOWNLOAD_BYTES {
                    bail!(
                        "update download exceeded maximum allowed size ({MAX_UPDATE_DOWNLOAD_BYTES} bytes)"
                    );
                }
                out_file.write_all(&chunk).await?;
                if downloaded.saturating_sub(last_reported) >= 128 * 1024
                    || total.is_some_and(|t| downloaded >= t)
                {
                    last_reported = downloaded;
                    on_phase(DownloadPhase::Downloading { downloaded, total });
                }
            }
            out_file.flush().await?;
        }
        std::fs::rename(&part_path, &download_path)?;

        // Verify SHA-256 + Ed25519 signature + platform-specific extraction / defense-in-depth checks.
        on_phase(DownloadPhase::Verifying);
        let staging_dir_clone = staging_dir.clone();
        let download_path_clone = download_path.clone();
        let staged_path = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
            let verified_sha = verify_file_sha256(&download_path_clone, &expected_sha256)?;
            verify_ed25519_signature(&verified_sha, &signature_b64, &pubkey_b64)?;

            #[cfg(target_os = "macos")]
            {
                let extract_dir = staging_dir_clone.join("extracted");
                let app_path = extract_tar_gz_safely(&download_path_clone, &extract_dir)?;
                let expected_team = expected_team_id_for_current_app();
                verify_macos_app_signature(&app_path, &expected_team)?;
                Ok(app_path)
            }
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = &staging_dir_clone;
                std::fs::set_permissions(
                    &download_path_clone,
                    std::fs::Permissions::from_mode(0o755),
                )?;
                Ok(download_path_clone)
            }
            #[cfg(target_os = "windows")]
            {
                let _ = &staging_dir_clone;
                Ok(download_path_clone)
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
            {
                let _ = (&staging_dir_clone, &download_path_clone);
                bail!("in-place self-update is not supported on this platform")
            }
        })
        .await
        .context("verification task panicked")??;

        Ok::<PathBuf, anyhow::Error>(staged_path)
    }
    .await;

    match stage_result {
        Ok(staged_path) => Ok(StagedUpdate {
            release: release.clone(),
            staging_dir,
            staged_path,
        }),
        Err(err) => {
            let _ = std::fs::remove_dir_all(&staging_dir);
            Err(err)
        }
    }
}

/// Spawns the detached platform swap-and-relaunch helper for a verified [`StagedUpdate`].
/// Caller should immediately quit the app after this returns `Ok(())`.
pub fn spawn_swap_and_relaunch(
    staged: &StagedUpdate,
    target: &SelfInstallTarget,
    data_dir: &Path,
) -> Result<()> {
    let log_path = data_dir.join("updater.log");
    match target {
        #[cfg(target_os = "macos")]
        SelfInstallTarget::MacOsAppBundle(target_app) => {
            use std::os::unix::fs::PermissionsExt;
            use std::process::{Command, Stdio};

            if !staged.staged_path.is_dir() {
                bail!("staged bundle missing at {}", staged.staged_path.display());
            }
            if !can_self_install_macos_bundle(target_app) {
                bail!("target app bundle {} is not writable", target_app.display());
            }
            let script = build_macos_swap_script(
                std::process::id(),
                target_app,
                &staged.staged_path,
                &staged.staging_dir,
                &log_path,
                r#"open -n "$TARGET""#,
            );
            let script_path = staged.staging_dir.join("apply-update.sh");
            std::fs::write(&script_path, script)
                .with_context(|| format!("failed to write {}", script_path.display()))?;
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700))?;

            Command::new("/usr/bin/nohup")
                .arg("/bin/sh")
                .arg(&script_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("failed to spawn detached macOS update installer")?;
            Ok(())
        }
        #[cfg(target_os = "linux")]
        SelfInstallTarget::LinuxAppImage(target_appimage) => {
            use std::os::unix::fs::PermissionsExt;
            use std::process::{Command, Stdio};

            if !staged.staged_path.is_file() {
                bail!("staged AppImage missing at {}", staged.staged_path.display());
            }
            let script = build_linux_appimage_swap_script(
                std::process::id(),
                target_appimage,
                &staged.staged_path,
                &staged.staging_dir,
                &log_path,
                None,
            );
            let script_path = staged.staging_dir.join("apply-update.sh");
            std::fs::write(&script_path, script)
                .with_context(|| format!("failed to write {}", script_path.display()))?;
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700))?;

            Command::new("nohup")
                .arg("/bin/sh")
                .arg(&script_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("failed to spawn detached Linux AppImage updater")?;
            Ok(())
        }
        #[cfg(target_os = "windows")]
        SelfInstallTarget::WindowsExe(target_exe) => {
            use std::process::{Command, Stdio};

            if !staged.staged_path.is_file() {
                bail!("staged binary missing at {}", staged.staged_path.display());
            }
            let script = build_windows_exe_swap_script(
                std::process::id(),
                target_exe,
                &staged.staged_path,
                &staged.staging_dir,
                &log_path,
            );
            let script_path = staged.staging_dir.join("apply-update.ps1");
            std::fs::write(&script_path, script)
                .with_context(|| format!("failed to write {}", script_path.display()))?;

            Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(&script_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("failed to spawn detached Windows updater")?;
            Ok(())
        }
        #[allow(unreachable_patterns)]
        _ => {
            let _ = (&staged, &log_path);
            bail!("unsupported self-install target for this platform")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use std::io::Write;

    #[test]
    fn embedded_pubkey_is_valid_32_byte_ed25519_key() {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(EMBEDDED_UPDATE_PUBKEY_B64)
            .expect("valid base64");
        assert_eq!(bytes.len(), 32);
    }

    #[test]
    fn semver_parsing_and_comparison() {
        assert_eq!(
            SemVer::parse_stable("0.1.3"),
            Some(SemVer {
                major: 0,
                minor: 1,
                patch: 3
            })
        );
        assert_eq!(
            SemVer::parse_stable("v1.2.10"),
            Some(SemVer {
                major: 1,
                minor: 2,
                patch: 10
            })
        );
        assert_eq!(SemVer::parse_stable("v0.2.0-rc.1"), None);
        assert_eq!(SemVer::parse_stable("0.2.0-alpha"), None);
        assert_eq!(SemVer::parse_stable("0.2.0+build1"), None);
        assert_eq!(SemVer::parse_stable("0.2"), None);
        assert_eq!(SemVer::parse_stable("0.2.0.1"), None);
        assert_eq!(SemVer::parse_stable("not-a-version"), None);

        assert!(is_newer_version("0.1.3", "v0.1.4"));
        assert!(is_newer_version("0.1.3", "v0.2.0"));
        assert!(is_newer_version("0.1.3", "v1.0.0"));
        assert!(!is_newer_version("0.1.3", "v0.1.3"));
        assert!(!is_newer_version("0.1.3", "v0.1.2"));
        assert!(!is_newer_version("0.1.3", "v0.2.0-rc.1"));
    }

    #[test]
    fn https_host_allowlist_validation() {
        assert!(validate_trusted_url(
            "https://github.com/blossomstack/horsie/releases/latest/download/latest.json"
        )
        .is_ok());
        assert!(validate_trusted_url(
            "https://api.github.com/repos/blossomstack/horsie/releases/latest"
        )
        .is_ok());
        assert!(validate_trusted_url(
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/abc"
        )
        .is_ok());
        assert!(validate_trusted_url(
            "https://release-assets.githubusercontent.com/github-production-release-asset/abc"
        )
        .is_ok());

        assert!(validate_trusted_url("http://github.com/blossomstack/horsie").is_err());
        assert!(validate_trusted_url("https://evil.example.com/Horsie.tar.gz").is_err());
        assert!(validate_trusted_url("https://github.com.evil.com/Horsie.tar.gz").is_err());
        assert!(validate_trusted_url("https://user:pass@github.com/blossomstack/horsie").is_err());
        assert!(validate_trusted_url("file:///tmp/Horsie.tar.gz").is_err());
    }

    #[test]
    fn ed25519_signature_accepts_valid_and_rejects_tampered_or_missing() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let pubkey_b64 = base64::engine::general_purpose::STANDARD.encode(key_pair.public_key().as_ref());

        let sha = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let sig = key_pair.sign(sha.as_bytes());
        let sig_b64 = base64::engine::general_purpose::STANDARD.encode(sig.as_ref());

        // Valid signature passes
        verify_ed25519_signature(sha, &sig_b64, &pubkey_b64).unwrap();

        // Tampered digest fails
        let tampered_sha = "f3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert!(verify_ed25519_signature(tampered_sha, &sig_b64, &pubkey_b64).is_err());

        // Tampered signature fails
        let mut bad_sig = sig.as_ref().to_vec();
        bad_sig[0] ^= 0xff;
        let bad_sig_b64 = base64::engine::general_purpose::STANDARD.encode(&bad_sig);
        assert!(verify_ed25519_signature(sha, &bad_sig_b64, &pubkey_b64).is_err());

        // Missing / empty signature fails closed
        assert!(verify_ed25519_signature(sha, "", &pubkey_b64).is_err());
        assert!(verify_ed25519_signature(sha, "   ", &pubkey_b64).is_err());

        // Wrong public key fails
        let other_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let other_kp = Ed25519KeyPair::from_pkcs8(other_pkcs8.as_ref()).unwrap();
        let other_pub_b64 =
            base64::engine::general_purpose::STANDARD.encode(other_kp.public_key().as_ref());
        assert!(verify_ed25519_signature(sha, &sig_b64, &other_pub_b64).is_err());
    }

    #[test]
    fn sha256_file_verification_matches_and_fails_closed() {
        let dir = std::env::temp_dir().join(format!("horsie-sha-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("Horsie-v0.2.0-darwin-arm64.tar.gz");
        std::fs::write(&file_path, b"hello horsie update payload").unwrap();

        let digest = compute_file_sha256(&file_path).unwrap();
        assert_eq!(verify_file_sha256(&file_path, &digest).unwrap(), digest);
        assert!(verify_file_sha256(&file_path, &"f".repeat(64)).is_err());
        assert!(verify_file_sha256(&file_path, "not-a-hash").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn latest_json_manifest_parsing_and_platform_resolution() {
        let json = r#"{
            "version": "0.2.0",
            "tag": "v0.2.0",
            "pub_date": "2027-01-05T16:00:00Z",
            "notes": "Auto-update support!",
            "release_url": "https://github.com/blossomstack/horsie/releases/tag/v0.2.0",
            "platforms": {
                "darwin-aarch64": {
                    "url": "https://github.com/blossomstack/horsie/releases/download/v0.2.0/Horsie-v0.2.0-darwin-arm64.tar.gz",
                    "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                    "signature": "AAAA"
                }
            }
        }"#;
        let manifest: UpdateManifest = serde_json::from_str(json).unwrap();

        // Matching platform gets signed asset
        let res = parse_manifest_check(
            "0.1.3",
            &manifest,
            "darwin-aarch64",
            Some("\"etag-1\"".to_string()),
        )
        .unwrap();
        match res {
            CheckOutcome::UpdateAvailable { release, etag } => {
                assert_eq!(release.version, "0.2.0");
                assert_eq!(release.tag, "v0.2.0");
                assert_eq!(
                    release.asset_name.as_deref(),
                    Some("Horsie-v0.2.0-darwin-arm64.tar.gz")
                );
                assert!(release.has_signed_asset());
                assert_eq!(etag.as_deref(), Some("\"etag-1\""));
            }
            other => panic!("expected UpdateAvailable, got {other:?}"),
        }

        // Platform not in manifest still reports UpdateAvailable without signed asset (Download on GitHub)
        let res_win = parse_manifest_check("0.1.3", &manifest, "windows-x86_64", None).unwrap();
        match res_win {
            CheckOutcome::UpdateAvailable { release, .. } => {
                assert_eq!(release.version, "0.2.0");
                assert!(!release.has_signed_asset());
            }
            other => panic!("expected UpdateAvailable, got {other:?}"),
        }

        // Equal / older version reports UpToDate
        let res_eq = parse_manifest_check("0.2.0", &manifest, "darwin-aarch64", None).unwrap();
        assert!(matches!(res_eq, CheckOutcome::UpToDate { .. }));
    }

    #[tokio::test]
    async fn manifest_http_check_handles_etag_304_and_404_fallback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");

                if first_line.starts_with("GET /latest.json") {
                    if req.to_ascii_lowercase().contains("if-none-match: \"etag-m1\"") {
                        let resp =
                            "HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        sock.write_all(resp.as_bytes()).await.unwrap();
                    } else {
                        let body = r#"{"version":"0.2.0","tag":"v0.2.0","release_url":"https://github.com/blossomstack/horsie/releases/tag/v0.2.0","platforms":{}}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"etag-m1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        sock.write_all(resp.as_bytes()).await.unwrap();
                    }
                } else if first_line.starts_with("GET /missing-latest.json") {
                    let resp =
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    sock.write_all(resp.as_bytes()).await.unwrap();
                } else if first_line.starts_with("GET /api/releases/latest") {
                    let body = r#"{"tag_name":"v0.1.9","html_url":"https://github.com/blossomstack/horsie/releases/tag/v0.1.9","body":"legacy","draft":false,"prerelease":false}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                }
            }
        });

        let client = reqwest::Client::new();
        let manifest_url = format!("http://{addr}/latest.json");
        let missing_manifest_url = format!("http://{addr}/missing-latest.json");
        let fallback_url = format!("http://{addr}/api/releases/latest");

        // 1. Primary latest.json fetch + ETag
        let first = check_for_update_with_urls(
            &client,
            &manifest_url,
            &fallback_url,
            "0.1.3",
            "darwin-aarch64",
            None,
        )
        .await
        .unwrap();
        let etag = match first {
            CheckOutcome::UpdateAvailable { release, etag } => {
                assert_eq!(release.version, "0.2.0");
                etag
            }
            other => panic!("expected UpdateAvailable, got {other:?}"),
        };
        assert_eq!(etag.as_deref(), Some("\"etag-m1\""));

        // 2. Cached ETag -> 304 Not Modified
        let second = check_for_update_with_urls(
            &client,
            &manifest_url,
            &fallback_url,
            "0.1.3",
            "darwin-aarch64",
            etag.as_deref(),
        )
        .await
        .unwrap();
        assert_eq!(second, CheckOutcome::NotModified);

        // 3. 404 on latest.json -> falls back to GitHub API (notification-only)
        let fallback = check_for_update_with_urls(
            &client,
            &missing_manifest_url,
            &fallback_url,
            "0.1.3",
            "darwin-aarch64",
            None,
        )
        .await
        .unwrap();
        match fallback {
            CheckOutcome::UpdateAvailable { release, .. } => {
                assert_eq!(release.version, "0.1.9");
                assert!(!release.has_signed_asset());
            }
            other => panic!("expected fallback UpdateAvailable, got {other:?}"),
        }

        server.await.unwrap();
    }

    #[test]
    fn platform_installability_detection_across_macos_linux_windows() {
        // macOS bundle detection
        assert_eq!(
            detect_macos_app_bundle_from_exe(Path::new(
                "/Applications/Horsie.app/Contents/MacOS/horsie"
            )),
            Some(PathBuf::from("/Applications/Horsie.app"))
        );
        assert_eq!(
            detect_macos_app_bundle_from_exe(Path::new("/tmp/target/debug/horsie")),
            None
        );

        let dir = std::env::temp_dir().join(format!("horsie-install-det-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // Linux AppImage detection
        let appimage = dir.join("Horsie-x86_64.AppImage");
        std::fs::write(&appimage, b"appimage").unwrap();
        assert_eq!(
            detect_linux_appimage_from_value(Some(appimage.to_str().unwrap())),
            Some(appimage.clone())
        );
        assert_eq!(detect_linux_appimage_from_value(None), None);
        assert_eq!(detect_linux_appimage_from_value(Some("")), None);

        // Windows installed .exe vs Cargo target/debug/horsie.exe
        let installed_exe = dir.join("horsie.exe");
        std::fs::write(&installed_exe, b"mz").unwrap();
        assert_eq!(
            detect_windows_install_exe(&installed_exe),
            Some(installed_exe)
        );
        let cargo_target_exe = dir.join("target/debug/horsie.exe");
        std::fs::create_dir_all(cargo_target_exe.parent().unwrap()).unwrap();
        std::fs::write(&cargo_target_exe, b"mz").unwrap();
        assert_eq!(detect_windows_install_exe(&cargo_target_exe), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codesign_team_identifier_parsing() {
        let valid_stderr = "\
Executable=/Applications/Horsie.app/Contents/MacOS/horsie
Identifier=ai.blossomstack.horsie
Format=app bundle with Mach-O thin (arm64)
TeamIdentifier=DLXM46VAU2
Sealed Resources version=2 rules=13 files=5
";
        assert_eq!(
            parse_codesign_team_identifier(valid_stderr).as_deref(),
            Some("DLXM46VAU2")
        );
        assert_eq!(
            parse_codesign_team_identifier("TeamIdentifier=not set\n"),
            None
        );
        assert_eq!(parse_codesign_team_identifier("TeamIdentifier=\n"), None);
        assert_eq!(parse_codesign_team_identifier("no team line"), None);
    }

    fn build_test_tar_gz(entries: &[(&str, u8, &str, &[u8])]) -> Vec<u8> {
        let mut tar_bytes = Vec::new();
        for &(name, typeflag, linkname, data) in entries {
            let mut header = [0u8; 512];
            let name_bytes = name.as_bytes();
            header[..name_bytes.len()].copy_from_slice(name_bytes);
            header[100..107].copy_from_slice(b"0000755");
            let size_str = format!("{:011o}", data.len());
            header[124..135].copy_from_slice(size_str.as_bytes());
            header[156] = typeflag;
            let link_bytes = linkname.as_bytes();
            header[157..157 + link_bytes.len()].copy_from_slice(link_bytes);
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            header[148..156].copy_from_slice(b"        ");
            let csum: u32 = header.iter().map(|&b| b as u32).sum();
            let csum_str = format!("{csum:06o}\0 ");
            header[148..156].copy_from_slice(csum_str.as_bytes());

            tar_bytes.extend_from_slice(&header);
            tar_bytes.extend_from_slice(data);
            let rem = data.len() % 512;
            if rem != 0 {
                tar_bytes.extend_from_slice(&vec![0u8; 512 - rem]);
            }
        }
        tar_bytes.extend_from_slice(&[0u8; 1024]);

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&tar_bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn tar_validation_accepts_valid_app_and_rejects_traversal_and_escaping_symlinks() {
        let valid = build_test_tar_gz(&[
            ("Horsie.app/", b'5', "", b""),
            ("Horsie.app/Contents/Info.plist", b'0', "", b"<plist/>"),
            (
                "Horsie.app/Contents/MacOS/horsie-link",
                b'2',
                "../Info.plist",
                b"",
            ),
        ]);
        let mut decoder = GzDecoder::new(&valid[..]);
        assert!(validate_tar_stream_for_app(&mut decoder).is_ok());

        let traversal = build_test_tar_gz(&[
            ("Horsie.app/Contents/Info.plist", b'0', "", b"<plist/>"),
            ("Horsie.app/../../evil.txt", b'0', "", b"pwn"),
        ]);
        let mut decoder = GzDecoder::new(&traversal[..]);
        assert!(validate_tar_stream_for_app(&mut decoder).is_err());

        let absolute = build_test_tar_gz(&[("/tmp/evil.txt", b'0', "", b"pwn")]);
        let mut decoder = GzDecoder::new(&absolute[..]);
        assert!(validate_tar_stream_for_app(&mut decoder).is_err());

        let escape_symlink = build_test_tar_gz(&[
            ("Horsie.app/Contents/Info.plist", b'0', "", b"<plist/>"),
            ("Horsie.app/Contents/evil-link", b'2', "../../outside", b""),
        ]);
        let mut decoder = GzDecoder::new(&escape_symlink[..]);
        assert!(validate_tar_stream_for_app(&mut decoder).is_err());

        let abs_symlink = build_test_tar_gz(&[
            ("Horsie.app/Contents/Info.plist", b'0', "", b"<plist/>"),
            ("Horsie.app/Contents/evil-link", b'2', "/etc/passwd", b""),
        ]);
        let mut decoder = GzDecoder::new(&abs_symlink[..]);
        assert!(validate_tar_stream_for_app(&mut decoder).is_err());

        let outside = build_test_tar_gz(&[("Other.app/Contents/Info.plist", b'0', "", b"x")]);
        let mut decoder = GzDecoder::new(&outside[..]);
        assert!(validate_tar_stream_for_app(&mut decoder).is_err());

        let make_pax_record = |key: &[u8], val: &[u8]| -> Vec<u8> {
            let body_len = 1 + key.len() + 1 + val.len() + 1; // " " + key + "=" + val + "\n"
            let mut total = body_len + 1;
            while total != total.to_string().len() + body_len {
                total = total.to_string().len() + body_len;
            }
            let mut out = format!("{total} ").into_bytes();
            out.extend_from_slice(key);
            out.push(b'=');
            out.extend_from_slice(val);
            out.push(b'\n');
            out
        };

        // PAX extended header with non-UTF-8 in an ignored comment key must NOT panic
        // and must parse subsequent path record cleanly.
        let mut pax_ok = make_pax_record(b"comment", b"\xff\xfe");
        pax_ok.extend_from_slice(&make_pax_record(b"path", b"Horsie.app/Contents/Info.plist"));
        let non_utf8_comment_tar = build_test_tar_gz(&[
            ("PaxHeader", b'x', "", &pax_ok),
            ("Horsie.app/Contents/Info.plist", b'0', "", b"<plist/>"),
        ]);
        let mut decoder = GzDecoder::new(&non_utf8_comment_tar[..]);
        assert!(validate_tar_stream_for_app(&mut decoder).is_ok());

        // PAX extended header with non-UTF-8 in `path=` must fail closed (never panic).
        let pax_bad_path = make_pax_record(b"path", b"Horsie.app/\xff");
        let bad_pax_tar = build_test_tar_gz(&[
            ("PaxHeader", b'x', "", &pax_bad_path),
            ("Horsie.app/Contents/Info.plist", b'0', "", b"<plist/>"),
        ]);
        let mut decoder = GzDecoder::new(&bad_pax_tar[..]);
        assert!(validate_tar_stream_for_app(&mut decoder).is_err());

        // PAX global header (`g`) setting `path=` must be rejected.
        let pax_global_path = make_pax_record(b"path", b"../../evil.txt");
        let global_pax_tar = build_test_tar_gz(&[
            ("GlobalHeader", b'g', "", &pax_global_path),
            ("Horsie.app/Contents/Info.plist", b'0', "", b"<plist/>"),
        ]);
        let mut decoder = GzDecoder::new(&global_pax_tar[..]);
        assert!(validate_tar_stream_for_app(&mut decoder).is_err());
    }

    #[test]
    fn shell_and_powershell_quoting_handle_spaces_and_quotes() {
        assert_eq!(
            shell_single_quote("/Applications/Horsie Dev's.app"),
            "'/Applications/Horsie Dev'\\''s.app'"
        );
        assert_eq!(
            powershell_single_quote(r"C:\Program Files\Horsie's\horsie.exe"),
            r"'C:\Program Files\Horsie''s\horsie.exe'"
        );
    }

    #[cfg(unix)]
    #[test]
    fn swap_scripts_succeed_and_roll_back_on_relaunch_failure() {
        let dir = std::env::temp_dir().join(format!("horsie-swap-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        let _ = child.wait();

        // 1. macOS .app happy path + rollback
        let target = dir.join("Horsie.app");
        let staging = dir.join("staging-ok");
        let staged = staging.join("extracted/Horsie.app");
        let log = dir.join("updater-ok.log");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("version.txt"), "0.1.3").unwrap();
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("version.txt"), "0.2.0").unwrap();

        let script = build_macos_swap_script(dead_pid, &target, &staged, &staging, &log, "true");
        let script_path = dir.join("swap-ok.sh");
        std::fs::write(&script_path, script).unwrap();
        assert!(std::process::Command::new("/bin/sh")
            .arg(&script_path)
            .status()
            .unwrap()
            .success());
        assert_eq!(
            std::fs::read_to_string(target.join("version.txt")).unwrap(),
            "0.2.0"
        );
        assert!(!dir.join("Horsie.app.prev").exists());
        assert!(!staging.exists());

        let staging_fail = dir.join("staging-fail");
        let staged_fail = staging_fail.join("extracted/Horsie.app");
        let log_fail = dir.join("updater-fail.log");
        std::fs::create_dir_all(&staged_fail).unwrap();
        std::fs::write(staged_fail.join("version.txt"), "0.3.0-broken").unwrap();

        let script_fail = build_macos_swap_script(
            dead_pid,
            &target,
            &staged_fail,
            &staging_fail,
            &log_fail,
            "false",
        );
        let script_fail_path = dir.join("swap-fail.sh");
        std::fs::write(&script_fail_path, script_fail).unwrap();
        assert!(!std::process::Command::new("/bin/sh")
            .arg(&script_fail_path)
            .status()
            .unwrap()
            .success());
        assert_eq!(
            std::fs::read_to_string(target.join("version.txt")).unwrap(),
            "0.2.0"
        );

        // 2. Linux AppImage swap + rollback
        let appimage_target = dir.join("Horsie.AppImage");
        let appimage_staging = dir.join("staging-linux");
        let appimage_staged = appimage_staging.join("Horsie-v0.2.0.AppImage");
        std::fs::write(&appimage_target, "old-appimage").unwrap();
        std::fs::create_dir_all(&appimage_staging).unwrap();
        std::fs::write(&appimage_staged, "new-appimage").unwrap();

        let linux_script = build_linux_appimage_swap_script(
            dead_pid,
            &appimage_target,
            &appimage_staged,
            &appimage_staging,
            &dir.join("updater-linux.log"),
            Some("true"),
        );
        let linux_script_path = dir.join("swap-linux.sh");
        std::fs::write(&linux_script_path, linux_script).unwrap();
        assert!(std::process::Command::new("/bin/sh")
            .arg(&linux_script_path)
            .status()
            .unwrap()
            .success());
        assert_eq!(
            std::fs::read_to_string(&appimage_target).unwrap(),
            "new-appimage"
        );

        // 3. Syntax-check (`sh -n`) both production macOS and Linux swap scripts!
        let prod_macos_script = build_macos_swap_script(
            dead_pid,
            &target,
            &staged,
            &staging,
            &log,
            r#"open -n "$TARGET""#,
        );
        let prod_macos_path = dir.join("prod-macos.sh");
        std::fs::write(&prod_macos_path, prod_macos_script).unwrap();
        assert!(
            std::process::Command::new("/bin/sh")
                .args(["-n"])
                .arg(&prod_macos_path)
                .status()
                .unwrap()
                .success(),
            "production macOS swap script must pass sh -n"
        );

        let prod_linux_script = build_linux_appimage_swap_script(
            dead_pid,
            &appimage_target,
            &appimage_staged,
            &appimage_staging,
            &dir.join("updater-linux.log"),
            None,
        );
        let prod_linux_path = dir.join("prod-linux.sh");
        std::fs::write(&prod_linux_path, prod_linux_script).unwrap();
        assert!(
            std::process::Command::new("/bin/sh")
                .args(["-n"])
                .arg(&prod_linux_path)
                .status()
                .unwrap()
                .success(),
            "production Linux AppImage swap script must pass sh -n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
