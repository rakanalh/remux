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
prune_one        a three-cell View whose middle pane exited comes back with the
                 other two, focus on the same cell and a custom tree holding
                 exactly the surviving cells.
prune_all        a View whose every pane exited is gone; a control View is not.
saved_empty      a View saved with no cells is gone; a control View is not.
dormant          with `automatic_restore = false`, a cell on a dormant session's
                 pane is listed `pending = Dormant` and a cell on a pane in no
                 session is gone. `ResurrectSession` is followed by a `ViewList`
                 with the marker cleared, and `SubscribePane` then answers
                 `PaneContent`, not `PaneExited`.
state_id         a server's `SessionTree.state_id` is 32 hex characters, is on disk
                 before any structural change, is the same after a restart, and
                 is new after `state.json` is deleted, or on every start with
                 `save_sessions = false`.
quiet            a request that changes nothing (an unknown View or cell, focus
                 on the focused cell, an empty add)
                 reaches a second client as no `ViewList` and leaves `state.json`
                 untouched; a real change still broadcasts.
burst_saved      a burst of `ViewResizeCell`, as a held key sends, broadcasts
                 each step and is on disk within a second of the last one.
bad_file_kept    a `state.json` that does not parse is still byte for byte the same
                 after the server started on it and generated its `state_id`.

The `verdict_*` cases share one rig and run in the order listed, with `automatic_restore = false` so that
the View's Local cell is itself pending (`Dormant`) and only the Local check
can keep a verdict off it. Its Remote cells name a remote `mini` that does not
exist: the server never resolves a remote itself, so none is needed. Client A
sends each verdict; client B must receive exactly one `ViewList` for a verdict
that changes something and none for one that does not.

verdict_pending  after the restart every Remote cell is `Unverified` and the
                 Local one is `Dormant`, never `Unverified`.
verdict_apply    `live` clears a marker, `dormant` sets `Dormant`, `gone`
                 removes the cell from the list and from `state.json`.
verdict_noop     a repeat, a verdict on the Local cell, on a resolved cell, on
                 an unknown cell and on an unknown View change nothing.
verdict_late     a later `live` or `gone` for a `Dormant` remote cell applies.
verdict_last     `gone` for a View's only cells deletes the View.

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


def tree_leaves(node):
    if node is None:
        return []
    if "Stack" in node:
        return list(node["Stack"]["panes"])
    split = node["Split"]
    return tree_leaves(split["first"]) + tree_leaves(split["second"])


def exit_pane(c, pane):
    c.send({"InputToPane": {"pane_id": pane, "data": list(b"exit\n")}})


def prune_one():
    srv = server("prune1")
    try:
        c, _ = connect(srv)
        panes = session_panes(c, splits=2)
        check(len(panes) == 3, f"prune_one: setup has three panes ({panes})")
        vid = make_view(c, "Three", [["Local", p] for p in panes])
        _, views = connect(srv)
        cells = [x["id"] for x in find(views, vid)["cells"]]
        c.send({"ViewSetFocus": {"id": vid, "cell_id": cells[2]}})
        c.send({"ViewResizeCell": {"id": vid, "cell_id": cells[2], "dir": "Up", "amount": 5}})
        c.drain(0.5)
        exit_pane(c, panes[1])
        check(poll(lambda: panes[1] not in tree_panes(c, "main")),
              "prune_one: the middle pane exited")
        _, before = connect(srv)
        v = find(before, vid)
        check(v is not None and [x["pane_id"] for x in v["cells"]] == panes,
              f"prune_one: pre-state still lists the dead cell ({v and v['cells']})")
        check(v is not None and v["focused"] == 2 and v["custom_tree"] is not None,
              f"prune_one: pre-state focus on the third cell, custom tree set "
              f"({v and (v['focused'], v['layout'], v['custom_tree'])})")
        c.close()
        srv.restart()
        _, after = connect(srv)
        v = find(after, vid)
        check(v is not None and [x["id"] for x in v["cells"]] == [cells[0], cells[2]],
              f"prune_one: the other two cells came back ({v and v['cells']})")
        if v is not None:
            check(v["cells"][v["focused"]]["id"] == cells[2],
                  f"prune_one: focus is on the same cell (focused {v['focused']})")
            leaves = sorted(tree_leaves(v["custom_tree"]))
            check(leaves == sorted([cells[0], cells[2]]),
                  f"prune_one: the custom tree holds exactly the survivors ({leaves})")
        check("view restore: view %d kept 2 of 3 cells" % vid in srv.log(),
              "prune_one: server.log names the prune")
        no_panic(srv, "prune_one")
    finally:
        srv.kill()


def prune_all():
    srv = server("pruneall")
    try:
        c, _ = connect(srv)
        main = session_panes(c)
        doomed = session_panes(c, "doomed", splits=1)
        c.send({"Attach": {"session_name": "main"}})
        c.drain(0.3)
        control = make_view(c, "Control", [["Local", main[0]]])
        gone = make_view(c, "Gone", [["Local", p] for p in doomed])
        for p in doomed:
            exit_pane(c, p)
        check(poll(lambda: tree_panes(c, "doomed") == []), "prune_all: every pane of the View exited")
        _, before = connect(srv)
        check(find(before, gone) is not None and len(find(before, gone)["cells"]) == 2,
              "prune_all: pre-state lists the View with both dead cells")
        c.close()
        srv.restart()
        _, after = connect(srv)
        check(find(after, gone) is None, f"prune_all: the View is gone ({after})")
        check(find(after, control) is not None, "prune_all: the control View is intact")
        check(poll(lambda: gone not in saved_view_ids(srv) and control in saved_view_ids(srv)),
              f"prune_all: state.json agrees ({saved_view_ids(srv)})")
        no_panic(srv, "prune_all")
    finally:
        srv.kill()


def saved_empty():
    srv = server("empty")
    try:
        c, _ = connect(srv)
        main = session_panes(c)
        control = make_view(c, "Control", [["Local", main[0]]])
        empty = make_view(c, "Empty", [])
        _, before = connect(srv)
        check(find(before, empty) is not None, "saved_empty: pre-state lists the empty View")
        check(poll(lambda: empty in saved_view_ids(srv)), "saved_empty: and it is on disk")
        c.close()
        srv.restart()
        _, after = connect(srv)
        check(find(after, empty) is None, "saved_empty: the empty View is gone")
        check(find(after, control) is not None, "saved_empty: the control View is intact")
        no_panic(srv, "saved_empty")
    finally:
        srv.kill()


def dormant():
    srv = server("dormant", restore=False)
    try:
        c, _ = connect(srv)
        panes = session_panes(c, splits=2)
        vid = make_view(c, "Sleepy", [["Local", p] for p in panes])
        exit_pane(c, panes[2])
        check(poll(lambda: panes[2] not in tree_panes(c, "main")), "dormant: the third pane exited")
        _, before = connect(srv)
        check(len(find(before, vid)["cells"]) == 3, "dormant: pre-state lists all three cells")
        c.close()
        srv.restart()
        c, after = connect(srv)
        v = find(after, vid)
        check(v is not None and [x["pane_id"] for x in v["cells"]] == panes[:2],
              f"dormant: the dead cell is gone, the two dormant ones kept ({v and v['cells']})")
        check(v is not None and all(x.get("pending") == "Dormant" for x in v["cells"]),
              f"dormant: both are pending Dormant ({v and v['cells']})")
        c.send({"ResurrectSession": {"name": "main"}})
        lists = view_lists(c.drain(1.5))
        woke = [find(views, vid) for views in lists]
        check(any(w and all(x.get("pending") is None for x in w["cells"]) for w in woke),
              f"dormant: a ViewList after the resurrect clears the marker ({woke})")
        c.send({"SubscribePane": {"pane_id": panes[0], "cols": 40, "rows": 10, "size_demand": True}})
        msgs = c.drain(1.5)
        got = [name_of(m) for m in msgs]
        exited = [m for m in msgs if name_of(m) == "Event" and "PaneExited" in json.dumps(m)]
        check("PaneContent" in got and not exited,
              f"dormant: SubscribePane answers PaneContent ({sorted(set(got))}, exited {exited})")
        no_panic(srv, "dormant")
    finally:
        srv.kill()


def tree_state_id(srv):
    c, _ = connect(srv)
    c.send("ListSessionTree")
    ids = [m["SessionTree"].get("state_id") for m in c.drain(0.8) if name_of(m) == "SessionTree"]
    c.close()
    return ids[0] if ids else None


def state_id():
    srv = server("stateid")
    try:
        first = tree_state_id(srv)
        check(isinstance(first, str) and len(first) == 32 and all(ch in "0123456789abcdef" for ch in first),
              f"state_id: 32 hex characters ({first!r})")
        check(poll(lambda: (state_json(srv) or {}).get("state", {}).get("state_id") == first),
              "state_id: on disk before any structural change")
        srv.restart()
        check(tree_state_id(srv) == first, "state_id: the same after a restart")
        srv.stop()
        os.remove(f"{srv.rundir}/data/remux/state.json")
        srv.start_again()
        fresh = tree_state_id(srv)
        check(fresh not in (None, first), f"state_id: new after state.json is deleted ({fresh!r})")
        no_panic(srv, "state_id")
    finally:
        srv.kill()
    srv = Server(f"{RUNDIR}/stateid-off").start(config="[general]\nsave_sessions = false\n")
    try:
        first = tree_state_id(srv)
        srv.restart()
        again = tree_state_id(srv)
        check(first is not None and again not in (None, first),
              f"state_id: new on every start with save_sessions = false ({first!r}, {again!r})")
    finally:
        srv.kill()


def mtime(srv):
    try:
        return os.stat(f"{srv.rundir}/data/remux/state.json").st_mtime_ns
    except OSError:
        return None


def quiet():
    srv = server("quiet")
    try:
        a, _ = connect(srv)
        b, _ = connect(srv)
        panes = session_panes(a)
        vid = make_view(a, "Q", [["Local", p] for p in panes])
        _, views = connect(srv)
        cells = [x["id"] for x in find(views, vid)["cells"]]
        time.sleep(1.0)
        b.drain(0.3)
        before = mtime(srv)
        for msg in ({"ViewDelete": {"id": vid + 9}},
                    {"ViewRename": {"id": vid + 9, "name": "x"}},
                    {"ViewAddCells": {"id": vid + 9, "cells": [["Local", panes[0]]]}},
                    {"ViewAddCells": {"id": vid, "cells": []}},
                    {"ViewRemoveCell": {"id": vid, "cell_id": 999}},
                    {"ViewSetFocus": {"id": vid, "cell_id": cells[0]}},
                    {"ViewSetFocus": {"id": vid + 9, "cell_id": cells[0]}},
                    {"ViewCycleLayout": {"id": vid + 9}},
                    {"ViewSetMaster": {"id": vid + 9}},
                    {"ViewResizeCell": {"id": vid + 9, "cell_id": cells[0], "dir": "Left", "amount": 5}},
                    {"ViewMoveCell": {"id": vid + 9, "cell_id": cells[0], "dir": "Left"}}):
            a.send(msg)
            got = view_lists(b.drain(0.4))
            check(got == [], f"quiet: {next(iter(msg))} that changes nothing broadcasts nothing ({len(got)})")
        time.sleep(1.0)
        check(mtime(srv) == before, "quiet: and state.json was not written")
        a.send({"ViewSetFocus": {"id": vid, "cell_id": cells[1]}})
        check(len(view_lists(b.drain(0.6))) == 1, "quiet: a real focus change still broadcasts")
        no_panic(srv, "quiet")
    finally:
        srv.kill()


def burst_saved():
    srv = server("burst")
    try:
        a, _ = connect(srv)
        b, _ = connect(srv)
        panes = session_panes(a, splits=1)
        vid = make_view(a, "B", [["Local", p] for p in panes])
        _, views = connect(srv)
        cell = find(views, vid)["cells"][0]["id"]
        b.drain(0.3)
        for _ in range(8):
            a.send({"ViewResizeCell": {"id": vid, "cell_id": cell, "dir": "Right", "amount": 2}})
            time.sleep(0.05)
        got = view_lists(b.drain(0.6))
        check(len(got) == 8, f"burst_saved: every step broadcasts ({len(got)})")
        want = find(got[-1], vid)["custom_tree"] if got else None

        def saved_tree():
            st = state_json(srv) or {}
            v = next((v for v in st.get("state", {}).get("views", []) if v["id"] == vid), None)
            return v and v["custom_tree"]
        check(want is not None and poll(lambda: saved_tree() == want, 1.5),
              "burst_saved: the last step is on disk within a second or so")
        no_panic(srv, "burst_saved")
    finally:
        srv.kill()


def bad_file_kept():
    srv = server("badfile")
    try:
        srv.stop()
        path = f"{srv.rundir}/data/remux/state.json"
        os.makedirs(os.path.dirname(path), exist_ok=True)
        garbage = b'{"state": {"sessions": [not json'
        with open(path, "wb") as f:
            f.write(garbage)
        srv.start_again()
        check(tree_state_id(srv) is not None, "bad_file_kept: the server started with a state_id")
        check("failed to load persisted state" in srv.log(), "bad_file_kept: and logged the failed load")
        time.sleep(1.0)
        with open(path, "rb") as f:
            check(f.read() == garbage, "bad_file_kept: the unparseable file is untouched")
        no_panic(srv, "bad_file_kept")
    finally:
        srv.kill()


class VerdictRig:
    """One restarted server holding View `mixed` (one Local cell, four Remote
    cells on `mini` panes 7, 8, 9, 10) and View `remote` (two Remote cells)."""

    def __init__(self):
        self.srv = server("verdict", restore=False)
        c, _ = connect(self.srv)
        local = session_panes(c, splits=0)
        mini = lambda p: [{"Remote": "mini"}, p]  # noqa: E731
        self.mixed = make_view(c, "Mixed", [["Local", local[0]]] + [mini(p) for p in (7, 8, 9, 10)])
        self.remote = make_view(c, "Remote", [mini(11), mini(12)])
        c.close()
        self.srv.restart()
        self.a, self.views = connect(self.srv)
        self.b, _ = connect(self.srv)
        v = find(self.views, self.mixed)
        self.local_cell = v["cells"][0]["id"]
        self.r = [x["id"] for x in v["cells"][1:]]
        self.rr = [x["id"] for x in find(self.views, self.remote)["cells"]]

    def verdict(self, vid, live=(), dormant=(), gone=()):
        """Send one verdict from A; return the ViewLists B received for it."""
        self.b.drain(0.2)
        self.a.send({"ViewCellsVerified": {"id": vid, "live": list(live),
                                           "dormant": list(dormant), "gone": list(gone)}})
        self.a.drain(0.4)
        return view_lists(self.b.drain(0.6))

    def close(self):
        self.a.close()
        self.b.close()
        self.srv.kill()


RIG = None


def rig():
    global RIG
    if RIG is None:
        RIG = VerdictRig()
    return RIG


def cell_pending(views, vid):
    v = find(views, vid)
    return None if v is None else {x["id"]: x.get("pending") for x in v["cells"]}


def saved_cells(srv, vid):
    st = state_json(srv) or {}
    for v in st.get("state", {}).get("views", []):
        if v["id"] == vid:
            return [x["id"] for x in v["cells"]]
    return None


def verdict_pending():
    g = rig()
    got = cell_pending(g.views, g.mixed)
    check(got == {g.local_cell: "Dormant", **{r: "Unverified" for r in g.r}},
          f"verdict_pending: Remote cells Unverified, the Local one Dormant ({got})")
    got = cell_pending(g.views, g.remote)
    check(got == {r: "Unverified" for r in g.rr}, f"verdict_pending: and in the all-remote View ({got})")


def verdict_apply():
    g = rig()
    lists = g.verdict(g.mixed, live=[g.r[0]])
    check(len(lists) == 1 and cell_pending(lists[0], g.mixed).get(g.r[0], "x") is None,
          f"verdict_apply: live clears the marker, one ViewList ({len(lists)})")
    lists = g.verdict(g.mixed, dormant=[g.r[1]])
    check(len(lists) == 1 and cell_pending(lists[0], g.mixed).get(g.r[1]) == "Dormant",
          f"verdict_apply: dormant sets Dormant, one ViewList ({len(lists)})")
    lists = g.verdict(g.mixed, gone=[g.r[2]])
    check(len(lists) == 1 and g.r[2] not in cell_pending(lists[0], g.mixed),
          f"verdict_apply: gone removes the cell, one ViewList ({len(lists)})")
    check(poll(lambda: g.r[2] not in (saved_cells(g.srv, g.mixed) or [g.r[2]])),
          f"verdict_apply: state.json no longer holds it ({saved_cells(g.srv, g.mixed)})")
    check("view restore: verdict on view %d: 0 live, 0 dormant, 1 gone" % g.mixed in g.srv.log(),
          "verdict_apply: server.log names the applied verdict")


def verdict_noop():
    g = rig()
    for label, kw in (("a repeat", {"live": [g.r[0]]}),
                      ("the Local cell", {"live": [g.local_cell], "dormant": [g.local_cell],
                                          "gone": [g.local_cell]}),
                      ("a resolved cell", {"gone": [g.r[0]], "dormant": [g.r[0]]}),
                      ("an unknown cell", {"live": [999], "gone": [998]})):
        lists = g.verdict(g.mixed, **kw)
        check(lists == [], f"verdict_noop: {label} broadcasts nothing ({len(lists)} ViewList)")
    lists = g.verdict(g.mixed + 999, gone=[g.r[3]])
    check(lists == [], f"verdict_noop: an unknown View broadcasts nothing ({len(lists)})")
    _, views = connect(g.srv)
    got = cell_pending(views, g.mixed)
    check(got == {g.local_cell: "Dormant", g.r[0]: None, g.r[1]: "Dormant", g.r[3]: "Unverified"},
          f"verdict_noop: the View is as verdict_apply left it ({got})")


def verdict_late():
    g = rig()
    lists = g.verdict(g.mixed, dormant=[g.r[1]])
    check(lists == [], "verdict_late: a repeat Dormant broadcasts nothing")
    lists = g.verdict(g.mixed, gone=[g.r[1]])
    check(len(lists) == 1 and g.r[1] not in cell_pending(lists[0], g.mixed),
          "verdict_late: a later gone for a Dormant remote cell applies")


def verdict_last():
    g = rig()
    lists = g.verdict(g.remote, gone=g.rr)
    check(len(lists) == 1 and find(lists[0], g.remote) is None,
          f"verdict_last: the emptied View is deleted ({lists and lists[0]})")
    check(poll(lambda: g.remote not in saved_view_ids(g.srv)),
          f"verdict_last: and gone from state.json ({saved_view_ids(g.srv)})")
    check(find(lists[0] if lists else [], g.mixed) is not None, "verdict_last: the other View stays")
    no_panic(g.srv, "verdict")


CASES = {
    "survive": survive,
    "saved_on_change": saved_on_change,
    "ids_not_reused": ids_not_reused,
    "prune_one": prune_one,
    "prune_all": prune_all,
    "saved_empty": saved_empty,
    "dormant": dormant,
    "state_id": state_id,
    "quiet": quiet,
    "burst_saved": burst_saved,
    "bad_file_kept": bad_file_kept,
    "verdict_pending": verdict_pending,
    "verdict_apply": verdict_apply,
    "verdict_noop": verdict_noop,
    "verdict_late": verdict_late,
    "verdict_last": verdict_last,
}


def main():
    chosen = sys.argv[1:] or list(CASES)
    try:
        for name in chosen:
            print(f"--- {name}")
            CASES[name]()
    finally:
        if RIG is not None:
            RIG.close()
    if failures:
        print(f"\n{len(failures)} FAILED")
        for f in failures:
            print(f"  {f}")
        sys.exit(1)
    print("\nALL PASS")


if __name__ == "__main__":
    main()
