#!/usr/bin/env python3
"""Mirror mode in a View never reaches a PENDING cell, nor counts it.

A restored View's cell on a dormant session is pending (`CellPending::Dormant`)
and shows `session not restored`. A client never types into such a cell, and
mirror mode must not either: its pane is not known to be the one saved.

  1  a frame client makes a View whose cell is the pane of session `nap`, and
     the server restarts with `automatic_restore = false`, so `nap` is
     dormant; a new session `live` is made and its pane added to the View;
  2  the real client enters the View and arms with `Alt-i`: the bar reads
     `[MIRROR 1]`, not 2, and a typed marker reaches the live pane (it prints
     `PEND:alpha`, assembled by its shell) while server.log records no
     `InputToPane` for the dormant pane;
  3  a frame client resurrects `nap`: the bar reads `[MIRROR 2]`, still armed,
     and the next keys DO reach the resurrected pane, which proves the log
     probe can see one.

Run from the repo root:  python3 tests/pty/mirror_pending.py
"""
import os
import re
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from pty_harness import Tui  # noqa: E402
from harness import Client, Server, name_of  # noqa: E402
from rundirs import run_dir  # noqa: E402
from mirror_mode import switch_to  # noqa: E402

RUNDIR = os.environ.get("RMX_RUNDIR") or run_dir("rmx-mirpend")
CONFIG = """
[general]
save_sessions = true
automatic_restore = false
"""
VIEW = "Pendview"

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


def pane_of(c, session):
    c.send("ListSessionTree")
    for m in c.drain(1.0):
        if name_of(m) == "SessionTree":
            for s in m["SessionTree"]["unfiled"]:
                if s["name"] == session:
                    return s["tabs"][0]["panes"][0]["id"]
    return None


def make_session(c, name):
    c.send({"CreateSession": {"name": name, "folder": None}})
    c.send({"Attach": {"session_name": name}})
    c.send({"Resize": {"cols": 100, "rows": 30}})
    c.drain(0.8)
    return pane_of(c, name)


def view_cells(c, vid):
    c.send({"ViewRename": {"id": vid, "name": VIEW}})
    cells = None
    for m in c.drain(0.8):
        if name_of(m) == "ViewList":
            for v in m["ViewList"]["views"]:
                if v["id"] == vid:
                    cells = v["cells"]
    return cells


def inputs_to(srv, pane):
    return len(re.findall(rf"msg=InputToPane\(pane_id={pane},", srv.log()))


def main():
    srv = Server(RUNDIR).start(config=CONFIG)
    t = None
    try:
        c = frame(srv)
        nap = make_session(c, "nap")
        c.send({"ViewCreate": {"name": VIEW}})
        vid = next(m["ViewCreated"]["id"] for m in c.drain(0.8) if name_of(m) == "ViewCreated")
        c.send({"ViewAddCells": {"id": vid, "cells": [["Local", nap]]}})
        c.drain(0.8)
        c.close()
        check(nap is not None, f"setup: session nap has pane {nap}")

        srv.restart()
        c = frame(srv)
        live = make_session(c, "live")
        c.send({"ViewAddCells": {"id": vid, "cells": [["Local", live]]}})
        c.drain(0.8)
        cells = view_cells(c, vid) or []
        c.close()
        pend = {cell["pane_id"]: cell.get("pending") for cell in cells}
        check(pend.get(nap) == "Dormant" and live in pend and pend[live] is None,
              f"restart: nap's cell is pending Dormant, live's is not ({cells})")

        t = Tui(RUNDIR, cols=110, rows=34)
        t.attach({**srv.env, "REMUX_ALLOW_NESTED": "1"})
        entered = switch_to(t, lambda r: r.endswith(VIEW) or r.split()[-1:] == [VIEW], VIEW)
        t.pump(2.0)
        in_view = entered and VIEW in t.cell_rows()[-1]
        check(in_view, f"entered the View (status bar {t.cell_rows()[-1].rstrip()!r})")
        check(any("session not restored" in r for r in t.cell_rows()),
              "the dormant cell reads 'session not restored'")

        t.send(b"\x1bi", 1.0)
        bar = t.cell_rows()[-1]
        check("[MIRROR 1]" in bar, f"armed: the bar counts only the live cell ({bar.rstrip()!r})")

        before_nap, before_live = inputs_to(srv, nap), inputs_to(srv, live)
        t.send("printf 'PEND:%s\\n' alpha\r", 1.5)
        check(inputs_to(srv, live) > before_live, "the marker reached the live pane")
        check(any("PEND:alpha" in r for r in t.cell_rows()),
              "and the live pane printed it")
        check(inputs_to(srv, nap) == before_nap,
              "no InputToPane reached the dormant pane")

        c = frame(srv)
        c.send({"ResurrectSession": {"name": "nap"}})
        c.drain(1.5)
        c.close()
        t.pump(2.0)
        bar = t.cell_rows()[-1]
        check("[MIRROR 2]" in bar, f"after the resurrect: still armed, both counted ({bar.rstrip()!r})")
        before_nap = inputs_to(srv, nap)
        t.send("printf 'PEND:%s\\n' beta\r", 1.5)
        check(inputs_to(srv, nap) > before_nap,
              "the resurrected pane now receives (the log probe can see one)")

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
