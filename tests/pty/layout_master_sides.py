#!/usr/bin/env python3
"""The `master_left` and `master_right` layouts through the real client (PTY).

In a tab and in a View, with four panes each:

  - Alt-g lists both layouts in cycle order, marks the current one, and applies
    a pick
  - Alt-m promotes the focused pane or cell, and the bar keeps the side layout
  - Alt-Space from `master_left` gives `master_right` with the same master
  - Alt-Shift-H out of the master slot swaps two panes, Alt-Shift-L swaps them
    back, and the layout stays automatic

A View's cells are laid out by the CLIENT from the `position` on the wire, so
only this harness sees a client that ignores it. A rectangle is a pane's own
`stty size` placed at the marker its own program printed
(`tests/master_sides.py`).

Run: python3 tests/pty/layout_master_sides.py
"""
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from pty_harness import Tui, sm_compose_view  # noqa: E402
from harness import Client as WireClient, layout_on_bar, name_of  # noqa: E402
from master_sides import install_cell, rects, side_problem, swapped  # noqa: E402
from rundirs import run_dir  # noqa: E402

RUNDIR = run_dir("rmx-msides-p")
COLS, ROWS = 121, 36
AREA = (COLS, ROWS - 1)
FRAME = 2
CYCLE = ["bsp", "master", "master_left", "master_right", "monocle", "grid", "columns", "rows"]
SWITCHER, SPACE, SET_MASTER = b"\x1bg", b"\x1b ", b"\x1bm"
MOVE_LEFT, MOVE_RIGHT = b"\x1bH", b"\x1bL"

fails = []


def check(cond, msg, detail=""):
    print(("  PASS " if cond else "  FAIL ") + msg)
    if not cond:
        if detail:
            print(f"       {detail}")
        fails.append(msg)


def until(t, pred, timeout=8.0):
    end = time.time() + timeout
    while not pred() and time.time() < end:
        t.pump(0.1)
    return pred()


def switcher_items(t):
    """The switcher's rows, marker included, or None when it is closed."""
    rows = t.rows_text()
    top = next((y for y, r in enumerate(rows) if "Switch Layout" in r), None)
    if top is None:
        return None
    left = rows[top].index("╭")
    items = []
    for row in rows[top + 1:]:
        if row[left] == "╰":
            return items
        items.append(row[left + 1:].split("│")[0].rstrip())
    return None


class Panes:
    """The four panes on screen, as tiles of a tab or as cells of a View."""

    def __init__(self, t, where, panes):
        self.t, self.where, self.panes = t, where, panes

    def bar(self):
        return layout_on_bar(self.t.rows_text()[-1])

    def problem(self, side, master, column):
        if self.bar() != f"master_{side}":
            return f"the bar says {self.bar()}"
        got = rects(self.t.rows_text()[:-1], self.t.rundir, self.panes, FRAME)
        return side_problem(got, AREA, side, master, column)

    def expect(self, label, side, master, column):
        ok = until(self.t, lambda: not self.problem(side, master, column))
        check(ok, f"{self.where}: {label}: master_{side}, master {master}, column {column}",
              self.problem(side, master, column))

    def pick(self, name):
        """Open the switcher, check its list, and apply `name`."""
        current = self.bar()
        self.t.send(SWITCHER, 0.1)
        until(self.t, lambda: switcher_items(self.t) and len(switcher_items(self.t)) > 1)
        items = switcher_items(self.t) or []
        check([i[2:] for i in items] == CYCLE,
              f"{self.where}: Alt-g lists every layout in cycle order", items)
        check([i[2:] for i in items if i.startswith("* ")] == [current],
              f"{self.where}: and marks {current}", items)
        self.t.send(b"g", 0.2)
        for _ in range(CYCLE.index(name)):
            self.t.send(b"j", 0.1)
        self.t.send(b"\r", 0.1)
        check(until(self.t, lambda: switcher_items(self.t) is None and self.bar() == name),
              f"{self.where}: Enter applies {name}", self.t.rows_text()[-1])

    def walk(self, focused):
        """Every check from a fresh `master_left`, with `focused` (not the
        first pane) holding the focus."""
        first, *others = self.panes
        self.pick("master_right")
        self.expect("picked", "right", first, others)
        self.pick("master_left")
        self.expect("picked", "left", first, others)

        column = [p for p in self.panes if p != focused]
        self.t.send(SET_MASTER, 0.1)
        self.expect("Alt-m promotes the focused one", "left", focused, column)
        self.t.send(SPACE, 0.1)
        self.expect("Alt-Space keeps the master", "right", focused, column)

        self.t.send(MOVE_LEFT, 0.1)
        options = [swapped(focused, column, focused, other) for other in column]
        until(self.t, lambda: any(not self.problem("right", *o) for o in options))
        now = next((o for o in options if not self.problem("right", *o)), options[0])
        self.expect("Alt-Shift-H swaps it with a neighbour", "right", *now)
        self.t.send(MOVE_RIGHT, 0.1)
        self.expect("Alt-Shift-L swaps them back", "right", focused, column)


def main():
    t = Tui(RUNDIR, cols=COLS, rows=ROWS).start()
    try:
        line = install_cell(RUNDIR)
        wire = WireClient(f"{RUNDIR}/run/remux.sock")
        wire.hello()

        def sized():
            return sorted(int(n[5:]) for n in os.listdir(RUNDIR)
                          if n.startswith("size-") and not n.endswith(".tmp"))

        t.send(line, 0.1)
        for n in range(1, 5):
            check(until(t, lambda: len(sized()) == n), f"pane {n} runs the cell program")
            if n < 4:
                t.prefix(b"pn", 0.8)
                t.send(line, 0.1)
        panes = sized()

        tab = Panes(t, "tab", panes)
        tab.walk(focused=panes[-1])

        # Bsp lists its panes in pane order, which is the order the View's cells
        # are added in. A second tab takes the panes off the session's screen,
        # so the cells show them.
        tab.pick("bsp")
        t.send(b"\x1bt", 0.8)
        sm_compose_view(t, panes=(0, 1, 2, 3), settle=1.0)
        check(until(t, lambda: t.has("View 1")), "a View of the four panes is on screen")
        view = next(m["ViewList"]["views"][0] for m in reversed(wire.drain(0.8))
                    if name_of(m) == "ViewList" and m["ViewList"]["views"])
        order = [c["pane_id"] for c in view["cells"]]
        check(sorted(order) == panes, f"its cells are the four panes ({order})")
        wire.send({"ViewSetFocus": {"id": view["id"], "cell_id": view["cells"][2]["id"]}})
        t.pump(0.5)
        Panes(t, "view", order).walk(focused=order[2])

        check(t.alive(), "the client is alive")
        for which in ("client", "server"):
            log = t.log(which)
            check(bool(log) and "panicked at" not in log, f"{which}.log has no panic", log[-1500:])
        wire.close()
    finally:
        t.kill()

    if fails:
        print(f"\nFAILED ({len(fails)}):")
        for f in fails:
            print("  -", f)
        sys.exit(1)
    print("\nALL PASS")


if __name__ == "__main__":
    main()
