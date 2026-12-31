use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// Default timeout for each CLI probe subcommand (`--version`, `--list-models`).
pub const CLI_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Standard Claude Code CLI model aliases.
pub const CLAUDE_CODE_STANDARD_MODELS: &[&str] = &["sonnet", "opus", "haiku"];

/// Resolves an external CLI binary using an optional user override or searching `PATH`
/// followed by common macOS/Unix installation directories.
///
/// Preserves the resolved path without dereferencing the final symlink so shim-based
/// tools (such as `mise`, `asdf`, or `volta`) keep their expected `argv[0]`.
pub fn resolve_cli_binary(configured: &str, default_name: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|raw| std::env::split_paths(&raw).collect())
        .unwrap_or_default();
    #[cfg(not(target_os = "linux"))]
    let extra_dirs = common_cli_search_dirs(home.as_deref());
    // Linux desktop launchers start the app without a login shell, so npm globals installed
    // under nvm are not on PATH (#HorsieDev/213).
    #[cfg(target_os = "linux")]
    let extra_dirs = linux_cli_extra_dirs(home.as_deref(), nvm_dir(home.as_deref()).as_deref());
    resolve_cli_binary_with(
        configured,
        default_name,
        &path_dirs,
        &extra_dirs,
        home.as_deref(),
    )
}

/// Returns common macOS/Unix binary installation directories searched when a CLI is not
/// present on the inherited `PATH` (for example, macOS GUI launches).
pub fn common_cli_search_dirs(home_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = home_dir {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".antigravity/antigravity/bin"));
        dirs.push(home.join(".antigravity/bin"));
        dirs.push(home.join(".gemini/antigravity-cli/bin"));
        dirs.push(home.join(".local/share/mise/shims"));
        dirs.push(home.join(".npm-global/bin"));
        dirs.push(home.join(".bun/bin"));
        dirs.push(home.join(".cargo/bin"));
        dirs.push(home.join(".volta/bin"));
        dirs.push(home.join(".asdf/shims"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));
    dirs.push(PathBuf::from("/opt/local/bin"));
    #[cfg(target_os = "macos")]
    dirs.push(PathBuf::from(
        "/Applications/Antigravity.app/Contents/Resources/app/bin",
    ));
    #[cfg(target_os = "linux")]
    dirs.extend(linux_cli_search_dirs(home_dir));
    dirs
}

/// Extra Linux install locations, searched after the common ones: Claude Code's local
/// installer, pnpm/yarn globals, Linuxbrew and snap. `/usr/bin` comes last for apps started
/// with a minimal `PATH`.
#[cfg(target_os = "linux")]
fn linux_cli_search_dirs(home_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = home_dir {
        dirs.push(home.join(".claude/local"));
        dirs.push(home.join(".local/share/pnpm"));
        dirs.push(home.join(".yarn/bin"));
        dirs.push(home.join(".linuxbrew/bin"));
    }
    dirs.push(PathBuf::from("/home/linuxbrew/.linuxbrew/bin"));
    dirs.push(PathBuf::from("/snap/bin"));
    dirs.push(PathBuf::from("/usr/bin"));
    dirs
}

/// What [`resolve_cli_binary`] searches after `PATH` on Linux: [`common_cli_search_dirs`],
/// then every nvm Node's `bin`, newest first.
#[cfg(target_os = "linux")]
fn linux_cli_extra_dirs(home_dir: Option<&Path>, nvm_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = common_cli_search_dirs(home_dir);
    dirs.extend(nvm_version_bins(nvm_dir));
    dirs
}

/// nvm's root: `$NVM_DIR`, else `~/.nvm`.
#[cfg(target_os = "linux")]
fn nvm_dir(home_dir: Option<&Path>) -> Option<PathBuf> {
    match std::env::var_os("NVM_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => Some(PathBuf::from(dir)),
        None => home_dir.map(|home| home.join(".nvm")),
    }
}

/// Every `<nvm>/versions/node/<version>/bin`, so a CLI installed with `npm i -g` under any
/// nvm-managed Node is found: nvm's default version first (`alias/default`, as a login shell
/// would have it), then the rest newest first.
#[cfg(target_os = "linux")]
fn nvm_version_bins(nvm_dir: Option<&Path>) -> Vec<PathBuf> {
    let Some(nvm_dir) = nvm_dir else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(nvm_dir.join("versions/node")) else {
        return Vec::new();
    };
    let mut bins: Vec<(Vec<u64>, PathBuf)> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let version = parse_version_dir(entry.file_name().to_str()?)?;
            let bin = entry.path().join("bin");
            bin.is_dir().then_some((version, bin))
        })
        .collect();
    bins.sort_by(|a, b| b.0.cmp(&a.0));
    if let Some(alias) = nvm_default_alias(nvm_dir)
        && let Some(ix) = bins
            .iter()
            .position(|(version, _)| nvm_alias_matches(&alias, version))
    {
        let default = bins.remove(ix);
        bins.insert(0, default);
    }
    bins.into_iter().map(|(_, bin)| bin).collect()
}

/// What `<nvm>/alias/default` names, following alias files (`lts/*` → `lts/iron` → `v20`) a
/// few hops, as `nvm alias` writes them.
#[cfg(target_os = "linux")]
fn nvm_default_alias(nvm_dir: &Path) -> Option<String> {
    let alias_dir = nvm_dir.join("alias");
    let mut name = std::fs::read_to_string(alias_dir.join("default")).ok()?;
    for _ in 0..5 {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.contains("..") {
            return None;
        }
        match std::fs::read_to_string(alias_dir.join(trimmed)) {
            Ok(next) => name = next,
            Err(_) => return Some(trimmed.to_string()),
        }
    }
    None
}

/// Whether an nvm version spec (`v22.3.0`, `22`, `v22.3`, `node`, `stable`) names `version`.
/// `node`/`stable` match any version, so the newest (first) one is picked.
#[cfg(target_os = "linux")]
fn nvm_alias_matches(alias: &str, version: &[u64]) -> bool {
    if matches!(alias, "node" | "stable") {
        return true;
    }
    let Some(want) = parse_version_dir(alias) else {
        return false;
    };
    want.len() <= version.len() && version[..want.len()] == want[..]
}

/// [`enriched_cli_path`] for running `binary`. On Linux the directory the CLI was found in
/// goes first, so an npm launcher (`#!/usr/bin/env node`) under an nvm version runs with that
/// version's `node`, not whichever `node` comes first on `PATH`.
pub fn enriched_cli_path_for(binary: &Path) -> Option<OsString> {
    #[cfg(target_os = "linux")]
    if let Some(dir) = binary.parent().filter(|d| d.is_absolute() && d.is_dir()) {
        let enriched = enriched_cli_path();
        let mut dirs = vec![dir.to_path_buf()];
        dirs.extend(
            enriched
                .as_deref()
                .map(|raw| std::env::split_paths(raw).collect::<Vec<_>>())
                .unwrap_or_default(),
        );
        return merge_path_dirs(None, &dirs).or(enriched);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = binary;
    enriched_cli_path()
}

/// Returns Node.js runtime `bin` directories from common version managers, so CLIs shipped
/// as `#!/usr/bin/env node` launchers (such as Pi) can find `node` even when the app was
/// launched from a GUI with a minimal `PATH`.
///
/// Order: Pi's bundled node (`~/.local/share/pi-node/current/bin`), the newest nvm install,
/// the newest mise install, the fnm default alias, then Volta's shim dir. Only existing
/// directories are returned.
pub fn node_runtime_dirs(home_dir: Option<&Path>) -> Vec<PathBuf> {
    let Some(home) = home_dir else {
        return Vec::new();
    };
    let mut dirs = vec![home.join(".local/share/pi-node/current/bin")];
    dirs.extend(newest_versioned_bin(&home.join(".nvm/versions/node")));
    dirs.extend(newest_versioned_bin(
        &home.join(".local/share/mise/installs/node"),
    ));
    dirs.push(home.join(".local/share/fnm/aliases/default/bin"));
    dirs.push(home.join("Library/Application Support/fnm/aliases/default/bin"));
    dirs.push(home.join(".fnm/aliases/default/bin"));
    dirs.push(home.join(".volta/bin"));
    dirs.retain(|d| d.is_dir());
    dirs
}

/// Picks `<parent>/<newest version>/bin` among version-named subdirectories
/// (e.g. `v24.22.1`, `22.3.0`); non-version entries such as `latest` are ignored.
fn newest_versioned_bin(parent: &Path) -> Option<PathBuf> {
    std::fs::read_dir(parent)
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let version = parse_version_dir(name.to_str()?)?;
            let bin = entry.path().join("bin");
            bin.is_dir().then_some((version, bin))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, bin)| bin)
}

fn parse_version_dir(name: &str) -> Option<Vec<u64>> {
    let trimmed = name.strip_prefix('v').unwrap_or(name);
    let parts = trimmed
        .split('.')
        .map(|p| p.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    (!parts.is_empty()).then_some(parts)
}

/// Builds the `PATH` used for spawned CLI children: the inherited `PATH` first (preserving
/// its priority), then [`common_cli_search_dirs`] and [`node_runtime_dirs`] that exist,
/// deduplicated. Returns `None` if the result cannot be joined (e.g. an entry contains the
/// path separator), in which case callers should leave the inherited `PATH` untouched.
pub fn enriched_cli_path() -> Option<OsString> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let enriched = enriched_cli_path_with(std::env::var_os("PATH").as_deref(), home.as_deref());
    // Linux: also the newest Node under `$NVM_DIR` (which may not be `~/.nvm`), so a CLI that
    // `resolve_cli_binary` found there can run `node` (#HorsieDev/213).
    #[cfg(target_os = "linux")]
    let enriched = {
        let newest_nvm: Vec<PathBuf> = nvm_version_bins(nvm_dir(home.as_deref()).as_deref())
            .into_iter()
            .take(1)
            .collect();
        merge_path_dirs(enriched.as_deref(), &newest_nvm)
    };
    enriched
}

/// Deterministic helper for [`enriched_cli_path`].
pub fn enriched_cli_path_with(
    existing: Option<&OsStr>,
    home_dir: Option<&Path>,
) -> Option<OsString> {
    let mut extra: Vec<PathBuf> = common_cli_search_dirs(home_dir)
        .into_iter()
        .filter(|d| d.is_dir())
        .collect();
    extra.extend(node_runtime_dirs(home_dir));
    merge_path_dirs(existing, &extra)
}

fn merge_path_dirs(existing: Option<&OsStr>, extra: &[PathBuf]) -> Option<OsString> {
    let mut seen = HashSet::new();
    let mut merged = Vec::new();
    let inherited = existing
        .map(|raw| std::env::split_paths(raw).collect::<Vec<_>>())
        .unwrap_or_default();
    for dir in inherited.into_iter().chain(extra.iter().cloned()) {
        if dir.as_os_str().is_empty() || !seen.insert(dir.clone()) {
            continue;
        }
        merged.push(dir);
    }
    std::env::join_paths(merged).ok()
}

/// Formats a probe error for a CLI binary that was resolved on disk but whose
/// `--version` check failed (e.g. a `#!/usr/bin/env node` launcher without `node`).
pub fn version_check_failed_message(bin_name: &str, binary: &Path, err: &str) -> String {
    format!(
        "Found '{bin_name}' at {}, but `{bin_name} --version` failed: {err}",
        binary.display()
    )
}

/// Deterministic helper for [`resolve_cli_binary`] that accepts explicit search directories
/// and home directory for testing.
pub fn resolve_cli_binary_with(
    configured: &str,
    default_name: &str,
    path_dirs: &[PathBuf],
    extra_dirs: &[PathBuf],
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    let trimmed = configured.trim();
    let is_explicit_path = !trimmed.is_empty()
        && (trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.starts_with('~')
            || trimmed.starts_with('.'));

    if is_explicit_path {
        let expanded = expand_tilde(trimmed, home_dir);
        let abs = make_absolute(&expanded);
        return if is_executable_file(&abs) {
            Some(abs)
        } else {
            None
        };
    }

    let binary_name = if trimmed.is_empty() {
        default_name
    } else {
        trimmed
    };
    if binary_name.is_empty() {
        return None;
    }

    let mut seen_dirs = HashSet::new();
    for dir in path_dirs.iter().chain(extra_dirs.iter()) {
        if dir.as_os_str().is_empty() || !seen_dirs.insert(dir.clone()) {
            continue;
        }
        let candidate = make_absolute(&dir.join(binary_name));
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }

    None
}

fn expand_tilde(raw: &str, home_dir: Option<&Path>) -> PathBuf {
    if raw == "~" {
        if let Some(home) = home_dir {
            return home.to_path_buf();
        }
    } else if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = home_dir
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn make_absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Executes a CLI command with a hard timeout and returns its UTF-8 stdout on success.
///
/// The child runs with [`enriched_cli_path_for`] so script launchers can locate their
/// interpreter.
pub async fn run_cli_capture(
    binary: &Path,
    args: &[&str],
    timeout: Duration,
) -> std::result::Result<String, String> {
    run_cli_capture_with_path(binary, args, timeout, enriched_cli_path_for(binary).as_deref())
        .await
}

async fn run_cli_capture_with_path(
    binary: &Path,
    args: &[&str],
    timeout: Duration,
    path_env: Option<&OsStr>,
) -> std::result::Result<String, String> {
    let mut cmd = Command::new(binary);
    if let Some(path) = path_env {
        cmd.env("PATH", path);
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn '{}': {e}", binary.display()))?;

    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| {
            format!(
                "Command '{} {}' timed out after {}s.",
                binary.display(),
                args.join(" "),
                timeout.as_secs()
            )
        })?
        .map_err(|e| format!("Failed waiting for '{}': {e}", binary.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exited with status {}", output.status)
        };
        return Err(detail);
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Extracts a clean version string from `claude --version` output
/// (e.g. `"2.1.354 (Claude Code)"` -> `Some("2.1.354")`).
pub fn parse_claude_version(output: &str) -> Option<String> {
    extract_cli_version(output)
}

/// Extracts a clean version string from `pi --version` output
/// (e.g. `"1.9.1"` -> `Some("1.9.1")`).
pub fn parse_pi_version(output: &str) -> Option<String> {
    extract_cli_version(output)
}

/// Extracts a clean version string from `agy --version` output
/// (e.g. `"1.6.4"` -> `Some("1.6.4")`).
pub fn parse_agy_version(output: &str) -> Option<String> {
    extract_cli_version(output)
}

/// Parses `agy models` output (`<id>\t<display name>` per line) into deduplicated model IDs.
pub fn parse_agy_models(output: &str) -> Vec<String> {
    let cleaned = strip_ansi_codes(output);
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for raw_line in cleaned.lines() {
        let Some(id) = raw_line.split('\t').next().map(str::trim) else {
            continue;
        };
        if id.is_empty()
            || id.contains(' ')
            || id.ends_with("...")
            || id.ends_with(':')
            || id.starts_with('[')
        {
            continue;
        }
        if seen.insert(id.to_string()) {
            models.push(id.to_string());
        }
    }
    models
}

fn extract_cli_version(output: &str) -> Option<String> {
    let cleaned = strip_ansi_codes(output);
    let first_line = cleaned.lines().map(str::trim).find(|l| !l.is_empty())?;
    for token in first_line.split_whitespace() {
        let candidate = token
            .trim_start_matches(['v', 'V'])
            .trim_end_matches([',', ';', ')']);
        if candidate.chars().next().is_some_and(|c| c.is_ascii_digit())
            && candidate.contains('.')
            && candidate
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
        {
            return Some(candidate.to_string());
        }
    }
    Some(first_line.to_string())
}

/// Discovers Claude Code models by combining standard aliases (`sonnet`, `opus`, `haiku`)
/// with any configured model found in `~/.claude/settings.json` (deduplicated, preserving order).
///
/// Returns `(discovered_models, settings_default_model)`.
pub fn discover_claude_models_from_settings(
    settings_json: Option<&str>,
) -> (Vec<String>, Option<String>) {
    let mut models: Vec<String> = CLAUDE_CODE_STANDARD_MODELS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let mut seen: HashSet<String> = models.iter().cloned().collect();
    let mut settings_default: Option<String> = None;

    if let Some(raw) = settings_json
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(raw)
        && let Some(model) = val
            .get("model")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        settings_default = Some(model.to_string());
        if seen.insert(model.to_string()) {
            models.push(model.to_string());
        }
    }

    (models, settings_default)
}

/// Reads `~/.claude/settings.json` (if present) and returns discovered Claude Code models.
pub fn discover_local_claude_models() -> (Vec<String>, Option<String>) {
    let settings_content = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(".claude/settings.json"))
        .and_then(|path| std::fs::read_to_string(path).ok());
    discover_claude_models_from_settings(settings_content.as_deref())
}

/// Parses `pi --list-models` tabular output into clean `provider/model` identifiers.
///
/// Example input:
/// ```text
/// provider          model                    context  max-out  thinking  images
/// anthropic-vertex  claude-sonnet-4-6        1M       128K     yes       yes
/// google-vertex     gemini-3-flash-preview   1.0M     65.5K    yes       yes
/// ```
/// Produces: `["anthropic-vertex/claude-sonnet-4-6", "google-vertex/gemini-3-flash-preview"]`.
pub fn parse_pi_list_models(output: &str) -> Vec<String> {
    let cleaned = strip_ansi_codes(output);
    let mut models = Vec::new();
    let mut seen = HashSet::new();

    for raw_line in cleaned.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // Skip decorative separator lines like "------" or "======"
        if line
            .chars()
            .all(|c| matches!(c, '-' | '=' | '─' | '━' | ' '))
        {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 2 {
            continue;
        }
        let provider = cols[0];
        let model = cols[1];

        // Skip table header row
        if provider.eq_ignore_ascii_case("provider") && model.eq_ignore_ascii_case("model") {
            continue;
        }
        // Skip informational/error messages that don't look like provider/model rows
        if provider.ends_with(':') || provider.starts_with('[') {
            continue;
        }

        let id = format!("{provider}/{model}");
        if seen.insert(id.clone()) {
            models.push(id);
        }
    }

    models
}

fn strip_ansi_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    struct TempDir(PathBuf);

    #[cfg(unix)]
    impl TempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "ti-cli-probe-{}-{}-{}",
                label,
                std::process::id(),
                horsie_core::new_id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    #[cfg(unix)]
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn write_fake_exec(path: &Path, executable: bool) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, "#!/bin/sh\necho ok\n").expect("write fake bin");
        let mode = if executable { 0o755 } else { 0o644 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .expect("set permissions");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_cli_binary_prefers_explicit_override_and_expands_tilde() {
        let tmp = TempDir::new("override");
        let home = tmp.path();
        let bin_dir = home.join("custom-bin");
        std::fs::create_dir_all(&bin_dir).expect("mkdir");
        let override_bin = bin_dir.join("my-claude");
        write_fake_exec(&override_bin, true);

        let resolved =
            resolve_cli_binary_with("~/custom-bin/my-claude", "claude", &[], &[], Some(home));
        assert_eq!(resolved, Some(override_bin.clone()));

        // Missing explicit override does NOT silently fall back to PATH
        let path_dir = home.join("path-bin");
        std::fs::create_dir_all(&path_dir).expect("mkdir");
        write_fake_exec(&path_dir.join("claude"), true);
        let missing = resolve_cli_binary_with(
            "/nonexistent/custom/claude",
            "claude",
            &[path_dir],
            &[],
            Some(home),
        );
        assert_eq!(missing, None);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_cli_binary_searches_path_then_extra_dirs_and_skips_non_executables() {
        let tmp = TempDir::new("search");
        let path_dir = tmp.path().join("path");
        let extra_dir = tmp.path().join("extra");
        std::fs::create_dir_all(&path_dir).expect("mkdir");
        std::fs::create_dir_all(&extra_dir).expect("mkdir");

        // Non-executable file in PATH should be skipped in favor of executable in extra_dir
        write_fake_exec(&path_dir.join("pi"), false);
        let extra_pi = extra_dir.join("pi");
        write_fake_exec(&extra_pi, true);

        let resolved = resolve_cli_binary_with(
            "",
            "pi",
            std::slice::from_ref(&path_dir),
            std::slice::from_ref(&extra_dir),
            None,
        );
        assert_eq!(resolved, Some(extra_pi));

        // Bare default name ("pi") also triggers auto-detection
        let resolved_bare = resolve_cli_binary_with("pi", "pi", &[path_dir], &[extra_dir], None);
        assert!(resolved_bare.is_some());
    }

    /// A Linux desktop launch has no login-shell PATH: the agent CLIs must still be found in
    /// `~/.local/bin`, `~/.npm-global/bin`, nvm's version dirs and the system dirs, and files
    /// without the executable bit are skipped (#HorsieDev/213).
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_discovery_finds_clis_in_user_npm_and_nvm_dirs_without_login_shell() {
        let tmp = TempDir::new("linux-dirs");
        let home = tmp.path();
        let nvm = home.join(".nvm");

        let dirs = linux_cli_extra_dirs(Some(home), Some(&nvm));
        for expected in [
            home.join(".local/bin"),
            home.join(".npm-global/bin"),
            home.join(".claude/local"),
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/usr/bin"),
        ] {
            assert!(dirs.contains(&expected), "missing {}", expected.display());
        }
        // No home: only system dirs, no nvm.
        let no_home = linux_cli_extra_dirs(None, None);
        assert!(
            no_home
                .iter()
                .all(|d| d.is_absolute() && !d.starts_with(home))
        );

        let local_bin = home.join(".local/bin");
        let npm_global = home.join(".npm-global/bin");
        let nvm_old = nvm.join("versions/node/v18.20.0/bin");
        let nvm_new = nvm.join("versions/node/v22.3.0/bin");
        for dir in [&local_bin, &npm_global, &nvm_old, &nvm_new] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        // A version dir without `bin` and a non-version alias are ignored.
        std::fs::create_dir_all(nvm.join("versions/node/v99.0.0")).expect("mkdir");
        std::fs::create_dir_all(nvm.join("versions/node/default/bin")).expect("mkdir");

        write_fake_exec(&local_bin.join("pi"), true);
        write_fake_exec(&npm_global.join("codex"), true);
        write_fake_exec(&nvm_old.join("claude"), true);
        write_fake_exec(&nvm_new.join("claude"), true);
        // Not executable in ~/.local/bin; the nvm copy wins.
        write_fake_exec(&local_bin.join("agy"), false);
        write_fake_exec(&nvm_old.join("agy"), true);

        let dirs = linux_cli_extra_dirs(Some(home), Some(&nvm));
        let nvm_dirs: Vec<_> = dirs.iter().filter(|d| d.starts_with(&nvm)).collect();
        assert_eq!(nvm_dirs, vec![&nvm_new, &nvm_old], "newest nvm first");

        let resolve = |name: &str| resolve_cli_binary_with("", name, &[], &dirs, Some(home));
        assert_eq!(resolve("pi"), Some(local_bin.join("pi")));
        assert_eq!(resolve("codex"), Some(npm_global.join("codex")));
        assert_eq!(resolve("claude"), Some(nvm_new.join("claude")));
        assert_eq!(resolve("agy"), Some(nvm_old.join("agy")));
        assert_eq!(resolve("not-installed-cli"), None);

        // A missing nvm dir contributes nothing.
        assert!(nvm_version_bins(Some(&home.join("no-nvm"))).is_empty());
        assert!(nvm_version_bins(None).is_empty());
    }

    /// nvm's default (`alias/default`, possibly through `lts/*`) comes before newer installs,
    /// and the CLI's own bin dir leads the child PATH.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_nvm_default_alias_leads_and_cli_dir_goes_first_on_child_path() {
        let tmp = TempDir::new("nvm-default");
        let nvm = tmp.path().join(".nvm");
        let v18 = nvm.join("versions/node/v18.20.0/bin");
        let v20 = nvm.join("versions/node/v20.11.1/bin");
        let v22 = nvm.join("versions/node/v22.3.0/bin");
        for dir in [&v18, &v20, &v22] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        let alias = nvm.join("alias");
        std::fs::create_dir_all(alias.join("lts")).expect("mkdir");

        // No alias: newest first.
        assert_eq!(nvm_version_bins(Some(&nvm)), vec![v22.clone(), v20.clone(), v18.clone()]);
        // Exact and prefix versions.
        std::fs::write(alias.join("default"), "v18.20.0\n").expect("write");
        assert_eq!(nvm_version_bins(Some(&nvm))[0], v18);
        std::fs::write(alias.join("default"), "20").expect("write");
        assert_eq!(nvm_version_bins(Some(&nvm)), vec![v20.clone(), v22.clone(), v18.clone()]);
        // Through alias files, as `nvm alias default lts/*` writes them.
        std::fs::write(alias.join("default"), "lts/*").expect("write");
        std::fs::write(alias.join("lts/*"), "lts/iron").expect("write");
        std::fs::write(alias.join("lts/iron"), "v20.11.1").expect("write");
        assert_eq!(nvm_version_bins(Some(&nvm))[0], v20);
        // `node` = newest; an uninstalled version falls back to newest first.
        std::fs::write(alias.join("default"), "node").expect("write");
        assert_eq!(nvm_version_bins(Some(&nvm))[0], v22);
        std::fs::write(alias.join("default"), "16").expect("write");
        assert_eq!(nvm_version_bins(Some(&nvm))[0], v22);

        assert!(nvm_alias_matches("22", &[22, 3, 0]));
        assert!(nvm_alias_matches("v22.3", &[22, 3, 0]));
        assert!(!nvm_alias_matches("2", &[22, 3, 0]));
        assert!(!nvm_alias_matches("lts/iron", &[20, 11, 1]));

        let cli = v18.join("claude");
        write_fake_exec(&cli, true);
        let path = enriched_cli_path_for(&cli).expect("path");
        let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
        assert_eq!(dirs[0], v18, "the CLI's own dir comes first");
        assert_eq!(dirs.iter().filter(|d| **d == v18).count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_cli_binary_preserves_shim_symlink_path() {
        let tmp = TempDir::new("symlink");
        let target = tmp.path().join("mise");
        write_fake_exec(&target, true);
        let shim_dir = tmp.path().join("shims");
        std::fs::create_dir_all(&shim_dir).expect("mkdir");
        let shim = shim_dir.join("pi");
        std::os::unix::fs::symlink(&target, &shim).expect("symlink");

        let resolved = resolve_cli_binary_with("", "pi", &[], &[shim_dir], None);
        assert_eq!(resolved, Some(shim));
    }

    #[test]
    fn parse_claude_and_pi_versions() {
        assert_eq!(
            parse_claude_version("2.1.354 (Claude Code)\n"),
            Some("2.1.354".to_string())
        );
        assert_eq!(
            parse_claude_version("v2.0.1-beta.1 (Claude Code)"),
            Some("2.0.1-beta.1".to_string())
        );
        assert_eq!(parse_pi_version("1.9.1\n"), Some("1.9.1".to_string()));
        assert_eq!(
            parse_pi_version("\x1b[32m1.9.1\x1b[0m\n"),
            Some("1.9.1".to_string())
        );
        assert_eq!(parse_pi_version("   \n  "), None);
    }

    #[test]
    fn discover_claude_models_merges_settings_model_without_duplicates() {
        let (models, def) = discover_claude_models_from_settings(None);
        assert_eq!(models, vec!["sonnet", "opus", "haiku"]);
        assert_eq!(def, None);

        let (models, def) =
            discover_claude_models_from_settings(Some(r#"{"model": "claude-opus-4-6"}"#));
        assert_eq!(models, vec!["sonnet", "opus", "haiku", "claude-opus-4-6"]);
        assert_eq!(def.as_deref(), Some("claude-opus-4-6"));

        let (models, def) = discover_claude_models_from_settings(Some(r#"{"model": "opus"}"#));
        assert_eq!(models, vec!["sonnet", "opus", "haiku"]);
        assert_eq!(def.as_deref(), Some("opus"));
    }

    #[test]
    fn parse_pi_list_models_parses_real_tabular_output() {
        let sample = "\
provider          model                                           context  max-out  thinking  images
anthropic-vertex  claude-sonnet-4-6                               1M       128K     yes       yes   
google-vertex     gemini-3-flash-preview                          1.0M     65.5K    yes       yes   
lmstudio          qwen3.5-27b-claude-4.6-opus-distilled-mlx@4bit  128K     16.4K    yes       no    
anthropic-vertex  claude-sonnet-4-6                               1M       128K     yes       yes   
";
        let models = parse_pi_list_models(sample);
        assert_eq!(
            models,
            vec![
                "anthropic-vertex/claude-sonnet-4-6",
                "google-vertex/gemini-3-flash-preview",
                "lmstudio/qwen3.5-27b-claude-4.6-opus-distilled-mlx@4bit",
            ]
        );
    }

    #[test]
    fn parse_pi_list_models_handles_ansi_and_separators() {
        let sample = "\x1b[1mprovider  model  context\x1b[0m\n--------  -----  -------\nopenai    gpt-5  400K\n";
        assert_eq!(parse_pi_list_models(sample), vec!["openai/gpt-5"]);
    }

    #[test]
    fn parse_agy_version_and_models_and_search_dirs() {
        assert_eq!(parse_agy_version("1.6.4\n"), Some("1.6.4".to_string()));
        assert_eq!(
            parse_agy_version("\x1b[32m1.6.4\x1b[0m\n"),
            Some("1.6.4".to_string())
        );
        let sample = "\x1b[2mFetching available models...\x1b[0m\n\
                      gemini-4-neon-high\tGemini Neon (High)\n\
                      gemini-4-helium-high\tGemini Helium (High)\n\
                      gemini-4-neon-high\tGemini Neon (High)\n";
        assert_eq!(
            parse_agy_models(sample),
            vec!["gemini-4-neon-high", "gemini-4-helium-high"]
        );

        let home = Path::new("/Users/tester");
        let dirs = common_cli_search_dirs(Some(home));
        assert!(dirs.contains(&home.join(".local/bin")));
        assert!(dirs.contains(&home.join(".antigravity/antigravity/bin")));
        assert!(dirs.contains(&home.join(".antigravity/bin")));
        assert!(dirs.contains(&home.join(".gemini/antigravity-cli/bin")));
    }

    #[cfg(unix)]
    fn write_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, body).expect("write script");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    /// Fake `node` that prints a marker plus the launcher script path it was invoked with.
    #[cfg(unix)]
    fn write_fake_node(bin_dir: &Path, marker: &str) {
        write_script(
            &bin_dir.join("node"),
            &format!("#!/bin/sh\necho \"{marker} $1\"\n"),
        );
    }

    #[test]
    fn parse_version_dir_handles_prefixes_and_rejects_aliases() {
        assert_eq!(parse_version_dir("v24.22.1"), Some(vec![24, 22, 1]));
        assert_eq!(parse_version_dir("22.3.0"), Some(vec![22, 3, 0]));
        assert_eq!(parse_version_dir("latest"), None);
        assert_eq!(parse_version_dir("lts-iron"), None);
        assert_eq!(parse_version_dir(""), None);
    }

    #[cfg(unix)]
    #[test]
    fn node_runtime_dirs_picks_pi_node_and_newest_nvm_and_skips_missing() {
        let tmp = TempDir::new("node-dirs");
        let home = tmp.path();
        assert!(node_runtime_dirs(Some(home)).is_empty());
        assert!(node_runtime_dirs(None).is_empty());

        let nvm = home.join(".nvm/versions/node");
        for v in ["v9.11.2", "v24.22.1", "v18.20.0"] {
            std::fs::create_dir_all(nvm.join(v).join("bin")).expect("mkdir");
        }
        std::fs::create_dir_all(nvm.join("v99.0.0")).expect("mkdir without bin");
        let pi_node = home.join(".local/share/pi-node/current/bin");
        std::fs::create_dir_all(&pi_node).expect("mkdir");
        let mise = home.join(".local/share/mise/installs/node");
        std::fs::create_dir_all(mise.join("22.3.0/bin")).expect("mkdir");
        std::fs::create_dir_all(mise.join("latest/bin")).expect("mkdir");

        let dirs = node_runtime_dirs(Some(home));
        assert_eq!(
            dirs,
            vec![pi_node, nvm.join("v24.22.1/bin"), mise.join("22.3.0/bin")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn enriched_cli_path_preserves_existing_order_and_dedups() {
        let tmp = TempDir::new("enriched");
        let home = tmp.path();
        let local_bin = home.join(".local/bin");
        let nvm_bin = home.join(".nvm/versions/node/v24.0.0/bin");
        std::fs::create_dir_all(&local_bin).expect("mkdir");
        std::fs::create_dir_all(&nvm_bin).expect("mkdir");

        let existing = std::env::join_paths([PathBuf::from("/custom/first"), local_bin.clone()])
            .expect("join");
        let merged = enriched_cli_path_with(Some(&existing), Some(home)).expect("merged");
        let dirs: Vec<PathBuf> = std::env::split_paths(&merged).collect();

        assert_eq!(dirs[0], PathBuf::from("/custom/first"));
        assert_eq!(dirs[1], local_bin);
        assert_eq!(dirs.iter().filter(|d| **d == local_bin).count(), 1);
        assert!(dirs.contains(&nvm_bin));
        // Missing optional dirs are not appended.
        assert!(!dirs.contains(&home.join(".bun/bin")));
        assert!(!dirs.contains(&home.join(".local/share/pi-node/current/bin")));

        // No inherited PATH still yields the discovered dirs.
        let merged = enriched_cli_path_with(None, Some(home)).expect("merged");
        assert!(std::env::split_paths(&merged).any(|d| d == nvm_bin));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn env_node_launcher_runs_with_node_only_under_nvm_or_pi_node() {
        let tmp = TempDir::new("env-node");
        let empty_path_dir = tmp.path().join("empty-bin");
        std::fs::create_dir_all(&empty_path_dir).expect("mkdir");
        let launcher = tmp.path().join("app/bin/pi");
        write_script(&launcher, "#!/usr/bin/env node\nconsole.log('1.12.0');\n");

        // Without any node on PATH, `env` fails and the stderr is surfaced.
        let err = run_cli_capture_with_path(
            &launcher,
            &["--version"],
            CLI_PROBE_TIMEOUT,
            Some(empty_path_dir.as_os_str()),
        )
        .await
        .expect_err("node is not reachable");
        assert!(err.contains("node"), "unexpected error: {err}");

        // node only under nvm.
        let nvm_home = tmp.path().join("home-nvm");
        write_fake_node(
            &nvm_home.join(".nvm/versions/node/v24.22.1/bin"),
            "nvm-node",
        );
        let path = merge_path_dirs(
            Some(empty_path_dir.as_os_str()),
            &node_runtime_dirs(Some(&nvm_home)),
        )
        .expect("path");
        let out =
            run_cli_capture_with_path(&launcher, &["--version"], CLI_PROBE_TIMEOUT, Some(&path))
                .await
                .expect("launcher runs via nvm node");
        assert!(out.starts_with("nvm-node "), "unexpected output: {out}");
        assert!(out.contains(launcher.to_str().expect("utf8")));

        // node only in Pi's bundled pi-node dir, which takes priority over nvm.
        let pi_home = tmp.path().join("home-pi");
        write_fake_node(&pi_home.join(".local/share/pi-node/current/bin"), "pi-node");
        write_fake_node(&pi_home.join(".nvm/versions/node/v24.22.1/bin"), "nvm-node");
        let path = merge_path_dirs(
            Some(empty_path_dir.as_os_str()),
            &node_runtime_dirs(Some(&pi_home)),
        )
        .expect("path");
        let out =
            run_cli_capture_with_path(&launcher, &["--version"], CLI_PROBE_TIMEOUT, Some(&path))
                .await
                .expect("launcher runs via pi-node");
        assert!(out.starts_with("pi-node "), "unexpected output: {out}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn env_node_launcher_version_failure_reports_path_and_stderr() {
        let tmp = TempDir::new("env-node-fail");
        let home = tmp.path().join("home");
        let node_bin = home.join(".nvm/versions/node/v24.22.1/bin");
        write_script(
            &node_bin.join("node"),
            "#!/bin/sh\necho 'SyntaxError: unsupported engine' >&2\nexit 1\n",
        );
        let launcher = tmp.path().join("app/bin/pi");
        write_script(&launcher, "#!/usr/bin/env node\n");

        let path = merge_path_dirs(None, &node_runtime_dirs(Some(&home))).expect("path");
        let err =
            run_cli_capture_with_path(&launcher, &["--version"], CLI_PROBE_TIMEOUT, Some(&path))
                .await
                .expect_err("version check fails");
        assert_eq!(err, "SyntaxError: unsupported engine");

        let msg = version_check_failed_message("pi", &launcher, &err);
        assert_eq!(
            msg,
            format!(
                "Found 'pi' at {}, but `pi --version` failed: SyntaxError: unsupported engine",
                launcher.display()
            )
        );
    }
}
