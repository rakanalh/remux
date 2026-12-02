#!/usr/bin/env python3
"""Frame-level harness for `ViewSetSplitRatio`, the message a View border drag
sends.

Two connections, A and B, on one throwaway server. A sends; B is the other
terminal and reads only the `ViewList`s it is pushed.

  auto_ejects  on an automatic Columns View the first accepted set makes the
               tree custom: B reads `custom_tree` holding the ratio
  set          a second set changes that split, and B sees it
  noop         the current ratio again: B gets no `ViewList` before the
               sentinel's (a rename to the same name, which always broadcasts)
  refused      wrong direction, a path onto a leaf, a path past the tree, an
               unknown id, NaN: nothing before the sentinel, tree unchanged,
               server alive, a debug line per refusal in server.log
  stale        the right path and direction with other cells on its sides:
               refused the same way; the same cells in another order are not
  clamp        0.0 and 1.0 are stored as the ratio bounds
  middle       a Columns View of three cells, the inner split's path: accepted,
               and the root split's ratio is unchanged
  persist      a clean stop and start on the same dirs keeps the set ratio

Run:  python3 tests/frame/view_set_split_ratio.py [case ...]
"""
import math
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import Client, Server, name_of  # noqa: E402
from rundirs import run_dir  # noqa: E402

RUNDIR = run_dir("rmx-vsplit")
CASES = ["auto_ejects", "set", "noop", "refused", "clamp", "middle", "stale", "persist"]
MIN_RATIO, MAX_RATIO = 0.1, 0.9


def view_lists(msgs):
    return [m["ViewList"]["views"] for m in msgs if name_of(m) == "ViewList"]


def view_in(views, vid):
    return next(v for v in views if v["id"] == vid)


def node_at(tree, path):
    node = tree
    for second in path:
        if "Split" not in node:
            return None
        node = node["Split"]["second" if second else "first"]
    return node


def ratio_at(tree, path):
    node = node_at(tree, path)
    assert node and "Split" in node, f"no split at {path}: {node}"
    return node["Split"]["ratio"]


def cells_under(node):
    if "Stack" in node:
        return list(node["Stack"]["panes"])
    split = node["Split"]
    return cells_under(split["first"]) + cells_under(split["second"])


def columns_tree(ids):
    """The tree an automatic Columns View is laid out from: each split holds
    one cell first and the rest second."""
    if len(ids) == 1:
        return {"Stack": {"panes": [ids[0]]}}
    return {"Split": {"direction": "Vertical", "first": {"Stack": {"panes": [ids[0]]}},
                      "second": columns_tree(ids[1:])}}


def sides(view, path):
    """The cells under each child of the split at `path`, as a client that read
    `view` sends them."""
    tree = view["custom_tree"] or columns_tree([c["id"] for c in view["cells"]])
    node = node_at(tree, path)
    if not node or "Split" not in node:
        return [], []
    return cells_under(node["Split"]["first"]), cells_under(node["Split"]["second"])


def set_ratio(r, vid, path, direction, ratio, cells=None):
    """`cells` defaults to the View's current sides, read before the send."""
    if cells is None:
        name = r.names.get(vid)
        cells = sides(r.current(vid, name), path) if name else ([], [])
    r.a.send({"ViewSetSplitRatio": {
        "id": vid, "path": path, "direction": direction,
        "first_cells": cells[0], "second_cells": cells[1], "ratio": ratio,
    }})


def after_sentinel(a, b, vid, name):
    """Every `ViewList` B received up to and including the sentinel's. A's
    messages are handled in order, so anything the server broadcast for an
    earlier message from A reaches B before the sentinel's own."""
    a.send({"ViewRename": {"id": vid, "name": name}})
    a.drain(0.5)
    lists = view_lists(b.drain(1.0))
    assert lists, "the sentinel rename was not broadcast"
    return lists


class Rig:
    def __init__(self):
        self.srv = Server(RUNDIR).start()
        self.a = Client(self.srv.sock)
        self.b = Client(self.srv.sock)
        self.a.hello()
        self.b.hello()
        a = self.a
        a.send({"CreateSession": {"name": "main", "folder": None}})
        a.send({"Attach": {"session_name": "main"}})
        a.send({"Resize": {"cols": 120, "rows": 30}})
        for _ in range(2):
            a.send({"Command": "PaneSplitVertical"})
        a.drain(0.8)
        a.send("ListSessionTree")
        tree = next(m["SessionTree"] for m in a.drain(1.0) if name_of(m) == "SessionTree")
        self.panes = [p["id"] for p in tree["unfiled"][0]["tabs"][0]["panes"]]
        assert len(self.panes) == 3, f"expected three panes: {tree}"
        self.two = self.view("V2", self.panes[:2])
        self.three = self.view("V3", self.panes)
        self.names = {self.two: "V2", self.three: "V3"}
        self.b.drain(0.8)

    def view(self, name, panes):
        a = self.a
        a.send({"ViewCreate": {"name": name}})
        vid = next(m["ViewCreated"]["id"] for m in a.drain(0.8) if name_of(m) == "ViewCreated")
        a.send({"ViewAddCells": {"id": vid, "cells": [["Local", p] for p in panes]}})
        a.send({"ViewSetLayout": {"id": vid, "name": "columns"}})
        a.drain(0.8)
        return vid

    def current(self, vid, name):
        return view_in(after_sentinel(self.a, self.b, vid, name)[-1], vid)

    def close(self):
        self.a.close()
        self.b.close()
        log = self.srv.log()
        self.srv.kill()
        return log


def case_auto_ejects(r):
    before = r.current(r.two, "V2")
    assert before["custom_tree"] is None, before
    set_ratio(r, r.two, [], "Vertical", 0.3)
    lists = view_lists(r.b.drain(1.0))
    assert lists, "B received no ViewList after an accepted set"
    view = view_in(lists[-1], r.two)
    assert view["custom_tree"] is not None, view
    assert math.isclose(ratio_at(view["custom_tree"], []), 0.3, abs_tol=1e-6), view
    return "the first set on an automatic View makes it custom, with the ratio"


def case_set(r):
    set_ratio(r, r.two, [], "Vertical", 0.65)
    lists = view_lists(r.b.drain(1.0))
    assert lists, "B received no ViewList"
    tree = view_in(lists[-1], r.two)["custom_tree"]
    assert math.isclose(ratio_at(tree, []), 0.65, abs_tol=1e-6), tree
    return "A's set reaches B as a ViewList with the new ratio"


def case_noop(r):
    tree = r.current(r.two, "V2")["custom_tree"]
    ratio = ratio_at(tree, [])
    set_ratio(r, r.two, [], "Vertical", ratio)
    lists = after_sentinel(r.a, r.b, r.two, "V2")
    assert len(lists) == 1, f"a no-op set was broadcast: {len(lists) - 1} extra ViewList(s)"
    assert view_in(lists[0], r.two)["custom_tree"] == tree
    return f"the current ratio ({ratio}) again broadcasts nothing"


def case_refused(r):
    tree = r.current(r.two, "V2")["custom_tree"]
    attempts = [
        (r.two, [], "Horizontal", 0.4),
        (r.two, [False], "Vertical", 0.4),
        (r.two, [True, True], "Vertical", 0.4),
        (r.two + 100, [], "Vertical", 0.4),
    ]
    for vid, path, direction, ratio in attempts:
        set_ratio(r, vid, path, direction, ratio)
    # JSON has no NaN; Python writes the bare token, which serde_json refuses
    # as a frame. The server must survive that too, on another connection.
    nan = Client(r.srv.sock)
    nan.hello()
    nan.send({"ViewSetSplitRatio": {"id": r.two, "path": [], "direction": "Vertical",
                                    "first_cells": [], "second_cells": [],
                                    "ratio": float("nan")}})
    nan.close()
    lists = after_sentinel(r.a, r.b, r.two, "V2")
    assert len(lists) == 1, f"a refused set was broadcast: {len(lists) - 1} extra ViewList(s)"
    assert view_in(lists[0], r.two)["custom_tree"] == tree
    log = r.srv.log()
    for vid, path, direction, ratio in attempts:
        rust_path = "[" + ", ".join("true" if p else "false" for p in path) + "]"
        line = f"view {vid}: split ratio {ratio} at {rust_path} ({direction}) not applied"
        assert line in log, f"server.log lacks {line!r}"
    return "wrong direction, leaf path, long path, unknown id, NaN: no broadcast, logged"


def case_stale(r):
    """A ratio read off a tree another terminal has since changed: the path and
    direction still name a split, but not the one with these cells."""
    view = r.current(r.three, "V3")
    tree = view["custom_tree"]
    first, second = sides(view, [])
    stale = [
        (second, first),
        (first, second[:1]),
        (first + [second[0]], second[1:]),
    ]
    for cells in stale:
        set_ratio(r, r.three, [], "Vertical", 0.45, cells=cells)
    lists = after_sentinel(r.a, r.b, r.three, "V3")
    assert len(lists) == 1, f"a stale set was broadcast: {len(lists) - 1} extra ViewList(s)"
    assert view_in(lists[0], r.three)["custom_tree"] == tree
    line = f"view {r.three}: split ratio 0.45 at [] (Vertical) not applied"
    assert r.srv.log().count(line) >= len(stale), f"server.log lacks {line!r} x{len(stale)}"
    set_ratio(r, r.three, [], "Vertical", 0.45, cells=(first, list(reversed(second))))
    lists = view_lists(r.b.drain(1.0))
    assert lists, "the same cells in another order were refused"
    return "swapped, missing and moved cells are refused; their order does not matter"


def case_clamp(r):
    for asked, stored in ((0.0, MIN_RATIO), (1.0, MAX_RATIO)):
        set_ratio(r, r.two, [], "Vertical", asked)
        lists = view_lists(r.b.drain(1.0))
        assert lists, f"{asked}: no ViewList"
        got = ratio_at(view_in(lists[-1], r.two)["custom_tree"], [])
        assert math.isclose(got, stored, abs_tol=1e-6), f"{asked} stored as {got}"
    return "0.0 and 1.0 are stored as the bounds"


def case_middle(r):
    view = r.current(r.three, "V3")
    assert view["custom_tree"] is None, view
    set_ratio(r, r.three, [True], "Vertical", 0.7)
    lists = view_lists(r.b.drain(1.0))
    assert lists, "B received no ViewList"
    tree = view_in(lists[-1], r.three)["custom_tree"]
    assert math.isclose(ratio_at(tree, [True]), 0.7, abs_tol=1e-6), tree
    auto_root = ratio_at(tree, [])
    assert math.isclose(auto_root, 1 / 3, abs_tol=1e-3), \
        f"the root split moved: {auto_root}"
    return "the inner split of three columns is set and the root keeps 1/3"


def case_persist(r):
    set_ratio(r, r.two, [], "Vertical", 0.42)
    r.a.drain(0.3)
    r.a.close()
    r.b.close()
    r.srv.restart()
    r.a = Client(r.srv.sock)
    r.b = Client(r.srv.sock)
    r.a.hello()
    r.b.hello()
    r.b.drain(0.5)
    tree = r.current(r.two, "V2")["custom_tree"]
    assert tree is not None and math.isclose(ratio_at(tree, []), 0.42, abs_tol=1e-6), tree
    return "the set ratio survives a restart"


def main():
    wanted = sys.argv[1:] or CASES
    unknown = [c for c in wanted if c not in CASES]
    if unknown:
        raise SystemExit(f"unknown case(s) {unknown}; cases: {CASES}")
    r = Rig()
    passed = []
    try:
        for name in CASES:
            if name in wanted:
                passed.append((name, globals()[f"case_{name}"](r)))
    finally:
        log = r.close()
    assert "panicked at" not in log, f"server log contains a panic:\n{log[-2000:]}"
    print("PASS view_set_split_ratio")
    for name, what in passed:
        print(f"  ok {name}: {what}")
    print("  ok no panic in server.log")


if __name__ == "__main__":
    main()
