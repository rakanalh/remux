#!/usr/bin/env python3
"""Views survive a server restart.

Every case runs on a throwaway server of its own and restarts it with a real
`remux stop` and a relaunch on the same dirs. What a case asserts after the
restart is read from the first `ViewList` a NEW connection receives, and from
`state.json`. A case that expects something to be dropped first asserts, from a
frame client, that it was there before the restart.

survive          a View with two live local cells comes back with its id, name,
                 layout, focus and cell ids, under `automatic_restore` on and off.
saved_on_change  `state.json` holds the View right after `ViewCreate` and
                 `ViewAddCells`, read while the server runs, and no longer holds
                 it right after `ViewDelete`.
ids_not_reused   after the restart a new View gets an id above every restored
                 one, and a cell added to a restored View an id above its cells.

Run:  python3 tests/frame/view_restore.py [case ...]
"""
import json
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import Client, Server, name_of  # noqa: E402
from rundirs import run_dir  # noqa: E402

RUNDIR = os.environ.get("RMX_RUNDIR") or run_dir("rmx-viewrestore")
CONFIG = """
[general]
save_sessions = true
automatic_restore = {restore}
"""

failures = []


def check(cond, label):
    print(("PASS  " if cond else "FAIL  ") + label)
    if not cond:
        failures.append(label)


def server(case, restore=True):
    return Server(f"{RUNDIR}/{case}").start(
        config=CONFIG.format(restore="true" if restore else "false"))


def connect(srv):
    """A connection and the `ViewList` the server pushes it on connect."""
    c = Client(srv.sock)
    msgs = [c.hello()] + c.drain(0.8)
    lists = [m["ViewList"]["views"] for m in msgs if name_of(m) == "ViewList"]
    return c, (lists[0] if lists else None)


def view_lists(msgs):
    return [m["ViewList"]["views"] for m in msgs if name_of(m) == "ViewList"]


def session_panes(c, name="main", splits=1):
    c.send({"CreateSession": {"name": name, "folder": None}})
    c.send({"Attach": {"session_name": name}})
    c.send({"Resize": {"cols": 100, "rows": 30}})
    for _ in range(splits):
        c.send({"Command": "PaneSplitVertical"})
    c.drain(0.8)
    return tree_panes(c, name)


def tree_panes(c, name):
    c.send("ListSessionTree")
    for m in c.drain(1.0):
        if name_of(m) != "SessionTree":
            continue
        tree = m["SessionTree"]
        sessions = tree["unfiled"] + [s for f in tree["folders"] for s in f["sessions"]]
        for s in sessions:
            if s["name"] == name:
                return [p["id"] for t in s["tabs"] for p in t["panes"]]
    return []


def make_view(c, name, cells):
    c.send({"ViewCreate": {"name": name}})
    vid = next(m["ViewCreated"]["id"] for m in c.drain(0.8) if name_of(m) == "ViewCreated")
    if cells:
        c.send({"ViewAddCells": {"id": vid, "cells": cells}})
    c.drain(0.8)
    return vid


def find(views, vid):
    return next((v for v in views or [] if v["id"] == vid), None)


def state_json(srv):
    try:
        with open(f"{srv.rundir}/data/remux/state.json") as f:
            return json.load(f)
    except (OSError, ValueError):
        return None


def saved_view_ids(srv):
    st = state_json(srv)
    return [v["id"] for v in (st or {}).get("state", {}).get("views", [])]


def poll(pred, t=3.0):
    end = time.time() + t
    while time.time() < end:
        if pred():
            return True
        time.sleep(0.1)
    return pred()


def no_panic(srv, label):
    check("panicked at" not in srv.log(), f"{label}: no panic in server.log")


def signature(v):
    return {
        "id": v["id"],
        "name": v["name"],
        "layout": v["layout"],
        "custom_tree": v["custom_tree"],
        "focused": v["focused"],
        "cells": [(c["id"], c["conn"], c["pane_id"]) for c in v["cells"]],
    }


# --- cases -------------------------------------------------------------------

def survive():
    for restore in (True, False):
        label = f"survive[automatic_restore={str(restore).lower()}]"
        srv = server(f"survive-{int(restore)}", restore)
        try:
            c, _ = connect(srv)
            panes = session_panes(c)
            check(len(panes) == 2, f"{label}: setup has two panes ({panes})")
            vid = make_view(c, "Keep", [["Local", p] for p in panes])
            c.send({"ViewCycleLayout": {"id": vid}})
            c.drain(0.5)
            c.send("ListSessionTree")
            c.drain(0.3)
            _, before = connect(srv)
            v = find(before, vid)
            check(v is not None and len(v["cells"]) == 2, f"{label}: pre-state lists the View")
            if v is None:
                continue
            c.send({"ViewSetFocus": {"id": vid, "cell_id": v["cells"][1]["id"]}})
            c.drain(0.5)
            _, before = connect(srv)
            want = signature(find(before, vid))
            check(want["focused"] == 1, f"{label}: pre-state focus is on the second cell")
            c.close()
            srv.restart()
            _, after = connect(srv)
            got = find(after, vid)
            check(got is not None and signature(got) == want,
                  f"{label}: the View came back unchanged ({got and signature(got)} vs {want})")
            no_panic(srv, label)
        finally:
            srv.kill()


def saved_on_change():
    srv = server("saved")
    try:
        c, _ = connect(srv)
        panes = session_panes(c)
        time.sleep(0.5)
        check(saved_view_ids(srv) == [], "saved_on_change: no View on disk before ViewCreate")
        vid = make_view(c, "Disk", [["Local", panes[0]]])
        check(poll(lambda: vid in saved_view_ids(srv)),
              f"saved_on_change: state.json holds the View while the server runs ({saved_view_ids(srv)})")
        st = state_json(srv) or {}
        cells = next((v["cells"] for v in st.get("state", {}).get("views", []) if v["id"] == vid), [])
        check([c["pane_id"] for c in cells] == [panes[0]],
              f"saved_on_change: with its cell ({cells})")
        c.send({"ViewDelete": {"id": vid}})
        c.drain(0.3)
        check(poll(lambda: vid not in saved_view_ids(srv)),
              f"saved_on_change: and no longer after ViewDelete ({saved_view_ids(srv)})")
        no_panic(srv, "saved_on_change")
    finally:
        srv.kill()


def ids_not_reused():
    srv = server("ids")
    try:
        c, _ = connect(srv)
        panes = session_panes(c)
        first = make_view(c, "A", [["Local", panes[0]]])
        second = make_view(c, "B", [["Local", p] for p in panes])
        c.close()
        _, before = connect(srv)
        old_cells = [x["id"] for x in find(before, second)["cells"]]
        srv.restart()
        c, after = connect(srv)
        check(find(after, first) and find(after, second),
              "ids_not_reused: both Views came back")
        fresh = make_view(c, "C", [])
        check(fresh > max(first, second),
              f"ids_not_reused: a new View's id {fresh} is above {first} and {second}")
        c.send({"ViewAddCells": {"id": second, "cells": [["Local", panes[0]]]}})
        lists = view_lists(c.drain(0.8))
        v = find(lists[-1] if lists else [], second)
        new_ids = [x["id"] for x in (v or {}).get("cells", []) if x["id"] not in old_cells]
        check(len(new_ids) == 1 and new_ids[0] > max(old_cells),
              f"ids_not_reused: the added cell's id {new_ids} is above {old_cells}")
        no_panic(srv, "ids_not_reused")
    finally:
        srv.kill()


CASES = {
    "survive": survive,
    "saved_on_change": saved_on_change,
    "ids_not_reused": ids_not_reused,
}


def main():
    chosen = sys.argv[1:] or list(CASES)
    for name in chosen:
        print(f"--- {name}")
        CASES[name]()
    if failures:
        print(f"\n{len(failures)} FAILED")
        for f in failures:
            print(f"  {f}")
        sys.exit(1)
    print("\nALL PASS")


if __name__ == "__main__":
    main()
