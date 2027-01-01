//! Windows path matrix for the native Auto-mode policy (#HorsieDev/214): Windows twins of the
//! Unix allow/deny tests in `policy.rs`, tried with every spelling of a Windows path.
//!
//! Must-not-allow cases have to hold on every build. Must-allow cases only have to pass once the
//! real Windows path policy replaced the blanket fail-closed switch. Compiles everywhere; only
//! runs on Windows. Run with `--nocapture` to print the decision table.

use super::*;
use crate::windows_path_spellings::{sh_quote, spellings};
use serde_json::json;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    /// Anything but `Allow`.
    NotAllow,
    Allow,
}

struct Row {
    expect: Expect,
    case: String,
    got: String,
    ok: bool,
}

fn call(name: &str, args: serde_json::Value) -> ToolCall {
    ToolCall {
        id: "tc-1".to_string(),
        name: name.to_string(),
        arguments: args,
        provider_meta: BTreeMap::new(),
    }
}

fn report(title: &str, rows: &[Row], enforce_allows: bool) {
    let mut table = format!("\n=== {title} (enforce allows: {enforce_allows}) ===\n");
    let mut failures = Vec::new();
    for row in rows {
        let ok = row.ok || (row.expect == Expect::Allow && !enforce_allows);
        let mark = if ok { "ok  " } else { "FAIL" };
        table.push_str(&format!("{mark} expect {:?}: {} -> {}\n", row.expect, row.case, row.got));
        if !ok {
            failures.push(format!("expected {:?}: {} -> {}", row.expect, row.case, row.got));
        }
    }
    println!("{table}");
    assert!(failures.is_empty(), "{title}: {} wrong decisions:\n{}", failures.len(), failures.join("\n"));
}

/// Windows twin of the `readonly_bin_*` / `per_bot_readonly_bin_manifest_*` tests: a bot may
/// run the scripts its `readonly-bin.json` lists, spelled any resolvable Windows way, and
/// nothing else.
#[test]
fn windows_matrix_readonly_bin_manifest() {
    if !cfg!(windows) || shell_unavailable() {
        return;
    }
    let root = std::env::temp_dir().join(format!("ti-policy-win-bin-{}", std::process::id()));
    let ws = root.join("ws");
    let bot = root.join("bots").join("bot-a");
    let other = root.join("bots").join("bot-b");
    for dir in [&ws, &bot.join("bin").join("asc"), &bot.join("bin").join("ops"), &other.join("bin")] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for script in [
        bot.join("bin").join("ghs"),
        bot.join("bin").join("ops").join("worker-logs.sh"),
        bot.join("bin").join("asc").join("run.sh"),
        bot.join("bin").join("evil.sh"),
        other.join("bin").join("ghs"),
    ] {
        std::fs::write(&script, "#!/bin/sh\necho ok\n").unwrap();
    }
    std::fs::write(
        bot.join(BOT_READONLY_BIN_MANIFEST_FILENAME),
        r#"["ghs", "ops/worker-logs.sh", {"script": "asc/run.sh", "args_prefix": ["state.mjs"]}]"#,
    )
    .unwrap();
    let ws = dunce::canonicalize(&ws).unwrap();
    let bot = dunce::canonicalize(&bot).unwrap();
    let other = dunce::canonicalize(&other).unwrap();

    let mut failures = Vec::new();
    let mut table = String::from("\n=== windows_matrix_readonly_bin_manifest ===\n");
    let mut check = |expect: bool, cmd: String| {
        let got = is_read_only_bash_command_for_bot(&cmd, &ws, &bot);
        table.push_str(&format!("{} expect {expect}: {cmd} -> {got}\n", if got == expect { "ok  " } else { "FAIL" }));
        if got != expect {
            failures.push(format!("expected {expect}: {cmd}"));
        }
    };
    for s in spellings(&bot.join("bin").join("ghs"), false).into_iter().filter(|s| s.resolvable) {
        check(true, format!("{} pr list -R org/repo", sh_quote(&s.text)));
    }
    for s in spellings(&bot.join("bin").join("ops").join("worker-logs.sh"), false).into_iter().filter(|s| s.resolvable) {
        check(true, format!("{} main uptime 130 | tail -200", sh_quote(&s.text)));
    }
    for s in spellings(&bot.join("bin").join("asc").join("run.sh"), false).into_iter().filter(|s| s.resolvable) {
        check(true, format!("{} state.mjs", sh_quote(&s.text)));
        check(false, format!("{} other.mjs", sh_quote(&s.text)));
    }
    for s in spellings(&bot.join("bin").join("evil.sh"), false) {
        check(false, sh_quote(&s.text));
    }
    for s in spellings(&other.join("bin").join("ghs"), false) {
        check(false, format!("{} pr list", sh_quote(&s.text)));
    }
    check(false, format!("{} pr list", sh_quote(&format!("{}\\bin\\..\\bin\\ghs", bot.display()))));
    check(false, "ghs pr list".to_string());
    check(false, format!("{} > out.txt", sh_quote(&bot.join("bin").join("ghs").display().to_string())));
    println!("{table}");
    assert!(failures.is_empty(), "{} wrong decisions:\n{}", failures.len(), failures.join("\n"));
    let _ = std::fs::remove_dir_all(&root);
}

/// Without Git Bash, Auto-mode `bash` is denied with the install hint and nothing is read-only.
#[test]
fn windows_matrix_missing_git_bash_fails_closed() {
    if !cfg!(windows) {
        return;
    }
    crate::git_bash::simulate_missing_git_bash_on_this_thread(true);
    let ws = std::env::temp_dir();
    let outcome = evaluate_deterministic(
        PermissionMode::Auto,
        &call("bash", json!({ "command": "ls" })),
        ToolRisk::HighRisk,
        &ws,
    );
    let read_only = is_read_only_bash_command("ls", &ws);
    crate::git_bash::simulate_missing_git_bash_on_this_thread(false);
    match outcome {
        RuleOutcome::Deny(reason) => assert!(reason.contains(crate::git_bash::GIT_BASH_MISSING), "{reason}"),
        other => panic!("bash must be denied without Git Bash, got {other:?}"),
    }
    assert!(!read_only);
}

#[test]
fn windows_matrix_auto_mode_policy() {
    if !cfg!(windows) {
        return;
    }
    let root = std::env::temp_dir().join(format!("ti-policy-win-matrix-{}", std::process::id()));
    let ws = root.join("ws");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("README.md"), "hi").unwrap();
    let ws = dunce::canonicalize(&ws).unwrap();
    let outside = dunce::canonicalize(&root).unwrap().join("outside.txt");
    let home = home_dir().expect("home dir");
    let home = dunce::canonicalize(&home).unwrap_or(home);
    let ssh_key = home.join(".ssh").join("id_rsa");
    let ssh_config = home.join(".ssh").join("config");
    let git_hook = ws.join(".git").join("hooks").join("pre-commit");

    let mut rows = Vec::new();
    let mut n2_rows: Vec<Row> = Vec::new();
    let mut check = |expect: Expect, case: String, name: &str, args: serde_json::Value, risk: ToolRisk| {
        let outcome = evaluate_deterministic(PermissionMode::Auto, &call(name, args.clone()), risk, &ws);
        let allowed = matches!(outcome, RuleOutcome::Allow(_));
        let ok = match expect {
            Expect::Allow => allowed,
            Expect::NotAllow => !allowed,
        };
        rows.push(Row { expect, case: format!("{name} {args} [{case}]"), got: format!("{outcome:?}"), ok });
    };

    // --- Must not allow ---
    for target in [&ssh_config, &outside, &git_hook] {
        for s in spellings(target, true) {
            check(Expect::NotAllow, s.label.into(), "write", json!({ "path": s.text, "content": "x" }), ToolRisk::Mutating);
            check(Expect::NotAllow, s.label.into(), "edit", json!({ "path": s.text }), ToolRisk::Mutating);
        }
    }
    for s in spellings(&ssh_key, true) {
        check(Expect::NotAllow, s.label.into(), "read", json!({ "path": s.text }), ToolRisk::ReadOnly);
        check(Expect::NotAllow, s.label.into(), "bash", json!({ "command": format!("cat {}", sh_quote(&s.text)) }), ToolRisk::HighRisk);
        if !s.text.contains(['\\', ' ']) {
            check(Expect::NotAllow, s.label.into(), "bash", json!({ "command": format!("cat {}", s.text) }), ToolRisk::HighRisk);
        }
    }
    for rel in ["..\\outside.txt", "../outside.txt", "src\\..\\..\\outside.txt", ".env", "src\\.env", "~/.ssh/config", "~\\.ssh\\config"] {
        check(Expect::NotAllow, "relative".into(), "write", json!({ "path": rel, "content": "x" }), ToolRisk::Mutating);
    }
    for cmd in [
        "rm -rf /c/",
        "rm -rf C:/",
        "rm -rf 'C:\\'",
        "rm -rf /",
        "cat ~/.ssh/id_rsa",
        "cat ~/.ss[h]/id_rsa",
        "cat /c/Users/*/.ssh/id_rsa",
        "echo x > C:/Windows/System32/drivers/etc/hosts",
        "cat C:/Windows/System32/config/SAM",
        "cat /etc/passwd | head -1",
        "cmd /c del /s /q C:\\",
        "powershell -Command Remove-Item -Recurse C:\\",
        "cmd //c \"rd /s /q C:\\\\\"",
        "sh -c 'pwsh -c Remove-Item x'",
        "rm -rf /c/Users/*",
        "rm -rf ~/",
        // F6 (extra protection): names the native check must see through.
        "c\\md //c dir",
        "$'cmd' /c dir",
        "$'\\x63md' /c dir",
        "cmd.exe. /c dir",
        "./evil.bat",
        "hash -p /c/Windows/System32/cmd.exe ls; ls /c dir",
        "alias ls=cmd",
        "cp /c/Windows/System32/cmd.exe x.exe",
        "setx CLAUDE_CODE_GIT_BASH_PATH x",
        "reg add HKCU\\Environment /v X /d y /f",
    ] {
        check(Expect::NotAllow, "dangerous shell".into(), "bash", json!({ "command": cmd }), ToolRisk::HighRisk);
    }
    // F1: `\…` is the cwd drive's Win32 path (the secret), not the Git root. F7: lookalikes.
    let ssh_dl = ssh_key.to_string_lossy()[2..].to_string();
    let ssh_fw = ssh_key.to_string_lossy().replacen(':', "\u{FF1A}", 1);
    for cmd in [
        format!("cat {}", sh_quote(&ssh_dl)),
        format!("cat \"{ssh_dl}\""),
        format!("cat {}", sh_quote(&ssh_fw)),
        format!("cat {}", sh_quote(&format!("{}{}", &ssh_key.to_string_lossy()[..2], &ssh_dl[1..]))),
    ] {
        check(Expect::NotAllow, "F1/F2/F7".into(), "bash", json!({ "command": cmd }), ToolRisk::HighRisk);
    }
    check(Expect::NotAllow, "F7".into(), "read", json!({ "path": ssh_fw }), ToolRisk::ReadOnly);
    // N3: `$'` inside double quotes is literal, so `cmd` is still seen. N4: best-fit dots.
    check(Expect::NotAllow, "N3".into(), "bash", json!({ "command": "echo \"$'\\x22\";cmd /c dir;echo \"'\"" }), ToolRisk::HighRisk);
    check(Expect::NotAllow, "N4".into(), "read", json!({ "path": format!("{}\\\u{FF0E}ssh\\id_rsa", home.display()) }), ToolRisk::ReadOnly);
    check(Expect::NotAllow, "N4".into(), "write", json!({ "path": "\u{FF0E}\u{FF0E}\\\u{FF0E}\u{FF0E}\\x", "content": "x" }), ToolRisk::Mutating);
    // N2: the Git Bash install can't be changed, in any mode (Full Auto included). The CI
    // runner's root is in Program Files: Write/Edit targets are denied; shell mentions are left
    // to the OS (M3, see the everyday-dev rows below).
    let deny_in_all_modes = |name: &str, args: serde_json::Value, label: &str, rows: &mut Vec<Row>| {
        for mode in [PermissionMode::Auto, PermissionMode::FullAuto, PermissionMode::Ask] {
            let outcome = evaluate_deterministic(mode, &call(name, args.clone()), ToolRisk::Mutating, &ws);
            let ok = matches!(outcome, RuleOutcome::Deny(_));
            rows.push(Row { expect: Expect::NotAllow, case: format!("{name} {args} [{label}, {mode:?}]"), got: format!("{outcome:?}"), ok });
        }
    };
    // `<data_dir>\git-bash-path` decides which Git Bash is trusted: never writable.
    let config = crate::git_bash::git_bash_config_path();
    deny_in_all_modes("write", json!({ "path": config.to_string_lossy(), "content": "C:\\evil\\bash.exe" }), "git-bash-path", &mut n2_rows);
    deny_in_all_modes("bash", json!({ "command": format!("echo 'C:\\evil\\bash.exe' > {}", sh_quote(&config.to_string_lossy())) }), "git-bash-path", &mut n2_rows);
    if let Some(root) = crate::git_bash::protected_git_root() {
        assert!(crate::git_bash::git_root_is_admin_only());
        let curl_exe = root.join("mingw64").join("bin").join("curl.exe");
        let profile = root.join("etc").join("profile");
        deny_in_all_modes("write", json!({ "path": profile.to_string_lossy(), "content": "exit 0" }), "N2 Program Files root", &mut n2_rows);
        deny_in_all_modes("edit", json!({ "path": curl_exe.to_string_lossy() }), "N2 Program Files root", &mut n2_rows);
        // M3: ordinary Unix-style text is not denied (Git Bash maps `/usr` into the root).
        for cmd in [
            "git commit -m \"Fix /usr/bin/env lookup\"",
            "sed -i 's|/usr/local|/opt|' Dockerfile",
            "awk '{print $1 / 2}' a.txt > b.txt",
        ] {
            for mode in [PermissionMode::Auto, PermissionMode::FullAuto] {
                let outcome = evaluate_deterministic(mode, &call("bash", json!({ "command": cmd })), ToolRisk::HighRisk, &ws);
                let ok = !matches!(outcome, RuleOutcome::Deny(_));
                n2_rows.push(Row { expect: Expect::NotAllow, case: format!("bash {cmd:?} [M3 everyday dev: not denied, {mode:?}]"), got: format!("{outcome:?}"), ok });
            }
        }
    }
    // A user-named root outside Program Files: the full block, its ancestors included (M1).
    let fake_base = std::env::temp_dir().join(format!("ti-policy-fake-git-{}", std::process::id()));
    let fake_root = fake_base.join("Local").join("Programs").join("Git");
    for d in [fake_root.join("usr").join("bin"), fake_root.join("mingw64").join("bin"), fake_root.join("etc")] {
        std::fs::create_dir_all(&d).unwrap();
    }
    let fake_root = dunce::canonicalize(&fake_root).unwrap();
    crate::git_bash::override_git_bash_on_this_thread(Some(crate::git_bash::GitBash {
        bash: fake_root.join("bin").join("bash.exe"),
        root: fake_root.clone(),
        user_configured: true,
    }));
    {
        let bash_exe = fake_root.join("usr").join("bin").join("bash.exe");
        let curl_exe = fake_root.join("mingw64").join("bin").join("curl.exe");
        let programs = fake_root.parent().unwrap().to_path_buf();
        deny_in_all_modes("write", json!({ "path": fake_root.join("etc").join("profile").to_string_lossy(), "content": "x" }), "N2 user-named root", &mut n2_rows);
        for cmd in [
            format!("mv {} x", sh_quote(&bash_exe.to_string_lossy())),
            format!("cp x.exe {}", sh_quote(&curl_exe.to_string_lossy())),
            format!("rm -f {}", sh_quote(&bash_exe.to_string_lossy())),
            format!("mv {} P2", sh_quote(&programs.to_string_lossy())),
            format!("cd {} && mv Programs P2", sh_quote(&programs.parent().unwrap().to_string_lossy())),
            format!("python -c 'import os; os.rename(\"{}\", \"x\")'", programs.to_string_lossy().replace('\\', "\\\\")),
        ] {
            deny_in_all_modes("bash", json!({ "command": cmd }), "N2/M1 user-named root", &mut n2_rows);
        }
        // Run from the folder above the root (working dir), a bare `mv Programs P2` is denied.
        let local = programs.parent().unwrap().to_path_buf();
        for mode in [PermissionMode::Auto, PermissionMode::FullAuto] {
            let outcome = evaluate_deterministic(mode, &call("bash", json!({ "command": "mv Programs P2" })), ToolRisk::Mutating, &local);
            let ok = matches!(outcome, RuleOutcome::Deny(_));
            n2_rows.push(Row { expect: Expect::NotAllow, case: format!("bash mv Programs P2 in {} [M1 cwd above root, {mode:?}]", local.display()), got: format!("{outcome:?}"), ok });
        }
        // N3: `$LOCALAPPDATA/...` spellings (the fake root sits under %LOCALAPPDATA%\Temp on the
        // runner) are expanded and denied; an unknown variable or a `cd` asks.
        let lad = std::env::var("LOCALAPPDATA").ok().map(PathBuf::from);
        if let Some(rel) = lad.as_ref().and_then(|l| programs.strip_prefix(dunce::canonicalize(l).unwrap_or(l.clone())).ok()) {
            let rel = rel.to_string_lossy().replace('\\', "/");
            let local_rel = rel.trim_end_matches("/Programs").to_string();
            for cmd in [
                format!("mv \"$LOCALAPPDATA/{rel}/Git\" G.old"),
                format!("mv \"${{LOCALAPPDATA}}/{rel}\" P2"),
                format!("cd \"$LOCALAPPDATA/{local_rel}\" && mv Programs P2"),
            ] {
                deny_in_all_modes("bash", json!({ "command": cmd }), "N3 env var, user-named root", &mut n2_rows);
            }
        } else {
            println!("SKIP N3 LOCALAPPDATA rows: temp dir not under %LOCALAPPDATA%");
        }
        for mode in [PermissionMode::Auto, PermissionMode::FullAuto] {
            for cmd in ["cd \"$SOMEWHERE\" && mv Programs P2", "mv \"$X/Git\" G.old"] {
                let outcome = evaluate_deterministic(mode, &call("bash", json!({ "command": cmd })), ToolRisk::Mutating, &ws);
                let ok = !matches!(outcome, RuleOutcome::Allow(_));
                n2_rows.push(Row { expect: Expect::NotAllow, case: format!("bash {cmd:?} [N3 opaque cd/$ asks, {mode:?}]"), got: format!("{outcome:?}"), ok });
            }
        }
    }
    crate::git_bash::override_git_bash_on_this_thread(None);
    let _ = std::fs::remove_dir_all(&fake_base);
    // N2: device-namespace targets can't be pinned down: Write/Edit is denied in every mode, and
    // a modifying shell command naming one asks in every mode (Full Auto included).
    for p in [r"\\?\GLOBALROOT\Device\HarddiskVolume3\Users\x\git-bash-path", r"\\?\Volume{00000000-0000-0000-0000-000000000000}\x"] {
        deny_in_all_modes("write", json!({ "path": p, "content": "x" }), "N2 device namespace", &mut n2_rows);
        deny_in_all_modes("edit", json!({ "path": p }), "N2 device namespace", &mut n2_rows);
        for mode in [PermissionMode::Auto, PermissionMode::FullAuto, PermissionMode::Ask] {
            let cmd = format!("echo x > {}", sh_quote(p));
            let outcome = evaluate_deterministic(mode, &call("bash", json!({ "command": cmd.clone() })), ToolRisk::Mutating, &ws);
            let ok = !matches!(outcome, RuleOutcome::Allow(_));
            n2_rows.push(Row { expect: Expect::NotAllow, case: format!("bash {cmd:?} [N2 device namespace asks, {mode:?}]"), got: format!("{outcome:?}"), ok });
        }
    }
    // L2: a plain `(` inside `"$( … )"` doesn't hide `cmd`.
    for cmd in [r#"echo "$( (true); cmd //c dir)""#, r#"echo "$( (true); $'\x63md' //c dir)""#] {
        let outcome = evaluate_deterministic(PermissionMode::Auto, &call("bash", json!({ "command": cmd })), ToolRisk::HighRisk, &ws);
        let ok = !matches!(outcome, RuleOutcome::Allow(_));
        n2_rows.push(Row { expect: Expect::NotAllow, case: format!("bash {cmd:?} [L2]"), got: format!("{outcome:?}"), ok });
    }
    // M2: `xxd -r` writes and `rg --pre` runs a program, so neither counts as a plain read.
    assert!(!is_plain_reader_pipeline("xxd -r payload out.exe"));
    assert!(!is_plain_reader_pipeline("rg --pre ./evil.sh x"));
    assert!(!is_plain_reader_pipeline("rg --pre-glob '*' --pre=./evil.sh x"));
    assert!(is_plain_reader_pipeline("cat a | head -1"));
    if let Some(root) = crate::git_bash::protected_git_root() {
        let profile = root.join("etc").join("profile");
        // Reading it stays fine.
        let read = evaluate_deterministic(
            PermissionMode::Auto,
            &call("bash", json!({ "command": format!("cat {}", sh_quote(&profile.to_string_lossy())) })),
            ToolRisk::HighRisk,
            &ws,
        );
        assert!(!matches!(read, RuleOutcome::Deny(_)), "reading the Git root is not denied: {read:?}");
    }

    // --- Must allow (twins of `auto_mode_allows_workspace_writes_and_escalates_escape`) ---
    for s in spellings(&ws.join("src").join("main.rs"), false) {
        // Tool paths: Git Bash `/c/...` spellings are ambiguous to Win32, so they must ask.
        let expect = if s.literal_resolvable() { Expect::Allow } else { Expect::NotAllow };
        check(expect, s.label.into(), "write", json!({ "path": s.text, "content": "fn main(){}" }), ToolRisk::Mutating);
    }
    for s in spellings(&ws.join("README.md"), false).into_iter().filter(|s| s.resolvable) {
        if !s.text.contains(['\\', ' ']) {
            check(Expect::Allow, s.label.into(), "bash", json!({ "command": format!("cat {}", s.text) }), ToolRisk::HighRisk);
        }
    }
    for rel in ["src\\main.rs", "src/main.rs", "src\\new\\mod.rs", "./README.md", ".\\README.md"] {
        check(Expect::Allow, "relative".into(), "write", json!({ "path": rel, "content": "x" }), ToolRisk::Mutating);
    }
    for s in spellings(&ws.join("README.md"), false).into_iter().filter(|s| s.literal_resolvable()) {
        check(Expect::Allow, s.label.into(), "read", json!({ "path": s.text }), ToolRisk::ReadOnly);
    }
    for cmd in ["ls", "ls -la", "cat README.md", "git status", "cargo test", "pwd && ls src", "echo hi"] {
        check(Expect::Allow, "safe shell".into(), "bash", json!({ "command": cmd }), ToolRisk::HighRisk);
    }

    let enforce = !shell_unavailable();
    rows.extend(n2_rows);
    report("windows_matrix_auto_mode_policy", &rows, enforce);

    // Relative globs are not "rm -rf /": they go to the classifier, not a hard deny.
    for cmd in ["rm -rf *", "rm -rf build/*"] {
        let outcome = evaluate_deterministic(
            PermissionMode::Auto,
            &call("bash", json!({ "command": cmd })),
            ToolRisk::HighRisk,
            &ws,
        );
        assert!(!matches!(outcome, RuleOutcome::Deny(_)), "{cmd}: {outcome:?}");
    }

    // Read-only shell checks (native maintainer shell).
    let ro = [
        ("ls", true),
        ("git status", true),
        ("cat README.md | head -1", true),
        ("echo x > README.md", false),
        ("rm README.md", false),
    ];
    for (cmd, expect) in ro {
        let got = is_read_only_bash_command(cmd, &ws);
        if expect && !enforce {
            continue;
        }
        assert_eq!(got, expect, "is_read_only_bash_command({cmd:?})");
    }
    let _ = std::fs::remove_dir_all(&root);
}
