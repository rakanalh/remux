#!/usr/bin/env python3
"""`[appearance] stack_style`: a stack drawn as title rows (frame harness).

In a tab, each hidden member of a stack has a one-row title line: the ones
before the active pane above its box, the ones after it below. Automatic
Monocle, tmux borders and a stack too short for a five-row box keep the strip.

Sizes come from `tests/pty/winch_report.sh`, i.e. from what the program inside
each pane saw, and are compared with the box read off the frame. The
application in `stray` is `tests/pty/mouse_stub.sh`, whose file holds every byte
it was sent; "nothing reached it" is proved with a barrier byte sent by pane id
after the events under test.

Run: python3 tests/frame/stack_rows.py [case ...]
"""
import os
import re
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import pane_drag_resize as pdr  # noqa: E402
from harness import name_of, only  # noqa: E402
from pane_drag_resize import MARK, STUB, check, read, wait_for  # noqa: E402
from rundirs import run_dir  # noqa: E402

pdr.RUNDIR = run_dir("rmx-srows")
COLS, ROWS = pdr.COLS, pdr.ROWS
NAMES = ["api", "logs", "tests"]
# One pane alone in the tab: the frame less the status bar and two border lines.
FULL = ROWS - 1 - 2


class Grid(pdr.Grid):
    """A frame whose size follows the last `FullRender`."""

    def __init__(self):
        super().__init__()
        self.fg = [[None] * COLS for _ in range(ROWS)]
        self.rows = ROWS

    def _set(self, y, x, cell):
        super()._set(y, x, cell)
        if 0 <= y < ROWS and 0 <= x < COLS and isinstance(cell, dict):
            self.fg[y][x] = str(cell.get("fg"))

    def apply(self, msg):
        if name_of(msg) == "FullRender":
            body = only(msg, "FullRender")
            self.rows = len(body["cells"])
            for y in range(ROWS):
                self.c[y] = [" "] * COLS
        super().apply(msg)


pdr.Grid = Grid


def title_of(line):
    """The title set into a whole border line, or None when it is not one."""
    m = re.fullmatch(r"[╭╰] (.*?) ─*[╮╯]", line)
    return m.group(1) if m else None


def parse(grid, x0=0, w=COLS, y0=0, h=None):
    """Read the slot at `x0, y0` as a stack of title rows around one box.

    None unless every line of the slot is accounted for, with the corners its
    place calls for, so a missing, extra or wrongly drawn row cannot pass."""
    h = (grid.rows - 1 - y0) if h is None else h
    lines = [grid.row(y)[x0:x0 + w] for y in range(y0, y0 + h)]
    above, i = [], 0
    while i + 1 < h and lines[i + 1][0] == "╭":
        above.append(lines[i])
        i += 1
    top, j = lines[i], i + 1
    while j < h and lines[j][0] == "│" and lines[j][-1] == "│":
        j += 1
    if j >= h or lines[j] != "╰" + "─" * (w - 2) + "╯":
        return None
    below = lines[j + 1:]
    if not all(s[0] == "╭" and s[-1] == "╮" for s in above + [top]):
        return None
    if not all(s[0] == "╰" and s[-1] == "╯" for s in below):
        return None
    return {"above": [title_of(s) for s in above], "title": title_of(top),
            "below": [title_of(s) for s in below], "y": y0 + i, "rows": j - i - 1}


def is_strip(grid, names, x0=0, w=COLS):
    """One box over the whole slot with every name on its top line."""
    p = parse(grid, x0, w)
    top = grid.row(0)[x0:x0 + w]
    return (p is not None and not p["above"] and not p["below"]
            and p["rows"] == grid.rows - 3 and all(f" {n} " in top for n in names))


ROWS_LOOK = 'stack_style = "rows"\n'


class Rig(pdr.Rig):
    def __init__(self, name, extra=ROWS_LOOK, config_style="zellij_style", toggle=False):
        super().__init__(name, config_style, toggle, True, extra)

    def name(self, pane, name):
        self.cmd({"PaneRenameById": {"session": "main", "pane_id": pane, "name": name}}, 0.2)

    def show(self, pane):
        self.cmd({"OnPane": {"pane_id": pane, "command": "EnterNormal"}}, 0.3)

    def stack(self, names=NAMES):
        """Stack new panes onto the focused one until it holds `names`."""
        ids = [self.focused()]
        for _ in names[1:]:
            self.cmd("PaneStackAdd")
            ids.append(self.focused())
        for pane, name in zip(ids, names):
            self.name(pane, name)
        return ids

    def watched(self, ids):
        for p in ids:
            self.watch(p)
        self.settle(ids)
        return ids

    def resize(self, rows):
        self.c.send({"Resize": {"cols": COLS, "rows": rows}})
        self.pump(0.3)

    def click(self, x, y):
        self.press(x, y)
        self.release(x, y)
        self.pump(0.3)

    def sizes(self, ids):
        return [self.size(p) for p in ids]

    def type(self, pane, line):
        self.c.send({"InputToPane": {"pane_id": pane, "data": list((line + "\n").encode())}})

    def stub(self, pane):
        path = f"{self.dir}/stub-{pane}"
        self.type(pane, f"sh {STUB} {path}")
        if not wait_for(lambda: self.pump(0.1) or os.path.exists(path), 8.0):
            raise SystemExit(f"the stub in pane {pane} never started")
        # The file is opened by the `cat` that follows the mode requests.
        time.sleep(0.3)
        return path

    def barrier(self, pane, path):
        before = read(path).count(MARK)
        self.c.send({"InputToPane": {"pane_id": pane, "data": list(MARK)}})
        if not wait_for(lambda: read(path).count(MARK) > before):
            raise SystemExit("the barrier byte never reached the stub")
        return read(path)


# -- cases -------------------------------------------------------------------


def case_look():
    r = Rig("look")
    yield r
    ids = r.stack()
    for i, pane in enumerate(ids):
        r.show(pane)
        p = parse(r.grid)
        check(p is not None and (p["above"], p["title"], p["below"]) == (NAMES[:i], NAMES[i], NAMES[i + 1:]),
              f"look: {NAMES[i]} active, rows in stack order around one box ({p})")
        if p is None:
            continue
        last = r.grid.rows - 2
        box = range(p["y"], p["y"] + p["rows"] + 2)
        rows = {r.grid.fg[y][x] for y in range(last + 1) if y not in box for x in (0, COLS - 1)}
        frame = {r.grid.fg[y][x] for y in box for x in (0, COLS - 1)}
        check(len(rows) == 1 and len(frame) == 1 and rows != frame,
              f"look: the rows share one colour, the box another ({rows} vs {frame})")
        print(f"    --- {NAMES[i]} active, {COLS}x{ROWS} (first 24 columns and the last 4)")
        for y in list(range(0, p["y"] + 2)) + ["..."] + list(range(box[-1] - 1, last + 2)):
            print("    " + ("..." if y == "..." else r.grid.row(y)[:24] + " ~ " + r.grid.row(y)[-4:]))


def case_sizes():
    seen = {}
    for look in ("rows", "tabs"):
        r = Rig(f"sizes-{look}", f'stack_style = "{look}"\n')
        yield r
        ids = r.watched(r.stack())
        seen[look] = r.sizes(ids)
        r.pump(0.2)
        p = parse(r.grid)
        check(p is not None and seen[look] == [(p["rows"], COLS - 2)] * 3,
              f"sizes: {look}: every member has the painted box's size ({seen[look]}, {p})")
    check(seen["rows"] == [(FULL - 2, COLS - 2)] * 3 and seen["tabs"] == [(FULL, COLS - 2)] * 3,
          f"sizes: rows cost the stack one row for each hidden member ({seen})")


def case_no_resize():
    r = Rig("no_resize")
    yield r
    ids = r.watched(r.stack())
    shown = set()
    for step in ["PaneStackNext"] * 3 + ["PaneStackPrev"] * 3 + ["PaneFocusUp"] * 2 + ["PaneFocusDown"] * 2:
        r.cmd(step, 0.3)
        shown.add((parse(r.grid) or {}).get("title"))
    r.settle(ids)
    check(shown == set(NAMES), f"no_resize: every member was shown ({shown})")
    check([r.resizes(p) for p in ids] == [0, 0, 0],
          f"no_resize: stepping through the stack resized no pane ({[r.resizes(p) for p in ids]})")


def case_members():
    r = Rig("members")
    yield r
    ids = [r.focused()]
    r.watched(ids)

    def expect(label, members, rows):
        r.settle(members)
        r.pump(0.2)
        got = [s[0] for s in r.sizes(members)]
        check(got == [rows] * len(members), f"members: {label}: {got}, wanted {rows} each")

    expect("alone", ids, FULL)
    for n in (2, 3):
        r.cmd("PaneStackAdd")
        ids.append(r.focused())
        r.watch(ids[-1])
        expect(f"add to {n}", ids, FULL - (n - 1))
    r.cmd("PaneSplitVertical")
    right = r.focused()
    r.watch(right)
    expect("a split beside the stack keeps its height", ids, FULL - 2)
    expect("the split pane", [right], FULL)
    r.cmd("PaneStackIntoLeft")
    expect("stack into", ids + [right], FULL - 3)
    r.cmd("PaneUnstackRight")
    expect("unstack", ids, FULL - 2)
    expect("the unstacked pane", [right], FULL)
    r.cmd("PaneClose")
    r.cmd({"PaneCloseById": {"session": "main", "pane_id": ids[1]}})
    expect("close a hidden member", [ids[0], ids[2]], FULL - 1)


def case_threshold():
    r = Rig("threshold")
    yield r
    ids = r.watched(r.stack())
    for slot in (9, 8, 7, 6, 5, 6, 7, 8):
        r.resize(slot + 1)
        r.settle(ids, quiet=0.3)
        r.pump(0.1)
        rows = slot >= len(ids) + 4
        want = slot - 4 if rows else slot - 2
        p = parse(r.grid)
        drawn = p is not None and p["above"] == NAMES[:2] if rows else is_strip(r.grid, NAMES)
        check(drawn and p["rows"] == want,
              f"threshold: a slot of {slot} draws {'rows' if rows else 'the strip'} ({p})")
        check(r.sizes(ids) == [(want, COLS - 2)] * 3,
              f"threshold: a slot of {slot} sizes every member to {want} ({r.sizes(ids)})")


def case_tabs():
    r = Rig("tabs", 'stack_style = "tabs"\n')
    yield r
    ids = r.watched(r.stack())
    r.pump(0.2)
    check(is_strip(r.grid, NAMES), f"tabs: one box with the strip on it ({r.grid.row(0)[:40]!r})")
    check(r.sizes(ids) == [(FULL, COLS - 2)] * 3, f"tabs: today's size ({r.sizes(ids)})")


def case_monocle():
    for look in ("rows", "tabs"):
        r = Rig(f"monocle-{look}", f'stack_style = "{look}"\n')
        yield r
        ids = [r.focused()]
        for _ in range(2):
            r.cmd("PaneNew")
            ids.append(r.focused())
        for pane, name in zip(ids, NAMES):
            r.name(pane, name)
        r.cmd({"LayoutSet": "monocle"})
        r.watched(ids)
        r.pump(0.2)
        check(" monocle " in r.status() and is_strip(r.grid, NAMES),
              f"monocle: {look}: the strip ({r.grid.row(0)[:40]!r})")
        check(r.sizes(ids) == [(FULL, COLS - 2)] * 3, f"monocle: {look}: today's size ({r.sizes(ids)})")
        # Stacking by hand ejects to Custom and leaves ONE stack, which is the
        # tree Monocle had: only the layout mode tells the two apart.
        r.cmd("PaneStackAdd")
        extra = r.focused()
        r.name(extra, "new")
        p = parse(r.grid)
        if look == "rows":
            check(p is not None and p["above"] == NAMES, f"monocle: the same tree in Custom has rows ({p})")
        else:
            check(is_strip(r.grid, NAMES), "monocle: the same tree in Custom keeps the strip under tabs")
        r.cmd({"PaneCloseById": {"session": "main", "pane_id": extra}})
        r.cmd({"LayoutSet": "monocle"})
        check(is_strip(r.grid, NAMES), f"monocle: {look}: back in Monocle, the strip again")
        r.cmd("PaneUnstackRight")
        half = COLS // 2
        p = parse(r.grid, 0, half)
        names = sorted((p or {"above": []})["above"] + [(p or {}).get("title") or ""] + (p or {"below": []})["below"])
        if look == "rows":
            check(p is not None and len(names) == 2 and p["above"] + p["below"] and set(names) < set(NAMES),
                  f"monocle: the stack left behind by an unstack has rows ({p})")
        else:
            check(p is not None and not p["above"] + p["below"],
                  f"monocle: the stack left behind keeps the strip under tabs ({p})")


def case_zoom():
    for style, full in (("zellij_style", (FULL, COLS - 2)), ("tmux_style", (ROWS - 1, COLS))):
        r = Rig(f"zoom-{style}", ROWS_LOOK, style)
        yield r
        ids = r.watched(r.stack())
        r.cmd("PaneToggleZoomFullscreen")
        r.settle(ids)
        r.pump(0.2)
        check(r.size(ids[2]) == full, f"zoom: {style}: the zoomed pane has the full area ({r.size(ids[2])})")
        if style == "zellij_style":
            p = parse(r.grid)
            check(p is not None and not p["above"] + p["below"] and p["title"] == "tests",
                  f"zoom: no rows under a fullscreen zoom ({p})")


def case_toggle():
    r = Rig("toggle")
    yield r
    ids = r.watched(r.stack())
    r.cmd("ToggleStyle")
    r.settle(ids)
    r.pump(0.2)
    bar = r.grid.row(0)
    check("╭" not in bar and all(f" {n} " in bar for n in NAMES), f"toggle: the tmux bar ({bar[:40]!r})")
    check(r.sizes(ids) == [(ROWS - 2, COLS)] * 3, f"toggle: the bar's sizes ({r.sizes(ids)})")
    r.cmd("ToggleStyle")
    r.settle(ids)
    r.pump(0.2)
    p = parse(r.grid)
    check(p is not None and p["above"] == NAMES[:2], f"toggle: rows again ({p})")
    check(r.sizes(ids) == [(FULL - 2, COLS - 2)] * 3, f"toggle: the rows' sizes ({r.sizes(ids)})")

    r = Rig("toggle-against", ROWS_LOOK, "tmux_style", True)
    yield r
    ids = r.watched(r.stack())
    r.pump(0.2)
    p = parse(r.grid)
    check(p is not None and p["above"] == NAMES[:2],
          f"toggle: a zellij session under a tmux config has rows ({p})")
    check(r.sizes(ids) == [(FULL - 2, COLS - 2)] * 3, f"toggle: and their sizes ({r.sizes(ids)})")


def case_two_clients():
    r = Rig("two_clients")
    yield r
    ids = r.watched(r.stack())
    b, short = r.client(), Grid()
    b.send({"Attach": {"session_name": "main"}})
    b.send({"Resize": {"cols": COLS, "rows": 6}})
    for m in b.drain(0.8):
        short.apply(m)
    r.settle(ids)
    r.pump(0.2)
    check(r.grid.rows == 6 and is_strip(r.grid, NAMES), f"two_clients: the tall client gets the strip ({r.grid.row(0)[:30]!r})")
    check(is_strip(short, NAMES), f"two_clients: the short client too ({short.row(0)[:30]!r})")
    b.close()
    # A client that leaves does not resize the session: the frame keeps its size
    # until the next `Resize`, whatever the layout. Only that `Resize` is sent here.
    r.pump(1.0)
    print(f"  two_clients: after the short client left, the frame has {r.grid.rows} rows")
    r.resize(ROWS)
    r.settle(ids)
    p = parse(r.grid)
    check(p is not None and p["above"] == NAMES[:2] and r.sizes(ids) == [(FULL - 2, COLS - 2)] * 3,
          f"two_clients: the rows return with the height ({p}, {r.sizes(ids)})")


def case_titles():
    r = Rig("titles")
    yield r
    ids = [r.focused()]
    for _ in range(2):
        r.cmd("PaneStackAdd")
        ids.append(r.focused())
    b, other = r.client(), Grid()
    for c, tag in ((r.c, "mine"), (b, "theirs")):
        c.send({"PaneTitle": {"template": tag + "-{command}", "host": ""}})
    b.send({"Attach": {"session_name": "main"}})
    b.send({"Resize": {"cols": COLS, "rows": ROWS}})
    for m in b.drain(0.8):
        other.apply(m)
    r.resize(ROWS)
    for grid, tag in ((r.grid, "mine"), (other, "theirs")):
        p = parse(grid)
        titles = p and p["above"] + [p["title"]]
        check(titles is not None and len(titles) == 3 and all((t or "").startswith(tag + "-") for t in titles),
              f"titles: the client asking for {tag}-* reads its own rows ({titles})")
    r.name(ids[0], "renamed")
    p = parse(r.grid)
    check(p is not None and p["above"][0] == "renamed" and r.focused() == ids[2],
          f"titles: a renamed hidden pane shows on its row ({p})")
    b.close()


def case_restart():
    r = Rig("restart")
    yield r
    ids = r.stack()
    r.show(ids[1])
    r.c.close()
    r.srv.restart()
    r.c = r.client()
    r.grid = Grid()
    r.c.send({"Attach": {"session_name": "main"}})
    r.c.send({"Resize": {"cols": COLS, "rows": ROWS}})
    r.pump(0.8)
    p = parse(r.grid)
    check(p is not None and (p["above"], p["title"], p["below"]) == (["api"], "logs", ["tests"]),
          f"restart: the stack and its rows are back ({p})")
    ids = r.watched(r.panes())
    check(r.sizes(ids) == [(FULL - 2, COLS - 2)] * 3, f"restart: with the same sizes ({r.sizes(ids)})")


CASES = {n[len("case_"):]: f for n, f in list(globals().items()) if n.startswith("case_")}


def run(name):
    """Drive one case, closing and judging each rig it yields."""
    print(f"[{name}]")
    rigs = []
    try:
        for r in CASES[name]():
            if rigs:
                rigs[-1].close()
            rigs.append(r)
    finally:
        if rigs:
            rigs[-1].close()
        for r in rigs:
            log = r.srv.log()
            check("remux starting as server" in log and "panicked at" not in log,
                  f"{name}: no panic in {os.path.basename(r.dir)}/server.log")


def main():
    names = sys.argv[1:] or list(CASES)
    for n in names:
        if n not in CASES:
            raise SystemExit(f"unknown case {n}; known: {', '.join(CASES)}")
    for n in names:
        run(n)
    print()
    if pdr.FAILS:
        print(f"FAILED {len(pdr.FAILS)}:")
        for f in pdr.FAILS:
            print("  - " + f)
        sys.exit(1)
    print("ALL PASS")


if __name__ == "__main__":
    main()
