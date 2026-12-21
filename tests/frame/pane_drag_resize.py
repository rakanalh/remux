#!/usr/bin/env python3
"""Drag the border between two panes to resize them (frame harness).

A left press on a split's border starts a resize gesture on the server; each
`MouseDrag` puts the border under the pointer, coalesced to one resize per
40 ms with a trailing apply, and the release applies the final position.

Every pane runs `tests/pty/winch_report.sh`, which appends `$(stty size)` to a
file named for the pane on start and on every change. Sizes and resize counts are read from
those files, i.e. from what the program inside each pane saw, never from the
frame. The application in `app_priority` is `tests/pty/mouse_stub.sh`, whose
file holds every byte it was sent; "nothing reached it" is proved with a
barrier byte sent by pane id after the events under test.

The style-sensitive cases run on four rigs: each config style, and each config
style with the session toggled to the other one by `ToggleStyle`, so the band
must come from the SESSION's border style.

Run: python3 tests/frame/pane_drag_resize.py [--rig=tmux_style-t ...] [case ...]
"""
import json
import math
import os
import re
import struct
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import Client, Server, name_of, only  # noqa: E402
from rundirs import run_dir  # noqa: E402

RUNDIR = run_dir("rmx-pdrag")
STUB = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "pty", "mouse_stub.sh")
WINCH = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "pty", "winch_report.sh")
COLS, ROWS = 100, 30
MARK = b"\x07"
PRESS1 = re.compile(rb"\x1b\[<0;(\d+);(\d+)M")
ANY_REPORT = re.compile(rb"\x1b\[<\d+;\d+;\d+[Mm]")
OTHER = {"zellij_style": "tmux_style", "tmux_style": "zellij_style"}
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


class Grid:
    """The composited frame: each cell's char and background."""

    def __init__(self):
        self.c = [[" "] * COLS for _ in range(ROWS)]
        self.bg = [[None] * COLS for _ in range(ROWS)]

    def _set(self, y, x, cell):
        if 0 <= y < ROWS and 0 <= x < COLS and isinstance(cell, dict):
            self.c[y][x] = cell.get("c", " ")
            self.bg[y][x] = cell.get("bg")

    def apply(self, msg):
        n = name_of(msg)
        body = only(msg, n)
        if n == "FullRender":
            for y, row in enumerate(body["cells"]):
                for x, cell in enumerate(row):
                    self._set(y, x, cell)
        elif n == "RenderDiff":
            for ch in body["changes"]:
                self._set(ch["y"], ch["x"], ch["cell"])

    def row(self, y):
        return "".join(self.c[y])

    def col(self, x):
        return "".join(self.c[y][x] for y in range(ROWS - 1))


def walk(node, key, out):
    if isinstance(node, dict):
        if key(node):
            out.append(node)
        for v in node.values():
            walk(v, key, out)
    elif isinstance(node, list):
        for v in node:
            walk(v, key, out)
    return out


class Rig:
    """A server whose config names `config_style`, one session "main" attached
    by client A at 100x30, optionally flipped to the other style with
    `ToggleStyle` so session and config disagree."""

    def __init__(self, name, config_style="zellij_style", toggle=False, save=True, extra=""):
        self.style = OTHER[config_style] if toggle else config_style
        self.dir = f"{RUNDIR}/{name}"
        cfg = f'[appearance]\nborder_style = "{config_style}"\n{extra}'
        if not save:
            cfg = "[general]\nsave_sessions = false\n" + cfg
        self.srv = Server(self.dir).start(config=cfg)
        self.c = self.client()
        self.grid = Grid()
        self.c.send({"CreateSession": {"name": "main", "folder": None}})
        self.c.send({"Attach": {"session_name": "main"}})
        self.c.send({"Resize": {"cols": COLS, "rows": ROWS}})
        self.pump(0.6)
        if toggle:
            self.c.send({"Command": "ToggleStyle"})
            self.pump(0.4)

    def client(self):
        c = Client(self.srv.sock)
        c.hello()
        c.send_many = lambda objs: c.s.sendall(b"".join(
            struct.pack(">I", len(b)) + b for b in (json.dumps(o).encode() for o in objs)))
        return c

    @property
    def tmux(self):
        return self.style == "tmux_style"

    @property
    def frame(self):
        return 0 if self.tmux else 2

    def pump(self, t=0.3):
        for m in self.c.drain(t):
            self.grid.apply(m)

    def cmd(self, c, t=0.5):
        self.c.send({"Command": c})
        self.pump(t)

    def tree(self, c=None):
        c = c or self.c
        c.send("ListSessionTree")
        for _ in range(20):
            for m in c.drain(0.3):
                if name_of(m) == "SessionTree":
                    return only(m, "SessionTree")
                if c is self.c:
                    self.grid.apply(m)
        raise SystemExit("no SessionTree")

    def tab(self):
        tabs = walk(self.tree(), lambda n: "panes" in n and "is_active" in n, [])
        active = [t for t in tabs if t["is_active"]]
        return active[0]

    def panes(self):
        return [p["id"] for p in self.tab()["panes"]]

    def focused(self):
        ids = [p["id"] for p in self.tab()["panes"] if p["is_focused"]]
        return ids[0] if ids else None

    def wfile(self, pane):
        return f"{self.dir}/w-{pane}"

    def watch(self, pane):
        path = self.wfile(pane)
        self.c.send({"InputToPane": {"pane_id": pane, "data": list(f"sh {WINCH} {path}\n".encode())}})
        if not wait_for(lambda: read(path).strip(), 8.0):
            raise SystemExit(f"pane {pane} never reported its size")

    def watch_all(self):
        ids = self.panes()
        for p in ids:
            self.watch(p)
        self.settle(ids)
        return ids

    def reports(self, pane):
        return [tuple(int(v) for v in line.split()) for line in read(self.wfile(pane)).decode().split("\n") if line.strip()]

    def size(self, pane):
        """`(rows, cols)` the pane's program saw last."""
        r = self.reports(pane)
        return r[-1] if r else None

    def resizes(self, pane):
        return len(self.reports(pane)) - 1

    def settle(self, ids, quiet=0.5, timeout=6.0):
        """Wait until no pane reports a resize for `quiet` seconds."""
        end = time.time() + timeout
        last = [self.resizes(p) for p in ids]
        stamp = time.time()
        while time.time() < end:
            self.pump(0.1)
            now = [self.resizes(p) for p in ids]
            if now != last:
                last, stamp = now, time.time()
            elif time.time() - stamp >= quiet:
                return
        return

    def press(self, x, y):
        self.c.send({"MouseClick": {"x": x, "y": y, "release": False}})

    def release(self, x, y):
        self.c.send({"MouseClick": {"x": x, "y": y, "release": True}})

    def drag(self, start, end, final=False):
        self.c.send({"MouseDrag": {"start_x": start[0], "start_y": start[1],
                                   "end_x": end[0], "end_y": end[1], "is_final": final}})

    def gesture(self, at, to, steps=3):
        """Press at `at`, drag in `steps` motions to `to`, release there."""
        self.press(*at)
        for i in range(1, steps + 1):
            x = at[0] + (to[0] - at[0]) * i // steps
            y = at[1] + (to[1] - at[1]) * i // steps
            self.drag(at, (x, y))
            time.sleep(0.05)
        self.drag(at, to, final=True)

    def status(self):
        return self.grid.row(ROWS - 1)

    def close(self):
        self.c.close()
        self.srv.kill()


def boundary(r, first_size):
    """The first cell of the second child along the axis, from the first
    child's content size: a zellij pane's frame takes one cell each side."""
    return first_size + r.frame


def band(r, first_size):
    b = boundary(r, first_size)
    return [b - 1] if r.tmux else [b - 1, b]


def side_by_side(r):
    """Two panes side by side under the automatic Bsp layout. A split by
    command is a manual placement, which ejects to Custom, so Bsp is set
    again after it."""
    r.cmd("PaneSplitVertical")
    r.c.send({"Command": {"LayoutSet": "bsp"}})
    r.pump(0.4)
    left, right = r.watch_all()
    check(" bsp " in r.status(), f"{r.style}: the layout is bsp before the gesture ({r.status().strip()[-20:]!r})")
    return left, right


# -- cases -------------------------------------------------------------------


def case_vertical(r):
    left, right = side_by_side(r)
    (lr, lc), (rr, rc) = r.size(left), r.size(right)
    check(lc + rc + 2 * r.frame == COLS, f"{r.style}: the two panes fill the width ({lc}+{rc})")
    for grabbed in band(r, lc):
        before_l, before_r = r.size(left)[1], r.size(right)[1]
        r.gesture((grabbed, 10), (grabbed + 10, 10))
        ok = wait_for(lambda: r.size(left)[1] == before_l + 10 and r.size(right)[1] == before_r - 10)
        check(ok, f"{r.style}: grabbing column {grabbed} moves the border 10 right "
                  f"(left {before_l}->{r.size(left)[1]}, right {before_r}->{r.size(right)[1]})")
        r.settle([left, right])
        r.pump(0.3)
        check(" custom " in r.status(), f"{r.style}: the status bar says custom ({r.status().strip()[-30:]!r})")
        r.gesture((grabbed + 10, 10), (grabbed, 10))
        wait_for(lambda: r.size(left)[1] == before_l)
        r.settle([left, right])
    check(r.size(left)[0] == lr and r.size(right)[0] == rr, f"{r.style}: rows unchanged")
    # The last motion and the release in ONE write, the release elsewhere:
    # only the release's own apply can put the border there.
    x = band(r, r.size(left)[1])[0]
    lc0 = r.size(left)[1]
    r.c.send_many([
        {"MouseClick": {"x": x, "y": 10, "release": False}},
        {"MouseDrag": {"start_x": x, "start_y": 10, "end_x": x + 3, "end_y": 10, "is_final": False}},
        {"MouseDrag": {"start_x": x, "start_y": 10, "end_x": x + 7, "end_y": 10, "is_final": True}},
    ])
    ok = wait_for(lambda: r.size(left)[1] == lc0 + 7)
    check(ok, f"{r.style}: a release sent with the last motion applies its own position ({lc0}->{r.size(left)[1]}, wanted {lc0 + 7})")


def case_horizontal(r):
    r.cmd("PaneSplitVertical")
    r.c.send({"Command": {"LayoutSet": "rows"}})
    r.pump(0.4)
    top, bottom = r.watch_all()
    (tr, tc), (br, bc) = r.size(top), r.size(bottom)
    check(tc == bc and tr + br + 2 * r.frame == ROWS - 1, f"{r.style}: stacked top/bottom ({tr}+{br})")
    grabbed = band(r, tr)[-1]
    r.gesture((20, grabbed), (20, grabbed + 5))
    ok = wait_for(lambda: r.size(top)[0] == tr + 5 and r.size(bottom)[0] == br - 5)
    check(ok, f"{r.style}: top {tr}->{r.size(top)[0]}, bottom {br}->{r.size(bottom)[0]} (+5/-5)")
    check(r.size(top)[1] == tc, f"{r.style}: columns unchanged")


def nested(r):
    r.cmd("PaneSplitVertical")
    r.cmd("PaneSplitHorizontal")
    a, b, c = r.watch_all()
    sa, sb, sc = r.size(a), r.size(b), r.size(c)
    shape = sa[0] == ROWS - 1 - r.frame and sb[1] == sc[1] and sb[0] + sc[0] + 2 * r.frame == ROWS - 1
    check(shape, f"{r.style}: a | (b over c) ({sa}, {sb}, {sc})")
    return a, b, c


def case_nested(r):
    a, b, c = nested(r)
    sa, sb, sc = r.size(a), r.size(b), r.size(c)
    wa = r.resizes(a)
    x = boundary(r, sa[1]) + 10
    y = band(r, sb[0])[0]
    r.gesture((x, y), (x, y + 3))
    ok = wait_for(lambda: r.size(b)[0] == sb[0] + 3 and r.size(c)[0] == sc[0] - 3)
    check(ok, f"{r.style}: b {sb[0]}->{r.size(b)[0]}, c {sc[0]}->{r.size(c)[0]} (+3/-3)")
    r.settle([a, b, c])
    check(r.size(a) == sa and r.resizes(a) == wa, f"{r.style}: a unchanged and saw no resize ({r.resizes(a) - wa})")


def case_junction(r):
    a, b, c = nested(r)
    sa, sb, sc = r.size(a), r.size(b), r.size(c)
    x = band(r, sa[1])[-1]
    y = band(r, sb[0])[0]
    r.gesture((x, y), (x + 5, y + 3))
    ok = wait_for(lambda: r.size(a)[1] == sa[1] + 5)
    r.settle([a, b, c])
    check(ok and r.size(b)[0] == sb[0] and r.size(c)[0] == sc[0],
          f"{r.style}: the junction moves the OUTER split (a {sa}->{r.size(a)}, b {sb}->{r.size(b)})")


def case_click_only(r):
    left, right = side_by_side(r)
    focused = r.focused()
    counts = (r.resizes(left), r.resizes(right))
    x = band(r, r.size(left)[1])[0]
    r.press(x, 10)
    r.release(x, 10)
    time.sleep(0.8)
    r.pump(0.3)
    check((r.resizes(left), r.resizes(right)) == counts, f"{r.style}: a click resized nothing")
    check(" bsp " in r.status(), f"{r.style}: still bsp ({r.status().strip()[-30:]!r})")
    check(r.focused() == focused, f"{r.style}: focus unchanged")
    r.gesture((x, 10), (x + 4, 10))
    check(wait_for(lambda: r.resizes(left) > counts[0]), f"{r.style}: control: a drag from there resizes")


def case_clamp(r):
    left, right = side_by_side(r)
    x = band(r, r.size(left)[1])[0]
    r.gesture((x, 10), (COLS - 1, 10))
    r.settle([left, right])
    lc, rc = r.size(left)[1], r.size(right)[1]
    usable = COLS
    check(rc + r.frame >= math.floor(usable * 0.1) and lc + rc + 2 * r.frame == COLS,
          f"{r.style}: the right pane keeps the minimum ratio ({lc}+{rc})")
    r.gesture((boundary(r, lc) - 1, 10), (0, 10))
    r.settle([left, right])
    lc = r.size(left)[1]
    check(lc + r.frame >= math.floor(usable * 0.1), f"{r.style}: and the left pane too ({lc})")
    check(r.srv.proc.poll() is None, f"{r.style}: server alive")


def barrier(r, pane, path):
    before = read(path).count(MARK)
    r.c.send({"InputToPane": {"pane_id": pane, "data": list(MARK)}})
    if not wait_for(lambda: read(path).count(MARK) > before):
        raise SystemExit("the barrier byte never reached the stub")


def case_app_priority(r):
    r.cmd("PaneSplitVertical")
    left, right = r.panes()
    r.watch(right)
    r.settle([right])
    rc = r.size(right)[1]
    lc = COLS - rc - 2 * r.frame
    stub = f"{r.dir}/stub.bin"
    r.c.send({"InputToPane": {"pane_id": left, "data": list(f"sh {STUB} {stub}\n".encode())}})
    if not wait_for(lambda: os.path.exists(stub), 8.0):
        raise SystemExit("the stub never started")
    time.sleep(0.3)
    barrier(r, left, stub)
    before = read(stub)
    x = band(r, lc)[0]
    count = r.resizes(right)
    r.gesture((x, 10), (x - 6, 10))
    check(wait_for(lambda: r.size(right)[1] == rc + 6), f"{r.style}: the divider drag over the app resized ({rc}->{r.size(right)[1]})")
    r.press(x - 6, 12)
    r.release(x - 6, 12)
    barrier(r, left, stub)
    got = read(stub)[len(before):].replace(MARK, b"")
    check(not ANY_REPORT.findall(got), f"{r.style}: the app got nothing from the divider gesture or a divider click ({got!r})")
    check(r.resizes(right) > count, f"{r.style}: control: the gesture resized")
    inside = x - 6 - 1
    r.press(inside, 12)
    r.release(inside, 12)
    barrier(r, left, stub)
    got = read(stub)[len(before):].replace(MARK, b"")
    check(len(PRESS1.findall(got)) == 1, f"{r.style}: a press one column inside reached the app ({got!r})")


def case_release_back(r):
    """The client ends a drag with `MouseClick { release }` when the pointer
    is released on the cell it was pressed on, motion or not: the border must
    go back there, whatever the last motion or a pending one said."""
    left, right = side_by_side(r)
    lc0 = r.size(left)[1]
    x = band(r, lc0)[0]
    r.press(x, 10)
    r.drag((x, 10), (x + 10, 10))
    time.sleep(0.1)
    r.drag((x, 10), (x + 5, 10))
    check(wait_for(lambda: r.size(left)[1] == lc0 + 5), f"release_back: the drag moved the border ({lc0}->{r.size(left)[1]})")
    r.drag((x, 10), (x + 8, 10))
    r.release(x, 10)
    ok = wait_for(lambda: r.size(left)[1] == lc0)
    time.sleep(0.3)
    check(ok and r.size(left)[1] == lc0, f"release_back: released on the press cell, the border is back ({r.size(left)[1]}, wanted {lc0})")


def case_coalesce(r):
    left, right = side_by_side(r)
    lc0 = r.size(left)[1]
    x = band(r, lc0)[0]
    counts = (r.resizes(left), r.resizes(right))
    t0 = time.time()
    r.press(x, 10)
    for i in range(1, 41):
        r.drag((x, 10), (x + (i % 20), 10))
    r.drag((x, 10), (x + 15, 10), final=True)
    ok = wait_for(lambda: r.size(left)[1] == lc0 + 15)
    t1 = time.time()
    r.settle([left, right])
    bound = math.ceil((t1 - t0) / 0.040) + 2
    got = (r.resizes(left) - counts[0], r.resizes(right) - counts[1])
    check(ok, f"coalesce: the final position wins ({lc0}->{r.size(left)[1]}, wanted {lc0 + 15})")
    check(max(got) <= bound, f"coalesce: {got} resizes for 41 drags in {t1 - t0:.3f}s (bound {bound})")
    check(max(got) < 20, f"coalesce: far fewer resizes than drags ({got})")


def case_trailing(r):
    left, right = side_by_side(r)
    lc0 = r.size(left)[1]
    x = band(r, lc0)[0]
    r.press(x, 10)
    r.drag((x, 10), (x + 5, 10))
    time.sleep(0.005)
    r.drag((x, 10), (x + 8, 10))
    time.sleep(0.3)
    check(r.size(left)[1] == lc0 + 8, f"trailing: the second position applied without a release ({lc0}->{r.size(left)[1]})")
    r.drag((x, 10), (x + 8, 10), final=True)


def case_bystander(r):
    """B is SMALLER than A, so the session renders at B's size and A's press
    is mapped in that smaller frame, as every hit test is."""
    left, right = side_by_side(r)
    b = r.client()
    bg = Grid()
    b.send({"Attach": {"session_name": "main"}})
    b.send({"Resize": {"cols": 80, "rows": 24}})
    for m in b.drain(0.8):
        bg.apply(m)
    r.settle([left, right])
    lc0 = r.size(left)[1]
    check(lc0 + r.size(right)[1] + 2 * r.frame == 80 and r.size(left)[0] == 23 - r.frame,
          f"bystander: the panes run at B's size ({r.size(left)}, {r.size(right)})")
    col = band(r, lc0)[0]
    r.gesture((col, 10), (col + 12, 10))
    wait_for(lambda: r.size(left)[1] == lc0 + 12)
    for m in b.drain(1.0):
        bg.apply(m)
    vline = "│"
    new_col = band(r, lc0 + 12)[0]
    check(r.size(left)[1] == lc0 + 12, f"bystander: the border moved 12 ({lc0}->{r.size(left)[1]})")
    check(bg.col(new_col)[3:20].count(vline) == 17 and bg.col(col)[3:20].count(vline) < 17,
          f"bystander: B's pushed frames show the border at {new_col}, not {col}")
    b.close()


def case_guard(r, guard):
    left, right = side_by_side(r)
    before = (r.size(left), r.size(right))
    counts = (r.resizes(left), r.resizes(right))
    x = band(r, before[0][1])[0]
    if guard == "zoomed":
        r.cmd("PaneToggleZoom")
    elif guard == "monocle":
        r.c.send({"Command": {"LayoutSet": "monocle"}})
        r.pump(0.5)
    r.settle([left, right])
    mid = (r.resizes(left), r.resizes(right))
    starts = r.srv.log().count("pane drag start")
    r.gesture((x, 10), (x + 10, 10))
    time.sleep(0.6)
    check((r.resizes(left), r.resizes(right)) == mid, f"{guard}: no resize from the drag")
    check(r.srv.log().count("pane drag start") == starts, f"{guard}: no gesture started")
    if guard == "zoomed":
        r.cmd("PaneToggleZoom")
    else:
        r.c.send({"Command": {"LayoutSet": "bsp"}})
        r.pump(0.5)
    r.settle([left, right])
    check((r.size(left), r.size(right)) == before, f"{guard}: sizes back to {before} ({r.size(left)}, {r.size(right)})")
    check(counts != mid, f"{guard}: control: entering it resized the panes")


def case_zoomed(r):
    case_guard(r, "zoomed")


def case_monocle(r):
    case_guard(r, "monocle")


def case_box(r, box):
    left, right = side_by_side(r)
    before = (r.size(left), r.size(right))
    x = band(r, before[0][1])[0]
    if box == "popup":
        r.c.send({"Command": {"PopupToggle": None}})
        r.pump(0.5)
    else:
        r.cmd("PaneToggleZoomFloat")
    r.settle([left, right])
    # Row 0 is above the popup's and the float's box at 100x30.
    starts = r.srv.log().count("pane drag start")
    r.gesture((x, 0), (x + 10, 0))
    time.sleep(0.6)
    r.settle([left, right])
    check((r.size(left), r.size(right)) == before, f"{box}: both sides kept their size ({r.size(left)}, {r.size(right)})")
    check(" bsp " in r.status(), f"{box}: still bsp")
    check(r.srv.log().count("pane drag start") == starts, f"{box}: no gesture started")


def case_popup(r):
    case_box(r, "popup")
    log = r.srv.log()
    check("popup of session=\"main\" dismissed" in log, "popup: the press dismissed it")


def case_float(r):
    case_box(r, "float")
    log = r.srv.log()
    check("float zoom of session=\"main\" dismissed" in log, "float: the press dismissed it")


def case_visual(r):
    left, right = side_by_side(r)
    before = (r.size(left), r.size(right))
    lc = before[0][1]
    x = band(r, lc)[0]
    r.c.send({"ModeChanged": {"mode": "VISUAL"}})
    r.pump(0.3)
    r.press(x, 10)
    r.drag((x, 10), (x - 10, 10))
    r.pump(0.5)
    selected = sum(1 for y in range(ROWS - 1) for xx in range(COLS) if r.grid.bg[y][xx] == {"Indexed": 7})
    r.drag((x, 10), (x - 10, 10), final=True)
    time.sleep(0.6)
    r.pump(0.3)
    check((r.size(left), r.size(right)) == before, "visual: sizes unchanged")
    check(selected > 0, f"visual: a selection is drawn instead ({selected} cells)")
    check("pane drag start" not in r.srv.log(), "visual: no gesture started")


def case_stack_label(r):
    r.cmd("PaneSplitVertical")
    r.c.send({"Command": {"LayoutSet": "rows"}})
    r.pump(0.4)
    top, bottom = r.panes()
    r.cmd("PaneStackAdd")
    ids = r.panes()
    third = [p for p in ids if p not in (top, bottom)][0]
    for p in (top, third):
        r.watch(p)
    r.settle([top, third])
    before = (r.size(top), r.size(third))
    tr = r.size(top)[0]
    label_row = boundary(r, tr)
    row = r.grid.row(label_row)
    hits = [m.start() for m in re.finditer(r"\S", row)]
    active = r.focused()
    target_x = None
    for x in range(2, COLS - 2):
        r.press(x, label_row)
        r.release(x, label_row)
        r.pump(0.2)
        if r.focused() != active:
            target_x = x
            break
    check(target_x is not None, f"stack_label: a press on the label row switched the stack's pane (row {label_row}: {row.strip()[:40]!r}, {len(hits)} glyphs)")
    r.settle([top, third])
    check(r.size(top) == before[0], f"stack_label: no resize ({before[0]} -> {r.size(top)})")
    check("pane drag start" not in r.srv.log(), "stack_label: no gesture started")


def case_persist(r):
    left, right = side_by_side(r)
    lc0 = r.size(left)[1]
    x = band(r, lc0)[0]
    r.gesture((x, 10), (x + 9, 10))
    wait_for(lambda: r.size(left)[1] == lc0 + 9)
    r.settle([left, right])
    want = (r.size(left), r.size(right))
    r.c.close()
    # SIGKILL, not `remux stop`: a clean stop saves on its way out, which
    # would hide a release that never saved.
    time.sleep(0.3)
    r.srv.crash()
    r.srv.start_again()
    r.c = r.client()
    r.grid = Grid()
    r.c.send({"Attach": {"session_name": "main"}})
    r.c.send({"Resize": {"cols": COLS, "rows": ROWS}})
    r.pump(0.8)
    ids = r.panes()
    for p in ids:
        try:
            os.remove(r.wfile(p))
        except FileNotFoundError:
            pass
    for p in ids:
        r.watch(p)
    r.settle(ids)
    got = tuple(r.size(p) for p in ids)
    check(got == want, f"persist: after a restart the panes are {got}, dragged {want}")


def case_layout_changed(r):
    left, right = side_by_side(r)
    lc0 = r.size(left)[1]
    x = band(r, lc0)[0]
    b = r.client()
    b.send({"Attach": {"session_name": "main"}})
    b.send({"Resize": {"cols": COLS, "rows": ROWS}})
    b.drain(0.5)
    r.press(x, 10)
    time.sleep(0.2)
    b.send({"Command": "PaneSplitVertical"})
    b.drain(0.8)
    ids = r.panes()
    new = [p for p in ids if p not in (left, right)][0]
    r.watch(new)
    r.settle(ids)
    before = {p: r.size(p) for p in ids}
    counts = {p: r.resizes(p) for p in ids}
    r.drag((x, 10), (x + 10, 10))
    time.sleep(0.1)
    r.drag((x, 10), (x + 10, 10), final=True)
    time.sleep(0.6)
    check({p: r.resizes(p) for p in ids} == counts and {p: r.size(p) for p in ids} == before,
          "layout_changed: A's drag on a reshaped split resized nothing")
    check(r.srv.proc.poll() is None, "layout_changed: server alive")
    lc = r.size(left)[1]
    x = band(r, lc)[0]
    r.gesture((x, 10), (x + 5, 10))
    check(wait_for(lambda: r.size(left)[1] == lc + 5), f"layout_changed: a later gesture works ({lc}->{r.size(left)[1]})")
    b.close()


STYLED = {
    "vertical": case_vertical,
    "horizontal": case_horizontal,
    "nested": case_nested,
    "junction": case_junction,
    "click_only": case_click_only,
    "app_priority": case_app_priority,
}
TWO_RIGS = {
    "release_back": case_release_back,
    "stack_label": case_stack_label,
    "zoomed": case_zoomed,
    "monocle": case_monocle,
    "popup": case_popup,
    "float": case_float,
    "visual": case_visual,
}
PLAIN = {
    "clamp": case_clamp,
    "coalesce": case_coalesce,
    "trailing": case_trailing,
    "bystander": case_bystander,
    "persist": case_persist,
    "layout_changed": case_layout_changed,
}
RIGS = (("zellij_style", False), ("tmux_style", False), ("zellij_style", True), ("tmux_style", True))


def run(name, fn, rig_args):
    r = Rig(name, *rig_args)
    print(f"[{name}] (session draws {r.style})")
    try:
        fn(r)
    finally:
        r.close()
        log = r.srv.log()
        check("panicked at" not in log, f"{name}: no panic in server.log")


def main():
    """`--rig=zellij_style`, `--rig=tmux_style-t` and so on narrow the rigs a
    styled case runs on; by default it runs on all four."""
    rigs = [a.split("=", 1)[1] for a in sys.argv[1:] if a.startswith("--rig=")]
    names = [a for a in sys.argv[1:] if not a.startswith("--")] or list(STYLED) + list(TWO_RIGS) + list(PLAIN)
    known = list(STYLED) + list(TWO_RIGS) + list(PLAIN)
    for n in names:
        if n not in known:
            raise SystemExit(f"unknown case {n}; known: {', '.join(known)}")
    for n in names:
        if n in PLAIN:
            run(n, PLAIN[n], ("zellij_style", False))
            continue
        for config_style, toggle in RIGS if n in STYLED else RIGS[:2]:
            rig = f"{config_style}{'-t' if toggle else ''}"
            if rigs and rig not in rigs:
                continue
            # Title rows have their own drag cases, in `stack_rows.py`.
            extra = 'stack_style = "tabs"\n' if n == "stack_label" else ""
            run(f"{n}-{rig}", STYLED.get(n) or TWO_RIGS[n], (config_style, toggle, True, extra))
    print()
    if FAILS:
        print(f"FAILED {len(FAILS)}:")
        for f in FAILS:
            print("  - " + f)
        sys.exit(1)
    print("ALL PASS")


if __name__ == "__main__":
    main()
