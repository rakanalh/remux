#!/usr/bin/env python3
"""`state.json` across builds: a file this build writes loads in an older
build, and a file that build writes loads here.

Builds nothing. `$REMUX_OLD_BIN` names the older binary, made once from a
scratch worktree, never from a checkout someone is working in:

    git worktree add --detach <scratch> <commit>
    cargo build --manifest-path <scratch>/Cargo.toml --target-dir <scratch>/target
    REMUX_OLD_BIN=<scratch>/target/debug/remux python3 tests/frame/state_compat.py [case ...]

Without it the harness prints SKIP and exits 0, which is visible and never a
silent pass. Each case needs a build from before the feature it covers, so the
harness is run once per old binary, naming its cases:

  71b60fb (before agent session restore): new_to_old, old_to_new
  7e6c39e (before views were persisted):  views_new_to_old, views_old_to_new
  1ccf74b (before the side masters):      layout_new_to_old, layout_old_to_new

With no case named, the agent session cases run.

new_to_old        this build stores an agent session record and saves on stop;
                  the old server starts on the same dirs and restores the session.
old_to_new        the old server creates a session and saves on stop; this build
                  starts on the same dirs, restores it, and holds no record.
views_new_to_old  this build saves a View and a `state_id`; the old server
                  starts on the same dirs and still restores the session.
views_old_to_new  the old server saves a session while a View exists; this build
                  restores the session with an empty view registry.
layout_new_to_old this build saves a `master_left` tab with a chosen master; the
                  old server restores it as `master` with the same master.
layout_old_to_new the old server saves a `master` tab with a chosen master; this
                  build restores it as the centred `master`, master kept.

Both servers log "restored N sessions" only after `load_state` parsed the
file; a file it cannot parse is logged as a failure and starts fresh, so the
count is the evidence. `STATE_COMPAT_PROBE=corrupt` truncates the file between
the two servers, which must turn both directions red.

Run: REMUX_OLD_BIN=... python3 tests/frame/state_compat.py
"""
import json
import os
import re
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import BIN, Client, Server, layout_on_bar, name_of  # noqa: E402
from rundirs import run_dir  # noqa: E402

RUNDIR = os.environ.get("RMX_RUNDIR") or run_dir("rmx-statecompat")
OLD = os.environ.get("REMUX_OLD_BIN")
RECORD_ID = "abcd0000-1111-4222-8333-944445555001"
CONFIG = """
[general]
save_sessions = true
automatic_restore = true
"""

failures = []


def check(cond, label):
    print(("PASS  " if cond else "FAIL  ") + label)
    if not cond:
        failures.append(label)


def launch(srv, binary):
    """Start `binary` as the server on `srv`'s dirs, keeping what is there."""
    srv.proc = subprocess.Popen([binary, "server"], env=srv.env,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(200):
        if os.path.exists(srv.sock):
            time.sleep(0.3)
            return
        time.sleep(0.05)
    raise SystemExit(f"no socket from {binary}")


def stop(srv):
    """SIGTERM, which saves on the way out, as `remux stop` does. Sent
    directly so that this build's CLI never has to speak to the old server."""
    srv.proc.terminate()
    srv.proc.wait(timeout=10)
    for _ in range(100):
        if not os.path.exists(srv.sock):
            break
        time.sleep(0.05)


def create_session(srv, name):
    c = Client(srv.sock)
    c.hello()
    c.send({"CreateSession": {"name": name, "folder": None}})
    c.send({"Attach": {"session_name": name}})
    c.send({"Resize": {"cols": 100, "rows": 30}})
    c.drain(0.8)
    c.send("ListSessionTree")
    pane = None
    for m in c.drain(0.8):
        if name_of(m) == "SessionTree":
            for sess in m["SessionTree"]["unfiled"]:
                if sess["name"] == name:
                    pane = sess["tabs"][0]["panes"][0]["id"]
    c.close()
    return pane


def report(srv, pane):
    c = Client(srv.sock)
    c.hello()
    c.send({"AgentSession": {"agent": "claude", "reference": {"Id": RECORD_ID}, "pane": pane}})
    try:
        for m in c.drain(1.0):
            if name_of(m) in ("AgentSessionStored", "Error"):
                return m
    finally:
        c.close()
    return None


def state_file(srv):
    return f"{srv.rundir}/data/remux/state.json"


def between(srv):
    if os.environ.get("STATE_COMPAT_PROBE") == "corrupt":
        with open(state_file(srv), "r+") as f:
            f.truncate(20)
        print("probe: state.json truncated")


def restored_since(srv, offset):
    m = re.findall(r"restored (\d+) sessions", srv.log()[offset:])
    return int(m[-1]) if m else None


def new_to_old():
    srv = Server(f"{RUNDIR}-n2o").start(config=CONFIG)
    try:
        pane = create_session(srv, "compat")
        r = report(srv, pane)
        check(name_of(r) == "AgentSessionStored", f"new_to_old: this build stored a record (got {r})")
        stop(srv)
        with open(state_file(srv)) as f:
            saved = json.load(f)
        check(str(pane) in saved.get("agent_sessions", {}),
              "new_to_old: the file this build wrote holds agent_sessions")
        between(srv)
        offset = len(srv.log())
        launch(srv, OLD)
        n = restored_since(srv, offset)
        check(n is not None and n >= 1, f"new_to_old: the old server restored the session (restored {n})")
        check("panicked at" not in srv.log()[offset:], "new_to_old: no panic in the old server's log")
    finally:
        srv.kill()


def old_to_new():
    srv = Server(f"{RUNDIR}-o2n").start(config=CONFIG)
    srv.kill()
    try:
        launch(srv, OLD)
        create_session(srv, "compat")
        stop(srv)
        with open(state_file(srv)) as f:
            saved = json.load(f)
        check("agent_sessions" not in saved, "old_to_new: the old server's file has no agent_sessions")
        between(srv)
        offset = len(srv.log())
        launch(srv, BIN)
        n = restored_since(srv, offset)
        check(n is not None and n >= 1, f"old_to_new: this build restored the session (restored {n})")
        log = srv.log()[offset:]
        check("typed resume" not in log, "old_to_new: and typed nothing")
        check("panicked at" not in log, "old_to_new: no panic in this build's log")
    finally:
        srv.kill()


def make_view(srv, session_name):
    """A View over the first pane of `session_name`, on a connection of its own."""
    c = Client(srv.sock)
    c.hello()
    c.drain(0.4)
    c.send("ListSessionTree")
    pane = None
    for m in c.drain(0.8):
        if name_of(m) == "SessionTree":
            for sess in m["SessionTree"]["unfiled"]:
                if sess["name"] == session_name:
                    pane = sess["tabs"][0]["panes"][0]["id"]
    c.send({"ViewCreate": {"name": "Compat"}})
    vid = next((m["ViewCreated"]["id"] for m in c.drain(0.8) if name_of(m) == "ViewCreated"), None)
    c.send({"ViewAddCells": {"id": vid, "cells": [["Local", pane]]}})
    c.drain(0.6)
    c.close()
    return vid


def views_on_connect(srv):
    c = Client(srv.sock)
    msgs = [c.hello()] + c.drain(0.6)
    c.close()
    lists = [m["ViewList"]["views"] for m in msgs if name_of(m) == "ViewList"]
    return lists[0] if lists else None


def views_new_to_old():
    srv = Server(f"{RUNDIR}-vn2o").start(config=CONFIG)
    try:
        create_session(srv, "compat")
        vid = make_view(srv, "compat")
        stop(srv)
        with open(state_file(srv)) as f:
            saved = json.load(f)["state"]
        check([v["id"] for v in saved.get("views", [])] == [vid] and saved.get("state_id"),
              f"views_new_to_old: the file this build wrote holds the View and a state_id "
              f"(views {saved.get('views')}, state_id {saved.get('state_id')!r})")
        between(srv)
        offset = len(srv.log())
        launch(srv, OLD)
        n = restored_since(srv, offset)
        check(n is not None and n >= 1, f"views_new_to_old: the old server restored the session (restored {n})")
        check("panicked at" not in srv.log()[offset:], "views_new_to_old: no panic in the old server's log")
    finally:
        srv.kill()


def views_old_to_new():
    srv = Server(f"{RUNDIR}-vo2n").start(config=CONFIG)
    srv.kill()
    try:
        launch(srv, OLD)
        create_session(srv, "compat")
        make_view(srv, "compat")
        stop(srv)
        with open(state_file(srv)) as f:
            saved = json.load(f)["state"]
        check("views" not in saved and "state_id" not in saved,
              f"views_old_to_new: the old server's file has no views and no state_id ({sorted(saved)})")
        between(srv)
        offset = len(srv.log())
        launch(srv, BIN)
        n = restored_since(srv, offset)
        check(n is not None and n >= 1, f"views_old_to_new: this build restored the session (restored {n})")
        views = views_on_connect(srv)
        check(views == [], f"views_old_to_new: with an empty view registry ({views})")
        check("panicked at" not in srv.log()[offset:], "views_old_to_new: no panic in this build's log")
    finally:
        srv.kill()


def master_tab(srv, layout):
    """A session "compat" of three panes in `layout`, its SECOND pane the
    master (the first is what an unset master falls back to). Returns that pane."""
    c = Client(srv.sock)
    c.hello()
    c.send({"CreateSession": {"name": "compat", "folder": None}})
    c.send({"Attach": {"session_name": "compat"}})
    c.send({"Resize": {"cols": 100, "rows": 30}})
    for cmd in ("PaneNew", "PaneNew", {"LayoutSet": layout}):
        c.send({"Command": cmd})
    c.drain(1.0)
    c.send("ListSessionTree")
    tree = next(m["SessionTree"] for m in c.drain(0.8) if name_of(m) == "SessionTree")
    second = sorted(p["id"] for p in tree["unfiled"][0]["tabs"][0]["panes"])[1]
    c.send({"Command": {"SessionSwitchPane": {"session": "compat", "tab_index": 0,
                                              "pane_id": second}}})
    c.send({"Command": "SetMaster"})
    c.drain(0.6)
    c.close()
    return second


def saved_master(srv):
    """The `Master` layout mode of the saved session's one tab, or None."""
    with open(state_file(srv)) as f:
        tab = json.load(f)["state"]["sessions"]["compat"]["tabs"][0]
    return tab["layout_mode"].get("Master")


def layout_on_screen(srv):
    c = Client(srv.sock)
    c.hello()
    c.send({"Attach": {"session_name": "compat"}})
    c.send({"Resize": {"cols": 100, "rows": 30}})
    frames = [m["FullRender"]["cells"] for m in c.drain(1.0) if name_of(m) == "FullRender"]
    c.close()
    return layout_on_bar("".join(cell["c"] for cell in frames[-1][-1])) if frames else None


def layout_across(label, writer, reader, layout, position):
    """`writer` saves a tab in `layout`, `reader` restores it as `master`."""
    srv = Server(f"{RUNDIR}-{label}").start(config=CONFIG)
    srv.kill()
    try:
        launch(srv, writer)
        master = master_tab(srv, layout)
        stop(srv)
        saved = saved_master(srv) or {}
        check(saved.get("position") == position and saved.get("master_pane") == master,
              f"{label}: the saved tab has position {position} and master {master} ({saved})")
        between(srv)
        offset = len(srv.log())
        launch(srv, reader)
        n = restored_since(srv, offset)
        check(n == 1, f"{label}: the other build restored the session (restored {n})")
        shown = layout_on_screen(srv)
        check(shown == "master", f"{label}: and shows it as master ({shown})")
        stop(srv)
        kept = (saved_master(srv) or {}).get("master_pane")
        check(kept == master, f"{label}: with the same master pane ({kept})")
        check("panicked at" not in srv.log(), f"{label}: no panic in the log")
    finally:
        srv.kill()


def layout_new_to_old():
    layout_across("layout_new_to_old", BIN, OLD, "master_left", "Left")


def layout_old_to_new():
    layout_across("layout_old_to_new", OLD, BIN, "master", None)


CASES = {
    "new_to_old": new_to_old,
    "old_to_new": old_to_new,
    "views_new_to_old": views_new_to_old,
    "views_old_to_new": views_old_to_new,
    "layout_new_to_old": layout_new_to_old,
    "layout_old_to_new": layout_old_to_new,
}


def main():
    if not OLD:
        print("SKIP  state_compat: set REMUX_OLD_BIN to an older build (see the docstring)")
        return
    if not os.access(OLD, os.X_OK):
        raise SystemExit(f"REMUX_OLD_BIN={OLD} is not an executable")
    for name in sys.argv[1:] or ["new_to_old", "old_to_new"]:
        print(f"--- {name}")
        CASES[name]()
    if failures:
        print(f"\n{len(failures)} FAILED")
        sys.exit(1)
    print("\nALL PASS")


if __name__ == "__main__":
    main()
