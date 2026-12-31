#!/usr/bin/env python3
"""Closes a process's X11 windows the way a window manager does (#HorsieDev/213).

Sends WM_PROTOCOLS / WM_DELETE_WINDOW to every window whose _NET_WM_PID is <pid> and that
takes part in WM_DELETE_WINDOW. Used by scripts/desktop-smoke.sh under Xvfb, where no window
manager runs. Needs python3-xlib.

Usage: x11-close-window.py <pid>
"""
import sys

from Xlib import X, Xatom, display, protocol


def walk(window):
    yield window
    for child in window.query_tree().children:
        yield from walk(child)


def main() -> int:
    pid = int(sys.argv[1])
    d = display.Display()
    wm_protocols = d.intern_atom("WM_PROTOCOLS")
    wm_delete = d.intern_atom("WM_DELETE_WINDOW")
    net_wm_pid = d.intern_atom("_NET_WM_PID")

    targets = []
    for window in walk(d.screen().root):
        try:
            if wm_delete not in (window.get_wm_protocols() or []):
                continue
            prop = window.get_full_property(net_wm_pid, Xatom.CARDINAL)
            if prop is not None and prop.value[0] == pid:
                targets.append(window)
        except Exception:  # windows can vanish while we walk the tree
            continue

    if not targets:
        print(f"no window of PID {pid} accepts WM_DELETE_WINDOW", file=sys.stderr)
        return 1
    for window in targets:
        event = protocol.event.ClientMessage(
            window=window,
            client_type=wm_protocols,
            data=(32, [wm_delete, X.CurrentTime, 0, 0, 0]),
        )
        window.send_event(event, event_mask=X.NoEventMask)
    d.flush()
    print(f"sent WM_DELETE_WINDOW to {len(targets)} window(s) of PID {pid}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
