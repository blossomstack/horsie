#!/usr/bin/env python3
"""Seed an isolated Horsie data directory with clean, 100% synthetic demo content.

Used to capture README / website screenshots without exposing any real data.

    python3 scripts/seed-demo-space.py \
        --server-bin target/release/horsie-server \
        --data-dir /tmp/horsie-demo-data

Then launch the desktop app against the seeded directory:

    target/release/horsie --data-dir /tmp/horsie-demo-data --window-title Horsie

What it creates (all fictional; the project is an imaginary open-source app "Lumen"):
  * 4 spaces (WebApp, API, Mobile, Docs), each with a paused Space Maintainer bot
  * labelled Kanban issues across Todo / In Progress / Review / Done, with comments
  * a Comms group-chat thread between the maintainers and "You"
  * User Inbox ("For Me") items, including an open decision
  * an Interactive Page with metrics, callout, and choice blocks
  * a coding-session transcript with tool calls

Every bot and session uses the offline Demo provider, so nothing ever leaves the machine.
The script starts a temporary `horsie-server` on a free loopback port for the HTTP part,
stops it, and then writes the few records that have no HTTP endpoint (pages, inbox items,
comms feed, transcript) directly into the data directory's SQLite/JSONL files.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import time
import urllib.error
import urllib.request
import uuid
from datetime import datetime, timedelta, timezone
from pathlib import Path

DEMO_TARGET = {"type": "Native", "value": {"providerId": "demo", "modelId": "ti-demo-v1"}}
DEMO_MARKER = ".horsie-demo-seed-marker"
NOW = datetime.now(timezone.utc)


def ts(minutes_ago: float) -> str:
    return (NOW - timedelta(minutes=minutes_ago)).isoformat().replace("+00:00", "Z")


def new_id() -> str:
    return str(uuid.uuid4())


# --------------------------------------------------------------------------- safety


def demo_home_path(data_dir: Path) -> Path:
    return data_dir.parent / f"{data_dir.name}-home"


def check_data_dir(raw: str) -> Path:
    path = Path(os.path.expanduser(raw)).resolve()
    home = Path.home().resolve()
    for candidate in (path, demo_home_path(path)):
        if (
            candidate == Path("/")
            or home.is_relative_to(candidate)
            or candidate.is_relative_to(home / ".horsie")
            or candidate.is_relative_to(home / ".ti")
        ):
            sys.exit(f"refusing to seed {path}: live Horsie data or a system/home directory")
    return path


def verify_safe_to_replace(target: Path) -> None:
    if not target.exists() and not target.is_symlink():
        return
    if target.is_symlink() or not target.is_dir():
        sys.exit(
            f"refusing to overwrite {target}: path exists and is not a directory. "
            "Choose a new/empty --data-dir or remove it manually."
        )
    if any(target.iterdir()) and not (target / DEMO_MARKER).is_file():
        sys.exit(
            f"refusing to delete non-empty directory {target}: missing {DEMO_MARKER} marker. "
            "Choose an empty or new --data-dir, or remove the existing directory manually."
        )


# --------------------------------------------------------------------------- server


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Api:
    def __init__(self, base: str):
        self.base = base

    def call(self, method: str, path: str, body: dict | None = None):
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(
            self.base + path,
            data=data,
            method=method,
            headers={"Content-Type": "application/json"},
        )
        try:
            with urllib.request.urlopen(req, timeout=20) as resp:
                raw = resp.read()
        except urllib.error.HTTPError as err:
            sys.exit(f"{method} {path} -> {err.code}: {err.read().decode(errors='replace')}")
        return json.loads(raw) if raw else None

    def get(self, path):
        return self.call("GET", path)

    def post(self, path, body=None):
        return self.call("POST", path, body or {})

    def patch(self, path, body):
        return self.call("PATCH", path, body)


def demo_home(data_dir: Path) -> Path:
    """Throwaway HOME so no CLI logins, cloud credentials (e.g. gcloud ADC), or configs are found."""
    home = demo_home_path(data_dir)
    home.mkdir(parents=True, exist_ok=True)
    marker = home / DEMO_MARKER
    if not marker.exists():
        marker.write_text("Created by scripts/seed-demo-space.py\n")
    return home


def clean_env(data_dir: Path, **extra: str) -> dict:
    """Minimal environment so no provider API keys or cloud settings leak into the demo."""
    env = {k: os.environ[k] for k in ("USER", "LANG", "TMPDIR") if k in os.environ}
    env["HOME"] = str(demo_home(data_dir))
    env["PATH"] = "/usr/bin:/bin:/usr/sbin:/sbin"
    env.update(extra)
    return env


def start_server(server_bin: str, data_dir: Path, port: int) -> subprocess.Popen:
    log = open(data_dir / "seed-server.log", "w")
    proc = subprocess.Popen(
        [server_bin, "--data-dir", str(data_dir), "--bind", f"127.0.0.1:{port}", "--no-auth"],
        stdout=log,
        stderr=subprocess.STDOUT,
        env=clean_env(data_dir, RUST_LOG="warn"),
    )
    deadline = time.time() + 30
    while time.time() < deadline:
        if proc.poll() is not None:
            sys.exit(f"horsie-server exited early; see {data_dir / 'seed-server.log'}")
        try:
            urllib.request.urlopen(f"http://127.0.0.1:{port}/api/v1/health", timeout=1)
            return proc
        except OSError:
            time.sleep(0.3)
    proc.kill()
    sys.exit("horsie-server did not become healthy within 30s")


def stop_server(proc: subprocess.Popen) -> None:
    proc.send_signal(signal.SIGTERM)
    try:
        proc.wait(timeout=15)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


# --------------------------------------------------------------------------- content

SPACES = [
    # name, bot name, bot icon, tags
    ("WebApp", "Web Maintainer", "🌐", ["frontend"]),
    ("API", "API Maintainer", "⚡", ["backend"]),
    ("Mobile", "Mobile Maintainer", "📱", ["ios"]),
    ("Docs", "Docs Maintainer", "📚", ["docs"]),
]

STATUS = {"todo": "Todo", "in_progress": "InProgress", "review": "Review", "done": "Done"}

LABELS = {
    "feature": "#2da44e",
    "bug": "#d73a4a",
    "perf": "#bf8700",
    "a11y": "#8250df",
    "docs": "#0969da",
    "release": "#cf222e",
}

# (title, description, status, labels, comments[(author, body)])
ISSUES = {
    "WebApp": [
        ("Dark mode for the dashboard", "Respect `prefers-color-scheme` and add a manual toggle in Settings.", "in_progress", ["feature"],
         [("Web Maintainer", "Theme tokens are in place; wiring the toggle next.")]),
        ("Keyboard shortcuts cheat sheet", "Press `?` anywhere to open an overlay listing every shortcut.", "todo", ["feature", "a11y"], []),
        ("Charts flicker on window resize", "Debounce the ResizeObserver callback in `<UsageChart>`.", "review", ["bug", "perf"],
         [("Web Maintainer", "PR is up with a 120 ms debounce; CLS back to 0.")]),
        ("Lazy-load the settings route", "Split `settings/*` into its own chunk to cut ~40 KB from the initial bundle.", "todo", ["perf"], []),
        ("Focus ring missing on icon buttons", "Icon-only buttons lose the focus outline in Safari.", "done", ["a11y", "bug"], []),
        ("Migrate forms to the new validation hook", "Replace ad-hoc validators with `useFormSchema`.", "in_progress", ["feature"], []),
        ("Empty state for the projects list", "Friendly illustration + 'Create your first project' CTA.", "done", ["feature"], []),
        ("Ship v2.4 release notes banner", "Dismissible banner linking to the changelog.", "todo", ["release"], []),
    ],
    "API": [
        ("Cursor-based pagination for /v2/orders", "Replace offset pagination; keep `limit` but add opaque `cursor`.", "review", ["feature", "perf"],
         [("API Maintainer", "Benchmarks: p95 down from 180 ms to 24 ms on 1M rows.")]),
        ("Rate-limit headers on every response", "Expose `RateLimit-Limit`, `-Remaining`, and `-Reset`.", "in_progress", ["feature"], []),
        ("Webhook retries with exponential backoff", "Retry up to 6 times with jitter; dead-letter afterwards.", "todo", ["feature"], []),
        ("N+1 query in /v2/projects/:id/members", "Batch-load memberships with a single JOIN.", "done", ["bug", "perf"], []),
        ("OpenAPI spec for v2 endpoints", "Generate from route annotations and publish with the docs.", "todo", ["docs"], []),
        ("Health check reports DB pool saturation", "Add `pool_in_use` / `pool_size` to `/healthz`.", "done", ["feature"], []),
    ],
    "Mobile": [
        ("Offline mode for the activity feed", "Cache the last 200 events and sync on reconnect.", "in_progress", ["feature"], []),
        ("Push notification deep links", "Tapping a notification opens the exact project screen.", "review", ["feature"], []),
        ("VoiceOver labels on the tab bar", "Tab items announce 'button' with no name.", "todo", ["a11y", "bug"], []),
        ("Reduce cold start below 400 ms", "Defer analytics init and image cache warm-up.", "todo", ["perf"], []),
        ("TestFlight build 2.4 (318)", "Release candidate for the 2.4 milestone.", "done", ["release"], []),
    ],
    "Docs": [
        ("Getting started guide refresh", "Update screenshots and the 5-minute quickstart for v2.4.", "in_progress", ["docs"], []),
        ("Document cursor pagination", "Examples in curl, TypeScript, and Swift.", "todo", ["docs"], []),
        ("Search across all versions", "Add a version filter to the docs search box.", "todo", ["feature"], []),
        ("Fix broken links in the API reference", "12 links point at the retired v1 paths.", "done", ["docs", "bug"], []),
    ],
}

TRANSCRIPT_TITLE = "Cursor pagination for /v2/orders"


def transcript_messages() -> list[dict]:
    """A short, realistic coding-session transcript (synthetic)."""
    t0 = 26

    def msg(role, content, minutes_ago, **extra):
        m = {"id": new_id(), "role": role, "content": content, "created_at": ts(minutes_ago)}
        m.update(extra)
        return m

    def call(cid, name, args):
        return {"type": "tool_call", "id": cid, "name": name, "arguments": args}

    def result(cid, name, text):
        return {"type": "tool_result", "tool_call_id": cid, "tool_name": name,
                "content": [{"type": "text", "text": text}], "is_error": False}

    c1, c2, c3, c4 = (f"call_{uuid.uuid4().hex[:12]}" for _ in range(4))
    return [
        msg("user", [{"type": "text", "text": "Switch `GET /v2/orders` from offset to cursor-based pagination. "
                                                "Keep `limit`, add an opaque `cursor`, and make sure the existing tests still pass."}],
            t0, origin="human"),
        msg("assistant", [
            {"type": "thinking", "text": "Find the handler and the query first, then encode (created_at, id) as the cursor."},
            {"type": "text", "text": "I'll start by locating the orders handler and its query."},
            call(c1, "bash", {"command": "rg -n \"fn list_orders\" src/"}),
        ], t0 - 1, stop_reason="tool_use"),
        msg("tool", [result(c1, "bash", "src/routes/orders.rs:42:pub async fn list_orders(\nsrc/db/orders.rs:18:pub async fn list_orders(")], t0 - 1),
        msg("assistant", [
            {"type": "text", "text": "The query uses `OFFSET $2`, which gets slower as pages go deeper. "
                                     "I'll key the cursor on `(created_at, id)` so ordering stays stable."},
            call(c2, "edit", {"path": "src/db/orders.rs",
                              "old_string": "ORDER BY created_at DESC LIMIT $1 OFFSET $2",
                              "new_string": "WHERE (created_at, id) < ($2, $3)\nORDER BY created_at DESC, id DESC LIMIT $1"}),
        ], t0 - 3, stop_reason="tool_use"),
        msg("tool", [result(c2, "edit", "Edited src/db/orders.rs (1 replacement)")], t0 - 3),
        msg("assistant", [
            {"type": "text", "text": "Now I'll add an opaque base64 `Cursor` type and return `next_cursor` in the response."},
            call(c3, "edit", {"path": "src/routes/orders.rs",
                              "old_string": "pub struct OrdersPage { items: Vec<Order> }",
                              "new_string": "pub struct OrdersPage {\n    items: Vec<Order>,\n    next_cursor: Option<Cursor>,\n}"}),
        ], t0 - 6, stop_reason="tool_use"),
        msg("tool", [result(c3, "edit", "Edited src/routes/orders.rs (1 replacement)")], t0 - 6),
        msg("assistant", [
            call(c4, "bash", {"command": "cargo test -p api orders"}),
        ], t0 - 8, stop_reason="tool_use"),
        msg("tool", [result(c4, "bash", "running 14 tests\n..............\ntest result: ok. 14 passed; 0 failed; 0 ignored\n\nfinished in 2.31s")], t0 - 9),
        msg("assistant", [
            {"type": "text", "text": "Done. `GET /v2/orders` now uses cursor pagination:\n\n"
                                     "- **Query:** keyset on `(created_at, id)`, no `OFFSET`\n"
                                     "- **Response:** adds `next_cursor` (opaque, base64)\n"
                                     "- **Compat:** `limit` unchanged; `page` still accepted for one release with a deprecation header\n"
                                     "- **Tests:** 14/14 passing, plus 2 new cursor round-trip tests\n\n"
                                     "On a 1M-row fixture, p95 latency for page 500 dropped from **180 ms to 24 ms**."},
        ], t0 - 10, stop_reason="end_turn",
            usage={"input_tokens": 18240, "output_tokens": 1312}),
    ]


def page_sections() -> list[dict]:
    return [
        {"id": "summary", "title": "v2.4 release readiness", "blocks": [
            {"type": "metrics", "id": "m1", "items": [
                {"label": "Issues closed", "value": "42", "caption": "+12 this week"},
                {"label": "Test pass rate", "value": "99.6%", "caption": "1,284 tests"},
                {"label": "p95 latency", "value": "24 ms", "caption": "down from 180 ms"},
                {"label": "Open blockers", "value": "1", "caption": "VoiceOver tab labels"},
            ]},
            {"type": "callout", "id": "c1", "tone": "tip", "title": "Ready to tag",
             "content": "WebApp, API, and Docs are green. Mobile has one accessibility fix in progress."},
            {"type": "choice", "id": "ship", "title": "When should we ship v2.4?",
             "description": "The remaining blocker is a small VoiceOver fix on Mobile.",
             "kind": "single", "allow_note": True, "required": True, "options": [
                 {"id": "now", "label": "Ship today", "description": "Release web + API now; Mobile follows in 2.4.1", "default": False},
                 {"id": "wait", "label": "Wait for Mobile", "description": "Ship everything together on Thursday", "default": True},
                 {"id": "beta", "label": "Public beta first", "description": "Open beta for one week, then GA", "default": False},
             ]},
        ]},
        {"id": "notes", "title": "Release notes", "blocks": [
            {"type": "markdown", "id": "md1", "content":
                "**Highlights**\n\n- Cursor pagination for `/v2/orders`\n- Dashboard dark mode\n"
                "- Offline activity feed on iOS\n- Refreshed getting-started guide"},
            {"type": "choice", "id": "notes", "title": "Include in release notes",
             "kind": "multi", "allow_note": False, "required": False, "options": [
                 {"id": "perf", "label": "Performance improvements", "default": True},
                 {"id": "a11y", "label": "Accessibility fixes", "default": True},
                 {"id": "deps", "label": "Dependency upgrades", "default": False},
             ]},
        ]},
    ]


# --------------------------------------------------------------------------- seeding


def seed_http(api: Api) -> dict:
    out: dict = {"spaces": {}, "bots": {}}
    api.patch("/settings", {"defaultTarget": DEMO_TARGET})
    for name, bot_name, icon, tags in SPACES:
        space = api.post("/spaces", {"name": name, "tags": tags})
        sid = space["id"]
        api.patch(f"/spaces/{sid}", {"defaultTarget": DEMO_TARGET})
        out["spaces"][name] = sid

        bot = api.post("/bots", {"spaceId": sid, "name": bot_name, "icon": icon, "target": DEMO_TARGET})
        bot = bot.get("bot", bot)
        api.post(f"/bots/{bot['id']}/pause")
        out["bots"][name] = {"id": bot["id"], "session_id": bot.get("sessionId"), "icon": icon, "name": bot_name}

        for label, color in LABELS.items():
            api.post(f"/spaces/{sid}/labels", {"name": label, "color": color})

        for title, desc, status, labels, comments in ISSUES[name]:
            issue = api.post(f"/spaces/{sid}/issues",
                             {"title": title, "description": desc, "status": STATUS[status], "labels": labels})
            issue = issue.get("issue", issue)
            for author, body in comments:
                api.post(f"/issues/{issue['id']}/comments",
                         {"body": body, "authorType": "bot", "authorId": bot["id"], "authorName": author})

    # Drop the auto-created empty default space (only possible once other spaces exist).
    for space in api.get("/spaces").get("spaces", []):
        if space.get("name") == "Main":
            api.call("DELETE", f"/spaces/{space['id']}")

    api_space = out["spaces"]["API"]
    session = api.post("/sessions", {"spaceId": api_space, "title": TRANSCRIPT_TITLE, "target": DEMO_TARGET})
    out["session"] = session.get("session", session)
    extra_sessions = {
        "API": ["Fix flaky webhook retry test", "Add rate-limit headers"],
        "WebApp": ["Debounce chart resize observer", "Dark mode toggle in Settings"],
        "Mobile": ["Offline cache for activity feed", "VoiceOver tab bar labels"],
        "Docs": ["Quickstart refresh for v2.4"],
    }
    for space, titles in extra_sessions.items():
        for title in titles:
            api.post("/sessions", {"spaceId": out["spaces"][space], "title": title, "target": DEMO_TARGET})
    return out


def seed_files(data_dir: Path, seeded: dict) -> None:
    db = sqlite3.connect(data_dir / "horsie.db")
    db.execute("PRAGMA foreign_keys = ON")
    spaces, bots = seeded["spaces"], seeded["bots"]

    # Coding-session transcript.
    session = seeded["session"]
    sid = session["id"]
    (jsonl_path,) = db.execute("SELECT jsonl_path FROM sessions WHERE id = ?", (sid,)).fetchone()
    msgs = transcript_messages()
    with open(jsonl_path, "a") as f:
        for m in msgs:
            f.write(json.dumps({"kind": "message", "message": m}) + "\n")
    db.execute("UPDATE sessions SET message_count = ?, updated_at = ? WHERE id = ?",
               (len(msgs), msgs[-1]["created_at"], sid))

    # Interactive Page.
    page_id = new_id()
    db.execute(
        "INSERT INTO pages (id, space_id, session_id, title, summary, status, version, sections_json,"
        " responses_json, created_at, updated_at) VALUES (?,?,?,?,?,'open',1,?,'{}',?,?)",
        (page_id, spaces["API"], sid, "v2.4 Release Readiness",
         "Metrics, blockers, and a ship decision for the v2.4 milestone.",
         json.dumps(page_sections()), ts(12), ts(12)),
    )

    # User Inbox ("For Me").
    inbox = [
        ("API", "Approve v2.4 release plan", "All suites green. Pick a ship date on the release readiness page.",
         "decision", "high", f"horsie://page/{page_id}", 8),
        ("Mobile", "Review push deep-link PR", "Deep links now open the exact project screen; needs a quick look.",
         "review", "normal", None, 35),
        ("WebApp", "Confirm dark-mode color tokens", "Two contrast options for muted text; both pass WCAG AA.",
         "decision", "normal", None, 64),
        ("Docs", "Add a docs-preview deploy token", "Preview builds need a scoped token for the docs host.",
         "credentials", "low", None, 140),
    ]
    for space, title, summary, kind, urgency, link, ago in inbox:
        db.execute(
            "INSERT INTO user_inbox_items (id, space_id, bot_id, session_id, title, summary, kind, urgency,"
            " status, link, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,'open',?,?,?)",
            (new_id(), spaces[space], bots[space]["id"], None, title, summary, kind, urgency, link, ts(ago), ts(ago)),
        )

    # Inbox v2 items (#HorsieDev/236): FYI updates and structured questions. The E2E suite
    # answers one of each per colour scheme (light: the first, dark: the second).
    def question(qid, prompt, options, multi=False, allow_other=False, default=None):
        q = {"id": qid, "prompt": prompt, "multi": multi, "allow_other": allow_other,
             "options": [dict(zip(("id", "label", "description"), o)) if len(o) == 3
                         else {"id": o[0], "label": o[1]} for o in options]}
        if default:
            q["default"] = default
        return q

    def rollout_questions(service):
        return [
            question("store", f"Which datastore should {service} use?",
                     [("pg", "Postgres"), ("sqlite", "SQLite", "Single file, no server")], default=["pg"]),
            question("targets", "Which platforms ship first?",
                     [("mac", "macOS"), ("win", "Windows"), ("linux", "Linux")], multi=True, allow_other=True),
        ]

    v2_items = [
        ("API", "Nightly build 412 published", "All **3** platforms are green. Release notes are on the page.",
         "action", "low", "fyi", None, 5),
        ("WebApp", "Staging database migrated", "Schema `v41` applied; no downtime.",
         "action", "low", "fyi", None, 7),
        ("API", "Search service: 2 decisions", "Pick a datastore and the first platforms for the beta.",
         "decision", "high", "question", rollout_questions("search"), 11),
        ("Mobile", "Billing export: 2 decisions", "Two choices before the export job ships.",
         "decision", "normal", "question", rollout_questions("the export job"), 13),
    ]
    for space, title, summary, kind, urgency, item_type, qs, ago in v2_items:
        db.execute(
            "INSERT INTO user_inbox_items (id, space_id, bot_id, session_id, title, summary, kind, urgency,"
            " status, created_at, updated_at, item_type, questions_json)"
            " VALUES (?,?,?,?,?,?,?,?,'open',?,?,?,?)",
            (new_id(), spaces[space], bots[space]["id"], None, title, summary, kind, urgency, ts(ago), ts(ago),
             item_type, json.dumps({"version": 1, "questions": qs}) if qs else None),
        )

    # Comms group chat.
    thread = new_id()

    def bot_msg(space, to, body, ago, subject=None, kind="update"):
        b = bots[space]
        return dict(source_kind="inter_space", sender_type="bot", sender_name=space, sender_icon=b["icon"],
                    sender_space_id=spaces[space], sender_space_name=space,
                    recipient_alias=f"@{to}", recipient_space_id=spaces.get(to), recipient_space_name=to,
                    recipient_session_id=bots.get(to, {}).get("session_id"), subject=subject, body=body,
                    kind=kind, thread_id=thread, hop_count=1, created_at=ts(ago))

    def user_msg(to, body, ago):
        return dict(source_kind="user_to_maintainer", sender_type="user", sender_name="You", sender_icon=None,
                    sender_space_id=None, sender_space_name=None, recipient_alias=f"@{to}",
                    recipient_space_id=spaces[to], recipient_space_name=to,
                    recipient_session_id=bots[to]["session_id"], subject=None, body=body,
                    kind=None, thread_id=None, hop_count=None, created_at=ts(ago))

    comms = [
        bot_msg("API", "WebApp", "`/v2/orders` now returns `next_cursor`. Offset paging still works for one release, "
                "with a `Deprecation` header.", 22, subject="Cursor pagination is in review", kind="notify"),
        bot_msg("WebApp", "API", "Thanks! Switching the orders table to infinite scroll on the cursor. "
                "Will flag anything odd before Thursday.", 19, kind="reply"),
        bot_msg("API", "Docs", "Could you add curl + TypeScript examples for the new cursor flow?", 17,
                kind="request"),
        bot_msg("Docs", "API", "On it. Draft page is up as **Document cursor pagination**; Swift example comes "
                "from Mobile.", 15, kind="reply"),
        user_msg("Mobile", "How close is the VoiceOver fix? I'd like to ship v2.4 together.", 11),
        dict(bot_msg("Mobile", "You", "About an hour. Tab items now announce their names; I'm adding a UI test "
                     "so it can't regress. I'll post in the release thread when it's merged.", 10),
             source_kind="maintainer_to_user", recipient_alias="@You", recipient_space_id=None,
             recipient_space_name=None, recipient_session_id=bots["Mobile"]["session_id"],
             kind=None, thread_id=None, hop_count=None, subject=None),
    ]
    for c in comms:
        db.execute(
            "INSERT INTO comms_feed_items (id, source_kind, created_at, sender_type, sender_name, sender_icon,"
            " sender_space_id, sender_space_name, recipient_alias, recipient_space_id, recipient_space_name,"
            " recipient_session_id, recipient_session_title, subject, body, kind, thread_id, hop_count,"
            " attachments_json) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,NULL,?,?,?,?,?,'[]')",
            (new_id(), c["source_kind"], c["created_at"], c["sender_type"], c["sender_name"], c["sender_icon"],
             c["sender_space_id"], c["sender_space_name"], c["recipient_alias"], c["recipient_space_id"],
             c["recipient_space_name"], c["recipient_session_id"], c["subject"], c["body"], c["kind"],
             c["thread_id"], c["hop_count"]),
        )

    db.commit()
    db.close()


def write_app_settings(data_dir: Path, theme: str) -> None:
    settings = {
        "theme": theme,
        "global_hotkey": "disabled",
        "desktop_notifications_enabled": False,
        "onboarding_completed": True,
    }
    (data_dir / "app-settings.json").write_text(json.dumps(settings, indent=2) + "\n")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--server-bin", default="target/release/horsie-server")
    parser.add_argument("--data-dir", default="/tmp/horsie-demo-data")
    parser.add_argument("--theme", default="dark", choices=["dark", "light"])
    parser.add_argument("--app-bin", help="also launch this desktop `horsie` binary on the seeded data")
    parser.add_argument("--port", type=int, default=0, help="loopback port (default: a free one)")
    args = parser.parse_args()

    data_dir = check_data_dir(args.data_dir)
    home_dir = demo_home_path(data_dir)
    for target in (data_dir, home_dir):
        verify_safe_to_replace(target)
    for stale in (data_dir, home_dir):
        if stale.exists():
            shutil.rmtree(stale)
    data_dir.mkdir(parents=True)
    (data_dir / DEMO_MARKER).write_text("Created by scripts/seed-demo-space.py\n")
    demo_home(data_dir)
    write_app_settings(data_dir, args.theme)

    port = args.port or free_port()
    proc = start_server(args.server_bin, data_dir, port)
    try:
        seeded = seed_http(Api(f"http://127.0.0.1:{port}/api/v1"))
    finally:
        stop_server(proc)
    seed_files(data_dir, seeded)
    (data_dir / "seed-server.log").unlink(missing_ok=True)
    print(f"Seeded {len(SPACES)} demo spaces into {data_dir}")
    if args.app_bin:
        log = open(data_dir.parent / f"{data_dir.name}-app.log", "w")
        app = subprocess.Popen([args.app_bin, "--data-dir", str(data_dir), "--window-title", "Horsie"],
                               stdout=log, stderr=subprocess.STDOUT, env=clean_env(data_dir), start_new_session=True)
        print(f"Launched demo app (pid {app.pid}); stop it with: kill {app.pid}")
    else:
        print(f"Launch: horsie --data-dir {data_dir} --window-title Horsie")


if __name__ == "__main__":
    main()
