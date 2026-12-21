#!/usr/bin/env python3
"""Pane stacks inside a View, through the REAL client (PTY harness).

The View's cells are panes of a background tab, so each pane is sized by its
cell alone. Every pane runs one program (`cell.sh`) that

  - prints `<MK:pane id>`, assembled by printf, so the marker is on screen only
    where that pane's content is drawn;
  - runs `winch_report.sh`, so the size asserted is the `stty size` the pane saw;
  - appends every byte it is sent to a file, which is how a key is proved to
    reach one pane and no other.

"No other pane got it" is bounded by a barrier byte sent to every pane by id
after the keys and awaited in its file, never by a sleep.

  repro        four columns, focus the 2nd, `Prefix p S l`: the user's report
  styles       the same in tmux style, where a stack's bar takes the top row
  next_prev    `Prefix p ]` and `[` through a stack of three, wrapping
  focus_dir    `Alt+l` walks the stack, then leaves it
  click_label  a click on a hidden member's label shows it, also where a divider
               can be dragged: the last column in tmux style, a row border in
               zellij style
  unstack      `Prefix p U l` gives the cell a slot of its own
  move         `Prefix p L` and `H`: along the stack, then out of it
  notices      a command with nothing to do says so and sends nothing
  two_terminals  a second client shows the stack and follows a next
  remote       a remote cell stacked onto a local one, the remote in front
  alias        two cells on one pane, one hidden: the size, a resize, a wider second
               terminal, and a selection
  exited_hidden  a hidden member's program exits, then it is shown
  zoom         a fullscreen zoom follows next; a float ends
  monocle_out  unstacking from Monocle, then focus by position
  mirror       a hidden member receives mirrored input once
  menu_label   the menu of a hidden member's label acts on that cell
  wheel_label  the wheel over a label scrolls the focused cell

Run from the repo root:  python3 tests/pty/view_stack.py [case ...]
Run dirs: rmx-vstkp/<case>, rmx-vstkp-r (fake remote).
"""
import atexit
import os
import re
import shutil
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "frame"))
from pty_harness import BIN, Tui, sm_goto, sm_goto_text, sm_open  # noqa: E402
from rundirs import relay_pids, run_dir  # noqa: E402
import view_menu  # noqa: E402
from view_menu import (  # noqa: E402
    MARK, VIEW, bar, enter_view, pick, read, server_log, wait_for, wait_menu, wire_do,
)

HERE = os.path.dirname(os.path.abspath(__file__))
WINCH = os.path.join(HERE, "winch_report.sh")
COLS, ROWS = 160, 32
TAG = "main / Tab 1"
VIEW_MSG = re.compile(r"msg=View\w+")

FAILS = []


def check(ok, label):
    print(("  PASS  " if ok else "  FAIL  ") + label)
    if not ok:
        FAILS.append(label)
    return bool(ok)


def write_cell_program(rundir):
    path = f"{rundir}/cell.sh"
    with open(path, "w") as f:
        f.write("#!/bin/sh\n"
                f"sh {WINCH} {rundir}/w-$REMUX_PANE </dev/tty &\n"
                "printf '\\033[H\\033[2J<MK:%s>\\n' \"$REMUX_PANE\"\n"
                "stty raw -echo isig\n"
                f"exec cat >> {rundir}/in-$REMUX_PANE\n")
    return path


class Pane:
    """One pane running `cell.sh` on the server under `rundir`."""

    def __init__(self, rundir, pid):
        self.rundir, self.pid = rundir, pid
        self.mark = f"<MK:{pid}>"

    def size(self):
        lines = [l for l in read(f"{self.rundir}/w-{self.pid}").decode().split("\n") if l.strip()]
        return tuple(int(v) for v in lines[-1].split()) if lines else None

    def got(self):
        return read(f"{self.rundir}/in-{self.pid}")

    def input(self, data):
        wire_do(self.rundir, lambda w: w.input(self.pid, data))

    def __repr__(self):
        return f"pane {self.pid}"


def wait_ready(panes):
    ok = wait_for(lambda: all(p.size() and os.path.exists(f"{p.rundir}/in-{p.pid}")
                              for p in panes), timeout=15.0)
    if not ok:
        raise SystemExit(f"ABORT: a cell program never started: {panes}")


class Rig:
    def __init__(self, case, n=4, layout="columns", style="zellij_style", focus=0,
                 cols=COLS, cells=None, pad="", extra_cfg="", extra_env=None, enter=True):
        self.case = case
        self.style = style
        self.rundir = run_dir(f"rmx-vstkp/{case}")
        self.t = Tui(self.rundir, cols=cols, rows=ROWS, extra_env=extra_env,
                     config=f'[appearance]\nborder_style = "{style}"\n{extra_cfg}').start()
        prog = write_cell_program(self.rundir)
        splits = "".join(f"{BIN} split --right -- sh {prog}; " for _ in range(n - 1))
        self.t.send(f"{splits}exec sh {prog}\r", 1.0)

        def ids():
            tabs = wire_do(self.rundir, lambda w: w.sessions())[0]["tabs"]
            return sorted(p["id"] for p in tabs[0]["panes"])
        if not wait_for(lambda: len(ids()) == n, self.t):
            raise SystemExit(f"ABORT: wanted {n} panes, found {ids()}")
        self.panes = [Pane(self.rundir, i) for i in ids()]
        wait_ready(self.panes)
        self.rename(pad)
        self.t.send(b"\x1bt", 1.0)
        refs = cells or [["Local", p.pid] for p in self.panes]
        if callable(refs):
            refs = refs(self.panes)
        self.vid, self.cells = view_menu.make_view(self.rundir, refs)
        if layout != "columns":
            self.wire({"ViewSetLayout": {"id": self.vid, "name": layout}})
        self.focus(focus)
        if enter:
            self.enter()

    def enter(self):
        enter_view(self.t)
        self.settle()

    def rename(self, pad):
        """`P1`, `P2`, ... in cell order, so that a label names its cell."""
        def go(w):
            w.send({"Resize": {"cols": self.t.cols, "rows": ROWS}})
            w.send({"Attach": {"session_name": "main"}})
            for i, p in enumerate(self.panes):
                w.send({"Command": {"PaneRenameById": {
                    "session": "main", "pane_id": p.pid, "name": f"P{i + 1}{pad}"}}})
            w.sessions()
        wire_do(self.rundir, go)

    def wire(self, msg):
        def go(w):
            w.send(msg)
            w.sessions()
        wire_do(self.rundir, go)

    def focus(self, i):
        self.wire({"ViewSetFocus": {"id": self.vid, "cell_id": self.cells[i]}})

    def view(self):
        return wire_do(self.rundir, lambda w: w.view(self.vid))

    def focused(self):
        v = self.view()
        return self.cells.index(v["cells"][v["focused"]]["id"])

    def keys(self, *keys, wait=0.5):
        """The prefix, then each key on its own, as a person types them."""
        self.t.prefix(keys[0], 0.15)
        for k in keys[1:-1]:
            self.t.send(k, 0.15)
        if len(keys) > 1:
            self.t.send(keys[-1], wait)
        else:
            self.t.pump(wait)

    def sizes(self):
        return [p.size() for p in self.panes]

    def settle(self, quiet=0.6, timeout=8.0):
        end = time.time() + timeout
        last, stamp = None, time.time()
        while time.time() < end:
            self.t.pump(0.1)
            now = self.sizes()
            if now != last:
                last, stamp = now, time.time()
            elif time.time() - stamp >= quiet:
                return

    def sized(self, want, label):
        """`want` maps a cell's position to the `(rows, cols)` its pane reports."""
        now = lambda: {i: self.panes[i].size() for i in want}
        ok = wait_for(lambda: now() == want, self.t, 5.0)
        check(ok, f"{label}: sizes {now()}" + ("" if ok else f", wanted {want}"))

    def shown(self, want, label, t=None):
        """Exactly the panes at positions `want` have their content on screen."""
        t = t or self.t
        now = lambda: [i for i, p in enumerate(self.panes)
                       if any(p.mark in row for row in t.cell_rows())]
        ok = wait_for(lambda: now() == sorted(want), t, 5.0)
        if not check(ok, f"{label}: the shown cells are {[i + 1 for i in now()]}"):
            t.dump(label)

    def at(self, i):
        """The screen position of pane `i`'s marker."""
        for y, row in enumerate(self.t.cell_rows()):
            x = row.find(self.panes[i].mark)
            if x >= 0:
                return x, y
        return None

    def label_at(self, name, t=None):
        for y, row in enumerate((t or self.t).cell_rows()[:-1]):
            m = re.search(rf" {name}\b", row)
            if m:
                return m.start() + 1, y
        return None

    def top_labels(self, t=None):
        """The `P<n>` labels on the screen's first row, left to right."""
        return re.findall(r"\bP\d\b", (t or self.t).cell_rows()[0])

    def typed(self, text, want, label, barred=None):
        """Type `text`; exactly the panes `want` receive it, and once."""
        barred = self.panes if barred is None else barred
        before = {p: len(p.got()) for p in barred}
        self.t.send(text, 0.3)
        wait_for(lambda: all(text.encode() in p.got()[before[p]:] for p in want), self.t, 4.0)
        for p in barred:
            p.input(MARK)
        wait_for(lambda: all(MARK in p.got()[before[p]:] for p in barred), self.t, 5.0)
        got = {p: p.got()[before[p]:] for p in barred}
        ok = all(got[p] == (text.encode() if p in want else b"") + MARK for p in barred)
        check(ok, f"{label}: {text!r} reached {want} and no other" + ("" if ok else f": {got}"))

    def click(self, at, wait=0.6):
        x, y = at[0] + 1, at[1] + 1
        self.t.send(f"\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m".encode(), wait)

    def drag(self, at, dx, wait=1.0):
        x, y = at[0] + 1, at[1] + 1
        moves = "".join(f"\x1b[<32;{x + k};{y}M" for k in range(1, dx + 1))
        self.t.send(f"\x1b[<0;{x};{y}M".encode(), 0.1)
        self.t.send(f"{moves}\x1b[<0;{x + dx};{y}m".encode(), wait)

    def finish(self, extra_logs=()):
        check(self.t.alive(), f"{self.case}: the client is alive")
        self.t.kill()
        client, server = self.t.log("client"), self.t.log("server")
        check(client and server, f"{self.case}: both logs exist")
        check("panicked at" not in client + server + "".join(extra_logs),
              f"{self.case}: no panic in any log")


# ---------------------------------------------------------------------------
# Cases
# ---------------------------------------------------------------------------

def report(case, style):
    """The user's report, with the sizes `style` gives: four columns of a
    quarter each become 1/4, a stack of 3/8 and 3/8."""
    tmux = style == "tmux_style"
    frame = 0 if tmux else 2
    full = ROWS - 1
    r = Rig(case, style=style, focus=1)
    r.sized({i: (full - frame, 40 - frame) for i in range(4)}, f"{case}: before")
    r.keys(b"p", b"S", b"l")
    stacked = full - (1 if tmux else frame)
    r.sized({0: (full - frame, 40 - frame), 1: (stacked, 60 - frame), 3: (full - frame, 60 - frame)},
            f"{case}: after")
    r.shown([0, 1, 3], case)
    row = r.t.cell_rows()[0][40:100]
    check("P2" in row and "P3" in row and " | " in row, f"{case}: both titles are in the stack's bar: {row.strip()!r}")
    check("custom" in bar(r.t), f"{case}: the layout name is custom")
    check(r.focused() == 1, f"{case}: the moved cell is focused")
    r.typed("hello", [r.panes[1]], case)
    return r


def case_repro():
    report("repro", "zellij_style").finish()


def case_styles():
    for style in ("zellij_style", "tmux_style"):
        report(f"styles_{style[:4]}", style).finish()


def stack_of_three(case, **kw):
    """Cells 3, 2 and 1 in one stack, in that order, with cell 1 shown."""
    r = Rig(case, focus=1, **kw)
    r.keys(b"p", b"S", b"l")
    r.shown([0, 1, 3], f"{case}: two stacked")
    r.focus(0)
    check(wait_for(lambda: r.focused() == 0, r.t), f"{case}: cell 1 is focused")
    r.t.pump(0.3)
    r.keys(b"p", b"S", b"l")
    r.shown([0, 3], f"{case}: three stacked")
    r.settle()
    return r


def case_next_prev():
    r = stack_of_three("next_prev")
    slot = r.panes[0].size()
    for key, want in ((b"]", 2), (b"[", 0), (b"[", 1), (b"]", 0)):
        r.keys(b"p", key)
        label = f"next_prev: {key.decode()} to cell {want + 1}"
        r.shown([want, 3], label)
        r.sized({want: slot}, label)
        r.typed(f"k{want}", [r.panes[want]], label)
    r.finish()


def case_focus_dir():
    r = Rig("focus_dir", focus=1)
    r.keys(b"p", b"S", b"l")
    r.keys(b"p", b"]")
    r.shown([0, 2, 3], "focus_dir: on the first member")
    r.t.send(b"\x1bl", 0.5)
    r.shown([0, 1, 3], "focus_dir: Alt+l shows the second member")
    check(r.focused() == 1, "focus_dir: and focuses it")
    r.t.send(b"\x1bl", 0.5)
    check(wait_for(lambda: r.focused() == 3, r.t), "focus_dir: Alt+l again leaves the stack")
    r.typed("x", [r.panes[3]], "focus_dir")
    r.finish()


def quiet_click(r, at, want, others, label):
    server0 = len(r.t.log("server"))
    r.click(at)
    r.shown(sorted([want] + others), label)
    sent = r.t.log("server")[server0:]
    check("msg=ViewSetFocus" in sent, f"{label}: ViewSetFocus was sent")
    for msg in ("ViewSetSplitRatio", "MouseClick", "MouseDrag"):
        check(f"msg={msg}" not in sent, f"{label}: no {msg}")
    check("view drag: start" not in r.t.log("client"), f"{label}: no border drag started")
    check(r.focused() == want, f"{label}: cell {want + 1} is focused")
    r.typed("c", [r.panes[want]], label)


def case_click_label():
    # Names too long for the bar fill it, and with an odd width two tabs and
    # their separator end exactly on the slot's last column, the divider's.
    r = Rig("click_label_tmux", style="tmux_style", focus=1, cols=162, pad="-" + "n" * 40)
    r.keys(b"p", b"S", b"l")
    r.keys(b"p", b"]")
    r.shown([0, 2, 3], "click_label: tmux: cell 3 shown")
    r.settle()
    first, slot = r.panes[0].size()[1], r.panes[2].size()[1]
    if slot % 2 == 0:
        raise SystemExit(f"ABORT: the slot is {slot} wide, its last column is no label")
    quiet_click(r, (first + slot - 1, 0), 1, [0, 3], "click_label: tmux, the last column")
    x, y = r.label_at("P3")
    quiet_click(r, (x + 1, y), 2, [0, 3], "click_label: tmux, inside")
    r.finish()

    r = Rig("click_label_zell", layout="rows", focus=1)
    r.keys(b"p", b"S", b"j")
    r.shown([0, 1, 3], "click_label: zellij: stacked")
    r.settle()
    x, y = r.label_at("P3")
    check(y > 0, f"click_label: zellij: the bar is on row {y}, a border between two slots")
    quiet_click(r, (x, y), 2, [0, 3], "click_label: zellij, on a row border")
    r.finish()


def case_unstack():
    r = Rig("unstack", focus=1)
    r.keys(b"p", b"S", b"l")
    r.shown([0, 1, 3], "unstack: stacked")
    r.keys(b"p", b"U", b"l")
    r.shown([0, 1, 2, 3], "unstack: every cell has a slot")
    r.sized({1: (29, 28), 2: (29, 28), 3: (29, 58)}, "unstack")
    xs = [r.at(i)[0] for i in (0, 2, 1, 3)]
    check(xs == sorted(xs), f"unstack: cell 2 is right of cell 3: {xs}")
    check(r.focused() == 1, "unstack: the unstacked cell is focused")
    r.finish()


def case_move():
    r = Rig("move", focus=1)
    r.keys(b"p", b"S", b"l")
    r.shown([0, 1, 3], "move: stacked")
    order = lambda: [l for l in r.top_labels() if l in ("P2", "P3")]
    check(order() == ["P3", "P2"], f"move: the bar before: {order()}")
    r.keys(b"p", b"H")
    check(wait_for(lambda: order() == ["P2", "P3"], r.t), f"move: H moves it along: {order()}")
    r.shown([0, 1, 3], "move: still shown")
    r.keys(b"p", b"H")
    r.shown([0, 1, 2, 3], "move: H again takes it out")
    xs = [r.at(i)[0] for i in (0, 1, 2, 3)]
    check(xs == sorted(xs), f"move: on the left of the slot: {xs}")
    r.finish()


def notice(r, keys, text, label):
    before = len(r.t.log("server"))
    r.keys(*keys)
    ok = wait_for(lambda: text in bar(r.t), r.t, 2.0)
    check(ok, f"notices: {label}: {text!r} is on the bar" + ("" if ok else f": {bar(r.t)!r}"))
    sent = VIEW_MSG.findall(r.t.log("server")[before:])
    check(not sent, f"notices: {label}: no View message was sent {sent or ''}")
    r.t.send(b"q", 0.4)
    check(text not in bar(r.t), f"notices: {label}: the next key clears it")


def case_notices():
    r = Rig("notices", n=2, focus=1)
    no_cell = "stack: no cell "
    notice(r, (b"p", b"S", b"l"), no_cell + "to the right", "stack right")
    notice(r, (b"p", b"S", b"k"), no_cell + "above", "stack up")
    notice(r, (b"p", b"S", b"j"), no_cell + "below", "stack down")
    for key in (b"h", b"j", b"k", b"l"):
        notice(r, (b"p", b"U", key), "unstack: this cell is not in a stack", f"unstack {key.decode()}")
    for key in (b"]", b"["):
        notice(r, (b"p", key), "stack: this cell is not in a stack", f"step {key.decode()}")
    notice(r, (b"p", b"a"), "stack add: a view shows existing panes, add one with ", "stack add")
    r.focus(0)
    r.t.pump(0.5)
    notice(r, (b"p", b"S", b"h"), no_cell + "to the left", "stack left")

    wire_do(r.rundir, lambda w: (w.send({"ViewCreate": {"name": "Empty"}}), w.sessions()))
    enter_view(r.t, "Empty")
    for keys in ((b"p", b"S", b"l"), (b"p", b"U", b"l"), (b"p", b"]"), (b"p", b"a")):
        notice(r, keys, "stack: this view has no cells", "empty " + b" ".join(keys).decode())
    log = r.t.log("server")
    check("PaneStack" not in log and "PaneUnstack" not in log,
          "notices: no stack command reached the masked session")
    r.finish()


def case_two_terminals():
    r = Rig("two_terminals", focus=1)
    t2 = Tui(r.rundir, cols=COLS, rows=ROWS)
    t2.attach(r.t.env)
    enter_view(t2)
    r.keys(b"p", b"S", b"l")
    r.shown([0, 1, 3], "two_terminals: the second", t2)
    labels = r.top_labels(t2)
    check("P2" in labels and "P3" in labels, f"two_terminals: the second shows both titles {labels}")
    r.keys(b"p", b"]")
    r.shown([0, 2, 3], "two_terminals: the first after next")
    r.shown([0, 2, 3], "two_terminals: the second after next", t2)
    check(t2.alive(), "two_terminals: the second client is alive")
    t2.child.terminate(force=True)
    r.finish()


def start_remote():
    """A second server behind a stand-in `ssh`, with a session `rem` whose pane
    runs `cell.sh` and a session `rbox` to have in front."""
    remote = run_dir("rmx-vstkp-r")
    shutil.rmtree(remote, ignore_errors=True)
    for d in ("run", "state", "data", "config", "home", "bin"):
        os.makedirs(f"{remote}/{d}", mode=0o700)
    xdg = {"XDG_RUNTIME_DIR": f"{remote}/run", "XDG_STATE_HOME": f"{remote}/state",
           "XDG_DATA_HOME": f"{remote}/data", "XDG_CONFIG_HOME": f"{remote}/config",
           "HOME": f"{remote}/home"}
    with open(f"{remote}/bin/ssh", "w") as f:
        f.write("#!/bin/sh\n" + "".join(f"export {k}={v}\n" for k, v in xdg.items())
                + f"echo $$ >> {relay_pids()}\nexec {BIN} relay\n")
    os.chmod(f"{remote}/bin/ssh", 0o755)
    env = {**os.environ, **xdg, "SHELL": "/bin/sh", "ENV": "/dev/null",
           "TERM": "xterm-256color", "PS1": "$ "}
    server = subprocess.Popen([BIN, "server"], env=env, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL)
    atexit.register(server.kill)
    if not wait_for(lambda: os.path.exists(f"{remote}/run/remux.sock"), timeout=8.0):
        raise SystemExit("ABORT: the fake remote never bound its socket")
    time.sleep(0.3)
    pid = view_menu.make_session(remote, "rem")[0]
    view_menu.make_session(remote, "rbox")
    pane = Pane(remote, pid)
    pane.input(f"exec sh {write_cell_program(remote)}\n".encode())
    wait_ready([pane])
    return remote, server, pane


def case_remote():
    remote, server, rpane = start_remote()
    r = Rig("remote", n=2, enter=False, focus=2,
            cells=lambda panes: [["Local", p.pid] for p in panes] + [[{"Remote": "mini"}, rpane.pid]],
            extra_cfg='\n[remotes.mini]\nssh = "whatever"\nremux_path = "remux"\nauto_connect = true\n',
            extra_env={"PATH": f"{remote}/bin:" + os.environ.get("PATH", "")})
    t = r.t
    sm_open(t)
    sm_goto(t, lambda row: row.depth == 0 and "mini" in row.text, "the mini server node")
    t.send(b"l", 0.9)
    sm_goto_text(t, "rbox")
    t.send(b"\r", 1.5)
    check("rbox" in bar(t), "remote: the remote session is in front")
    r.enter()
    check(r.focused() == 2, "remote: the remote cell is focused")
    r.keys(b"p", b"S", b"h")
    check(wait_for(lambda: rpane.size() == (29, 105), t, 5.0),
          f"remote: the remote pane has the slot's size: {rpane.size()}")
    labels = t.cell_rows()[0]
    check("P2" in labels and "mini" in labels, f"remote: both titles are in the bar: {labels.strip()!r}")
    every = r.panes + [rpane]
    r.typed("far", [rpane], "remote", every)
    r.keys(b"p", b"]")
    r.sized({1: (29, 105)}, "remote: next shows the local cell")
    r.typed("near", [r.panes[1]], "remote", every)
    r.keys(b"p", b"U", b"l")
    check(wait_for(lambda: "msg=ViewUnstackCell" in t.log("server"), t), "remote: the local server unstacks")
    rlog = server_log(remote)
    check("msg=ViewStackCell" in t.log("server"), "remote: ViewStackCell is in the local server.log")
    check('msg=Attach { session_name: "rbox" }' in rlog, "remote: the remote log is the right one")
    check(not VIEW_MSG.search(rlog), f"remote: no View message in the remote's: {VIEW_MSG.findall(rlog)}")
    r.finish([rlog])
    server.terminate()
    server.wait(10)


def select_marker(r, i, label):
    """Drag over pane `i`'s marker and read what reached the clipboard."""
    n = len(r.t.yanks())
    r.drag(r.at(i), len(r.panes[i].mark) - 1)
    ok = wait_for(lambda: r.panes[i].mark in r.t.yanks()[n:], r.t, 3.0)
    check(ok, f"{label}: the drag copied {r.t.yanks()[n:]}")


def case_alias():
    r = Rig("alias", n=3, focus=1,
            cells=lambda p: [["Local", p[k].pid] for k in (0, 1, 1, 2)])
    r.keys(b"p", b"S", b"l")
    r.settle()
    v = r.view()
    check(v["cells"][1]["pane_id"] == v["cells"][2]["pane_id"], "alias: cells 2 and 3 show one pane")
    r.sized({1: (29, 58)}, "alias: the hidden cell comes later")
    # A hidden alias that subscribes after the visible cell would erase that
    # cell's demand, and the pane then stops following its slot. The other
    # slot of the same width is the reference.
    r.t.resize(COLS - 40, ROWS)
    r.settle()
    follows = lambda: r.panes[1].size() == r.panes[2].size() != (29, 58)
    ok = wait_for(follows, r.t, 5.0)
    check(ok, f"alias: the shown pane follows a narrower slot: {r.panes[1].size()}"
              f" beside {r.panes[2].size()}")
    r.t.resize(COLS, ROWS)
    r.settle()
    r.sized({1: (29, 58), 2: (29, 58)}, "alias: and back")
    # The visible cell's demand also has to survive against another viewer: a
    # wider terminal on the same View gives the pane a wider slot, and the
    # smaller of the two demands wins. With this client's demand erased, the
    # pane would take the wider slot and be clipped here.
    t2 = Tui(r.rundir, cols=COLS + 60, rows=ROWS)
    t2.attach(r.t.env)
    enter_view(t2)
    r.shown([0, 1, 2], "alias: a wider second terminal", t2)
    r.settle(quiet=1.0)
    r.sized({1: (29, 58), 2: (29, 58)}, "alias: the narrower terminal's slot still sizes the pane")
    check(t2.alive(), "alias: the second client is alive")
    t2.child.terminate(force=True)
    r.settle()
    select_marker(r, 1, "alias: the hidden cell comes later")
    r.keys(b"p", b"]")
    check(wait_for(lambda: r.focused() == 2, r.t), "alias: next shows the other cell")
    r.settle()
    r.sized({1: (29, 58)}, "alias: the hidden cell comes first")
    select_marker(r, 1, "alias: the hidden cell comes first")
    r.typed("one", [r.panes[1]], "alias")
    r.finish()


def case_exited_hidden():
    r = Rig("exited_hidden", focus=1)
    r.keys(b"p", b"S", b"l")
    r.shown([0, 1, 3], "exited_hidden: stacked")
    r.panes[2].input(b"\x03")
    # Not the session tree: the server keeps the last pane of a session in it.
    gone = lambda: f"pane_id={r.panes[2].pid} PTY exited" in r.t.log("server")
    check(wait_for(gone, r.t, 8.0), "exited_hidden: the hidden pane's program is gone")
    check("P3" in r.top_labels(), "exited_hidden: its label stays")
    r.keys(b"p", b"]")
    check(wait_for(lambda: r.t.has("pane closed"), r.t), "exited_hidden: it shows `pane closed`")
    left = [r.panes[i] for i in (0, 1, 3)]
    r.typed("lost", [], "exited_hidden", left)
    r.keys(b"p", b"]")
    r.shown([0, 1, 3], "exited_hidden: next leads back")
    r.typed("back", [r.panes[1]], "exited_hidden", left)
    r.finish()


def case_zoom():
    r = Rig("zoom", focus=1)
    r.keys(b"p", b"S", b"l")
    r.shown([0, 1, 3], "zoom: stacked")
    r.wire({"ViewToggleZoom": {"id": r.vid, "mode": "fullscreen"}})
    r.sized({1: (29, 158)}, "zoom: fullscreen")
    r.keys(b"p", b"]")
    r.sized({2: (29, 158)}, "zoom: next carries the fullscreen zoom")
    r.shown([2], "zoom: next")
    check(r.top_labels() == ["P3"], f"zoom: no stack bar under it: {r.top_labels()}")
    r.wire({"ViewToggleZoom": {"id": r.vid, "mode": "fullscreen"}})
    r.shown([0, 2, 3], "zoom: released")
    r.wire({"ViewToggleZoom": {"id": r.vid, "mode": "float"}})
    r.settle()
    check(r.view()["zoomed"], "zoom: floated")
    r.keys(b"p", b"]")
    r.shown([0, 1, 3], "zoom: next ends the float")
    check(not r.view()["zoomed"], "zoom: nothing is zoomed")
    r.sized({1: (29, 58)}, "zoom: the next cell has the slot's size")
    r.finish()


def case_monocle_out():
    r = Rig("monocle_out", layout="monocle", focus=1)
    r.shown([1], "monocle_out: Monocle shows the focused cell")
    r.keys(b"p", b"U", b"l")
    r.shown([1, 2], "monocle_out: two slots")
    r.sized({1: (29, 78), 2: (29, 78)}, "monocle_out")
    check(r.focused() == 1, "monocle_out: the unstacked cell is focused")
    r.t.send(b"\x1bh", 0.6)
    check(wait_for(lambda: r.focused() == 2, r.t), "monocle_out: Alt+h goes to the slot on the left")
    r.shown([1, 2], "monocle_out: the same cells are shown")
    r.finish()


def case_mirror():
    r = Rig("mirror", focus=1)
    r.keys(b"p", b"S", b"l")
    r.shown([0, 1, 3], "mirror: stacked")
    r.keys(b"m")
    check(wait_for(lambda: "[MIRROR 4]" in bar(r.t), r.t), f"mirror: four panes: {bar(r.t).strip()!r}")
    r.typed("all", r.panes, "mirror")
    r.finish()


def case_menu_label():
    r = Rig("menu_label", focus=1)
    r.keys(b"p", b"S", b"l")
    r.shown([0, 1, 3], "menu_label: stacked")
    x, y = r.label_at("P3")
    r.t.send(f"\x1b[<2;{x + 1};{y + 1}M".encode(), 0.4)
    check(wait_menu(r.t), "menu_label: the menu opens")
    check(r.focused() == 1, "menu_label: opening it moved no focus")
    check(pick(r.t, "Fullscreen zoom"), "menu_label: the zoom row is picked")
    r.sized({2: (29, 158)}, "menu_label: the cell of the label is zoomed")
    v = r.view()
    check(v["zoomed"] and r.focused() == 2, "menu_label: and focused")
    r.finish()


def case_wheel_label():
    r = Rig("wheel_label", focus=1)
    r.keys(b"p", b"S", b"l")
    r.shown([0, 1, 3], "wheel_label: stacked")
    r.focus(0)
    check(wait_for(lambda: r.focused() == 0, r.t), "wheel_label: cell 1 is focused")
    r.t.pump(0.3)
    for name, at in (("a label", r.label_at("P3")), ("the content", r.at(1))):
        start = len(r.t.log("server"))
        r.t.send(f"\x1b[<64;{at[0] + 1};{at[1] + 1}M".encode(), 0.2)
        want = r.panes[0 if name == "a label" else 1].pid
        sent = lambda: re.findall(r"msg=ScrollPane \{ pane_id: (\d+)", r.t.log("server")[start:])
        wait_for(sent, r.t)
        check(sent() == [str(want)], f"wheel_label: over {name} it scrolls pane {sent()}")
    check(r.focused() == 0, "wheel_label: no focus moved")
    r.finish()


CASES = {
    "repro": case_repro,
    "styles": case_styles,
    "next_prev": case_next_prev,
    "focus_dir": case_focus_dir,
    "click_label": case_click_label,
    "unstack": case_unstack,
    "move": case_move,
    "notices": case_notices,
    "two_terminals": case_two_terminals,
    "remote": case_remote,
    "alias": case_alias,
    "exited_hidden": case_exited_hidden,
    "zoom": case_zoom,
    "monocle_out": case_monocle_out,
    "mirror": case_mirror,
    "menu_label": case_menu_label,
    "wheel_label": case_wheel_label,
}


def main():
    wanted = sys.argv[1:] or list(CASES)
    unknown = [w for w in wanted if w not in CASES]
    if unknown:
        raise SystemExit(f"unknown case(s): {unknown}; known: {list(CASES)}")
    failed = []
    for name in wanted:
        print(f"[{name}]", flush=True)
        before = len(FAILS)
        CASES[name]()
        if len(FAILS) > before:
            failed.append(name)
    print(f"{len(wanted) - len(failed)}/{len(wanted)} cases passed")
    if failed:
        print("failed:", " ".join(failed))
        sys.exit(1)


if __name__ == "__main__":
    main()
