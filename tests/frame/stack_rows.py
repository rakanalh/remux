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
from harness import layout_on_bar, name_of, only  # noqa: E402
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


class Rig(pdr.Rig):
    def __init__(self, name, extra="", config_style="zellij_style", toggle=False):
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
    clicked = set()
    for pane in ids * 2:
        p = parse(r.grid)
        rows = [(n, p["y"] - len(p["above"]) + i) for i, n in enumerate(p["above"])]
        rows += [(n, p["y"] + p["rows"] + 2 + i) for i, n in enumerate(p["below"])]
        want = NAMES[ids.index(pane)]
        hits = [y for n, y in rows if n == want]
        if hits:
            r.click(40, hits[0])
            clicked.add((parse(r.grid) or {}).get("title"))
    r.settle(ids)
    check(clicked == set(NAMES), f"no_resize: a click on each row expanded it ({clicked})")
    check([r.resizes(p) for p in ids] == [0, 0, 0],
          f"no_resize: clicking through the stack resized no pane ({[r.resizes(p) for p in ids]})")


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
        r = Rig(f"zoom-{style}", "", style)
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

    r = Rig("toggle-against", "", "tmux_style", True)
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


def split_below(r, top, bottom):
    """A stack of `top` over a stack of `bottom`; returns both id lists and the
    first screen row of the lower one."""
    up = r.stack(top)
    r.cmd("PaneSplitHorizontal")
    down = r.stack(bottom)
    r.watched(up + down)
    r.pump(0.2)
    slot = r.size(up[0])[0] + 2 + len(top) - 1
    return up, down, slot


def drag_moves(r, label, at, to, pane, delta, ids):
    before = r.size(pane)[0]
    r.gesture(at, to)
    ok = wait_for(lambda: r.size(pane)[0] == before + delta)
    r.settle(ids)
    r.pump(0.2)
    check(ok, f"border_drag: {label} drags the split ({before} -> {r.size(pane)[0]}, wanted {before + delta})")


def case_click():
    r = Rig("click")
    yield r
    api, logs, tests = r.stack()
    for pane, name, where in ((api, "api", 0), (tests, "tests", ROWS - 2)):
        for what, x in (("label", 3), ("filler", 60), ("left end cell", 0), ("right end cell", COLS - 1)):
            r.show(logs)
            assert parse(r.grid)["title"] == "logs"
            r.click(x, where)
            p = parse(r.grid)
            check(r.focused() == pane and p is not None and p["title"] == name,
                  f"click: the {what} of the {name} row expands it ({p and p['title']})")


def case_stray():
    r = Rig("stray")
    yield r
    api, logs, tests = r.stack()
    path = r.stub(api)
    r.show(logs)
    start = r.barrier(api, path)
    for how in ("click", "drag"):
        r.show(logs)
        r.press(40, 0)
        r.drag((40, 0), (44, 6))
        r.drag((40, 0), (41, 0))
        if how == "click":
            r.release(40, 0)
        else:
            r.drag((40, 0), (46, 8), final=True)
        r.pump(0.3)
        check(r.focused() == api, f"stray: {how}: the press expanded the pane")
        got = r.barrier(api, path)
        check(got == start + MARK, f"stray: {how}: the application got only the barrier ({got[len(start):]!r})")
        start = got
    r.press(40, 6)
    r.release(40, 6)
    got = r.barrier(api, path)[len(start):]
    check(len(re.findall(rb"\x1b\[<0;\d+;\d+[Mm]", got)) == 2,
          f"stray: the next press on its content is reported again ({got!r})")

    def copied(msgs):
        return [m for m in msgs if name_of(m) == "CopyToClipboard"]

    r.type(tests, "printf 'PICK%s\\n' ME; printf 'PICK%s\\n' ME")
    for label, at, to, want in (("row", (40, ROWS - 2), (2, 4), 0), ("content", (2, 6), (30, 3), 1)):
        r.show(logs if label == "row" else tests)
        r.press(*at)
        r.drag(at, to)
        msgs = r.c.drain(0.3)
        r.drag(at, to, final=True)
        msgs += r.c.drain(0.5)
        for m in msgs:
            r.grid.apply(m)
        check(r.focused() == tests and len(copied(msgs)) == want,
              f"stray: a drag from the {label} selects {'nothing' if not want else 'text'} ({copied(msgs)})")


def case_border_drag():
    r = Rig("border_drag")
    yield r
    up, down, y = split_below(r, ["top"], ["one", "two", "three"])
    ids = up + down
    r.show(down[1])
    check(r.grid.row(y).startswith("╭ one ─"), f"border_drag: row one is on the split ({r.grid.row(y)[:12]!r})")
    drag_moves(r, "the filler", (60, y), (60, y - 3), up[0], -3, ids)
    check(r.focused() == down[1], "border_drag: the filler drag expanded nothing")
    y -= 3
    r.click(60, y)
    check(r.focused() == down[1], "border_drag: a click on the filler does nothing")
    drag_moves(r, "the facing line", (60, y - 1), (60, y + 1), up[0], 2, ids)
    y += 2
    before = r.srv.log().count("pane drag start")
    r.click(3, y)
    check(r.focused() == down[0], "border_drag: the label expands its pane")
    check(r.srv.log().count("pane drag start") == before, "border_drag: the label starts no drag")

    r = Rig("border_drag2")
    yield r
    up, down, y = split_below(r, ["a-one", "a-two"], ["b-one", "b-two"])
    ids = up + down
    r.show(up[0])
    r.show(down[1])
    check(r.grid.row(y - 1).startswith("╰ a-two ─") and r.grid.row(y).startswith("╭ b-one ─"),
          f"border_drag: two title rows face each other ({r.grid.row(y - 1)[:12]!r} {r.grid.row(y)[:12]!r})")
    drag_moves(r, "the upper row's filler", (60, y - 1), (60, y + 2), up[0], 3, ids)
    drag_moves(r, "the lower row's filler", (60, y + 3), (60, y), up[0], -3, ids)
    r.click(3, y - 1)
    check(r.focused() == up[1], "border_drag: the upper row's label expands its pane")

    r = Rig("border_drag3")
    yield r
    ids = r.stack(["a", "b"])
    r.cmd("PaneSplitVertical")
    right = r.focused()
    r.watched(ids + [right])
    width = r.size(ids[0])[1]
    r.gesture((width + 1, 0), (width + 5, 4))
    ok = wait_for(lambda: r.size(ids[0])[1] == width + 4)
    check(ok, f"border_drag: a row's end cell drags the split beside it ({width} -> {r.size(ids[0])[1]})")


def case_menu():
    r = Rig("menu")
    yield r
    api, logs, tests = r.stack()
    for pane, x, y in ((api, 3, 0), (tests, 70, ROWS - 2)):
        r.show(logs)
        r.c.send({"RightClick": {"x": x, "y": y, "release": False}})
        got = []
        for m in r.c.drain(0.5):
            r.grid.apply(m)
            if name_of(m) == "ContextMenu":
                got.append(only(m, "ContextMenu"))
        named = [g["target"].get("Pane", {}).get("pane_id") for g in got]
        check(named == [pane] and r.focused() == pane, f"menu: a right press on a row opens its pane's menu ({named})")


def last_line(grid, tag, x0, w):
    seen = [int(m.group(1)) for y in range(ROWS - 1)
            for m in re.finditer(tag + r"(\d+)\b", grid.row(y)[x0:x0 + w])]
    return max(seen) if seen else None


def case_wheel():
    r = Rig("wheel")
    yield r
    ids = r.stack(["hid", "shown"])
    r.cmd("PaneSplitVertical")
    right = r.focused()
    half = COLS // 2
    for pane, tag in ((ids[0], "H"), (ids[1], "L"), (right, "R")):
        r.type(pane, f"for i in $(seq 90); do echo {tag}$i; done")
    wait_for(lambda: r.pump(0.2) or (last_line(r.grid, "L", 0, half) == 90 and last_line(r.grid, "R", half, half) == 90))
    check(r.focused() == right, "wheel: the focus is in the other slot")
    for _ in range(4):
        r.c.send({"MouseScroll": {"x": 30, "y": 0, "up": True}})
    r.pump(0.6)
    left_now, right_now = last_line(r.grid, "L", 0, half), last_line(r.grid, "R", half, half)
    check(left_now is not None and left_now < 90, f"wheel: a wheel on the row scrolls the stack's pane (last L{left_now})")
    check(right_now == 90, f"wheel: the focused pane stays (last R{right_now})")
    check(r.focused() == right, "wheel: the wheel moves no focus")

    r = Rig("wheel-report")
    yield r
    top, mid, bot = r.stack(["top", "mid", "bot"])
    path = r.stub(mid)
    r.show(mid)
    p = parse(r.grid)
    if p is None or (p["above"], p["below"]) != (["top"], ["bot"]):
        check(False, f"wheel: mid is shown between one row above and one below ({p})")
        return
    start = r.barrier(mid, path)
    last = p["y"] + p["rows"]
    for y in (p["y"] - 1, p["y"] + p["rows"] + 2, last):
        r.c.send({"MouseScroll": {"x": 30, "y": y, "up": True}})
    got = r.barrier(mid, path)[len(start):]
    reports = [(int(c), int(w)) for c, w in re.findall(rb"\x1b\[<64;(\d+);(\d+)M", got)]
    check(len(reports) == 3 and all(1 <= w <= p["rows"] and c == 30 for c, w in reports),
          f"wheel: a wheel on a title row reports a cell inside the shown pane ({reports}, {p['rows']} rows)")
    check(len(reports) == 3 and reports[1] == reports[2],
          f"wheel: the row below reports as the box's last row ({reports})")


def covered(r, before, ys):
    """The rows of `ys` whose middle a box now covers while both ends stay,
    with the columns of the box's left and right edges."""
    out = []
    for y in ys:
        row, was = r.grid.row(y), before[y]
        diff = [x for x in range(COLS) if row[x] != was[x]]
        if diff and row[:3] == was[:3] and row[-1] == was[-1]:
            out.append((y, diff[0], diff[-1]))
    return out


def case_float_popup():
    names = ["a", "b", "c", "d", "e", "f"]
    for kind in ("float", "popup"):
        r = Rig(f"float_popup-{kind}")
        yield r
        ids = r.stack(names)
        before = [r.grid.row(y) for y in range(ROWS - 1)]
        for what, end in (("label", 2), ("far end", COLS - 1)):
            r.show(ids[-1])
            r.cmd("PaneToggleZoomFloat" if kind == "float" else {"PopupToggle": None}, 0.5)
            rows = covered(r, before, range(len(names) - 1))
            check(rows != [], f"float_popup: {kind}: the box covers part of a row")
            if not rows:
                continue
            y, left, right = rows[-1]
            check(end < left or end > right, f"float_popup: {kind}: the {what} of row {names[y]} is visible")
            r.click((left + right) // 2, y)
            check(r.focused() == ids[-1] and covered(r, before, [y]) != [],
                  f"float_popup: {kind}: a press inside the box over row {names[y]} stays in the box")
            r.click(end, y)
            p = parse(r.grid)
            check(r.focused() == ids[y] and p is not None and p["title"] == names[y],
                  f"float_popup: {kind}: the visible {what} of row {names[y]} ends the box and expands it ({p and p['title']})")

    for style, extra in (("tmux_style", ""), ("zellij_style", 'stack_style = "tabs"\n')):
        r = Rig(f"float_popup-{style}", extra, style)
        yield r
        top = r.focused()
        r.cmd("PaneSplitHorizontal")
        low = r.stack(["one", "two", "three"])
        r.show(low[-1])
        r.show(top)
        bar = [y for y in range(ROWS - 1) if "one" in r.grid.row(y) and "two" in r.grid.row(y)]
        check(len(bar) == 1, f"float_popup: {style}: the lower stack has one label row ({bar})")
        if len(bar) != 1:
            continue
        x = r.grid.row(bar[0]).index("two") + 1
        r.cmd("PaneToggleZoomFloat", 0.5)
        check("two" not in r.grid.row(bar[0]), f"float_popup: {style}: the float covers the label two")
        r.click(x, bar[0])
        check(r.focused() == top and "two" not in r.grid.row(bar[0]),
              f"float_popup: {style}: a press inside the float never reaches a label under it")


def case_bg_tab():
    r = Rig("bg_tab")
    yield r
    r.cmd("TabNew")
    ids = r.watched(r.stack(["a", "b", "c", "d"]))
    check(r.sizes(ids) == [(FULL - 3, COLS - 2)] * 4, f"bg_tab: four members ({r.sizes(ids)})")

    def back(kind):
        r.cmd({"TabGoto": 0})
        gone = ids.pop(0)
        r.cmd({"PaneCloseById": {"session": "main", "pane_id": gone}})
        x = r.status().index("Tab 2") + 1
        if kind == "left":
            r.click(x, ROWS - 1)
        else:
            r.c.send({"RightClick": {"x": x, "y": ROWS - 1, "release": False}})
            r.pump(0.3)
        r.settle(ids)
        r.pump(0.2)
        p = parse(r.grid)
        want = FULL - (len(ids) - 1)
        check(p is not None and p["rows"] == want and r.sizes(ids) == [(want, COLS - 2)] * len(ids),
              f"bg_tab: a {kind} click on the tab label sizes every member ({p and p['rows']}, {r.sizes(ids)})")

    back("left")
    back("right")


def case_unknown():
    cases = [('"foo"', "zellij_style"), ("7", "zellij_style"), ('"foo"', "tmux_style")]
    for i, (value, style) in enumerate(cases):
        r = Rig(f"unknown-{i}", f"stack_style = {value}\n", style)
        yield r
        r.stack()
        for _ in range(3):
            r.cmd("PaneStackNext", 0.2)
        if style == "zellij_style":
            p = parse(r.grid)
            check(p is not None and len(p["above"]) + len(p["below"]) == 2, f"unknown: {value} draws rows ({p})")
        else:
            check("╭" not in "".join(r.grid.row(y) for y in range(ROWS)),
                  f"unknown: {value} keeps the config's border_style = {style}")
        warned = r.srv.log().count("stack_style = ")
        check(warned == 1, f"unknown: {value} warns once ({warned} lines)")



def side_column(r, side):
    """`(x0, width)` of the column beside the master: the second box on row 0."""
    split = r.grid.row(0).index("╭", 1)
    return (split, COLS - split) if side == "left" else (0, split)


def case_master_side():
    for side in ("left", "right"):
        r = Rig(f"master_side-{side}")
        yield r
        ids = [r.focused()]
        for _ in range(3):
            r.cmd("PaneNew")
            ids.append(r.focused())
        for pane, name in zip(ids, ["boss"] + NAMES):
            r.name(pane, name)
        r.show(ids[0])
        r.cmd("SetMaster")
        r.cmd({"LayoutSet": f"master_{side}"})
        r.watched(ids)
        check(layout_on_bar(r.status()) == f"master_{side}", f"master_side: {side}: on master_{side} ({r.status()!r})")
        x0, w = side_column(r, side)
        master = r.size(ids[0])
        check(master == (FULL, COLS - w - 2), f"master_side: {side}: the master is full height ({master}, side {w})")
        r.show(ids[3])
        r.cmd("PaneStackIntoUp")
        r.show(ids[1])
        r.cmd("PaneStackIntoDown")
        r.settle(ids)
        r.pump(0.2)
        check(layout_on_bar(r.status()) == "custom", f"master_side: {side}: stacking ejects to custom ({r.status()!r})")
        p = parse(r.grid, x0, w)
        names = sorted((p or {}).get("above", []) + [(p or {}).get("title")] + (p or {}).get("below", []))
        check(p is not None and names == sorted(NAMES) and len(p["above"] + p["below"]) == 2,
              f"master_side: {side}: the side column is one stack drawn as rows ({p})")
        if p is not None:
            check(r.sizes(ids[1:]) == [(p["rows"], w - 2)] * 3 and p["rows"] == FULL - 2,
                  f"master_side: {side}: every member has the painted box's size ({r.sizes(ids[1:])}, {p})")
        check(r.size(ids[0]) == master, f"master_side: {side}: the master kept its size ({r.size(ids[0])})")
        steps = 0
        while layout_on_bar(r.status()) != "monocle" and steps < 12:
            r.cmd("LayoutNext", 0.3)
            steps += 1
        r.settle(ids)
        r.pump(0.2)
        check(layout_on_bar(r.status()) == "monocle" and is_strip(r.grid, ["boss"] + NAMES),
              f"master_side: {side}: Monocle reached by LayoutNext ({steps} steps) shows the strip ({r.grid.row(0)[:60]!r})")
        check(r.sizes(ids) == [(FULL, COLS - 2)] * 4,
              f"master_side: {side}: Monocle sizes every pane to the strip's box ({r.sizes(ids)})")
        while layout_on_bar(r.status()) != "custom" and steps < 24:
            r.cmd("LayoutNext", 0.3)
            steps += 1
        r.settle(ids)
        r.pump(0.2)
        p = parse(r.grid, x0, w)
        check(layout_on_bar(r.status()) == "custom" and p is not None and len(p["above"] + p["below"]) == 2,
              f"master_side: {side}: back to Custom, the side stack has rows again ({p})")
        check(r.sizes(ids[1:]) == [(FULL - 2, w - 2)] * 3,
              f"master_side: {side}: and its members the rows' size again ({r.sizes(ids[1:])})")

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
