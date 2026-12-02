#!/usr/bin/env python3
"""A View cell's right-click menu, through the REAL client (PTY harness).

The View has three cells over one tab of session `beta`, in columns:

  raw    `stty raw -echo; exec cat > raw.bin`: no mouse tracking, so a right
         press on it is unclaimed, and every byte it is sent lands in the file
  stub   `tests/pty/mouse_stub.sh`: tracks the mouse and writes every byte it
         gets to stub.bin
  shell  a plain shell, for `stty size`, `AT<session/pane>` lines and for the
         close and remove cases

Clicks are the SGR sequences a terminal sends (button 2 plain, 10 with Alt).
Ground truth comes from a frame-level client (`ViewList`, `ListSessionTree`),
the two files, and lines the shell assembles itself, never from the typed text.
"Nothing arrived" is proved with a barrier byte sent by pane id AFTER the
events and awaited in the file. Each case runs on its own rig under
`rmx-vmenu/<case>` (`rmx-vmenu-r/<case>` for the fake remote, `rmx-vmenu-d`
for the dormant rig) and ends with the client alive and no `panicked at` in
any log.

Run from the repo root:  python3 tests/pty/view_menu.py [case ...]
"""
import atexit
import json
import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "frame"))
from pty_harness import BIN, PROTOCOL_VERSION, Tui  # noqa: E402
from harness import Server  # noqa: E402
from rundirs import relay_pids, run_dir  # noqa: E402

COLS, ROWS = 120, 40
VIEW = "Mview"
TTL = 4.0
STUB = os.path.join(os.path.dirname(os.path.abspath(__file__)), "mouse_stub.sh")
PRESS = re.compile(rb"\x1b\[<2;(\d+);(\d+)M")
RELEASE = re.compile(rb"\x1b\[<2;(\d+);(\d+)m")
MARK = b"\x07"
ZOOM_ROWS = ("Fullscreen zoom", "Float zoom", "Unzoom")
ROW_LABELS = ZOOM_ROWS + ("Go to tab", "Remove from view", "Close pane", "Confirm: Close pane", "Cancel")
TAB_MENU = ("Split right", "Split down", "Rename")
WHEREAMI = "printf 'AT<%s/%s>\\n' \"$REMUX_SESSION\" \"$REMUX_PANE\"\r"
AT = re.compile(r"AT<([^/>]+)/%?(\d+)>")

FAILS = []


def check(ok, label):
    print(("  PASS  " if ok else "  FAIL  ") + label)
    if not ok:
        FAILS.append(label)
    return ok


def wait_for(pred, t=None, timeout=6.0):
    end = time.time() + timeout
    while time.time() < end:
        v = pred()
        if v:
            return v
        if t is not None:
            t.pump(0.15)
        else:
            time.sleep(0.1)
    return pred()


def read(path):
    try:
        with open(path, "rb") as f:
            return f.read()
    except FileNotFoundError:
        return b""


class Wire:
    def __init__(self, rundir):
        self.s = socket.socket(socket.AF_UNIX)
        self.s.connect(f"{rundir}/run/remux.sock")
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

    def await_msg(self, kind):
        deadline = time.time() + 5
        while time.time() < deadline:
            m = self.recv()
            if isinstance(m, dict) and kind in m:
                return m[kind]
        raise SystemExit(f"ABORT: the server never sent {kind}")

    def sessions(self):
        self.send("ListSessionTree")
        tree = self.await_msg("SessionTree")
        return tree["unfiled"] + [s for f in tree["folders"] for s in f["sessions"]]

    def panes(self):
        return {p["id"] for s in self.sessions() for tab in s["tabs"] for p in tab["panes"]}

    def view(self, vid, name=VIEW):
        """A fresh `ViewList` entry for `vid`, or None: a rename to the same
        name broadcasts one and changes nothing."""
        self.send({"ViewRename": {"id": vid, "name": name}})
        self.s.settimeout(0.6)
        last = None
        try:
            while True:
                m = self.recv()
                if isinstance(m, dict) and "ViewList" in m:
                    last = m["ViewList"]
        except socket.timeout:
            pass
        finally:
            self.s.settimeout(3.0)
        if last is None:
            return None
        return next((v for v in last["views"] if v["id"] == vid), None)

    def input(self, pane, data):
        self.send({"InputToPane": {"pane_id": pane, "data": list(data)}})

    def close(self):
        self.s.close()


def wire_do(rundir, fn):
    w = Wire(rundir)
    try:
        return fn(w)
    finally:
        w.close()


# ---------------------------------------------------------------------------
# Rig
# ---------------------------------------------------------------------------

def make_session(rundir, name, splits=0):
    w = Wire(rundir)
    w.send({"CreateSession": {"name": name, "folder": None}})
    w.send({"Attach": {"session_name": name}})
    w.send({"Resize": {"cols": 100, "rows": 30}})
    time.sleep(0.6)
    for _ in range(splits):
        w.send({"Command": "PaneSplitVertical"})
        time.sleep(0.6)
    entry = next(s for s in w.sessions() if s["name"] == name)
    w.close()
    return [p["id"] for p in entry["tabs"][0]["panes"]]


def make_view(rundir, cells, name=VIEW):
    w = Wire(rundir)
    w.send({"ViewCreate": {"name": name}})
    vid = w.await_msg("ViewCreated")["id"]
    w.send({"ViewAddCells": {"id": vid, "cells": cells}})
    time.sleep(0.3)
    w.send({"ViewSetLayout": {"id": vid, "name": "columns"}})
    time.sleep(0.3)
    ids = [c["id"] for c in w.view(vid, name)["cells"]]
    w.close()
    return vid, ids


def start_raw(rundir, pane, path, tag):
    wire_do(rundir, lambda w: w.input(
        pane, f"printf '{tag}:%s\\n' up; stty raw -echo; exec cat > {path}\n".encode()))
    if not wait_for(lambda: os.path.exists(path), timeout=8.0):
        raise SystemExit(f"ABORT: pane {pane} never opened {path}")


def start_stub(rundir, pane, path):
    wire_do(rundir, lambda w: w.input(pane, f"sh {STUB} {path}\n".encode()))
    if not wait_for(lambda: os.path.exists(path), timeout=8.0):
        raise SystemExit(f"ABORT: the stub in pane {pane} never opened {path}")


def barrier(rundir, pane, path):
    before = read(path).count(MARK)
    wire_do(rundir, lambda w: w.input(pane, MARK))
    return wait_for(lambda: read(path).count(MARK) > before)


def switcher_selected(t):
    scr = t.screen
    for y, line in enumerate(t.rows_text()):
        at = line.find("Switch Session")
        if at < 0:
            continue
        x0, x1 = line.rfind("╭", 0, at) + 1, line.find("╮", at)
        rows = []
        for yy in range(y + 1, scr.lines):
            edge = scr.buffer[yy][x0 - 1].data
            if edge == "╰":
                break
            if edge != "│":
                continue
            row = scr.buffer[yy]
            bgs = [row[x].bg for x in range(x0, x1)]
            rows.append(("".join(row[x].data for x in range(x0, x1)).strip(), max(set(bgs), key=bgs.count)))
        if not rows:
            return None
        modal = max({bg for _, bg in rows}, key=[bg for _, bg in rows].count)
        return next((text for text, bg in rows if bg != modal), None)
    return None


def bar(t):
    return t.cell_rows()[-1]


def enter_view(t, name=VIEW):
    t.send(b"\x1bs", 1.0)
    for _ in range(20):
        row = switcher_selected(t)
        if row is not None and (row == name or row.endswith(" " + name)):
            t.send(b"\r", 2.0)
            break
        t.send(b"j", 0.2)
    else:
        t.dump("switcher: no view row")
        t.send(b"\x1b", 0.4)
    end = time.time() + 10
    while time.time() < end:
        text = "\n".join(t.rows_text())
        if "waiting for" not in text and "connecting to" not in text:
            break
        t.pump(0.3)
    t.pump(0.6)
    if name not in bar(t):
        t.dump("not in the view")
        raise SystemExit("ABORT: the view never came up; every check after it would be vacuous")


def column_rects(t, n=3):
    """The cells' outer rects in columns layout: `(x, w)` for each, from the
    frames' top-left corners on row 0."""
    top = t.cell_rows()[0]
    xs = [i for i, ch in enumerate(top) if ch == "╭"]
    if len(xs) != n:
        t.dump("cell frames")
        raise SystemExit(f"ABORT: want {n} cell frames on row 0, found {xs}")
    ends = xs[1:] + [COLS]
    return [(x, e - x) for x, e in zip(xs, ends)]


class Rig:
    """`beta`'s three panes as raw / stub / shell, a View of them in columns,
    entered. `focus` names the cell the View is focused on."""

    def __init__(self, case, config=None, focus="shell", own_server=True):
        self.case = case
        self.rundir = run_dir(f"rmx-vmenu/{case}")
        self.t = Tui(self.rundir, cols=COLS, rows=ROWS, own_server=own_server, config=config).start()
        self.t.pump(1.0)
        self.home = wire_do(self.rundir, lambda w: w.sessions()[0]["tabs"][0]["panes"][0]["id"])
        panes = make_session(self.rundir, "beta", splits=2)
        if len(panes) != 3:
            raise SystemExit(f"ABORT: beta has panes {panes}")
        self.raw, self.stub, self.shell = panes
        self.raw_file = f"{self.rundir}/raw.bin"
        self.stub_file = f"{self.rundir}/stub.bin"
        start_raw(self.rundir, self.raw, self.raw_file, "RAW")
        start_stub(self.rundir, self.stub, self.stub_file)
        wire_do(self.rundir, lambda w: w.input(self.shell, b"printf 'SH:%s\\n' up\n"))
        self.vid, self.cells = make_view(self.rundir, [["Local", p] for p in panes])
        self.cell = dict(zip(("raw", "stub", "shell"), self.cells))
        self.focus(focus)
        enter_view(self.t)
        self.rects = dict(zip(("raw", "stub", "shell"), column_rects(self.t)))
        barrier(self.rundir, self.raw, self.raw_file)
        barrier(self.rundir, self.stub, self.stub_file)

    def focus(self, name):
        cid = self.cell[name]
        wire_do(self.rundir, lambda w: w.send({"ViewSetFocus": {"id": self.vid, "cell_id": cid}}))
        time.sleep(0.4)
        self.t.pump(0.6)

    def view(self):
        return wire_do(self.rundir, lambda w: w.view(self.vid))

    def focused_name(self):
        v = self.view()
        cid = v["cells"][v["focused"]]["id"]
        return next(k for k, c in self.cell.items() if c == cid)

    def content(self, name, dx=4, dy=3):
        """A screen point on the cell's content, 0-based."""
        x, _ = self.rects[name]
        return (x + 1 + dx, 1 + dy)

    def border(self, name):
        x, _ = self.rects[name]
        return (x, 12)

    def right(self, at, button=2, release=True, wait=0.6):
        seq = f"\x1b[<{button};{at[0] + 1};{at[1] + 1}M"
        if release:
            seq += f"\x1b[<{button};{at[0] + 1};{at[1] + 1}m"
        self.t.send(seq.encode(), wait)

    def left(self, at, wait=0.6):
        self.t.send(f"\x1b[<0;{at[0] + 1};{at[1] + 1}M\x1b[<0;{at[0] + 1};{at[1] + 1}m".encode(), wait)

    def stub_unchanged(self, before, label):
        ok = barrier(self.rundir, self.stub, self.stub_file)
        new = read(self.stub_file)[len(before):]
        check(ok and new == MARK, f"{label}: the stub got only the barrier ({new!r})")

    def raw_unchanged(self, before, label):
        ok = barrier(self.rundir, self.raw, self.raw_file)
        new = read(self.raw_file)[len(before):]
        check(ok and new == MARK, f"{label}: the raw pane got only the barrier ({new!r})")

    def finish(self, extra_logs=()):
        check(self.t.alive(), f"{self.case}: the client is alive")
        self.t.kill()
        logs = self.t.log("client") + self.t.log("server") + "".join(extra_logs)
        check(bool(self.t.log("client")) and bool(self.t.log("server")), f"{self.case}: both logs exist")
        check("panicked at" not in logs, f"{self.case}: no panic in any log")


# ---------------------------------------------------------------------------
# The menu on screen
# ---------------------------------------------------------------------------

def menu_rows(t):
    """`[(label, y, x)]` of the menu rows on screen, top to bottom."""
    out = []
    for y, line in enumerate(t.cell_rows()):
        for label in ROW_LABELS:
            for m in re.finditer(re.escape(label), line):
                end = m.end()
                if end < len(line) and line[end] not in " │":
                    continue
                if m.start() > 0 and line[m.start() - 1] not in " │":
                    continue
                if label == "Close pane" and line[:m.start()].endswith("Confirm: "):
                    continue
                out.append((label, y, m.start()))
    return sorted(out, key=lambda r: r[1])


def menu_up(t):
    labels = [r[0] for r in menu_rows(t)]
    return "Go to tab" in labels and "Remove from view" in labels


def tab_menu_up(t):
    return any(label in line for line in t.cell_rows() for label in TAB_MENU)


def wait_menu(t, timeout=3.0):
    return wait_for(lambda: menu_up(t), t, timeout)


def row_style(t, label):
    for name, y, x in menu_rows(t):
        if name == label:
            c = t.screen.buffer[y][x]
            return (c.fg, c.bg)
    return None


def selected(t):
    """The highlighted row: its label is drawn on another background than the
    menu's frame beside it, which keeps the menu's own style on every row."""
    lit = [name for name, y, x in menu_rows(t)
           if x >= 2 and t.screen.buffer[y][x].bg != t.screen.buffer[y][x - 2].bg]
    return lit[0] if len(lit) == 1 else None


def pick(t, label, settle=1.0):
    for _ in range(len(ROW_LABELS) + 1):
        if selected(t) == label:
            break
        t.send(b"j", 0.3)
    ok = selected(t) == label
    t.send(b"\r", settle)
    return ok


def open_on(r, name, wait=True):
    """A plain right press and release on `name`'s content."""
    r.right(r.content(name))
    up = wait_menu(r.t) if wait else menu_up(r.t)
    if not up:
        r.t.dump(f"{r.case}: no menu on {name}")
    return up


def open_by_key(t):
    t.prefix(b"p", 0.3)
    t.send(b" ", 0.8)
    return wait_menu(t)


# ---------------------------------------------------------------------------
# Mouse cases
# ---------------------------------------------------------------------------

def case_content_shell():
    r = Rig("content_shell", config='[zoom]\nmode = "float"\n')
    before = read(r.raw_file)
    up = open_on(r, "raw")
    check(up, "content_shell: a right press on unclaimed content opens the menu")
    labels = [row[0] for row in menu_rows(r.t)]
    check(labels == ["Float zoom", "Fullscreen zoom", "Go to tab", "Remove from view", "Close pane"],
          f"content_shell: the rows, the configured zoom first ({labels})")
    check(not tab_menu_up(r.t), "content_shell: no tab pane-menu row")
    x, w = r.rects["raw"]
    rows = menu_rows(r.t)
    check(bool(rows) and rows[0][2] >= x and rows[0][1] >= 3,
          f"content_shell: the menu opens at the press ({rows[:1]}, cell from col {x})")
    r.t.send(b"\x1b", 0.5)
    check(not menu_up(r.t), "content_shell: Esc closes it")
    r.raw_unchanged(before, "content_shell")
    r.finish()


def case_content_app():
    r = Rig("content_app")
    before = read(r.stub_file)
    at = r.content("stub", 5, 4)
    r.right(at)
    barrier(r.rundir, r.stub, r.stub_file)
    new = read(r.stub_file)[len(before):]
    x, _ = r.rects["stub"]
    want = (str(at[0] - (x + 1) + 1).encode(), str(at[1] - 1 + 1).encode())
    check(PRESS.findall(new) == [want], f"content_app: one press at {want} reached the stub ({new!r})")
    check(RELEASE.findall(new) == [want], "content_app: and one release")
    check(not menu_up(r.t), "content_app: no menu")
    r.finish()


def case_forced_app():
    r = Rig("forced_app")
    before = read(r.stub_file)
    r.right(r.content("stub"), button=10)
    up = wait_menu(r.t)
    check(up, "forced_app: Alt+right press opens the menu over the tracking app")
    r.t.send(b"\x1b", 0.5)
    r.stub_unchanged(before, "forced_app")
    before = read(r.stub_file)
    r.right(r.content("stub"))
    barrier(r.rundir, r.stub, r.stub_file)
    new = read(r.stub_file)[len(before):]
    check(len(PRESS.findall(new)) == 1 and len(RELEASE.findall(new)) == 1,
          f"forced_app: a plain press still reaches the stub ({new!r})")
    check(not menu_up(r.t), "forced_app: and opens no menu")
    r.finish()


def case_border():
    r = Rig("border")
    before = read(r.stub_file)
    r.right(r.border("stub"))
    check(wait_menu(r.t), "border: a press on the stub cell's frame opens the menu")
    r.t.send(b"\x1b", 0.5)
    r.stub_unchanged(before, "border")
    r.finish()


def case_no_focus_move():
    r = Rig("no_focus_move", focus="shell")
    up = open_on(r, "raw")
    check(up, "no_focus_move: the menu opens on the raw cell")
    check(r.focused_name() == "shell", f"no_focus_move: focus stays on the shell cell ({r.focused_name()})")
    r.t.send(b"\x1b", 0.5)
    check(r.focused_name() == "shell", "no_focus_move: and after Esc")
    r.finish()


def shell_size(r, tag):
    path = f"{r.rundir}/size-{tag}"
    wire_do(r.rundir, lambda w: w.input(r.shell, f"stty size > {path}\n".encode()))
    got = wait_for(lambda: read(path).strip())
    return tuple(int(v) for v in got.split()) if got else None


def case_zoom():
    r = Rig("zoom", focus="raw")
    before = shell_size(r, "before")
    up = open_on(r, "shell")
    check(up, "zoom: the menu opens on the non-focused shell cell")
    check(pick(r.t, "Fullscreen zoom"), "zoom: the zoom row is picked")
    r.t.pump(0.8)
    v = r.view()
    check(v["zoomed"] and r.focused_name() == "shell",
          f"zoom: the View is zoomed on the shell cell (zoomed={v['zoomed']}, focused={r.focused_name()})")
    during = shell_size(r, "during")
    check(before and during and during[0] > before[0] or (during and before and during[1] > before[1]),
          f"zoom: the shell's stty size grew ({before} -> {during})")
    up = open_on(r, "shell")
    labels = [row[0] for row in menu_rows(r.t)]
    check(up and labels[:1] == ["Unzoom"], f"zoom: the zoomed cell offers Unzoom ({labels})")
    check(pick(r.t, "Unzoom"), "zoom: Unzoom is picked")
    r.t.pump(0.8)
    after = shell_size(r, "after")
    check(not r.view()["zoomed"] and after == before, f"zoom: unzoomed, size back ({after})")
    r.finish()


def case_float_kept():
    r = Rig("float_kept", focus="raw")
    wire_do(r.rundir, lambda w: w.send({"ViewToggleZoom": {"id": r.vid, "mode": "float"}}))
    time.sleep(0.4)
    r.t.pump(1.0)
    v = r.view()
    check(v["zoomed"] and v["zoom_mode"] == "float" and r.focused_name() == "raw",
          "float_kept: fixture: the raw cell is floated")
    x, w = r.rects["shell"]
    at = (x + w - 3, 20)
    r.right(at)
    up = wait_menu(r.t)
    check(up, f"float_kept: a press on the shell tile outside the box at {at} opens the menu")
    r.t.send(b"\x1b", 0.6)
    v = r.view()
    check(v["zoomed"] and v["zoom_mode"] == "float" and r.focused_name() == "raw",
          f"float_kept: the raw cell is still floated (zoomed={v['zoomed']}, focused={r.focused_name()})")
    # The rows of the shell cell are ordered by the float on screen, while the
    # config says fullscreen: the first row must zoom in the mode it names.
    r.right(at)
    check(wait_menu(r.t), "float_kept: the menu opens on the shell cell again")
    first = menu_rows(r.t)[0][0] if menu_rows(r.t) else None
    check(first in ("Float zoom", "Fullscreen zoom"), f"float_kept: the first row is a zoom row ({first})")
    r.t.send(b"\r", 1.2)
    v = r.view()
    want = {"Float zoom": "float", "Fullscreen zoom": "fullscreen"}.get(first)
    check(v["zoomed"] and v["zoom_mode"] == want and r.focused_name() == "shell",
          f"float_kept: picking {first!r} zooms the shell cell in that mode "
          f"(zoomed={v['zoomed']}, mode={v['zoom_mode']}, focused={r.focused_name()})")
    r.finish()


def case_gate():
    r = Rig("gate")
    before = read(r.raw_file)
    r.t.prefix(b"x", 0.3)
    r.t.send(b"m", 1.0)
    check(r.t.has("Session Manager"), "gate: fixture: the session manager is open")
    r.right(r.content("raw", 2, 30))
    r.right(r.border("stub"))
    r.right(r.content("raw", 2, 30), button=10)
    r.t.pump(1.0)
    check(not menu_up(r.t), "gate: no menu over the session manager (content, border, Alt)")
    r.t.send(b"\x1b", 0.6)
    check(not r.t.has("Session Manager"), "gate: fixture: the session manager is closed")
    r.raw_unchanged(before, "gate")
    # The answer's own gate: the press is asked while nothing is open, and
    # the palette opens before the paused server can answer.
    r.t.pause_server()
    try:
        asked = time.time()
        r.right(r.content("raw"), wait=0.2)
        r.t.prefix(b":", 0.4)
        took = time.time() - asked
    finally:
        r.t.resume_server()
    check(took < 1.8, f"gate: fixture: the answer is released {took:.2f}s after the press")
    r.t.pump(1.5)
    check(not menu_up(r.t), "gate: an answer that arrives over the palette opens no menu")
    check("a mode or an overlay owns the screen" in r.t.log("client"), "gate: the client logs why")
    r.t.send(b"\x1b", 0.6)
    check(not menu_up(r.t), "gate: nothing opens once the palette is gone")
    r.finish()


def case_late_reply(other_view=False):
    case = "late_reply_view" if other_view else "late_reply"
    r = Rig(case)
    if other_view:
        make_view(r.rundir, [["Local", r.raw], ["Local", r.shell]], name="Other")
        r.t.pump(1.0)
    r.t.pause_server()
    try:
        asked = time.time()
        r.right(r.content("raw"), release=False, wait=0.3)
        if other_view:
            # Inside the 2 s an answer may take, so only the identity check
            # can stop the menu: the switcher straight from the View.
            r.t.send(b"\x1bs", 0.4)
            for _ in range(6):
                if switcher_selected(r.t) == "Other":
                    break
                r.t.send(b"j", 0.15)
            r.t.send(b"\r", 0.3)
        else:
            r.t.prefix(b"wq", 0.6)
        took = time.time() - asked
    finally:
        r.t.resume_server()
    check(took < 1.8, f"{case}: fixture: the reply is released {took:.2f}s after the press, inside the 2 s wait")
    r.t.pump(2.5)
    check(not menu_up(r.t) and not tab_menu_up(r.t), f"{case}: no menu of any kind is on screen")
    log = r.t.log("client")
    check(f"unclaimed right press on pane {r.raw} from Local dropped" in log
          or f"unclaimed right press on pane {r.raw} dropped" in log,
          f"{case}: the client logs the dropped reply")
    check("Other" in bar(r.t) if other_view else VIEW not in bar(r.t),
          f"{case}: the screen is where the user went ({bar(r.t).rstrip()!r})")
    r.right(r.content("raw"), release=True, wait=0.2)
    r.finish()


def case_late_reply_view():
    case_late_reply(other_view=True)


def case_cursor():
    r = Rig("cursor", focus="shell")
    r.t.pump(0.8)
    base = (r.t.screen.cursor.x, r.t.screen.cursor.y)
    x, w = r.rects["shell"]
    check(x < base[0] < x + w, f"cursor: fixture: the cursor is in the shell cell ({base}, cell {x}..{x + w})")
    up = open_by_key(r.t)
    check(up, "cursor: the key opens the menu")
    now = (r.t.screen.cursor.x, r.t.screen.cursor.y)
    check(now == base, f"cursor: with the menu open the cursor is the cell's ({now} vs {base})")
    r.t.send(b"j", 0.5)
    now = (r.t.screen.cursor.x, r.t.screen.cursor.y)
    check(now == base, f"cursor: after moving the highlight too ({now})")
    r.t.send(b"\x1b", 0.6)
    now = (r.t.screen.cursor.x, r.t.screen.cursor.y)
    check(not menu_up(r.t) and now == base, f"cursor: after Esc too ({now})")
    r.finish()


# ---------------------------------------------------------------------------
# Key-opened and row cases
# ---------------------------------------------------------------------------

def case_key():
    r = Rig("key", focus="stub")
    before = read(r.stub_file)
    check(open_by_key(r.t), "key: Prefix p Space opens the menu over the tracking app")
    rows = menu_rows(r.t)
    x, w = r.rects["stub"]
    check(bool(rows) and x < rows[0][2] < x + w and rows[0][1] <= 3,
          f"key: anchored at the stub cell's content top-left ({rows[:1]}, cell {x}..{x + w})")
    check("NORMAL" in bar(r.t), f"key: the View bar reads NORMAL ({bar(r.t).rstrip()!r})")
    r.t.send(b"\x1b", 0.5)
    r.stub_unchanged(before, "key")
    check("pane menu: not available in a view" not in r.t.log("client"), "key: the old no-op is gone")
    check("PaneMenu" not in r.t.log("server"), "key: the server got no PaneMenu")
    r.finish()


def case_goto():
    r = Rig("goto", focus="raw")
    check(open_on(r, "shell"), "goto: the menu opens on the shell cell")
    check(pick(r.t, "Go to tab", 2.0), "goto: Go to tab is picked")
    r.t.pump(1.0)
    b = bar(r.t)
    check(VIEW not in b and "beta" in b, f"goto: the View is gone, the server bar names beta ({b.rstrip()!r})")
    before = len(AT.findall("\n".join(r.t.cell_rows())))
    r.t.send(WHEREAMI, 1.2)
    hits = AT.findall("\n".join(r.t.cell_rows()))
    at = (hits[-1][0], int(hits[-1][1])) if len(hits) > before else None
    check(at == ("beta", r.shell), f"goto: keys reach beta/{r.shell} ({at})")
    check("[COMMAND]" not in bar(r.t), "goto: the bar is not [COMMAND]")
    r.finish()


def case_remove():
    r = Rig("remove", focus="raw")
    check(open_on(r, "shell"), "remove: the menu opens on the shell cell")
    check(pick(r.t, "Remove from view"), "remove: Remove from view is picked")
    r.t.pump(0.8)
    ids = [c["id"] for c in r.view()["cells"]]
    check(r.cell["shell"] not in ids and len(ids) == 2, f"remove: the cell is gone ({ids})")
    check(r.shell in wire_do(r.rundir, lambda w: w.panes()), "remove: the pane lives on")
    r.finish()


def case_close_cancel():
    r = Rig("close_cancel", focus="raw")
    check(open_on(r, "shell"), "close_cancel: the menu opens")
    check(pick(r.t, "Close pane", 0.6), "close_cancel: Close pane is picked")
    labels = [row[0] for row in menu_rows(r.t)]
    check(labels == ["Confirm: Close pane", "Cancel"] and selected(r.t) == "Cancel",
          f"close_cancel: it asks first, resting on Cancel ({labels}, {selected(r.t)})")
    r.t.send(b"\r", 1.5)
    check(r.shell in wire_do(r.rundir, lambda w: w.panes()), "close_cancel: the pane is still there")
    check(r.cell["shell"] in [c["id"] for c in r.view()["cells"]], "close_cancel: so is the cell")
    r.finish()


def case_close_confirm():
    r = Rig("close_confirm", focus="raw")
    wire_do(r.rundir, lambda w: w.send({"ViewAddCells": {"id": r.vid, "cells": [["Local", r.shell]]}}))
    time.sleep(0.4)
    r.t.pump(1.0)
    alias = [c["id"] for c in r.view()["cells"] if c["pane_id"] == r.shell]
    check(len(alias) == 2, f"close_confirm: fixture: two cells alias the shell pane ({alias})")
    r.rects = dict(zip(("raw", "stub", "shell", "alias"), column_rects(r.t, 4)))
    check(open_on(r, "shell"), "close_confirm: the menu opens")
    check(pick(r.t, "Close pane", 0.6), "close_confirm: Close pane is picked")
    r.t.send(b"k", 0.3)
    check(selected(r.t) == "Confirm: Close pane", f"close_confirm: on the confirming row ({selected(r.t)})")
    r.t.send(b"\r", 2.0)
    panes = wire_do(r.rundir, lambda w: w.panes())
    check(r.shell not in panes, f"close_confirm: the pane is gone ({panes})")
    check(r.raw in panes and r.stub in panes, "close_confirm: the other panes of its tab remain")
    ids = [c["id"] for c in r.view()["cells"]]
    check(not set(alias) & set(ids) and len(ids) == 2, f"close_confirm: both cells on the pane are gone ({ids})")
    check(f"view close: closing pane {r.shell}" in r.t.log("client"), "close_confirm: the client logs the close")
    r.finish()


def case_mirror():
    r = Rig("mirror", focus="shell")
    raw0, stub0 = read(r.raw_file), read(r.stub_file)
    r.t.send(b"\x1bi", 1.0)
    check("[MIRROR" in bar(r.t), f"mirror: fixture: armed in the View ({bar(r.t).rstrip()!r})")
    check(open_by_key(r.t), "mirror: the key opens the menu")
    r.t.send(b"j", 0.4)
    r.t.send(b"\x1b", 0.6)
    check(not menu_up(r.t), "mirror: Esc closed the menu")
    check("[MIRROR" in bar(r.t), f"mirror: the menu's Esc did not end mirror mode ({bar(r.t).rstrip()!r})")
    r.raw_unchanged(raw0, "mirror")
    r.stub_unchanged(stub0, "mirror")
    r.t.send(b"\x1b", 0.6)
    check("[MIRROR" not in bar(r.t), "mirror: the next Esc ends mirror mode")
    r.t.send("printf 'M<%s>\\n' clean\r", 1.2)
    check(any("M<clean>" in line for line in r.t.cell_rows()),
          "mirror: the shell's line held no stray j or Esc (its printf ran)")
    r.finish()


def blocked_checks(r, case, reason, open_at):
    notice = f"{reason}: Go to tab and Close pane are unavailable"
    r.right(open_at)
    check(wait_menu(r.t), f"{case}: the menu opens on the cell")
    enabled = row_style(r.t, "Remove from view")
    for label in ("Go to tab", "Close pane"):
        st = row_style(r.t, label)
        check(st is not None and enabled is not None and st[0] != enabled[0],
              f"{case}: {label} is drawn disabled ({st} vs {enabled})")
    check(notice in bar(r.t), f"{case}: the bar explains ({bar(r.t).rstrip()!r})")
    r.t.send(b"j", 0.4)
    check(notice in bar(r.t), f"{case}: j does not clear it ({bar(r.t).rstrip()!r})")
    r.t.pump(TTL + 0.8)
    check(notice not in bar(r.t) and menu_up(r.t), f"{case}: the notice expires, the menu stays")
    close = next((row for row in menu_rows(r.t) if row[0] == "Close pane"), None)
    if close:
        r.left((close[2] + 1, close[1]))
    check(notice in bar(r.t) and menu_up(r.t),
          f"{case}: a click on Close pane shows it again and the menu stays ({bar(r.t).rstrip()!r})")


def case_exited():
    r = Rig("exited", focus="raw")
    wire_do(r.rundir, lambda w: w.input(r.shell, b"exit\n"))
    wait_for(lambda: "pane closed" in "\n".join(r.t.rows_text()), r.t)
    check("pane closed" in "\n".join(r.t.rows_text()), "exited: fixture: the cell reads pane closed")
    blocked_checks(r, "exited", "pane closed", r.content("shell"))
    check(pick(r.t, "Remove from view"), "exited: Remove from view is picked")
    r.t.pump(0.8)
    ids = [c["id"] for c in r.view()["cells"]]
    check(r.cell["shell"] not in ids, f"exited: Remove from view works ({ids})")
    r.finish()


DORMANT_CONFIG = """
[general]
save_sessions = true
automatic_restore = false
"""


def case_dormant():
    case = "dormant"
    rundir = run_dir("rmx-vmenu-d")
    srv = Server(rundir).start(config=DORMANT_CONFIG)
    t = None
    try:
        nap = make_session(rundir, "nap")[0]
        w = Wire(rundir)
        w.send({"ViewCreate": {"name": VIEW}})
        vid = w.await_msg("ViewCreated")["id"]
        w.send({"ViewAddCells": {"id": vid, "cells": [["Local", nap]]}})
        time.sleep(0.5)
        w.close()
        srv.restart()
        live = make_session(rundir, "live")[0]
        w = Wire(rundir)
        w.send({"ViewAddCells": {"id": vid, "cells": [["Local", live]]}})
        time.sleep(0.3)
        w.send({"ViewSetLayout": {"id": vid, "name": "columns"}})
        time.sleep(0.3)
        cells = w.view(vid)["cells"]
        w.close()
        pend = {c["pane_id"]: (c["id"], c.get("pending")) for c in cells}
        check(pend.get(nap, (0, None))[1] == "Dormant", f"{case}: fixture: nap's cell is Dormant ({cells})")
        t = Tui(rundir, cols=COLS, rows=ROWS)
        t.attach({**srv.env, "REMUX_ALLOW_NESTED": "1"})
        enter_view(t)

        class R:
            pass
        r = R()
        r.t, r.rundir, r.case = t, rundir, case
        r.right = lambda at, button=2, release=True, wait=0.6: Rig.right(r, at, button, release, wait)
        r.left = lambda at, wait=0.6: Rig.left(r, at, wait)
        check("session not restored" in "\n".join(t.rows_text()), f"{case}: fixture: the cell reads session not restored")
        rects = column_rects(t, 2)
        order = [c["pane_id"] for c in cells]
        nx, _ = rects[order.index(nap)]
        trees = srv.log().count("msg=ListSessionTree")
        blocked_checks(r, case, "session not restored", (nx + 5, 10))
        check(pick(t, "Remove from view"), f"{case}: Remove from view is picked")
        t.pump(0.8)
        ids = [c["id"] for c in wire_do(rundir, lambda w: w.view(vid))["cells"]]
        check(pend[nap][0] not in ids, f"{case}: Remove from view works ({ids})")
        check(srv.log().count("msg=ListSessionTree") == trees, f"{case}: nothing asked the server where the pane is")
        check(t.alive(), f"{case}: the client is alive")
        t.kill()
        logs = t.log("client") + srv.log()
        check("panicked at" not in logs, f"{case}: no panic in any log")
        t = None
    finally:
        if t is not None:
            t.kill()
        srv.kill()


# ---------------------------------------------------------------------------
# Remote
# ---------------------------------------------------------------------------

def start_fake_remote(name):
    remote = run_dir(f"rmx-vmenu-r/{name}")
    shutil.rmtree(remote, ignore_errors=True)
    for d in ("run", "state", "data", "config", "home", "bin"):
        os.makedirs(f"{remote}/{d}")
    xdg = {
        "XDG_RUNTIME_DIR": f"{remote}/run",
        "XDG_STATE_HOME": f"{remote}/state",
        "XDG_DATA_HOME": f"{remote}/data",
        "XDG_CONFIG_HOME": f"{remote}/config",
    }
    shim = f"{remote}/bin/ssh"
    with open(shim, "w") as f:
        f.write("#!/bin/sh\n" + "".join(f"export {k}={v}\n" for k, v in xdg.items())
                + f"echo $$ >> {relay_pids()}\n" + f"exec {BIN} relay\n")
    os.chmod(shim, 0o755)
    env = {**os.environ, **xdg, "HOME": f"{remote}/home", "SHELL": "/bin/sh", "ENV": "/dev/null",
           "TERM": "xterm-256color", "PS1": "$ "}
    server = subprocess.Popen([BIN, "server"], env=env, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL)
    atexit.register(server.kill)
    deadline = time.time() + 8
    while not os.path.exists(f"{remote}/run/remux.sock"):
        if time.time() > deadline:
            server.kill()
            raise SystemExit("ABORT: the fake remote never bound its socket")
        time.sleep(0.05)
    time.sleep(0.3)
    return remote, server


def server_log(rundir):
    p = f"{rundir}/state/remux/server.log"
    return open(p).read() if os.path.exists(p) else ""


def case_close_remote():
    case = "close_remote"
    remote, server = start_fake_remote(case)
    rpanes = make_session(remote, "rem", splits=1)
    rp = rpanes[1]
    config = '[remotes.mini]\nssh = "whatever"\nremux_path = "remux"\nauto_connect = true\n'
    rundir = run_dir(f"rmx-vmenu/{case}")
    t = Tui(rundir, cols=COLS, rows=ROWS, own_server=True, config=config,
            extra_env={"PATH": f"{remote}/bin:" + os.environ.get("PATH", "")}).start()
    t.pump(1.5)
    hp = wire_do(rundir, lambda w: w.sessions()[0]["tabs"][0]["panes"][0]["id"])
    vid, cells = make_view(rundir, [["Local", hp], [{"Remote": "mini"}, rp]])
    enter_view(t)
    rects = column_rects(t, 2)
    x, _ = rects[1]
    local_before = server_log(rundir)
    t.send(f"\x1b[<2;{x + 6};{6}M\x1b[<2;{x + 6};{6}m".encode(), 0.8)
    up = wait_menu(t)
    if not check(up, f"{case}: the menu opens on the remote cell"):
        t.dump(case)
    check(pick(t, "Close pane", 0.6), f"{case}: Close pane is picked")
    t.send(b"k", 0.3)
    check(selected(t) == "Confirm: Close pane", f"{case}: on the confirming row")
    t.send(b"\r", 2.5)
    rest = wire_do(remote, lambda w: w.panes())
    check(rp not in rest and rpanes[0] in rest, f"{case}: the pane is gone from the remote's tree ({rest})")
    local_after = server_log(rundir)[len(local_before):]
    check("PaneCloseById" not in local_after, f"{case}: the local server got no PaneCloseById")
    check("PaneCloseById" in server_log(remote), f"{case}: the remote's server.log has it")
    ids = [c["id"] for c in wire_do(rundir, lambda w: w.view(vid))["cells"]]
    check(cells[1] not in ids, f"{case}: the cell is gone ({ids})")
    check(t.alive(), f"{case}: the client is alive")
    t.kill()
    check("panicked at" not in t.log("client") + t.log("server") + server_log(remote), f"{case}: no panic in any log")
    server.kill()
    server.wait()


CASES = {
    "content_shell": case_content_shell,
    "content_app": case_content_app,
    "forced_app": case_forced_app,
    "border": case_border,
    "key": case_key,
    "no_focus_move": case_no_focus_move,
    "zoom": case_zoom,
    "float_kept": case_float_kept,
    "goto": case_goto,
    "remove": case_remove,
    "close_cancel": case_close_cancel,
    "close_confirm": case_close_confirm,
    "close_remote": case_close_remote,
    "dormant": case_dormant,
    "exited": case_exited,
    "gate": case_gate,
    "mirror": case_mirror,
    "late_reply": case_late_reply,
    "late_reply_view": case_late_reply_view,
    "cursor": case_cursor,
}


def main():
    wanted = sys.argv[1:] or list(CASES)
    unknown = [w for w in wanted if w not in CASES]
    if unknown:
        raise SystemExit(f"unknown case(s): {unknown}; known: {list(CASES)}")
    for name in wanted:
        print(f"[{name}]")
        CASES[name]()
    if FAILS:
        print(f"\n{len(FAILS)} FAILED")
        for f in FAILS:
            print("  - " + f)
        sys.exit(1)
    print("\nALL PASS")


if __name__ == "__main__":
    main()
