#!/usr/bin/env python3
"""A restored View's cell on a DORMANT session waits, then goes live on resurrect.

With `automatic_restore = false` a restart loads every session as dormant. A
cell on a dormant pane must not be subscribed: the server answers that with
`PaneExited`, and the client's `exited` is final, so the cell would read
`pane closed` for the rest of the client's life. Only a real PTY sees what the
client paints, so this drives the real client:

  1  a frame client makes a View whose one cell is the pane of session `nap`,
     and the server restarts with `remux stop` and a relaunch on the same dirs;
  2  the real client enters the View from the switcher: the cell reads
     `session not restored`, never `pane closed`;
     A wheel over the cell sends no `ScrollPane`: server.log names every
     inbound message, so the line count is the evidence. Then a wheel over the
     live cell after the resurrect must send one, which proves the probe;
  3  a frame client resurrects `nap`; keys typed into the View reach the
     resurrected pane, which prints a marker it assembles itself
     (`printf 'LIVE:%s' alpha` typed, `LIVE:alpha` searched for), without
     restarting the client.

Run from the repo root:  python3 tests/pty/view_restore_dormant.py
"""
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from pty_harness import Tui  # noqa: E402
from harness import Client, Server, name_of  # noqa: E402
from rundirs import run_dir  # noqa: E402

RUNDIR = os.environ.get("RMX_RUNDIR") or run_dir("rmx-vrdorm")
CONFIG = """
[general]
save_sessions = true
automatic_restore = false
"""
VIEW = "Napview"

fails = []


def check(cond, label):
    print(("PASS  " if cond else "FAIL  ") + label)
    if not cond:
        fails.append(label)


def frame(srv):
    c = Client(srv.sock)
    c.hello()
    c.drain(0.5)
    return c


def setup(srv):
    c = frame(srv)
    c.send({"CreateSession": {"name": "nap", "folder": None}})
    c.send({"Attach": {"session_name": "nap"}})
    c.send({"Resize": {"cols": 100, "rows": 30}})
    c.drain(0.8)
    c.send("ListSessionTree")
    pane = None
    for m in c.drain(1.0):
        if name_of(m) == "SessionTree":
            for s in m["SessionTree"]["unfiled"]:
                if s["name"] == "nap":
                    pane = s["tabs"][0]["panes"][0]["id"]
    c.send({"ViewCreate": {"name": VIEW}})
    vid = next(m["ViewCreated"]["id"] for m in c.drain(0.8) if name_of(m) == "ViewCreated")
    c.send({"ViewAddCells": {"id": vid, "cells": [["Local", pane]]}})
    c.drain(0.8)
    c.close()
    return pane, vid


def listed_cells(srv, vid):
    """The View's cells in the `ViewList` a new connection is pushed."""
    c = Client(srv.sock)
    msgs = [c.hello()] + c.drain(0.8)
    c.close()
    for m in msgs:
        if name_of(m) == "ViewList":
            for v in m["ViewList"]["views"]:
                if v["id"] == vid:
                    return v["cells"]
    return None


def screen_has(t, needle):
    return any(needle in r for r in t.cell_rows())


def wait_for(t, needle, secs):
    end = time.time() + secs
    while time.time() < end:
        t.pump(0.3)
        if screen_has(t, needle):
            return True
    return screen_has(t, needle)


def main():
    srv = Server(RUNDIR).start(config=CONFIG)
    t = None
    try:
        pane, vid = setup(srv)
        check(pane is not None, f"setup: session nap has pane {pane}")
        cells = listed_cells(srv, vid)
        check(cells and cells[0]["pane_id"] == pane, f"setup: the View holds it ({cells})")
        srv.restart()
        cells = listed_cells(srv, vid)
        check(cells and cells[0].get("pending") == "Dormant",
              f"restart: the cell is listed pending Dormant ({cells})")

        t = Tui(RUNDIR, cols=110, rows=34)
        t.attach({**srv.env, "REMUX_ALLOW_NESTED": "1"})
        t.send(b"\x1bs", 1.0)
        if not screen_has(t, VIEW):
            t.dump("switcher")
        check(screen_has(t, VIEW), "switcher lists the restored View")
        t.send("k", 0.3)
        t.send("\r", 1.2)
        t.pump(1.0)
        in_view = VIEW in t.cell_rows()[-1]
        check(in_view, f"entered the View (status bar {t.cell_rows()[-1].rstrip()!r})")
        if not in_view:
            t.dump("not in view")
        check(screen_has(t, "session not restored"), "the dormant cell reads 'session not restored'")
        check(not screen_has(t, "pane closed"), "and never 'pane closed'")
        wheel = f"\x1b[<64;{t.cols // 2};{t.rows // 2}M"
        scrolls = srv.log().count("ScrollPane")
        t.send(wheel, 0.8)
        check(srv.log().count("ScrollPane") == scrolls,
              "a wheel over the pending cell sends no ScrollPane")

        c = frame(srv)
        c.send({"ResurrectSession": {"name": "nap"}})
        c.drain(1.5)
        c.close()
        t.pump(1.5)
        t.send("printf 'LIVE:%s\\n' alpha\r", 0.5)
        # Read with the status bar: typed into a plain session, the same line
        # would print the marker with no View on screen.
        live = in_view and wait_for(t, "LIVE:alpha", 6.0) and VIEW in t.cell_rows()[-1]
        check(live, "after the resurrect the cell streams what its pane printed")
        check(not screen_has(t, "session not restored"), "and the label is gone")
        check(not screen_has(t, "pane closed"), "and it never read 'pane closed'")
        scrolls = srv.log().count("ScrollPane")
        t.send(wheel, 0.8)
        check(srv.log().count("ScrollPane") > scrolls,
              "a wheel over the live cell sends ScrollPane (the probe can see one)")
        check(t.alive(), "the client is alive")
        logs = t.log("client") + t.log("server")
        check("panicked at" not in logs, "no panic in either log")
        if fails:
            t.dump("final")
    finally:
        if t is not None:
            t.kill()
        srv.kill()
    if fails:
        print(f"\n{len(fails)} FAILED")
        sys.exit(1)
    print("\nALL PASS")


if __name__ == "__main__":
    main()
