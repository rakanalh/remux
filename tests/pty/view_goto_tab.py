#!/usr/bin/env python3
"""`Prefix w g` in a View goes to the focused cell's own pane, in its session
and tab, on its own connection; every refusal keeps the View and says why on
its bar for `VIEW_NOTICE_TTL`.

Landing cases (the shell that receives the next line proves where the keys go:
`printf` assembles `AT<session/pane>` from the pane's own `REMUX_SESSION` and
`REMUX_PANE`, so neither the echoed command nor a stale frame can satisfy it):

  other_session  a cell of session `beta`, entered from another session
  inactive_tab   the cell's pane is in beta's second tab, not its active one,
                 and is not that tab's focused pane
  monocle        the cell's tab is Monocle with another pane on top
  popup_up       the cell's tab has its popup up: the jump hides it, then a
                 PopupToggle shows the SAME shell (a variable set in it before)
  palette        the command palette's `ViewGotoTab` does the same
  mirror         armed in the View: the jump ends the View's mirror, and the
                 server bar after landing has no `[MIRROR`
  remote         a cell on the fake remote `mini`: the landing line is written
                 to a file by the remote pane's shell, naming the remote's own
                 runtime dir, and only the remote's server.log sees the jump
  dormant        after its refusal, a ResurrectSession, and the same key lands

Refusal cases (each reads its exact notice on the View bar right after the
key, then sends NO input for the TTL + 1.5 s and reads it gone, so only the
expiry timer can have repainted; each also asserts its client log line):

  dormant        restored session not resurrected: `session not restored`, and
                 the local server.log gets no ListSessionTree and no Attach
  exited         `pane closed`
  popup_cell     a cell aliasing a popup pane: `pane is not in a tab`
  view_changed   the remote's SessionList is held until the user has entered
                 another View: the stale jump is dropped and they stay there
  remote_down    the relay killed and redials failing: `remote mini not
                 connected`, and the ssh shim is not run by the key
  timeout        the server paused past the 3 s wait: `no answer from local`;
                 the late tree after the resume does not move the client
  session_gone   the target session is killed while the server is paused, so
                 either the tree or the session list finds it gone
  notice_key     a focus key inside the TTL clears the notice AND moves focus
  notice_leave   `Prefix w q` inside the TTL, then re-entering: no notice. The
                 prefix key itself clears a notice, so this cannot tell a
                 leave-clear from a key-clear.
  outside_view   no View: nothing on screen, the keys still reach the pane
                 focused before, the bar reads NORMAL

After every key the server must not read `[COMMAND]`: on landing the bar is
read; inside a View the last `ModeChanged` the foreground server logged is
checked. Every case ends with the client alive and no `panicked at` in any log.

Run from the repo root:  python3 tests/pty/view_goto_tab.py [case ...]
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
from rundirs import kill_relays, relay_pids, run_dir  # noqa: E402

COLS, ROWS = 120, 40
VIEW = "Gview"
TTL = 4.0
WHEREAMI = "printf 'AT<%s/%s>\\n' \"$REMUX_SESSION\" \"$REMUX_PANE\"\r"
AT = re.compile(r"AT<([^/>]+)/%?(\d+)>")
MODE = re.compile(r'ModeChanged \{ mode: "([A-Z_]+)" \}')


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

    def session(self, name):
        return next(s for s in self.sessions() if s["name"] == name)

    def view(self, vid):
        """A fresh `ViewList` entry for `vid`: a rename to the same name
        broadcasts one and changes nothing."""
        self.send({"ViewRename": {"id": vid, "name": VIEW}})
        last = self.await_msg("ViewList")
        self.s.settimeout(0.5)
        try:
            while True:
                m = self.recv()
                if isinstance(m, dict) and "ViewList" in m:
                    last = m["ViewList"]
        except socket.timeout:
            pass
        finally:
            self.s.settimeout(3.0)
        return next(v for v in last["views"] if v["id"] == vid)

    def close(self):
        self.s.close()


fails = []


def check(ok, label):
    print(("  PASS  " if ok else "  FAIL  ") + label)
    if not ok:
        fails.append(label)
    return ok


# ---------------------------------------------------------------------------
# Rig
# ---------------------------------------------------------------------------

def make_session(rundir, name, setup=()):
    """Session `name`, sized, then each of `setup`'s messages sent while
    attached. Returns its tree entry."""
    w = Wire(rundir)
    w.send({"CreateSession": {"name": name, "folder": None}})
    w.send({"Attach": {"session_name": name}})
    w.send({"Resize": {"cols": 100, "rows": 30}})
    time.sleep(0.6)
    for msg in setup:
        w.send(msg)
        time.sleep(0.6)
    entry = w.session(name)
    w.close()
    return entry


def make_view(rundir, cells, layout="columns"):
    """A View of `cells` (`[conn, pane]` pairs) named VIEW. Returns
    `(view id, [cell ids in order])`."""
    w = Wire(rundir)
    w.send({"ViewCreate": {"name": VIEW}})
    vid = w.await_msg("ViewCreated")["id"]
    w.send({"ViewAddCells": {"id": vid, "cells": cells}})
    time.sleep(0.3)
    w.send({"ViewSetLayout": {"id": vid, "name": layout}})
    time.sleep(0.3)
    ids = [c["id"] for c in w.view(vid)["cells"]]
    w.close()
    return vid, ids


def focus_cell(rundir, vid, cell_id):
    w = Wire(rundir)
    w.send({"ViewSetFocus": {"id": vid, "cell_id": cell_id}})
    time.sleep(0.3)
    focused = w.view(vid)["focused"]
    w.close()
    return focused


SWITCHER_TITLE = "Switch Session"


def switcher_rows(t):
    scr = t.screen
    for y, line in enumerate(t.rows_text()):
        at = line.find(SWITCHER_TITLE)
        if at < 0:
            continue
        x0, x1 = line.rfind("╭", 0, at) + 1, line.find("╮", at)
        out = []
        for yy in range(y + 1, scr.lines):
            edge = scr.buffer[yy][x0 - 1].data
            if edge == "╰":
                break
            if edge != "│":
                continue
            row = scr.buffer[yy]
            bgs = [row[x].bg for x in range(x0, x1)]
            out.append(("".join(row[x].data for x in range(x0, x1)).strip(),
                        max(set(bgs), key=bgs.count)))
        return out
    return []


def switcher_selected(t):
    rows = switcher_rows(t)
    if not rows:
        return None
    modal = max({bg for _, bg in rows}, key=[bg for _, bg in rows].count)
    for text, bg in rows:
        if bg != modal:
            return text
    return None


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
    view_ready(t)
    if name not in bar(t):
        t.dump("not in the view")
        raise SystemExit("ABORT: the view never came up; every check after it would be vacuous")


def view_ready(t, timeout=10.0):
    end = time.time() + timeout
    while time.time() < end:
        text = "\n".join(t.rows_text())
        if "waiting for" not in text and "connecting to" not in text:
            t.pump(0.5)
            return True
        t.pump(0.3)
    return False


def bar(t):
    return t.cell_rows()[-1]


def in_view(t):
    return VIEW in bar(t)


def where(t):
    """The (session, pane) the keyboard reaches, as that pane's shell says."""
    before = len(AT.findall("\n".join(t.cell_rows())))
    t.send(WHEREAMI, 1.2)
    hits = AT.findall("\n".join(t.cell_rows()))
    return (hits[-1][0], int(hits[-1][1])) if len(hits) > before else None


def go(t, settle=2.0):
    t.prefix(b"wg", settle)


def last_mode(rundir):
    modes = MODE.findall(server_log(rundir))
    return modes[-1] if modes else None


def server_log(rundir):
    p = f"{rundir}/state/remux/server.log"
    return open(p).read() if os.path.exists(p) else ""


def server_bar(t):
    """The bar is the server's: no View name and no notice. A View that stayed
    up would also send the next keys to the target pane, since it is the
    focused cell, so only the bar tells a landing from a refusal."""
    b = bar(t)
    return VIEW not in b and "go to tab" not in b and "jump:" not in b


def landed(t, rundir, session, pane, label):
    t.pump(1.0)
    check(server_bar(t), f"{label}: the View is gone ({bar(t).rstrip()!r})")
    at = where(t)
    if not check(at == (session, pane), f"{label}: keys reach {session}/{pane}, the shell said {at}"):
        t.dump(label)
    b = bar(t)
    check(session in b and "[COMMAND]" not in b,
          f"{label}: the server bar names {session} and is not [COMMAND] ({b.rstrip()!r})")


def refused(t, rundir, notice, log_line, label):
    """The notice is on the bar now, and gone after the TTL with no input."""
    b = bar(t)
    if not check(notice in b, f"{label}: the bar reads {notice!r} ({b.rstrip()!r})"):
        t.dump(label)
    check(log_line in t.log("client"), f"{label}: the client logs {log_line!r}")
    check(last_mode(rundir) == "NORMAL",
          f"{label}: the server was told NORMAL last ({last_mode(rundir)})")
    t.pump(TTL + 1.5)
    b = bar(t)
    check(notice not in b and VIEW in b,
          f"{label}: with no input the notice expires and the name is back ({b.rstrip()!r})")


def finish(t, label, extra_logs=()):
    check(t.alive(), f"{label}: the client is alive")
    logs = t.log("client") + t.log("server") + "".join(extra_logs)
    check("panicked at" not in logs, f"{label}: no panic in any log")
    t.kill()


def rig(name, config=None, extra_env=None):
    rundir = run_dir(f"rmx-vgoto/{name}")
    t = Tui(rundir, cols=COLS, rows=ROWS, own_server=True, config=config,
            extra_env=extra_env).start()
    t.pump(1.0)
    w = Wire(rundir)
    home = w.sessions()[0]
    w.close()
    return t, rundir, home


def home_and_beta(name, beta_setup=(), config=None):
    """The client's own session plus `beta`; a View of the home pane and
    beta's first pane, focused on beta's. Not yet entered."""
    t, rundir, home = rig(name, config)
    beta = make_session(rundir, "beta", beta_setup)
    return t, rundir, home, beta


# ---------------------------------------------------------------------------
# Landing cases
# ---------------------------------------------------------------------------

def case_other_session():
    label = "other_session"
    t, rundir, home, beta = home_and_beta(label)
    hp, bp = home["tabs"][0]["panes"][0]["id"], beta["tabs"][0]["panes"][0]["id"]
    vid, cells = make_view(rundir, [["Local", hp], ["Local", bp]])
    focus_cell(rundir, vid, cells[1])
    enter_view(t)
    check("beta" in bar(t), f"{label}: fixture: the beta cell is focused ({bar(t).rstrip()!r})")
    go(t)
    landed(t, rundir, "beta", bp, label)
    check(f'view goto: pane {bp} is in session="beta" tab_index=0' in t.log("client"),
          f"{label}: the client logs where the pane is")
    finish(t, label)


def case_mirror():
    label = "mirror"
    t, rundir, home, beta = home_and_beta(label)
    hp, bp = home["tabs"][0]["panes"][0]["id"], beta["tabs"][0]["panes"][0]["id"]
    vid, cells = make_view(rundir, [["Local", hp], ["Local", bp]])
    focus_cell(rundir, vid, cells[1])
    enter_view(t)
    t.send(b"\x1bi", 1.0)
    if not check("[MIRROR" in bar(t), f"{label}: fixture: armed in the View ({bar(t).rstrip()!r})"):
        t.dump(label)
    go(t)
    landed(t, rundir, "beta", bp, label)
    check("[MIRROR" not in bar(t), f"{label}: the bar after landing has no [MIRROR ({bar(t).rstrip()!r})")
    check(f"mirror: ended View {{ id: {vid} }} (scope left)" in t.log("client"),
          f"{label}: the client logs the View's mirror ended by the scope sweep")
    finish(t, label)


def case_inactive_tab():
    label = "inactive_tab"
    t, rundir, home, beta = home_and_beta(label, beta_setup=(
        {"Command": "TabNew"},
        {"Command": "PaneSplitVertical"},
        {"Command": {"TabGoto": 0}},
    ))
    tabs = beta["tabs"]
    check(len(tabs) == 2 and len(tabs[1]["panes"]) == 2 and tabs[0]["is_active"],
          f"{label}: fixture: beta has its first tab active and two panes in its second")
    second = tabs[1]["panes"]
    target = next(p["id"] for p in second if not p["is_focused"])
    hp = home["tabs"][0]["panes"][0]["id"]
    vid, cells = make_view(rundir, [["Local", hp], ["Local", target]])
    focus_cell(rundir, vid, cells[1])
    enter_view(t)
    go(t)
    landed(t, rundir, "beta", target, label)
    finish(t, label)


def case_monocle():
    label = "monocle"
    # A split ejects to Custom, so the layout is set after it.
    t, rundir, home, beta = home_and_beta(label, beta_setup=(
        {"Command": "PaneSplitVertical"},
        {"Command": {"LayoutSet": "monocle"}},
    ))
    panes = beta["tabs"][0]["panes"]
    target = next(p["id"] for p in panes if not p["is_focused"])
    hp = home["tabs"][0]["panes"][0]["id"]
    vid, cells = make_view(rundir, [["Local", hp], ["Local", target]])
    focus_cell(rundir, vid, cells[1])
    enter_view(t)
    go(t)
    landed(t, rundir, "beta", target, label)
    check("monocle" in bar(t), f"{label}: still Monocle ({bar(t).rstrip()!r})")
    finish(t, label)


def case_popup_up():
    label = "popup_up"
    t, rundir, home, beta = home_and_beta(label, beta_setup=(
        {"Command": "PaneSplitVertical"},
        {"Command": {"PopupToggle": None}},
        {"Input": {"data": list(b"MARK=$(printf 'k%sv' 7171)\n")}},
        {"Input": {"data": list(f"printf '%s' \"$REMUX_PANE\" > {run_dir('rmx-vgoto/popup_up')}/popid\n".encode())}},
    ))
    popid = int(open(f"{rundir}/popid").read().strip())
    panes = beta["tabs"][0]["panes"]
    target = next(p["id"] for p in panes if not p["is_focused"])
    check(popid not in [p["id"] for p in panes], f"{label}: fixture: the popup {popid} is not a tab pane")
    hp = home["tabs"][0]["panes"][0]["id"]
    vid, cells = make_view(rundir, [["Local", hp], ["Local", target]])
    focus_cell(rundir, vid, cells[1])
    enter_view(t)
    go(t)
    landed(t, rundir, "beta", target, label)
    check("hidden" in server_log(rundir) and "popup of tab 0 of 'beta' hidden" in server_log(rundir),
          f"{label}: the server logs the hide")
    w = Wire(rundir)
    w.send({"Attach": {"session_name": "beta"}})
    w.send({"Resize": {"cols": COLS, "rows": ROWS}})
    time.sleep(0.4)
    w.send({"Command": {"PopupToggle": None}})
    time.sleep(0.8)
    w.close()
    t.pump(1.0)
    t.send("printf 'P<%s>\\n' \"$MARK\"\r", 1.2)
    screen = "\n".join(t.cell_rows())
    if not check("P<k7171v>" in screen, f"{label}: PopupToggle shows the same shell, MARK still set"):
        t.dump(label)
    finish(t, label)


def case_palette():
    label = "palette"
    t, rundir, home, beta = home_and_beta(label)
    hp, bp = home["tabs"][0]["panes"][0]["id"], beta["tabs"][0]["panes"][0]["id"]
    vid, cells = make_view(rundir, [["Local", hp], ["Local", bp]])
    focus_cell(rundir, vid, cells[1])
    enter_view(t)
    t.prefix(b":", 0.8)
    t.send(b"ViewGotoT", 0.6)
    check(t.has("ViewGotoTab"), f"{label}: the palette lists ViewGotoTab")
    t.send(b"\r", 2.0)
    landed(t, rundir, "beta", bp, label)
    finish(t, label)


# ---------------------------------------------------------------------------
# Refusal cases, local
# ---------------------------------------------------------------------------

def exited_rig(label):
    """A View of the home pane and an exited beta pane, columns, focused on
    the exited one."""
    t, rundir, home, beta = home_and_beta(label, beta_setup=({"Command": "PaneSplitVertical"},))
    panes = beta["tabs"][0]["panes"]
    gone = panes[1]["id"]
    hp = home["tabs"][0]["panes"][0]["id"]
    vid, cells = make_view(rundir, [["Local", hp], ["Local", gone]])
    focus_cell(rundir, vid, cells[1])
    enter_view(t)
    w = Wire(rundir)
    w.send({"InputToPane": {"pane_id": gone, "data": list(b"exit\n")}})
    time.sleep(0.5)
    w.close()
    t.pump(1.5)
    if not check("pane closed" in "\n".join(t.rows_text()), f"{label}: fixture: the cell reads pane closed"):
        t.dump(label)
    return t, rundir, vid, hp, gone


def case_exited():
    label = "exited"
    t, rundir, _, _, gone = exited_rig(label)
    go(t)
    refused(t, rundir, "go to tab: pane closed",
            f"view goto: refused, pane {gone} on Local has exited", label)
    finish(t, label)


def case_notice_key():
    label = "notice_key"
    t, rundir, vid, hp, _ = exited_rig(label)
    go(t)
    check("go to tab: pane closed" in bar(t), f"{label}: the notice is up")
    t.send(b"\x1bh", 0.5)
    check("go to tab" not in bar(t), f"{label}: a key clears the notice at once ({bar(t).rstrip()!r})")
    w = Wire(rundir)
    focused = w.view(vid)["focused"]
    w.close()
    check(focused == 0, f"{label}: and the key still moved focus (focused={focused})")
    at = where(t)
    check(at is not None and at[1] == hp, f"{label}: keys reach the home pane {hp}: {at}")
    finish(t, label)


def case_notice_leave():
    label = "notice_leave"
    t, rundir, _, _, _ = exited_rig(label)
    go(t)
    check("go to tab: pane closed" in bar(t), f"{label}: the notice is up")
    t.prefix(b"wq", 1.5)
    check(not in_view(t), f"{label}: Prefix w q left the view")
    enter_view(t)
    b = bar(t)
    check("go to tab" not in b and VIEW in b, f"{label}: no notice on re-entry ({b.rstrip()!r})")
    finish(t, label)


def case_popup_cell():
    label = "popup_cell"
    t, rundir, home, beta = home_and_beta(label, beta_setup=(
        {"Command": {"PopupToggle": None}},
        {"Input": {"data": list(f"printf '%s' \"$REMUX_PANE\" > {run_dir('rmx-vgoto/popup_cell')}/popid\n".encode())}},
    ))
    popid = int(open(f"{rundir}/popid").read().strip())
    hp = home["tabs"][0]["panes"][0]["id"]
    vid, cells = make_view(rundir, [["Local", hp], ["Local", popid]])
    focus_cell(rundir, vid, cells[1])
    enter_view(t)
    go(t)
    refused(t, rundir, "go to tab: pane is not in a tab",
            f"view goto: dropped, pane {popid} is in no tab", label)
    finish(t, label)


def case_outside_view():
    label = "outside_view"
    t, rundir, home = rig(label)
    w = Wire(rundir)
    w.send({"Attach": {"session_name": home["name"]}})
    w.send({"Resize": {"cols": COLS, "rows": ROWS}})
    time.sleep(0.4)
    w.send({"Command": "PaneSplitVertical"})
    time.sleep(0.8)
    w.close()
    t.pump(1.0)
    before = where(t)
    check(before is not None, f"{label}: fixture: a pane answers {before}")
    go(t, 1.5)
    screen = "\n".join(t.cell_rows())
    check("go to tab" not in screen, f"{label}: no notice or overlay text on screen")
    b = bar(t)
    check("NORMAL" in b and "[COMMAND]" not in b, f"{label}: the bar reads NORMAL ({b.rstrip()!r})")
    after = where(t)
    check(after == before, f"{label}: keys still reach the pane focused before ({before} -> {after})")
    check("view goto: refused, not in a view" in t.log("client"),
          f"{label}: the client logs the no-op")
    finish(t, label)


def case_timeout():
    label = "timeout"
    t, rundir, home, beta = home_and_beta(label)
    hp, bp = home["tabs"][0]["panes"][0]["id"], beta["tabs"][0]["panes"][0]["id"]
    vid, cells = make_view(rundir, [["Local", hp], ["Local", bp]])
    focus_cell(rundir, vid, cells[1])
    enter_view(t)
    t.pause_server()
    try:
        start = time.time()
        go(t, 0.5)
        check("go to tab" not in bar(t), f"{label}: no notice before the wait is over")
        t.pump(3.6 - (time.time() - start))
        b = bar(t)
        if not check("go to tab: no answer from local" in b,
                     f"{label}: the bar reads the timeout ({b.rstrip()!r})"):
            t.dump(label)
        t.pump(max(0.0, 4.0 - (time.time() - start)))
    finally:
        t.resume_server()
    t.pump(TTL + 1.0)
    b = bar(t)
    check("go to tab" not in b and in_view(t),
          f"{label}: the notice expired and the late tree left the client in the View ({b.rstrip()!r})")
    check("view goto: dropped, no answer in time" in t.log("client"), f"{label}: the client logs the drop")
    finish(t, label)


def case_session_gone():
    label = "session_gone"
    t, rundir, home, beta = home_and_beta(label)
    hp, bp = home["tabs"][0]["panes"][0]["id"], beta["tabs"][0]["panes"][0]["id"]
    vid, cells = make_view(rundir, [["Local", hp], ["Local", bp]])
    focus_cell(rundir, vid, cells[1])
    enter_view(t)
    w = Wire(rundir)
    t.pause_server()
    try:
        go(t, 0.5)
        w.send({"KillSession": {"name": "beta"}})
    finally:
        t.resume_server()
    t.pump(2.0)
    w.close()
    b = bar(t)
    log = t.log("client")
    no_tab = f"view goto: dropped, pane {bp} is in no tab" in log
    gone = "dropped, the session is gone" in log
    check(no_tab or gone, f"{label}: the client logs a drop (no tab: {no_tab}, gone: {gone})")
    want = "go to tab: pane is not in a tab" if no_tab else "jump: session beta is gone"
    if not check(want in b, f"{label}: the bar reads {want!r} ({b.rstrip()!r})"):
        t.dump(label)
    print(f"        ({'the tree' if no_tab else 'the session list'} found beta gone)")
    t.pump(TTL + 1.5)
    check(in_view(t), f"{label}: the View stays, its name back after the notice ({bar(t).rstrip()!r})")
    finish(t, label)


# ---------------------------------------------------------------------------
# Dormant
# ---------------------------------------------------------------------------

DORMANT_CONFIG = """
[general]
save_sessions = true
automatic_restore = false
"""


def case_dormant():
    label = "dormant"
    rundir = run_dir("rmx-vgoto/dormant")
    srv = Server(rundir).start(config=DORMANT_CONFIG)
    t = None
    try:
        nap = make_session(rundir, "nap")["tabs"][0]["panes"][0]["id"]
        w = Wire(rundir)
        w.send({"ViewCreate": {"name": VIEW}})
        vid = w.await_msg("ViewCreated")["id"]
        w.send({"ViewAddCells": {"id": vid, "cells": [["Local", nap]]}})
        time.sleep(0.5)
        w.close()
        srv.restart()
        live = make_session(rundir, "live")["tabs"][0]["panes"][0]["id"]
        w = Wire(rundir)
        w.send({"ViewAddCells": {"id": vid, "cells": [["Local", live]]}})
        time.sleep(0.3)
        w.send({"ViewSetLayout": {"id": vid, "name": "columns"}})
        time.sleep(0.3)
        cells = w.view(vid)["cells"]
        w.close()
        pend = {c["pane_id"]: (c["id"], c.get("pending")) for c in cells}
        check(pend.get(nap, (0, None))[1] == "Dormant", f"{label}: fixture: nap's cell is Dormant ({cells})")
        focus_cell(rundir, vid, pend[nap][0])

        t = Tui(rundir, cols=COLS, rows=ROWS)
        t.attach({**srv.env, "REMUX_ALLOW_NESTED": "1"})
        enter_view(t)
        check("session not restored" in "\n".join(t.rows_text()),
              f"{label}: fixture: the cell reads session not restored")
        trees, attaches = (server_log(rundir).count("msg=ListSessionTree"),
                           server_log(rundir).count("msg=Attach"))
        go(t)
        t.pump(0.5)
        check(server_log(rundir).count("msg=ListSessionTree") == trees,
              f"{label}: the server got no ListSessionTree for the key")
        check(server_log(rundir).count("msg=Attach") == attaches, f"{label}: nor an Attach")
        refused(t, rundir, "go to tab: session not restored",
                f"view goto: refused, cell {pend[nap][0]} is pending (Dormant)", label)

        w = Wire(rundir)
        w.send({"ResurrectSession": {"name": "nap"}})
        time.sleep(1.5)
        w.close()
        t.pump(2.0)
        go(t)
        landed(t, rundir, "nap", nap, f"{label} (resurrected)")
        finish(t, label)
        t = None
    finally:
        if t is not None:
            t.kill()
        srv.kill()


# ---------------------------------------------------------------------------
# Remote
# ---------------------------------------------------------------------------

# Between the `ssh` shim and the relay: everything passes, except that a
# `SessionList` from the remote waits while the `hold` file exists, after
# touching `held` so the harness knows one is waiting.
HOLD_PROXY = r"""
import os, struct, subprocess, sys, threading, time
hold, held = sys.argv[1], sys.argv[2]
relay = subprocess.Popen(sys.argv[3:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
def up():
    while True:
        b = os.read(0, 65536)
        if not b:
            break
        relay.stdin.write(b)
        relay.stdin.flush()
    relay.stdin.close()
threading.Thread(target=up, daemon=True).start()
def exact(k):
    buf = b""
    while len(buf) < k:
        c = relay.stdout.read(k - len(buf))
        if not c:
            os._exit(0)
        buf += c
    return buf
while True:
    hdr = exact(4)
    body = exact(struct.unpack(">I", hdr)[0])
    if body.startswith(b'{"SessionList"') and os.path.exists(hold):
        open(held, "a").close()
        while os.path.exists(hold):
            time.sleep(0.05)
    os.write(1, hdr + body)
"""


def start_fake_remote(name, hold=False):
    remote = run_dir(f"rmx-vgoto-r/{name}")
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
        f.write("#!/bin/sh\n" + f"echo call >> {remote}/shim.calls\n"
                + "".join(f"export {k}={v}\n" for k, v in xdg.items())
                + f"echo $$ >> {relay_pids()}\n"
                + (f"exec python3 -I {remote}/bin/proxy.py {remote}/hold {remote}/held {BIN} relay\n"
                   if hold else f"exec {BIN} relay\n"))
    os.chmod(shim, 0o755)
    if hold:
        with open(f"{remote}/bin/proxy.py", "w") as f:
            f.write(HOLD_PROXY)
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


def remote_rig(label, hold=False):
    remote, server = start_fake_remote(label, hold)
    rp = make_session(remote, "rem")["tabs"][0]["panes"][0]["id"]
    config = '[remotes.mini]\nssh = "whatever"\nremux_path = "remux"\nauto_connect = true\n'
    env = {"PATH": f"{remote}/bin:" + os.environ.get("PATH", "")}
    t, rundir, home = rig(label, config=config, extra_env=env)
    hp = home["tabs"][0]["panes"][0]["id"]
    vid, cells = make_view(rundir, [["Local", hp], [{"Remote": "mini"}, rp]])
    focus_cell(rundir, vid, cells[1])
    enter_view(t)
    if not check("rem" in bar(t), f"{label}: fixture: the remote cell is focused ({bar(t).rstrip()!r})"):
        t.dump(label)
    return t, rundir, remote, server, rp


def case_remote():
    label = "remote"
    t, rundir, remote, server, rp = remote_rig(label)
    local_before = server_log(rundir)
    go(t, 3.0)
    t.pump(1.0)
    check(server_bar(t), f"{label}: the View is gone ({bar(t).rstrip()!r})")
    proof = f"{remote}/at"
    t.send(f"printf 'AT<%s/%s>@%s\\n' \"$REMUX_SESSION\" \"$REMUX_PANE\" \"$XDG_RUNTIME_DIR\" >> {proof}\r", 1.5)
    got = open(proof).read() if os.path.exists(proof) else ""
    if not check(f"AT<rem/{rp}>@{remote}/run" in got,
                 f"{label}: the remote pane {rp} of rem wrote the landing line ({got!r})"):
        t.dump(label)
    b = bar(t)
    check(server_bar(t) and "rem" in b and "[COMMAND]" not in b,
          f"{label}: the server bar names rem ({b.rstrip()!r})")
    rlog = server_log(remote)
    a = rlog.rfind("msg=Attach")
    s = rlog.rfind("SessionSwitchPane")
    check(a >= 0 and s > a, f"{label}: the remote's server.log has Attach then SessionSwitchPane")
    local_after = server_log(rundir)[len(local_before):]
    check("SessionSwitchPane" not in local_after and "msg=Attach" not in local_after,
          f"{label}: the local server.log has neither after the key")
    finish(t, label, extra_logs=(rlog,))
    server.kill()
    server.wait()


def case_remote_down():
    label = "remote_down"
    t, rundir, remote, server, rp = remote_rig(label)
    shim = f"{remote}/bin/ssh"
    with open(shim, "w") as f:
        f.write(f"#!/bin/sh\necho call >> {remote}/shim.calls\nexit 1\n")
    kill_relays()
    end = time.time() + 10
    while time.time() < end:
        screen = "\n".join(t.rows_text())
        if "disconnected" in screen or "not connected" in screen:
            break
        t.pump(0.3)
    t.pump(2.0)
    if not check("disconnected" in "\n".join(t.rows_text()) or "not connected" in "\n".join(t.rows_text()),
                 f"{label}: fixture: the remote cell reads disconnected"):
        t.dump(label)
    calls = open(f"{remote}/shim.calls").read().count("call")
    go(t)
    refused(t, rundir, "go to tab: remote mini not connected",
            'view goto: refused, Remote("mini") is not connected', label)
    check(open(f"{remote}/shim.calls").read().count("call") == calls,
          f"{label}: the key ran no ssh ({calls} calls before)")
    finish(t, label, extra_logs=(server_log(remote),))
    server.kill()
    server.wait()


def case_view_changed():
    """The jump waits for the remote's `SessionList`; the user enters another
    View before it comes, and the late reply must not pull them out of it."""
    label = "view_changed"
    t, rundir, remote, server, rp = remote_rig(label, hold=True)
    w = Wire(rundir)
    w.send({"ViewCreate": {"name": "Other"}})
    other = w.await_msg("ViewCreated")["id"]
    hp = w.sessions()[0]["tabs"][0]["panes"][0]["id"]
    w.send({"ViewAddCells": {"id": other, "cells": [["Local", hp]]}})
    time.sleep(0.4)
    w.close()
    open(f"{remote}/hold", "w").close()
    try:
        go(t, 0.5)
        end = time.time() + 8
        while time.time() < end and not os.path.exists(f"{remote}/held"):
            t.pump(0.2)
        if not check(os.path.exists(f"{remote}/held"),
                     f"{label}: fixture: the jump is waiting on the remote's SessionList"):
            t.dump(label)
        enter_view(t, "Other")
    finally:
        os.remove(f"{remote}/hold")
    t.pump(2.5)
    b = bar(t)
    if not check("Other" in b and " rem " not in b, f"{label}: the client stays in the other View ({b.rstrip()!r})"):
        t.dump(label)
    check("dropped, the view changed" in t.log("client"), f"{label}: the client logs the stale jump")
    check("SessionSwitchPane" not in server_log(remote), f"{label}: the remote never got the switch")
    finish(t, label, extra_logs=(server_log(remote),))
    server.kill()
    server.wait()


CASES = {
    "other_session": case_other_session,
    "mirror": case_mirror,
    "inactive_tab": case_inactive_tab,
    "monocle": case_monocle,
    "popup_up": case_popup_up,
    "palette": case_palette,
    "exited": case_exited,
    "popup_cell": case_popup_cell,
    "notice_key": case_notice_key,
    "notice_leave": case_notice_leave,
    "outside_view": case_outside_view,
    "timeout": case_timeout,
    "session_gone": case_session_gone,
    "dormant": case_dormant,
    "remote": case_remote,
    "remote_down": case_remote_down,
    "view_changed": case_view_changed,
}


def main():
    wanted = sys.argv[1:] or list(CASES)
    unknown = [w for w in wanted if w not in CASES]
    if unknown:
        raise SystemExit(f"unknown case(s): {unknown}; known: {list(CASES)}")
    for name in wanted:
        print(name)
        CASES[name]()
    print(f"\n{'FAILED: ' + str(len(fails)) if fails else 'ALL PASS'} ({len(wanted)} cases)")
    for f in fails:
        print("  - " + f)
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
