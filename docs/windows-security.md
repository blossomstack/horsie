# Windows: shell and path security

On Windows, Horsie runs every shell command (the `bash` tool, background jobs, plugin hooks) and the Claude Code security-gate hook through **Git Bash** (Git for Windows). Claude Code requires Git Bash on Windows too.

## Which Git Bash Horsie uses
Horsie trusts a Git for Windows install only if one of these holds:
- **It is installed under Program Files** (`%ProgramFiles%` or `%ProgramW6432%`). Only administrators can change files there, so an agent running as you can't swap `bash.exe` or `curl.exe`. This is the default "install for all users" location.
- **You named it explicitly.** Put the absolute path of its `bash.exe` on one line in `<data dir>\git-bash-path` (for example `%USERPROFILE%\.horsie\git-bash-path`), then restart Horsie.

Per-user installs are refused unless you name them. This covers `%LOCALAPPDATA%\Programs\Git`, scoop, and winget's user scope, wherever they are found: Program Files, `PATH`, or `CLAUDE_CODE_GIT_BASH_PATH`. Horsie never uses a Git install inside its data dir, which holds every workspace.

`GET /api/v1/health` reports the Git Bash in use as `shellPath`, and **Settings → General** shows a banner when something is wrong:
- **No trusted Git Bash:** shell tools and hooks are blocked (fail closed), and `shellError` says why. If a per-user install was found, the message says how to allow it.
- **A per-user install you named:** `shellWarning` explains the remaining risk (below).

## What agents can't do
- **Change the Git Bash install.** No writes, renames or deletes anywhere under its root, through Bash, Write/Edit, or Horsie's own tools, in every permission mode.
- **Open the gate with a fake `curl`, `tail` or `sed`.** The gate hook runs an absolute `curl` that Horsie fixes when it writes the hook: `%SystemRoot%\System32\curl.exe` first, then Git's own. The hook uses no other program.
- **Run commands the gate can't check.** `cmd`, PowerShell, `wsl`, `setx`, `reg`, batch files, `alias` and `hash -p` are blocked inside Bash, and Claude Code's PowerShell tool is blocked. This is extra protection, not the boundary: the path policy below is.
- **Reach protected paths through Windows-only spellings.**
  - The covered spellings are `C:\`, `C:/`, `/c/`, `\x` (on the current drive), `\\?\`, `\\.\`, 8.3 short names, NTFS streams, trailing dots and spaces, `subst` drives, and junctions.
  - UNC and mapped network paths, drive-relative paths Horsie can't pin down, and best-fit lookalike characters (full-width `：＼／．`…) are treated as possibly reaching anything, so they need approval.

## Remaining risk
- **A per-user Git install you named can still be changed by other programs running as your Windows user.** Horsie blocks its own agents from touching it, but it can't stop, for example, a malicious package install script run outside Horsie. If that program replaced `bash.exe`, the security gate could be weakened. Installing Git for Windows "for all users" (into Program Files) avoids this.
- **Paths inside interpreter code are found by scanning the text.** This covers `perl -e`, `python -c`, awk, node and ruby. Paths an interpreter builds at runtime (string concatenation, environment lookups) aren't visible to the gate, on Windows or Unix.
- **Horsie's gate is a safety net for agents running in Full Auto, not a sandbox.** For untrusted work, use a separate Windows account or a VM.
