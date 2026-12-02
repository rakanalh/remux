#!/usr/bin/env python3
"""Drag the border between two View cells (PTY harness).

Spec: SPEC-view-drag-resize.md. The client finds the divider under a press
(`view_split_at`), and sends `ViewSetSplitRatio` to the LOCAL server at most
every 40 ms with a trailing send. The View is re-laid when the server's
`ViewList` comes back, so a cell's size changes only through that round trip.

Evidence the rendering cannot fake:
  - every cell's size, from `winch_report.sh` running in the cell's pane, which
    appends `stty size` to a file named for `$REMUX_PANE` on start and on every
    change: the PTY was resized to the cell's new interior;
  - `msg=ViewSetSplitRatio` lines in the local (and the fake remote's)
    `server.log`, counted from a baseline taken just before a gesture;
  - the View as a second, frame-level connection reads it from `ViewList`.

The client draws a LEFT SIDEBAR of SIDEBAR columns, so the View's content
starts at screen column SIDEBAR. The cells are panes of a background tab, so
each pane is sized by its cell alone. The View is built over the wire and
entered through the session manager.

Run from the repo root: python3 tests/pty/view_drag_resize.py [case ...]
Run dirs: rmx-vdrag (one per case below it), rmx-vdrag-2 (two terminals).
"""
import math
import os
import re
import shutil
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "frame"))
from pty_harness import BIN, Tui, sm_goto, sm_goto_text, sm_open  # noqa: E402
from harness import Client as WireClient, name_of  # noqa: E402
from rundirs import relay_pids, run_dir  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
STUB = os.path.join(HERE, "mouse_stub.sh")
WINCH = os.path.join(HERE, "winch_report.sh")
# 107 content columns, so a drag of 7 is not a whole percent of a split and a
# client that sent percent steps could not land it exactly.
COLS, ROWS = 127, 32
# A split this wide has more than two columns per percent, so a ratio carried
# in whole percent cannot put a divider on a chosen column.
WIDE = 300
SIDEBAR = 20
VIEW = "VD"
ANY_REPORT = re.compile(rb"\x1b\[<\d+;\d+;\d+[Mm]")


def press(x, y):
    return f"\x1b[<0;{x + 1};{y + 1}M"


def motion(x, y):
    return f"\x1b[<32;{x + 1};{y + 1}M"


def release(x, y):
    return f"\x1b[<0;{x + 1};{y + 1}m"


def read(path):
    try:
        with open(path, "rb") as f:
            return f.read()
    except FileNotFoundError:
        return b""


def config(style, extra=""):
    return f"""
[appearance]
border_style = "{style}"

[zoom]
width = 20
height = 50

[[sidebar]]
edge = "left"
size = {SIDEBAR}
visible = true

  [[sidebar.panel]]
  plugin = "placeholder"
{extra}"""


def view_lists(msgs):
    return [m["ViewList"]["views"] for m in msgs if name_of(m) == "ViewList"]


class Rig:
    """A real client showing View `VD` over `n` panes of a background tab, laid
    out `layout`. Every pane runs `winch_report.sh`, except that with `app` the
    LAST runs the mouse stub, and with `marker` the last prints `marker` first.
    """

    def __init__(self, name, n=2, layout="columns", style="zellij_style", app=False,
                 marker=None, rundir=None, extra_cfg="", extra_env=None, enter=True,
                 cols=COLS):
        self.name = name
        self.dir = rundir or run_dir(f"rmx-vdrag/{name}")
        self.style = style
        self.fails = []
        self.t = Tui(self.dir, cols=cols, rows=ROWS, config=config(style, extra_cfg),
                     extra_env=extra_env).start()
        self.stub = f"{self.dir}/stub.bin"
        self.n = n
        prog = f"{self.dir}/cell.sh"
        with open(prog, "w") as f:
            f.write("#!/bin/sh\n"
                    f'[ -n "$2" ] && printf "$2" "$1"\n'
                    f'exec sh {WINCH} {self.dir}/w-$REMUX_PANE\n')
        last = f"sh {STUB} {self.stub}" if app else f"sh {prog} x {marker or ''}"
        splits = "".join(f"{BIN} split --right -- sh {prog} x; " for _ in range(n - 2))
        self.t.send(f"{splits}{BIN} split --right -- {last}; exec sh {prog} x\r", 1.5)
        self.wire = WireClient(f"{self.dir}/run/remux.sock")
        self.wire.hello()
        self.wire.send("ListSessionTree")
        tree = next(m["SessionTree"] for m in self.wire.drain(1.0) if name_of(m) == "SessionTree")
        panes = tree["unfiled"][0]["tabs"][0]["panes"]
        ids = [p["id"] for p in panes]
        # The newest pane is the one the typed line split last, running `last`.
        self.ids = sorted(ids)
        self.t.send(b"\x1bt", 1.0)
        self.wire.send({"ViewCreate": {"name": VIEW}})
        self.vid = next(m["ViewCreated"]["id"] for m in self.wire.drain(0.8)
                        if name_of(m) == "ViewCreated")
        self.wire.send({"ViewAddCells": {"id": self.vid,
                                         "cells": [["Local", p] for p in self.ids]}})
        self.wire.send({"ViewSetLayout": {"id": self.vid, "name": layout}})
        self.wire.drain(0.8)
        if enter:
            self.enter(self.t)
            self.settle()

    def enter(self, t):
        sm_open(t)
        sm_goto_text(t, "Views")
        t.send(b"l", 0.4)
        sm_goto(t, lambda r: r.text.strip().endswith(VIEW) or f" {VIEW}" in r.text,
                f"the {VIEW} row")
        t.send(b"\r", 1.5)
        if VIEW not in t.rows_text()[-1]:
            t.dump("not in the view")
            raise SystemExit(f"{self.name}: never entered the view")

    # -- sizes ----------------------------------------------------------------

    def file(self, pane):
        return f"{self.dir}/w-{pane}"

    def size(self, pane):
        lines = [l for l in read(self.file(pane)).decode().split("\n") if l.strip()]
        return tuple(int(v) for v in lines[-1].split()) if lines else None

    def sizes(self):
        return [self.size(p) for p in self.ids]

    def settle(self, quiet=0.6, timeout=8.0):
        end = time.time() + timeout
        last, stamp = None, time.time()
        while time.time() < end:
            self.t.pump(0.1)
            now = [read(self.file(p)) for p in self.ids]
            if now != last:
                last, stamp = now, time.time()
            elif time.time() - stamp >= quiet and all(now[i] for i in self.sized()):
                return
        return

    def sized(self):
        return [i for i, p in enumerate(self.ids) if os.path.exists(self.file(p))]

    def wait_sizes(self, want, timeout=4.0):
        end = time.time() + timeout
        while time.time() < end:
            self.t.pump(0.1)
            if self.sizes() == want:
                return True
        return self.sizes() == want

    @property
    def frame(self):
        return 0 if self.style == "tmux_style" else 2

    def vband(self, i, sizes=None):
        """Screen column of the band between cell i and i+1 of a Columns View:
        the last column of cell i's rect."""
        sizes = sizes or self.sizes()
        return SIDEBAR + sum(c + self.frame for _, c in sizes[:i + 1]) - 1

    def hband(self, i, sizes=None):
        sizes = sizes or self.sizes()
        return sum(r + self.frame for r, _ in sizes[:i + 1]) - 1

    # -- logs and the wire ------------------------------------------------------

    def ratios(self):
        return self.t.log("server").count("msg=ViewSetSplitRatio")

    def focuses(self):
        return self.t.log("server").count("msg=ViewSetFocus")

    def view(self):
        """The View as the server holds it, read after a rename to the same name,
        which always broadcasts."""
        self.wire.drain(0.2)
        self.wire.send({"ViewRename": {"id": self.vid, "name": VIEW}})
        lists = view_lists(self.wire.drain(0.8))
        return next(v for v in lists[-1] if v["id"] == self.vid)

    def send(self, s, t=0.05):
        if isinstance(s, list):
            for chunk in s:
                self.t.send("".join(chunk).encode(), 0.02)
            self.t.pump(t)
            return
        self.t.send(s.encode(), t)

    def drag(self, at, to, axis="x", t=1.2):
        x0, y0 = at
        if axis == "x":
            step = 1 if to > x0 else -1
            path = [motion(x, y0) for x in range(x0 + step, to + step, step)]
            end = (to, y0)
        else:
            step = 1 if to > y0 else -1
            path = [motion(x0, y) for y in range(y0 + step, to + step, step)]
            end = (x0, to)
        self.send(press(x0, y0))
        self.send("".join(path) + release(*end), t)

    def check(self, ok, what):
        print(("  ok   " if ok else "  FAIL ") + what)
        if not ok:
            self.fails.append(what)

    def finish(self, extra_logs=()):
        alive = self.t.alive()
        logs = self.t.log("client") + self.t.log("server") + "".join(extra_logs)
        self.check(alive, "the client is alive")
        self.check("panicked at" not in logs, "no panic in the logs")
        self.wire.close()
        self.t.kill()
        if self.fails:
            print(f"FAIL {self.name}")
            return False
        print(f"PASS {self.name}")
        return True


def moved(sizes, i, d, axis="x"):
    """`sizes` with cell i grown by d and cell i+1 shrunk by d."""
    out = list(sizes)
    k = 1 if axis == "x" else 0
    a, b = list(out[i]), list(out[i + 1])
    a[k] += d
    b[k] -= d
    out[i], out[i + 1] = tuple(a), tuple(b)
    return out


def split_case(name, layout, style, axis, d, n=2, i=0, cols=COLS):
    r = Rig(name, n=n, layout=layout, style=style, cols=cols)
    before = r.sizes()
    want = moved(before, i, d, axis)
    n0 = r.ratios()
    if axis == "x":
        x = r.vband(i)
        r.drag((x, 5), x + d)
    else:
        y = r.hband(i)
        r.drag((SIDEBAR + 10, y), y + d, axis="y")
    ok = r.wait_sizes(want)
    r.check(ok, f"{name}: cells {before} -> {r.sizes()}, wanted {want}")
    r.check(r.ratios() > n0, f"{name}: ViewSetSplitRatio reached the local server")
    r.check(VIEW in r.t.rows_text()[-1], f"{name}: still in the view")
    return r.finish()


def vertical():
    return split_case("vertical", "columns", "zellij_style", "x", 7, cols=WIDE)


def horizontal():
    return split_case("horizontal", "rows", "zellij_style", "y", 5)


def zellij():
    return split_case("zellij", "columns", "zellij_style", "x", -6)


def tmux():
    ok = split_case("tmux", "columns", "tmux_style", "x", 7)
    return split_case("tmux_rows", "rows", "tmux_style", "y", -4) and ok


def middle():
    r = Rig("middle", n=3, layout="columns", cols=WIDE)
    before = r.sizes()
    # 6 columns of a 187-column split: 3.2 %, which no whole percent lands on.
    want = moved(before, 1, 6)
    x = r.vband(1)
    r.drag((x, 5), x + 6)
    ok = r.wait_sizes(want)
    r.check(ok, f"middle: cells {before} -> {r.sizes()}, wanted {want}")
    r.check(r.sizes()[0] == before[0], "middle: the first cell kept its size")
    tree = r.view()["custom_tree"]
    r.check(tree is not None and "Split" in tree["Split"]["second"],
            f"middle: the View is custom with an inner split: {tree}")
    return r.finish()


def click_only():
    r = Rig("click_only")
    before = r.sizes()
    view = r.view()
    n0, f0 = r.ratios(), r.focuses()
    lines0 = [len(read(r.file(p)).splitlines()) for p in r.ids]
    x = r.vband(0)
    r.send(press(x, 5) + release(x, 5), 1.2)
    r.check(r.ratios() == n0, "click_only: no ViewSetSplitRatio")
    r.check(r.focuses() == f0, "click_only: no ViewSetFocus")
    lines = [len(read(r.file(p)).splitlines()) for p in r.ids]
    r.check(lines == lines0 and r.sizes() == before, f"click_only: no size change {lines0} -> {lines}")
    after = r.view()
    r.check(after["custom_tree"] == view["custom_tree"] and after["focused"] == view["focused"],
            "click_only: the View is unchanged")
    return r.finish()


def along():
    """A drag along the divider leaves the boundary where it is: nothing is
    sent, so the automatic View is not ejected to a custom one."""
    r = Rig("along")
    before = r.sizes()
    n0 = r.ratios()
    x = r.vband(0)
    r.drag((x, 5), 12, axis="y")
    r.t.pump(0.5)
    r.check(r.ratios() == n0, "along: no ViewSetSplitRatio")
    r.check(r.view()["custom_tree"] is None, "along: the View is still automatic")
    r.check(r.sizes() == before, "along: nothing resized")
    return r.finish()


def back():
    """Out five columns and released back on the press column with no motion
    there: the release's own position is applied, so the cells end where they
    began. Once a ratio was sent the View stays custom, at the same sizes."""
    r = Rig("back")
    before = r.sizes()
    n0 = r.ratios()
    x = r.vband(0)
    r.send(press(x, 5))
    r.send("".join(motion(xx, 5) for xx in range(x + 1, x + 6)) + release(x, 5), 1.2)
    r.check(r.wait_sizes(before), f"back: cells {before} -> {r.sizes()}")
    sent = r.ratios() - n0
    r.check(sent >= 2, f"back: {sent} ViewSetSplitRatio, wanted the way out and the release")
    # The log line is written on receipt; only the View says a ratio was applied.
    r.check(r.view()["custom_tree"] is not None, "back: the server applied a ratio (custom)")
    return r.finish()


def coalesce():
    r = Rig("coalesce")
    before = r.sizes()
    x = r.vband(0)
    n0 = r.ratios()
    events = []
    pos = x
    for k in range(40):
        pos = x + (1 if k % 2 else 2) + k // 4
        events.append(motion(pos, 5))
    events.append(release(pos, 5))
    chunks = [events[i:i + 20] for i in range(0, len(events), 20)]
    t0 = time.time()
    r.send(press(x, 5))
    for chunk in chunks:
        r.t.child.send("".join(chunk).encode())
    dur = time.time() - t0
    r.t.pump(0.05)
    want = moved(before, 0, pos - x)
    ok = r.wait_sizes(want)
    sent = r.ratios() - n0
    bound = math.ceil(dur / 0.040) + 2
    r.check(ok, f"coalesce: cells {before} -> {r.sizes()}, wanted {want}")
    r.check(1 <= sent <= bound, f"coalesce: {sent} sends for 40 motions in {dur * 1000:.0f} ms "
                                f"(bound {bound})")
    return r.finish()


def trailing():
    r = Rig("trailing")
    before = r.sizes()
    x = r.vband(0)
    r.send(press(x, 5))
    r.send(motion(x + 3, 5) + motion(x + 5, 5), 0.0)
    want = moved(before, 0, 5)
    ok = r.wait_sizes(want, timeout=0.6)
    r.check(ok, f"trailing: held still, cells {before} -> {r.sizes()}, wanted {want}")
    r.send(release(x + 5, 5), 0.8)
    r.check(r.sizes() == want, "trailing: the release changed nothing more")
    return r.finish()


def no_focus():
    r = Rig("no_focus", n=3)
    cells = r.view()["cells"]
    r.wire.send({"ViewSetFocus": {"id": r.vid, "cell_id": cells[0]["id"]}})
    r.wire.drain(0.5)
    r.t.pump(0.5)
    f0 = r.focuses()
    before = r.sizes()
    x = r.vband(1)
    r.drag((x, 5), x + 4)
    r.check(r.wait_sizes(moved(before, 1, 4)), f"no_focus: resized {before} -> {r.sizes()}")
    r.check(r.view()["focused"] == 0, "no_focus: focus stayed on the first cell")
    r.check(r.focuses() == f0, "no_focus: no ViewSetFocus from the client")
    return r.finish()


def app():
    """The stub runs in the RIGHT cell. The press is on its left frame line,
    the band's second column in zellij style, so the cell under the press is
    the stub's: a press there must not reach it."""
    r = Rig("app", app=True)
    if not wait_ready(r):
        return r.finish()
    stub0 = read(r.stub)
    left = r.size(r.ids[0])
    x = SIDEBAR + left[1] + 2
    n0 = r.ratios()
    r.drag((x, 5), x + 3)
    r.t.pump(0.8)
    r.check(r.ratios() > n0, "app: the border drag resized")
    r.check(not ANY_REPORT.search(read(r.stub)[len(stub0):]), "app: the stub got no report")
    right_content = x + 3 + 3
    r.send(press(right_content, 6) + release(right_content, 6), 1.0)
    got = read(r.stub)[len(stub0):]
    r.check(ANY_REPORT.search(got) is not None, f"app: a press inside reaches the stub: {got!r}")
    return r.finish()


def wait_ready(r):
    end = time.time() + 6
    while time.time() < end:
        r.t.pump(0.2)
        if os.path.exists(r.stub):
            return True
    r.check(False, "the stub never started")
    return False


def selection():
    r = Rig("selection", marker="SEL%s\\\\n")
    before = r.sizes()
    # The marker is assembled by printf from `SEL%s` and the cell's `x`.
    row = next((y for y, line in enumerate(r.t.cell_rows()) if "SELx" in line[SIDEBAR:]), None)
    if row is None:
        r.t.dump("no marker")
        r.check(False, "selection: the marker is on screen")
        return r.finish()
    col = r.t.cell_rows()[row].index("SELx", SIDEBAR)
    x = r.vband(0)
    r.check(col == x + 2, f"selection: the marker starts one column past the band ({col} vs {x + 2})")
    n0 = r.ratios()
    r.drag((col, row), col + 3)
    r.t.pump(0.8)
    r.check(r.ratios() == n0, "selection: no ViewSetSplitRatio")
    r.check(r.sizes() == before, "selection: nothing resized")
    r.check(any("SELx" in y for y in r.t.yanks()), f"selection: yanked {r.t.yanks()}")
    return r.finish()


def float_():
    r = Rig("float", n=3)
    before = r.sizes()
    cells = r.view()["cells"]
    r.wire.send({"ViewSetFocus": {"id": r.vid, "cell_id": cells[1]["id"]}})
    r.wire.send({"ViewToggleZoom": {"id": r.vid, "mode": "float"}})
    r.wire.drain(0.5)
    r.settle()
    r.check(r.view()["zoomed"], "float: the middle cell is floated")
    n0 = r.ratios()
    x = r.vband(0, before)
    r.drag((x, 5), x + 4)
    r.t.pump(0.5)
    r.check(not r.view()["zoomed"], "float: the press ended the float")
    r.check(r.wait_sizes(before), f"float: every cell back to its tile {before}, got {r.sizes()}")
    r.check(r.ratios() == n0, "float: the press that ended it sent no ViewSetSplitRatio")
    r.drag((x, 5), x + 4)
    # The root split of three columns: the first cell grows by exactly 4 and
    # the other two share the loss.
    rest = sum(c for _, c in before[1:]) - 4
    grown = lambda: (r.sizes()[0][1] == before[0][1] + 4
                     and sum(c for _, c in r.sizes()[1:]) == rest)
    end = time.time() + 4
    while not grown() and time.time() < end:
        r.t.pump(0.1)
    r.check(grown() and r.ratios() > n0, f"float: the next press drags {before} -> {r.sizes()}")
    return r.finish()


def no_gesture(name, msg):
    r = Rig(name, n=2)
    before = r.sizes()
    x = r.vband(0, before)
    r.wire.send(msg(r))
    r.wire.drain(0.5)
    r.settle()
    n0 = r.ratios()
    r.drag((x, 5), x + 4)
    r.t.pump(0.5)
    r.check(r.ratios() == n0, f"{name}: no ViewSetSplitRatio")
    r.check("view drag: start" not in r.t.log("client"), f"{name}: no gesture started")
    return r.finish()


def fullscreen():
    return no_gesture("fullscreen", lambda r: {"ViewToggleZoom": {"id": r.vid, "mode": "fullscreen"}})


def monocle():
    return no_gesture("monocle", lambda r: {"ViewSetLayout": {"id": r.vid, "name": "monocle"}})


def gate():
    r = Rig("gate")
    before = r.sizes()
    x = r.vband(0)
    sm_open(r.t)
    n0 = r.ratios()
    r.drag((x, 5), x + 4)
    r.t.pump(0.5)
    r.check(r.ratios() == n0, "gate: no ViewSetSplitRatio under the session manager")
    r.check("view drag: start" not in r.t.log("client"), "gate: no gesture started")
    r.t.send(b"\x1b", 0.8)
    r.check(r.sizes() == before, "gate: nothing resized")
    return r.finish()


def view_changed():
    r = Rig("view_changed")
    before = r.sizes()
    x = r.vband(0)
    cells = r.view()["cells"]
    r.send(press(x, 5))
    r.send(motion(x + 2, 5), 0.5)
    n1 = r.ratios()
    r.wire.send({"ViewRemoveCell": {"id": r.vid, "cell_id": cells[1]["id"]}})
    r.wire.drain(0.5)
    r.t.pump(0.5)
    r.send("".join(motion(xx, 5) for xx in range(x + 3, x + 9)) + release(x + 8, 5), 0.8)
    r.check(r.ratios() == n1, f"view_changed: nothing sent after the cell went ({n1} -> {r.ratios()})")
    r.check("view drag: end (target gone)" in r.t.log("client"), "view_changed: the gesture ended")
    r.wire.send({"ViewAddCells": {"id": r.vid, "cells": [["Local", r.ids[1]]]}})
    r.wire.drain(0.5)
    r.settle()
    now = r.sizes()
    x = r.vband(0, now)
    r.drag((x, 5), x - 3)
    r.check(r.wait_sizes(moved(now, 0, -3)), f"view_changed: a later drag works {now} -> {r.sizes()}")
    return r.finish()


def two_terminals():
    r = Rig("two_terminals", rundir=run_dir("rmx-vdrag-2"))
    t2 = Tui(r.dir, cols=COLS - 14, rows=ROWS - 4)
    t2.attach(r.t.env)
    r.enter(t2)
    r.settle()
    before = r.sizes()

    def border(t):
        row = t.cell_rows()[5]
        return next((x for x in range(SIDEBAR + 1, len(row)) if row[x] == "│"), None)

    b0 = border(t2)
    # The cells' panes are sized to the smaller terminal, so this terminal's
    # divider is read off its own screen, not from `stty size`.
    x = border(r.t)
    r.drag((x, 5), x + 6)
    r.settle()
    after = r.sizes()
    t2.pump(0.5)
    b1 = border(t2)
    r.check(after[0][1] > before[0][1] and after[1][1] < before[1][1],
            f"two_terminals: cells re-laid {before} -> {after}")
    r.check(b0 is not None and b1 is not None and b1 > b0,
            f"two_terminals: the second terminal's divider moved {b0} -> {b1}")
    r.check(t2.alive(), "two_terminals: the second client is alive")
    t2.child.terminate(force=True)
    return r.finish()


REMOTE = run_dir("rmx-vdrag-r")


def start_remote():
    shutil.rmtree(REMOTE, ignore_errors=True)
    for d in ("run", "state", "data", "config", "home", "bin"):
        os.makedirs(f"{REMOTE}/{d}", mode=0o700, exist_ok=True)
    env = {"XDG_RUNTIME_DIR": f"{REMOTE}/run", "XDG_STATE_HOME": f"{REMOTE}/state",
           "XDG_DATA_HOME": f"{REMOTE}/data", "XDG_CONFIG_HOME": f"{REMOTE}/config",
           "HOME": f"{REMOTE}/home"}
    with open(f"{REMOTE}/bin/ssh", "w") as f:
        f.write("#!/bin/sh\n" + "".join(f"export {k}={v}\n" for k, v in env.items())
                + f"echo $$ >> {relay_pids()}\nexec {BIN} relay\n")
    os.chmod(f"{REMOTE}/bin/ssh", 0o755)
    proc = subprocess.Popen([BIN, "server"], env={**os.environ, **env, "SHELL": "/bin/sh",
                                                   "ENV": "/dev/null", "TERM": "xterm-256color"},
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    sock = f"{REMOTE}/run/remux.sock"
    for _ in range(200):
        if os.path.exists(sock):
            break
        time.sleep(0.05)
    time.sleep(0.3)
    w = WireClient(sock)
    w.hello()
    w.send({"CreateSession": {"name": "rbox", "folder": None}})
    w.drain(0.5)
    w.close()
    return proc


def remote_fg():
    proc = start_remote()
    extra = '\n[remotes.mini]\nssh = "whatever"\nremux_path = "remux"\nauto_connect = true\n'
    r = Rig("remote_fg", extra_cfg=extra, enter=False,
            extra_env={"PATH": f"{REMOTE}/bin:" + os.environ.get("PATH", "")})
    rlog = f"{REMOTE}/state/remux/server.log"
    try:
        t = r.t
        sm_open(t)
        sm_goto(t, lambda row: row.depth == 0 and "mini" in row.text, "the mini server node")
        t.send(b"l", 0.9)
        sm_goto_text(t, "rbox")
        t.send(b"\r", 1.5)
        r.check("rbox" in t.rows_text()[-1], "remote_fg: the remote session is the foreground")
        r.enter(t)
        r.settle()
        before = r.sizes()
        x = r.vband(0)
        n0 = r.ratios()
        r.drag((x, 5), x + 5)
        r.check(r.wait_sizes(moved(before, 0, 5)), f"remote_fg: resized {before} -> {r.sizes()}")
        r.check(r.ratios() > n0, "remote_fg: ViewSetSplitRatio reached the LOCAL server")
        remote = read(rlog).decode()
        r.check('msg=Attach { session_name: "rbox" }' in remote, "remote_fg: attached to the remote")
        r.check("ViewSetSplitRatio" not in remote, "remote_fg: nothing reached the remote server")
    finally:
        proc.terminate()
        try:
            proc.wait(5)
        except Exception:
            proc.kill()
    return r.finish(extra_logs=[read(rlog).decode()])


CASES = {
    "vertical": vertical,
    "horizontal": horizontal,
    "zellij": zellij,
    "tmux": tmux,
    "middle": middle,
    "click_only": click_only,
    "along": along,
    "back": back,
    "coalesce": coalesce,
    "trailing": trailing,
    "no_focus": no_focus,
    "app": app,
    "selection": selection,
    "float": float_,
    "fullscreen": fullscreen,
    "monocle": monocle,
    "two_terminals": two_terminals,
    "remote_fg": remote_fg,
    "gate": gate,
    "view_changed": view_changed,
}


def main():
    names = sys.argv[1:] or list(CASES)
    unknown = [n for n in names if n not in CASES]
    if unknown:
        raise SystemExit(f"unknown case(s) {unknown}; cases: {list(CASES)}")
    failed = [n for n in names if not CASES[n]()]
    print(f"{len(names) - len(failed)}/{len(names)} cases passed")
    if failed:
        print("failed:", " ".join(failed))
        sys.exit(1)


if __name__ == "__main__":
    main()
