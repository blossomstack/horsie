#!/usr/bin/env python3
"""Stands in for the `claude` CLI in tests; configured by fake-claude.json beside it.

`setup-token` mimics the real one: silent without a terminal, Ink-style redraws that skip cells
already holding the right character, and a pasted Enter is dropped. Anything else acts as a
Claude Code turn that records its CLAUDE_CODE_OAUTH_TOKEN, cwd, and arguments.
"""
import json
import os
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
with open(os.path.join(HERE, "fake-claude.json")) as f:
    CFG = json.load(f)


def out(s):
    os.write(1, s.encode())


def skip_draw(previous, target):
    """Draw `target` over a row holding `previous`, moving over cells that already match."""
    parts = ["\r"]
    run = 0
    for i, ch in enumerate(target):
        if i < len(previous) and previous[i] == ch:
            run += 1
            continue
        if run:
            parts.append("\x1b[%dC" % run)
            run = 0
        parts.append(ch)
    return "".join(parts)


def blur(s):
    # Every third character differs, so the redraw skips the rest.
    return "".join("." if i % 3 == 2 else c for i, c in enumerate(s))


def setup_token():
    with open(CFG["setup_env_file"], "w") as f:
        json.dump(
            {
                "pid": os.getpid(),
                "has_oauth_token": "CLAUDE_CODE_OAUTH_TOKEN" in os.environ,
                "browser": os.environ.get("BROWSER"),
                "config_dir": os.environ.get("CLAUDE_CONFIG_DIR"),
            },
            f,
        )
    if not os.isatty(1):
        return 0

    import termios
    import tty

    tty.setraw(0)
    url = CFG["url"]
    out("\x1b[?25l\x1b[2J\x1b[H")
    out("✱ Starting...\r\n")
    time.sleep(0.2)
    out("\x1b[H\x1b[2K")
    out("Browser didn't open? Use the url below to sign in (c to copy)\r\n\r\n")
    out(blur(url))
    time.sleep(0.2)
    out(skip_draw(blur(url), url) + "\r\n\r\n")
    out("Paste code here if prompted > ")

    code = ""
    while True:
        chunk = os.read(0, 4096).decode()
        if not chunk:
            return 1
        if chunk == "\r":
            break
        # A burst of several characters is a paste; its Enter is swallowed.
        text = chunk.replace("\r", "") if len(chunk) > 1 else chunk
        code += text
        out(text)

    out("\r\n")
    if code != CFG["expected_code"]:
        out("OAuth error: Request failed with status code 400\r\n")
        time.sleep(0.2)
        return 1

    token = CFG["token"]
    out("\r\n✓ Long-lived authentication token created successfully!\r\n\r\n")
    out("Your OAuth token (valid for 1 year):\r\n\r\n")
    out("sk-ant-" + blur(token[7:]))
    time.sleep(0.2)
    out(skip_draw("sk-ant-" + blur(token[7:]), token) + "\r\n\r\n")
    out("Store this token securely. You won't be able to see it again.\r\n")
    time.sleep(0.3)
    termios.tcflush(0, termios.TCIFLUSH)
    return 0


def turn():
    with open(CFG["turn_env_file"], "w") as f:
        json.dump(
            {
                "oauth_token": os.environ.get("CLAUDE_CODE_OAUTH_TOKEN"),
                "cwd": os.getcwd(),
                "argv": sys.argv[1:],
            },
            f,
        )
    sys.stdin.readline()
    print(json.dumps({"type": "system", "subtype": "init", "session_id": "fake-cc-1"}), flush=True)
    print(
        json.dumps(
            {
                "type": "result",
                "subtype": "success",
                "session_id": "fake-cc-1",
                "stop_reason": "end_turn",
                "is_error": False,
                "result": "ok",
            }
        ),
        flush=True,
    )
    return 0


if __name__ == "__main__":
    if sys.argv[1:2] == ["setup-token"]:
        sys.exit(setup_token())
    sys.exit(turn())
