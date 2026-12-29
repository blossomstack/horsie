use std::collections::HashSet;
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
    let extra_dirs = common_cli_search_dirs(home.as_deref());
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
    dirs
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
pub async fn run_cli_capture(
    binary: &Path,
    args: &[&str],
    timeout: Duration,
) -> std::result::Result<String, String> {
    let mut cmd = Command::new(binary);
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
}
