#!/usr/bin/env python3
"""A renamed session's new name reaches the bar of every client attached to it.

The session name is composited into the server's status bar, which is part of
every frame. A rename that sends no frame leaves each attached client reading
the OLD name until some unrelated output happens to redraw it. Each case renames
the session `main` to `named` by one route, with no shell output after it, and
reads:

  * the bar the PTY client shows: `named │`, never `main │`;
  * the bar of a BYSTANDER, a second (frame) client attached to the session,
    from the frames it was sent;
  * a follow-up that needs the client's attached name: Alt-s into a View and
    `Prefix w q` back out, which re-attaches by that name, and then a typed
    line that the shell assembles (`printf 'BACK:%s' ok`) must land.

  menu      the sessions panel's right-click menu, Rename (SessionRenameByName)
  prefix    `Prefix x r` (SessionRename on the attached session)
  manager   the session manager's `s r` on the session row (SessionRenameByName)

Run from the repo root:  python3 tests/pty/session_rename_bar.py [case ...]
"""
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
                                "frame"))
from pty_harness import Tui, sm_goto_text, sm_open  # noqa: E402
from rundirs import run_dir  # noqa: E402
from harness import Client, name_of, only  # noqa: E402
from mirror_mode import switch_to  # noqa: E402

COLS, ROWS = 120, 34
SIDEBAR_W = 28
CONFIG = (f'[[sidebar]]\nedge = "left"\nsize = {SIDEBAR_W}\nvisible = true\n'
          '\n  [[sidebar.panel]]\n  plugin = "sessions"\n  weight = 1\n')
VIEW = "Rv"

FAILS = []


def check(cond, label, detail=""):
    print(("  PASS  " if cond else "  FAIL  ") + label + ("" if cond else f"\n        {detail}"))
    if not cond:
        FAILS.append(label)


class Bystander:
    """A frame client attached to `main`, its bottom row rebuilt from frames."""

    def __init__(self, sock, cols, rows):
        self.cols, self.rows = cols, rows
        self.row = [" "] * cols
        self.c = Client(sock)
        self.c.hello()
        self.c.send({"Attach": {"session_name": "main"}})
        self.c.send({"Resize": {"cols": cols, "rows": rows}})
        self.pump(1.0)

    def pump(self, t=0.6):
        for m in self.c.drain(t):
            n = name_of(m)
            if n == "FullRender":
                cells = only(m, n)["cells"]
                if len(cells) == self.rows:
                    self.row = [c.get("c", " ") if isinstance(c, dict) else " "
                                for c in cells[-1][:self.cols]]
            elif n == "RenderDiff":
                for ch in only(m, n)["changes"]:
                    if ch["y"] == self.rows - 1 and ch["x"] < self.cols:
                        cell = ch["cell"]
                        self.row[ch["x"]] = cell.get("c", " ") if isinstance(cell, dict) else " "

    def bar(self):
        return "".join(self.row)

    def close(self):
        self.c.close()


def bar(t):
    return t.cell_rows()[-1].rstrip()


def press(t, x, y, button=0):
    t.send(f"\x1b[<{button};{x + 1};{y + 1}M".encode(), 0.1)
    t.send(f"\x1b[<{button};{x + 1};{y + 1}m".encode(), 0.6)


def find(t, needle, hi=None):
    for y, row in enumerate(t.cell_rows()[:-1]):
        x = row[:hi].find(needle)
        if x >= 0:
            return x, y
    return None


def rename_by_menu(t):
    row = find(t, "main", SIDEBAR_W)
    check(row is not None, "menu: the sessions panel shows session main")
    if row is None:
        return
    press(t, row[0], row[1], button=2)
    item = find(t, "Rename")
    check(item is not None, "menu: the right-click menu offers Rename", "\n".join(t.cell_rows()))
    if item is not None:
        press(t, item[0] + 1, item[1])
        t.send("named", 0.3)
        t.send(b"\r", 1.5)
    # The right-click left the keyboard on the panel; go back to the pane.
    t.send(b"\x1bl", 0.6)


def rename_by_prefix(t):
    t.prefix(b"x", 0.4)
    t.send(b"r", 0.6)
    t.send("named", 0.3)
    t.send(b"\r", 1.5)


def rename_by_manager(t):
    sm_open(t)
    sm_goto_text(t, "main")
    t.send(b"s", 0.2)
    t.send(b"r", 0.6)
    t.send("named", 0.3)
    t.send(b"\r", 1.0)
    t.send(b"\x1b", 1.5)


def make_view(t):
    c = Client(f"{t.rundir}/run/remux.sock")
    c.hello()
    try:
        c.send("ListSessionTree")
        pane = None
        for m in c.drain(1.0):
            if name_of(m) == "SessionTree":
                tree = only(m, "SessionTree")
                pane = tree["unfiled"][0]["tabs"][0]["panes"][0]["id"]
        c.send({"ViewCreate": {"name": VIEW}})
        vid = next(only(m, "ViewCreated")["id"] for m in c.drain(0.8) if name_of(m) == "ViewCreated")
        c.send({"ViewAddCells": {"id": vid, "cells": [["Local", pane]]}})
        c.drain(0.8)
    finally:
        c.close()


def run(case, rename):
    print(case)
    t = Tui(run_dir(f"rmxsrb-{case}"), cols=COLS, rows=ROWS, config=CONFIG).start()
    by = None
    try:
        t.pump(1.0)
        check("main │" in bar(t), f"{case}: the bar starts on main", repr(bar(t)))
        by = Bystander(f"{t.rundir}/run/remux.sock", COLS - SIDEBAR_W, ROWS)
        check("main │" in by.bar(), f"{case}: the bystander's bar starts on main", repr(by.bar()))
        make_view(t)
        t.pump(0.5)
        by.pump(0.5)

        mark = len(t.log("server"))
        rename(t)
        t.pump(0.5)
        by.pump(1.0)
        check('new: "named"' in t.log("server")[mark:] or 'new="named"' in t.log("server")[mark:],
              f"{case}: the server renamed the session", t.log("server")[mark:][-400:])
        check("named │" in bar(t) and "main │" not in bar(t),
              f"{case}: the client's bar shows the new name", repr(bar(t)))
        check("named │" in by.bar() and "main │" not in by.bar(),
              f"{case}: the bystander's bar shows the new name", repr(by.bar()))

        ok = switch_to(t, lambda r: r.split()[-1:] == [VIEW], f"view {VIEW}")
        t.pump(1.5)
        check(ok and f"{VIEW} │" in bar(t), f"{case}: entered the View", repr(bar(t)))
        t.prefix(b"w", 0.4)
        t.send(b"q", 1.5)
        check("named │" in bar(t), f"{case}: Prefix w q comes back to the renamed session", repr(bar(t)))
        t.send("printf 'BACK:%s\\n' ok\r", 1.2)
        check(any("BACK:ok" in r for r in t.cell_rows()),
              f"{case}: a line typed after the leave runs in the session's pane",
              "\n".join(t.cell_rows()[-6:]))
        log = t.log("server")
        check('Attach { session_name: "main" }' not in log[mark:],
              f"{case}: nothing re-attached by the old name", log[mark:][-600:])
        check(t.alive(), f"{case}: the client is alive")
        check("panicked at" not in t.log("client") + log, f"{case}: no panic in either log")
    finally:
        if by is not None:
            by.close()
        t.kill()


CASES = {"menu": rename_by_menu, "prefix": rename_by_prefix, "manager": rename_by_manager}


def main():
    for name in sys.argv[1:] or list(CASES):
        try:
            run(name, CASES[name])
        except (AssertionError, SystemExit, StopIteration) as e:
            check(False, f"{name}: aborted", repr(e))
    if FAILS:
        print(f"\n{len(FAILS)} FAILED")
        sys.exit(1)
    print("\nALL PASS")


if __name__ == "__main__":
    main()
