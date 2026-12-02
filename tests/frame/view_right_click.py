#!/usr/bin/env python3
"""The server half of a View cell's right-click menu (frame harness).

A View client is detached, so it sends a right press PANE-SCOPED:
`RightClick { pane_id: Some(id), x, y }` in that pane's content coordinates. The
pane's server forwards it to an application that tracks the mouse, unless the
press is forced, and answers any other press with `PaneRightUnclaimed`, which is
the client's cue to open its own menu. Nothing on this path moves a session's
focus.

The rig is one session of two panes, driven by an attached client `A`, and a
detached client `B` that only subscribes to both panes, as a View does:

- `stub`: `tests/pty/mouse_stub.sh`, which asks for SGR button reports and
  writes every byte it gets to a file;
- `raw`: a `cat` into a file with no mouse tracking, standing in for a shell
  (the route is decided by the pane's mouse mode, and a shell's echo would put
  the bytes on screen rather than in a file).

Those FILES are the evidence. "Nothing arrived" is proved with a barrier: a
marker byte is sent to the pane after the events, the harness waits for it to
land, and only then compares the file. `forward` runs first and last, so the rig
demonstrably delivers a press around every "nothing arrived" check, and the last
one also proves the server still answers.

Run: python3 tests/frame/view_right_click.py [case ...]
"""
import os
import re
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import Client, Server, name_of, only  # noqa: E402
from rundirs import run_dir  # noqa: E402

RUNDIR = run_dir("rmx-vrclick")
STUB = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "pty", "mouse_stub.sh")
COLS, ROWS = 100, 30
PRESS = re.compile(rb"\x1b\[<2;(\d+);(\d+)M")
RELEASE = re.compile(rb"\x1b\[<2;(\d+);(\d+)m")
MARK = b"\x07"

FAILS = []


def check(cond, msg):
    print(("  PASS " if cond else "  FAIL ") + msg)
    if not cond:
        FAILS.append(msg)


def wait_for(pred, timeout=5.0, step=0.05):
    end = time.time() + timeout
    while time.time() < end:
        v = pred()
        if v:
            return v
        time.sleep(step)
    return pred()


def read(path):
    try:
        with open(path, "rb") as f:
            return f.read()
    except FileNotFoundError:
        return b""


def focused_panes(tree):
    found = []

    def walk(node):
        if isinstance(node, dict):
            if node.get("is_focused") is True and "id" in node and "name" in node:
                found.append(node["id"])
            for v in node.values():
                walk(v)
        elif isinstance(node, list):
            for v in node:
                walk(v)

    walk(tree)
    return found


def pane_ids(tree):
    found = []

    def walk(node):
        if isinstance(node, dict):
            if "id" in node and "name" in node and "is_focused" in node:
                found.append(node["id"])
            for v in node.values():
                walk(v)
        elif isinstance(node, list):
            for v in node:
                walk(v)

    walk(tree)
    return found


def of(msgs, name):
    return [only(m, name) for m in msgs if name_of(m) == name]


class Rig:
    def __init__(self):
        self.srv = Server(RUNDIR).start()
        self.a = Client(self.srv.sock)
        self.a.hello()
        self.a.send({"CreateSession": {"name": "main", "folder": None}})
        self.a.send({"Attach": {"session_name": "main"}})
        self.a.send({"Resize": {"cols": COLS, "rows": ROWS}})
        self.a.drain(0.6)
        self.stub_pane = self.tree_focus()
        self.stub_file = f"{RUNDIR}/stub.bin"
        self.a.send({"Input": {"data": list(f"sh {STUB} {self.stub_file}\n".encode())}})
        if not wait_for(lambda: os.path.exists(self.stub_file), 8.0):
            raise SystemExit("the stub never opened its file")
        self.a.send({"Command": "PaneSplitVertical"})
        self.a.drain(0.6)
        self.raw_pane = self.tree_focus()
        assert self.raw_pane != self.stub_pane
        self.raw_file = f"{RUNDIR}/raw.bin"
        self.a.send({"Input": {"data": list(f"stty raw -echo; exec cat > {self.raw_file}\n".encode())}})
        if not wait_for(lambda: os.path.exists(self.raw_file), 8.0):
            raise SystemExit("the raw pane never opened its file")
        self.a.drain(0.4)
        self.b = Client(self.srv.sock)
        self.b.hello()
        for pane in (self.stub_pane, self.raw_pane):
            self.b.send({"SubscribePane": {"pane_id": pane, "cols": 40, "rows": 20, "size_demand": False}})
        self.b.drain(0.6)
        # The stub has asked for the mouse by the time it opened its file, so
        # one barrier on each file proves both are reading.
        self.barrier(self.stub_pane, self.stub_file)
        self.barrier(self.raw_pane, self.raw_file)

    def tree(self):
        self.a.send("ListSessionTree")
        for _ in range(20):
            for m in self.a.drain(0.3):
                if name_of(m) == "SessionTree":
                    return only(m, "SessionTree")
        raise SystemExit("no SessionTree")

    def tree_focus(self):
        ids = focused_panes(self.tree())
        if len(ids) != 1:
            raise SystemExit(f"want one focused pane, got {ids}")
        return ids[0]

    def barrier(self, pane, path):
        before = read(path).count(MARK)
        self.a.send({"InputToPane": {"pane_id": pane, "data": list(MARK)}})
        if not wait_for(lambda: read(path).count(MARK) > before):
            raise SystemExit(f"the barrier never reached pane {pane}")

    def right(self, pane, x, y, release, force=False, client=None):
        body = {"x": x, "y": y, "release": release, "force_menu": force}
        if pane is not None:
            body["pane_id"] = pane
        (client or self.b).send({"RightClick": body})


def case_forward(r):
    before = read(r.stub_file)
    r.right(r.stub_pane, 6, 3, False)
    r.right(r.stub_pane, 6, 3, True)
    got = wait_for(lambda: RELEASE.search(read(r.stub_file)[len(before):]))
    new = read(r.stub_file)[len(before):]
    msgs = r.b.drain(0.5)
    check(len(PRESS.findall(new)) == 1 and PRESS.search(new).groups() == (b"7", b"4"),
          f"forward: one press at (7,4) reached the stub, got {new!r}")
    check(got is not None and len(RELEASE.findall(new)) == 1 and RELEASE.search(new).groups() == (b"7", b"4"),
          "forward: one release at (7,4) reached the stub")
    check(not of(msgs, "PaneRightUnclaimed"), f"forward: no PaneRightUnclaimed, got {of(msgs, 'PaneRightUnclaimed')}")
    check(not of(msgs, "ContextMenu"), "forward: no ContextMenu")


def case_unclaimed(r):
    before = read(r.raw_file)
    r.right(r.raw_pane, 4, 9, False)
    msgs = r.b.drain(0.8)
    r.right(r.raw_pane, 4, 9, True)
    r.barrier(r.raw_pane, r.raw_file)
    new = read(r.raw_file)[len(before):]
    got = of(msgs, "PaneRightUnclaimed")
    check(got == [{"pane_id": r.raw_pane, "x": 4, "y": 9}],
          f"unclaimed: one PaneRightUnclaimed naming the pane and the press, got {got}")
    check(not of(msgs + r.b.drain(0.3), "ContextMenu"), "unclaimed: no ContextMenu")
    check(new == MARK, f"unclaimed: the pane received only the barrier, got {new!r}")


def case_forced(r):
    before = read(r.stub_file)
    r.right(r.stub_pane, 6, 3, False, force=True)
    msgs = r.b.drain(0.8)
    r.right(r.stub_pane, 6, 3, True, force=True)
    r.barrier(r.stub_pane, r.stub_file)
    new = read(r.stub_file)[len(before):]
    got = of(msgs, "PaneRightUnclaimed")
    check(got == [{"pane_id": r.stub_pane, "x": 6, "y": 3}],
          f"forced: PaneRightUnclaimed over a tracking app, got {got}")
    check(new == MARK, f"forced: neither half reached the stub, got {new!r}")


def case_no_focus(r):
    focus = r.tree_focus()
    check(focus == r.raw_pane, f"no_focus: the raw pane kept the focus through every press, got {focus}")
    r.a.drain(0.2)
    r.right(r.stub_pane, 1, 1, False)
    r.right(r.stub_pane, 1, 1, True)
    r.right(r.raw_pane, 1, 1, False)
    r.right(r.raw_pane, 1, 1, True)
    r.b.drain(0.6)
    seen = r.a.drain(0.6)
    frames = [m for m in seen if name_of(m) in ("FullRender", "RenderDiff")]
    check(not frames, f"no_focus: the attached client was pushed no frame, got {[name_of(m) for m in frames]}")
    check(not of(seen, "ContextMenu"), "no_focus: the attached client got no menu")
    check(r.tree_focus() == focus, "no_focus: the session's focus is unchanged")


def case_gone(r):
    r.a.send({"Command": "PaneSplitHorizontal"})
    r.a.drain(0.6)
    extra = r.tree_focus()
    r.b.send({"SubscribePane": {"pane_id": extra, "cols": 40, "rows": 10, "size_demand": False}})
    r.b.drain(0.4)
    r.a.send({"Command": {"PaneCloseById": {"session": "main", "pane_id": extra}}})
    r.a.drain(0.6)
    check(extra not in pane_ids(r.tree()), f"gone: pane {extra} is closed")
    r.right(extra, 1, 1, False)
    r.right(extra, 1, 1, True)
    msgs = r.b.drain(0.8)
    check(not of(msgs, "PaneRightUnclaimed") and not of(msgs, "ContextMenu"),
          f"gone: nothing answers a press on a closed pane, got {[name_of(m) for m in msgs]}")
    check(r.srv.proc.poll() is None, "gone: the server is alive")


def case_legacy(r):
    before = read(r.stub_file)
    r.right(None, 60, 5, False)
    msgs = r.b.drain(0.8)
    r.right(None, 60, 5, True)
    r.barrier(r.stub_pane, r.stub_file)
    new = read(r.stub_file)[len(before):]
    check(not of(msgs, "PaneRightUnclaimed") and not of(msgs, "ContextMenu"),
          f"legacy: a session-scoped press from a detached client gets no answer, got {[name_of(m) for m in msgs]}")
    check(new == MARK, f"legacy: nothing reached the stub, got {new!r}")


CASES = {
    "forward": case_forward,
    "unclaimed": case_unclaimed,
    "forced": case_forced,
    "gone": case_gone,
    "legacy": case_legacy,
    "no_focus": case_no_focus,
}
DEFAULT = ["forward", "unclaimed", "forced", "gone", "legacy", "no_focus", "forward"]


def main():
    wanted = sys.argv[1:] or DEFAULT
    unknown = [w for w in wanted if w not in CASES]
    if unknown:
        raise SystemExit(f"unknown case(s): {unknown}; known: {list(CASES)}")
    r = Rig()
    try:
        for name in wanted:
            print(f"[{name}]")
            CASES[name](r)
        check(r.srv.proc.poll() is None, "the server is alive at the end")
        log = r.srv.log()
        check(bool(log), "the server log exists")
        check("panicked at" not in log, "no panic in the server log")
    finally:
        r.a.close()
        r.b.close()
        r.srv.kill()
    if FAILS:
        print(f"\n{len(FAILS)} FAILED")
        sys.exit(1)
    print("\nALL PASS")


if __name__ == "__main__":
    main()
