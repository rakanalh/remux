#!/usr/bin/env python3
"""The two new ways to open the pane menu, through the REAL client (PTY harness).

* A right click with `[mouse] menu_modifier` held (Alt by default) opens the
  remux menu over an application that tracks the mouse; neither the press nor
  the release reaches the application. A plain right click still does.
* `Prefix p Space` (`PaneMenu`) opens the focused pane's menu from the keyboard.

Clicks are the SGR sequences a terminal sends: button 2 plain, 10 with Alt,
18 with Ctrl. The application is `tests/pty/mouse_stub.sh`, which writes every
byte it is sent to a file, and that FILE is the evidence, never the screen.
"Nothing reached the stub" is proved with a barrier: after the events under
test, one `Z` is typed into the stub pane and the harness waits for it to land,
then compares the file with what it held before. Keys from one terminal reach
the server in order, so a report the client sent first would be in the file
before the `Z`. A plain click proves the rig before and after each such check.

Run: python3 tests/pty/menu_triggers.py [case ...]
"""
import os
import re
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from pty_harness import Tui, sm_compose_view  # noqa: E402
from rundirs import run_dir  # noqa: E402

BASE = run_dir("rmx-mtrig")
DIRS = {
    "alt": f"{BASE}/rmx-mtrig",
    "ctrl": f"{BASE}/rmx-mtrig-c",
    "none": f"{BASE}/rmx-mtrig-n",
    "bad": f"{BASE}/rmx-mtrig-b",
}
STUB = os.path.join(os.path.dirname(os.path.abspath(__file__)), "mouse_stub.sh")
COLS, ROWS = 100, 30
PRESS = re.compile(rb"\x1b\[<2;(\d+);(\d+)M")
RELEASE = re.compile(rb"\x1b\[<2;(\d+);(\d+)m")
WIDTH = re.compile(r"W<(\d+) (\d+)>")
MENU_LABELS = ("Fullscreen zoom", "Float zoom", "Unzoom", "Split right",
               "Split down", "Rename", "Close")
BUTTON = {"plain": 2, "alt": 10, "ctrl": 18}
AT = (20, 10)

FAILS = []
COUNTS = {}


def check(case, cond, msg):
    COUNTS.setdefault(case, [0, 0])
    COUNTS[case][0 if cond else 1] += 1
    print(("  PASS " if cond else "  FAIL ") + f"{case}: {msg}")
    if not cond:
        FAILS.append(f"{case}: {msg}")


def read(path):
    try:
        with open(path, "rb") as f:
            return f.read()
    except FileNotFoundError:
        return b""


def wait_for(pred, t, timeout=6.0):
    end = time.time() + timeout
    while time.time() < end:
        v = pred()
        if v:
            return v
        t.pump(0.15)
    return pred()


def press(t, kind, at, wait=0.4):
    t.send(f"\x1b[<{BUTTON[kind]};{at[0]};{at[1]}M".encode(), wait)


def release(t, kind, at, wait=0.5):
    t.send(f"\x1b[<{BUTTON[kind]};{at[0]};{at[1]}m".encode(), wait)


def menu_up(t):
    return t.has("Split right")


def selected(t):
    """The label of the highlighted menu row: the one row whose label cells
    are drawn on a different background from the other rows'."""
    found = []
    for y, line in enumerate(t.cell_rows()):
        for label in MENU_LABELS:
            x = line.find(label)
            if x >= 0:
                found.append((label, t.screen.buffer[y][x].bg))
    bgs = [bg for _, bg in found]
    odd = [label for label, bg in found if bgs.count(bg) == 1]
    return odd[0] if len(odd) == 1 and len(found) > 2 else None


def menu_left(t):
    for line in t.cell_rows():
        x = line.find("Split right")
        if x >= 0:
            return x
    return None


def bar(t):
    return t.rows_text()[ROWS - 1]


def width(t, tag):
    """Have the focused pane's shell print its `stty size` and return the
    columns. The marker is assembled by printf, so the typed line never
    matches it."""
    t.send(f"printf '{tag}%s' 'W<' ; stty size | tr -d '\\n' ; printf '>\\n'\r", 0.6)
    pat = re.compile(re.escape(tag) + r"W<(\d+) (\d+)>")

    def find():
        hits = [m for line in t.rows_text() for m in pat.finditer(line)]
        return hits[-1] if hits else None

    m = wait_for(find, t)
    return int(m.group(2)) if m else None


class Rig:
    def __init__(self, name, config):
        self.name = name
        self.at = (50, 10) if name == "bad" else AT
        self.t = Tui(DIRS[name], cols=COLS, rows=ROWS, config=config).start()
        self.stub = f"{DIRS[name]}/stub.bin"
        self.t.send(f"sh {STUB} {self.stub}\r", 0.5)
        ok = wait_for(lambda: self.t.has("STUB:ready") and os.path.exists(self.stub), self.t)
        if not ok:
            self.t.dump("no stub")
            raise SystemExit(f"{name}: the stub never started")
        self.t.pump(0.4)

    def barrier(self):
        before = read(self.stub).count(b"Z")
        self.t.send(b"Z", 0.2)
        return wait_for(lambda: read(self.stub).count(b"Z") > before, self.t)

    def unchanged(self, case, before, label):
        ok = self.barrier()
        after = read(self.stub)
        check(case, ok and after == before + b"Z",
              f"{label}: the stub got only the barrier byte ({after[len(before):]!r})")

    def click_reaches(self, case, kind, label):
        before = read(self.stub)
        press(self.t, kind, self.at)
        release(self.t, kind, self.at)
        self.barrier()
        new = read(self.stub)[len(before):].replace(b"Z", b"")
        check(case, len(PRESS.findall(new)) == 1 and len(RELEASE.findall(new)) == 1,
              f"{label}: the stub got exactly one press and one release ({new!r})")
        check(case, not menu_up(self.t), f"{label}: no menu on screen")

    def finish(self, case):
        alive = self.t.alive()
        self.t.kill()
        check(case, alive, f"{self.name}: the client is alive at the end")
        for which in ("client", "server"):
            check(case, "panicked at" not in self.t.log(which), f"{self.name}: no panic in {which}.log")


def opens_menu_and_nothing_reaches(r, case, kind, label, release_kind=None):
    """The press and the release go out in ONE write, so the release reaches
    the client before the server's `ContextMenu` does. An open menu takes the
    release itself, and a release sent after the menu opened would never test
    the server's rule for it."""
    before = read(r.stub)
    releases = releases_seen(r)
    (x, y) = r.at
    rk = release_kind or kind
    r.t.send(f"\x1b[<{BUTTON[kind]};{x};{y}M\x1b[<{BUTTON[rk]};{x};{y}m".encode(), 0.3)
    up = wait_for(lambda: menu_up(r.t), r.t, 3.0)
    check(case, up, f"{label}: the menu is on screen")
    wait_for(lambda: releases_seen(r) > releases, r.t, 3.0)
    check(case, releases_seen(r) == releases + 1,
          f"{label}: the server handled the release ({releases} -> {releases_seen(r)})")
    r.t.send(b"\x1b", 0.5)
    check(case, not menu_up(r.t), f"{label}: Esc closes the menu")
    r.unchanged(case, before, label)


def releases_seen(r):
    """The button releases the server has handled for this client. A forced
    release the client never sent would leave the release rule untested."""
    return sum(1 for line in r.t.log("server").splitlines()
               if "server: MouseClick" in line and "release=true" in line)


# -- mouse cases ---------------------------------------------------------------

def case_plain(r):
    r.click_reaches("plain", "plain", "plain right click")


def case_alt(r):
    opens_menu_and_nothing_reaches(r, "alt", "alt", "Alt+right")
    r.click_reaches("alt", "plain", "a plain click afterwards")


def case_alt_release_bare(r):
    opens_menu_and_nothing_reaches(r, "alt_release_bare", "alt", "Alt+press, bare release",
                                   release_kind="plain")
    r.click_reaches("alt_release_bare", "plain", "a plain click afterwards")


def case_human(r):
    """The order a person produces: press, the menu opens, then the release.
    The open menu takes the release, so the server never sees it; a plain
    click afterwards must still reach the stub as exactly one pair."""
    case = "human"
    before = read(r.stub)
    press(r.t, "alt", r.at)
    up = wait_for(lambda: menu_up(r.t), r.t, 3.0)
    check(case, up, "Alt+press: the menu is on screen")
    release(r.t, "alt", r.at)
    check(case, menu_up(r.t), "the release leaves the menu open")
    r.t.send(b"\x1b", 0.5)
    check(case, not menu_up(r.t), "Esc closes the menu")
    r.unchanged(case, before, "press, menu, release")
    r.click_reaches(case, "plain", "a plain click afterwards")


def case_ctrl(r):
    r.click_reaches("ctrl", "plain", "plain click first")
    opens_menu_and_nothing_reaches(r, "ctrl", "ctrl", "Ctrl+right")
    r.click_reaches("ctrl", "alt", "Alt+right with menu_modifier = ctrl")


def case_none(r):
    r.click_reaches("none", "alt", "Alt+right with menu_modifier = none")
    r.click_reaches("none", "ctrl", "Ctrl+right with menu_modifier = none")
    r.click_reaches("none", "plain", "plain click")


def case_bad_value(r):
    check("bad_value", r.t.has("placeholder"), "the sidebar is painted, so the config loaded")
    log = r.t.log("client")
    check("bad_value", "menu_modifier" in log and '"shift"' in log,
          "client.log warns about menu_modifier naming shift")
    check("bad_value", log.count('menu_modifier = "shift"') == 1,
          "the warning is logged once at load")
    r.click_reaches("bad_value", "plain", "plain click")
    opens_menu_and_nothing_reaches(r, "bad_value", "alt", "Alt+right falls back to alt")
    check("bad_value", log.count('menu_modifier = "shift"') == r.t.log("client").count('menu_modifier = "shift"'),
          "no warning per click")


# -- key cases -------------------------------------------------------------------

def open_by_key(t):
    t.prefix(b"p", 0.3)
    t.send(b" ", 0.6)
    return wait_for(lambda: menu_up(t), t, 3.0)


def pick(t, label):
    for _ in range(len(MENU_LABELS) + 1):
        if selected(t) == label:
            break
        t.send(b"\x1b[B", 0.3)
    ok = selected(t) == label
    t.send(b"\r", 0.8)
    return ok


def case_key_over_app(r):
    case = "key_over_app"
    before = read(r.stub)
    up = open_by_key(r.t)
    check(case, up, "Prefix p Space opens the menu over the tracking app")
    check(case, pick(r.t, "Split right"), "Down reaches Split right")
    check(case, not menu_up(r.t), "the menu is gone after Enter")
    cols = width(r.t, "OA")
    check(case, cols is not None and cols < COLS // 2 + 2,
          f"a new pane to the right reports a narrower width ({cols})")
    check(case, "NORMAL" in bar(r.t), f"the bar reads Normal ({bar(r.t).strip()!r})")
    r.t.send(b"\x1bh", 0.5)
    r.unchanged(case, before, "no mouse report and no menu key reached the stub")
    r.t.send(b"\x1bl", 0.5)


def case_key_anchor(r):
    case = "key_anchor"
    r.t.prefix(b"t", 0.3)
    r.t.send(b"n", 1.0)
    r.t.prefix(b"p", 0.3)
    r.t.send(b"v", 1.0)
    cols = width(r.t, "KA")
    check(case, cols is not None and cols < COLS // 2 + 2,
          f"the focused pane is the right half of a split ({cols})")
    up = open_by_key(r.t)
    check(case, up, "the menu opens")
    left = menu_left(r.t)
    divider = COLS - (cols or COLS) - 2
    check(case, left is not None and left >= divider,
          f"the menu sits in the right pane (label at col {left}, pane content from col {COLS - (cols or 0)})")
    r.t.send(b"\x1b", 0.5)


def case_key_pick(r):
    case = "key_pick"
    r.t.prefix(b"t", 0.3)
    r.t.send(b"n", 1.0)
    before = width(r.t, "KP1")
    up = open_by_key(r.t)
    check(case, up, "Prefix p Space opens the menu")
    check(case, pick(r.t, "Split right"), "Down reaches Split right")
    after = width(r.t, "KP2")
    check(case, before is not None and after is not None and after < before,
          f"the pane's shell reports a narrower width ({before} -> {after})")
    check(case, "split" in r.t.log("server").lower() and "PaneSplitVertical" in r.t.log("server"),
          "server.log has the split")


def case_key_jk(r):
    case = "key_jk"
    before = width(r.t, "JK1")
    up = open_by_key(r.t)
    check(case, up, "the menu opens")
    first = selected(r.t)
    r.t.send(b"j", 0.4)
    second = selected(r.t)
    r.t.send(b"k", 0.4)
    third = selected(r.t)
    check(case, first is not None and second not in (None, first) and third == first,
          f"j moves the highlight down and k back ({first} -> {second} -> {third})")
    r.t.send(b"\x1b", 0.5)
    check(case, not menu_up(r.t), "Esc closes the menu")
    check(case, "NORMAL" in bar(r.t), f"the bar reads Normal ({bar(r.t).strip()!r})")
    after = width(r.t, "JK2")
    check(case, before == after and before is not None, f"no pane was added ({before} -> {after})")


def case_key_popup(r):
    case = "key_popup"
    r.t.prefix(b"p", 0.3)
    r.t.send(b"o", 1.0)
    log_before = r.t.log("server").count("no-op while the popup is open")
    r.t.prefix(b"p", 0.3)
    r.t.send(b" ", 0.8)
    check(case, not menu_up(r.t), "no menu while the popup is up")
    check(case, "NORMAL" in bar(r.t), f"the bar returns to Normal ({bar(r.t).strip()!r})")
    check(case, r.t.log("server").count("no-op while the popup is open") > log_before,
          "the server refused PaneMenu under the popup")
    r.t.prefix(b"p", 0.3)
    r.t.send(b"o", 0.8)
    up = open_by_key(r.t)
    check(case, up, "the same key opens the menu once the popup is closed")
    r.t.send(b"\x1b", 0.5)


def case_palette(r):
    case = "palette"
    r.t.prefix(b":", 0.6)
    r.t.send(b"PaneMenu", 0.5)
    r.t.send(b"\r", 0.8)
    up = wait_for(lambda: menu_up(r.t), r.t, 3.0)
    check(case, up, "PaneMenu from the command palette opens the menu")
    r.t.send(b"\x1b", 0.5)


def case_key_view(r):
    case = "key_view"
    r.t.prefix(b"p", 0.3)
    r.t.send(b"v", 1.0)
    sm_compose_view(r.t, panes=(0, 1))
    r.t.pump(1.0)
    in_view = "View" in bar(r.t) or "view" in bar(r.t)
    check(case, in_view, f"a View is on screen ({bar(r.t).strip()!r})")
    server_before = r.t.log("server").count("PaneMenu")
    r.t.prefix(b"p", 0.3)
    r.t.send(b" ", 1.0)
    check(case, not menu_up(r.t), "no tab pane menu in a View")
    check(case, r.t.has("Remove from view"), "the focused cell's own menu opens instead")
    r.t.send(b"\x1b", 0.5)
    check(case, not r.t.has("Remove from view"), "Esc closes it")
    check(case, r.t.alive(), "the client is alive")
    check(case, "view menu: opened for view" in r.t.log("client"),
          "client.log has the view menu line")
    check(case, r.t.log("server").count("PaneMenu") == server_before,
          "the local server got no PaneMenu")


MOUSE = {"plain": ("alt", case_plain), "alt": ("alt", case_alt),
         "alt_release_bare": ("alt", case_alt_release_bare), "human": ("alt", case_human),
         "ctrl": ("ctrl", case_ctrl),
         "none": ("none", case_none), "bad_value": ("bad", case_bad_value)}
# Run in this order on one rig. key_over_app works in the stub's tab; key_anchor
# and key_pick each open a fresh tab of their own.
KEYS = {"key_over_app": case_key_over_app, "key_anchor": case_key_anchor,
        "key_pick": case_key_pick, "key_jk": case_key_jk, "key_popup": case_key_popup,
        "palette": case_palette, "key_view": case_key_view}
CONFIGS = {
    "alt": "",
    "ctrl": '[mouse]\nmenu_modifier = "ctrl"\n',
    "none": '[mouse]\nmenu_modifier = "none"\n',
    "bad": ('[mouse]\nmenu_modifier = "shift"\n\n[[sidebar]]\nedge = "left"\nsize = 24\n\n'
            '[[sidebar.panel]]\nplugin = "placeholder"\n'),
}


def main():
    names = sys.argv[1:] or (list(MOUSE) + list(KEYS))
    for n in names:
        if n not in MOUSE and n not in KEYS:
            raise SystemExit(f"unknown case {n}; known: {', '.join(list(MOUSE) + list(KEYS))}")
    by_rig = {}
    for n in names:
        rig = MOUSE[n][0] if n in MOUSE else "alt"
        by_rig.setdefault(rig, []).append(n)
    for rig_name, cases in by_rig.items():
        print(f"== rig {rig_name}: {cases}")
        r = Rig(rig_name, CONFIGS[rig_name])
        try:
            if rig_name == "alt" and "plain" not in cases:
                case_plain(r)
            mouse = [n for n in cases if n in MOUSE]
            keys = [n for n in KEYS if n in cases]
            for n in mouse:
                print(f"[{n}]")
                MOUSE[n][1](r)
            if rig_name == "alt" and mouse:
                print("[plain, again]")
                case_plain(r)
            for n in keys:
                print(f"[{n}]")
                KEYS[n](r)
        finally:
            r.finish(cases[-1])
    print()
    for case, (p, f) in COUNTS.items():
        print(f"  {case}: {p} passed, {f} failed")
    if FAILS:
        print(f"FAILED {len(FAILS)}:")
        for f in FAILS:
            print("  - " + f)
        sys.exit(1)
    print("ALL PASS")


if __name__ == "__main__":
    main()
