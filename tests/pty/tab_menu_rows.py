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
MOVE = "Move to tab\u2026"
EXPECTED = ["Fullscreen zoom", "Float zoom", "Split right", "Split down",
            MOVE, "Break into new tab", "Copy mode", "Clear", "Rename", "Close"]
PICKER_TITLE = "Move pane to tab"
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


def picker_rows(t):
    """[(y, kind, text, bg)] of the tab picker's rows, kind "header" or
    "item", or [] when no picker is on screen."""
    lines = t.cell_rows()
    top = next((y for y, line in enumerate(lines) if PICKER_TITLE in line), None)
    if top is None:
        return []
    x0 = lines[top].find("\u256d")
    x1 = lines[top].find("\u256e")
    out = []
    for y in range(top + 1, len(lines)):
        if lines[y][x0] == "\u2570":
            break
        inner = lines[y][x0 + 1:x1]
        text = inner.strip()
        if not text:
            continue
        kind = "item" if re.match(r"^(\+ new tab|\d+: )", text) else "header"
        x = x0 + 1 + inner.index(text[0])
        out.append((y, kind, text, t.screen.buffer[y][x].bg))
    return out


def picker_selected(t):
    """(session header, row text) of the highlighted picker row: the item
    drawn on a background other than the box's own, which its border has."""
    lines = t.cell_rows()
    top = next((y for y, line in enumerate(lines) if PICKER_TITLE in line), None)
    if top is None:
        return None
    box_bg = t.screen.buffer[top][lines[top].find("\u256d")].bg
    header = None
    hits = []
    for y, kind, text, bg in picker_rows(t):
        if kind == "header":
            header = text.strip("\u2500 ")
        elif bg != box_bg:
            hits.append((header, text))
    return hits[0] if len(hits) == 1 else None


class Ground:
    """A frame-level client on the PTY client's server.

    It is attached only while it sends a command. The server composites a
    shared frame's status bar with the FIRST attached client's mode, so an
    attached frame client in Normal would hide the PTY client's Visual label.
    Its size is set once, larger than the PTY client's, so attaching it never
    shrinks the layout.
    """

    def __init__(self, sock, session):
        self.c = Client(sock)
        self.c.hello()
        self.session = session
        self.c.send({"Attach": {"session_name": session}})
        self.c.send({"Resize": {"cols": COLS + 60, "rows": ROWS + 20}})
        self.c.send("Detach")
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
        self.c.send({"Attach": {"session_name": self.session}})
        self.c.send({"Command": cmd})
        self.c.send("Detach")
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
    gone = wait_for(lambda: not menu_up(r.t) and not marker_cols(r.t, rm), r.t, 4.0)
    check(case, gone, "the menu is closed and the right pane's marker is gone")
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
        pick_only(r.t, MOVE)
        by_buf = r.t.screen.buffer
        bx = by["Break into new tab"]
        cx = by["Clear"]
        style = lambda p: (by_buf[p[0]][p[1]].fg, by_buf[p[0]][p[1]].bg)
        check(case, style(bx) != style(cx),
              f"Break is drawn unlike the enabled Clear row ({style(bx)} vs {style(cx)})")
        check(case, selected(r.t) == MOVE, "the highlight is on the row above")
        r.t.send(b"j", 0.4)
        check(case, selected(r.t) == "Copy mode", f"j steps over it to Copy mode ({selected(r.t)})")
        y, x = bx
        r.t.send(f"\x1b[<0;{x + 2};{y + 1}M\x1b[<0;{x + 2};{y + 1}m".encode(), 0.6)
        check(case, menu_up(r.t), "a left click on it leaves the menu open")
    r.t.send(b"\x1b", 0.5)
    check(case, r.g.tabs() == tabs, f"the tree is unchanged ({r.g.tabs()})")


def move_rig(r):
    """Tab 1 with two panes, RIGHT focused, and a one-pane tab 2; tab 1 is
    active. Returns (left, right, tab 2's pane)."""
    left, right = two_panes(r)
    r.new_tab()
    other = r.g.focused()
    r.g.goto_tab(0)
    r.g.focus(right)
    r.t.pump(0.4)
    return left, right, other


def wait_tabs(r, want, name=None):
    return wait_for(lambda: r.g.tabs(name) == want, r.t, 4.0)


def case_move(r, behind=False):
    case = "move_not_focused" if behind else "move"
    left, right, other = move_rig(r)
    check(case, open_menu(r.t, RIGHT_AT), "the menu opens on the right pane")
    if behind:
        r.g.focus(left)
        r.t.pump(0.4)
        check(case, r.g.focused() == left, "the frame client moved focus to LEFT behind the menu")
        check(case, menu_up(r.t), "the menu is still open")
    check(case, pick(r.t, MOVE), "Move to tab... is picked")
    up = wait_for(lambda: picker_rows(r.t), r.t, 3.0)
    check(case, bool(up), "the tab picker is on screen")
    sel = wait_for(lambda: picker_selected(r.t), r.t, 3.0)
    check(case, sel is not None and sel[1].startswith("2:"), f"tab 2 is highlighted ({sel})")
    r.t.send(b"\r", 0.8)
    moved = wait_tabs(r, [[left], [other, right]])
    check(case, moved, f"the RIGHT pane moved to tab 2 ({r.g.tabs()})")
    check(case, not picker_rows(r.t), "the picker is gone")
    if behind:
        return
    check(case, r.g.active_tab() == 1, f"the client followed to tab 2 ({r.g.active_tab()})")
    check(case, "NORMAL" in bar(r.t), f"the bar reads Normal ({bar(r.t).strip()!r})")
    r.g.focus(right)
    r.t.prefix(b"p", 0.3)
    r.t.send(b"t", 0.8)
    wait_for(lambda: picker_selected(r.t), r.t, 3.0)
    sel = picker_selected(r.t)
    check(case, sel is not None and sel[1].startswith("1:"), f"control: Prefix p t offers tab 1 ({sel})")
    r.t.send(b"\r", 0.8)
    back = wait_tabs(r, [[left, right], [other]])
    check(case, back, f"control: Prefix p t moved it back ({r.g.tabs()})")
    check(case, r.g.active_tab() == 0, f"control: Prefix p t follows the same way ({r.g.active_tab()})")


def case_move_not_focused(r):
    case_move(r, behind=True)


def case_move_session(r):
    case = "move_session"
    left, right = two_panes(r)
    r.g.c.send({"CreateSession": {"name": "other", "folder": None}})
    r.g.c.send("Detach")
    r.g.c.drain(0.6)
    other = r.g.tabs("other")
    check(case, len(other) == 1 and len(other[0]) == 1, f"a second session with one pane ({other})")
    r.g.focus(right)
    check(case, open_menu(r.t, RIGHT_AT), "the menu opens on the right pane")
    check(case, pick(r.t, MOVE), "Move to tab... is picked")
    wait_for(lambda: picker_selected(r.t), r.t, 3.0)
    r.t.send(b"G", 0.4)
    sel = picker_selected(r.t)
    check(case, sel is not None and sel[0] == "other" and sel[1].startswith("1:"),
          f"the other session's tab is highlighted ({sel})")
    r.t.send(b"\r", 1.0)
    moved = wait_tabs(r, [[other[0][0], right]], "other")
    check(case, moved, f"the RIGHT pane is in the other session ({r.g.tabs('other')})")
    check(case, r.g.tabs() == [[left]], f"only LEFT is left behind ({r.g.tabs()})")
    followed = wait_for(lambda: r.g.session_entry("other")["client_count"] == 1, r.t, 4.0)
    check(case, followed, "the client followed to the other session")
    check(case, "other" in bar(r.t), f"the bar names the other session ({bar(r.t).strip()!r})")


def case_picker_nothing(r):
    case = "picker_nothing"
    check(case, r.g.tabs() and len(r.g.tabs()) == 1 and len(r.g.tabs()[0]) == 1,
          f"one session, one tab, one pane ({r.g.tabs()})")
    before = r.t.log("client").count("tab picker: closed, no other tab")
    check(case, open_menu(r.t, LEFT_AT), "the menu opens")
    check(case, pick(r.t, MOVE), "Move to tab... is picked")
    closed = wait_for(lambda: r.t.log("client").count("tab picker: closed, no other tab") > before,
                      r.t, 4.0)
    check(case, closed, "client.log has the picker's closed line")
    r.t.pump(0.5)
    check(case, not picker_rows(r.t), "no picker stays open")
    check(case, "NORMAL" in bar(r.t), f"the bar reads Normal ({bar(r.t).strip()!r})")
    r.t.send(b"printf 'PN%s\\n' ok\r", 0.6)
    check(case, any("PNok" in line for line in r.t.rows_text()), "keys reach the pane again")


MODE = re.compile(r"\b(NORMAL|VISUAL|COPY|SEARCH|COMMAND)\b")


def bar_mode(t):
    m = MODE.search(bar(t))
    return m.group(1) if m else None


def colours(t):
    """{(y, x): (fg, bg)} for every cell above the status row."""
    buf = t.screen.buffer
    return {(y, x): (buf[y][x].fg, buf[y][x].bg)
            for y in range(ROWS - 1) for x in range(COLS)}


def visual_cells(r, visual):
    """Leave Visual mode with Esc and return the cells whose colours differ
    from the `visual` snapshot: the copy cursor `render_visual_overlay` drew by
    inverting them."""
    r.t.send(b"\x1b", 0.6)
    normal = wait_for(lambda: bar_mode(r.t) == "NORMAL", r.t, 3.0)
    r.t.pump(0.4)
    after = colours(r.t)
    return normal, sorted(k for k, v in visual.items() if after[k] != v)


def control_visual_label(r, case):
    r.t.prefix(b"v", 0.8)
    label = wait_for(lambda: (lambda m: m if m not in (None, "NORMAL", "COMMAND") else None)(bar_mode(r.t)),
                     r.t, 3.0)
    check(case, label is not None, f"control: Prefix v changes the bar ({bar(r.t).strip()!r})")
    r.t.send(b"\x1b", 0.6)
    check(case, wait_for(lambda: bar_mode(r.t) == "NORMAL", r.t, 3.0), "control: Esc returns to Normal")
    return label


def case_copy(r, behind=False):
    case = "copy_not_focused" if behind else "copy_mode"
    left, right = two_panes(r)
    label = control_visual_label(r, case)
    check(case, open_menu(r.t, RIGHT_AT), "the menu opens on the right pane")
    if behind:
        r.g.focus(left)
        r.t.pump(0.4)
        check(case, r.g.focused() == left, "the frame client moved focus to LEFT behind the menu")
        check(case, menu_up(r.t), "the menu is still open")
    check(case, pick(r.t, "Copy mode"), "Copy mode is picked")
    entered = wait_for(lambda: bar_mode(r.t) == label, r.t, 3.0)
    check(case, entered, f"the bar reads {label} as Prefix v makes it ({bar(r.t).strip()!r})")
    check(case, r.g.focused() == right, f"the server's focus is the RIGHT pane ({r.g.focused()})")
    r.t.pump(0.4)
    visual = colours(r.t)
    normal, cells = visual_cells(r, visual)
    check(case, normal, f"Esc returns to Normal ({bar(r.t).strip()!r})")
    xs = sorted({x for _, x in cells})
    check(case, bool(cells), "a copy cursor was drawn")
    check(case, bool(cells) and all(x >= COLS // 2 for x in xs),
          f"the copy cursor is in the RIGHT pane's columns ({cells[:6]})")


def case_copy_mode(r):
    case_copy(r)


def case_copy_not_focused(r):
    case_copy(r, behind=True)


def case_key_trigger(r):
    case = "key_trigger"
    left, right = two_panes(r)
    lm = print_marker(r, left, "KTL")
    rm = print_marker(r, right, "KTR")
    r.t.prefix(b"p", 0.3)
    r.t.send(b" ", 0.6)
    up = wait_for(lambda: menu_up(r.t), r.t, 3.0)
    check(case, up, "Prefix p Space opens the menu")
    labels = [label for _, _, label in menu_rows(r.t)]
    check(case, labels == EXPECTED, f"the same rows ({labels})")
    check(case, pick(r.t, "Clear"), "Clear is picked")
    gone = wait_for(lambda: not menu_up(r.t) and not marker_cols(r.t, rm), r.t, 4.0)
    check(case, gone, "the menu is closed and the focused (right) pane is cleared")
    check(case, bool(marker_cols(r.t, lm)), "the left pane is not")
    r.t.prefix(b"p", 0.3)
    r.t.send(b" ", 0.6)
    check(case, wait_for(lambda: menu_up(r.t), r.t, 3.0), "Prefix p Space opens the menu again")
    check(case, pick(r.t, "Copy mode"), "Copy mode is picked")
    entered = wait_for(lambda: bar_mode(r.t) == "VISUAL", r.t, 3.0)
    check(case, entered, f"Copy mode from the key enters Visual ({bar(r.t).strip()!r})")
    r.t.send(b"\x1b", 0.6)
    check(case, wait_for(lambda: bar_mode(r.t) == "NORMAL", r.t, 3.0), "Esc returns to Normal")


def case_move_picker_focus(r):
    """Focus moves while the PICKER is open: only the confirm's OnPane wrap
    keeps the move on the menu's pane."""
    case = "move_picker_focus"
    left, right, other = move_rig(r)
    check(case, open_menu(r.t, RIGHT_AT), "the menu opens on the right pane")
    check(case, pick(r.t, MOVE), "Move to tab... is picked")
    sel = wait_for(lambda: picker_selected(r.t), r.t, 3.0)
    check(case, sel is not None and sel[1].startswith("2:"), f"tab 2 is highlighted ({sel})")
    r.g.focus(left)
    r.t.pump(0.4)
    check(case, r.g.focused() == left, "the frame client moved focus to LEFT behind the picker")
    check(case, bool(picker_rows(r.t)), "the picker is still open")
    r.t.send(b"\r", 0.8)
    moved = wait_tabs(r, [[left], [other, right]])
    check(case, moved, f"the RIGHT pane moved to tab 2 ({r.g.tabs()})")


def case_move_tab_switch(r):
    """Another client switches tab behind the menu: only the focus step makes
    the picker's source tab the menu pane's tab."""
    case = "move_tab_switch"
    left, right, other = move_rig(r)
    check(case, open_menu(r.t, RIGHT_AT), "the menu opens on the right pane")
    r.g.goto_tab(1)
    r.t.pump(0.4)
    check(case, r.g.active_tab() == 1, "the frame client switched to tab 2 behind the menu")
    check(case, menu_up(r.t), "the menu is still open")
    check(case, pick(r.t, MOVE), "Move to tab... is picked")
    wait_for(lambda: picker_selected(r.t), r.t, 3.0)
    items = [text for _, kind, text, _ in picker_rows(r.t) if kind == "item"]
    check(case, any(t.startswith("2:") for t in items) and not any(t.startswith("1:") for t in items),
          f"the picker offers tab 2, not the pane's own tab 1 ({items})")
    sel = picker_selected(r.t)
    check(case, sel is not None and sel[1].startswith("2:"), f"tab 2 is highlighted ({sel})")
    r.t.send(b"\r", 0.8)
    moved = wait_tabs(r, [[left], [other, right]])
    check(case, moved, f"the RIGHT pane moved to tab 2 ({r.g.tabs()})")


def case_copy_gone(r):
    case = "copy_gone"
    left, right = two_panes(r)
    before = r.t.log("client").count("is not focused after the focus step")
    check(case, open_menu(r.t, RIGHT_AT), "the menu opens on the right pane")
    r.g.command({"OnPane": {"pane_id": right, "command": "PaneClose"}})
    r.t.pump(0.4)
    check(case, r.g.tabs() == [[left]], f"the frame client closed RIGHT ({r.g.tabs()})")
    up = menu_up(r.t)
    check(case, up, "the menu is still open")
    if not up:
        return
    check(case, pick(r.t, "Copy mode"), "Copy mode is picked")
    logged = wait_for(lambda: r.t.log("client").count("is not focused after the focus step") > before,
                      r.t, 4.0)
    check(case, logged, "client.log says the pane was not focused, so Visual was not entered")
    r.t.pump(0.6)
    check(case, bar_mode(r.t) == "NORMAL", f"the bar stays Normal ({bar(r.t).strip()!r})")


def case_copy_scrolled(r):
    """The menu's pane is scrolled back, so the server's broadcast skips this
    client when the focus step refocuses it; only the requester's own repaint
    carries the pane's rect."""
    case = "copy_scrolled"
    left, right = two_panes(r)
    r.t.send(b"seq 1 200\r", 1.0)
    x, y = RIGHT_AT
    for _ in range(3):
        r.t.send(f"\x1b[<64;{x};{y}M".encode(), 0.3)
    r.t.pump(0.5)
    scrolled = not any(re.search(r"\b200\b", line[COLS // 2:]) for line in r.t.rows_text()[:ROWS - 1])
    check(case, scrolled, "the right pane is scrolled back")
    check(case, open_menu(r.t, RIGHT_AT), "the menu opens on the scrolled right pane")
    r.g.focus(left)
    r.t.pump(0.4)
    check(case, r.g.focused() == left, "the frame client moved focus to LEFT behind the menu")
    check(case, pick(r.t, "Copy mode"), "Copy mode is picked")
    entered = wait_for(lambda: f"copy mode: entered on pane {right}" in r.t.log("client"), r.t, 4.0)
    check(case, entered, "client.log says Visual was entered on the RIGHT pane")
    check(case, r.g.focused() == right, f"the server's focus is the RIGHT pane ({r.g.focused()})")
    # A scrolled client gets no frame for a mode change, so neither the bar nor
    # the copy cursor is drawn until the cursor moves; Prefix v behaves the same.
    r.t.pump(0.4)
    before = colours(r.t)
    r.t.send(b"k", 0.6)
    after = colours(r.t)
    cells = sorted(k for k, v in after.items() if before[k] != v)
    check(case, bool(cells), "k draws the copy cursor")
    check(case, bool(cells) and all(x >= COLS // 2 for _, x in cells),
          f"the copy cursor is in the RIGHT pane's columns ({cells[:6]})")
    r.t.send(b"\x1b", 0.6)


CASES = {
    "rows": case_rows,
    "clear": case_clear,
    "clear_not_focused": case_clear_not_focused,
    "break": case_break,
    "break_alone": case_break_alone,
    "move": case_move,
    "move_not_focused": case_move_not_focused,
    "move_session": case_move_session,
    "picker_nothing": case_picker_nothing,
    "copy_mode": case_copy_mode,
    "copy_not_focused": case_copy_not_focused,
    "key_trigger": case_key_trigger,
    "move_picker_focus": case_move_picker_focus,
    "move_tab_switch": case_move_tab_switch,
    "copy_gone": case_copy_gone,
    "copy_scrolled": case_copy_scrolled,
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
