//! Git Bash discovery (#HorsieDev/214). On Windows, Git Bash is the shell for the native `bash`
//! tool, background jobs and plugin hooks, as it is for Claude Code. Without it those fail
//! closed with [`GIT_BASH_MISSING`].

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Env var naming `bash.exe` explicitly (the one Claude Code reads too).
pub const GIT_BASH_PATH_ENV: &str = "CLAUDE_CODE_GIT_BASH_PATH";

/// Error text when Git Bash is needed but missing.
pub const GIT_BASH_MISSING: &str = "Git Bash was not found. Horsie runs shell commands and hooks on Windows through Git for Windows: install it from https://git-scm.com/download/win (or set CLAUDE_CODE_GIT_BASH_PATH to its bash.exe), then restart Horsie";

/// A Git for Windows install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitBash {
    /// `<root>\bin\bash.exe` (or whatever `CLAUDE_CODE_GIT_BASH_PATH` names).
    pub bash: PathBuf,
    /// The install root, which Git Bash mounts as `/`.
    pub root: PathBuf,
    /// Named by the user in the data dir's `git-bash-path` (may be outside Program Files).
    pub user_configured: bool,
}

/// The Git for Windows root for a `bash.exe` path: `<root>\bin\bash.exe` or
/// `<root>\usr\bin\bash.exe`. `None` unless `<root>\usr\bin` exists, which rules out WSL's
/// `System32\bash.exe`.
pub fn root_for_bash(bash: &Path, is_dir: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    let bin = bash.parent()?;
    if !bin.file_name()?.to_string_lossy().eq_ignore_ascii_case("bin") {
        return None;
    }
    let parent = bin.parent()?;
    let root = if parent
        .file_name()
        .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("usr"))
    {
        parent.parent()?
    } else {
        parent
    };
    is_dir(&root.join("usr").join("bin")).then(|| root.to_path_buf())
}

/// Finds Git Bash, in Claude Code's order: `CLAUDE_CODE_GIT_BASH_PATH`, the standard install
/// dirs, then `git.exe` on `PATH`. Every input is a parameter so this is tested on any OS.
pub fn discover(
    env: &dyn Fn(&str) -> Option<OsString>,
    is_file: &dyn Fn(&Path) -> bool,
    is_dir: &dyn Fn(&Path) -> bool,
) -> Option<GitBash> {
    let found = |bash: PathBuf| {
        if !is_file(&bash) {
            return None;
        }
        let root = root_for_bash(&bash, is_dir)?;
        Some(GitBash { bash, root, user_configured: false })
    };
    if let Some(explicit) = env(GIT_BASH_PATH_ENV).filter(|v| !v.is_empty()) {
        // An explicit setting wins, and a wrong one is not silently replaced.
        return found(PathBuf::from(explicit));
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    for var in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Some(dir) = env(var).filter(|v| !v.is_empty()) {
            roots.push(PathBuf::from(dir).join("Git"));
        }
    }
    if let Some(local) = env("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        roots.push(PathBuf::from(local).join("Programs").join("Git"));
    }
    if let Some(path) = env("PATH") {
        for dir in std::env::split_paths(&path) {
            // `<root>\cmd\git.exe` or `<root>\bin\git.exe` / `<root>\mingw64\bin\git.exe`.
            if is_file(&dir.join("git.exe")) {
                for up in [dir.parent(), dir.parent().and_then(Path::parent)] {
                    if let Some(root) = up {
                        roots.push(root.to_path_buf());
                    }
                }
            }
        }
    }
    roots
        .into_iter()
        .find_map(|root| found(root.join("bin").join("bash.exe")))
}

/// The Git Bash this process uses (Windows only; `None` elsewhere or when missing). Found once.
pub fn git_bash() -> Option<&'static GitBash> {
    if !cfg!(windows) || SIMULATE_MISSING.with(std::cell::Cell::get) {
        return None;
    }
    if let Some(g) = OVERRIDE.with(std::cell::Cell::get) {
        return Some(g);
    }
    discovery().chosen.as_ref()
}

thread_local! {
    static OVERRIDE: std::cell::Cell<Option<&'static GitBash>> = const { std::cell::Cell::new(None) };
}

/// Test support: makes [`git_bash`] return `g` on the calling thread only (e.g. a fake
/// user-named install outside Program Files). Leaks `g`; `None` restores discovery.
#[doc(hidden)]
pub fn override_git_bash_on_this_thread(g: Option<GitBash>) {
    let leaked: Option<&'static GitBash> = g.map(|g| &*Box::leak(Box::new(g)));
    OVERRIDE.with(|o| o.set(leaked));
}

/// File in the data dir where the user names a Git Bash outside Program Files, one absolute
/// `bash.exe` path. Agents can't write it without approval (the data dir is protected), unlike
/// env vars, the registry or server settings (#HorsieDev/214 N2).
pub const GIT_BASH_CONFIG_FILE: &str = "git-bash-path";

/// What discovery chose, and a per-user install it refused (for the message).
#[derive(Debug, Default)]
struct Discovery {
    chosen: Option<GitBash>,
    refused: Option<PathBuf>,
}

fn discovery() -> &'static Discovery {
    static CACHE: OnceLock<Discovery> = OnceLock::new();
    CACHE.get_or_init(|| {
        let data_dir = crate::paths::data_dir();
        let env = |k: &str| std::env::var_os(k);
        let system = system_roots(&env);
        let configured = std::fs::read_to_string(data_dir.join(GIT_BASH_CONFIG_FILE))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let result = if let Some(path) = configured {
            // The user's explicit choice: used even outside Program Files, never replaced.
            let bash = PathBuf::from(&path);
            let chosen = bash
                .is_file()
                .then(|| root_for_bash(&bash, &|p| p.is_dir()))
                .flatten()
                .and_then(|root| {
                    verify_resolved(GitBash { bash, root, user_configured: true }, &data_dir, &system)
                });
            Discovery { chosen, refused: None }
        } else {
            // Candidates as written, then checked against what they resolve to (N1).
            let chosen = discover(&env, &|p| p.is_file(), &|p| p.is_dir())
                .and_then(|g| verify_resolved(g, &data_dir, &system));
            // A per-user install we refused, so the message can say how to allow it.
            let refused = chosen
                .is_none()
                .then(|| {
                    discover(&env, &|p| p.is_file(), &|p| p.is_dir() && root_is_trusted(p, &data_dir))
                })
                .flatten()
                .map(|g| g.bash);
            Discovery { chosen, refused }
        };
        match (&result.chosen, &result.refused) {
            (Some(g), _) => tracing::info!(
                bash = %g.bash.display(),
                root = %g.root.display(),
                user_configured = g.user_configured,
                "using Git Bash"
            ),
            (None, _) => tracing::warn!("{}", unavailable_reason_for(&result, &data_dir)),
        }
        result
    })
}

/// A discovered (not user-configured) Git root is trusted only inside `system` (Program Files)
/// and never inside the data dir.
pub fn is_system_trusted(root: &Path, data_dir: &Path, system: &[PathBuf]) -> bool {
    root_is_trusted(root, data_dir) && system.iter().any(|s| is_inside(root, s))
}

/// Where only administrators can write: `%ProgramFiles%` and `%ProgramW6432%`.
fn system_roots(env: &dyn Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    // Windows: ask the shell for the known folders; an inherited `%ProgramFiles%` could point
    // anywhere (N1). The env vars are only a fallback.
    let known = program_files_known_folders();
    if !known.is_empty() {
        return known;
    }
    ["ProgramFiles", "ProgramW6432"]
        .iter()
        .filter_map(|v| env(v).filter(|v| !v.is_empty()).map(PathBuf::from))
        .collect()
}

/// `FOLDERID_ProgramFiles`, `…X64` and `…X86` (all admin-only) via `SHGetKnownFolderPath`.
#[cfg(windows)]
fn program_files_known_folders() -> Vec<PathBuf> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{
        FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX64, FOLDERID_ProgramFilesX86,
        SHGetKnownFolderPath,
    };
    let mut out = Vec::new();
    for id in [FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX64, FOLDERID_ProgramFilesX86] {
        let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
        // SAFETY: `id` is a valid GUID and `p` a valid out pointer; on success the shell
        // allocates a NUL-terminated UTF-16 string that we copy and free with CoTaskMemFree.
        let hr = unsafe { SHGetKnownFolderPath(&id, 0, std::ptr::null_mut(), &mut p) };
        if hr == 0 && !p.is_null() {
            // SAFETY: `p` is NUL-terminated (see above).
            let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
            // SAFETY: `len` u16s are readable at `p`.
            let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) });
            if !s.is_empty() && !out.contains(&PathBuf::from(&s)) {
                out.push(PathBuf::from(s));
            }
        }
        if !p.is_null() {
            // SAFETY: allocated by SHGetKnownFolderPath (freed even on failure, as documented).
            unsafe { CoTaskMemFree(p as *const core::ffi::c_void) };
        }
    }
    out
}

#[cfg(not(windows))]
fn program_files_known_folders() -> Vec<PathBuf> {
    Vec::new()
}

/// Checks a found Git Bash against what it RESOLVES to (N1): `bash.exe` and `usr\bin` must
/// resolve inside the resolved root, the root must not be in the data dir and, unless the user
/// named it, must resolve inside Program Files. A junction such as `x\usr\bin` -> Program Files
/// can't make a fake root look trusted. Returns the resolved install.
pub fn verify_resolved(
    g: GitBash,
    data_dir: &Path,
    system: &[PathBuf],
) -> Option<GitBash> {
    let root = dunce::canonicalize(&g.root).ok()?;
    let bash = dunce::canonicalize(&g.bash).ok()?;
    let usr_bin = dunce::canonicalize(root.join("usr").join("bin")).ok()?;
    let within = |p: &Path| {
        crate::native_path::comparable(p).starts_with(crate::native_path::comparable(&root))
    };
    let ok = within(&bash)
        && within(&usr_bin)
        && root_is_trusted(&root, data_dir)
        && (g.user_configured || is_system_trusted(&root, data_dir, system));
    ok.then_some(GitBash { bash, root, user_configured: g.user_configured })
}

fn unavailable_reason_for(d: &Discovery, data_dir: &Path) -> String {
    match &d.refused {
        Some(bash) => format!(
            "{GIT_BASH_MISSING}. Found Git Bash at {}, but it is a per-user install outside Program Files, which programs running as you (including agents) could replace. To use it anyway, put its bash.exe path in {} and restart Horsie",
            bash.display(),
            data_dir.join(GIT_BASH_CONFIG_FILE).display()
        ),
        None => GIT_BASH_MISSING.to_string(),
    }
}

/// Why shell commands can't run (Windows without a trusted Git Bash), or `None`.
pub fn shell_unavailable_reason() -> Option<String> {
    (cfg!(windows) && git_bash().is_none()).then(|| {
        if SIMULATE_MISSING.with(std::cell::Cell::get) {
            GIT_BASH_MISSING.to_string()
        } else {
            unavailable_reason_for(discovery(), &crate::paths::data_dir())
        }
    })
}

/// A warning for `/health` and the UI when the Git Bash in use is a user-configured install
/// outside Program Files (#HorsieDev/214 N2).
pub fn shell_warning() -> Option<String> {
    let g = git_bash()?;
    let system = system_roots(&|k| std::env::var_os(k));
    let in_system = system.iter().any(|s| is_inside(&g.root, s));
    (g.user_configured && !in_system).then(|| {
        format!(
            "Git Bash at {} is a per-user install outside Program Files (set in {}). Horsie blocks agent writes to it, but other programs running as you could still change it and so weaken the security gate. Installing Git for Windows for all users is safer.",
            g.bash.display(),
            GIT_BASH_CONFIG_FILE
        )
    })
}

/// The Git for Windows install Horsie runs shell commands and the gate hook through. Agents may
/// not write, rename or delete anything in it (#HorsieDev/214 N2): replacing `bash.exe` or
/// `curl.exe` would turn the gate off. Residual risk: a per-user install can still be changed by
/// other programs running as the user, which Horsie can't stop (see `docs/windows-security.md`).
pub fn protected_git_root() -> Option<&'static Path> {
    git_bash().map(|g| g.root.as_path())
}

/// `true` when the Git root in use is under Program Files: only administrators can change it,
/// so the OS already stops a non-elevated Horsie. Path *mentions* in shell commands are then
/// not blocked (they'd flag ordinary text like `/usr/bin/env`, which Git Bash maps into the
/// root, M3); real Write/Edit targets still are. A user-named root outside Program Files gets
/// the full block, its ancestors included (M1).
pub fn git_root_is_admin_only() -> bool {
    git_bash().is_some_and(|g| {
        system_roots(&|k| std::env::var_os(k))
            .iter()
            .any(|s| is_inside(&g.root, s))
    })
}

/// `<data_dir>\git-bash-path`: naming a Git Bash there makes Horsie trust it, so no tool may
/// write it, in any mode (Full Auto included).
pub fn git_bash_config_path() -> PathBuf {
    crate::paths::data_dir().join(GIT_BASH_CONFIG_FILE)
}

/// `false` when a candidate Git root lies inside the Horsie data dir, which holds every space
/// workspace: an agent can write there, so a "Git Bash" found there could be its own shell
/// running the gate hook (#HorsieDev/214 F3).
pub fn root_is_trusted(root: &Path, data_dir: &Path) -> bool {
    !is_inside(root, data_dir)
}

/// `true` if `path` (after resolving symlinks) is `dir` or inside it. Case-insensitive on
/// Windows.
pub fn is_inside(path: &Path, dir: &Path) -> bool {
    let canon = |p: &Path| {
        crate::native_path::comparable(&dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
    };
    canon(path).starts_with(canon(dir))
}

/// The `curl` the gate hook script runs, as an absolute path fixed when Horsie writes the
/// script: a PATH lookup inside the hook would let a `~/bin/curl` that prints "200" turn the
/// gate off (#HorsieDev/214 F4). Windows: Git for Windows' `mingw64\bin\curl.exe`, then
/// `%SystemRoot%\System32\curl.exe`. Unix: the system locations. Anything inside the data dir
/// (where workspaces live) is refused.
pub fn trusted_curl(data_dir: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        // System32 first: only administrators can replace it; a per-user Git can't be trusted
        // as much (N2).
        if let Some(sys) = std::env::var_os("SystemRoot").filter(|v| !v.is_empty()) {
            candidates.push(PathBuf::from(sys).join("System32").join("curl.exe"));
        }
        if let Some(g) = git_bash() {
            candidates.push(g.root.join("mingw64").join("bin").join("curl.exe"));
        }
    } else {
        // System locations only, owned by root (`/usr/local` and Homebrew are user-writable on
        // many Macs).
        for p in ["/usr/bin/curl", "/bin/curl"] {
            candidates.push(PathBuf::from(p));
        }
    }
    candidates
        .into_iter()
        .find(|c| c.is_file() && !is_inside(c, data_dir) && owned_by_root_or_not_unix(c))
}

/// Unix: the file (after symlinks) is owned by root. Windows: always `true` (ACLs aren't
/// modelled here; System32 and Program Files are admin-only).
fn owned_by_root_or_not_unix(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).is_ok_and(|m| m.uid() == 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}

thread_local! {
    static SIMULATE_MISSING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Test support: makes [`git_bash`] report "missing" on the calling thread only, so the
/// fail-closed path can be tested on machines that have Git for Windows.
#[doc(hidden)]
pub fn simulate_missing_git_bash_on_this_thread(missing: bool) {
    SIMULATE_MISSING.with(|s| s.set(missing));
}

/// A command that runs `script` with the platform shell: `/bin/sh -lc` (or `sh -c` for hooks)
/// on Unix, Git Bash on Windows. `login` picks `-lc` over `-c`. Errors with [`GIT_BASH_MISSING`]
/// on Windows without Git Bash.
pub fn shell_command(script: &str, login: bool) -> Result<std::process::Command, String> {
    let program: PathBuf = if cfg!(windows) {
        git_bash()
            .map(|g| g.bash.clone())
            .ok_or_else(|| shell_unavailable_reason().unwrap_or_else(|| GIT_BASH_MISSING.to_string()))?
    } else if login {
        PathBuf::from("/bin/sh")
    } else {
        PathBuf::from("sh")
    };
    let mut cmd = std::process::Command::new(program);
    cmd.arg(if login { "-lc" } else { "-c" }).arg(script);
    if cfg!(windows) {
        // Keep the caller's working directory (Git Bash's login profile would `cd ~`) and the
        // Windows PATH (so cargo, npm, etc. stay reachable).
        cmd.env("CHERE_INVOKING", "1").env("MSYS2_PATH_TYPE", "inherit");
    }
    Ok(cmd)
}

/// Windows: kills `pid` and every process it started (`taskkill /F /T`). Killing only the Git
/// Bash launcher would leave the real shell and its children running. A stopgap until Job
/// Objects (track C of #HorsieDev/211). No-op elsewhere.
pub async fn kill_process_tree(pid: Option<u32>) {
    if !cfg!(windows) {
        return;
    }
    let Some(pid) = pid else {
        return;
    };
    let _ = tokio::process::Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    struct Fs {
        files: HashSet<PathBuf>,
        dirs: HashSet<PathBuf>,
        env: HashMap<&'static str, OsString>,
    }

    impl Fs {
        fn install(&mut self, root: &str) {
            let root = PathBuf::from(root);
            self.files.insert(root.join("bin").join("bash.exe"));
            self.files.insert(root.join("cmd").join("git.exe"));
            self.dirs.insert(root.join("usr").join("bin"));
        }
        fn discover(&self) -> Option<GitBash> {
            discover(
                &|k| self.env.get(k).cloned(),
                &|p| self.files.contains(p),
                &|p| self.dirs.contains(p),
            )
        }
    }

    fn fs() -> Fs {
        Fs { files: HashSet::new(), dirs: HashSet::new(), env: HashMap::new() }
    }

    #[test]
    fn finds_program_files_install() {
        let mut f = fs();
        f.env.insert("ProgramFiles", "/pf".into());
        assert_eq!(f.discover(), None);
        f.install("/pf/Git");
        let g = f.discover().unwrap();
        assert_eq!(g.root, PathBuf::from("/pf/Git"));
        assert_eq!(g.bash, PathBuf::from("/pf/Git/bin/bash.exe"));
    }

    #[test]
    fn finds_git_on_path_and_ignores_wsl_bash() {
        let mut f = fs();
        f.install("/opt/MyGit");
        f.files.insert(PathBuf::from("/win/System32/bash.exe"));
        f.env.insert("PATH", std::env::join_paths(["/win/System32", "/opt/MyGit/cmd"]).unwrap());
        assert_eq!(f.discover().unwrap().root, PathBuf::from("/opt/MyGit"));
        assert_eq!(root_for_bash(Path::new("/win/System32/bash.exe"), &|_| true), None);
    }

    #[test]
    fn explicit_env_wins_and_is_not_replaced_when_wrong() {
        let mut f = fs();
        f.install("/pf/Git");
        f.install("/custom/Git");
        f.env.insert("ProgramFiles", "/pf".into());
        f.env.insert(GIT_BASH_PATH_ENV, "/custom/Git/usr/bin/bash.exe".into());
        f.files.insert(PathBuf::from("/custom/Git/usr/bin/bash.exe"));
        assert_eq!(f.discover().unwrap().root, PathBuf::from("/custom/Git"));
        f.env.insert(GIT_BASH_PATH_ENV, "/nope/bash.exe".into());
        assert_eq!(f.discover(), None);
    }

    #[test]
    fn git_root_inside_the_data_dir_is_never_used() {
        let data = std::env::temp_dir().join(format!("gb-data-{}", std::process::id()));
        let fake = data.join("workspaces").join("space-a").join("Git");
        std::fs::create_dir_all(fake.join("usr").join("bin")).unwrap();
        std::fs::create_dir_all(fake.join("bin")).unwrap();
        std::fs::write(fake.join("bin").join("bash.exe"), "").unwrap();
        assert!(!root_is_trusted(&fake, &data));
        assert!(root_is_trusted(&std::env::temp_dir(), &data));

        // Discovery skips it whether it comes from PATH or the explicit env var.
        let path = std::env::join_paths([fake.join("cmd")]).unwrap();
        std::fs::create_dir_all(fake.join("cmd")).unwrap();
        std::fs::write(fake.join("cmd").join("git.exe"), "").unwrap();
        let explicit = fake.join("bin").join("bash.exe").into_os_string();
        for env in [("PATH", path), (GIT_BASH_PATH_ENV, explicit)] {
            let found = discover(
                &|k| (k == env.0).then(|| env.1.clone()),
                &|p| p.is_file(),
                &|p| p.is_dir() && root_is_trusted(p, &data),
            );
            assert_eq!(found, None, "{}", env.0);
        }
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn discovered_roots_must_be_in_program_files() {
        let base = std::env::temp_dir().join(format!("gb-sys-{}", std::process::id()));
        let pf = base.join("Program Files");
        let user = base.join("AppData").join("Local").join("Programs");
        let data = base.join("data");
        for d in [&pf.join("Git"), &user.join("Git"), &data] {
            std::fs::create_dir_all(d).unwrap();
        }
        let system = vec![pf.clone()];
        assert!(is_system_trusted(&pf.join("Git"), &data, &system));
        assert!(!is_system_trusted(&user.join("Git"), &data, &system));
        assert!(!is_system_trusted(&data.join("Git"), &data, &[data.clone()]));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// N1: a fake root whose `usr\bin` is a junction into Program Files (plus a fake
    /// `bin\bash.exe`) must be refused: trust is checked on what the ROOT resolves to. The real
    /// Program Files install (the CI runner's) passes.
    #[test]
    fn junctioned_fake_root_is_refused() {
        if !cfg!(windows) {
            return;
        }
        let system = system_roots(&|k| std::env::var_os(k));
        assert!(!system.is_empty(), "known folders");
        let data = std::env::temp_dir().join(format!("gb-n1-data-{}", std::process::id()));
        let fake = std::env::temp_dir().join(format!("gb-n1-fake-{}", std::process::id()));
        std::fs::create_dir_all(fake.join("bin")).unwrap();
        std::fs::create_dir_all(fake.join("usr")).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(fake.join("bin").join("bash.exe"), "fake").unwrap();
        let target = system[0].clone();
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J", &fake.join("usr").join("bin").to_string_lossy(), &target.to_string_lossy()])
            .status()
            .is_ok_and(|s| s.success());
        assert!(made, "mklink /J");
        // The old check (is `usr\bin` inside Program Files?) would have passed.
        assert!(is_inside(&fake.join("usr").join("bin"), &target));
        let g = GitBash { bash: fake.join("bin").join("bash.exe"), root: fake.clone(), user_configured: false };
        assert_eq!(verify_resolved(g, &data, &system), None);
        // The real install is accepted.
        if let Some(real) = discover(&|k| std::env::var_os(k), &|p| p.is_file(), &|p| p.is_dir()) {
            let real = GitBash { user_configured: false, ..real };
            assert!(verify_resolved(real, &data, &system).is_some());
        }
        let _ = std::process::Command::new("cmd")
            .args(["/C", "rmdir", &fake.join("usr").join("bin").to_string_lossy()])
            .status();
        let _ = std::fs::remove_dir_all(&fake);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn trusted_curl_is_a_system_binary() {
        let curl = trusted_curl(&std::env::temp_dir().join("no-such-data-dir"));
        if cfg!(unix) {
            if let Some(c) = &curl {
                assert!(c == Path::new("/usr/bin/curl") || c == Path::new("/bin/curl"), "{c:?}");
            }
        } else if let Some(c) = &curl {
            // System32 is preferred over Git's own curl (N2).
            if let Some(sys) = std::env::var_os("SystemRoot") {
                let sys_curl = PathBuf::from(sys).join("System32").join("curl.exe");
                if sys_curl.is_file() {
                    assert_eq!(c, &sys_curl);
                }
            }
        }
    }

    #[test]
    fn simulated_missing_git_bash_is_per_thread() {
        simulate_missing_git_bash_on_this_thread(true);
        assert!(git_bash().is_none());
        if cfg!(windows) {
            assert!(shell_command("true", true).unwrap_err().contains("Git for Windows"));
            assert!(crate::policy::shell_unavailable());
        }
        simulate_missing_git_bash_on_this_thread(false);
    }

    #[test]
    fn missing_git_bash_fails_closed_with_a_clear_message() {
        if cfg!(windows) {
            if git_bash().is_none() {
                let err = shell_command("true", true).unwrap_err();
                assert!(err.contains("Git for Windows"), "{err}");
            }
        } else {
            assert!(git_bash().is_none());
            let cmd = shell_command("true", true).unwrap();
            assert_eq!(cmd.get_program(), "/bin/sh");
        }
        assert!(GIT_BASH_MISSING.contains("install"));
    }
}
