#!/usr/bin/env python3
"""Drag a sidebar's inner edge to resize it, and a rule to re-share two panels.

Spec: SPEC-sidebar-drag-resize.md. The client lays the sidebar out on every
motion event, sends the server a `Resize` at most every 40 ms with a trailing
send, and writes `sidebar.json` once, on release.

Evidence the rendering cannot fake:
  - the content size, read from `stty size` printed by the pane's own shell
    through an assembled marker (`SZ<n>:` never appears in the typed line), so
    it proves the server received the matching `Resize` and resized the PTY;
  - `sidebar.json`, read from disk;
  - the number of `msg=Resize {` lines in `server.log`, counted from a
    baseline taken just before the gesture;
  - each panel's position, from the row its header text is drawn on.

Layout, 140x40, zellij style (0-based screen cells):
  left   bar x 0..29, two placeholder panels, inner edge x=29, rule y=19
  right  bar x 120..139, inner edge x=120
  bottom bar y 31..38 between the verticals, inner edge y=31

Run from the repo root:
    python3 tests/pty/sidebar_drag_resize.py [case ...]
Run dirs: rmx-sbdrag, and rmx-sbdrag-v for the View case.
"""
import json
import math
import os
import re
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from pty_harness import Tui, sm_compose_view, sm_open  # noqa: E402
from rundirs import run_dir  # noqa: E402

COLS, ROWS = 140, 40
LEFT_EDGE, RIGHT_EDGE, BOTTOM_EDGE, LEFT_RULE = 29, 120, 31, 19

CFG = """
[keybindings.command]
"Alt-9" = "ResizeUp 1"
"Alt-0" = "ResizeDown 1"

[[sidebar]]
edge = "left"
size = 30
visible = true
  [[sidebar.panel]]
  plugin = "placeholder"
  [[sidebar.panel]]
  plugin = "placeholder"

[[sidebar]]
edge = "right"
size = 20
visible = true
  [[sidebar.panel]]
  plugin = "placeholder"

[[sidebar]]
edge = "bottom"
size = 8
visible = true
  [[sidebar.panel]]
  plugin = "placeholder"
"""

CFG_VIEW = """
[[sidebar]]
edge = "left"
size = 30
visible = true
  [[sidebar.panel]]
  plugin = "placeholder"
"""


def press(x, y):
    return f"\x1b[<0;{x + 1};{y + 1}M"


def motion(x, y):
    return f"\x1b[<32;{x + 1};{y + 1}M"


def release(x, y):
    return f"\x1b[<0;{x + 1};{y + 1}m"


def hover(x, y):
    """Motion with no button down, as any-motion tracking reports it."""
    return f"\x1b[<35;{x + 1};{y + 1}M"


def burst(events):
    """Events written back to back, in writes of at most 20. After one write of
    110 motion reports and a release (1262 bytes, all written), the client
    handled the release only when one more input byte arrived: the tail of a
    large write waits in the client's input reader."""
    events = list(events)
    return [events[i:i + 20] for i in range(0, len(events), 20)]


class Case:
    def __init__(self, name, cfg=CFG, rundir="rmx-sbdrag"):
        self.name = name
        self.t = Tui(run_dir(rundir), cols=COLS, rows=ROWS, config=cfg).start()
        self.t.pump(1.5)
        self.fails = []
        self.tag = 0

    def check(self, ok, what):
        if not ok:
            self.fails.append(what)

    def size(self):
        """(rows, cols) as the focused pane's shell reports them."""
        self.tag += 1
        tag = self.tag
        self.t.send(f"printf 'SZ%s:%s:\\n' {tag} \"$(stty size)\"\r", 0.3)
        pat = re.compile(rf"SZ{tag}:(\d+) (\d+):")
        end = time.time() + 4
        while time.time() < end:
            for row in self.t.rows_text():
                for m in pat.finditer(row):
                    return int(m.group(1)), int(m.group(2))
            self.t.pump(0.2)
        self.check(False, f"the shell never printed SZ{tag}")
        return (-1, -1)

    def resizes(self):
        return len(re.findall(r"msg=Resize \{ cols: \d+, rows: \d+ \}", self.t.log("server")))

    def json_path(self):
        return f"{self.t.rundir}/state/remux/sidebar.json"

    def json_mtime(self):
        p = self.json_path()
        return os.stat(p).st_mtime_ns if os.path.exists(p) else None

    def json_bytes(self):
        p = self.json_path()
        return open(p, "rb").read() if os.path.exists(p) else None

    def bar(self, edge):
        raw = self.json_bytes()
        if raw is None:
            self.check(False, "sidebar.json was never written")
            return {"size": None, "weights": []}
        return next(b for b in json.loads(raw)["bars"] if b["edge"] == edge)

    def headers(self, x0, x1):
        """Screen rows where a placeholder header is drawn between x0 and x1."""
        return [y for y, row in enumerate(self.t.cell_rows()) if "placeh" in row[x0:x1]]

    def drag_end_lines(self):
        return [l for l in self.t.log("client").splitlines() if "sidebar drag: end" in l]

    def send(self, s, t=0.05):
        if isinstance(s, list):
            for chunk in s:
                self.t.send("".join(chunk).encode(), 0.02)
            self.t.pump(t)
            return
        self.t.send(s.encode(), t)

    def finish(self):
        alive = self.t.alive()
        logs = self.t.log("client") + self.t.log("server")
        self.check(alive, "the client died")
        self.check("panicked at" not in logs, "a panic in the logs")
        self.t.kill()
        if self.fails:
            print(f"FAIL {self.name}")
            for f in self.fails:
                print(f"  - {f}")
            return False
        print(f"PASS {self.name}")
        return True


def edge_case(name, edge, at, to, axis, delta):
    c = Case(name)
    base = c.size()
    n0 = c.resizes()
    x0, y0 = at
    c.send(press(x0, y0))
    steps = [to[0] if axis == "x" else x0, to[1] if axis == "y" else y0]
    # Every motion and the release in ONE write: the last motions fall inside
    # one interval, so the final size reaches the server only through the
    # send owed at release.
    path = []
    if axis == "x":
        step = 1 if to[0] > x0 else -1
        path = [motion(x, y0) for x in range(x0 + step, to[0] + step, step)]
    else:
        step = 1 if to[1] > y0 else -1
        path = [motion(x0, y) for y in range(y0 + step, to[1] + step, step)]
    c.send("".join(path) + release(*steps), 1.2)
    rows, cols = c.size()
    if axis == "x":
        c.check(cols == base[1] - delta, f"cols {base[1]} -> {cols}, wanted {base[1] - delta}")
        c.check(rows == base[0], f"rows changed {base[0]} -> {rows}")
    else:
        c.check(rows == base[0] - delta, f"rows {base[0]} -> {rows}, wanted {base[0] - delta}")
        c.check(cols == base[1], f"cols changed {base[1]} -> {cols}")
    c.check(c.resizes() > n0, "no Resize reached the server")
    want = {"left": 30, "right": 20, "bottom": 8}[edge] + delta
    c.check(c.bar(edge)["size"] == want, f"sidebar.json {edge} size {c.bar(edge)['size']}, wanted {want}")
    return c.finish()


def left_edge():
    return edge_case("left_edge", "left", (LEFT_EDGE, 5), (LEFT_EDGE + 8, 5), "x", 8)


def right_edge():
    return edge_case("right_edge", "right", (RIGHT_EDGE, 5), (RIGHT_EDGE - 8, 5), "x", 8)


def bottom_edge():
    return edge_case("bottom_edge", "bottom", (60, BOTTOM_EDGE), (60, BOTTOM_EDGE - 4), "y", 4)


def shrink_clamp():
    c = Case("shrink_clamp")
    base = c.size()
    c.send(press(LEFT_EDGE, 5))
    c.send("".join(motion(x, 5) for x in range(LEFT_EDGE - 1, -1, -1)) + release(0, 5), 1.2)
    size = c.bar("left")["size"]
    # The placeholder needs 8 columns, and the zellij box takes one each side.
    c.check(size == 10, f"left size {size}, wanted the minimum 10")
    c.check(len(c.headers(0, size)) == 2, f"a left panel vanished: headers {c.headers(0, size)}")
    rows, cols = c.size()
    c.check(cols == base[1] + 30 - size, f"cols {base[1]} -> {cols}")
    return c.finish()


def grow_clamp():
    """Dragging far past the room left stops where the content keeps its
    minimum, without force-hiding the right sidebar on the way."""
    c = Case("grow_clamp")
    hides = c.t.log("client").count("force-hiding")
    c.send(press(LEFT_EDGE, 5))
    c.send(burst(motion(x, 5) for x in range(LEFT_EDGE + 1, COLS)), 0.3)
    c.send(release(COLS - 1, 5), 1.2)
    size = c.bar("left")["size"]
    c.check(size == COLS - 20 - 20, f"left size {size}, wanted {COLS - 40}")
    c.check(c.bar("right")["size"] == 20, "the right sidebar changed")
    c.check(c.headers(RIGHT_EDGE, COLS) != [], "the right sidebar vanished")
    added = c.t.log("client").count("force-hiding") - hides
    c.check(added == 0, f"{added} force-hiding lines logged during the drag")
    return c.finish()


CFG_VANISH = """
[[sidebar]]
edge = "left"
size = 30
visible = true
  [[sidebar.panel]]
  plugin = "placeholder"

[[sidebar]]
edge = "bottom"
size = 8
visible = true
  [[sidebar.panel]]
  plugin = "placeholder"
  [[sidebar.panel]]
  plugin = "placeholder"
  [[sidebar.panel]]
  plugin = "placeholder"
"""


def vanish_clamp():
    """Growing the left sidebar narrows the bottom one, whose three panels need
    8 columns each plus two rules and the box: 28. The drag stops there rather
    than drop a bottom panel, though the content minimum would allow more."""
    c = Case("vanish_clamp", cfg=CFG_VANISH)
    before = max(r[30:].count("idle 0") for r in c.t.cell_rows())
    c.check(before == 3, f"{before} bottom panels drawn before the drag")
    c.send(press(LEFT_EDGE, 5))
    c.send(burst(motion(x, 5) for x in range(LEFT_EDGE + 1, COLS)), 0.3)
    c.send(release(COLS - 1, 5), 1.2)
    size = c.bar("left")["size"]
    c.check(size == COLS - 28, f"left size {size}, wanted {COLS - 28}")
    found = max(r[size:].count("idle 0") for r in c.t.cell_rows())
    c.check(found == 3, f"{found} bottom panels drawn after the drag, wanted 3")
    return c.finish()


def vanish_jump():
    """One motion straight past the vanish bound lands on the bound."""
    c = Case("vanish_jump", cfg=CFG_VANISH)
    c.send(press(LEFT_EDGE, 5))
    c.send(motion(COLS - 1, 5) + release(COLS - 1, 5), 1.2)
    size = c.bar("left")["size"]
    c.check(size == COLS - 28, f"left size {size}, wanted {COLS - 28}")
    found = max(r[size:].count("idle 0") for r in c.t.cell_rows())
    c.check(found == 3, f"{found} bottom panels drawn after the drag, wanted 3")
    return c.finish()


def save_on_release():
    c = Case("save_on_release")
    before = c.json_bytes()
    c.send(press(LEFT_EDGE, 5))
    c.send("".join(motion(x, 5) for x in range(LEFT_EDGE + 1, LEFT_EDGE + 9)), 0.6)
    held = c.json_bytes()
    c.check(held == before, "sidebar.json changed while the button was held")
    c.send(release(LEFT_EDGE + 8, 5), 1.0)
    c.check(c.json_bytes() != before, "sidebar.json did not change on release")
    c.check(c.bar("left")["size"] == 38, f"left size {c.bar('left')['size']}")
    return c.finish()


def coalesce():
    c = Case("coalesce")
    base = c.size()
    n0 = c.resizes()
    ends = len(c.drag_end_lines())
    t0 = time.time()
    c.send(press(LEFT_EDGE, 5), 0)
    c.send("".join(motion(x, 5) for x in range(LEFT_EDGE + 1, LEFT_EDGE + 41)) + release(LEFT_EDGE + 40, 5), 0)
    while len(c.drag_end_lines()) == ends and time.time() - t0 < 10:
        c.t.pump(0.02)
    duration = time.time() - t0
    sent = c.resizes() - n0
    bound = math.ceil(duration / 0.040) + 2
    c.check(sent <= bound, f"{sent} Resize lines for a {duration:.3f}s gesture, bound {bound}")
    c.check(sent <= 20, f"{sent} Resize lines for 40 motion events")
    c.check(sent >= 1, "no Resize at all")
    rows, cols = c.size()
    c.check(cols == base[1] - 40, f"cols {base[1]} -> {cols}, wanted {base[1] - 40}")
    print(f"  coalesce: {sent} Resize for 40 motions in {duration:.3f}s (bound {bound})")
    # Back again with every other column missing, as a terminal that coalesces
    # motion events would report it. Absolute sizing lands on the last
    # position whatever was skipped.
    x = LEFT_EDGE + 40
    c.send(press(x, 5))
    c.send("".join(motion(xx, 5) for xx in range(x - 2, LEFT_EDGE - 1, -2)) + release(LEFT_EDGE, 5), 1.2)
    rows, cols = c.size()
    c.check(cols == base[1], f"after the sparse drag back cols {cols}, wanted {base[1]}")
    c.check(c.bar("left")["size"] == 30, f"left size {c.bar('left')['size']}, wanted 30")
    return c.finish()


def trailing():
    c = Case("trailing")
    base = c.size()
    before = c.json_bytes()
    c.send(press(LEFT_EDGE, 5))
    # The first motion is sent at once; the second falls inside the interval
    # and only the trailing deadline can deliver it.
    c.send(motion(LEFT_EDGE + 2, 5) + motion(LEFT_EDGE + 6, 5), 0.3)
    rows, cols = c.size()
    c.check(cols == base[1] - 6, f"held: cols {base[1]} -> {cols}, wanted {base[1] - 6}")
    c.check(c.json_bytes() == before, "sidebar.json changed while held")
    c.send(release(LEFT_EDGE + 6, 5), 1.0)
    c.check(c.bar("left")["size"] == 36, f"left size {c.bar('left')['size']}")
    return c.finish()


def click_only():
    c = Case("click_only")
    c.send(press(LEFT_EDGE, 5))
    c.send(motion(LEFT_EDGE + 4, 5) + release(LEFT_EDGE + 4, 5), 1.0)
    c.check(c.bar("left")["size"] == 34, "the set-up drag did not save")
    base = c.size()
    mtime = c.json_mtime()
    raw = c.json_bytes()
    n0 = c.resizes()
    edge = LEFT_EDGE + 4
    c.send(press(edge, 5) + release(edge, 5), 1.0)
    c.check(c.json_mtime() == mtime, "sidebar.json was rewritten")
    c.check(c.json_bytes() == raw, "sidebar.json changed")
    c.check(c.resizes() == n0, f"{c.resizes() - n0} Resize sent for a click")
    c.check(c.size() == base, "the content size changed")
    c.check(len(c.drag_end_lines()) == 2, "the click did not start a gesture at all")
    return c.finish()


def rule():
    c = Case("rule")
    base = c.size()
    n0 = c.resizes()
    hs = c.headers(0, LEFT_EDGE)
    c.check(hs == [1, LEFT_RULE + 1], f"headers before {hs}")
    before = c.json_bytes()
    c.send(press(5, LEFT_RULE))
    c.send("".join(motion(5, y) for y in range(LEFT_RULE + 1, LEFT_RULE + 6)), 0.5)
    hs = c.headers(0, LEFT_EDGE)
    c.check(hs == [1, LEFT_RULE + 6], f"headers while held {hs}, wanted [1, {LEFT_RULE + 6}]")
    c.check(c.json_bytes() == before, "sidebar.json changed while held")
    c.send(release(5, LEFT_RULE + 5), 1.0)
    hs = c.headers(0, LEFT_EDGE)
    c.check(hs == [1, LEFT_RULE + 6], f"headers after {hs}")
    c.check(c.resizes() == n0, f"{c.resizes() - n0} Resize sent for a rule drag")
    c.check(c.size() == base, "the content size changed")
    w = c.bar("left")["weights"]
    c.check(w != [1, 1] and len(w) == 2 and w[0] > w[1], f"weights {w}")
    return c.finish()


CFG_THREE = """
[[sidebar]]
edge = "left"
size = 30
visible = true
  [[sidebar.panel]]
  plugin = "placeholder"
  [[sidebar.panel]]
  plugin = "placeholder"
  [[sidebar.panel]]
  plugin = "placeholder"
"""


def rule_three():
    """With a third panel the rescale is what keeps it in place: the two
    dragged panels' weights become cell counts, and a third panel still at
    weight 1 would be squeezed out by them."""
    c = Case("rule_three", cfg=CFG_THREE)
    hs = c.headers(0, LEFT_EDGE)
    c.check(len(hs) == 3, f"headers before {hs}")
    if len(hs) == 3:
        rule_y = hs[1] - 1
        c.send(press(5, rule_y))
        c.send("".join(motion(5, y) for y in range(rule_y + 1, rule_y + 4)) + release(5, rule_y + 3), 1.0)
        after = c.headers(0, LEFT_EDGE)
        want = [hs[0], hs[1] + 3, hs[2]]
        c.check(after == want, f"headers after {after}, wanted {want}")
    return c.finish()


def rule_click():
    c = Case("rule_click")
    hs = c.headers(0, LEFT_EDGE)
    c.send(press(5, LEFT_RULE) + release(5, LEFT_RULE), 1.0)
    c.check(c.headers(0, LEFT_EDGE) == hs, "a header moved")
    c.check(c.json_bytes() is None, "sidebar.json was written for a click")
    c.check(len(c.drag_end_lines()) == 1, "the click did not start a gesture at all")
    return c.finish()


def rule_clamp():
    c = Case("rule_clamp")
    c.send(press(5, LEFT_RULE))
    c.send("".join(motion(5, y) for y in range(LEFT_RULE + 1, ROWS)), 0.5)
    hs = c.headers(0, LEFT_EDGE)
    c.check(len(hs) == 2, f"a panel vanished going down: headers {hs}")
    c.check(hs[-1:] == [36], f"the lower panel did not stop at its 2-row minimum: {hs}")
    c.send("".join(motion(5, y) for y in range(ROWS - 2, -1, -1)), 0.5)
    hs = c.headers(0, LEFT_EDGE)
    c.check(len(hs) == 2, f"a panel vanished going up: headers {hs}")
    c.check(hs[-1:] == [4], f"the upper panel did not stop at its 2-row minimum: {hs}")
    c.send(release(5, 0), 1.0)
    c.check(len(c.headers(0, LEFT_EDGE)) == 2, "a panel vanished on release")
    return c.finish()


def panel_untouched():
    c = Case("panel_untouched")
    base = c.size()
    n0 = c.resizes()
    c.send(press(5, 5))
    c.send("".join(motion(x, 5) for x in range(6, 50)) + release(49, 5), 1.0)
    c.check(c.json_bytes() is None, "sidebar.json was written")
    c.check(c.resizes() == n0, "a Resize was sent")
    c.check(c.drag_end_lines() == [], "a resize gesture started")
    c.send("\x1b[<0;80;12M\x1b[<0;80;12m", 0.5)
    c.check(c.size() == base, "the content size changed")
    return c.finish()


def content_untouched():
    c = Case("content_untouched")
    base = c.size()
    c.send(press(60, 10))
    c.send("".join(motion(x, 10) for x in range(59, 10, -1)) + release(10, 10), 1.0)
    c.check(c.json_bytes() is None, "sidebar.json was written")
    c.check(c.drag_end_lines() == [], "a resize gesture started")
    c.check(c.size() == base, "the content size changed")
    return c.finish()


def gate():
    c = Case("gate")
    base = c.size()
    sm_open(c.t)
    c.check(c.t.has("Session Manager"), "the session manager did not open")
    c.send(press(LEFT_EDGE, 5))
    c.send("".join(motion(x, 5) for x in range(LEFT_EDGE + 1, LEFT_EDGE + 9)) + release(LEFT_EDGE + 8, 5), 1.0)
    c.check(c.drag_end_lines() == [], "a resize gesture started under the overlay")
    c.send("\x1b", 0.6)
    if c.t.has("Session Manager"):
        c.send("\x1b", 0.6)
    c.check(c.json_bytes() is None, "sidebar.json was written")
    c.check(c.size() == base, "the content size changed")
    # A pending prefix chord leaves Normal mode, and a drag then is no resize.
    c.t.send(b"\x01", 0.4)
    c.send(press(LEFT_EDGE, 5))
    c.send("".join(motion(x, 5) for x in range(LEFT_EDGE + 1, LEFT_EDGE + 9)) + release(LEFT_EDGE + 8, 5), 1.0)
    c.check(c.drag_end_lines() == [], "a resize gesture started with a prefix pending")
    c.send("\x1b", 0.6)
    c.check(c.json_bytes() is None, "sidebar.json was written with a prefix pending")
    c.check(c.size() == base, "the content size changed with a prefix pending")
    return c.finish()


def mouse_drags(c):
    return c.t.log("server").count("MouseDrag")


def content_drag_control(c, drags0):
    """A real drag in the content must raise the `MouseDrag` count, or the
    "nothing reached the server" assertion before it could never fail."""
    c.send(press(70, 12))
    c.send("".join(motion(x, 12) for x in range(71, 80)) + release(79, 12), 0.8)
    c.check(mouse_drags(c) > drags0, "control: a content drag sent no MouseDrag")


def lost_release_hover():
    """Motion with no button down during a gesture means its release was lost:
    the gesture ends there, saved, and the motion goes nowhere else."""
    c = Case("lost_release_hover")
    base = c.size()
    c.send(press(LEFT_EDGE, 5))
    c.send("".join(motion(x, 5) for x in range(LEFT_EDGE + 1, LEFT_EDGE + 6)), 0.3)
    c.send(hover(LEFT_EDGE + 9, 5), 0.8)
    ends = c.drag_end_lines()
    c.check(len(ends) == 1 and "(lost release)" in ends[0], f"end lines {ends}")
    c.check(c.bar("left")["size"] == 35, f"left size {c.bar('left')['size']}, wanted 35")
    c.send(hover(LEFT_EDGE + 12, 5), 0.3)
    c.check(c.bar("left")["size"] == 35, "a later hover moved the sidebar")
    rows, cols = c.size()
    c.check(cols == base[1] - 5, f"cols {base[1]} -> {cols}, wanted {base[1] - 5}")
    return c.finish()


def lost_release_press():
    """A second press during a gesture ends it as a lost release."""
    c = Case("lost_release_press")
    c.send(press(LEFT_EDGE, 5))
    c.send("".join(motion(x, 5) for x in range(LEFT_EDGE + 1, LEFT_EDGE + 5)), 0.3)
    c.send(press(70, 12) + release(70, 12), 0.8)
    ends = c.drag_end_lines()
    c.check(len(ends) == 1 and "(lost release)" in ends[0], f"end lines {ends}")
    c.check(c.bar("left")["size"] == 34, f"left size {c.bar('left')['size']}, wanted 34")
    return c.finish()


def config_reload():
    """A config reload mid-gesture ends it at the last applied position."""
    c = Case("config_reload")
    c.send(press(LEFT_EDGE, 5))
    c.send("".join(motion(x, 5) for x in range(LEFT_EDGE + 1, LEFT_EDGE + 7)), 0.3)
    with open(f"{c.t.rundir}/config/remux/config.toml", "a") as fh:
        fh.write("\n# touched mid-drag\n")
    end = time.time() + 5
    while not c.drag_end_lines() and time.time() < end:
        c.t.pump(0.2)
    ends = c.drag_end_lines()
    c.check(len(ends) == 1 and "(config reload)" in ends[0], f"end lines {ends}")
    c.check(c.bar("left")["size"] == 36, f"left size {c.bar('left')['size']}, wanted 36")
    c.send(release(LEFT_EDGE + 6, 5), 0.5)
    return c.finish()


def end_on_resize():
    """A terminal resize mid-gesture ends it as a release at the last applied
    position, and the rest of the held gesture reaches no pane."""
    c = Case("end_on_resize")
    drags0 = mouse_drags(c)
    c.send(press(LEFT_EDGE, 5))
    c.send("".join(motion(x, 5) for x in range(LEFT_EDGE + 1, LEFT_EDGE + 7)), 0.5)
    c.t.resize(COLS + 10, ROWS, 1.2)
    ends = c.drag_end_lines()
    c.check(len(ends) == 1 and "(terminal resize)" in ends[0], f"end lines {ends}")
    c.check(c.bar("left")["size"] == 36, f"left size {c.bar('left')['size']}, wanted 36")
    c.send("".join(motion(x, 5) for x in range(LEFT_EDGE + 7, LEFT_EDGE + 12)) + release(LEFT_EDGE + 11, 5), 0.8)
    c.check(len(c.drag_end_lines()) == 1, "the tail started another gesture")
    c.check(mouse_drags(c) == drags0, "the tail of the gesture reached the server as a MouseDrag")
    c.check(c.bar("left")["size"] == 36, "the tail moved the sidebar")
    content_drag_control(c, drags0)
    return c.finish()


def end_on_prefix():
    """Leaving Normal mode mid-gesture ends it at the next loop pass."""
    c = Case("end_on_prefix")
    drags0 = mouse_drags(c)
    c.send(press(LEFT_EDGE, 5))
    c.send("".join(motion(x, 5) for x in range(LEFT_EDGE + 1, LEFT_EDGE + 5)), 0.5)
    c.t.send(b"\x01", 0.6)
    ends = c.drag_end_lines()
    c.check(len(ends) == 1 and "(interrupted)" in ends[0], f"end lines {ends}")
    c.check(c.bar("left")["size"] == 34, f"left size {c.bar('left')['size']}, wanted 34")
    c.send("".join(motion(x, 5) for x in range(LEFT_EDGE + 5, LEFT_EDGE + 10)) + release(LEFT_EDGE + 9, 5), 0.8)
    c.send("\x1b", 0.6)
    c.check(len(c.drag_end_lines()) == 1, "the tail started another gesture")
    c.check(mouse_drags(c) == drags0, "the tail of the gesture reached the server as a MouseDrag")
    c.check(c.bar("left")["size"] == 34, "the tail moved the sidebar")
    content_drag_control(c, drags0)
    return c.finish()


def keyboard_after():
    """After a rule drag the weights are cell counts, so a `Resize` key moves
    the rule by its amount in cells, in both directions."""
    c = Case("keyboard_after")
    c.send(press(5, LEFT_RULE))
    c.send("".join(motion(5, y) for y in range(LEFT_RULE + 1, LEFT_RULE + 4)) + release(5, LEFT_RULE + 3), 1.0)
    hs = c.headers(0, LEFT_EDGE)
    c.check(hs == [1, LEFT_RULE + 4], f"headers after the drag {hs}")
    c.send(press(5, 5) + release(5, 5), 0.6)
    for key, name, want in (("\x1b9", "ResizeUp", LEFT_RULE + 3), ("\x1b0", "ResizeDown", LEFT_RULE + 4),
                            ("\x1b0", "ResizeDown", LEFT_RULE + 5)):
        c.send(key, 0.8)
        hs = c.headers(0, LEFT_EDGE)
        c.check(hs == [1, want], f"headers after {name} {hs}, wanted [1, {want}]")
    return c.finish()


def view():
    c = Case("view", cfg=CFG_VIEW, rundir="rmx-sbdrag-v")
    t = c.t
    t.send("clear\r", 0.4)
    t.prefix(b"pv", 0.8)
    sm_compose_view(t, panes=(0, 1), settle=2.0)
    t.pump(1.0)
    if "View 1" not in t.rows_text()[-1]:
        t.dump("not in a view")
        c.check(False, "never entered the view")
        return c.finish()
    t.send("clear\r", 0.5)
    base = c.size()
    c.send(press(LEFT_EDGE, 5))
    c.send("".join(motion(x, 5) for x in range(LEFT_EDGE + 1, LEFT_EDGE + 9)) + release(LEFT_EDGE + 8, 5), 1.5)
    t.send("clear\r", 0.5)
    rows, cols = c.size()
    # Two cells side by side share the 8 columns the sidebar took.
    c.check(cols == base[1] - 4, f"cell stty {base} -> {(rows, cols)}, wanted {base[1] - 4} cols")
    c.check("View 1" in t.rows_text()[-1], "the View is no longer on screen")
    c.check(c.bar("left")["size"] == 38, f"left size {c.bar('left')['size']}")
    print(f"  view: cell stty {base} -> {(rows, cols)}")
    return c.finish()


CASES = {
    f.__name__: f
    for f in (
        left_edge,
        right_edge,
        bottom_edge,
        shrink_clamp,
        grow_clamp,
        vanish_clamp,
        vanish_jump,
        save_on_release,
        coalesce,
        trailing,
        click_only,
        rule,
        rule_three,
        rule_click,
        rule_clamp,
        panel_untouched,
        content_untouched,
        gate,
        end_on_resize,
        end_on_prefix,
        lost_release_hover,
        lost_release_press,
        config_reload,
        view,
        keyboard_after,
    )
}


def main():
    names = sys.argv[1:] or list(CASES)
    unknown = [n for n in names if n not in CASES]
    if unknown:
        raise SystemExit(f"unknown case(s): {unknown}; known: {list(CASES)}")
    results = {n: CASES[n]() for n in names}
    passed = sum(results.values())
    print(f"{passed}/{len(results)} passed")
    sys.exit(0 if passed == len(results) else 1)


if __name__ == "__main__":
    main()
