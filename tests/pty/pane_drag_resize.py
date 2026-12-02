#!/usr/bin/env python3
"""Drag a pane border through the real client (PTY harness).

The client draws a LEFT SIDEBAR, so a screen column is not a content column:
the client translates the mouse into the server's frame, and the server
decides that a press is on a border. Each pane runs `winch_report.sh` (shared
with the frame harness), which appends `$(stty size)` to a file on start and on
every change, so sizes come from the programs inside the panes. The mouse is sent
as SGR reports: press `ESC[<0;x;yM`, motion `ESC[<32;x;yM`, release
`ESC[<0;x;ym`, 1-based.

Run: python3 tests/pty/pane_drag_resize.py [case ...]
"""
import os
import re
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from pty_harness import BIN, Tui  # noqa: E402
from rundirs import run_dir  # noqa: E402

RUNDIR = run_dir("rmx-pdrag-p")
HERE = os.path.dirname(os.path.abspath(__file__))
STUB = os.path.join(HERE, "mouse_stub.sh")
WINCH = os.path.join(HERE, "winch_report.sh")
COLS, ROWS = 120, 32
SIDEBAR_W = 24
ANY_REPORT = re.compile(rb"\x1b\[<\d+;\d+;\d+[Mm]")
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


def config(style):
    return f"""
[appearance]
border_style = "{style}"

[[sidebar]]
edge = "left"
size = {SIDEBAR_W}
visible = true

  [[sidebar.panel]]
  plugin = "placeholder"
  weight = 1
"""


class Rig:
    """The real client with a left sidebar and two side-by-side panes running
    `winch_report.sh`. With `app` the LEFT pane runs the mouse stub instead: in tmux
    style the border is drawn over the left pane's last column, so that is the
    pane whose content the band covers."""

    def __init__(self, name, style="zellij_style", app=False):
        self.dir = f"{RUNDIR}/{name}"
        self.style = style
        self.t = Tui(self.dir, cols=COLS, rows=ROWS, config=config(style)).start()
        self.lfile = f"{self.dir}/w-left"
        self.rfile = f"{self.dir}/w-right"
        self.stub = f"{self.dir}/stub.bin"
        self.app = app
        left_cmd = f"sh {STUB} {self.stub}" if app else f"sh {WINCH} {self.lfile}"
        self.t.send(f"{BIN} split --right -- sh {WINCH} {self.rfile}; exec {left_cmd}\r", 1.0)
        left_ready = self.stub if app else self.lfile
        if not wait_for(lambda: self.t.pump(0.1) or (read(self.rfile).strip() and os.path.exists(left_ready)), 10.0):
            self.t.dump("setup")
            raise SystemExit(f"{name}: the panes never started")
        self.settle()
        self.offset = self.content_offset()

    @property
    def frame(self):
        return 0 if self.style == "tmux_style" else 2

    def sizes(self, path):
        return [tuple(int(v) for v in line.split()) for line in read(path).decode().split("\n") if line.strip()]

    def size(self, path):
        s = self.sizes(path)
        return s[-1] if s else None

    def settle(self, quiet=0.5, timeout=6.0):
        end = time.time() + timeout
        last, stamp = None, time.time()
        while time.time() < end:
            self.t.pump(0.1)
            now = (len(self.sizes(self.lfile)), len(self.sizes(self.rfile)))
            if now != last:
                last, stamp = now, time.time()
            elif time.time() - stamp >= quiet:
                return

    def server_clicks(self):
        return re.findall(r"server: MouseClick client_id=\d+ x=(\d+) y=(\d+)", self.t.log("server"))

    def content_offset(self):
        """The screen column of content column 0, proved against the server:
        a click on screen column `SIDEBAR_W + 3` must reach it as `x = 3 + d`
        for the same `d` the frame's own geometry predicts, i.e. 0."""
        before = len(self.server_clicks())
        sx = SIDEBAR_W + 3
        self.click(sx, 20)
        got = wait_for(lambda: self.t.pump(0.1) or len(self.server_clicks()) > before + 1, 3.0)
        clicks = self.server_clicks()[before:]
        if not got or not clicks:
            raise SystemExit("the probe click never reached the server")
        return sx - int(clicks[0][0])

    def sgr(self, b, x, y, release=False):
        self.t.child.send(f"\x1b[<{b};{x + 1};{y + 1}{'m' if release else 'M'}".encode())

    def click(self, x, y):
        self.sgr(0, x, y)
        time.sleep(0.05)
        self.sgr(0, x, y, release=True)

    def drag(self, at, to, steps=4):
        self.sgr(0, *at)
        time.sleep(0.05)
        for i in range(1, steps + 1):
            x = at[0] + (to[0] - at[0]) * i // steps
            self.sgr(32, x, at[1])
            time.sleep(0.06)
        self.sgr(0, to[0], at[1], release=True)
        self.t.pump(0.3)

    def divider(self):
        """Screen columns of the border cells between the two panes, from the
        left pane's own column count."""
        b = COLS - self.size(self.rfile)[1] - self.frame
        return [b - 1] if self.style == "tmux_style" else [b - 1, b]

    def close(self):
        self.t.kill()
        for which in ("server", "client"):
            check("panicked at" not in self.t.log(which), f"no panic in {which}.log")


def case_drag(r, label="drag"):
    lc, rc = r.size(r.lfile)[1], r.size(r.rfile)[1]
    offset = r.offset
    for x in r.divider():
        before = (r.size(r.lfile)[1], r.size(r.rfile)[1])
        r.drag((x, 10), (x + 8, 10))
        ok = wait_for(lambda: r.t.pump(0.1) or r.size(r.lfile)[1] == before[0] + 8 and r.size(r.rfile)[1] == before[1] - 8)
        check(ok, f"{label}: screen column {x} moves the border 8 right "
                  f"(left {before[0]}->{r.size(r.lfile)[1]}, right {before[1]}->{r.size(r.rfile)[1]})")
        r.settle()
        r.drag((x + 8, 10), (x, 10))
        wait_for(lambda: r.t.pump(0.1) or r.size(r.lfile)[1] == before[0])
        r.settle()
    check(r.size(r.lfile)[1] == lc and r.size(r.rfile)[1] == rc, f"{label}: dragged back to {lc}+{rc}")
    check(r.offset == offset and r.content_offset() == offset, f"{label}: the sidebar kept its width (content at column {offset})")
    check(r.t.alive(), f"{label}: client alive")


def case_drag_zellij(r):
    case_drag(r, "drag_zellij")


def case_over_app(r):
    before = read(r.stub)
    rc = r.size(r.rfile)[1]
    x = r.divider()[0]
    r.drag((x, 10), (x - 6, 10))
    ok = wait_for(lambda: r.t.pump(0.1) or r.size(r.rfile)[1] == rc + 6)
    check(ok, f"over_app: the border moved over the tracking app (right {rc}->{r.size(r.rfile)[1]})")
    r.click(r.divider()[0], 12)
    r.t.pump(0.3)
    # The control click is the barrier: the client's events reach the server
    # in order, so any report from the gesture lands in the file before it.
    inside = r.divider()[0] - 3
    r.click(inside, 12)
    ok = wait_for(lambda: r.t.pump(0.1) or len(ANY_REPORT.findall(read(r.stub)[len(before):])) >= 2, 3.0)
    check(ok, "over_app: control: a click inside the app's pane reaches it")
    got = ANY_REPORT.findall(read(r.stub)[len(before):])
    col = inside - r.offset + 1
    want = [f"\x1b[<0;{col};13M".encode(), f"\x1b[<0;{col};13m".encode()]
    check(got == want, f"over_app: the app got only the control click ({got!r}, want {want!r})")
    check(r.t.alive(), "over_app: client alive")


def case_selection_still_works(r):
    counts = (len(r.sizes(r.lfile)), len(r.sizes(r.rfile)))
    yanks = len(r.t.yanks())
    x = r.divider()[0] - 1
    row = 0 if r.style == "tmux_style" else 1
    r.drag((x, row), (r.offset + r.frame // 2, row))
    time.sleep(0.6)
    r.t.pump(0.3)
    check((len(r.sizes(r.lfile)), len(r.sizes(r.rfile))) == counts, "selection_still_works: nothing resized")
    new = r.t.yanks()[yanks:]
    check(len(new) == 1 and new[0].strip(), f"selection_still_works: the drag yanked text ({new!r})")


def focused_side(r, tag):
    r.t.send(f"{tag}\r", 0.6)
    rows = r.t.cell_rows()
    hits = [m.start() for row in rows for m in re.finditer(re.escape(tag), row)]
    boundary = r.divider()[0]
    if not hits:
        return None
    return "left" if hits[-1] < boundary else "right"


def case_click_focus_unchanged(r):
    side = focused_side(r, "zq1")
    check(side in ("left", "right"), f"click_focus_unchanged: the typed line landed somewhere ({side})")
    for x in r.divider():
        r.click(x, 10)
        r.t.pump(0.4)
    side2 = focused_side(r, "zq2")
    check(side2 == side, f"click_focus_unchanged: a divider click left focus on the {side} pane ({side2})")
    other = r.offset + 4 if side == "right" else r.divider()[-1] + 4
    r.click(other, 10)
    r.t.pump(0.4)
    side3 = focused_side(r, "zq3")
    check(side3 not in (None, side), f"click_focus_unchanged: control: a click inside the other pane moves focus ({side3})")


CASES = {
    "drag": (case_drag, "tmux_style", False),
    "drag_zellij": (case_drag_zellij, "zellij_style", False),
    "over_app": (case_over_app, "tmux_style", True),
    "selection_still_works": (case_selection_still_works, "zellij_style", False),
    "click_focus_unchanged": (case_click_focus_unchanged, "zellij_style", False),
}


def main():
    names = sys.argv[1:] or list(CASES)
    for n in names:
        if n not in CASES:
            raise SystemExit(f"unknown case {n}; known: {', '.join(CASES)}")
    for n in names:
        fn, style, app = CASES[n]
        print(f"[{n}] ({style})")
        r = Rig(n, style, app)
        try:
            check(r.offset >= SIDEBAR_W, f"{n}: content starts right of the sidebar (column {r.offset})")
            fn(r)
        finally:
            r.close()
    print()
    if FAILS:
        print(f"FAILED {len(FAILS)}:")
        for f in FAILS:
            print("  - " + f)
        sys.exit(1)
    print("ALL PASS")


if __name__ == "__main__":
    main()
