#!/usr/bin/env python3
"""The pane menu's tab and copy rows, through the REAL client (PTY harness).

`Move to tab...`, `Break into new tab`, `Copy mode` and `Clear` each act on the
pane the menu was opened on, even when focus moved after it opened. The menu is
opened with an SGR right press on a shell pane. A second, frame-level client on
the same socket is the ground truth: it reads `ListSessionTree` for which pane
id is in which tab and which pane is focused, and it moves focus behind an open
menu with `OnPane { EnterNormal }`. It attaches with a larger size than the PTY
client so the min-size rule leaves the layout as the PTY client sees it.

Every marker a pane prints is assembled by `printf`, so the typed line never
matches it.

Run: python3 tests/pty/tab_menu_rows.py [case ...]
"""
import os
import re
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
sys.path.insert(0, os.path.join(os.path.dirname(HERE), "frame"))
from pty_harness import Tui  # noqa: E402
from rundirs import run_dir  # noqa: E402
from harness import Client, name_of  # noqa: E402

BASE = run_dir("rmx-tmrows")
COLS, ROWS = 100, 30
LEFT_AT = (20, 10)
RIGHT_AT = (75, 10)
EXPECTED = ["Fullscreen zoom", "Float zoom", "Split right", "Split down",
            "Break into new tab", "Clear", "Rename", "Close"]
MENU_LABELS = EXPECTED + ["Unzoom"]

FAILS = []
COUNTS = {}


def check(case, cond, msg):
    COUNTS.setdefault(case, [0, 0])
    COUNTS[case][0 if cond else 1] += 1
    print(("  PASS " if cond else "  FAIL ") + f"{case}: {msg}")
    if not cond:
        FAILS.append(f"{case}: {msg}")


def wait_for(pred, t, timeout=6.0):
    end = time.time() + timeout
    while time.time() < end:
        v = pred()
        if v:
            return v
        t.pump(0.15)
    return pred()


def bar(t):
    return t.rows_text()[ROWS - 1]


def menu_rows(t):
    """[(y, x, label)] of every menu label on screen, top to bottom."""
    out = []
    for y, line in enumerate(t.cell_rows()):
        for label in MENU_LABELS:
            m = re.search(r"(?<![A-Za-z])" + re.escape(label) + r"(?![A-Za-z])", line)
            if m and line[m.start() - 1:m.start()] == " ":
                out.append((y, m.start(), label))
    return sorted(out)


def menu_up(t):
    return any(label == "Split right" for _, _, label in menu_rows(t))


def selected(t):
    """The highlighted row: the one whose label is drawn on a background no
    other row shares."""
    found = [(label, t.screen.buffer[y][x].bg) for y, x, label in menu_rows(t)]
    bgs = [bg for _, bg in found]
    odd = [label for label, bg in found if bgs.count(bg) == 1]
    return odd[0] if len(odd) == 1 and len(found) > 2 else None


def open_menu(t, at):
    x, y = at
    t.send(f"\x1b[<2;{x};{y}M\x1b[<2;{x};{y}m".encode(), 0.3)
    return wait_for(lambda: menu_up(t), t, 3.0)


def pick(t, label):
    """Walk the highlight to `label` with Down, then Enter. False when the
    highlight never reached it."""
    for _ in range(len(MENU_LABELS) + 1):
        if selected(t) == label:
            break
        t.send(b"\x1b[B", 0.25)
    ok = selected(t) == label
    if ok:
        t.send(b"\r", 0.8)
    return ok


class Ground:
    """A frame-level client attached to the PTY client's session."""

    def __init__(self, sock, session):
        self.c = Client(sock)
        self.c.hello()
        self.session = session
        self.c.send({"Attach": {"session_name": session}})
        self.c.send({"Resize": {"cols": COLS + 60, "rows": ROWS + 20}})
        self.c.drain(0.5)

    def tree(self):
        self.c.send("ListSessionTree")
        end = time.time() + 4
        while time.time() < end:
            for m in self.c.drain(0.3):
                if name_of(m) == "SessionTree":
                    st = m["SessionTree"]
                    return [s for f in st["folders"] for s in f["sessions"]] + st["unfiled"]
        raise SystemExit("no SessionTree")

    def session_entry(self, name=None):
        for s in self.tree():
            if s["name"] == (name or self.session):
                return s
        return None

    def tabs(self, name=None):
        """[[pane id, ...], ...] for each tab of the session, in order."""
        s = self.session_entry(name)
        return [[p["id"] for p in tab["panes"]] for tab in s["tabs"]] if s else []

    def focused(self):
        s = self.session_entry()
        for tab in s["tabs"]:
            if tab.get("is_active"):
                for p in tab["panes"]:
                    if p["is_focused"]:
                        return p["id"]
        return None

    def active_tab(self, name=None):
        s = self.session_entry(name)
        for i, tab in enumerate(s["tabs"]):
            if tab.get("is_active"):
                return i
        return None

    def command(self, cmd):
        self.c.send({"Command": cmd})
        self.c.drain(0.4)

    def focus(self, pane_id):
        self.command({"OnPane": {"pane_id": pane_id, "command": "EnterNormal"}})

    def goto_tab(self, index):
        tab_id = self.session_entry()["tabs"][index]["id"]
        self.command({"OnTab": {"tab_id": tab_id, "command": "EnterNormal"}})

    def close(self):
        self.c.close()


class Rig:
    def __init__(self, case, config=None):
        self.case = case
        self.dir = f"{BASE}/{case}"
        self.t = Tui(self.dir, cols=COLS, rows=ROWS, config=config).start()
        self.t.pump(0.6)
        sock = f"{self.dir}/run/remux.sock"
        probe = Client(sock)
        probe.hello()
        probe.send("ListSessionTree")
        session = None
        end = time.time() + 4
        while session is None and time.time() < end:
            for m in probe.drain(0.3):
                if name_of(m) == "SessionTree":
                    st = m["SessionTree"]
                    names = [s["name"] for f in st["folders"] for s in f["sessions"]]
                    names += [s["name"] for s in st["unfiled"]]
                    session = names[0] if names else None
        probe.close()
        if session is None:
            raise SystemExit(f"{case}: no session")
        self.g = Ground(sock, session)
        self.t.pump(0.6)

    def split_right(self):
        self.t.prefix(b"p", 0.3)
        self.t.send(b"v", 1.0)

    def new_tab(self):
        self.t.prefix(b"t", 0.3)
        self.t.send(b"n", 1.0)

    def finish(self):
        self.g.close()
        alive = self.t.alive()
        self.t.kill()
        check(self.case, alive, "the client is alive at the end")
        for which in ("client", "server"):
            check(self.case, "panicked at" not in self.t.log(which), f"no panic in {which}.log")


def two_panes(r):
    """A tab of two side-by-side panes with the RIGHT one focused; returns
    (left id, right id)."""
    left = r.g.focused()
    r.split_right()
    right = r.g.focused()
    assert left is not None and right is not None and left != right, (left, right)
    return left, right


def stty_cols(t, tag):
    t.send(f"printf '{tag}%s' 'W<' ; stty size | tr -d '\\n' ; printf '>\\n'\r", 0.6)
    pat = re.compile(re.escape(tag) + r"W<(\d+) (\d+)>")

    def find():
        hits = [m for line in t.rows_text() for m in pat.finditer(line)]
        return hits[-1] if hits else None

    m = wait_for(find, t)
    return int(m.group(2)) if m else None


def marker_cols(t, text):
    """The columns `text` starts at, on every row."""
    return [m.start() for line in t.cell_rows() for m in re.finditer(re.escape(text), line)]


def print_marker(r, pane, tag):
    """Focus `pane` and have its shell print `tag` followed by the pane id."""
    r.g.focus(pane)
    r.t.send(f"printf '{tag}%s\\n' \"$REMUX_PANE\"\r", 0.6)
    return f"{tag}{pane}"


# -- cases ---------------------------------------------------------------------

def case_rows(r):
    case = "rows"
    two_panes(r)
    check(case, open_menu(r.t, RIGHT_AT), "the menu opens on the right pane")
    labels = [label for _, _, label in menu_rows(r.t)]
    check(case, labels == EXPECTED, f"the rows in order ({labels})")
    check(case, pick_only(r.t, "Break into new tab"), "Break into new tab is pickable")
    r.t.send(b"\x1b", 0.5)
    check(case, not menu_up(r.t), "Esc closes the menu")


def pick_only(t, label):
    for _ in range(len(MENU_LABELS) + 1):
        if selected(t) == label:
            return True
        t.send(b"\x1b[B", 0.25)
    return selected(t) == label


def case_clear(r, behind=False):
    case = "clear_not_focused" if behind else "clear"
    left, right = two_panes(r)
    lm = print_marker(r, left, "CLRL")
    rm = print_marker(r, right, "CLRR")
    if behind:
        r.g.focus(left)
    else:
        r.g.focus(right)
    r.t.pump(0.4)
    check(case, marker_cols(r.t, lm) and marker_cols(r.t, rm), "both markers are on screen")
    menu_on = RIGHT_AT
    check(case, open_menu(r.t, menu_on), "the menu opens on the right pane")
    if behind:
        r.g.focus(left)
        r.t.pump(0.4)
        check(case, r.g.focused() == left, "the frame client moved focus to LEFT behind the menu")
        check(case, menu_up(r.t), "the menu is still open")
    check(case, pick(r.t, "Clear"), "Clear is picked")
    gone = wait_for(lambda: not marker_cols(r.t, rm), r.t, 4.0)
    check(case, gone, "the right pane's marker is gone")
    check(case, bool(marker_cols(r.t, lm)), "the left pane's marker is still there")
    r.g.focus(right)
    after = print_marker(r, right, "CLRA")
    cols = wait_for(lambda: marker_cols(r.t, after), r.t, 4.0)
    check(case, bool(cols) and all(c >= COLS // 2 for c in cols),
          f"a new marker prints in the right pane ({cols})")


def case_clear_not_focused(r):
    case_clear(r, behind=True)


def case_break(r):
    case = "break"
    left, right = two_panes(r)
    r.g.focus(left)
    before = stty_cols(r.t, "BK1")
    r.g.focus(right)
    check(case, open_menu(r.t, RIGHT_AT), "the menu opens on the right pane")
    check(case, pick(r.t, "Break into new tab"), "Break into new tab is picked")
    tabs = wait_for(lambda: (lambda x: x if len(x) == 2 else None)(r.g.tabs()), r.t, 4.0)
    check(case, tabs == [[left], [right]], f"a new tab holds exactly the right pane ({tabs})")
    r.g.goto_tab(0)
    r.t.pump(0.4)
    after = stty_cols(r.t, "BK2")
    check(case, before is not None and after is not None and after > before,
          f"the remaining pane is wider ({before} -> {after})")


def case_break_alone(r):
    case = "break_alone"
    r.new_tab()
    tabs = r.g.tabs()
    check(case, len(tabs) == 2 and all(len(t) == 1 for t in tabs), f"two one-pane tabs ({tabs})")
    check(case, open_menu(r.t, LEFT_AT), "the menu opens")
    rows = menu_rows(r.t)
    by = {label: (y, x) for y, x, label in rows}
    check(case, "Break into new tab" in by, "the row is drawn")
    if "Break into new tab" in by:
        pick_only(r.t, "Split down")
        by_buf = r.t.screen.buffer
        bx = by["Break into new tab"]
        cx = by["Clear"]
        style = lambda p: (by_buf[p[0]][p[1]].fg, by_buf[p[0]][p[1]].bg)
        check(case, style(bx) != style(cx),
              f"Break is drawn unlike the enabled Clear row ({style(bx)} vs {style(cx)})")
        check(case, selected(r.t) == "Split down", "the highlight is on the row above")
        r.t.send(b"j", 0.4)
        check(case, selected(r.t) == "Clear", f"j steps over it to Clear ({selected(r.t)})")
        y, x = bx
        r.t.send(f"\x1b[<0;{x + 2};{y + 1}M\x1b[<0;{x + 2};{y + 1}m".encode(), 0.6)
        check(case, menu_up(r.t), "a left click on it leaves the menu open")
    r.t.send(b"\x1b", 0.5)
    check(case, r.g.tabs() == tabs, f"the tree is unchanged ({r.g.tabs()})")


CASES = {
    "rows": case_rows,
    "clear": case_clear,
    "clear_not_focused": case_clear_not_focused,
    "break": case_break,
    "break_alone": case_break_alone,
}


def main():
    names = sys.argv[1:] or list(CASES)
    for n in names:
        if n not in CASES:
            raise SystemExit(f"unknown case {n}; known: {', '.join(CASES)}")
    for n in names:
        print(f"[{n}]")
        r = Rig(n)
        try:
            CASES[n](r)
        except Exception as e:
            r.t.dump(n)
            check(n, False, f"raised {e!r}")
        finally:
            r.finish()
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
