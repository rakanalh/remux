#!/usr/bin/env python3
"""`[appearance] stack_style = "rows"` through the real client (PTY harness).

The server draws the title rows as ordinary cells, so the client changes
nothing. These cases prove that what the client does with a frame still fits:
keys, the mouse with a sidebar offsetting the content, Visual mode, the
sidebar edge test and its focus ring, the rename prompt, a remote whose own
config keeps the strip, and a View over the stack's panes.

Every marker is assembled by the pane's shell (`printf 'K%s' x` typed,
`Kx` searched for), so a typed line on screen is never mistaken for output.

Run: python3 tests/pty/stack_rows.py [case ...]
`view` compares against `$REMUX_MASTER_BIN` and SKIPs without it.
"""
import os
import re
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import pty_harness  # noqa: E402
from pty_harness import Tui  # noqa: E402
from rundirs import run_dir  # noqa: E402

sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "frame"))
from harness import Client  # noqa: E402

RUNDIR = run_dir("rmx-srowsp")
COLS, ROWS = 100, 24
SIDEBAR_W = 24
NAMES = ["api", "logs", "tests"]
ALT_H, ALT_J, ALT_K, ALT_L = b"\x1bh", b"\x1bj", b"\x1bk", b"\x1bl"
FAILS = []


def check(cond, msg, detail=""):
    print(("  PASS " if cond else "  FAIL ") + msg)
    if not cond:
        FAILS.append(msg)
        if detail:
            print(f"       {detail}")


def wait_for(pred, timeout=5.0, step=0.1):
    end = time.time() + timeout
    while time.time() < end:
        v = pred()
        if v:
            return v
        time.sleep(step)
    return pred()


def config(edge=None, size=SIDEBAR_W):
    if edge is None:
        return ""
    return f"""
[[sidebar]]
edge = "{edge}"
size = {size}
visible = true

  [[sidebar.panel]]
  plugin = "placeholder"
  weight = 1
"""


def title_of(line):
    m = re.fullmatch(r"[╭╰] (.*?) ─*[╮╯]", line)
    return m.group(1) if m else None


class Rig:
    def __init__(self, name, edge=None, size=SIDEBAR_W):
        self.name = name
        self.t = Tui(f"{RUNDIR}/{name}", cols=COLS, rows=ROWS, config=config(edge, size)).start()
        self.t.pump(1.0)

    def rows(self):
        return self.t.cell_rows()

    def rename(self, name):
        self.t.prefix(b"pr", 0.6)
        self.t.send(name, 0.3)
        self.t.send(b"\r", 0.6)

    def build(self, names=NAMES):
        """A stack of `names`, built with the default keys, the last one shown."""
        self.rename(names[0])
        for n in names[1:]:
            self.t.prefix(b"pa", 0.8)
            self.rename(n)
        return wait_for(lambda: self.t.pump(0.1) or self.parse())

    def slot(self):
        """Left column and width of the stack, from the first line that is a
        title of one of its members."""
        for y, row in enumerate(self.rows()):
            for m in re.finditer(r"╭ (\w+) ─", row):
                if m.group(1) in self.names_seen():
                    x0 = m.start()
                    return x0, row.index("╮", x0) - x0 + 1, y
        return None

    def names_seen(self):
        return set(NAMES) | {"renamed"}

    def parse(self):
        """The stack as `{above, title, below, y, rows, x0, w}`, or None unless
        every line is accounted for with the corners its place calls for."""
        s = self.slot()
        if s is None:
            return None
        x0, w, y0 = s
        lines = [r[x0:x0 + w] for r in self.rows()[y0:ROWS - 1]]
        above, i = [], 0
        while i + 1 < len(lines) and lines[i + 1][:1] == "╭":
            above.append(lines[i])
            i += 1
        top, j = lines[i], i + 1
        while j < len(lines) and lines[j][:1] == "│" and lines[j][-1:] == "│":
            j += 1
        if j >= len(lines) or lines[j] != "╰" + "─" * (w - 2) + "╯":
            return None
        below = []
        k = j + 1
        while k < len(lines) and lines[k][:1] == "╰" and lines[k][-1:] == "╯" and title_of(lines[k]):
            below.append(lines[k])
            k += 1
        if not all(t[:1] == "╭" and t[-1:] == "╮" for t in above + [top]):
            return None
        return {"above": [title_of(s) for s in above], "title": title_of(top),
                "below": [title_of(s) for s in below], "y": y0 + i, "rows": j - i - 1,
                "x0": x0, "w": w}

    def shown(self):
        return (self.parse() or {}).get("title")

    def box_text(self):
        p = self.parse()
        return "\n".join(r[p["x0"] + 1:p["x0"] + p["w"] - 1]
                         for r in self.rows()[p["y"] + 1:p["y"] + 1 + p["rows"]])

    def cursor_in_box(self):
        p = self.parse()
        x, y = self.t.screen.cursor.x, self.t.screen.cursor.y
        return (p is not None and p["x0"] < x < p["x0"] + p["w"] - 1
                and p["y"] < y <= p["y"] + p["rows"]), (x, y, p)

    def mark(self, word, t=0.8):
        self.t.send(f"printf 'K%s\\n' {word}\r", t)

    def sgr(self, b, x, y, release=False):
        self.t.child.send(f"\x1b[<{b};{x + 1};{y + 1}{'m' if release else 'M'}".encode())

    def click(self, x, y):
        self.sgr(0, x, y)
        time.sleep(0.05)
        self.sgr(0, x, y, release=True)
        self.t.pump(0.6)

    def drag(self, at, to, steps=4):
        self.sgr(0, *at)
        time.sleep(0.05)
        for i in range(1, steps + 1):
            self.sgr(32, at[0] + (to[0] - at[0]) * i // steps, at[1] + (to[1] - at[1]) * i // steps)
            time.sleep(0.06)
        self.sgr(0, *to, release=True)
        self.t.pump(0.8)

    def row_y(self, name):
        p = self.parse()
        if name in p["above"]:
            return p["y"] - len(p["above"]) + p["above"].index(name)
        return p["y"] + p["rows"] + 2 + p["below"].index(name)

    def sidebar_focused(self):
        return "focused" in "\n".join(self.rows())

    def close(self):
        check(self.t.alive(), f"{self.name}: the client is alive")
        self.t.kill()
        for which in ("server", "client"):
            check("panicked at" not in self.t.log(which), f"{self.name}: no panic in {which}.log")


def expect(r, above, title, below, label):
    p = wait_for(lambda: r.t.pump(0.1) or (r.parse() or {}).get("title") == title and r.parse())
    got = p and (p["above"], p["title"], p["below"])
    check(got == (above, title, below), f"{label}: rows {above} / box {title} / rows {below}", got)
    ok, where = r.cursor_in_box()
    check(ok, f"{label}: the cursor is in the box", where)


def case_keys():
    r = Rig("keys")
    try:
        r.build()
        expect(r, ["api", "logs"], "tests", [], "built")
        r.mark("tests")
        check("Ktests" in r.box_text(), "the typed line ran in the tests box")
        r.t.prefix(b"p[", 0.8)
        expect(r, ["api"], "logs", ["tests"], "Prefix p [")
        check("Ktests" not in "\n".join(r.rows()), "the tests pane's output is not on screen while logs is shown")
        r.mark("logs")
        check("Klogs" in r.box_text(), "typing reaches the logs box")
        r.t.send(ALT_K, 0.8)
        expect(r, [], "api", ["logs", "tests"], "Alt+k")
        r.mark("api")
        r.t.send(ALT_J, 0.8)
        expect(r, ["api"], "logs", ["tests"], "Alt+j")
        r.t.send(ALT_J, 0.8)
        expect(r, ["api", "logs"], "tests", [], "Alt+j again")
        body = r.box_text()
        check("Ktests" in body and "Kapi" not in body and "Klogs" not in body,
              "each line reached only the pane shown when it was typed", body)
    finally:
        r.close()


def case_click():
    r = Rig("click", "left")
    try:
        r.build()
        p = r.parse()
        check(p is not None and p["x0"] == SIDEBAR_W, f"the stack starts after the sidebar ({p and p['x0']})")
        x0, w = p["x0"], p["w"]
        for name, x in (("api", x0 + 3), ("logs", x0 + w // 2), ("api", x0 + w - 1), ("tests", x0 + 2)):
            r.click(x, r.row_y(name))
            got = wait_for(lambda: r.t.pump(0.1) or r.shown() == name and r.shown())
            check(got == name, f"a click at screen column {x} on the {name} row expands it ({got})")
        ok, where = r.cursor_in_box()
        check(ok, "the cursor is in the box after the clicks", where)
    finally:
        r.close()


def case_visual():
    r = Rig("visual")
    try:
        r.build()
        r.t.prefix(b"p[", 0.8)
        expect(r, ["api"], "logs", ["tests"], "logs shown")
        r.t.send("clear\r", 0.6)
        r.t.send("printf 'VIS%s\\n' ME\r", 0.8)
        p = r.parse()
        line = [y for y in range(p["y"] + 1, p["y"] + 1 + p["rows"]) if r.rows()[y][p["x0"] + 1:].startswith("VISME")]
        check(len(line) == 1, f"the marker is in the box ({line})")
        if len(line) != 1:
            return
        y = line[0]
        before = len(r.t.yanks())
        r.t.prefix(b"v", 0.8)
        r.t.send("k", 0.4)
        for _ in range(4):
            r.t.send("h", 0.15)
        r.t.send("v", 0.3)
        for _ in range(4):
            r.t.send("l", 0.15)
        r.t.send("y", 1.0)
        got = r.t.yanks()[before:]
        check(got == ["VISME"], f"Visual mode yanks the box's own line ({got})")
        r.t.send(b"\x1b", 0.4)

        before = len(r.t.yanks())
        r.drag((p["x0"] + 1, y), (p["x0"] + 5, y))
        got = r.t.yanks()[before:]
        check(got == ["VISME"], f"a drag-selection in the box copies its text ({got})")

        before = len(r.t.yanks())
        r.drag((p["x0"] + 3, y), (p["x0"] + 20, r.row_y("api")))
        got = r.t.yanks()[before:]
        joined = "".join(got)
        check(got != [] and not re.search(r"[╭╮╰╯─│]|api|tests", joined),
              f"a drag onto the row above stays in the box ({got})")
        expect(r, ["api"], "logs", ["tests"], "after the drags")
    finally:
        r.close()


def case_sidebar_edge():
    r = Rig("sidebar_edge", "bottom", 6)
    try:
        r.build()
        r.t.send(ALT_K, 0.8)
        r.t.send(ALT_K, 0.8)
        expect(r, [], "api", ["logs", "tests"], "Alt+k twice")
        r.t.send(ALT_J, 0.8)
        expect(r, ["api"], "logs", ["tests"], "Alt+j to the next row")
        r.t.send(ALT_J, 0.8)
        expect(r, ["api", "logs"], "tests", [], "Alt+j to the last row")
        check(not r.sidebar_focused(), "the sidebar is not focused yet")
        r.t.send(ALT_J, 0.8)
        check(r.sidebar_focused(), "Alt+j from the last row enters the bottom sidebar")
        r.mark("sb")
        check("Ksb" not in "\n".join(r.rows()), "a typed line reaches no pane")
        r.t.send(ALT_K, 0.8)
        check(not r.sidebar_focused(), "Alt+k leaves the sidebar")
        expect(r, ["api", "logs"], "tests", [], "back from the sidebar")
        r.mark("back")
        check("Kback" in r.box_text(), "typing reaches the tests box again")
    finally:
        r.close()


def colours(r, cells):
    buf = r.t.screen.buffer
    return [(buf[y][x].data, buf[y][x].fg, buf[y][x].bg) for x, y in cells]


def case_sidebar_ring():
    r = Rig("sidebar_ring", "left")
    try:
        r.build()
        r.t.prefix(b"p[", 0.8)
        r.t.prefix(b"p[", 0.8)
        expect(r, [], "api", ["logs", "tests"], "api shown")
        p = r.parse()
        x0, w, top, bottom = p["x0"], p["w"], p["y"], p["y"] + p["rows"] + 1
        box = [(x0, top), (x0 + w - 1, top), (x0, top + 2), (x0 + w - 1, top + 2), (x0, bottom), (x0 + w - 1, bottom)]
        rows = [(x, y) for y in (r.row_y("logs"), r.row_y("tests")) for x in range(x0, x0 + w)]
        lit_box, lit_rows = colours(r, box), colours(r, rows)
        r.t.send(ALT_H, 1.0)
        check(r.sidebar_focused(), "Alt+h from the first member enters the left sidebar")
        dim_box, dim_rows = colours(r, box), colours(r, rows)
        check(all(a[1] != b[1] for a, b in zip(lit_box, dim_box)),
              "the box frame dims while the sidebar has the keyboard", (lit_box, dim_box))
        check(dim_rows == lit_rows, "the title rows do not change", [a for a, b in zip(lit_rows, dim_rows) if a != b][:4])
        r.t.send(ALT_L, 1.0)
        check(not r.sidebar_focused() and colours(r, box) == lit_box, "Alt+l lights the box frame again")
        expect(r, [], "api", ["logs", "tests"], "back from the sidebar")
    finally:
        r.close()


def case_rename():
    r = Rig("rename")
    try:
        r.build()
        r.t.prefix(b"p[", 0.8)
        expect(r, ["api"], "logs", ["tests"], "logs shown")
        r.t.prefix(b"pr", 0.6)
        r.t.send("renamed", 0.4)
        prompt = "\n".join(r.rows())
        check("Rename Pane" in prompt and "renamed" in prompt, "the rename prompt shows the typed name")
        r.t.send(b"\r", 0.8)
        expect(r, ["api"], "renamed", ["tests"], "after the rename")
        r.mark("after")
        check("Kafter" in r.box_text(), "typing reaches the renamed box")
    finally:
        r.close()


def case_remote():
    import sidebar_sessions as h
    h.RUN = run_dir("rmx-srowsp-r")
    h.SOCK1 = f"{h.RUN}/run/remux.sock"
    h.SOCK2 = f"{h.RUN}/run2/remux.sock"
    h.BIN = os.path.abspath(pty_harness.BIN)
    h.setup_dirs()
    h.write_config(f"{h.RUN}/cfg-none", '[appearance]\nstack_style = "tabs"\n')
    local_env, remote_env = h.env_local(f"{h.RUN}/cfg-remote"), h.env_remote()
    h.start_server(h.SOCK1, local_env)
    h.start_server(h.SOCK2, remote_env)
    wires = []
    child = None
    try:
        for sock, sess in ((h.SOCK1, "loc"), (h.SOCK2, "rem")):
            w = h.Wire(sock)
            wires.append(w)
            w.send({"CreateSession": {"name": sess, "folder": None}})
            w.send({"Attach": {"session_name": sess}})
            w.send({"Resize": {"cols": 74, "rows": 29}})
            time.sleep(0.4)
            w.send({"Command": "PaneStackAdd"})
            time.sleep(0.4)
        child, screen, pump = h.spawn(h.base_env(f"{h.RUN}/run", f"{h.RUN}/state", f"{h.RUN}/data", f"{h.RUN}/cfg-remote"))
        pump(3.0)

        def look(sess):
            child.send(b"\x1b2")
            pump(0.5)
            h.select_row(child, screen, pump, sess)
            child.send(b"\r")
            pump(2.5)
            body = h.content_rows(screen)
            strip = [l for l in body if re.search(r"╭ +sh +\| +sh ", l)]
            rows = [l for l in body if re.match(r"╭ sh ─+╮$", l.strip())]
            return body, strip, rows

        body, strip, rows = look("loc")
        check(len(strip) == 0 and len(rows) == 2, "the local stack (default config) has title rows", "\n".join(body))
        body, strip, rows = look("rem")
        check(len(strip) == 1 and len(rows) == 0, "the remote's stack (its config: tabs) has the strip", "\n".join(body))
        check(child.isalive(), "remote: the client is alive")
        for state in (f"{h.RUN}/state", f"{h.RUN}/state2"):
            for name in ("server.log", "client.log"):
                path = f"{state}/remux/{name}"
                text = open(path, errors="replace").read() if os.path.exists(path) else ""
                check("panicked at" not in text, f"remote: no panic in {os.path.basename(state)}/{name}")
    finally:
        if child is not None:
            h.teardown(child)
        for w in wires:
            w.close()
        h.kill_relays(h.RUN)
        for env in (local_env, remote_env):
            subprocess.run([h.BIN, "stop"], env=env, stdout=subprocess.DEVNULL,
                           stderr=subprocess.DEVNULL, timeout=10)


def view_capture(binary, name):
    """The screen of a client showing a View whose three cells alias the
    members of a stack. The session manager lists a stack as one entry, so the
    View is made over the wire and entered through the switcher; the client
    leaves for a second tab first, so no cell's pane is shown in the session."""
    pty_harness.BIN = binary
    r = Rig(name)
    try:
        r.build()
        r.t.send(b"\x1bt", 0.8)
        c = Client(f"{r.t.rundir}/run/remux.sock")
        c.hello()
        c.send({"ViewCreate": {"name": "V1"}})
        vid = next(m["ViewCreated"]["id"] for m in c.drain(0.8) if "ViewCreated" in m)
        c.send({"ViewAddCells": {"id": vid, "cells": [["Local", p] for p in (1, 2, 3)]}})
        c.drain(0.8)
        c.close()
        r.t.send(b"\x1bs", 1.0)
        r.t.send("k", 0.4)
        r.t.send(b"\r", 2.0)
        buf = r.t.screen.buffer
        cells = [[(buf[y][x].data, buf[y][x].fg, buf[y][x].bg, buf[y][x].bold) for x in range(COLS)]
                 for y in range(ROWS)]
        return cells, r.rows()
    finally:
        r.close()


def case_view():
    master = os.environ.get("REMUX_MASTER_BIN")
    if not master:
        print("  SKIP view: set REMUX_MASTER_BIN to a master build")
        return
    here = pty_harness.BIN
    try:
        mine, text = view_capture(here, "view")
        theirs, master_text = view_capture(master, "view-master")
    finally:
        pty_harness.BIN = here
    check("V1" in text[-1] and all(any(n in l for l in text[:-1]) for n in NAMES),
          "the View shows a cell for each member", "\n".join(text))
    diff = [(y, x, mine[y][x], theirs[y][x]) for y in range(ROWS) for x in range(COLS) if mine[y][x] != theirs[y][x]]
    check(diff == [], f"every cell of the View draws as on master ({len(diff)} differ)",
          "\n".join(text) + "\n----- master -----\n" + "\n".join(master_text) + f"\n{diff[:6]}")


CASES = {n[len("case_"):]: f for n, f in list(globals().items()) if n.startswith("case_")}


def main():
    names = sys.argv[1:] or list(CASES)
    for n in names:
        if n not in CASES:
            raise SystemExit(f"unknown case {n}; known: {', '.join(CASES)}")
    for n in names:
        print(f"[{n}]")
        CASES[n]()
    print()
    if FAILS:
        print(f"FAILED {len(FAILS)}:")
        for f in FAILS:
            print("  - " + f)
        sys.exit(1)
    print("ALL PASS")


if __name__ == "__main__":
    main()
