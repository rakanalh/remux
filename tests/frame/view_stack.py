#!/usr/bin/env python3
"""Frame-level harness for stacks inside a View: `ViewStackCell`,
`ViewUnstackCell`, and the rule that a View's focused cell is the shown member
of its stack.

Two connections, A and B, on one throwaway server. A sends; B is the other
terminal and reads only the `ViewList`s it is pushed. "Nothing was broadcast"
is bounded by a sentinel, a rename to the same name, which always broadcasts.
Every case starts from a View of its own, four cells in columns.

  stack        B sees the two cells in one stack, the mover shown and focused
  unstack      B sees the cell in its own slot on the side asked for
  focus_shows  `ViewSetFocus` on the hidden member shows it
  remove_shown removing the shown member focuses and shows its mate
  move         a move along the stack, then out of it; in Monocle the layout
               stays `monocle`
  refused      an unknown View, cell or target, the same cell, one stack
               already, no stack, a cell that is not focused: nothing
               broadcast, nothing saved, one log line each
  stale        a stack request for the cell that WAS focused, after another
               terminal moved focus, is refused
  drops        ViewSetLayout, ViewCycleLayout and ViewSetMaster drop the stacks
  persist      a stop and start on the same dirs: same stack, same shown cell
  heal         a state.json edited to hide the focused cell: shown after a start

Run:  python3 tests/frame/view_stack.py [case ...]
"""
import json
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import Client, Server, name_of  # noqa: E402
from rundirs import run_dir  # noqa: E402

RUNDIR = run_dir("rmx-vstk")


def view_lists(msgs):
    return [m["ViewList"]["views"] for m in msgs if name_of(m) == "ViewList"]


def stacks(node):
    """Every slot of the tree, left to right, as `(cells, shown cell)`."""
    if "Stack" in node:
        s = node["Stack"]
        return [(s["panes"], s["panes"][s["active"]])]
    return stacks(node["Split"]["first"]) + stacks(node["Split"]["second"])


def split_around(node, cell):
    """The split that has `cell` alone as a child: `(direction, is first)`."""
    if "Stack" in node:
        return None
    split = node["Split"]
    for key in ("first", "second"):
        child = split[key]
        if "Stack" in child and child["Stack"]["panes"] == [cell]:
            return split["direction"], key == "first"
    return split_around(split["first"], cell) or split_around(split["second"], cell)


class Rig:
    def __init__(self):
        self.srv = Server(RUNDIR).start()
        self.connect()
        a = self.a
        a.send({"CreateSession": {"name": "main", "folder": None}})
        a.send({"Attach": {"session_name": "main"}})
        a.send({"Resize": {"cols": 120, "rows": 30}})
        for _ in range(3):
            a.send({"Command": "PaneSplitVertical"})
        self.panes = self.pane_ids()
        assert len(self.panes) == 4, f"expected four panes: {self.panes}"
        self.n = 0

    def connect(self):
        self.a = Client(self.srv.sock)
        self.b = Client(self.srv.sock)
        self.a.hello()
        self.b.hello()

    def await_a(self, kind):
        while True:
            m = self.a.recv()
            if name_of(m) == kind:
                return m[kind]

    def pane_ids(self):
        self.a.send("ListSessionTree")
        tree = self.await_a("SessionTree")
        return [p["id"] for p in tree["unfiled"][0]["tabs"][0]["panes"]]

    def new_view(self, layout="columns"):
        """A fresh View: `(view id, its four cell ids)`."""
        self.n += 1
        self.name = f"V{self.n}"
        self.a.send({"ViewCreate": {"name": self.name}})
        self.vid = self.await_a("ViewCreated")["id"]
        self.send("ViewAddCells", cells=[["Local", p] for p in self.panes])
        self.send("ViewSetLayout", name=layout)
        self.cells = [c["id"] for c in self.lists()[-1]["cells"]]
        return self.cells

    def stack(self, cell, target):
        """Stack `cell` onto `target` as a client does: the server acts only on
        the focused cell."""
        self.send("ViewSetFocus", cell_id=cell)
        self.send("ViewStackCell", cell_id=cell, target=target)

    def send(self, message, **fields):
        self.a.send({message: {"id": self.vid, **fields}})

    def lists(self):
        """This View in every `ViewList` B got, up to and including the
        sentinel's. A's messages are handled in order, so what an earlier one
        broadcast reaches B before the sentinel's own."""
        sentinel = f"{self.name}."
        self.a.send({"ViewRename": {"id": self.vid, "name": sentinel}})
        out = []
        while not out or out[-1]["name"] != sentinel:
            m = self.b.recv()
            if name_of(m) == "ViewList":
                found = [v for v in m["ViewList"]["views"] if v["id"] == self.vid]
                out += found
        self.name = sentinel
        return out

    def after(self, what):
        """The View after the messages sent since the last read, which must have
        broadcast something besides the sentinel."""
        got = self.lists()
        assert len(got) > 1, f"{what}: nothing was broadcast"
        return got[-2]

    def stacked(self):
        """Cell 2 stacked onto cell 3."""
        c = self.new_view()
        self.stack(c[1], c[2])
        self.after("stack")
        return c

    def close(self):
        self.a.close()
        self.b.close()
        log = self.srv.log()
        self.srv.kill()
        return log


def focused(view):
    return view["cells"][view["focused"]]["id"]


def expect(view, slots, focus):
    got = stacks(view["custom_tree"])
    assert got == slots, f"slots {got}, wanted {slots}"
    assert focused(view) == focus, f"focused {focused(view)}, wanted {focus}"


def case_stack(r):
    c = r.new_view()
    r.send("ViewSetFocus", cell_id=c[1])
    r.send("ViewToggleZoom", mode="fullscreen")
    assert r.after("zoom")["zoomed"]
    r.send("ViewStackCell", cell_id=c[1], target=c[2])
    view = r.after("stack")
    expect(view, [([c[0]], c[0]), ([c[2], c[1]], c[1]), ([c[3]], c[3])], c[1])
    assert not view["zoomed"], "the zoom was kept"
    return "two cells in one stack, the mover shown and focused, the zoom released"


def case_unstack(r):
    for direction, want in (("Left", ("Vertical", True)), ("Right", ("Vertical", False)),
                            ("Up", ("Horizontal", True)), ("Down", ("Horizontal", False))):
        c = r.stacked()
        r.send("ViewUnstackCell", cell_id=c[1], dir=direction)
        view = r.after(f"unstack {direction}")
        got = split_around(view["custom_tree"], c[1])
        assert got == want, f"{direction}: {got}, wanted {want}"
        assert len(stacks(view["custom_tree"])) == 4 and focused(view) == c[1], view
    return "the cell has its own slot on each of the four sides"


def case_focus_shows(r):
    c = r.stacked()
    r.send("ViewSetFocus", cell_id=c[2])
    expect(r.after("focus"), [([c[0]], c[0]), ([c[2], c[1]], c[2]), ([c[3]], c[3])], c[2])
    return "focusing the hidden member shows it"


def case_remove_shown(r):
    c = r.stacked()
    r.send("ViewRemoveCell", cell_id=c[1])
    expect(r.after("remove"), [([c[0]], c[0]), ([c[2]], c[2]), ([c[3]], c[3])], c[2])
    # The last cell of the View stacked onto the first: the index rule would
    # focus its neighbour in the list instead of its mate.
    c = r.new_view()
    r.stack(c[3], c[0])
    r.after("stack")
    r.send("ViewRemoveCell", cell_id=c[3])
    expect(r.after("remove last"), [([c[0]], c[0]), ([c[1]], c[1]), ([c[2]], c[2])], c[0])
    return "the stack mate is focused and shown"


def case_move(r):
    c = r.stacked()
    r.send("ViewMoveCell", cell_id=c[1], dir="Left")
    expect(r.after("move along"), [([c[0]], c[0]), ([c[1], c[2]], c[1]), ([c[3]], c[3])], c[1])
    r.send("ViewMoveCell", cell_id=c[1], dir="Left")
    expect(r.after("move out"), [([i], i) for i in c], c[1])

    c = r.new_view("monocle")
    r.send("ViewMoveCell", cell_id=c[0], dir="Right")
    view = r.after("monocle move")
    assert [x["id"] for x in view["cells"]] == [c[1], c[0], c[2], c[3]], view["cells"]
    assert "Monocle" in view["layout"] and view["custom_tree"] is None, view
    assert focused(view) == c[0]
    return "along the stack, then out of it; a Monocle View stays automatic"


def state_file():
    path = f"{RUNDIR}/data/remux/state.json"
    try:
        st = os.stat(path)
        with open(path, "rb") as f:
            return st.st_mtime_ns, f.read()
    except FileNotFoundError:
        return None


def settled_state(quiet=1.2, timeout=10.0):
    """`state.json` once no save has touched it for `quiet` seconds. Focus and
    resize saves are coalesced over a short burst, so one may still be due."""
    end = time.time() + timeout
    last, since = state_file(), time.time()
    while time.time() < end:
        time.sleep(0.1)
        now = state_file()
        if now != last:
            last, since = now, time.time()
        elif time.time() - since >= quiet:
            return now
    raise AssertionError("state.json never settled")


def barrier(r):
    """Every message A sent before this has been handled: the server answers
    A's messages in order. A Ping changes and saves nothing."""
    r.a.send({"Ping": {"nonce": 77}})
    while r.await_a("Pong")["nonce"] != 77:
        pass


def unsaved(r, before, what, window=1.5):
    """Nothing wrote `state.json` within `window` seconds of the barrier, which
    is longer than the server's save coalescing."""
    end = time.time() + window
    while time.time() < end:
        assert state_file() == before, f"{what}: state.json was written"
        time.sleep(0.05)


def case_refused(r):
    other = r.stacked()
    tree = r.lists()[-1]["custom_tree"]
    attempts = [
        ("ViewStackCell", dict(cell_id=other[1], target=other[2]), "already in one stack"),
        ("ViewStackCell", dict(cell_id=other[1], target=other[1]), "itself"),
        ("ViewStackCell", dict(cell_id=999, target=other[1]), "no such cell"),
        ("ViewStackCell", dict(cell_id=other[1], target=999), "no such cell"),
        ("ViewStackCell", dict(cell_id=other[3], target=other[0]), "not the focused cell"),
        ("ViewUnstackCell", dict(cell_id=other[2], dir="Left"), "not the focused cell"),
        ("ViewUnstackCell", dict(cell_id=999, dir="Left"), "no such cell"),
    ]
    before = settled_state()
    start = len(r.srv.log())
    for message, fields, _ in attempts:
        r.send(message, **fields)
    unknown = r.vid + 100
    r.a.send({"ViewStackCell": {"id": unknown, "cell_id": other[0], "target": other[1]}})
    r.a.send({"ViewUnstackCell": {"id": unknown, "cell_id": other[0], "dir": "Left"}})
    barrier(r)
    unsaved(r, before, "a refusal")
    got = r.lists()
    assert len(got) == 1, f"a refusal was broadcast: {len(got) - 1} extra ViewList(s)"
    assert got[0]["custom_tree"] == tree, got[0]
    lines = [l for l in r.srv.log()[start:].split("\n") if "refused:" in l]
    wanted = [(m, why) for m, _, why in attempts]
    wanted += [("ViewStackCell", "no such view"), ("ViewUnstackCell", "no such view")]
    assert len(lines) == len(wanted), lines
    for line, (message, why) in zip(lines, wanted):
        assert message in line and why in line, f"{line!r} does not say {message}: {why}"

    c = r.new_view()
    before = settled_state()
    start = len(r.srv.log())
    r.send("ViewUnstackCell", cell_id=c[0], dir="Left")
    barrier(r)
    unsaved(r, before, "an unstack of a cell in no stack")
    got = r.lists()
    assert len(got) == 1 and got[0]["custom_tree"] is None, got
    lines = [l for l in r.srv.log()[start:].split("\n") if "refused:" in l]
    assert len(lines) == 1 and "not in a stack" in lines[0], lines
    return (f"{len(wanted) + 1} refusals: no broadcast, nothing saved, one log line each, "
            "the View unchanged")


def case_stale(r):
    c = r.new_view()
    r.send("ViewSetFocus", cell_id=c[1])
    r.after("focus")
    # Terminal A asked to stack cell 2, the one focused when it pressed the key;
    # terminal B moved focus before that request arrived.
    r.send("ViewSetFocus", cell_id=c[3])
    focus = r.after("the other terminal's focus")
    start = len(r.srv.log())
    for message, fields in (("ViewStackCell", dict(cell_id=c[1], target=c[2])),
                            ("ViewUnstackCell", dict(cell_id=c[1], dir="Left"))):
        r.send(message, **fields)
    got = r.lists()
    assert len(got) == 1, f"a stale request was broadcast: {len(got) - 1} extra ViewList(s)"
    assert got[0]["custom_tree"] == focus["custom_tree"] and focused(got[0]) == c[3], got[0]
    lines = [l for l in r.srv.log()[start:].split("\n") if "refused:" in l]
    assert len(lines) == 2 and all("not the focused cell" in l for l in lines), lines
    return "a request for a cell that is no longer focused changes nothing"


def case_drops(r):
    for message, fields in (("ViewSetLayout", {"name": "rows"}), ("ViewCycleLayout", {}),
                            ("ViewSetMaster", {})):
        r.stacked()
        r.send(message, **fields)
        view = r.after(message)
        assert view["custom_tree"] is None, f"{message} kept {view['custom_tree']}"
    return "every switch to an automatic layout drops the stacks"


def reload(r):
    r.connect()
    r.a.send({"Attach": {"session_name": "main"}})
    return r.lists()[-1]


def case_persist(r):
    c = r.stacked()
    r.send("ViewSetFocus", cell_id=c[2])
    r.after("focus")
    r.a.close()
    r.b.close()
    r.srv.restart()
    view = reload(r)
    expect(view, [([c[0]], c[0]), ([c[2], c[1]], c[2]), ([c[3]], c[3])], c[2])
    return "the stack and its shown cell survive a restart"


def edit_stack(node, cell):
    """Make the stack that holds `cell` show its other member."""
    if "Stack" in node:
        s = node["Stack"]
        if cell in s["panes"]:
            s["active"] = 1 - s["panes"].index(cell)
            return 1
        return 0
    return sum(edit_stack(node["Split"][k], cell) for k in ("first", "second"))


def case_heal(r):
    c = r.stacked()
    r.a.close()
    r.b.close()
    r.srv.stop()
    path = f"{RUNDIR}/data/remux/state.json"
    with open(path) as f:
        state = json.load(f)

    def views(node):
        if isinstance(node, dict):
            if "views" in node and isinstance(node["views"], list):
                yield from node["views"]
            for v in node.values():
                yield from views(v)
    saved = [v for v in views(state) if v["id"] == r.vid]
    assert len(saved) == 1, f"{len(saved)} saved views with id {r.vid}"
    assert edit_stack(saved[0]["custom_tree"], c[1]) == 1
    assert stacks(saved[0]["custom_tree"])[1] == ([c[2], c[1]], c[2]), saved[0]
    with open(path, "w") as f:
        json.dump(state, f)
    r.srv.start_again()
    view = reload(r)
    expect(view, [([c[0]], c[0]), ([c[2], c[1]], c[1]), ([c[3]], c[3])], c[1])
    return "a focused cell saved hidden is shown after a start"


CASES = {
    "stack": case_stack,
    "unstack": case_unstack,
    "focus_shows": case_focus_shows,
    "remove_shown": case_remove_shown,
    "move": case_move,
    "refused": case_refused,
    "stale": case_stale,
    "drops": case_drops,
    "persist": case_persist,
    "heal": case_heal,
}


def main():
    wanted = sys.argv[1:] or list(CASES)
    unknown = [c for c in wanted if c not in CASES]
    if unknown:
        raise SystemExit(f"unknown case(s) {unknown}; cases: {list(CASES)}")
    r = Rig()
    passed = []
    try:
        for name, case in CASES.items():
            if name in wanted:
                passed.append((name, case(r)))
                print(f"  ok {name}: {passed[-1][1]}", flush=True)
    finally:
        # Raised from here, so that a panic is named even when it made a case fail
        # some other way first.
        log = r.close()
        assert "panicked at" not in log, f"server log contains a panic:\n{log[-2000:]}"
    print("  ok no panic in server.log")
    print(f"PASS view_stack ({len(passed)} cases)")


if __name__ == "__main__":
    main()
