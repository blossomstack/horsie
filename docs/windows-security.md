# Windows: shell and path security

On Windows, Horsie runs two things through **Git Bash** (Git for Windows):
- every shell command: the `bash` tool, background jobs and plugin hooks;
- the Claude Code security-gate hook.

Claude Code requires Git Bash on Windows too. Horsie always tells it which one to use, through `CLAUDE_CODE_GIT_BASH_PATH`, overriding any inherited value.

## Which Git Bash Horsie uses
Horsie trusts a Git for Windows install only if one of these holds:
- **It is installed under Program Files** (`%ProgramFiles%` or `%ProgramW6432%`). Only administrators can change files there, so an agent running as you can't swap `bash.exe` or `curl.exe`. This is the default "install for all users" location.
- **You named it explicitly.** Put the absolute path of its `bash.exe` on one line in `<data dir>\git-bash-path` (for example `%USERPROFILE%\.horsie\git-bash-path`), then restart Horsie. Tools can't write this file in any permission mode.

Per-user installs are refused unless you name them. This covers `%LOCALAPPDATA%\Programs\Git`, scoop, and winget's user scope, whether Horsie finds them through Program Files, `PATH` or `CLAUDE_CODE_GIT_BASH_PATH`. Horsie never uses a Git install inside its data dir, which holds every workspace.

`GET /api/v1/health` reports the Git Bash in use as `shellPath`, and **Settings → General** shows a banner when something is wrong:
- **No trusted Git Bash:**
  - The `bash` tool and background jobs are blocked, and plugin hooks block the tool call they guard.
  - **Claude Code sessions refuse to start or resume**, with the reason shown in the session. Otherwise Claude Code would find some bash on its own, perhaps one an agent can replace, and run the gate hook through it.
  - `shellError` says why. If a per-user install was found, the message says how to allow it.
- **A per-user install you named:** `shellWarning` explains the remaining risk (below).

## What agents can't do
- **Change the Git Bash install.**
  - **Named install:** no writes, renames or deletes under its root or in any folder above it (renaming `…\Programs` would swap the install). This applies through Bash, Write/Edit and Horsie's own tools, in every permission mode.
  - **Program Files install:** Write/Edit into it is blocked, and Windows itself stops a non-elevated Horsie from changing it. Ordinary Unix-style text in shell commands (`/usr/bin/env`, which Git Bash maps into that install) isn't treated as a write.
- **Name a different Git Bash.** `<data dir>\git-bash-path` is denied in every mode. `setx`, `reg` and `regedit` are blocked in Bash.
- **Open the gate with a fake `curl`, `tail` or `sed`.**
  - The gate hook runs an absolute `curl` that Horsie fixes when it writes the hook: `%SystemRoot%\System32\curl.exe` first, then Git's own. The hook uses no other program.
  - On macOS and Linux, Horsie only accepts a root-owned `/usr/bin/curl` or `/bin/curl`.
- **Run commands the gate can't check.**
  - `cmd`, PowerShell, `wsl`, `setx`, `reg`, batch files, `alias` and `hash -p` are blocked inside Bash, and Claude Code's PowerShell tool is blocked.
  - This is extra protection, not the boundary.
- **Reach protected paths through Windows-only spellings.**
  - The covered spellings are `C:\`, `C:/`, `/c/`, `\x` (on the current drive), `\\?\`, `\\.\`, 8.3 short names, NTFS streams, trailing dots and spaces, `subst` drives, and junctions.
  - UNC paths (also `//server/share`), mapped network paths, drive-relative paths Horsie can't pin down, and best-fit lookalike characters (full-width `：＼／．`…) are treated as possibly reaching anything, so they need approval.

The path policy is a **pattern check that stops casual mistakes and common spellings**. It reads command text and paths; it does not watch what programs actually do. **It is not a sandbox.**

## Remaining risk
- **Don't run Horsie elevated ("Run as administrator").** For a Git install under Program Files, Horsie relies on Windows to stop writes to it: that holds only for a normal, non-elevated Horsie. Elevated, Horsie and its agents can change Program Files, and the path policy only blocks direct Write/Edit into the install.
- **A per-user Git install you named can still be changed by other programs running as your Windows user.** Horsie blocks its own agents from touching it, but it can't stop, for example, a malicious package install script run outside Horsie. If that program replaced `bash.exe`, the security gate could be weakened. Installing Git for Windows "for all users" (into Program Files) avoids this.
- **Paths that only exist at run time are invisible to the gate, on Windows and Unix.**
  - Paths inside interpreter code (`perl -e`, `python -c`, awk, node, ruby) are found by scanning the text, so only literal paths are caught.
  - Known gaps include:
    - string escape sequences the scanner doesn't decode (`\x43:\…`, `\u005c`, octal);
    - path-join APIs (`os.path.join("C:", "Users", …)`, `Path(...) / "x"`);
    - paths built from environment variables or other runtime values (`os.environ["USERPROFILE"] + …`, `%LOCALAPPDATA%` in a script);
    - encoded strings (base64, hex, ROT13, `bytes.fromhex`);
    - programs that read their target from a file or from stdin.
- **Horsie's gate is a safety net for agents running in Full Auto, not a sandbox.** For untrusted work, use a separate Windows account or a VM.
