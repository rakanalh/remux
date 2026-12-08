#!/usr/bin/env python3
"""The agents panel when its agents do not all fit.

The report: the user was in an agent pane whose row was below the panel's
window. The window followed only the panel's own selection, and nothing said
that more rows existed, so the agent looked missing from the list.

One session, ten tabs, a stand-in `claude` in each, and a panel too short to
hold them all. The client is left on the LAST tab, so the focused pane's row is
the last row and starts outside the selection's window.

  1  without the keyboard, the panel shows the focused pane's row, marked with
     the current-pane band, and the cue counts the rows above it
  2  with the keyboard, `g` puts the window back on the selection: the focused
     row is hidden and the cue counts the rows below
  3  a click on the cue's row selects nothing. A guard only: that row was never
     a list row, so this passes without the cue too
  4  leaving the panel brings the focused row back into view
  5  two clicks on the first row of that scrolled window land on THAT agent's
     pane: the first click gives the panel the keyboard, and the window must
     not scroll by the selection under the pointer

Every row name is the pane's title, which the stand-in assembles from its own
`$REMUX_PANE`, so a typed command line can never match it.

Run from the repo root:
    python3 tests/pty/sidebar_agents_overflow.py [-v]
"""
import json
import os
import re
import socket
import struct
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from pty_harness import BIN, PROTOCOL_VERSION, Tui, install_agent_standin  # noqa: E402
from rundirs import run_dir  # noqa: E402

RUN = run_dir("rmx-agover")
SOCK = f"{RUN}/run/remux.sock"
VERBOSE = "-v" in sys.argv

COLS, ROWS = 100, 20
SIDEBAR_W = 26
FRAME = 1
HEADER_ROWS = 2
ROW_H = 2
PAD = 1
TABS = 10

CFG = f"""
[keybindings.command]
"Alt-2" = "SidebarFocusLeft"

[[sidebar]]
edge = "left"
size = {SIDEBAR_W}
visible = true

  [[sidebar.panel]]
  plugin = "agents"
  weight = 1
"""

AGENT = """#!/bin/sh
printf '\\033]2;AG%s\\007' "$REMUX_PANE"
printf 'agent up\\n'
while read line; do :; done
"""

FAILURES = []


def check(name, cond, detail=""):
    if cond:
        print(f"  PASS  {name}")
    else:
        print(f"  FAIL  {name}\n        {detail}")
        FAILURES.append(name)


class Wire:
    def __init__(self):
        self.s = socket.socket(socket.AF_UNIX)
        self.s.connect(SOCK)
        self.s.settimeout(3.0)
        self.buf = b""
        self.send({"protocol_version": PROTOCOL_VERSION, "remux_version": "harness"})
        self.recv()

    def send(self, obj):
        b = json.dumps(obj).encode()
        self.s.sendall(struct.pack(">I", len(b)) + b)

    def recv(self):
        while len(self.buf) < 4:
            self.buf += self.s.recv(65536)
        n = struct.unpack(">I", self.buf[:4])[0]
        while len(self.buf) < 4 + n:
            self.buf += self.s.recv(65536)
        body, self.buf = self.buf[4:4 + n], self.buf[4 + n:]
        return json.loads(body)

    def type(self, text, settle=0.4):
        self.send({"Input": {"data": list(text.encode())}})
        time.sleep(settle)

    def focused_pane(self):
        self.send("ListSessionTree")
        end = time.time() + 3.0
        while time.time() < end:
            msg = self.recv()
            if isinstance(msg, dict) and "SessionTree" in msg:
                body = msg["SessionTree"]
                sessions = list(body["unfiled"]) + [
                    s for f in body["folders"] for s in f["sessions"]
                ]
                for sess in sessions:
                    for t in sess["tabs"]:
                        if t.get("is_active"):
                            for p in t["panes"]:
                                if p["is_focused"]:
                                    return p["id"]
        raise SystemExit("no focused pane in the tree")

    def close(self):
        self.s.close()


def theme_default_rgb(role):
    needle = f"{role}: ThemeColor::Rgb("
    for line in open("src/config/theme.rs"):
        if needle in line:
            rgb = line.split(needle)[1].split(")")[0]
            return "".join(f"{int(v):02x}" for v in rgb.split(","))
    raise SystemExit(f"no Rgb default for {role}")


CURRENT_BG = theme_default_rgb("sidebar_current_bg")
SELECTION_BG = theme_default_rgb("sidebar_selection_bg")


def panel_rows(tui):
    rows = tui.cell_rows()
    return [r[FRAME:SIDEBAR_W - FRAME].rstrip() for r in rows[FRAME:ROWS - FRAME]]


def band_rows(tui, colour):
    """Panel rows painted edge to edge in `colour`."""
    out = []
    for y in range(HEADER_ROWS, ROWS - 2 * FRAME):
        line = tui.screen.buffer[FRAME + y]
        if all(str(line[x].bg) == colour for x in range(FRAME, SIDEBAR_W - FRAME)):
            out.append(y)
    return out


def row_of(tui, needle):
    """The panel row whose name line is exactly the agent `needle`."""
    for y, r in enumerate(panel_rows(tui)):
        if r[PAD + 2:].strip() == needle:
            return y
    return None


def shown_agents(tui):
    return [r for r in panel_rows(tui) if r[PAD + 2:].startswith("AG")]


def top_hidden(tui):
    return panel_rows(tui)[1].strip().startswith("\u2191")


def click(tui, screen_y):
    x = FRAME + PAD + 3
    tui.send(f"\x1b[<0;{x + 1};{screen_y + 1}M\x1b[<0;{x + 1};{screen_y + 1}m".encode(), 0.6)


def pane_title(tui):
    """The title on the content pane's top border: `╭ AG7 ───`."""
    border = tui.cell_rows()[0][SIDEBAR_W:]
    m = re.match(r"\u256d (AG\d+) ", border)
    return m.group(1) if m else None


def wait_for(tui, cond, timeout=10.0):
    end = time.time() + timeout
    while time.time() < end:
        tui.pump(0.3)
        if cond():
            return True
    return False


def dump(tui, label):
    if VERBOSE:
        tui.dump(label)


def main():
    if not os.path.exists(BIN):
        raise SystemExit(f"no binary at {BIN}: run cargo build")
    print(f"binary {BIN} mtime {time.ctime(os.path.getmtime(BIN))}")
    bindir = f"{RUN}-bin"
    install_agent_standin(bindir, "claude", AGENT)
    tui = Tui(RUN, cols=COLS, rows=ROWS, config=CFG, own_server=True,
              extra_env={"PATH": f"{bindir}:/usr/bin:/bin"})
    tui.start()
    try:
        run(tui)
    finally:
        for name in ("client.log", "server.log"):
            path = f"{RUN}/state/remux/{name}"
            if os.path.exists(path):
                body = open(path, errors="replace").read()
                check(f"no panic in {name}", "panicked at" not in body, body[-800:])
        tui.kill()
    if FAILURES:
        print(f"\n{len(FAILURES)} FAILED: {FAILURES}")
        sys.exit(1)
    print("\nall passed")


def run(tui):
    w = Wire()
    w.send({"Attach": {"session_name": "main"}})
    time.sleep(0.4)
    w.type("claude\n")
    for _ in range(TABS - 1):
        w.send({"Command": "TabNew"})
        time.sleep(0.4)
        w.type("claude\n")
    last = w.focused_pane()
    w.send("Detach")
    w.close()
    last_name = f"AG{last}"

    # Not the cue: a build without one must still reach the checks below and
    # fail THEM, rather than failing here and testing nothing.
    def all_listed():
        return len(shown_agents(tui)) >= 3

    if not wait_for(tui, all_listed, 20.0):
        dump(tui, "never listed")
        check("the panel lists the agents", False, "\n".join(panel_rows(tui)))
        return

    # 1. The focused row is shown and marked while the panel has no keyboard.
    shown = wait_for(tui, lambda: row_of(tui, last_name) is not None, 6.0)
    dump(tui, "unfocused")
    y = row_of(tui, last_name)
    check("the focused pane's row is on screen without the keyboard", shown,
          "\n".join(panel_rows(tui)))
    check("its row carries the current-pane band",
          y is not None and band_rows(tui, CURRENT_BG) == [y, y + 1],
          f"row {y}, bands {band_rows(tui, CURRENT_BG)}")
    hidden = TABS - len(shown_agents(tui))
    check("the cue counts the rows above",
          panel_rows(tui)[1].strip() == f"↑ {hidden} more",
          repr(panel_rows(tui)[1]))

    # 2. With the keyboard, `g` scrolls by the selection alone.
    tui.send(b"\x1b2", 0.5)
    tui.send(b"g", 0.6)
    dump(tui, "focused, g")
    check("with the keyboard the window follows the selection",
          row_of(tui, last_name) is None and band_rows(tui, SELECTION_BG) == [2, 3],
          "\n".join(panel_rows(tui)))
    check("the cue counts the rows below",
          panel_rows(tui)[1].strip() == f"↓ {hidden} more",
          repr(panel_rows(tui)[1]))

    # 3. A click on the cue line is not a row.
    before = band_rows(tui, SELECTION_BG)
    cue_x, cue_y = FRAME + PAD + 1, FRAME + 1
    tui.send(f"\x1b[<0;{cue_x + 1};{cue_y + 1}M\x1b[<0;{cue_x + 1};{cue_y + 1}m".encode(), 0.6)
    dump(tui, "after cue click")
    check("a click on the cue's row selects nothing (guard)",
          band_rows(tui, SELECTION_BG) == before,
          f"{before} -> {band_rows(tui, SELECTION_BG)}")
    check("and the client is still alive", tui.child.isalive())

    # 4. Leaving the panel brings the focused row back.
    tui.send(b"\x1bl", 0.8)
    back = wait_for(tui, lambda: row_of(tui, last_name) is not None, 4.0)
    dump(tui, "left the panel")
    check("leaving the panel shows the focused row again", back,
          "\n".join(panel_rows(tui)))

    # 5. Two clicks on the first row of that shifted window go to THAT agent.
    # The first click gives the panel the keyboard; the window must not move
    # under the pointer before the second one.
    target = panel_rows(tui)[HEADER_ROWS][PAD + 2:].strip()
    check("the window is scrolled past the first agent",
          target.startswith("AG") and top_hidden(tui), "\n".join(panel_rows(tui)))
    click(tui, FRAME + HEADER_ROWS)
    dump(tui, "after the first click")
    click(tui, FRAME + HEADER_ROWS)
    landed = wait_for(tui, lambda: pane_title(tui) == target, 4.0)
    dump(tui, "after the second click")
    check(f"a double click on {target} lands on {target}", landed,
          f"the pane on screen is {pane_title(tui)!r}")


if __name__ == "__main__":
    main()
