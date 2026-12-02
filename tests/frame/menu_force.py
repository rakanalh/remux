#!/usr/bin/env python3
"""The server half of the menu triggers (frame harness).

`RightClick { force_menu: true }` is a press the user aimed at remux by holding
`[mouse] menu_modifier`: it opens the pane menu over an application that tracks
the mouse, and neither the press nor its release reaches the application.
`Command: "PaneMenu"` opens the menu for the focused pane, anchored at the
top-left cell of its content.

The application is `tests/pty/mouse_stub.sh`, which writes every byte it is sent
to a file. That FILE is the evidence, never the screen. "Nothing reached the
stub" is proved with a barrier: one marker byte is sent to the stub by pane id
AFTER the events under test, the harness waits for that byte to land, and only
then compares the file with what it held before. One client's messages are
handled in order, so a report the server forwarded would be in the file before
the marker. `plain` runs first and last, so the rig demonstrably delivers a
click to the stub around every "nothing arrived" check.

Run: python3 tests/frame/menu_force.py [case ...]
"""
import os
import re
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import Client, Server, name_of, only  # noqa: E402
from rundirs import run_dir  # noqa: E402
from mouse_tracking_session import Grid  # noqa: E402

RUNDIR = run_dir("rmx-mforce")
STUB = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "pty", "mouse_stub.sh")
COLS, ROWS = 100, 30
PRESS = re.compile(rb"\x1b\[<2;(\d+);(\d+)M")
RELEASE = re.compile(rb"\x1b\[<2;(\d+);(\d+)m")
MARK = b"\x07"

FAILS = []


def check(cond, msg):
    print(("  PASS " if cond else "  FAIL ") + msg)
    if not cond:
        FAILS.append(msg)


def wait_for(pred, timeout=5.0, step=0.05):
    end = time.time() + timeout
    while time.time() < end:
        v = pred()
        if v:
            return v
        time.sleep(step)
    return pred()


def read(path):
    try:
        with open(path, "rb") as f:
            return f.read()
    except FileNotFoundError:
        return b""


def menus(msgs):
    return [only(m, "ContextMenu") for m in msgs if name_of(m) == "ContextMenu"]


class PopupLayer:
    """The popup layer a client that sent `PopupSize` is sent with each frame."""

    def __init__(self):
        self.pane_id = None
        self.g = {}

    def apply(self, msg):
        body = only(msg, name_of(msg))
        layer = body.get("popup") if isinstance(body, dict) else None
        if not layer:
            return
        self.pane_id = layer.get("pane_id", self.pane_id)
        if layer.get("cells") is not None:
            self.g = {}
            for y, row in enumerate(layer["cells"]):
                for x, cell in enumerate(row):
                    self.g[(y, x)] = cell.get("c", " ") if isinstance(cell, dict) else " "
        for ch in layer.get("changes") or []:
            cell = ch["cell"]
            self.g[(ch["y"], ch["x"])] = cell.get("c", " ") if isinstance(cell, dict) else " "

    def text(self):
        if not self.g:
            return ""
        rows = max(y for y, _ in self.g) + 1
        cols = max(x for _, x in self.g) + 1
        return "\n".join("".join(self.g.get((y, x), " ") for x in range(cols)) for y in range(rows))


def focused_pane(tree):
    found = []

    def walk(node):
        if isinstance(node, dict):
            if node.get("is_focused") is True and "id" in node and "name" in node:
                found.append(node["id"])
            for v in node.values():
                walk(v)
        elif isinstance(node, list):
            for v in node:
                walk(v)

    walk(tree)
    return found


OTHER = {"zellij_style": "tmux_style", "tmux_style": "zellij_style"}


class Rig:
    """One server whose config says `config_style`, one session of two
    side-by-side panes: a shell on the left and the stub on the right, which
    has the focus. With `toggle` the session is flipped to the other style by
    `ToggleStyle` before anything else, so the session and the config DISAGREE,
    which is the state a toggle or a config edit and `remux restart` leaves.
    `style` is the session's, the one the frame is drawn in."""

    def __init__(self, config_style, toggle=False):
        self.style = OTHER[config_style] if toggle else config_style
        self.name = f"{config_style}{'-toggled' if toggle else ''}"
        self.dir = f"{RUNDIR}/{self.name}"
        self.srv = Server(self.dir).start(
            config=f'[appearance]\nborder_style = "{config_style}"\n'
        )
        self.c = Client(self.srv.sock)
        self.c.hello()
        self.grid = Grid(COLS, ROWS)
        self.popup = PopupLayer()
        self.c.send({"CreateSession": {"name": "main", "folder": None}})
        self.c.send({"Attach": {"session_name": "main"}})
        self.c.send({"Resize": {"cols": COLS, "rows": ROWS}})
        self.pump(0.6)
        if toggle:
            self.c.send({"Command": "ToggleStyle"})
            self.pump(0.4)
        self.c.send({"Command": "PaneSplitVertical"})
        self.pump(0.6)
        self.stub_pane = self.focused()
        self.c.send({"Input": {"data": list(b"printf 'W<%s>\\n' \"$(stty size)\"\n")}})
        m = wait_for(lambda: self.pump(0.2) or re.search(r"W<(\d+) (\d+)>", self.grid.text()))
        self.stub_rows, self.stub_cols = (int(m.group(1)), int(m.group(2))) if m else (None, None)
        self.stub_file = f"{self.dir}/stub-main.bin"
        self.start_stub(self.stub_file)
        self.c.send({"Command": "PaneFocusLeft"})
        self.pump(0.3)
        self.shell_pane = self.focused()
        self.c.send({"Command": "PaneFocusRight"})
        self.pump(0.3)
        assert self.focused() == self.stub_pane, "the stub pane has the focus again"

    def pump(self, t=0.3):
        msgs = self.c.drain(t)
        for m in msgs:
            self.grid.apply(m)
            self.popup.apply(m)
        self.last = msgs
        return False

    def msgs(self, t=0.6):
        msgs = self.c.drain(t)
        for m in msgs:
            self.grid.apply(m)
            self.popup.apply(m)
        return msgs

    def focused(self):
        self.c.send("ListSessionTree")
        for _ in range(20):
            for m in self.c.drain(0.3):
                if name_of(m) == "SessionTree":
                    ids = focused_pane(only(m, "SessionTree"))
                    if len(ids) == 1:
                        return ids[0]
                else:
                    self.grid.apply(m)
                    self.popup.apply(m)
        raise SystemExit("no SessionTree with one focused pane")

    def start_stub(self, path, layer=None):
        layer = layer or self.grid
        self.c.send({"Input": {"data": list(f"sh {STUB} {path}\n".encode())}})
        ok = wait_for(lambda: self.pump(0.2) or "STUB:ready" in layer.text(), 8.0)
        if not ok:
            raise SystemExit(f"the stub never printed its ready marker ({self.style})")
        wait_for(lambda: os.path.exists(path))

    def barrier(self, pane, path):
        """Send the marker byte to `pane` and wait until its stub has it."""
        before = read(path).count(MARK)
        self.c.send({"InputToPane": {"pane_id": pane, "data": list(MARK)}})
        ok = wait_for(lambda: read(path).count(MARK) > before)
        if not ok:
            raise SystemExit("the barrier byte never reached the stub")

    def right(self, x, y, release, force=None, popup=False):
        body = {"x": x, "y": y, "release": release, "popup": popup}
        if force is not None:
            body["force_menu"] = force
        self.c.send({"RightClick": body})

    def content_origin(self):
        """The stub pane's content top-left, derived from the `stty size` its
        own shell printed before the stub started. The pane is the rightmost,
        so tmux style puts its content at `COLS - cols`; zellij style frames
        it, so its rect starts at `COLS - (cols + 2)` and the content one cell
        in, and one row down."""
        if self.style == "tmux_style":
            return (COLS - self.stub_cols, 0)
        return (COLS - (self.stub_cols + 2) + 1, 1)

    def close(self):
        self.c.close()
        self.srv.kill()


def strip(data):
    return data.replace(MARK, b"")


def case_plain(r):
    x, y = r.content_origin()
    x, y = x + 5, y + 5
    before = strip(read(r.stub_file))
    r.right(x, y, False, force=False)
    r.right(x, y, True, force=False)
    got = r.msgs()
    r.barrier(r.stub_pane, r.stub_file)
    new = strip(read(r.stub_file))[len(before):]
    check(not menus(got), f"plain: no ContextMenu ({menus(got)})")
    check(len(PRESS.findall(new)) == 1 and len(RELEASE.findall(new)) == 1,
          f"plain: the stub got exactly one press and one release ({new!r})")


def assert_unchanged(r, before, label, pane=None, path=None):
    pane = pane or r.stub_pane
    path = path or r.stub_file
    r.barrier(pane, path)
    after = read(path)
    check(after == before + MARK, f"{label}: the stub got only the barrier byte ({after[len(before):]!r})")


def case_forced(r):
    x, y = r.content_origin()
    x, y = x + 6, y + 4
    before = read(r.stub_file)
    r.right(x, y, False, force=True)
    got = menus(r.msgs())
    check(len(got) == 1 and got[0]["target"].get("Pane", {}).get("pane_id") == r.stub_pane
          and (got[0]["x"], got[0]["y"]) == (x, y),
          f"forced: one ContextMenu for the stub pane at the press ({got})")
    assert_unchanged(r, before, "forced press")
    before = read(r.stub_file)
    r.right(x, y, True, force=True)
    r.msgs(0.3)
    assert_unchanged(r, before, "forced release")


def case_forced_release_only(r):
    x, y = r.content_origin()
    x, y = x + 7, y + 3
    before = strip(read(r.stub_file))
    r.right(x, y, False, force=False)
    r.right(x, y, True, force=True)
    got = r.msgs()
    r.barrier(r.stub_pane, r.stub_file)
    new = strip(read(r.stub_file))[len(before):]
    check(not menus(got), "forced_release_only: no ContextMenu")
    check(len(PRESS.findall(new)) == 1 and len(RELEASE.findall(new)) == 1,
          f"forced_release_only: the release followed its press ({new!r})")


def case_legacy(r):
    x, y = r.content_origin()
    x, y = x + 3, y + 2
    before = strip(read(r.stub_file))
    r.right(x, y, False)
    r.right(x, y, True)
    got = r.msgs()
    r.barrier(r.stub_pane, r.stub_file)
    new = strip(read(r.stub_file))[len(before):]
    check(not menus(got), "legacy: no ContextMenu")
    check(len(PRESS.findall(new)) == 1 and len(RELEASE.findall(new)) == 1,
          f"legacy: a body without force_menu is a plain click ({new!r})")


def case_mode(r):
    x, y = r.content_origin()
    x, y = x + 4, y + 4
    r.c.send({"ModeChanged": {"mode": "VISUAL"}})
    before = read(r.stub_file)
    r.right(x, y, False, force=True)
    r.right(x, y, True, force=True)
    got = menus(r.msgs())
    check(not got, f"mode: no ContextMenu in VISUAL ({got})")
    assert_unchanged(r, before, "mode")
    r.c.send({"ModeChanged": {"mode": "NORMAL"}})
    r.msgs(0.3)


def case_popup(r):
    r.c.send({"PopupSize": {"cols": 40, "rows": 10}})
    r.c.send({"Command": {"PopupToggle": None}})
    r.msgs(0.6)
    popup_pane = r.popup.pane_id
    check(popup_pane not in (None, r.stub_pane, r.shell_pane), f"popup: a popup layer arrived (pane {popup_pane})")
    popup_file = f"{r.dir}/stub-popup.bin"
    if not os.path.exists(popup_file):
        r.start_stub(popup_file, r.popup)
    # The control: an unforced press inside the popup reaches its stub.
    before = strip(read(popup_file))
    r.right(3, 3, False, force=False, popup=True)
    r.right(3, 3, True, force=False, popup=True)
    r.msgs(0.3)
    r.barrier(popup_pane, popup_file)
    new = strip(read(popup_file))[len(before):]
    check(len(PRESS.findall(new)) == 1, f"popup: an unforced press reaches the popup's stub ({new!r})")
    main_before = read(r.stub_file)
    popup_before = read(popup_file)
    r.right(3, 3, False, force=True, popup=True)
    r.right(3, 3, True, force=True, popup=True)
    got = menus(r.msgs())
    check(not got, f"popup: no ContextMenu for a forced press in the popup ({got})")
    assert_unchanged(r, popup_before, "popup: the popup's stub", popup_pane, popup_file)
    assert_unchanged(r, main_before, "popup: the stub under it")
    r.c.send({"Command": {"PopupToggle": None}})
    r.msgs(0.5)


def case_border(r):
    if r.style != "zellij_style":
        print("  (border: zellij style only)")
        return
    x, _ = r.content_origin()
    for force in (False, True):
        before = read(r.stub_file)
        r.right(x + 2, 0, False, force=force)
        r.right(x + 2, 0, True, force=force)
        got = menus(r.msgs())
        check(len(got) == 1, f"border force={force}: the frame opens the menu ({got})")
        assert_unchanged(r, before, f"border force={force}")


def case_key(r):
    r.c.send({"ModeChanged": {"mode": "COMMAND"}})
    before = read(r.stub_file)
    r.c.send({"Command": "PaneMenu"})
    got = menus(r.msgs())
    want = r.content_origin()
    check(len(got) == 1 and got[0]["target"].get("Pane", {}).get("pane_id") == r.stub_pane,
          f"key ({r.name}): a ContextMenu for the focused pane ({got})")
    check(bool(got) and (got[0]["x"], got[0]["y"]) == want,
          f"key ({r.name}): anchored at the content top-left {want}, stub cols={r.stub_cols}")
    assert_unchanged(r, before, f"key ({r.name})")
    r.c.send({"ModeChanged": {"mode": "NORMAL"}})
    r.msgs(0.3)


def case_origin(r):
    """A press on the content's top-left cell, as `stty size` places it, is
    reported to the stub as (1, 1); one cell up-left of it is the zellij frame,
    which opens the menu and forwards nothing."""
    x, y = r.content_origin()
    before = strip(read(r.stub_file))
    r.right(x, y, False, force=False)
    r.right(x, y, True, force=False)
    got = r.msgs()
    r.barrier(r.stub_pane, r.stub_file)
    new = strip(read(r.stub_file))[len(before):]
    check(not menus(got), f"origin ({r.name}): no menu on the first content cell ({menus(got)})")
    check(new == b"\x1b[<2;1;1M\x1b[<2;1;1m",
          f"origin ({r.name}): the first content cell reports as (1, 1) ({new!r})")
    if r.style == "zellij_style":
        before = read(r.stub_file)
        r.right(x - 1, y - 1, False, force=False)
        r.right(x - 1, y - 1, True, force=False)
        got = menus(r.msgs())
        check(len(got) == 1, f"origin ({r.name}): the frame corner opens the menu ({got})")
        assert_unchanged(r, before, f"origin ({r.name}): the frame corner")


def case_key_refused(r):
    r.c.send({"ModeChanged": {"mode": "VISUAL"}})
    r.c.send({"Command": "PaneMenu"})
    got = menus(r.msgs())
    check(not got, f"key_refused: no ContextMenu in VISUAL ({got})")
    r.c.send({"ModeChanged": {"mode": "SEARCH"}})
    r.c.send({"Command": "PaneMenu"})
    got = menus(r.msgs())
    check(not got, f"key_refused: no ContextMenu in SEARCH ({got})")
    r.c.send({"ModeChanged": {"mode": "COMMAND"}})
    r.c.send({"PopupSize": {"cols": 40, "rows": 10}})
    r.c.send({"Command": {"PopupToggle": None}})
    r.msgs(0.6)
    r.c.send({"Command": "PaneMenu"})
    got = menus(r.msgs())
    check(not got, f"key_refused: no ContextMenu under a visible popup ({got})")
    r.c.send({"Command": {"PopupToggle": None}})
    r.c.send({"ModeChanged": {"mode": "NORMAL"}})
    r.msgs(0.5)
    r.c.send({"Command": "PaneMenu"})
    got = menus(r.msgs())
    check(len(got) == 1, f"key_refused: the same key opens the menu once the popup is gone ({got})")


CASES = {
    "plain": case_plain,
    "forced": case_forced,
    "forced_release_only": case_forced_release_only,
    "legacy": case_legacy,
    "mode": case_mode,
    "popup": case_popup,
    "border": case_border,
    "key": case_key,
    "key_refused": case_key_refused,
    "origin": case_origin,
}


def main():
    names = sys.argv[1:] or list(CASES)
    for n in names:
        if n not in CASES:
            raise SystemExit(f"unknown case {n}; known: {', '.join(CASES)}")
    for config_style, toggle in (("zellij_style", False), ("tmux_style", False),
                                 ("zellij_style", True), ("tmux_style", True)):
        r = Rig(config_style, toggle)
        style = r.name
        print(f"== {style} (session draws {r.style})")
        try:
            check(r.stub_cols is not None, f"the stub pane reported its size ({r.stub_rows}x{r.stub_cols})")
            order = ["plain"] + [n for n in names if n != "plain"] + ["plain"]
            for n in order:
                print(f"[{n}]")
                CASES[n](r)
        finally:
            r.close()
            log = r.srv.log()
            check("panicked at" not in log, f"{style}: no panic in server.log")
            check("PaneMenu" in log or "key" not in names, f"{style}: server.log has the PaneMenu line")
    print()
    if FAILS:
        print(f"FAILED {len(FAILS)}:")
        for f in FAILS:
            print("  - " + f)
        sys.exit(1)
    print("ALL PASS")


if __name__ == "__main__":
    main()
