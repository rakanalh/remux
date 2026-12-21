#!/usr/bin/env python3
"""The `master_left` and `master_right` layouts, server half (frame harness).

A pane's rectangle is its own `stty size` placed at the marker its own program
printed (`tests/master_sides.py`), never a border found in the frame.

shape        4 panes in each layout have the specified geometry, and `PaneNew`
             adds to the bottom of the column without resizing the master
keep         the chosen master stays through `LayoutNext` and `LayoutSet`
             between the three master layouts, and `grid` resets it
set_master   `SetMaster` in a side layout changes only the master; from Bsp it
             gives the centred `master`
disabled     `SetMaster` from Bsp gives `master` with `[layouts] master = false`
close        closing the master promotes the first remaining pane; closing down
             to one pane fills the tab
move         a move across the master's edge swaps two panes and keeps the
             layout; a move off the outer edge, a resize key and a border drag
             each end in `custom`
view         keep and set_master in a View, read by a SECOND client from the
             `ViewList` it is sent
restart      a tab and a View in `master_right` with a chosen master come back
             the same after a server restart

`shape` runs in both border styles.

Run: python3 tests/frame/layout_master_sides.py [case ...]
"""
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import Client, Server, layout_on_bar, name_of, only  # noqa: E402
from master_sides import (  # noqa: E402
    forget_sizes, install_cell, rects, side_problem, swapped,
)
from rundirs import run_dir  # noqa: E402

RUNDIR = run_dir("rmx-msides")
COLS, ROWS = 121, 36
AREA = (COLS, ROWS - 1)
SIDES = ("left", "right")
PERSIST = "[general]\nsave_sessions = true\nautomatic_restore = true\n"

fails = []


def check(cond, msg):
    print(("  PASS " if cond else "  FAIL ") + msg)
    if not cond:
        fails.append(msg)


class Rig:
    """One server, one client on one tab, every pane running the cell script."""

    def __init__(self, name, panes=4, style="zellij_style", extra=""):
        self.dir = f"{RUNDIR}/{name}"
        self.frame = 2 if style == "zellij_style" else 0
        self.srv = Server(self.dir).start(
            config=f'{extra}\n[appearance]\nborder_style = "{style}"\n')
        self.line = install_cell(self.dir)
        self.connect()
        self.c.send({"CreateSession": {"name": "main", "folder": None}})
        self.attach()
        self.panes = self.tree_panes()
        self.run_cell(self.panes[0])
        for _ in range(panes - 1):
            self.new_pane()

    def connect(self):
        self.c = Client(self.srv.sock)
        self.c.hello()

    def attach(self):
        self.c.send({"Attach": {"session_name": "main"}})
        self.c.send({"Resize": {"cols": COLS, "rows": ROWS}})
        self.c.drain(0.5)

    def restart(self):
        self.c.close()
        self.srv.restart()
        self.connect()
        self.attach()

    def tree_panes(self):
        self.c.send("ListSessionTree")
        end = time.time() + 5
        while time.time() < end:
            for m in self.c.drain(0.2):
                if name_of(m) == "SessionTree":
                    tabs = m["SessionTree"]["unfiled"][0]["tabs"]
                    return sorted(p["id"] for p in tabs[0]["panes"])
        raise SystemExit("no SessionTree")

    def run_cell(self, pane):
        self.c.send({"InputToPane": {"pane_id": pane, "data": list(self.line.encode())}})

    def new_pane(self):
        self.cmd("PaneNew")
        new = [p for p in self.tree_panes() if p not in self.panes]
        assert len(new) == 1, f"PaneNew made {new}"
        self.panes += new
        self.run_cell(new[0])
        return new[0]

    def cmd(self, c):
        self.c.send({"Command": c})

    def set(self, layout):
        self.cmd({"LayoutSet": layout})

    def focus(self, pane):
        self.cmd({"SessionSwitchPane": {"session": "main", "tab_index": 0, "pane_id": pane}})

    def screen(self):
        """A fresh frame's rows: a `Resize` to the same size forces one."""
        self.c.send({"Resize": {"cols": COLS, "rows": ROWS}})
        rows = None
        for m in self.c.drain(0.3):
            if name_of(m) == "FullRender":
                rows = ["".join(c["c"] for c in row) for row in only(m, "FullRender")["cells"]]
        return rows

    def look(self):
        """(layout name, rectangles) of one frame."""
        rows = self.screen()
        if rows is None:
            return "?", {}
        return layout_on_bar(rows[-1]), rects(rows[:-1], self.dir, self.panes, self.frame)

    def until(self, pred, timeout=8.0):
        """Look until `pred(layout, rects)` is true; returns the last look."""
        end = time.time() + timeout
        while True:
            got = self.look()
            if pred(*got) or time.time() > end:
                return got

    def expect_side(self, label, side, master, column):
        def right(layout, got):
            return layout == f"master_{side}" and not side_problem(got, AREA, side, master, column)
        layout, got = self.until(right)
        problem = side_problem(got, AREA, side, master, column)
        check(layout == f"master_{side}" and not problem,
              f"{label}: {layout}, master {master}, column {column} {problem}")
        return got

    def expect_layout(self, label, want):
        layout, got = self.until(lambda name, _: name == want)
        check(layout == want, f"{label}: the bar says {want} ({layout})")
        return got

    def expect_centred(self, label, master):
        """`master` with the slot between its two side columns."""
        def right(layout, got):
            if layout != "master" or set(got) != set(self.panes):
                return False
            x, y, w, h = got[master]
            return 0 < x and x + w < COLS and (y, h) == (0, AREA[1]) and w > COLS // 2
        layout, got = self.until(right)
        check(right(layout, got), f"{label}: {layout}, pane {master} in the centre ({got})")

    def close(self):
        log = self.srv.log()
        check(bool(log) and "panicked at" not in log, "the server log has no panic")
        self.c.close()
        self.srv.kill()


def case_shape():
    for style in ("zellij_style", "tmux_style"):
        for side in SIDES:
            r = Rig(f"shape-{style}-{side}", style=style)
            r.set(f"master_{side}")
            first, *column = r.panes
            before = r.expect_side(f"{style}", side, first, column)
            new = r.new_pane()
            after = r.expect_side(f"{style}, after PaneNew", side, first, [*column, new])
            check(before.get(first) is not None and before.get(first) == after.get(first),
                  f"{style} {side}: PaneNew leaves the master alone ({after.get(first)})")
            r.close()


def case_keep():
    r = Rig("keep")
    a, b, c, d = r.panes
    r.set("master_left")
    r.focus(c)
    r.cmd("SetMaster")
    r.expect_side("SetMaster on the third pane", "left", c, [a, b, d])
    r.cmd("LayoutNext")
    r.expect_side("LayoutNext keeps it", "right", c, [a, b, d])
    r.set("master")
    r.expect_centred("LayoutSet master keeps it", c)
    r.set("grid")
    r.expect_layout("grid", "grid")
    r.set("master_left")
    r.expect_side("after grid the first pane is the master", "left", a, [b, c, d])
    r.close()


def case_set_master():
    r = Rig("setmaster")
    a, b, c, d = r.panes
    r.set("master_right")
    r.expect_side("before", "right", a, [b, c, d])
    r.focus(c)
    r.cmd("SetMaster")
    r.expect_side("SetMaster on a column pane", "right", c, [a, b, d])
    r.set("bsp")
    r.expect_layout("bsp", "bsp")
    r.cmd("SetMaster")
    r.expect_centred("SetMaster from bsp", c)
    r.close()


def case_disabled():
    r = Rig("disabled", extra="[layouts]\nmaster = false")
    r.set("master")
    r.set("grid")
    r.expect_layout("grid", "grid")
    r.set("bsp")
    r.expect_layout("bsp", "bsp")
    r.cmd("SetMaster")
    r.expect_centred("SetMaster with master = false", r.panes[-1])
    r.close()


def case_close():
    for side in SIDES:
        r = Rig(f"close-{side}")
        a, b, c, d = r.panes
        r.set(f"master_{side}")
        r.focus(c)
        r.cmd("SetMaster")
        r.expect_side("before the close", side, c, [a, b, d])
        r.cmd("PaneClose")
        r.panes.remove(c)
        r.expect_side("the first remaining pane takes the slot", side, a, [b, d])
        for gone, rest in ((b, [d]), (d, [])):
            r.focus(gone)
            r.cmd("PaneClose")
            r.panes.remove(gone)
            if rest:
                r.expect_side("closing a column pane", side, a, rest)
        whole = {a: (0, 0, *AREA)}
        layout, got = r.until(lambda _, got: got == whole)
        check(got == whole, f"{side}: the last pane fills the tab ({layout}, {got})")
        r.close()


def case_move():
    for side, inward, outward in (("left", "Right", "Left"), ("right", "Left", "Right")):
        r = Rig(f"move-{side}", panes=3)
        name = f"master_{side}"
        a, b, c = r.panes
        r.set(name)
        r.focus(a)
        r.expect_side("before the moves", side, a, [b, c])

        r.cmd(f"PaneMove{inward}")
        options = [swapped(a, [b, c], a, other) for other in (b, c)]
        _, got = r.until(lambda _, got: any(
            not side_problem(got, AREA, side, *option) for option in options))
        now = next((o for o in options if not side_problem(got, AREA, side, *o)), options[0])
        r.expect_side(f"move {inward} out of the master slot swaps two panes", side, *now)
        r.cmd(f"PaneMove{outward}")
        r.expect_side(f"move {outward} back into it", side, a, [b, c])

        r.cmd(f"PaneMove{outward}")
        r.expect_layout(f"{name}: a move off the outer edge", "custom")
        r.set(name)
        r.expect_layout("back", name)
        r.cmd({"ResizeRight": 5})
        r.expect_layout(f"{name}: a resize key", "custom")
        r.set(name)
        got = r.until(lambda layout, got: layout == name and len(got) == 3)[1]
        edges = sorted({x for x, *_ in got.values()})
        check(len(edges) == 2, f"{name}: two columns before the drag ({got})")
        x = edges[-1]
        r.c.send({"MouseClick": {"x": x, "y": 3, "release": False}})
        for final in (False, True):
            r.c.send({"MouseDrag": {"start_x": x, "start_y": 3, "end_x": x + 6, "end_y": 3,
                                    "is_final": final}})
        _, got = r.until(lambda layout, got: layout == "custom"
                         and x + 6 in {p[0] for p in got.values()})
        r.expect_layout(f"{name}: a border drag", "custom")
        check(x + 6 in {p[0] for p in got.values()}, f"{name}: the border moved 6 ({got})")
        r.close()


class Views:
    """A client that never asks for anything: what it knows, it was sent."""

    def __init__(self, r, vid):
        self.c, self.vid = Client(r.srv.sock), vid
        self.view = None
        self.take(self.c.hello())

    def take(self, m):
        if name_of(m) == "ViewList":
            self.view = next((v for v in m["ViewList"]["views"] if v["id"] == self.vid), None)

    def shape(self):
        layout = self.view and self.view["layout"]
        if not isinstance(layout, dict) or "Master" not in layout:
            return layout
        return layout["Master"].get("position"), layout["Master"]["master_pane"]

    def expect(self, label, position, master):
        end = time.time() + 5
        while self.shape() != (position, master) and time.time() < end:
            for m in self.c.drain(0.1):
                self.take(m)
        check(self.shape() == (position, master),
              f"{label}: {position}, master cell {master} ({self.shape()})")

    def expect_hand_arranged(self, label):
        end = time.time() + 5
        while not (self.view and self.view.get("custom_tree")) and time.time() < end:
            for m in self.c.drain(0.1):
                self.take(m)
        check(bool(self.view and self.view.get("custom_tree")), f"{label}: hand-arranged")


def make_view(r):
    """A View over every pane of the rig: (view id, watcher, its cell ids)."""
    r.c.send({"ViewCreate": {"name": "V"}})
    vid = next(m["ViewCreated"]["id"] for m in r.c.drain(0.8) if name_of(m) == "ViewCreated")
    r.c.send({"ViewAddCells": {"id": vid, "cells": [["Local", p] for p in r.panes]}})
    r.c.drain(0.3)
    w = Views(r, vid)
    end = time.time() + 5
    while not (w.view and len(w.view["cells"]) == len(r.panes)) and time.time() < end:
        for m in w.c.drain(0.1):
            w.take(m)
    return vid, w, [c["id"] for c in w.view["cells"]]


def case_view():
    r = Rig("view", extra="[layouts]\ncolumns = false")
    vid, w, cells = make_view(r)

    def set_layout(name):
        r.c.send({"ViewSetLayout": {"id": vid, "name": name}})

    set_layout("master_left")
    w.expect("ViewSetLayout master_left", "Left", None)
    r.c.send({"ViewSetFocus": {"id": vid, "cell_id": cells[2]}})
    r.c.send({"ViewSetMaster": {"id": vid}})
    w.expect("ViewSetMaster keeps the side", "Left", cells[2])
    r.c.send({"ViewCycleLayout": {"id": vid}})
    w.expect("the cycle keeps the master", "Right", cells[2])
    set_layout("master")
    w.expect("the switcher keeps the master", "Center", cells[2])
    set_layout("grid")
    set_layout("master_right")
    w.expect("grid forgets the master", "Right", None)
    r.c.send({"ViewSetFocus": {"id": vid, "cell_id": cells[1]}})
    r.c.send({"ViewSetMaster": {"id": vid}})
    w.expect("ViewSetMaster in master_right", "Right", cells[1])
    r.c.send({"ViewResizeCell": {"id": vid, "cell_id": cells[0], "dir": "Left", "amount": 5}})
    w.expect_hand_arranged("a resize")
    set_layout("master_left")
    w.expect("a hand arrangement forgets the master", "Left", None)
    r.c.send({"ViewSetMaster": {"id": vid}})
    w.expect("ViewSetMaster after the reset", "Left", cells[1])
    set_layout("bsp")
    r.c.send({"ViewSetMaster": {"id": vid}})
    w.expect("ViewSetMaster from bsp gives the centred layout", "Center", cells[1])
    set_layout("master_left")
    w.expect("master_left keeps it", "Left", cells[1])
    r.c.send({"ViewSetFocus": {"id": vid, "cell_id": cells[3]}})
    r.c.send({"ViewStackCell": {"id": vid, "cell_id": cells[3], "target": cells[1]}})
    w.expect_hand_arranged("a stack onto the master")
    r.c.send({"ViewCycleLayout": {"id": vid}})
    w.expect("the cycle out of a stack forgets the master", "Right", None)
    check(not w.view.get("custom_tree"), "and drops the stack")
    w.c.close()
    r.close()


def case_restart():
    r = Rig("restart", extra=PERSIST)
    a, b, c, d = r.panes
    r.set("master_right")
    r.focus(b)
    r.cmd("SetMaster")
    r.expect_side("before the restart", "right", b, [a, c, d])
    vid, w, cells = make_view(r)
    r.c.send({"ViewSetLayout": {"id": vid, "name": "master_right"}})
    r.c.send({"ViewSetFocus": {"id": vid, "cell_id": cells[3]}})
    r.c.send({"ViewSetMaster": {"id": vid}})
    w.expect("the View before the restart", "Right", cells[3])
    w.c.close()

    forget_sizes(r.dir)
    r.restart()
    check(r.tree_panes() == [a, b, c, d], "the restored tab holds the same panes")
    for pane in r.panes:
        r.run_cell(pane)
    r.expect_side("after the restart", "right", b, [a, c, d])
    w = Views(r, vid)
    w.expect("the View after the restart", "Right", cells[3])
    w.c.close()
    r.close()


CASES = {
    "shape": case_shape,
    "keep": case_keep,
    "set_master": case_set_master,
    "disabled": case_disabled,
    "close": case_close,
    "move": case_move,
    "view": case_view,
    "restart": case_restart,
}


def main():
    for name in sys.argv[1:] or CASES:
        print(f"--- {name}")
        CASES[name]()
    if fails:
        print(f"\nFAILED ({len(fails)}):")
        for f in fails:
            print("  -", f)
        sys.exit(1)
    print("\nALL PASS")


if __name__ == "__main__":
    main()
