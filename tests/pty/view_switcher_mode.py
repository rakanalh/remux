#!/usr/bin/env python3
"""Every way into a View leaves the SERVER's mode at NORMAL.

A View's status bar is drawn by the client, so the server's idea of this
client's mode is invisible while the View is on screen. It shows the moment
the View is left: `Prefix w q` (`ViewClose`) and `Prefix w d` (`ViewDelete`)
re-attach the session without a mode message of their own, and the server
composites its bar from whatever mode it last heard. An overlay that told the
server `COMMAND` (the Alt-s switcher, the rename prompt) or `SESSION_MANAGER`
and was closed into a View without a `NORMAL` left the bar reading that mode
after the leave.

Each case enters a View by one route, then leaves it, and asserts on two
things the rendering cannot fake:

  * the bar the SERVER composites after the leave reads `[NORMAL]`;
  * server.log's last `ModeChanged` logged BEFORE the leave key is `NORMAL`,
    which pins the fix to the entry rather than to the leave path.

  switcher_close   Alt-s onto a View row, then `Prefix w q`
  switcher_delete  Alt-s onto a second View, then `Prefix w d`
  sidebar          control: Enter on the views panel row (no overlay is open,
                   so the server never leaves NORMAL), then `Prefix w q`
  sm_enter         control: the session manager's Enter on a View row, a path
                   that already sent NORMAL, then `Prefix w q`
  new_view         `Prefix w n`, a name, Enter (the rename prompt), `Prefix w q`
  palette_new      the palette's ViewNew, then the same prompt, `Prefix w q`
  palette_in_view  inside a View, the palette's ViewClose: the palette told the
                   server PALETTE, and the action it runs sends no mode
  menu_rename      on a tab, Rename from the sessions panel's right-click menu
                   (a confirm that runs on the row's own connection); a View
                   opens no context menu, so the bar shows the mode at once
  view_rename      inside a View, `Prefix w r`, a name, Enter, `Prefix w q`
  sm_compose       the session manager's `va` onto a new view, `Prefix w q`
  sm_add_existing  the session manager's `va` onto an existing View: no View
                   is entered, so the server's bar must read [NORMAL] at once

Run from the repo root:  python3 tests/pty/view_switcher_mode.py [case ...]
"""
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
                                "frame"))
from pty_harness import Tui, sm_add_to_view, sm_expand, sm_goto_text, sm_mark_panes, sm_open  # noqa: E402
from rundirs import run_dir  # noqa: E402
from harness import Client, name_of, only  # noqa: E402
from mirror_mode import switch_to  # noqa: E402

COLS, ROWS = 120, 34
SIDEBAR_W = 28
SIDEBAR = (f'[[sidebar]]\nedge = "left"\nsize = {SIDEBAR_W}\nvisible = true\n'
           '\n  [[sidebar.panel]]\n  plugin = "views"\n  weight = 1\n')
SESSIONS_SIDEBAR = SIDEBAR.replace('plugin = "views"', 'plugin = "sessions"')
MODE = re.compile(r'msg=ModeChanged \{ mode: "(\w+)"')

FAILS = []


def check(cond, label, detail=""):
    print(("  PASS  " if cond else "  FAIL  ") + label + ("" if cond else f"\n        {detail}"))
    if not cond:
        FAILS.append(label)


def bar(t):
    return t.cell_rows()[-1].rstrip()


def modes(t):
    return MODE.findall(t.log("server"))


def start(case, config=None, panes=1):
    t = Tui(run_dir(f"rmxvsm-{case}"), cols=COLS, rows=ROWS, config=config).start()
    t.pump(1.0)
    for _ in range(panes - 1):
        t.prefix(b"p", 0.3)
        t.send(b"v", 0.8)
    return t


def wire(t):
    c = Client(f"{t.rundir}/run/remux.sock")
    c.hello()
    c.drain(0.5)
    return c


def first_pane(t):
    c = wire(t)
    try:
        c.send("ListSessionTree")
        for m in c.drain(1.0):
            if name_of(m) == "SessionTree":
                return only(m, "SessionTree")["unfiled"][0]["tabs"][0]["panes"][0]["id"]
    finally:
        c.close()
    raise SystemExit("ABORT: no SessionTree")


def make_view(t, name):
    pane = first_pane(t)
    c = wire(t)
    try:
        c.send({"ViewCreate": {"name": name}})
        vid = next(only(m, "ViewCreated")["id"] for m in c.drain(0.8)
                   if name_of(m) == "ViewCreated")
        c.send({"ViewAddCells": {"id": vid, "cells": [["Local", pane]]}})
        c.drain(0.8)
    finally:
        c.close()
    t.pump(0.5)


def in_view(t, name):
    return f"{name} │" in bar(t)


def leave_and_check(t, label, name, keys=b"q", session="main"):
    """Leave the View on screen with `Prefix w <keys>` and check both signals."""
    check(in_view(t, name), f"{label}: entered View {name!r}", repr(bar(t)))
    before = modes(t)
    check(before[-1:] in ([], ["NORMAL"]),
          f"{label}: the server's last mode before the leave is NORMAL (or never changed)",
          f"ModeChanged so far: {before}")
    t.prefix(b"w", 0.4)
    t.send(keys, 1.5)
    check(f"{session} │" in bar(t) and "[NORMAL]" in bar(t),
          f"{label}: after Prefix w {keys.decode()} the server bar reads [NORMAL]", repr(bar(t)))


def enter_by_switcher(t, name):
    ok = switch_to(t, lambda r: r.split()[-1:] == [name], f"view {name}")
    t.pump(1.5)
    return ok


def enter_by_manager(t, name):
    sm_open(t)
    sm_expand(t, "Views")
    sm_goto_text(t, name)
    t.send(b"\r", 1.5)


def type_name(t, name):
    t.send(name, 0.3)
    t.send(b"\r", 2.0)


def case_switcher_close():
    t = start("sc")
    try:
        make_view(t, "Qview")
        enter_by_switcher(t, "Qview")
        leave_and_check(t, "switcher_close", "Qview")
    finally:
        t.kill()


def case_switcher_delete():
    t = start("sd")
    try:
        make_view(t, "Keep")
        make_view(t, "Gone")
        enter_by_switcher(t, "Gone")
        leave_and_check(t, "switcher_delete", "Gone", keys=b"d")
    finally:
        t.kill()


def case_sidebar():
    t = start("sb", config=SIDEBAR)
    try:
        make_view(t, "Side")
        t.send(b"\x1bh", 0.6)
        rows = t.cell_rows()
        y = next((i for i, r in enumerate(rows[:-1]) if r[1:SIDEBAR_W - 1].strip() in ("Side", "* Side")), None)
        check(y is not None, "sidebar: the views panel lists the View", "\n".join(rows))
        if y is not None:
            t.send(b"G", 0.3)
            t.send(b"\r", 1.5)
        check(not any(m != "NORMAL" for m in modes(t)),
              "sidebar: no overlay told the server a non-NORMAL mode", f"{modes(t)}")
        leave_and_check(t, "sidebar", "Side")
    finally:
        t.kill()


def case_sm_enter():
    t = start("se")
    try:
        make_view(t, "Smv")
        enter_by_manager(t, "Smv")
        leave_and_check(t, "sm_enter", "Smv")
    finally:
        t.kill()


def case_new_view():
    t = start("nv")
    try:
        t.prefix(b"w", 0.4)
        t.send(b"n", 0.6)
        check(t.has("New View"), "new_view: the name prompt opened")
        type_name(t, "Fresh")
        leave_and_check(t, "new_view", "Fresh")
    finally:
        t.kill()


def case_palette_new():
    t = start("pn")
    try:
        t.prefix(b":", 0.6)
        t.send("ViewNew", 0.6)
        t.send(b"\r", 0.8)
        check(t.has("New View"), "palette_new: the palette opened the name prompt")
        type_name(t, "Palv")
        leave_and_check(t, "palette_new", "Palv")
    finally:
        t.kill()


def case_palette_in_view():
    t = start("pv")
    try:
        make_view(t, "Palin")
        enter_by_manager(t, "Palin")
        check(in_view(t, "Palin"), "palette_in_view: entered View 'Palin'", repr(bar(t)))
        t.prefix(b":", 0.6)
        t.send("ViewClose", 0.6)
        t.send(b"\r", 1.5)
        check("main │" in bar(t) and "[NORMAL]" in bar(t),
              "palette_in_view: the palette's ViewClose leaves the server bar at [NORMAL]", repr(bar(t)))
    finally:
        t.kill()


def press(t, x, y, button=0):
    t.send(f"\x1b[<{button};{x + 1};{y + 1}M".encode(), 0.1)
    t.send(f"\x1b[<{button};{x + 1};{y + 1}m".encode(), 0.6)


def find(t, needle, hi=None):
    for y, row in enumerate(t.cell_rows()[:-1]):
        x = row[:hi].find(needle)
        if x >= 0:
            return x, y
    return None


def case_menu_rename():
    # A View has no right-press arm, so this menu opens only on a tab, where
    # the server's bar is on screen at once.
    t = start("mr", config=SESSIONS_SIDEBAR)
    try:
        row = find(t, "main", SIDEBAR_W)
        check(row is not None, "menu_rename: the sessions panel shows session main")
        if row is not None:
            press(t, row[0], row[1], button=2)
            item = find(t, "Rename")
            check(item is not None, "menu_rename: the right-click menu offers Rename",
                  "\n".join(t.cell_rows()))
            if item is not None:
                press(t, item[0] + 1, item[1])
                check(t.has("Session"), "menu_rename: the prompt opened for a session")
                type_name(t, "named")
        check("[NORMAL]" in bar(t),
              "menu_rename: after the rename the server bar reads [NORMAL]", repr(bar(t)))
        check(modes(t)[-1:] == ["NORMAL"],
              "menu_rename: the server's last mode is NORMAL", f"{modes(t)}")
    finally:
        t.kill()


def case_view_rename():
    t = start("vr")
    try:
        make_view(t, "Old")
        # Enter without an overlay, so only the rename can leave a stale mode.
        t.prefix(b"w", 0.4)
        t.send(b"n", 0.6)
        type_name(t, "Hop")
        t.prefix(b"w", 0.4)
        t.send(b"r", 0.6)
        check(t.has("Rename View"), "view_rename: the rename prompt opened")
        type_name(t, "Renamed")
        leave_and_check(t, "view_rename", "Renamed")
    finally:
        t.kill()


def case_sm_compose():
    t = start("sm", panes=2)
    try:
        sm_mark_panes(t, panes=(0, 1))
        sm_add_to_view(t, settle=2.0)
        leave_and_check(t, "sm_compose", "View 1")
    finally:
        t.kill()


def case_sm_add_existing():
    t = start("sx", panes=2)
    try:
        make_view(t, "Have")
        sm_mark_panes(t, panes=(0, 1))
        sm_add_to_view(t, existing=True, settle=2.0)
        check("main │" in bar(t) and "[NORMAL]" in bar(t),
              "sm_add_existing: back on the tab, the server bar reads [NORMAL]", repr(bar(t)))
        check(modes(t)[-1:] == ["NORMAL"],
              "sm_add_existing: the server's last mode is NORMAL", f"{modes(t)}")
    finally:
        t.kill()


CASES = {
    "switcher_close": case_switcher_close,
    "switcher_delete": case_switcher_delete,
    "sidebar": case_sidebar,
    "sm_enter": case_sm_enter,
    "new_view": case_new_view,
    "palette_new": case_palette_new,
    "palette_in_view": case_palette_in_view,
    "menu_rename": case_menu_rename,
    "view_rename": case_view_rename,
    "sm_compose": case_sm_compose,
    "sm_add_existing": case_sm_add_existing,
}


def main():
    names = sys.argv[1:] or list(CASES)
    for name in names:
        print(name)
        try:
            CASES[name]()
        except (AssertionError, SystemExit) as e:
            check(False, f"{name}: aborted", str(e))
    if FAILS:
        print(f"\n{len(FAILS)} FAILED")
        sys.exit(1)
    print("\nALL PASS")


if __name__ == "__main__":
    main()
