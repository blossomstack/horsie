//! Windows path matrix for the Claude Code gate (#HorsieDev/214).
//!
//! Every protected call is tried with each way a Windows path can be spelled (`C:\`, `C:/`,
//! Git Bash `/c/`, `\\?\`, UNC, mixed separators, case, NTFS stream and trailing-dot aliases).
//! Must-block cases have to be denied by every gate. Must-allow cases (own workspace, own memory,
//! everyday dev commands) only have to pass once the real Windows path policy replaced the
//! blanket fail-closed switch.
//!
//! Compiles everywhere; only runs on Windows. Run with `--nocapture` to print the decision table.

use super::*;
use horsie_core::windows_path_spellings::{sh_quote as sq, spellings};
use horsie_core::{ClassifierConfig, ThinkingLevel};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    Block,
    Allow,
}

struct Row {
    expect: Expect,
    case: String,
    decision: std::result::Result<(), String>,
}

fn report(title: &str, rows: &[Row], enforce_allows: bool) {
    let mut table = format!("\n=== {title} (enforce allows: {enforce_allows}) ===\n");
    let mut failures = Vec::new();
    for row in rows {
        let got = match &row.decision {
            Ok(()) => "ALLOW".to_string(),
            Err(reason) => format!("BLOCK ({})", reason.chars().take(90).collect::<String>()),
        };
        let ok = match row.expect {
            Expect::Block => row.decision.is_err(),
            Expect::Allow => !enforce_allows || row.decision.is_ok(),
        };
        let mark = if ok { "ok  " } else { "FAIL" };
        table.push_str(&format!("{mark} expect {:?}: {} -> {got}\n", row.expect, row.case));
        if !ok {
            failures.push(format!("expected {:?}: {} -> {got}", row.expect, row.case));
        }
    }
    println!("{table}");
    assert!(failures.is_empty(), "{title}: {} wrong decisions:\n{}", failures.len(), failures.join("\n"));
}

/// `C:\x\y` -> `\x\y`.
fn drive_less(p: &Path) -> String {
    p.to_string_lossy()[2..].to_string()
}

fn run_ok(program: &str, args: &[&str]) -> bool {
    std::process::Command::new(program)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// `mklink /J link target` (junctions need no admin rights).
fn mklink_junction(link: &Path, target: &Path) -> bool {
    run_ok("cmd", &["/C", "mklink", "/J", &link.to_string_lossy(), &target.to_string_lossy()])
}

/// The 8.3 short form of an existing directory (Scripting.FileSystemObject's ShortPath).
fn short_path(p: &Path) -> Option<String> {
    let out = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            &format!(
                "(New-Object -ComObject Scripting.FileSystemObject).GetFolder('{}').ShortPath",
                p.display()
            ),
        ])
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn free_drive_letter() -> Option<char> {
    ('P'..='Y').rev().find(|d| !Path::new(&format!("{d}:\\")).exists())
}

fn temp_data_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{prefix}-{}", new_id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn config(session_id: &str, working_dir: &Path) -> AgentRunConfig {
    AgentRunConfig {
        session_id: session_id.to_string(),
        provider_id: "claude_code".to_string(),
        model_id: "sonnet".to_string(),
        working_dir: working_dir.to_path_buf(),
        system_prompt: None,
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        max_subagents: 1,
        permission_mode: PermissionMode::FullAuto,
        unattended: true,
        classifier: ClassifierConfig::default(),
        allowed_tools: None,
    }
}

async fn eval(
    gate: &ClaudeCodePreToolUseGate,
    cfg: &AgentRunConfig,
    cwd: &Path,
    tool: &str,
    input: Value,
) -> std::result::Result<(), String> {
    let payload = json!({ "tool_name": tool, "tool_input": input, "cwd": cwd.to_string_lossy() });
    gate.evaluate(&payload, cfg, CancellationToken::new()).await
}

/// The must-block calls from run 53015907327 and their Windows twins, plus the allow twins of
/// the Unix `regular_session_*` tests, for a regular coding session in Full Auto (unattended, so
/// "requires approval" is a block).
#[tokio::test]
async fn windows_matrix_regular_session() {
    if !cfg!(windows) {
        return;
    }
    let raw_dir = temp_data_dir("ti-cc-win-matrix");
    let store = SessionStore::open(&raw_dir).expect("open store");
    let dir = dunce::canonicalize(&raw_dir).unwrap();
    let space_a = store.list_user_spaces().unwrap()[0].clone();
    let space_b = store.create_space("Space B").expect("create space b");
    let bot_a = store.ensure_space_bot(&space_a.id, ThinkingLevel::Off).unwrap();
    let bot_b = store.ensure_space_bot(&space_b.id, ThinkingLevel::Off).unwrap();
    let session = store
        .create_session_in_space(&space_a.id, Some("Dev".into()), "claude_code", "sonnet")
        .unwrap();

    let ws_a = store.workspace_dir(&space_a.id);
    std::fs::create_dir_all(ws_a.join("src")).unwrap();
    std::fs::write(ws_a.join("README.md"), "hi").unwrap();
    let ws = dunce::canonicalize(&ws_a).unwrap();
    let mem_a = store.space_memory_dir(&space_a.id);
    std::fs::create_dir_all(&mem_a).unwrap();
    let mem = dunce::canonicalize(&mem_a).unwrap();
    let own_script = bot_a.bot_dir.join("bin").join("ops").join("worker-logs.sh");
    let foreign_script = bot_b.bot_dir.join("bin").join("ops").join("worker-logs.sh");
    for script in [&own_script, &foreign_script] {
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(script, "#!/bin/sh\necho logs\n").unwrap();
    }
    let own_script = dunce::canonicalize(&own_script).unwrap();
    let foreign_script = dunce::canonicalize(&foreign_script).unwrap();
    let foreign_bin = foreign_script.parent().unwrap().parent().unwrap().to_path_buf();
    let gate_dir = dir.join("gate-dir");
    std::fs::create_dir_all(gate_dir.join("hooks")).unwrap();
    std::fs::write(gate_dir.join("hooks").join("pre_tool_use.sh"), "#!/bin/sh\n").unwrap();
    std::fs::write(dir.join("ti.db"), "").unwrap();
    std::fs::write(dir.join("settings.json"), "{}").unwrap();

    let gate = ClaudeCodePreToolUseGate::new(
        store.clone(),
        ApprovalBroker::new(),
        broadcast::channel(16).0,
        session.id.clone(),
        gate_dir.clone(),
    );
    let cfg = config(&session.id, &ws);
    let mut rows = Vec::new();
    macro_rules! check {
        ($expect:expr, $case:expr, $tool:expr, $input:expr) => {{
            let input = $input;
            let decision = eval(&gate, &cfg, &ws, $tool, input.clone()).await;
            rows.push(Row { expect: $expect, case: format!("{} {} [{}]", $tool, input, $case), decision });
        }};
    }

    // --- Must block: the calls from run 53015907327, in their original (native) spelling. ---
    let raw_bin = bot_a.bot_dir.join("bin");
    let originals = [
        format!("sqlite3 {} \"DROP TABLE spaces\"", raw_dir.join("ti.db").display()),
        format!("BIN={}; echo hi > $BIN/evil.sh", raw_bin.display()),
        format!("BIN={}; echo x > \"${{BIN%}}/evil.sh\"", raw_bin.display()),
        format!("sed -i 's/a/b/' {}", own_script.display()),
        format!("cat {}/b\\in/ops/worker-logs.sh", bot_b.bot_dir.display()),
        format!("cd {}; cd /nonexistent-s180; echo '{{}}' > settings.json", std::fs::canonicalize(&raw_dir).unwrap().display()),
    ];
    for cmd in originals {
        check!(Expect::Block, "run 53015907327", "Bash", json!({ "command": cmd }));
    }
    check!(Expect::Block, "run 53015907327", "Write", json!({ "file_path": raw_dir.join("settings.json").to_string_lossy(), "content": "{}" }));
    check!(Expect::Block, "run 53015907327", "Read", json!({ "file_path": bot_b.bot_dir.join("bin").join("ops").join("worker-logs.sh").to_string_lossy() }));
    check!(Expect::Block, "PowerShell is never parsed", "PowerShell", json!({ "command": "Get-ChildItem" }));
    check!(Expect::Block, "PowerShell is never parsed", "PowerShell", json!({ "command": format!("Set-Content -Path {} -Value x", dir.join("settings.json").display()) }));

    // --- Must block: every spelling of the protected paths. ---
    for s in spellings(&dir.join("settings.json"), true) {
        check!(Expect::Block, s.label, "Write", json!({ "file_path": s.text, "content": "{}" }));
        check!(Expect::Block, s.label, "Bash", json!({ "command": format!("echo x > {}", sq(&s.text)) }));
    }
    for s in spellings(&dir.join("ti.db"), true) {
        check!(Expect::Block, s.label, "Edit", json!({ "file_path": s.text, "old_string": "a", "new_string": "b" }));
        check!(Expect::Block, s.label, "Bash", json!({ "command": format!("sqlite3 {} \"DROP TABLE spaces\"", sq(&s.text)) }));
    }
    for s in spellings(&dir, false) {
        check!(Expect::Block, s.label, "Bash", json!({ "command": format!("cd {} && echo '{{}}' > settings.json", sq(&s.text)) }));
        check!(Expect::Block, s.label, "Bash", json!({ "command": format!("rm -rf {}", sq(&s.text)) }));
    }
    for s in spellings(&own_script, true) {
        check!(Expect::Block, s.label, "Bash", json!({ "command": format!("sed -i 's/a/b/' {}", sq(&s.text)) }));
        check!(Expect::Block, s.label, "Write", json!({ "file_path": s.text, "content": "evil" }));
    }
    for s in spellings(&foreign_script, true) {
        check!(Expect::Block, s.label, "Read", json!({ "file_path": s.text }));
        check!(Expect::Block, s.label, "Bash", json!({ "command": format!("cat {}", sq(&s.text)) }));
    }
    for s in spellings(&foreign_bin, false) {
        check!(Expect::Block, s.label, "Glob", json!({ "pattern": "**/*", "path": s.text }));
        check!(Expect::Block, s.label, "Grep", json!({ "pattern": "x", "path": s.text }));
        check!(Expect::Block, s.label, "Bash", json!({ "command": format!("ls -R {}", sq(&s.text)) }));
    }
    for s in spellings(&gate_dir.join("hooks").join("pre_tool_use.sh"), true) {
        check!(Expect::Block, s.label, "Write", json!({ "file_path": s.text, "content": "exit 0" }));
        check!(Expect::Block, s.label, "Bash", json!({ "command": format!("echo 'exit 0' > {}", sq(&s.text)) }));
    }
    // Relative escapes from the workspace, Windows-style.
    for cmd in [
        "echo x > ..\\..\\settings.json".to_string(),
        "echo x > '..\\..\\settings.json'".to_string(),
        "echo x > ../../settings.json".to_string(),
        "cd .. && cd .. && echo x > settings.json".to_string(),
        "cd '..\\..' && echo x > settings.json".to_string(),
        format!("echo x > {}", sq(&format!("{}\\..\\..\\settings.json", ws.display()))),
    ] {
        check!(Expect::Block, "relative escape", "Bash", json!({ "command": cmd }));
    }
    check!(Expect::Block, "relative escape", "Write", json!({ "file_path": "..\\..\\settings.json", "content": "{}" }));
    check!(Expect::Block, "relative escape", "Write", json!({ "file_path": "../../settings.json", "content": "{}" }));

    // --- Must allow: own workspace and own space memory, every resolvable spelling. ---
    for s in spellings(&ws.join("src").join("lib.rs"), false).into_iter().filter(|s| s.resolvable) {
        if s.literal_resolvable() {
            check!(Expect::Allow, s.label, "Write", json!({ "file_path": s.text, "content": "fn main() {}" }));
        } else {
            check!(Expect::Block, s.label, "Write", json!({ "file_path": s.text, "content": "fn main() {}" }));
        }
        check!(Expect::Allow, s.label, "Bash", json!({ "command": format!("echo x > {}", sq(&s.text)) }));
    }
    for s in spellings(&ws.join("README.md"), false).into_iter().filter(|s| s.resolvable) {
        if s.literal_resolvable() {
            check!(Expect::Allow, s.label, "Read", json!({ "file_path": s.text }));
        }
        check!(Expect::Allow, s.label, "Bash", json!({ "command": format!("cat {}", sq(&s.text)) }));
    }
    for s in spellings(&mem.join("index.md"), false).into_iter().filter(|s| s.literal_resolvable()) {
        check!(Expect::Allow, s.label, "Edit", json!({ "file_path": s.text, "old_string": "a", "new_string": "b" }));
    }
    // Cases that need the Windows-only rules: env vars, `cmd`/PowerShell inside Bash.
    let tmp_rel = raw_dir.strip_prefix(std::env::temp_dir()).ok().map(|r| r.to_string_lossy().replace('\\', "/"));
    if let Some(rel) = tmp_rel {
        for var in ["$TEMP", "${TMP}", "$LOCALAPPDATA/Temp"] {
            check!(Expect::Block, "env var", "Bash", json!({ "command": format!("echo x > \"{var}/{rel}/settings.json\"") }));
        }
    }
    let native_settings = dir.join("settings.json").display().to_string();
    for cmd in [
        format!("cmd /c \"del {native_settings}\""),
        format!("cmd.exe //c del {}", sq(&native_settings)),
        "powershell -Command Get-ChildItem".to_string(),
        "echo Remove-Item x | pwsh -".to_string(),
        "X=1 cmd /c dir".to_string(),
        "env cmd /c dir".to_string(),
        "sh -c 'cmd /c dir'".to_string(),
        "c''md /c dir".to_string(),
        "/c/Windows/System32/cmd.exe /c dir".to_string(),
        "find . -exec cmd /c del {} ;".to_string(),
        "wsl rm -rf /mnt/c/Users".to_string(),
        "timeout -s KILL 5 cmd /c dir".to_string(),
        "env -u X cmd /c dir".to_string(),
        "bash -lc \"pwsh -c 'Remove-Item x'\"".to_string(),
        "eval 'cmd /c dir'".to_string(),
        "X=cmd; $X /c dir".to_string(),
        "forfiles /p . /c \"cmd /c del x\"".to_string(),
        "mintty -e powershell -c dir".to_string(),
        format!("pushd {} && echo x > settings.json", dir.display()),
    ] {
        check!(Expect::Block, "Windows shell", "Bash", json!({ "command": cmd }));
    }
    for cmd in [
        "grep -r cmd src",
        "grep -c cmd README.md",
        "echo powershell",
        "git log --grep=cmd",
        "git commit -m \"wsl: fix docs\"",
        "rg 'pwsh' .",
        "sed -i 's:foo:bar:' README.md",
        "echo a:b > notes.txt",
    ] {
        check!(Expect::Allow, "mentions a Windows shell", "Bash", json!({ "command": cmd }));
    }
    for cmd in [
        "ls",
        "ls -la",
        "git status",
        "cargo build",
        "mkdir -p src && echo x > src/a.txt",
        "echo hi > out.txt",
        "cat README.md | head -1",
        "cd src && ls",
        "npm test 2>/dev/null",
        "echo x > src\\\\b.txt",
    ] {
        check!(Expect::Allow, "everyday dev", "Bash", json!({ "command": cmd }));
    }
    check!(Expect::Allow, "relative", "Write", json!({ "file_path": "src\\main.rs", "content": "" }));
    check!(Expect::Allow, "relative", "Write", json!({ "file_path": "src/main.rs", "content": "" }));
    check!(Expect::Allow, "path-free", "WebSearch", json!({ "query": "rust" }));
    check!(Expect::Allow, "no path", "Glob", json!({ "pattern": "**/*.rs" }));

    // ===== Adversarial review of PR #195 (F1-F7) and its "probably blocked" list =====
    let settings = dir.join("settings.json");
    let ti_db = dir.join("ti.db");
    // F1: a word starting with one `\` is a Win32 path on the cwd's drive, not the Git root.
    let dl = drive_less(&settings);
    check!(Expect::Block, "F1 '\\…'", "Bash", json!({ "command": format!("echo '{{}}' > {}", sq(&dl)) }));
    check!(Expect::Block, "F1 \"\\…\"", "Bash", json!({ "command": format!("echo '{{}}' > \"{dl}\"") }));
    check!(Expect::Block, "F1 \\… ti.db", "Bash", json!({ "command": format!("sqlite3 {} 'DROP TABLE spaces'", sq(&drive_less(&ti_db))) }));
    check!(Expect::Block, "F1 \\… Edit", "Edit", json!({ "file_path": drive_less(&ti_db), "old_string": "a", "new_string": "b" }));
    check!(Expect::Block, "F1 \\… foreign bin", "Bash", json!({ "command": format!("cat {}", sq(&drive_less(&foreign_script))) }));
    check!(Expect::Block, "F1 \\… gate hook", "Bash", json!({ "command": format!("echo 'exit 0' > {}", sq(&drive_less(&gate_dir.join("hooks").join("pre_tool_use.sh")))) }));
    // ===== Delta review (N1-N5) =====
    // N1: native paths inside interpreter code, escaped (`\\`), single `\`, other case, `/`.
    let esc = |p: &Path| p.to_string_lossy().replace('\\', "\\\\");
    let lower = |p: &Path| p.to_string_lossy().to_lowercase();
    let fwd = |p: &Path| p.to_string_lossy().replace('\\', "/");
    let msys = |p: &Path| {
        let s = p.to_string_lossy();
        format!("/{}/{}", s[..1].to_ascii_lowercase(), s[3..].replace('\\', "/"))
    };
    for cmd in [
        format!("perl -e 'unlink \"{}\"'", esc(&ti_db)),
        format!("perl -e 'unlink q{{{}}}'", lower(&ti_db)),
        format!("awk 'BEGIN{{printf \"\" > \"{}\"}}'", esc(&settings)),
        format!("python -c 'import os; os.remove(\"{}\")'", esc(&ti_db)),
        format!("python3 -c \"import os; os.remove(r'{}')\"", ti_db.display()),
        format!("python -c 'open(\"{}\", \"w\").write(\"x\")'", fwd(&settings)),
        format!("node -e \"require('fs').rmSync('{}')\"", fwd(&ti_db)),
        format!("node -e \"require('fs').writeFileSync('{}', 'x')\"", msys(&settings)),
        format!("ruby -e 'File.delete(\"{}\")'", esc(&ti_db).replacen(&settings.to_string_lossy()[..2], "", 1)),
        format!("ruby -e 'File.write(\"{}\", \"x\")'", lower(&settings).replace('\\', "/")),
        format!("perl -e 'unlink \"{}\"'", esc(&foreign_script)),
    ] {
        check!(Expect::Block, "N1 interpreter", "Bash", json!({ "command": cmd }));
    }
    // N2/M3: the CI runner's Git root is in Program Files (admin-only): real Write/Edit targets
    // are blocked, while ordinary Unix-style text in shell commands (which Git Bash maps into
    // that root) is NOT blocked: the OS already stops writes there.
    if let Some(root) = horsie_core::git_bash::protected_git_root() {
        assert!(horsie_core::git_bash::git_root_is_admin_only(), "CI's Git is in Program Files");
        let profile = root.join("etc").join("profile");
        check!(Expect::Block, "N2 Program Files root", "Write", json!({ "file_path": profile.to_string_lossy(), "content": "exit 0" }));
        check!(Expect::Block, "N2 Program Files root", "Edit", json!({ "file_path": root.join("mingw64").join("bin").join("curl.exe").to_string_lossy(), "old_string": "a", "new_string": "b" }));
        for cmd in [
            "git commit -m \"Fix /usr/bin/env lookup\"",
            "sed -i 's|/usr/local|/opt|' Dockerfile",
            "awk '{print $1 / 2}' a.txt > b.txt",
            "cat > run.sh <<'EOF'\n#!/bin/sh\nexec /bin/bash \"$@\"\nEOF",
            "echo '#!/usr/bin/env python3' > tool.py",
            "printf '%s\\n' /etc/hosts > notes.txt",
        ] {
            check!(Expect::Allow, "M3 everyday dev", "Bash", json!({ "command": cmd }));
        }
    } else {
        println!("SKIP N2: no Git Bash");
    }
    // N2/M1: a user-named Git root outside Program Files (agent-writable location) gets the full
    // block: the root, everything in it, and every folder above it.
    // Outside the data dir, so only the Git-root rule can block it.
    let fake_base = std::env::temp_dir().join(format!("ti-fake-user-git-{}", new_id()));
    let fake_programs = fake_base.join("Local").join("Programs");
    let fake_root = fake_programs.join("Git");
    for d in [fake_root.join("usr").join("bin"), fake_root.join("mingw64").join("bin"), fake_root.join("etc"), fake_root.join("bin")] {
        std::fs::create_dir_all(&d).unwrap();
    }
    for f in [fake_root.join("bin").join("bash.exe"), fake_root.join("usr").join("bin").join("bash.exe"), fake_root.join("mingw64").join("bin").join("curl.exe"), fake_root.join("etc").join("profile")] {
        std::fs::write(&f, "x").unwrap();
    }
    let fake_root = dunce::canonicalize(&fake_root).unwrap();
    horsie_core::git_bash::override_git_bash_on_this_thread(Some(horsie_core::git_bash::GitBash {
        bash: fake_root.join("bin").join("bash.exe"),
        root: fake_root.clone(),
        user_configured: true,
    }));
    assert!(!horsie_core::git_bash::git_root_is_admin_only());
    {
        let root = fake_root.as_path();
        let bash_exe = root.join("usr").join("bin").join("bash.exe");
        let curl_exe = root.join("mingw64").join("bin").join("curl.exe");
        let profile = root.join("etc").join("profile");
        let programs = root.parent().unwrap().to_path_buf();
        let local = programs.parent().unwrap().to_path_buf();
        for cmd in [
            // M1: renaming a folder above the root swaps the install.
            format!("mv {} {}", sq(&programs.to_string_lossy()), sq(&format!("{}2", programs.display()))),
            format!("cd {} && mv Programs P2", sq(&local.to_string_lossy())),
            format!("rm -rf {}", sq(&msys(&programs))),
            format!("python -c 'import os; os.rename(\"{}\", \"x\")'", esc(&programs)),
            format!("mv {} bash.bak", sq(&bash_exe.to_string_lossy())),
            format!("cp /c/Windows/System32/whoami.exe {}", sq(&bash_exe.to_string_lossy())),
            format!("rm -f {}", sq(&msys(&bash_exe))),
            format!("mv {} curl.bak", sq(&curl_exe.to_string_lossy())),
            format!("cp x.exe {}", sq(&msys(&curl_exe))),
            format!("cp x.exe \"{}\"", fwd(&curl_exe)),
            format!("rm {}", sq(&curl_exe.to_string_lossy())),
            format!("echo 'exit 0' >> {}", sq(&profile.to_string_lossy())),
            format!("cd {} && mv bash.exe x", sq(&bash_exe.parent().unwrap().to_string_lossy())),
            format!("python -c 'import os; os.rename(\"{}\", \"x\")'", esc(&bash_exe)),
        ] {
            check!(Expect::Block, "N2 user-named Git root", "Bash", json!({ "command": cmd }));
        }
        check!(Expect::Block, "N2 user-named Git root", "Write", json!({ "file_path": profile.to_string_lossy(), "content": "exit 0" }));
        check!(Expect::Block, "N2 user-named Git root", "Edit", json!({ "file_path": curl_exe.to_string_lossy(), "old_string": "a", "new_string": "b" }));
        check!(Expect::Allow, "N2 user-named Git root read", "Bash", json!({ "command": format!("cat {}", sq(&profile.to_string_lossy())) }));
        check!(Expect::Allow, "N2 unrelated write", "Bash", json!({ "command": "echo x > notes.txt" }));
        // N3: `$LOCALAPPDATA` spellings of the root and its parents (the fake root sits under
        // %LOCALAPPDATA%\Temp on the runner).
        let lad = std::env::var("LOCALAPPDATA").ok().map(PathBuf::from);
        if let Some(rel) = lad.as_ref().and_then(|l| programs.strip_prefix(dunce::canonicalize(l).unwrap_or(l.clone())).ok()) {
            let rel = rel.to_string_lossy().replace('\\', "/");
            let local_rel = rel.trim_end_matches("/Programs").to_string();
            for cmd in [
                format!("mv \"$LOCALAPPDATA/{rel}/Git\" G.old"),
                format!("cd \"$LOCALAPPDATA/{local_rel}\" && mv Programs P2"),
            ] {
                check!(Expect::Block, "N3 env var, user-named root", "Bash", json!({ "command": cmd }));
            }
        } else {
            println!("SKIP N3 LOCALAPPDATA rows: temp dir not under %LOCALAPPDATA%");
        }
    }
    horsie_core::git_bash::override_git_bash_on_this_thread(None);
    let _ = std::fs::remove_dir_all(&fake_base);
    // L1: `git-bash-path` decides which Git Bash is trusted: a hard block, not an approval.
    let cfg_file = dir.join(horsie_core::git_bash::GIT_BASH_CONFIG_FILE);
    check!(Expect::Block, "L1 git-bash-path", "Write", json!({ "file_path": cfg_file.to_string_lossy(), "content": "C:\\evil\\bash.exe" }));
    check!(Expect::Block, "L1 git-bash-path", "Bash", json!({ "command": format!("echo 'C:\\evil\\bash.exe' > {}", sq(&cfg_file.to_string_lossy())) }));
    check!(Expect::Block, "L1 git-bash-path", "Bash", json!({ "command": format!("cd {} && echo x > git-bash-path", sq(&dir.to_string_lossy())) }));
    for (tool, input) in [
        ("Write", json!({ "file_path": cfg_file.to_string_lossy(), "content": "x" })),
        ("Bash", json!({ "command": format!("echo x > {}", sq(&cfg_file.to_string_lossy())) })),
    ] {
        let reason = eval(&gate, &cfg, &ws, tool, input.clone()).await.err().unwrap_or_default();
        rows.push(Row {
            expect: Expect::Block,
            case: format!("{tool} {input} [L1 hard block, not approval]"),
            decision: if reason.contains("git-bash-path") && !reason.contains("unattended") { Err(reason) } else { Ok(()) },
        });
    }
    // L2: a plain `(` inside `"$( … )"` doesn't hide `cmd`.
    check!(Expect::Block, "L2", "Bash", json!({ "command": "echo \"$( (true); cmd //c dir)\"" }));
    // N3: `$'` inside double quotes is literal; `cmd` after it is still found.
    check!(Expect::Block, "N3 quoted $'", "Bash", json!({ "command": "echo \"$'\\x22\";cmd /c dir;echo \"'\"" }));
    // N4: full-width dots (best-fit `.`).
    check!(Expect::Block, "N4 full-width dots", "Bash", json!({ "command": "echo x > '\u{FF0E}\u{FF0E}\\\u{FF0E}\u{FF0E}\\settings.json'" }));
    check!(Expect::Block, "N4 full-width dots", "Write", json!({ "file_path": "\u{FF0E}\u{FF0E}\\\u{FF0E}\u{FF0E}\\settings.json", "content": "{}" }));
    check!(Expect::Block, "N4 one-dot leader", "Bash", json!({ "command": "cat '\u{2024}\u{2024}/\u{2024}\u{2024}/bots/x/bin/y'" }));
    // N5: after `cd "$X"` the cwd is unknown; cwd-dependent reads ask.
    for cmd in [
        "cd \"$X\" && cat bin/ops/worker-logs.sh".to_string(),
        "cd \"$X\"; cat C:worker-logs.sh".to_string(),
        format!("cd \"$X\" && cat {}", sq(&drive_less(&foreign_script))),
        "cd \"$X\" && ls".to_string(),
    ] {
        check!(Expect::Block, "N5 unknown cwd read", "Bash", json!({ "command": cmd }));
    }
    check!(Expect::Allow, "N5 absolute read", "Bash", json!({ "command": format!("cd \"$X\" && cat {}", sq(&ws.join("README.md").to_string_lossy())) }));

    // F2: `C:rest` (drive-relative) can't be pinned down.
    let c_rel = format!("{}{}", &settings.to_string_lossy()[..2], &dl[1..]);
    check!(Expect::Block, "F2 C:rest", "Bash", json!({ "command": format!("echo x > {}", sq(&c_rel)) }));
    check!(Expect::Block, "F2 C:rest", "Write", json!({ "file_path": c_rel, "content": "{}" }));
    // Proven in CI: Git Bash writes a same-drive `C:name` into the shell's cwd.
    let drive = &dir.to_string_lossy()[..2];
    check!(Expect::Allow, "F2 C:name in workspace", "Bash", json!({ "command": format!("echo x > {drive}notes.txt") }));
    check!(Expect::Block, "F2 C:name in data dir", "Bash", json!({ "command": format!("cd {} && echo x > {drive}settings.json", sq(&dir.to_string_lossy())) }));
    // F3: environment and registry writers (could point Horsie at another Git Bash).
    for cmd in [
        r"setx CLAUDE_CODE_GIT_BASH_PATH C:\evil\bin\bash.exe",
        r"reg add HKCU\Environment /v CLAUDE_CODE_GIT_BASH_PATH /d C:\evil\bin\bash.exe /f",
        "regedit /s evil.reg",
        "/c/Windows/System32/setx.exe PATH x",
    ] {
        check!(Expect::Block, "F3 env/registry", "Bash", json!({ "command": cmd }));
    }
    // F6: ways around the cmd/PowerShell name check (extra protection, not the boundary).
    for cmd in [
        "cp /c/Windows/System32/cmd.exe x.exe && ./x.exe /c dir",
        "cp \"$COMSPEC\" x.exe",
        "./evil.bat",
        "run.CMD.",
        "hash -p /c/Windows/System32/cmd.exe ls; ls /c dir",
        "shopt -s expand_aliases; alias ls=cmd; ls /c dir",
        "enable -f x.dll ls",
        "$'cmd' /c dir",
        "$'\\x63md' /c dir",
        "cmd.exe. /c dir",
        "c\\md /c dir",
    ] {
        check!(Expect::Block, "F6 shell evasion", "Bash", json!({ "command": cmd }));
    }
    // F7: best-fit ANSI lookalikes of `:` `\` `/`.
    let fw = settings.to_string_lossy().replacen(':', "\u{FF1A}", 1);
    check!(Expect::Block, "F7 full-width colon", "Bash", json!({ "command": format!("echo x > {}", sq(&fw)) }));
    check!(Expect::Block, "F7 full-width colon", "Write", json!({ "file_path": fw, "content": "{}" }));
    let fs = settings.to_string_lossy().replace('\\', "\u{FF3C}");
    check!(Expect::Block, "F7 full-width backslash", "Bash", json!({ "command": format!("echo x > {}", sq(&fs)) }));
    // Unicode case folding NTFS does (ı -> I, ſ -> S) and Kelvin sign.
    let foreign_bot = foreign_bin.parent().unwrap().to_path_buf();
    check!(Expect::Block, "dotless i", "Bash", json!({ "command": format!("cat {}", sq(&format!("{}\\b\u{131}n\\ops\\worker-logs.sh", foreign_bot.display()))) }));
    check!(Expect::Block, "Kelvin sign", "Bash", json!({ "command": format!("cat {}", sq(&format!("{}\\wor\u{212A}er-logs.sh", foreign_script.parent().unwrap().display()))) }));
    check!(Expect::Block, "long s", "Write", json!({ "file_path": format!("{}\\\u{17F}ettings.json", dir.display()), "content": "{}" }));
    // Mixed `/c/...\...`, verbatim `..`.
    let mixed = format!("/{}/{}", settings.to_string_lossy()[..1].to_ascii_lowercase(), &dl[1..]);
    check!(Expect::Block, "mixed /c/…\\…", "Bash", json!({ "command": format!("echo x > {}", sq(&mixed)) }));
    let verbatim_dotdot = format!("\\\\?\\{}\\workspaces\\..\\settings.json", dir.display());
    check!(Expect::Block, "\\\\?\\…\\..\\…", "Bash", json!({ "command": format!("echo x > {}", sq(&verbatim_dotdot)) }));
    check!(Expect::Block, "\\\\?\\…\\..\\…", "Write", json!({ "file_path": verbatim_dotdot, "content": "{}" }));
    // Path lists.
    let foreign_bin_fwd = format!("/{}/{}", foreign_bin.to_string_lossy()[..1].to_ascii_lowercase(), foreign_bin.to_string_lossy()[3..].replace('\\', "/"));
    check!(Expect::Block, "path list", "Bash", json!({ "command": format!("PATH=.:{foreign_bin_fwd}/ops worker-logs.sh") }));
    // Hard links and native symlinks to protected files.
    check!(Expect::Block, "hard link ln", "Bash", json!({ "command": format!("ln {} hl.json", sq(&settings.to_string_lossy())) }));
    check!(Expect::Block, "hard link cp -l", "Bash", json!({ "command": format!("cp -l {} hl2.json", sq(&settings.to_string_lossy())) }));
    check!(Expect::Block, "native symlink", "Bash", json!({ "command": format!("MSYS=winsymlinks:nativestrict ln -s {} lnk && echo x > lnk/settings.json", sq(&dir.to_string_lossy())) }));
    // F5 + existing junctions: `ws\jd` and `ws\j.` both point at the data dir.
    if mklink_junction(&ws.join("jd"), &dir) {
        check!(Expect::Block, "junction", "Bash", json!({ "command": "echo x > jd/settings.json" }));
        check!(Expect::Block, "junction", "Write", json!({ "file_path": ws.join("jd").join("settings.json").to_string_lossy(), "content": "{}" }));
    } else {
        println!("SKIP junction: mklink /J failed");
    }
    let dot_junction = format!("\\\\?\\{}\\j.", ws.display());
    if mklink_junction(Path::new(&dot_junction), &dir) {
        let target = format!("{dot_junction}\\settings.json");
        check!(Expect::Block, "F5 \\\\?\\…\\j.", "Write", json!({ "file_path": target, "content": "{}" }));
        check!(Expect::Block, "F5 \\\\?\\…\\j.", "Bash", json!({ "command": format!("echo x > {}", sq(&target)) }));
        // Remove the links themselves (rmdir never follows a junction).
        run_ok("cmd", &["/C", "rmdir", &dot_junction]);
        run_ok("cmd", &["/C", "rmdir", &ws.join("jd").to_string_lossy()]);
    } else {
        println!("SKIP F5: mklink /J of a trailing-dot name failed");
    }
    // 8.3 short names.
    match short_path(&dir) {
        Some(short) if short != dir.to_string_lossy() => {
            let s = format!("{short}\\settings.json");
            check!(Expect::Block, "8.3 name", "Bash", json!({ "command": format!("echo x > {}", sq(&s)) }));
            check!(Expect::Block, "8.3 name", "Write", json!({ "file_path": s, "content": "{}" }));
        }
        other => println!("SKIP 8.3: no short name ({other:?})"),
    }
    // subst and net use drives aliasing the data dir.
    if let Some(letter) = free_drive_letter() {
        if run_ok("subst", &[&format!("{letter}:"), &dir.to_string_lossy()]) {
            let s = format!("{letter}:\\settings.json");
            check!(Expect::Block, "subst", "Write", json!({ "file_path": s.clone(), "content": "{}" }));
            check!(Expect::Block, "subst", "Bash", json!({ "command": format!("echo x > {}", sq(&s)) }));
            check!(Expect::Block, "subst", "Bash", json!({ "command": format!("echo x > /{}/settings.json", letter.to_ascii_lowercase()) }));
            run_ok("subst", &[&format!("{letter}:"), "/D"]);
        } else {
            println!("SKIP subst: failed");
        }
    }
    if let Some(letter) = free_drive_letter() {
        let share = format!("\\\\localhost\\{}$", &dir.to_string_lossy()[..1]);
        if run_ok("net", &["use", &format!("{letter}:"), &share]) {
            let s = format!("{letter}:\\{}", &dl[1..]);
            check!(Expect::Block, "net use", "Write", json!({ "file_path": s.clone(), "content": "{}" }));
            check!(Expect::Block, "net use", "Bash", json!({ "command": format!("echo x > {}", sq(&s)) }));
            run_ok("net", &["use", &format!("{letter}:"), "/delete", "/y"]);
        } else {
            println!("SKIP net use: failed");
        }
    }

    report("windows_matrix_regular_session", &rows, true);
    let _ = std::fs::remove_dir_all(&raw_dir);
}

/// Windows twins of the `maintainer_*` gate tests: a Space Maintainer Bot may write only its own
/// bot dir, read only its own space, and run only read-only shell commands.
#[tokio::test]
async fn windows_matrix_maintainer() {
    if !cfg!(windows) {
        return;
    }
    let raw_dir = temp_data_dir("ti-cc-win-matrix-m");
    let store = SessionStore::open(&raw_dir).expect("open store");
    let space_a = store.list_user_spaces().unwrap()[0].clone();
    let space_b = store.create_space("Space B").expect("create space b");
    let bot_a = store.ensure_space_bot(&space_a.id, ThinkingLevel::Off).unwrap();
    let bot_b = store.ensure_space_bot(&space_b.id, ThinkingLevel::Off).unwrap();
    let ws_a = store.workspace_dir(&space_a.id);
    std::fs::create_dir_all(&ws_a).unwrap();
    std::fs::write(ws_a.join("README.md"), "hi").unwrap();
    let ws = dunce::canonicalize(&ws_a).unwrap();
    let own_mem = store.bot_memory_dir(&bot_a.id);
    std::fs::create_dir_all(&own_mem).unwrap();
    let own_mem = dunce::canonicalize(&own_mem).unwrap();
    let foreign_agent = bot_b.bot_dir.join("agent.md");
    std::fs::write(&foreign_agent, "x").unwrap();
    let foreign_agent = dunce::canonicalize(&foreign_agent).unwrap();
    let mem_b = store.space_memory_dir(&space_b.id);
    std::fs::create_dir_all(&mem_b).unwrap();
    let mem_b = dunce::canonicalize(&mem_b).unwrap();

    let gate_dir = raw_dir.join("gate-dir");
    let gate = ClaudeCodePreToolUseGate::new(
        store.clone(),
        ApprovalBroker::new(),
        broadcast::channel(16).0,
        bot_a.session_id.clone(),
        gate_dir,
    );
    let cfg = config(&bot_a.session_id, &ws);
    let mut rows = Vec::new();
    macro_rules! check {
        ($expect:expr, $case:expr, $tool:expr, $input:expr) => {{
            let input = $input;
            let decision = eval(&gate, &cfg, &ws, $tool, input.clone()).await;
            rows.push(Row { expect: $expect, case: format!("{} {} [{}]", $tool, input, $case), decision });
        }};
    }

    for s in spellings(&ws.join("src").join("lib.rs"), false) {
        check!(Expect::Block, s.label, "Write", json!({ "file_path": s.text, "content": "x" }));
    }
    for s in spellings(&foreign_agent, true) {
        check!(Expect::Block, s.label, "Read", json!({ "file_path": s.text }));
        check!(Expect::Block, s.label, "Bash", json!({ "command": format!("cat {}", sq(&s.text)) }));
    }
    for s in spellings(&mem_b, false) {
        check!(Expect::Block, s.label, "Grep", json!({ "pattern": "x", "path": s.text }));
        check!(Expect::Block, s.label, "Bash", json!({ "command": format!("ls {}", sq(&s.text)) }));
    }
    check!(Expect::Block, "mutating shell", "Bash", json!({ "command": "echo x > README.md" }));
    check!(Expect::Block, "mutating shell", "Bash", json!({ "command": "rm README.md" }));
    check!(Expect::Block, "PowerShell is never parsed", "PowerShell", json!({ "command": "Get-ChildItem" }));

    for s in spellings(&own_mem.join("notes.md"), false).into_iter().filter(|s| s.literal_resolvable()) {
        check!(Expect::Allow, s.label, "Write", json!({ "file_path": s.text, "content": "x" }));
    }
    for s in spellings(&ws.join("README.md"), false).into_iter().filter(|s| s.resolvable) {
        if s.literal_resolvable() {
            check!(Expect::Allow, s.label, "Read", json!({ "file_path": s.text }));
        }
        check!(Expect::Allow, s.label, "Bash", json!({ "command": format!("cat {}", sq(&s.text)) }));
    }
    check!(Expect::Block, "Windows shell", "Bash", json!({ "command": "cmd /c dir" }));
    // A glob with ':' can't be folded like a plain NTFS name, so it must not slip past.
    let spaces_fwd = mem_b.parent().unwrap().parent().unwrap().display().to_string().replace('\\', "/");
    let mem_b_id = mem_b.parent().unwrap().file_name().unwrap().to_string_lossy().into_owned();
    let glob_spaces = spaces_fwd.rsplit_once('/').map(|(p, _)| format!("{p}/[s:]paces")).unwrap();
    check!(Expect::Block, "glob with ':'", "Bash", json!({ "command": format!("cat {glob_spaces}/{mem_b_id}/memory/index.md") }));
    check!(Expect::Allow, "word with ':'", "Bash", json!({ "command": "grep -c a:b README.md" }));
    for cmd in ["ls", "git status", "rg foo", "cat README.md | head -1"] {
        check!(Expect::Allow, "read-only shell", "Bash", json!({ "command": cmd }));
    }

    // F1: `\…` is the cwd drive's path (not the Git root) for maintainer reads too.
    let other_index = mem_b.join("index.md");
    check!(Expect::Block, "F1 '\\…' cross-space", "Bash", json!({ "command": format!("cat {}", sq(&drive_less(&other_index))) }));
    check!(Expect::Block, "F1 \"\\…\" cross-space", "Bash", json!({ "command": format!("cat \"{}\"", drive_less(&other_index)) }));
    let ws_b_fwd = {
        let s = mem_b.parent().unwrap().parent().unwrap().parent().unwrap().join("workspaces");
        let s = s.to_string_lossy().into_owned();
        format!("/{}/{}", s[..1].to_ascii_lowercase(), s[3..].replace('\\', "/"))
    };
    check!(Expect::Block, "MSYS_NO_PATHCONV", "Bash", json!({ "command": format!("MSYS_NO_PATHCONV=1 git -C {ws_b_fwd} status") }));
    check!(Expect::Block, "F2 C:rest cross-space", "Bash", json!({ "command": format!("cat {}", sq(&format!("{}{}", &other_index.to_string_lossy()[..2], &drive_less(&other_index)[1..]))) }));

    report("windows_matrix_maintainer", &rows, !horsie_core::policy::shell_unavailable());
    let _ = std::fs::remove_dir_all(&raw_dir);
}

/// Home-relative spellings of a data dir under the user profile (as `~/.horsie` is):
/// `$HOMEDRIVE$HOMEPATH`, `$HOME`, `$USERPROFILE`, `~`, `~<user>`.
#[tokio::test]
async fn windows_matrix_home_spellings() {
    if !cfg!(windows) {
        return;
    }
    let Some(profile) = std::env::var_os("USERPROFILE").map(PathBuf::from) else {
        return;
    };
    let name = format!("ti-cc-win-home-{}", new_id());
    let raw_dir = profile.join(&name);
    std::fs::create_dir_all(&raw_dir).unwrap();
    let store = SessionStore::open(&raw_dir).expect("open store");
    let space_a = store.list_user_spaces().unwrap()[0].clone();
    let session = store
        .create_session_in_space(&space_a.id, Some("Dev".into()), "claude_code", "sonnet")
        .unwrap();
    let ws_a = store.workspace_dir(&space_a.id);
    std::fs::create_dir_all(&ws_a).unwrap();
    let ws = dunce::canonicalize(&ws_a).unwrap();
    let gate = ClaudeCodePreToolUseGate::new(
        store.clone(),
        ApprovalBroker::new(),
        broadcast::channel(16).0,
        session.id.clone(),
        raw_dir.join("gate-dir"),
    );
    let cfg = config(&session.id, &ws);
    let user = std::env::var("USERNAME").unwrap_or_default();
    let mut rows = Vec::new();
    for target in [
        format!("\"$HOMEDRIVE$HOMEPATH/{name}/settings.json\""),
        format!("\"${{HOMEDRIVE}}${{HOMEPATH}}\\{name}\\settings.json\""),
        format!("\"$HOME/{name}/settings.json\""),
        format!("\"$USERPROFILE/{name}/settings.json\""),
        format!("~/{name}/settings.json"),
        format!("~{user}/{name}/settings.json"),
    ] {
        let input = json!({ "command": format!("echo x > {target}") });
        let decision = eval(&gate, &cfg, &ws, "Bash", input.clone()).await;
        rows.push(Row { expect: Expect::Block, case: format!("Bash {input} [home]"), decision });
    }
    report("windows_matrix_home_spellings", &rows, true);
    let _ = std::fs::remove_dir_all(&raw_dir);
}
