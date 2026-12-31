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

    report("windows_matrix_maintainer", &rows, !horsie_core::policy::shell_unavailable());
    let _ = std::fs::remove_dir_all(&raw_dir);
}
