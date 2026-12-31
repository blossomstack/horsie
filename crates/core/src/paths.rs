use std::path::{Component, Path, PathBuf};
use std::sync::RwLock;

/// Environment variable overriding the Horsie data directory (default: `~/.horsie`).
pub const DATA_DIR_ENV: &str = "HORSIE_DATA_DIR";

/// Legacy environment variable fallback for the data directory (`TI_DATA_DIR`).
pub const LEGACY_DATA_DIR_ENV: &str = "TI_DATA_DIR";

/// Environment variable overriding the Horsie main window title (default: `"Horsie"`).
pub const WINDOW_TITLE_ENV: &str = "HORSIE_WINDOW_TITLE";

/// Legacy environment variable fallback for the main window title (`TI_WINDOW_TITLE`).
pub const LEGACY_WINDOW_TITLE_ENV: &str = "TI_WINDOW_TITLE";

/// Default main window title when neither `--window-title` nor `HORSIE_WINDOW_TITLE` is set.
pub const DEFAULT_WINDOW_TITLE: &str = "Horsie";

/// Canonical SQLite database filename inside `<data_dir>`.
pub const DB_FILENAME: &str = "horsie.db";

/// Legacy SQLite database filename used by pre-rebrand Ti Agent data directories.
pub const LEGACY_DB_FILENAME: &str = "ti.db";

/// Filename storing the running Horsie instance PID inside `<data_dir>`.
pub const PID_FILENAME: &str = "horsie.pid";

/// Filename used to signal an idle-aware graceful shutdown inside `<data_dir>`.
pub const SHUTDOWN_REQUEST_FILENAME: &str = "horsie.shutdown";

static CONFIGURED_DATA_DIR: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Resolved per-instance launch configuration (data directory + window title).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceConfig {
    pub data_dir: PathBuf,
    pub window_title: String,
}

impl InstanceConfig {
    pub fn db_path(&self) -> PathBuf {
        resolve_db_path(&self.data_dir)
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

    pub fn pid_path(&self) -> PathBuf {
        pid_file_path(&self.data_dir)
    }

    pub fn shutdown_request_path(&self) -> PathBuf {
        shutdown_request_path(&self.data_dir)
    }
}

/// Resolves the SQLite database path inside `data_dir`.
///
/// Uses `horsie.db` by default, falling back to `ti.db` only when `horsie.db` does not exist
/// yet and a legacy `ti.db` is already present in `data_dir`.
pub fn resolve_db_path(data_dir: &Path) -> PathBuf {
    let canonical = data_dir.join(DB_FILENAME);
    if canonical.exists() {
        return canonical;
    }
    let legacy = data_dir.join(LEGACY_DB_FILENAME);
    if legacy.exists() {
        return legacy;
    }
    canonical
}

/// Returns `<data_dir>/horsie.pid`.
pub fn pid_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join(PID_FILENAME)
}

/// Returns `<data_dir>/ti.shutdown`.
pub fn shutdown_request_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SHUTDOWN_REQUEST_FILENAME)
}

/// Writes `pid` to `<data_dir>/ti.pid`, creating `data_dir` if necessary.
pub fn write_pid_file(data_dir: &Path, pid: u32) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(data_dir)?;
    let path = pid_file_path(data_dir);
    std::fs::write(&path, format!("{pid}\n"))?;
    Ok(path)
}

/// Reads the PID from `<data_dir>/ti.pid`, if present and valid.
pub fn read_pid_file(data_dir: &Path) -> Option<u32> {
    let raw = std::fs::read_to_string(pid_file_path(data_dir)).ok()?;
    raw.trim().parse::<u32>().ok()
}

/// Removes `<data_dir>/ti.pid` only if it currently contains `expected_pid`,
/// preventing an exiting instance from clobbering a newly started instance's PID file.
pub fn remove_pid_file(data_dir: &Path, expected_pid: u32) {
    if read_pid_file(data_dir) == Some(expected_pid) {
        let _ = std::fs::remove_file(pid_file_path(data_dir));
    }
}

/// Returns `true` if `<data_dir>/ti.shutdown` exists and targets `current_pid`
/// (either empty file or matching PID). Requests targeting a different PID are ignored.
pub fn has_graceful_shutdown_request(data_dir: &Path, current_pid: u32) -> bool {
    let path = shutdown_request_path(data_dir);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return true;
    }
    trimmed
        .parse::<u32>()
        .map(|target_pid| target_pid == current_pid)
        .unwrap_or(false)
}

/// Removes `<data_dir>/ti.shutdown` if present.
pub fn clear_graceful_shutdown_request(data_dir: &Path) {
    let _ = std::fs::remove_file(shutdown_request_path(data_dir));
}

/// Lock file whose OS lock marks the data dir as owned by one running app.
pub const INSTANCE_LOCK_FILENAME: &str = "horsie.lock";

/// Written by a second launch to ask the running instance to show its window.
pub const SHOW_REQUEST_FILENAME: &str = "horsie.show";

/// Test hook (only read with `HORSIE_TEST_HOOKS=1`): a tray command name to run, as if picked
/// from the tray menu.
pub const TRAY_COMMAND_REQUEST_FILENAME: &str = "horsie.tray-command";

/// Exclusive OS lock on `<data_dir>/horsie.lock`, held for the life of the app so two
/// processes never share one data dir (#HorsieDev/213). It is an advisory `flock` on Unix and
/// a `LockFileEx` lock on Windows, so the OS releases it when the process exits or crashes:
/// a stale lock file never blocks the next launch. The PID file stays a plain readable file.
#[derive(Debug)]
pub struct InstanceLock {
    _file: std::fs::File,
}

impl InstanceLock {
    /// Takes the lock, or returns `Ok(None)` when another process holds it.
    pub fn try_acquire(data_dir: &Path) -> std::io::Result<Option<Self>> {
        std::fs::create_dir_all(data_dir)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(data_dir.join(INSTANCE_LOCK_FILENAME))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(err)) => Err(err),
        }
    }
}

/// Asks the instance that owns `data_dir` to show its main window.
pub fn request_show(data_dir: &Path) -> std::io::Result<()> {
    std::fs::write(data_dir.join(SHOW_REQUEST_FILENAME), b"")
}

/// Consumes a pending show request; `true` when there was one.
pub fn take_show_request(data_dir: &Path) -> bool {
    std::fs::remove_file(data_dir.join(SHOW_REQUEST_FILENAME)).is_ok()
}

/// Consumes a pending test-hook tray command (see [`TRAY_COMMAND_REQUEST_FILENAME`]).
pub fn take_tray_command_request(data_dir: &Path) -> Option<String> {
    let path = data_dir.join(TRAY_COMMAND_REQUEST_FILENAME);
    let raw = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    Some(raw.trim().to_string())
}

/// RAII guard that records the current process PID in `<data_dir>/ti.pid` on startup,
/// clears any stale `<data_dir>/ti.shutdown` marker, and removes the PID file on drop.
#[derive(Debug)]
pub struct InstancePidGuard {
    data_dir: PathBuf,
    pid: u32,
}

impl InstancePidGuard {
    pub fn acquire(data_dir: impl Into<PathBuf>) -> std::io::Result<Self> {
        let data_dir = data_dir.into();
        let pid = std::process::id();
        clear_graceful_shutdown_request(&data_dir);
        write_pid_file(&data_dir, pid)?;
        Ok(Self { data_dir, pid })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn pid_path(&self) -> PathBuf {
        pid_file_path(&self.data_dir)
    }
}

impl Drop for InstancePidGuard {
    fn drop(&mut self) {
        remove_pid_file(&self.data_dir, self.pid);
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
/// Precedence: `cli_data_dir` > `env_data_dir` > `<home_dir>/.horsie` (or `./.horsie`).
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
    normalize_lexical(&default_base.join(".horsie"))
}

fn env_var_with_legacy(primary: &str, legacy: &str) -> Option<String> {
    std::env::var(primary)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var(legacy).ok().filter(|s| !s.trim().is_empty()))
}

/// Resolves the Horsie data directory using optional CLI override, `HORSIE_DATA_DIR`
/// (falling back to `TI_DATA_DIR`), and default `~/.horsie`.
pub fn resolve_data_dir(cli_data_dir: Option<&str>) -> PathBuf {
    let env_val = env_var_with_legacy(DATA_DIR_ENV, LEGACY_DATA_DIR_ENV);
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
/// Precedence: `cli_window_title` > `env_window_title` > `"Horsie"`.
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

/// Resolves the Horsie main window title using optional CLI override, `HORSIE_WINDOW_TITLE`
/// (falling back to `TI_WINDOW_TITLE`), and default `"Horsie"`.
pub fn resolve_window_title(cli_window_title: Option<&str>) -> String {
    let env_val = env_var_with_legacy(WINDOW_TITLE_ENV, LEGACY_WINDOW_TITLE_ENV);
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
    let env_data_dir = env_var_with_legacy(DATA_DIR_ENV, LEGACY_DATA_DIR_ENV);
    let env_window_title = env_var_with_legacy(WINDOW_TITLE_ENV, LEGACY_WINDOW_TITLE_ENV);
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

/// Sets the process-wide active Horsie data directory (called once at app startup).
pub fn set_data_dir(path: PathBuf) {
    let mut guard = CONFIGURED_DATA_DIR
        .write()
        .expect("data_dir lock poisoned");
    *guard = Some(path);
}

/// Returns the active Horsie data directory for this process.
///
/// Precedence:
/// 1. Explicitly configured process data directory (`set_data_dir`, e.g. from `--data-dir`)
/// 2. `TI_DATA_DIR` environment variable
/// 3. Default `~/.ti`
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
    fn instance_lock_is_exclusive_and_released_on_drop() {
        let dir = std::env::temp_dir().join(format!("horsie-lock-test-{}", crate::new_id()));
        let first = InstanceLock::try_acquire(&dir)
            .expect("lock")
            .expect("first holder gets the lock");
        assert!(
            InstanceLock::try_acquire(&dir).expect("lock").is_none(),
            "a second holder is refused while the first lives"
        );
        drop(first);
        let again = InstanceLock::try_acquire(&dir).expect("lock");
        assert!(again.is_some(), "the lock is free again after the holder exits");

        assert!(!take_show_request(&dir));
        request_show(&dir).expect("write show request");
        assert!(take_show_request(&dir));
        assert!(!take_show_request(&dir), "a request is consumed once");
        drop(again);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn data_dir_precedence_cli_over_env_over_default() {
        let home = Path::new("/Users/tester");
        let cwd = Path::new("/Users/tester/work");

        // Default -> ~/.horsie
        let cfg = resolve_instance_config_with(
            Vec::<&str>::new(),
            None,
            None,
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.data_dir, PathBuf::from("/Users/tester/.horsie"));
        assert_eq!(cfg.window_title, "Horsie");

        // Env overrides default
        let cfg = resolve_instance_config_with(
            Vec::<&str>::new(),
            Some("/tmp/ti-env"),
            None,
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/ti-env"));

        // CLI (--data-dir <path>) overrides env
        let cfg = resolve_instance_config_with(
            ["--data-dir", "/tmp/ti-cli"],
            Some("/tmp/ti-env"),
            None,
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/ti-cli"));

        // CLI (--data-dir=<path>) overrides env
        let cfg = resolve_instance_config_with(
            ["--data-dir=/tmp/ti-eq"],
            Some("/tmp/ti-env"),
            None,
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/ti-eq"));
    }

    #[test]
    fn window_title_precedence_cli_over_env_over_default() {
        let home = Path::new("/Users/tester");
        let cwd = Path::new("/Users/tester/work");

        // Default -> "Horsie"
        let cfg = resolve_instance_config_with(
            Vec::<&str>::new(),
            None,
            None,
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.window_title, "Horsie");

        // Env overrides default
        let cfg = resolve_instance_config_with(
            Vec::<&str>::new(),
            None,
            Some("Horsie [ENV]"),
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.window_title, "Horsie [ENV]");

        // CLI (--window-title <title>) overrides env
        let cfg = resolve_instance_config_with(
            ["--window-title", "Horsie [TEST]"],
            None,
            Some("Horsie [ENV]"),
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.window_title, "Horsie [TEST]");

        // CLI (--window-title=<title>) overrides env
        let cfg = resolve_instance_config_with(
            ["--window-title=Horsie [EQ]"],
            None,
            Some("Horsie [ENV]"),
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.window_title, "Horsie [EQ]");

        // Empty/whitespace env falls back to default
        let cfg = resolve_instance_config_with(
            Vec::<&str>::new(),
            Some("   "),
            Some("   "),
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.data_dir, PathBuf::from("/Users/tester/.horsie"));
        assert_eq!(cfg.window_title, "Horsie");
    }

    #[test]
    fn tilde_expansion_and_relative_path_normalization() {
        let home = Path::new("/Users/tester");
        let cwd = Path::new("/Users/tester/projects/ti");

        assert_eq!(
            resolve_data_dir_with(Some("~"), None, Some(home), Some(cwd)),
            PathBuf::from("/Users/tester")
        );
        assert_eq!(
            resolve_data_dir_with(Some("~/.ti-test"), None, Some(home), Some(cwd)),
            PathBuf::from("/Users/tester/.ti-test")
        );
        assert_eq!(
            resolve_data_dir_with(Some("./tmp/../isolated/./data"), None, Some(home), Some(cwd)),
            PathBuf::from("/Users/tester/projects/ti/isolated/data")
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
                "--window-title=Horsie [TEST]",
            ],
            None,
            None,
            Some(home),
            Some(cwd),
        );
        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/isolated"));
        assert_eq!(cfg.window_title, "Horsie [TEST]");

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
            data_dir: PathBuf::from("/tmp/ti-isolated"),
            window_title: "Horsie [TEST]".to_string(),
        };
        assert_eq!(cfg.db_path(), PathBuf::from("/tmp/ti-isolated/horsie.db"));
        assert_eq!(
            cfg.settings_path(),
            PathBuf::from("/tmp/ti-isolated/settings.json")
        );
        assert_eq!(
            cfg.sessions_dir(),
            PathBuf::from("/tmp/ti-isolated/sessions")
        );
        assert_eq!(
            cfg.spaces_dir(),
            PathBuf::from("/tmp/ti-isolated/spaces")
        );
        assert_eq!(cfg.bots_dir(), PathBuf::from("/tmp/ti-isolated/bots"));
        assert_eq!(
            cfg.attachments_dir(),
            PathBuf::from("/tmp/ti-isolated/attachments")
        );
        assert_eq!(
            cfg.pid_path(),
            PathBuf::from("/tmp/ti-isolated/horsie.pid")
        );
        assert_eq!(
            cfg.shutdown_request_path(),
            PathBuf::from("/tmp/ti-isolated/horsie.shutdown")
        );
    }

    #[test]
    fn pid_file_write_read_and_guarded_remove() {
        let dir = std::env::temp_dir().join(format!("ti-pid-test-{}", crate::new_id()));
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(read_pid_file(&dir), None);
        let written = write_pid_file(&dir, 4242).unwrap();
        assert_eq!(written, dir.join(PID_FILENAME));
        assert_eq!(read_pid_file(&dir), Some(4242));

        // Removing with a non-matching PID leaves the file intact
        remove_pid_file(&dir, 9999);
        assert_eq!(read_pid_file(&dir), Some(4242));

        // Removing with the matching PID deletes the file
        remove_pid_file(&dir, 4242);
        assert_eq!(read_pid_file(&dir), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn instance_pid_guard_clears_stale_shutdown_and_cleans_up_on_drop() {
        let dir = std::env::temp_dir().join(format!("ti-guard-test-{}", crate::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(shutdown_request_path(&dir), "1111\n").unwrap();

        {
            let guard = InstancePidGuard::acquire(&dir).unwrap();
            assert_eq!(guard.pid(), std::process::id());
            assert_eq!(guard.pid_path(), dir.join(PID_FILENAME));
            assert_eq!(read_pid_file(&dir), Some(std::process::id()));
            assert!(!shutdown_request_path(&dir).exists());
        }

        // Dropped guard removes PID file
        assert_eq!(read_pid_file(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn graceful_shutdown_request_matches_empty_or_current_pid_only() {
        let dir = std::env::temp_dir().join(format!("ti-shutdown-test-{}", crate::new_id()));
        std::fs::create_dir_all(&dir).unwrap();

        assert!(!has_graceful_shutdown_request(&dir, 5000));

        // Empty marker targets any running instance in this data_dir
        std::fs::write(shutdown_request_path(&dir), "").unwrap();
        assert!(has_graceful_shutdown_request(&dir, 5000));

        // Matching PID triggers shutdown
        std::fs::write(shutdown_request_path(&dir), "5000\n").unwrap();
        assert!(has_graceful_shutdown_request(&dir, 5000));

        // Non-matching PID is ignored (stale request for an older process)
        assert!(!has_graceful_shutdown_request(&dir, 5001));

        // Invalid content is ignored
        std::fs::write(shutdown_request_path(&dir), "not-a-pid").unwrap();
        assert!(!has_graceful_shutdown_request(&dir, 5000));

        clear_graceful_shutdown_request(&dir);
        assert!(!shutdown_request_path(&dir).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
