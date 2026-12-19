use std::path::{Component, Path, PathBuf};
use std::sync::RwLock;

/// Environment variable overriding the Jarvis data directory (default: `~/.jarvis`).
pub const DATA_DIR_ENV: &str = "JARVIS_DATA_DIR";

/// Environment variable overriding the Jarvis main window title (default: `"Jarvis"`).
pub const WINDOW_TITLE_ENV: &str = "JARVIS_WINDOW_TITLE";

/// Default main window title when neither `--window-title` nor `JARVIS_WINDOW_TITLE` is set.
pub const DEFAULT_WINDOW_TITLE: &str = "Jarvis";

static CONFIGURED_DATA_DIR: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Resolved per-instance launch configuration (data directory + window title).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceConfig {
    pub data_dir: PathBuf,
    pub window_title: String,
}

impl InstanceConfig {
    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("jarvis.db")
    }

    pub fn settings_path(&self) -> PathBuf {
        self.data_dir.join("settings.json")
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.data_dir.join("sessions")
    }

    pub fn spaces_dir(&self) -> PathBuf {
        self.data_dir.join("spaces")
    }

    pub fn bots_dir(&self) -> PathBuf {
        self.data_dir.join("bots")
    }

    pub fn attachments_dir(&self) -> PathBuf {
        self.data_dir.join("attachments")
    }
}

/// Raw CLI overrides extracted from command-line arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliOverrides {
    pub data_dir: Option<String>,
    pub window_title: Option<String>,
}

/// Parses `--data-dir` and `--window-title` (both `--flag value` and `--flag=value` forms)
/// from command-line arguments (excluding `argv[0]`).
///
/// Unknown flags and standard OS flags (such as macOS `-psn_...` when launched via Finder/open)
/// are silently ignored so startup never crashes on unrecognized arguments.
pub fn parse_cli_overrides<I, S>(args: I) -> CliOverrides
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut overrides = CliOverrides::default();
    let mut iter = args.into_iter();

    while let Some(raw_arg) = iter.next() {
        let arg = raw_arg.as_ref();
        if arg == "--" {
            break;
        }
        if arg == "--data-dir" {
            if let Some(val) = iter.next() {
                let val = val.as_ref().trim();
                if !val.is_empty() {
                    overrides.data_dir = Some(val.to_string());
                }
            }
        } else if let Some(val) = arg.strip_prefix("--data-dir=") {
            let val = val.trim();
            if !val.is_empty() {
                overrides.data_dir = Some(val.to_string());
            }
        } else if arg == "--window-title" {
            if let Some(val) = iter.next() {
                let val = val.as_ref().trim();
                if !val.is_empty() {
                    overrides.window_title = Some(val.to_string());
                }
            }
        } else if let Some(val) = arg.strip_prefix("--window-title=") {
            let val = val.trim();
            if !val.is_empty() {
                overrides.window_title = Some(val.to_string());
            }
        }
    }

    overrides
}

fn current_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !path.is_absolute() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Expands leading `~` / `~/` (or `~\`) and resolves relative paths against `current_dir`,
/// then lexically normalizes `.` and `..` components without requiring the path to exist yet.
pub fn expand_and_normalize_path(
    raw: &str,
    home_dir: Option<&Path>,
    current_dir: Option<&Path>,
) -> PathBuf {
    let trimmed = raw.trim();
    let expanded = if trimmed == "~" {
        home_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("~"))
    } else if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        if let Some(home) = home_dir {
            home.join(rest)
        } else {
            PathBuf::from(trimmed)
        }
    } else {
        PathBuf::from(trimmed)
    };

    let absolute = if expanded.is_absolute() {
        expanded
    } else if let Some(cwd) = current_dir {
        cwd.join(expanded)
    } else {
        expanded
    };

    normalize_lexical(&absolute)
}

/// Pure data-directory resolution with explicit inputs (ideal for unit tests).
///
/// Precedence: `cli_data_dir` > `env_data_dir` > `<home_dir>/.jarvis` (or `./.jarvis`).
pub fn resolve_data_dir_with(
    cli_data_dir: Option<&str>,
    env_data_dir: Option<&str>,
    home_dir: Option<&Path>,
    current_dir: Option<&Path>,
) -> PathBuf {
    let selected = cli_data_dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| env_data_dir.map(str::trim).filter(|s| !s.is_empty()));

    if let Some(raw) = selected {
        return expand_and_normalize_path(raw, home_dir, current_dir);
    }

    let default_base = home_dir
        .map(Path::to_path_buf)
        .or_else(|| current_dir.map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    normalize_lexical(&default_base.join(".jarvis"))
}

/// Resolves the Jarvis data directory using optional CLI override, `JARVIS_DATA_DIR`,
/// and default `~/.jarvis`.
pub fn resolve_data_dir(cli_data_dir: Option<&str>) -> PathBuf {
    let env_val = std::env::var(DATA_DIR_ENV).ok();
    let home = current_home_dir();
    let cwd = std::env::current_dir().ok();
    resolve_data_dir_with(
        cli_data_dir,
        env_val.as_deref(),
        home.as_deref(),
        cwd.as_deref(),
    )
}

/// Pure window-title resolution with explicit inputs.
///
/// Precedence: `cli_window_title` > `env_window_title` > `"Jarvis"`.
pub fn resolve_window_title_with(
    cli_window_title: Option<&str>,
    env_window_title: Option<&str>,
) -> String {
    cli_window_title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| env_window_title.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or(DEFAULT_WINDOW_TITLE)
        .to_string()
}

/// Resolves the Jarvis main window title using optional CLI override, `JARVIS_WINDOW_TITLE`,
/// and default `"Jarvis"`.
pub fn resolve_window_title(cli_window_title: Option<&str>) -> String {
    let env_val = std::env::var(WINDOW_TITLE_ENV).ok();
    resolve_window_title_with(cli_window_title, env_val.as_deref())
}

/// Pure instance configuration resolution from CLI args + env values + home/cwd.
pub fn resolve_instance_config_with<I, S>(
    args: I,
    env_data_dir: Option<&str>,
    env_window_title: Option<&str>,
    home_dir: Option<&Path>,
    current_dir: Option<&Path>,
) -> InstanceConfig
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let overrides = parse_cli_overrides(args);
    let data_dir = resolve_data_dir_with(
        overrides.data_dir.as_deref(),
        env_data_dir,
        home_dir,
        current_dir,
    );
    let window_title = resolve_window_title_with(
        overrides.window_title.as_deref(),
        env_window_title,
    );
    InstanceConfig {
        data_dir,
        window_title,
    }
}

/// Resolves the current process's `InstanceConfig` from `std::env::args()` and environment variables.
pub fn resolve_instance_config() -> InstanceConfig {
    let env_data_dir = std::env::var(DATA_DIR_ENV).ok();
    let env_window_title = std::env::var(WINDOW_TITLE_ENV).ok();
    let home = current_home_dir();
    let cwd = std::env::current_dir().ok();
    resolve_instance_config_with(
        std::env::args().skip(1),
        env_data_dir.as_deref(),
        env_window_title.as_deref(),
        home.as_deref(),
        cwd.as_deref(),
    )
}

/// Sets the process-wide active Jarvis data directory (called once at app startup).
pub fn set_data_dir(path: PathBuf) {
    let mut guard = CONFIGURED_DATA_DIR
        .write()
        .expect("data_dir lock poisoned");
    *guard = Some(path);
}

/// Returns the active Jarvis data directory for this process.
///
/// Precedence:
/// 1. Explicitly configured process data directory (`set_data_dir`, e.g. from `--data-dir`)
/// 2. `JARVIS_DATA_DIR` environment variable
/// 3. Default `~/.jarvis`
pub fn data_dir() -> PathBuf {
    if let Some(configured) = CONFIGURED_DATA_DIR
        .read()
        .expect("data_dir lock poisoned")
        .clone()
    {
        return configured;
    }
    resolve_data_dir(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_dir_precedence_cli_over_env_over_default() {
        let home = Path::new("/Users/tester");
        let cwd = Path::new("/Users/tester/work");

        // Default -> ~/.jarvis
        let cfg = resolve_instance_config_with(
            Vec::<&str>::new(),
            None,
            None,
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.data_dir, PathBuf::from("/Users/tester/.jarvis"));
        assert_eq!(cfg.window_title, "Jarvis");

        // Env overrides default
        let cfg = resolve_instance_config_with(
            Vec::<&str>::new(),
            Some("/tmp/jarvis-env"),
            None,
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/jarvis-env"));

        // CLI (--data-dir <path>) overrides env
        let cfg = resolve_instance_config_with(
            ["--data-dir", "/tmp/jarvis-cli"],
            Some("/tmp/jarvis-env"),
            None,
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/jarvis-cli"));

        // CLI (--data-dir=<path>) overrides env
        let cfg = resolve_instance_config_with(
            ["--data-dir=/tmp/jarvis-eq"],
            Some("/tmp/jarvis-env"),
            None,
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/jarvis-eq"));
    }

    #[test]
    fn window_title_precedence_cli_over_env_over_default() {
        let home = Path::new("/Users/tester");
        let cwd = Path::new("/Users/tester/work");

        // Default -> "Jarvis"
        let cfg = resolve_instance_config_with(
            Vec::<&str>::new(),
            None,
            None,
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.window_title, "Jarvis");

        // Env overrides default
        let cfg = resolve_instance_config_with(
            Vec::<&str>::new(),
            None,
            Some("Jarvis [ENV]"),
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.window_title, "Jarvis [ENV]");

        // CLI (--window-title <title>) overrides env
        let cfg = resolve_instance_config_with(
            ["--window-title", "Jarvis [TEST]"],
            None,
            Some("Jarvis [ENV]"),
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.window_title, "Jarvis [TEST]");

        // CLI (--window-title=<title>) overrides env
        let cfg = resolve_instance_config_with(
            ["--window-title=Jarvis [EQ]"],
            None,
            Some("Jarvis [ENV]"),
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.window_title, "Jarvis [EQ]");

        // Empty/whitespace env falls back to default
        let cfg = resolve_instance_config_with(
            Vec::<&str>::new(),
            Some("   "),
            Some("   "),
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.data_dir, PathBuf::from("/Users/tester/.jarvis"));
        assert_eq!(cfg.window_title, "Jarvis");
    }

    #[test]
    fn tilde_expansion_and_relative_path_normalization() {
        let home = Path::new("/Users/tester");
        let cwd = Path::new("/Users/tester/projects/jarvis");

        assert_eq!(
            resolve_data_dir_with(Some("~"), None, Some(home), Some(cwd)),
            PathBuf::from("/Users/tester")
        );
        assert_eq!(
            resolve_data_dir_with(Some("~/.jarvis-test"), None, Some(home), Some(cwd)),
            PathBuf::from("/Users/tester/.jarvis-test")
        );
        assert_eq!(
            resolve_data_dir_with(Some("./tmp/../isolated/./data"), None, Some(home), Some(cwd)),
            PathBuf::from("/Users/tester/projects/jarvis/isolated/data")
        );
        assert_eq!(
            resolve_data_dir_with(None, Some("~/env-dir/../env-isolated"), Some(home), Some(cwd)),
            PathBuf::from("/Users/tester/env-isolated")
        );
    }

    #[test]
    fn ignores_unknown_and_macos_psn_flags_gracefully() {
        let home = Path::new("/Users/tester");
        let cwd = Path::new("/Users/tester");

        let cfg = resolve_instance_config_with(
            [
                "-psn_0_123456",
                "-AppleLanguages",
                "(en)",
                "--unknown-flag",
                "--data-dir",
                "/tmp/isolated",
                "--another=foo",
                "--window-title=Jarvis [TEST]",
            ],
            None,
            None,
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/isolated"));
        assert_eq!(cfg.window_title, "Jarvis [TEST]");

        // Trailing --data-dir with no value does not panic
        let cfg = resolve_instance_config_with(
            ["-psn_0_999999", "--data-dir"],
            Some("/tmp/from-env"),
            None,
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/from-env"));
    }

    #[test]
    fn derived_paths_are_scoped_under_data_dir() {
        let cfg = InstanceConfig {
            data_dir: PathBuf::from("/tmp/jarvis-isolated"),
            window_title: "Jarvis [TEST]".to_string(),
        };
        assert_eq!(cfg.db_path(), PathBuf::from("/tmp/jarvis-isolated/jarvis.db"));
        assert_eq!(
            cfg.settings_path(),
            PathBuf::from("/tmp/jarvis-isolated/settings.json")
        );
        assert_eq!(
            cfg.sessions_dir(),
            PathBuf::from("/tmp/jarvis-isolated/sessions")
        );
        assert_eq!(
            cfg.spaces_dir(),
            PathBuf::from("/tmp/jarvis-isolated/spaces")
        );
        assert_eq!(cfg.bots_dir(), PathBuf::from("/tmp/jarvis-isolated/bots"));
        assert_eq!(
            cfg.attachments_dir(),
            PathBuf::from("/tmp/jarvis-isolated/attachments")
        );
    }
}
